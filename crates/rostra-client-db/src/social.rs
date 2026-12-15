use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};

use bincode::{Decode, Encode};
use rostra_core::event::{EventExt as _, PersonaId, PersonaTag, SocialPost, content_kind};
use rostra_core::id::RostraId;
use rostra_core::{ExternalEventId, ShortEventId, Timestamp};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use super::Database;
use crate::event::ContentStoreRecord;
use crate::{
    DbResult, EventContentAvailability, LOG_TARGET, content_store, events, events_content_state,
    shoutbox_posts_by_received_at, social_posts, social_posts_by_received_at, social_posts_by_time,
    social_posts_reactions, social_posts_replaced_by, social_posts_replaces, social_posts_replies,
    tables,
};

pub(crate) type SocialPostIndexStream<'a> =
    Box<dyn Iterator<Item = DbResult<(Timestamp, ShortEventId)>> + 'a>;

pub(crate) fn paginate_social_post_index_rev<T>(
    mut streams: Vec<SocialPostIndexStream<'_>>,
    limit: usize,
    mut load: impl FnMut(Timestamp, ShortEventId) -> DbResult<Option<T>>,
) -> DbResult<Vec<T>> {
    let mut records = Vec::new();
    if limit == 0 {
        return Ok(records);
    }

    let mut newest = BinaryHeap::new();
    for (stream_index, stream) in streams.iter_mut().enumerate() {
        if let Some(candidate) = stream.next() {
            let (ts, event_id) = candidate?;
            newest.push((ts, event_id, stream_index));
        }
    }

    while let Some((ts, event_id, stream_index)) = newest.pop() {
        if let Some(record) = load(ts, event_id)? {
            records.push(record);
            if records.len() == limit {
                break;
            }
        }

        if let Some(candidate) = streams[stream_index].next() {
            let (ts, event_id) = candidate?;
            newest.push((ts, event_id, stream_index));
        }
    }

    Ok(records)
}

/// Cursor for paginating events by their author timestamp.
///
/// Used for Followees and Network timeline tabs where posts are ordered
/// by when they were authored, not when we received them.
/// Key structure: `(author_timestamp, event_id)`
#[derive(
    Encode, Decode, Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord,
)]
pub struct EventPaginationCursor {
    pub ts: Timestamp,
    pub event_id: ShortEventId,
}

impl EventPaginationCursor {
    pub const ZERO: Self = Self {
        ts: Timestamp::ZERO,
        event_id: ShortEventId::ZERO,
    };
    pub const MAX: Self = Self {
        ts: Timestamp::MAX,
        event_id: ShortEventId::MAX,
    };
}

/// Cursor for paginating events by when we received them.
///
/// Used for Notifications tab where posts are ordered by reception time,
/// not author timestamp. Includes a monotonic counter for strict ordering
/// when multiple events arrive at the same timestamp.
/// Key structure: `(received_timestamp, seq)`
#[derive(
    Encode, Decode, Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord,
)]
pub struct ReceivedAtPaginationCursor {
    pub ts: Timestamp,
    /// Monotonic sequence number for ordering events at the same timestamp.
    /// Alias for backwards compatibility with cookies saved as
    /// "reception_order".
    #[serde(alias = "reception_order")]
    pub seq: u64,
}

impl ReceivedAtPaginationCursor {
    pub const ZERO: Self = Self {
        ts: Timestamp::ZERO,
        seq: 0,
    };
    pub const MAX: Self = Self {
        ts: Timestamp::MAX,
        seq: u64::MAX,
    };

    /// Returns the next cursor position (exclusive start for forward
    /// iteration).
    ///
    /// Used when we want to iterate starting AFTER this cursor position.
    pub fn next(self) -> Self {
        if self.seq < u64::MAX {
            Self {
                ts: self.ts,
                seq: self.seq + 1,
            }
        } else {
            // seq overflow, increment timestamp
            Self {
                ts: self.ts.saturating_add_secs(1),
                seq: 0,
            }
        }
    }
}
#[derive(Clone, Debug)]
pub struct SocialPostRecord<C> {
    pub ts: Timestamp,
    pub event_id: ShortEventId,
    pub author: RostraId,
    pub reply_to: Option<ExternalEventId>,
    pub content: C,
    pub reply_count: u64,
}

/// Canonical edit-lineage state for one requested social post.
#[derive(Clone, Debug)]
pub struct SocialPostState {
    /// Latest known event in the requested post's replacement lineage.
    pub event_id: ShortEventId,
    /// Verified author shared by the replacement lineage.
    pub author: RostraId,
    /// Author timestamp from the latest known event header.
    pub timestamp: Timestamp,
    /// Materialized post when the latest payload is available and valid.
    pub post: Option<SocialPostRecord<content_kind::SocialPost>>,
    /// Durable payload availability for the same latest event.
    pub availability: EventContentAvailability,
    /// This available event itself contains a strict supported blank text
    /// deletion payload. Distinct from `Deleted` availability of its target.
    /// Unknown/unsupported payloads never imply a tombstone.
    pub is_tombstone: bool,
}

/// Record for a shoutbox post with associated metadata.
#[derive(Clone, Debug)]
pub struct ShoutboxPostRecord {
    pub received_ts: Timestamp,
    pub event_id: ShortEventId,
    pub author: RostraId,
    pub content: content_kind::Shoutbox,
}

impl Database {
    /// Return canonical post content and durable availability from one
    /// snapshot.
    pub async fn get_social_post_state(&self, event_id: ShortEventId) -> Option<SocialPostState> {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let social_posts_table = tx.open_table(&social_posts::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;
            let social_posts_replaces_table = tx.open_table(&social_posts_replaces::TABLE)?;
            let social_posts_replaced_by_table = tx.open_table(&social_posts_replaced_by::TABLE)?;

            let requested = Database::get_event_tx(event_id, &events_table)?;
            let requested = match requested {
                Some(event) => event,
                None => return Ok(None),
            };
            let event_id = Self::latest_social_post_version_tx(
                requested.author(),
                event_id,
                &social_posts_replaced_by_table,
            )?;
            let event = Database::get_event_tx(event_id, &events_table)?
                .expect("replacement lineage references a retained event");
            let availability = Self::get_event_content_availability_tx(event_id, tx)?
                .expect("the event was read from the same snapshot");
            let is_tombstone = availability == EventContentAvailability::Available
                && event.is_delete_parent_aux_content_set()
                && event.parent_aux().is_some()
                && event.kind() == rostra_core::event::EventKind::SOCIAL_POST
                && content_store_table
                    .get(&event.content_hash())?
                    .and_then(|row| {
                        SocialPost::decode_mutable_text(row.value().0.as_ref().as_ref())
                    })
                    .is_some_and(|post| {
                        post.djot_content
                            .as_deref()
                            .is_some_and(|body| body.trim().is_empty())
                    });

            let post = match Self::get_social_post_record_tx(
                &events_table,
                &social_posts_table,
                &events_content_state_table,
                &content_store_table,
                event_id,
            )? {
                Some((social_post, event, _))
                    if !(event.is_delete_parent_aux_content_set()
                        && social_post
                            .djot_content
                            .as_deref()
                            .is_none_or(|text| text.trim().is_empty())) =>
                {
                    Some(SocialPostRecord {
                        ts: event.timestamp(),
                        author: event.author(),
                        event_id,
                        reply_count: Self::social_post_reply_count_tx(
                            event.author(),
                            event_id,
                            &social_posts_table,
                            &social_posts_replaces_table,
                        )?,
                        reply_to: social_post.reply_to,
                        content: social_post,
                    })
                }
                _ => None,
            };

            Ok(Some(SocialPostState {
                event_id,
                author: event.author(),
                timestamp: event.timestamp(),
                post,
                availability,
                is_tombstone,
            }))
        })
        .await
        .expect("Storage error")
    }

    pub(crate) fn is_social_post_replaced_tx(
        author: RostraId,
        event_id: ShortEventId,
        social_posts_replaced_by_table: &impl social_posts_replaced_by::ReadableTable,
    ) -> DbResult<bool> {
        Ok(social_posts_replaced_by_table
            .range(
                &(author, event_id, ShortEventId::ZERO)..=&(author, event_id, ShortEventId::MAX),
            )?
            .next()
            .transpose()?
            .is_some())
    }

    fn latest_social_post_version_tx(
        author: RostraId,
        event_id: ShortEventId,
        social_posts_replaced_by_table: &impl social_posts_replaced_by::ReadableTable,
    ) -> DbResult<ShortEventId> {
        let mut current = event_id;

        while let Some(record) = social_posts_replaced_by_table
            .range(&(author, current, ShortEventId::ZERO)..=&(author, current, ShortEventId::MAX))?
            .next()
            .transpose()?
        {
            let (_, _, new_event_id) = record.0.value();
            current = new_event_id;
        }

        Ok(current)
    }

    fn social_post_versions_tx(
        author: RostraId,
        event_id: ShortEventId,
        social_posts_replaces_table: &impl social_posts_replaces::ReadableTable,
    ) -> DbResult<Vec<ShortEventId>> {
        let mut versions = vec![event_id];
        let mut current = event_id;

        while let Some(record) = social_posts_replaces_table
            .range(&(author, current, ShortEventId::ZERO)..=&(author, current, ShortEventId::MAX))?
            .next()
            .transpose()?
        {
            let (_, _, old_event_id) = record.0.value();
            versions.push(old_event_id);
            current = old_event_id;
        }

        Ok(versions)
    }

    fn social_post_reply_count_tx(
        author: RostraId,
        event_id: ShortEventId,
        social_posts_table: &impl social_posts::ReadableTable,
        social_posts_replaces_table: &impl social_posts_replaces::ReadableTable,
    ) -> DbResult<u64> {
        let mut reply_count = 0u64;
        for version in Self::social_post_versions_tx(author, event_id, social_posts_replaces_table)?
        {
            reply_count = reply_count.saturating_add(
                Database::get_social_post_tx(version, social_posts_table)?
                    .unwrap_or_default()
                    .reply_count,
            );
        }
        Ok(reply_count)
    }

    fn social_post_record_by_id_tx(
        event_id: ShortEventId,
        ts: Timestamp,
        events_table: &impl events::ReadableTable,
        social_posts_table: &impl social_posts::ReadableTable,
        events_content_state_table: &impl events_content_state::ReadableTable,
        content_store_table: &impl content_store::ReadableTable,
        social_posts_replaces_table: &impl social_posts_replaces::ReadableTable,
    ) -> DbResult<Option<SocialPostRecord<content_kind::SocialPost>>> {
        let Some(event) = Database::get_event_tx(event_id, events_table)? else {
            warn!(target: LOG_TARGET, %event_id, "Missing event for a post with social_post_record?!");
            return Ok(None);
        };
        let author = event.author();
        let content_hash = event.content_hash();

        if Database::get_event_content_state_tx(event_id, events_content_state_table)?.is_some() {
            debug!(target: LOG_TARGET, %event_id, "Skipping post without content present");
            return Ok(None);
        }

        let Some(store_record) = content_store_table.get(&content_hash)?.map(|g| g.value()) else {
            debug!(target: LOG_TARGET, %event_id, "Skipping post without content present");
            return Ok(None);
        };
        let ContentStoreRecord(content) = store_record;

        let Ok(social_post) = content.deserialize_cbor::<content_kind::SocialPost>() else {
            debug!(target: LOG_TARGET, %event_id, "Skipping post with invalid content");
            return Ok(None);
        };

        let reply_count = Self::social_post_reply_count_tx(
            author,
            event_id,
            social_posts_table,
            social_posts_replaces_table,
        )?;

        Ok(Some(SocialPostRecord {
            ts,
            author,
            event_id,
            reply_to: social_post.reply_to,
            reply_count,
            content: social_post,
        }))
    }

    pub async fn paginate_social_posts(
        &self,
        cursor: Option<EventPaginationCursor>,
        limit: usize,
        filter_fn: impl Fn(&SocialPostRecord<SocialPost>) -> bool + Send + 'static,
    ) -> (
        Vec<SocialPostRecord<content_kind::SocialPost>>,
        Option<EventPaginationCursor>,
    ) {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let social_posts_table = tx.open_table(&social_posts::TABLE)?;
            let social_posts_by_time_table = tx.open_table(&social_posts_by_time::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;
            let social_posts_replaced_by_table = tx.open_table(&social_posts_replaced_by::TABLE)?;
            let social_posts_replaces_table = tx.open_table(&social_posts_replaces::TABLE)?;

            let (ret, cursor) = Self::paginate_table(&social_posts_by_time_table,
                cursor.map(|c| (c.ts, c.event_id)),
                limit,
                move |(ts, event_id), _| {

                let Some(event) = Database::get_event_tx(event_id, &events_table)? else {
                    warn!(target: LOG_TARGET, %event_id, "Missing event for a post with social_post_record?!");
                    return Ok(None);
                };
                let author = event.author();
                if Self::is_social_post_replaced_tx(author, event_id, &social_posts_replaced_by_table)? {
                    return Ok(None);
                }
                let content_hash = event.content_hash();

                // If event has a content state, it means content is deleted or pruned
                if Database::get_event_content_state_tx(event_id, &events_content_state_table)?
                    .is_some()
                {
                    return Ok(None);
                }

                // Get content from store
                let Some(store_record) =
                    content_store_table.get(&content_hash)?.map(|g| g.value())
                else {
                    return Ok(None);
                };
                let ContentStoreRecord(content) = store_record;

                let Ok(social_post) = content.deserialize_cbor::<content_kind::SocialPost>() else {
                    debug!(target: LOG_TARGET, %event_id, "Content invalid");
                    return Ok(None);
                };

                let reply_count = Self::social_post_reply_count_tx(
                    author,
                    event_id,
                    &social_posts_table,
                    &social_posts_replaces_table,
                )?;

                let social_post_record = SocialPostRecord {
                    ts,
                    author,
                    event_id,
                    reply_count,
                    reply_to: social_post.reply_to,
                    content: social_post,
                };

                if !filter_fn(&social_post_record) {
                    return Ok(None);
                }

                Ok(Some(social_post_record))
            })?;

            Ok((
                ret,
                cursor.map(|(ts, event_id)| EventPaginationCursor { ts, event_id }),
            ))
        })
        .await
        .expect("Storage error")
    }

    pub async fn paginate_social_posts_rev(
        &self,
        cursor: Option<EventPaginationCursor>,
        limit: usize,
        filter_fn: impl Fn(&SocialPostRecord<SocialPost>) -> bool + Send + 'static,
    ) -> (
        Vec<SocialPostRecord<content_kind::SocialPost>>,
        Option<EventPaginationCursor>,
    ) {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let social_posts_table = tx.open_table(&social_posts::TABLE)?;
            let social_posts_by_time_table = tx.open_table(&social_posts_by_time::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;
            let social_posts_replaced_by_table = tx.open_table(&social_posts_replaced_by::TABLE)?;
            let social_posts_replaces_table = tx.open_table(&social_posts_replaces::TABLE)?;

            let (ret, cursor) = Self::paginate_table_rev(&social_posts_by_time_table,
                cursor.map(|c| (c.ts, c.event_id)),
                limit,
                move |(ts, event_id), _| {

                let Some(event) = Database::get_event_tx(event_id, &events_table)? else {
                    warn!(target: LOG_TARGET, %event_id, "Missing event for a post with social_post_record?!");
                    return Ok(None);
                };
                let author = event.author();
                if Self::is_social_post_replaced_tx(author, event_id, &social_posts_replaced_by_table)? {
                    return Ok(None);
                }
                let content_hash = event.content_hash();

                // If event has a content state, it means content is deleted or pruned
                if Database::get_event_content_state_tx(event_id, &events_content_state_table)?
                    .is_some()
                {
                    return Ok(None);
                }

                // Get content from store
                let Some(store_record) =
                    content_store_table.get(&content_hash)?.map(|g| g.value())
                else {
                    return Ok(None);
                };
                let ContentStoreRecord(content) = store_record;

                let Ok(social_post) = content.deserialize_cbor::<content_kind::SocialPost>() else {
                    debug!(target: LOG_TARGET, %event_id, "Content invalid");
                    return Ok(None);
                };

                let reply_count = Self::social_post_reply_count_tx(
                    author,
                    event_id,
                    &social_posts_table,
                    &social_posts_replaces_table,
                )?;

                let social_post_record = SocialPostRecord {
                    ts,
                    author,
                    event_id,
                    reply_count,
                    reply_to: social_post.reply_to,
                    content: social_post,
                };

                if !filter_fn(&social_post_record) {
                    return Ok(None);
                }

                Ok(Some(social_post_record))
            })?;

            Ok((
                ret,
                cursor.map(|(ts, event_id)| EventPaginationCursor { ts, event_id }),
            ))
        })
        .await
        .expect("Storage error")
    }

    /// Get the cursor of the most recently received social post.
    ///
    /// Used for tracking "last seen" notification position.
    pub async fn get_latest_social_post_received_at_cursor(
        &self,
    ) -> Option<ReceivedAtPaginationCursor> {
        self.read_with(|tx| {
            let social_posts_by_received_at_table =
                tx.open_table(&social_posts_by_received_at::TABLE)?;

            // Get the last (most recent) entry in the table
            if let Some(entry) = social_posts_by_received_at_table.last()? {
                let (ts, seq) = entry.0.value();
                Ok(Some(ReceivedAtPaginationCursor { ts, seq }))
            } else {
                Ok(None)
            }
        })
        .await
        .expect("Storage error")
    }

    /// Paginate social posts ordered by when we received them (forward).
    ///
    /// Used for notification badge count calculation.
    pub async fn paginate_social_posts_by_received_at(
        &self,
        cursor: Option<ReceivedAtPaginationCursor>,
        limit: usize,
        filter_fn: impl Fn(&SocialPostRecord<SocialPost>) -> bool + Send + 'static,
    ) -> (
        Vec<SocialPostRecord<content_kind::SocialPost>>,
        Option<ReceivedAtPaginationCursor>,
    ) {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let social_posts_table = tx.open_table(&social_posts::TABLE)?;
            let social_posts_by_received_at_table =
                tx.open_table(&social_posts_by_received_at::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;
            let social_posts_replaced_by_table = tx.open_table(&social_posts_replaced_by::TABLE)?;
            let social_posts_replaces_table = tx.open_table(&social_posts_replaces::TABLE)?;

            let (ret, cursor) = Self::paginate_table(
                &social_posts_by_received_at_table,
                cursor.map(|c| (c.ts, c.seq)),
                limit,
                move |(ts, _seq), event_id| {
                    let Some(event) = Database::get_event_tx(event_id, &events_table)? else {
                        warn!(target: LOG_TARGET, %event_id, "Missing event for a post with social_post_record?!");
                        return Ok(None);
                    };
                    let author = event.author();
                    if Self::is_social_post_replaced_tx(
                        author,
                        event_id,
                        &social_posts_replaced_by_table,
                    )? {
                        return Ok(None);
                    }
                    let content_hash = event.content_hash();

                    // If event has a content state, it means content is deleted or pruned
                    if Database::get_event_content_state_tx(event_id, &events_content_state_table)?
                        .is_some()
                    {
                        return Ok(None);
                    }

                    // Get content from store
                    let Some(store_record) =
                        content_store_table.get(&content_hash)?.map(|g| g.value())
                    else {
                        return Ok(None);
                    };
                    let ContentStoreRecord(content) = store_record;

                    let Ok(social_post) = content.deserialize_cbor::<content_kind::SocialPost>()
                    else {
                        debug!(target: LOG_TARGET, %event_id, "Content invalid");
                        return Ok(None);
                    };

                    let reply_count = Self::social_post_reply_count_tx(
                        author,
                        event_id,
                        &social_posts_table,
                        &social_posts_replaces_table,
                    )?;

                    let social_post_record = SocialPostRecord {
                        ts,
                        author,
                        event_id,
                        reply_count,
                        reply_to: social_post.reply_to,
                        content: social_post,
                    };

                    if !filter_fn(&social_post_record) {
                        return Ok(None);
                    }

                    Ok(Some(social_post_record))
                },
            )?;

            Ok((
                ret,
                cursor.map(|(ts, seq)| ReceivedAtPaginationCursor {
                    ts,
                    seq,
                }),
            ))
        })
        .await
        .expect("Storage error")
    }

    /// Paginate social posts ordered by when we received them (reverse).
    ///
    /// Used for notification timeline display.
    pub async fn paginate_social_posts_by_received_at_rev(
        &self,
        cursor: Option<ReceivedAtPaginationCursor>,
        limit: usize,
        filter_fn: impl Fn(&SocialPostRecord<SocialPost>) -> bool + Send + 'static,
    ) -> (
        Vec<SocialPostRecord<content_kind::SocialPost>>,
        Option<ReceivedAtPaginationCursor>,
    ) {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let social_posts_table = tx.open_table(&social_posts::TABLE)?;
            let social_posts_by_received_at_table =
                tx.open_table(&social_posts_by_received_at::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;
            let social_posts_replaced_by_table = tx.open_table(&social_posts_replaced_by::TABLE)?;
            let social_posts_replaces_table = tx.open_table(&social_posts_replaces::TABLE)?;

            let (ret, cursor) = Self::paginate_table_rev(
                &social_posts_by_received_at_table,
                cursor.map(|c| (c.ts, c.seq)),
                limit,
                move |(ts, _seq), event_id| {
                    let Some(event) = Database::get_event_tx(event_id, &events_table)? else {
                        warn!(target: LOG_TARGET, %event_id, "Missing event for a post with social_post_record?!");
                        return Ok(None);
                    };
                    let author = event.author();
                    if Self::is_social_post_replaced_tx(
                        author,
                        event_id,
                        &social_posts_replaced_by_table,
                    )? {
                        return Ok(None);
                    }
                    let content_hash = event.content_hash();

                    // If event has a content state, it means content is deleted or pruned
                    if Database::get_event_content_state_tx(event_id, &events_content_state_table)?
                        .is_some()
                    {
                        return Ok(None);
                    }

                    // Get content from store
                    let Some(store_record) =
                        content_store_table.get(&content_hash)?.map(|g| g.value())
                    else {
                        return Ok(None);
                    };
                    let ContentStoreRecord(content) = store_record;

                    let Ok(social_post) = content.deserialize_cbor::<content_kind::SocialPost>()
                    else {
                        debug!(target: LOG_TARGET, %event_id, "Content invalid");
                        return Ok(None);
                    };

                    let reply_count = Self::social_post_reply_count_tx(
                        author,
                        event_id,
                        &social_posts_table,
                        &social_posts_replaces_table,
                    )?;

                    let social_post_record = SocialPostRecord {
                        ts,
                        author,
                        event_id,
                        reply_count,
                        reply_to: social_post.reply_to,
                        content: social_post,
                    };

                    if !filter_fn(&social_post_record) {
                        return Ok(None);
                    }

                    Ok(Some(social_post_record))
                },
            )?;

            Ok((
                ret,
                cursor.map(|(ts, seq)| ReceivedAtPaginationCursor {
                    ts,
                    seq,
                }),
            ))
        })
        .await
        .expect("Storage error")
    }

    pub async fn paginate_social_post_comments_rev(
        &self,
        post_event_id: ShortEventId,
        cursor: Option<EventPaginationCursor>,
        limit: usize,
    ) -> (
        Vec<SocialPostRecord<content_kind::SocialPost>>,
        Option<EventPaginationCursor>,
    ) {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let social_posts_tbl = tx.open_table(&social_posts::TABLE)?;
            let social_post_replies_tbl = tx.open_table(&social_posts_replies::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;
            let social_posts_replaces_table = tx.open_table(&social_posts_replaces::TABLE)?;

            let versions =
                if let Some(event) = Database::get_event_tx(post_event_id, &events_table)? {
                    Self::social_post_versions_tx(
                        event.author(),
                        post_event_id,
                        &social_posts_replaces_table,
                    )?
                } else {
                    vec![post_event_id]
                };

            let mut streams = Vec::<SocialPostIndexStream<'_>>::with_capacity(versions.len());
            for version in versions {
                use std::ops::Bound;

                let upper = cursor.map_or(
                    Bound::Included((version, Timestamp::MAX, ShortEventId::MAX)),
                    |cursor| Bound::Excluded((version, cursor.ts, cursor.event_id)),
                );
                let stream = social_post_replies_tbl
                    .range((
                        Bound::Included((version, Timestamp::ZERO, ShortEventId::ZERO)),
                        upper,
                    ))?
                    .rev()
                    .map(|entry| {
                        let (key, _) = entry?;
                        let (_, ts, event_id) = key.value();
                        Ok((ts, event_id))
                    });
                streams.push(Box::new(stream));
            }

            let records = paginate_social_post_index_rev(streams, limit, |ts, event_id| {
                Self::social_post_record_by_id_tx(
                    event_id,
                    ts,
                    &events_table,
                    &social_posts_tbl,
                    &events_content_state_table,
                    &content_store_table,
                    &social_posts_replaces_table,
                )
            })?;
            let cursor = records.last().map(|record| EventPaginationCursor {
                ts: record.ts,
                event_id: record.event_id,
            });

            Ok((records, cursor))
        })
        .await
        .expect("Storage error")
    }

    pub async fn paginate_social_post_reactions_rev(
        &self,
        post_event_id: ShortEventId,
        cursor: Option<EventPaginationCursor>,
        limit: usize,
    ) -> (
        Vec<SocialPostRecord<content_kind::SocialPost>>,
        Option<EventPaginationCursor>,
    ) {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let social_posts_tbl = tx.open_table(&social_posts::TABLE)?;
            let social_post_reactions_tbl = tx.open_table(&social_posts_reactions::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;
            let social_posts_replaces_table = tx.open_table(&social_posts_replaces::TABLE)?;

            let versions =
                if let Some(event) = Database::get_event_tx(post_event_id, &events_table)? {
                    Self::social_post_versions_tx(
                        event.author(),
                        post_event_id,
                        &social_posts_replaces_table,
                    )?
                } else {
                    vec![post_event_id]
                };

            let mut streams = Vec::<SocialPostIndexStream<'_>>::with_capacity(versions.len());
            for version in versions {
                use std::ops::Bound;

                let upper = cursor.map_or(
                    Bound::Included((version, Timestamp::MAX, ShortEventId::MAX)),
                    |cursor| Bound::Excluded((version, cursor.ts, cursor.event_id)),
                );
                let stream = social_post_reactions_tbl
                    .range((
                        Bound::Included((version, Timestamp::ZERO, ShortEventId::ZERO)),
                        upper,
                    ))?
                    .rev()
                    .map(|entry| {
                        let (key, _) = entry?;
                        let (_, ts, event_id) = key.value();
                        Ok((ts, event_id))
                    });
                streams.push(Box::new(stream));
            }

            let records = paginate_social_post_index_rev(streams, limit, |ts, event_id| {
                Self::social_post_record_by_id_tx(
                    event_id,
                    ts,
                    &events_table,
                    &social_posts_tbl,
                    &events_content_state_table,
                    &content_store_table,
                    &social_posts_replaces_table,
                )
            })?;
            let cursor = records.last().map(|record| EventPaginationCursor {
                ts: record.ts,
                event_id: record.event_id,
            });

            Ok((records, cursor))
        })
        .await
        .expect("Storage error")
    }

    pub async fn get_posts_by_id(
        &self,
        post_ids: impl Iterator<Item = ShortEventId>,
    ) -> HashMap<ShortEventId, SocialPostRecord<content_kind::SocialPost>> {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let social_posts_table = tx.open_table(&social_posts::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;
            let social_posts_replaces_table = tx.open_table(&social_posts_replaces::TABLE)?;
            let social_posts_replaced_by_table = tx.open_table(&social_posts_replaced_by::TABLE)?;

            let mut ret = HashMap::new();

            for requested_event_id in post_ids {
                let event_id = if let Some(event) =
                    Database::get_event_tx(requested_event_id, &events_table)?
                {
                    Self::latest_social_post_version_tx(
                        event.author(),
                        requested_event_id,
                        &social_posts_replaced_by_table,
                    )?
                } else {
                    requested_event_id
                };

                let Some((social_post, event, _social_post_record)) =
                    Self::get_social_post_record_tx(
                        &events_table,
                        &social_posts_table,
                        &events_content_state_table,
                        &content_store_table,
                        event_id,
                    )?
                else {
                    continue;
                };

                ret.insert(
                    requested_event_id,
                    SocialPostRecord {
                        ts: event.timestamp(),
                        author: event.author(),
                        event_id,
                        reply_count: Self::social_post_reply_count_tx(
                            event.author(),
                            event_id,
                            &social_posts_table,
                            &social_posts_replaces_table,
                        )?,
                        reply_to: social_post.reply_to,
                        content: social_post,
                    },
                );
            }

            Ok(ret)
        })
        .await
        .expect("Storage error")
    }
    /// Get all persona tags used by an identity, with usage counts > 0.
    pub async fn get_persona_tags_for_id(&self, id: RostraId) -> BTreeSet<PersonaTag> {
        self.read_with(|tx| {
            let social_posts_by_time_table = tx.open_table(&social_posts_by_time::TABLE)?;
            let events_table = tx.open_table(&events::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;

            let mut tags = BTreeSet::new();

            // Scan posts by this author and collect all persona tags
            for entry in social_posts_by_time_table.range(..)?.rev() {
                let entry = entry?;
                let (_ts, event_id) = entry.0.value();

                let Some(event) = Database::get_event_tx(event_id, &events_table)? else {
                    continue;
                };

                if event.author() != id {
                    continue;
                }

                let content_hash = event.content_hash();

                if Database::get_event_content_state_tx(event_id, &events_content_state_table)?
                    .is_some()
                {
                    continue;
                }

                let Some(store_record) = content_store_table.get(&content_hash)?.map(|g| g.value())
                else {
                    continue;
                };
                let crate::event::ContentStoreRecord(content) = store_record;

                if let Ok(social_post) = content.deserialize_cbor::<content_kind::SocialPost>() {
                    tags.extend(social_post.persona_tags());
                }

                // Limit scan to avoid excessive reads; 500 posts is enough
                // to discover tags
                if 500 < tags.len() {
                    break;
                }
            }

            Ok(tags)
        })
        .await
        .expect("Storage error")
    }

    pub async fn get_personas_for_id(&self, id: RostraId) -> BTreeMap<PersonaId, String> {
        self.read_with(|tx| {
            let personas = tx.open_table(&tables::ids_personas::TABLE)?;

            // Default predefined personas
            let mut ret = BTreeMap::from([
                (PersonaId(0), "Personal".into()),
                (PersonaId(1), "Professional".into()),
                (PersonaId(2), "Civic".into()),
            ]);

            for record in personas.range(&(id, PersonaId::MIN)..=&(id, PersonaId::MAX))? {
                let (k, v) = record?;
                ret.insert(k.value().1, v.value().display_name);
            }

            Ok(ret)
        })
        .await
        .expect("Storage error")
    }

    pub async fn get_personas(
        &self,
        iter: impl Iterator<Item = (RostraId, PersonaId)>,
    ) -> BTreeMap<(RostraId, PersonaId), String> {
        self.read_with(|tx| {
            let personas = tx.open_table(&tables::ids_personas::TABLE)?;

            // Default predefined personas
            let default_personas: BTreeMap<PersonaId, String> = BTreeMap::from([
                (PersonaId(0), "Personal".into()),
                (PersonaId(1), "Professional".into()),
                (PersonaId(2), "Civic".into()),
            ]);

            let mut ret = BTreeMap::new();
            for (rostra_id, persona_id) in iter {
                if let Some(record) = personas.get(&(rostra_id, persona_id))? {
                    ret.insert((rostra_id, persona_id), record.value().display_name);
                } else {
                    if let Some(d) = default_personas.get(&persona_id) {
                        ret.insert((rostra_id, persona_id), d.clone());
                    }
                }
            }
            Ok(ret)
        })
        .await
        .expect("Storage error")
    }

    pub async fn get_social_post(
        &self,
        event_id: ShortEventId,
    ) -> Option<SocialPostRecord<content_kind::SocialPost>> {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let social_posts_table = tx.open_table(&social_posts::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;
            let social_posts_replaces_table = tx.open_table(&social_posts_replaces::TABLE)?;
            let social_posts_replaced_by_table = tx.open_table(&social_posts_replaced_by::TABLE)?;

            let event_id = if let Some(event) = Database::get_event_tx(event_id, &events_table)? {
                Self::latest_social_post_version_tx(
                    event.author(),
                    event_id,
                    &social_posts_replaced_by_table,
                )?
            } else {
                event_id
            };

            let Some((social_post, event, _social_post_record)) = Self::get_social_post_record_tx(
                &events_table,
                &social_posts_table,
                &events_content_state_table,
                &content_store_table,
                event_id,
            )?
            else {
                return Ok(None);
            };

            if event.is_delete_parent_aux_content_set()
                && social_post
                    .djot_content
                    .as_deref()
                    .is_none_or(|text| text.trim().is_empty())
            {
                return Ok(None);
            }

            Ok(Some(SocialPostRecord {
                ts: event.timestamp(),
                author: event.author(),
                event_id,
                reply_count: Self::social_post_reply_count_tx(
                    event.author(),
                    event_id,
                    &social_posts_table,
                    &social_posts_replaces_table,
                )?,
                reply_to: social_post.reply_to,
                content: social_post,
            }))
        })
        .await
        .expect("Storage error")
    }

    pub(crate) fn get_social_post_record_tx(
        events_table: &impl events::ReadableTable,
        social_posts_table: &impl social_posts::ReadableTable,
        events_content_state_table: &impl events_content_state::ReadableTable,
        content_store_table: &impl content_store::ReadableTable,
        event_id: ShortEventId,
    ) -> DbResult<Option<(SocialPost, crate::EventRecord, crate::SocialPostRecord)>> {
        // Get event first to find content_hash
        let Some(event) = Database::get_event_tx(event_id, events_table)? else {
            warn!(target: LOG_TARGET, %event_id, "Missing event for a post with social_post_record?!");
            return Ok(None);
        };
        let content_hash = event.content_hash();

        // If event has a content state, it means content is deleted or pruned
        if Database::get_event_content_state_tx(event_id, events_content_state_table)?.is_some() {
            return Ok(None);
        }

        // Look up content from store
        let Some(store_record) = content_store_table.get(&content_hash)?.map(|g| g.value()) else {
            return Ok(None);
        };

        let ContentStoreRecord(content) = store_record;

        let Ok(social_post) = content.deserialize_cbor::<content_kind::SocialPost>() else {
            debug!(target: LOG_TARGET, %event_id, "Content invalid");
            return Ok(None);
        };
        let social_post_record =
            Database::get_social_post_tx(event_id, social_posts_table)?.unwrap_or_default();
        Ok(Some((social_post, event, social_post_record)))
    }

    /// Check if a post is a self-mention (mentions the local user).
    ///
    /// Returns `true` if the post with the given event_id is recorded in
    /// the `social_posts_self_mention` table, meaning it contains an @mention
    /// of the local user.
    pub async fn is_self_mention(&self, event_id: ShortEventId) -> bool {
        self.read_with(|tx| {
            let self_mention_table = tx.open_table(&crate::social_posts_self_mention::TABLE)?;
            Ok(self_mention_table.get(&event_id)?.is_some())
        })
        .await
        .unwrap_or(false)
    }

    /// Get the set of all event IDs that are self-mentions.
    ///
    /// Returns a HashSet of ShortEventIds for posts that mention the local
    /// user. Used for efficient filtering in notification queries.
    pub async fn get_self_mentions(&self) -> std::collections::HashSet<ShortEventId> {
        self.read_with(|tx| {
            let self_mention_table = tx.open_table(&crate::social_posts_self_mention::TABLE)?;
            let mut mentions = std::collections::HashSet::new();
            for entry in self_mention_table.range(..)? {
                let (key, _) = entry?;
                mentions.insert(key.value());
            }
            Ok(mentions)
        })
        .await
        .unwrap_or_default()
    }

    /// Get the cursor of the most recently received shoutbox post.
    ///
    /// Used for tracking "last seen" shoutbox position.
    pub async fn get_latest_shoutbox_received_at_cursor(
        &self,
    ) -> Option<ReceivedAtPaginationCursor> {
        self.read_with(|tx| {
            let shoutbox_by_received_at_table =
                tx.open_table(&shoutbox_posts_by_received_at::TABLE)?;

            // Get the last (most recent) entry in the table
            if let Some(entry) = shoutbox_by_received_at_table.last()? {
                let (ts, seq) = entry.0.value();
                Ok(Some(ReceivedAtPaginationCursor { ts, seq }))
            } else {
                Ok(None)
            }
        })
        .await
        .expect("Storage error")
    }

    /// Paginate shoutbox posts ordered by when we received them (reverse -
    /// newest first).
    ///
    /// Unlike social posts, shoutbox posts are not filtered - all posts are
    /// shown.
    pub async fn paginate_shoutbox_posts_by_received_at_rev(
        &self,
        cursor: Option<ReceivedAtPaginationCursor>,
        limit: usize,
    ) -> (Vec<ShoutboxPostRecord>, Option<ReceivedAtPaginationCursor>) {
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let shoutbox_by_received_at_table =
                tx.open_table(&shoutbox_posts_by_received_at::TABLE)?;
            let events_content_state_table = tx.open_table(&events_content_state::TABLE)?;
            let content_store_table = tx.open_table(&content_store::TABLE)?;

            let (ret, cursor) = Self::paginate_table_rev(
                &shoutbox_by_received_at_table,
                cursor.map(|c| (c.ts, c.seq)),
                limit,
                move |(ts, _seq), event_id| {
                    let Some(event) = Database::get_event_tx(event_id, &events_table)? else {
                        warn!(target: LOG_TARGET, %event_id, "Missing event for shoutbox post");
                        return Ok(None);
                    };
                    let content_hash = event.content_hash();

                    // If event has a content state, it means content is deleted
                    // or pruned
                    if Database::get_event_content_state_tx(event_id, &events_content_state_table)?
                        .is_some()
                    {
                        return Ok(None);
                    }

                    // Get content from store
                    let Some(store_record) =
                        content_store_table.get(&content_hash)?.map(|g| g.value())
                    else {
                        return Ok(None);
                    };
                    let ContentStoreRecord(content) = store_record;

                    let Ok(shoutbox) = content.deserialize_cbor::<content_kind::Shoutbox>() else {
                        debug!(target: LOG_TARGET, %event_id, "Shoutbox content invalid");
                        return Ok(None);
                    };

                    Ok(Some(ShoutboxPostRecord {
                        received_ts: ts,
                        author: event.author(),
                        event_id,
                        content: shoutbox,
                    }))
                },
            )?;

            Ok((
                ret,
                cursor.map(|(ts, seq)| ReceivedAtPaginationCursor { ts, seq }),
            ))
        })
        .await
        .expect("Storage error")
    }

    /// Count shoutbox posts from other authors received after the given cursor.
    ///
    /// Used for counting unread shoutbox messages.
    pub async fn count_shoutbox_posts_since(
        &self,
        cursor: Option<ReceivedAtPaginationCursor>,
        own_id: RostraId,
        limit: usize,
    ) -> usize {
        if limit == 0 {
            return 0;
        }
        self.read_with(|tx| {
            let events_table = tx.open_table(&events::TABLE)?;
            let shoutbox_by_received_at_table =
                tx.open_table(&shoutbox_posts_by_received_at::TABLE)?;

            // Use cursor.next() to start AFTER the cursor
            let start = cursor.map(|c| c.next());
            let mut count = 0;

            for entry in if let Some(start) = start {
                shoutbox_by_received_at_table.range(&(start.ts, start.seq)..)?
            } else {
                shoutbox_by_received_at_table.range(..)?
            } {
                let (_, event_id) = entry?;
                let Some(event) = Self::get_event_tx(event_id.value_try()?, &events_table)? else {
                    continue;
                };
                if event.author() == own_id {
                    continue;
                }
                count += 1;
                if limit <= count {
                    break;
                }
            }

            Ok(count)
        })
        .await
        .expect("Storage error")
    }
}
