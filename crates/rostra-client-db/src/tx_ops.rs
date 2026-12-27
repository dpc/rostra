use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use ids::{IdsFollowersRecord, IdsUnfollowedRecord};
use itertools::Itertools as _;
use rand::{Rng as _, RngExt as _};
use redb::StorageError;
use redb_bincode::{ReadableTable, Table};
use rostra_core::event::{
    EventContentRaw, EventExt as _, VerifiedEvent, VerifiedEventContent, content_kind,
};
use rostra_core::id::{RostraId, ToShort as _};
use rostra_core::{ContentHash, ExternalEventId, ShortEventId, Timestamp};
use snafu::OptionExt as _;
use tables::EventRecord;
use tables::event::{
    ContentStoreRecord, EventContentResult, EventContentState, EventsMissingRecord,
};
use tables::ids::IdsFolloweesRecord;
use tracing::debug;

use super::event_order::EventOrder;
use super::id_self::IdSelfAccountRecord;
use super::{
    Database, DbError, DbResult, EventsHeadsTableRecord, InsertEventOutcome, content_rc,
    content_store, events, events_by_time, events_content_state, events_heads, events_missing,
    events_self, get_first_in_range, get_last_in_range, ids, ids_follow_events, ids_followees,
    ids_followers, ids_self, tables,
};
use crate::{
    IdSocialProfileRecord, IdsDataUsageRecord, LOG_TARGET, Latest, LatestEventValue,
    SocialPostRecord, WotData, events_content_missing, ids_data_usage, ids_full, social_posts,
    social_profiles,
};

pub(crate) trait RandomTableKey: Copy + Ord {
    fn min_key() -> Self;
    fn random_key() -> Self;
    fn max_key() -> Self;
}

impl RandomTableKey for ShortEventId {
    fn min_key() -> Self {
        Self::ZERO
    }

    fn random_key() -> Self {
        Self::random()
    }

    fn max_key() -> Self {
        Self::MAX
    }
}

impl RandomTableKey for ExternalEventId {
    fn min_key() -> Self {
        Self::new(RostraId::ZERO, ShortEventId::ZERO)
    }

    fn random_key() -> Self {
        let mut rng = rand::rng();
        let mut rostra_id = [0u8; 32];
        let mut event_id = [0u8; 16];
        rng.fill_bytes(&mut rostra_id);
        rng.fill_bytes(&mut event_id);
        Self::new(
            RostraId::from_bytes(rostra_id),
            ShortEventId::from_bytes(event_id),
        )
    }

    fn max_key() -> Self {
        Self::new(RostraId::MAX, ShortEventId::MAX)
    }
}

impl Database {
    /// Merge a direct content-deletion candidate into stored attribution.
    ///
    /// Deletion presence is monotone. Multiple direct deleters select the
    /// greatest `(event.timestamp, ShortEventId)` so delivery order cannot
    /// affect attribution.
    fn merge_deleted_by_tx(
        current: Option<ShortEventId>,
        candidate: Option<EventOrder>,
        events_table: &impl events::ReadableTable,
    ) -> DbResult<Option<ShortEventId>> {
        let Some(candidate) = candidate else {
            return Ok(current);
        };
        let Some(current_id) = current else {
            return Ok(Some(candidate.event_id()));
        };

        let current_timestamp = events_table
            .get(&current_id)?
            .map(|event| event.value().timestamp())
            .ok_or(DbError::MissingDeletionAttribution {
                event_id: current_id,
                location: snafu::location!(),
            })?;

        Ok(Some(
            EventOrder::new(current_timestamp, current_id)
                .max(candidate)
                .event_id(),
        ))
    }

    pub(crate) fn read_followees_tx(
        id: RostraId,
        ids_followees_table: &impl ids_followees::ReadableTable,
    ) -> DbResult<HashMap<RostraId, IdsFolloweesRecord>> {
        Ok(ids_followees_table
            .range((id, RostraId::ZERO)..=(id, RostraId::MAX))?
            .map(|res| res.map(|(k, v)| (k.value().1, v.value())))
            .collect::<Result<HashMap<_, _>, _>>()?)
    }
    pub(crate) fn read_followees_tx_iter(
        id: RostraId,
        ids_followees_table: &impl ids_followees::ReadableTable,
    ) -> DbResult<impl Iterator<Item = Result<(RostraId, IdsFolloweesRecord), StorageError>>> {
        Ok(ids_followees_table
            .range((id, RostraId::ZERO)..=(id, RostraId::MAX))?
            .map_ok(|(k, v)| (k.value().1, v.value())))
    }

    pub(crate) fn read_followers_tx(
        id: RostraId,
        ids_followers_table: &impl ids_followers::ReadableTable,
    ) -> DbResult<HashMap<RostraId, IdsFollowersRecord>> {
        Ok(ids_followers_table
            .range((id, RostraId::ZERO)..=(id, RostraId::MAX))?
            .map(|res| res.map(|(k, v)| (k.value().1, v.value())))
            .collect::<Result<HashMap<_, _>, _>>()?)
    }

    /// Compute the web of trust data from the given direct followees.
    ///
    /// The WoT includes:
    /// - Direct followees (passed in)
    /// - Extended followees: followees of direct followees, excluding those
    ///   already in direct followees
    pub(crate) fn compute_wot_tx(
        self_id: RostraId,
        direct_followees: &HashMap<RostraId, IdsFolloweesRecord>,
        ids_followees_table: &impl ids_followees::ReadableTable,
    ) -> DbResult<WotData> {
        let mut extended = HashSet::new();

        for followee_id in direct_followees.keys() {
            // Get the followees of this followee
            for result in Self::read_followees_tx_iter(*followee_id, ids_followees_table)? {
                let (ext_id, _record) = result?;
                // Don't include self or direct followees in extended
                if ext_id != self_id && !direct_followees.contains_key(&ext_id) {
                    extended.insert(ext_id);
                }
            }
        }

        Ok(WotData {
            followees: direct_followees.clone(),
            extended,
        })
    }

    pub(crate) fn insert_self_event_id_tx(
        event_id: impl Into<rostra_core::ShortEventId>,
        events_self_table: &mut events_self::Table,
    ) -> DbResult<()> {
        events_self_table.insert(&event_id.into(), &())?;
        Ok(())
    }

    /// Insert an event and perform all DAG accounting.
    ///
    /// This function handles event insertion and related bookkeeping:
    ///
    /// 1. **Identity tracking**: Records the author's full RostraId
    /// 2. **DAG structure**: Resolves author-scoped parents, updates heads, and
    ///    handles missing parent references
    /// 3. **Content tracking**:
    ///    - Non-deleted content increments RC in `content_rc`
    ///    - Nonempty content is marked `Missing` in `events_content_state`
    ///    - If missing content is not in `content_store`, adds it to
    ///      `events_content_missing`
    ///    - Content that starts Deleted skips RC and Missing and is accounted
    ///      directly as total and deleted usage
    /// 4. **Deletion handling**: If event is a delete, marks its target Deleted
    ///
    /// **Important**: This function does NOT process content side effects (like
    /// incrementing reply counts). That happens in `process_event_content_tx`.
    /// The `Missing` marker ensures content processing is idempotent - it
    /// can be called multiple times for the same event without duplicate
    /// effects.
    ///
    /// Returns [`InsertEventOutcome`] indicating if the event was newly
    /// inserted or already present, along with metadata about the
    /// insertion.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_event_tx(
        event: VerifiedEvent,
        schedule_payload: bool,
        ids_full_t: &mut ids_full::Table,
        events_table: &mut events::Table,
        events_missing_table: &mut events_missing::Table,
        events_heads_table: &mut events_heads::Table,
        events_by_time_table: &mut events_by_time::Table,
        events_content_state_table: &mut events_content_state::Table,
        content_store_table: &mut content_store::Table,
        content_rc_table: &mut content_rc::Table,
        events_content_missing_table: &mut events_content_missing::Table,
        mut ids_data_usage_table: Option<&mut ids_data_usage::Table>,
    ) -> DbResult<InsertEventOutcome> {
        let author = event.author();
        let event_id = event.event_id.to_short();

        ids_full_t.register(author)?;

        if events_table.get(&event_id)?.is_some() {
            return Ok(InsertEventOutcome::AlreadyPresent);
        }

        let (was_missing, is_deleted) = match events_missing_table
            .remove(&(author, event_id))?
            .map(|g| g.value())
        {
            Some(prev_missing) => {
                // If the missing was marked as deleted, we'll record it.
                (
                    true,
                    if let Some(deleted_by) = prev_missing.deleted_by {
                        events_content_state_table
                            .insert(&event_id, &EventContentState::Deleted { deleted_by })?;
                        true
                    } else {
                        false
                    },
                )
            }
            _ => {
                // Since nothing was expecting this event yet, it must be a
                // "head".
                events_heads_table.insert(&(author, event_id), &EventsHeadsTableRecord)?;
                (false, false)
            }
        };

        // When both parents point at same thing, process only one: one that can
        // be responsible for deletion.
        let parent_ids = if event.parent_aux() == event.parent_prev() {
            vec![(event.parent_aux(), true)]
        } else {
            vec![(event.parent_aux(), true), (event.parent_prev(), false)]
        };

        let mut deleted_parent = None;

        let mut reverted_parent_content: Option<EventContentRaw> = None;
        let mut missing_parents = vec![];

        for (parent_id, parent_is_aux) in parent_ids {
            let Some(parent_id) = parent_id else {
                continue;
            };

            let parent_event = events_table
                .get(&parent_id)?
                .map(|r| r.value())
                .filter(|parent| parent.author() == author);
            if let Some(parent_event_record) = parent_event {
                if event.is_delete_parent_aux_content_set() && parent_is_aux {
                    deleted_parent = Some(parent_id);

                    let parent_content_hash = parent_event_record.content_hash();
                    let old_state = events_content_state_table
                        .get(&parent_id)?
                        .map(|state| state.value());
                    let deleted_by = Self::merge_deleted_by_tx(
                        match old_state {
                            Some(EventContentState::Deleted { deleted_by }) => Some(deleted_by),
                            _ => None,
                        },
                        Some(EventOrder::new(event.timestamp(), event_id)),
                        events_table,
                    )?
                    .expect("a direct deletion candidate always produces attribution");
                    events_content_state_table
                        .insert(&parent_id, &EventContentState::Deleted { deleted_by })?;

                    if let Some(EventContentState::Missing {
                        next_fetch_attempt, ..
                    }) = old_state
                    {
                        events_content_missing_table.remove(&(next_fetch_attempt, parent_id))?;
                    }

                    // Decrement RC unless already decremented
                    // (Deleted/Pruned/Invalid all decrement RC on transition).
                    let rc_already_decremented = matches!(
                        old_state,
                        Some(
                            EventContentState::Deleted { .. }
                                | EventContentState::Pruned
                                | EventContentState::Invalid
                        )
                    );

                    if old_state.is_none() {
                        // Only processed content applied projections. Bytes in
                        // the shared store can also belong to an unprocessed
                        // Missing event.
                        if let Some(ContentStoreRecord(cow)) = content_store_table
                            .get(&parent_content_hash)?
                            .map(|g| g.value())
                        {
                            reverted_parent_content = Some(cow.into_owned());
                        }
                    }
                    if !rc_already_decremented {
                        // Decrement RC for the deleted content
                        Database::decrement_content_rc_tx(parent_content_hash, content_rc_table)?;
                    }

                    // Track payload deletion for the parent's author.
                    // Already-Deleted is skipped (no bucket change), but
                    // Pruned/Invalid → Deleted and Missing/Processed →
                    // Deleted all need tracking.
                    if !matches!(old_state, Some(EventContentState::Deleted { .. })) {
                        if let Some(ref mut usage_table) = ids_data_usage_table {
                            let parent_author = parent_event_record.author();
                            Database::track_payload_deletion_tx(
                                parent_author,
                                parent_event_record.content_len(),
                                old_state.as_ref(),
                                usage_table,
                            )?;
                        }
                    }
                }
            } else {
                // We do not have this parent yet, so we mark it as missing
                let old_deleted_by = events_missing_table
                    .get(&(author, parent_id))?
                    .and_then(|record| record.value().deleted_by);
                let deleted_by = Self::merge_deleted_by_tx(
                    old_deleted_by,
                    (event.is_delete_parent_aux_content_set() && parent_is_aux)
                        .then_some(EventOrder::new(event.timestamp(), event_id)),
                    events_table,
                )?;
                events_missing_table
                    .insert(&(author, parent_id), &EventsMissingRecord { deleted_by })?;
                missing_parents.push(parent_id);
            }
            // If the event was considered a "head", it shouldn't as it has a
            // child.
            events_heads_table.remove(&(author, parent_id))?;
        }

        events_table.insert(
            &event_id,
            &EventRecord {
                signed: event.into(),
            },
        )?;
        events_by_time_table.insert(&(event.timestamp(), event_id), &())?;

        // Track metadata for this event
        if let Some(ref mut usage_table) = ids_data_usage_table {
            Database::track_new_event_tx(author, usage_table)?;
        }

        // Handle content RC and state for this event.
        let content_hash = event.content_hash();
        if is_deleted {
            if let Some(ref mut usage_table) = ids_data_usage_table {
                Database::track_new_deleted_payload_tx(author, event.content_len(), usage_table)?;
            }
        } else {
            // Increment RC for the content hash (including empty content)
            Database::increment_content_rc_tx(content_hash, content_rc_table)?;

            // Track new payload (starts as missing)
            if let Some(ref mut usage_table) = ids_data_usage_table {
                Database::track_new_payload_tx(author, event.content_len(), usage_table)?;
            }

            if 0 < event.content_len() {
                // Regular content: mark as Missing, check content_missing
                events_content_state_table.insert(
                    &event_id,
                    &EventContentState::Missing {
                        last_fetch_attempt: None,
                        fetch_attempt_count: 0,
                        next_fetch_attempt: Timestamp::ZERO,
                    },
                )?;

                if schedule_payload && content_store_table.get(&content_hash)?.is_none() {
                    events_content_missing_table.insert(&(Timestamp::ZERO, event_id), &())?;
                }
            } else {
                // Empty content: store it immediately, go straight to
                // "processed"
                if content_store_table.get(&content_hash)?.is_none() {
                    content_store_table.insert(
                        &content_hash,
                        &ContentStoreRecord(Cow::Owned(EventContentRaw::new(vec![]))),
                    )?;
                }
                // Move from missing to current (was tracked as missing above)
                if let Some(ref mut usage_table) = ids_data_usage_table {
                    Database::track_payload_processed_tx(author, event.content_len(), usage_table)?;
                }
            }
        }

        Ok(InsertEventOutcome::Inserted {
            was_missing,
            is_deleted,
            deleted_parent,
            reverted_parent_content,
            missing_parents,
        }
        .validate())
    }

    /// Check if we should process content for this event.
    ///
    /// This function ensures idempotent content processing by checking the
    /// event's state in `events_content_state`:
    ///
    /// - **`Missing`** → `true`: Event was inserted but content hasn't been
    ///   processed yet. Side effects should be applied.
    /// - **No entry** → `false`: Content was already processed. Returning false
    ///   prevents duplicate side effects (e.g., incrementing reply_count
    ///   twice).
    /// - **`Deleted`/`Pruned`** → `false`: Ordinary processing is unwanted. The
    ///   caller may separately derive immutable replacement metadata from an
    ///   eligible Deleted social-post edit.
    ///
    /// After processing content, callers should remove the `Missing` marker
    /// from `events_content_state` to indicate processing is complete.
    pub(crate) fn can_insert_event_content_tx(
        VerifiedEventContent { event, .. }: &VerifiedEventContent,
        events_content_state_table: &impl events_content_state::ReadableTable,
    ) -> DbResult<bool> {
        let event_id = event.event_id.to_short();

        // Check content state
        if let Some(state) = events_content_state_table
            .get(&event_id)?
            .map(|g| g.value())
        {
            match state {
                EventContentState::Missing { .. } => {
                    // Content not yet processed, can insert
                    return Ok(true);
                }
                EventContentState::Deleted { .. }
                | EventContentState::Pruned
                | EventContentState::Invalid => {
                    // Content deleted, pruned, or invalid — cannot insert
                    return Ok(false);
                }
            }
        }

        // No state means content was already processed (came with event or
        // processed earlier) Return false to skip reprocessing
        Ok(false)
    }

    /// Mark an event's content as pruned.
    ///
    /// In the new model, RC was incremented when the event was inserted,
    /// so we decrement it here (unless already deleted/pruned).
    pub(crate) fn prune_event_content_tx(
        event_id: impl Into<ShortEventId>,
        content_hash: ContentHash,
        events_content_state_table: &mut events_content_state::Table,
        content_rc_table: &mut content_rc::Table,
        events_content_missing_table: &mut events_content_missing::Table,
        data_usage_info: Option<(RostraId, u32, &mut ids_data_usage::Table)>,
    ) -> DbResult<bool> {
        let event_id = event_id.into();

        // Check current state - if already deleted or pruned, handle
        // appropriately
        let old_state = events_content_state_table
            .get(&event_id)?
            .map(|g| g.value());

        match old_state {
            Some(EventContentState::Deleted { .. }) => {
                // Already deleted, can't prune
                return Ok(false);
            }
            Some(EventContentState::Invalid) => {
                // Already invalid (RC already decremented), can't prune
                return Ok(false);
            }
            Some(EventContentState::Pruned) => {
                // Already pruned, nothing to do
                return Ok(true);
            }
            Some(EventContentState::Missing { .. }) | None => {
                // Can proceed to prune
            }
        }

        // Not yet deleted/pruned - decrement RC and mark as pruned
        Database::decrement_content_rc_tx(content_hash, content_rc_table)?;

        // Track payload pruning
        if let Some((author, content_len, usage_table)) = data_usage_info {
            Database::track_payload_pruning_tx(
                author,
                content_len,
                old_state.as_ref(),
                usage_table,
            )?;
        }

        events_content_state_table.insert(&event_id, &EventContentState::Pruned)?;
        if let Some(EventContentState::Missing {
            next_fetch_attempt, ..
        }) = old_state
        {
            events_content_missing_table.remove(&(next_fetch_attempt, event_id))?;
        }

        Ok(true)
    }

    pub(crate) fn get_missing_events_for_id_tx(
        author: RostraId,
        events_missing_table: &impl events_missing::ReadableTable,
    ) -> DbResult<Vec<ShortEventId>> {
        Ok(events_missing_table
            .range((author, ShortEventId::ZERO)..=(author, ShortEventId::MAX))?
            .map(|r| r.map(|(k, _v)| k.value().1))
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub(crate) fn get_ids_with_missing_events_tx(
        after: Option<RostraId>,
        limit: usize,
        events_missing_table: &impl events_missing::ReadableTable,
    ) -> DbResult<Vec<RostraId>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let start = after.map_or(std::ops::Bound::Unbounded, |author| {
            std::ops::Bound::Excluded((author, ShortEventId::MAX))
        });
        let mut authors = Vec::with_capacity(limit);

        for row in events_missing_table.range((start, std::ops::Bound::Unbounded))? {
            let author = row?.0.value().0;
            if authors.last() != Some(&author) {
                authors.push(author);
                if limit <= authors.len() {
                    break;
                }
            }
        }

        Ok(authors)
    }

    pub(crate) fn get_last_id_with_missing_events_tx(
        events_missing_table: &impl events_missing::ReadableTable,
    ) -> DbResult<Option<RostraId>> {
        Ok(events_missing_table
            .range((
                std::ops::Bound::<(RostraId, ShortEventId)>::Unbounded,
                std::ops::Bound::<(RostraId, ShortEventId)>::Unbounded,
            ))?
            .next_back()
            .transpose()?
            .map(|(key, _)| key.value().0))
    }

    pub(crate) fn get_heads_events_tx(
        author: RostraId,
        events_heads_table: &impl events_heads::ReadableTable,
    ) -> DbResult<Vec<ShortEventId>> {
        Ok(events_heads_table
            .range((author, ShortEventId::ZERO)..=(author, ShortEventId::MAX))?
            .map(|r| r.map(|(k, _v)| k.value().1))
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub(crate) fn get_ids_with_heads_tx(
        after: Option<RostraId>,
        limit: usize,
        events_heads_table: &impl events_heads::ReadableTable,
    ) -> DbResult<Vec<RostraId>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let start = after.map_or(std::ops::Bound::Unbounded, |author| {
            std::ops::Bound::Excluded((author, ShortEventId::MAX))
        });
        let mut authors = Vec::with_capacity(limit);

        for row in events_heads_table.range((start, std::ops::Bound::Unbounded))? {
            let author = row?.0.value().0;
            if authors.last() != Some(&author) {
                authors.push(author);
                if limit <= authors.len() {
                    break;
                }
            }
        }

        Ok(authors)
    }

    pub(crate) fn count_missing_events_for_id_tx(
        author: RostraId,
        events_missing_table: &impl events_missing::ReadableTable,
    ) -> DbResult<usize> {
        Ok(events_missing_table
            .range((author, ShortEventId::ZERO)..=(author, ShortEventId::MAX))?
            .count())
    }

    pub(crate) fn count_heads_events_tx(
        author: RostraId,
        events_heads_table: &impl events_heads::ReadableTable,
    ) -> DbResult<usize> {
        Ok(events_heads_table
            .range((author, ShortEventId::ZERO)..=(author, ShortEventId::MAX))?
            .count())
    }

    pub(crate) fn get_event_tx(
        event: impl Into<ShortEventId>,
        events_table: &impl events::ReadableTable,
    ) -> DbResult<Option<EventRecord>> {
        Ok(events_table.get(&event.into())?.map(|r| r.value()))
    }

    pub(crate) fn get_social_post_tx(
        event: impl Into<ShortEventId>,
        social_posts_table: &impl social_posts::ReadableTable,
    ) -> DbResult<Option<SocialPostRecord>> {
        Ok(social_posts_table.get(&event.into())?.map(|r| r.value()))
    }
    pub(crate) fn has_event_tx(
        event: impl Into<ShortEventId>,
        events_table: &impl events::ReadableTable,
    ) -> DbResult<bool> {
        Ok(events_table.get(&event.into())?.is_some())
    }

    /// Get the per-event content state (not the content itself).
    ///
    /// To get the actual content, use `get_event_content_full_tx` which also
    /// looks up the content from the content_store.
    pub(crate) fn get_event_content_state_tx(
        event: impl Into<ShortEventId>,
        events_content_state_table: &impl events_content_state::ReadableTable,
    ) -> DbResult<Option<EventContentState>> {
        Ok(events_content_state_table
            .get(&event.into())?
            .map(|r| r.value()))
    }

    /// Get the full content for an event, including looking it up from
    /// content_store.
    ///
    /// Returns:
    /// - `None` if no state recorded for this event
    /// - `Some(Present(content))` if content is available
    /// - `Some(Invalid(content))` if content was invalid
    /// - `Some(Deleted { deleted_by })` if content was deleted
    /// - `Some(Pruned)` if content was pruned
    /// - `Some(Missing)` if content is not in store
    pub(crate) fn get_event_content_full_tx(
        event_id: impl Into<ShortEventId>,
        content_hash: ContentHash,
        events_content_state_table: &impl events_content_state::ReadableTable,
        content_store_table: &impl content_store::ReadableTable,
    ) -> DbResult<Option<EventContentResult>> {
        let event_id = event_id.into();

        // Check if content is deleted or pruned
        // Check if deleted or pruned - return corresponding result
        if let Some(state) = events_content_state_table
            .get(&event_id)?
            .map(|r| r.value())
        {
            match state {
                EventContentState::Missing { .. } => {
                    // Content not yet processed - fall through to check
                    // content_store
                }
                EventContentState::Deleted { deleted_by } => {
                    return Ok(Some(EventContentResult::Deleted { deleted_by }));
                }
                EventContentState::Pruned => {
                    return Ok(Some(EventContentResult::Pruned));
                }
                EventContentState::Invalid => {
                    return Ok(Some(EventContentResult::Invalid));
                }
            }
        }

        // Not deleted/pruned/invalid - look up content from content_store
        Ok(Some(
            match content_store_table.get(&content_hash)?.map(|r| r.value()) {
                Some(ContentStoreRecord(content)) => {
                    EventContentResult::Present(content.into_owned())
                }
                None => EventContentResult::Missing,
            },
        ))
    }

    /// Check if content is available for an event.
    ///
    /// In the new model, content is available if:
    /// - Event is NOT in deleted/pruned state, AND
    /// - Content hash is in content_store
    pub(crate) fn has_event_content_tx(
        event_id: impl Into<ShortEventId>,
        content_hash: ContentHash,
        events_content_state_table: &impl events_content_state::ReadableTable,
        content_store_table: &impl content_store::ReadableTable,
    ) -> DbResult<bool> {
        let event_id = event_id.into();

        // If event has a content state, it means content is deleted or pruned
        if events_content_state_table.get(&event_id)?.is_some() {
            return Ok(false);
        }

        // Check if content is in store
        Ok(content_store_table.get(&content_hash)?.is_some())
    }

    /// Check if content is available for an event that was marked as missing.
    ///
    /// This is for cases where:
    /// - Event A was inserted but its content wasn't available yet
    /// - Later, content arrived via event B (which has the same content hash)
    /// - Now we want to check if event A can use that content
    ///
    /// In the new model, RC is managed at event insertion time, so this
    /// function doesn't touch RC. It just checks if content is available.
    ///
    /// Returns `true` if content is in store and event is not deleted/pruned.
    #[cfg(test)]
    pub(crate) fn is_content_available_for_event_tx(
        event_id: impl Into<ShortEventId>,
        content_hash: ContentHash,
        events_content_state_table: &impl events_content_state::ReadableTable,
        content_store_table: &impl content_store::ReadableTable,
    ) -> DbResult<bool> {
        let event_id = event_id.into();

        // Check event content state
        if let Some(state) = events_content_state_table
            .get(&event_id)?
            .map(|g| g.value())
        {
            match state {
                // Missing means content wasn't in store at event insertion,
                // but it might be now - check the store
                EventContentState::Missing { .. } => {}
                // Deleted, pruned, or invalid means content is not available
                EventContentState::Deleted { .. }
                | EventContentState::Pruned
                | EventContentState::Invalid => {
                    return Ok(false);
                }
            }
        }

        // Check if content is in store
        Ok(content_store_table.get(&content_hash)?.is_some())
    }

    pub(crate) fn insert_follow_tx(
        author: RostraId,
        event_order: EventOrder,
        content: content_kind::Follow,
        followees_table: &mut Table<(RostraId, RostraId), IdsFolloweesRecord>,
        followers_table: &mut Table<(RostraId, RostraId), IdsFollowersRecord>,
        follow_events_table: &mut Table<(RostraId, RostraId, Timestamp, ShortEventId), ()>,
        unfollowed_table: &mut Table<(RostraId, RostraId), IdsUnfollowedRecord>,
    ) -> DbResult<bool> {
        let followee = content.followee;
        let db_key = (author, followee);
        let epoch_boundary = unfollowed_table
            .get(&db_key)?
            .map(|record| record.value())
            .map(|record| EventOrder::new(record.ts, record.event_id));
        if epoch_boundary.is_some_and(|boundary| event_order <= boundary) {
            return Ok(false);
        }
        follow_events_table.insert(
            &(
                author,
                followee,
                event_order.timestamp(),
                event_order.event_id(),
            ),
            &(),
        )?;

        let existing = followees_table.get(&db_key)?.map(|v| v.value());
        if let Some(ref followees) = existing {
            if event_order <= EventOrder::new(followees.latest_ts, followees.latest_event_id) {
                let first_ts = Self::first_follow_ts_after_tx(
                    author,
                    followee,
                    epoch_boundary,
                    follow_events_table,
                )?
                .unwrap_or(followees.latest_ts);
                if first_ts == followees.first_ts {
                    return Ok(false);
                }
                followees_table.insert(&db_key, &followees.clone().with_first_ts(first_ts))?;
                return Ok(true);
            }
        }

        let timestamp = event_order.timestamp();
        let first_ts =
            Self::first_follow_ts_after_tx(author, followee, epoch_boundary, follow_events_table)?
                .unwrap_or(timestamp);

        let tags_selector = content.persona_tags_selector.clone();
        let selector = content.selector();
        followees_table.insert(
            &db_key,
            &IdsFolloweesRecord::new(
                timestamp,
                event_order.event_id(),
                first_ts,
                selector,
                tags_selector,
            ),
        )?;
        followers_table.insert(&(followee, author), &IdsFollowersRecord {})?;

        debug!(target: LOG_TARGET, follower = %author.to_short(), followee=%followee.to_short(), "Follow update");

        Ok(true)
    }

    #[allow(deprecated)]
    pub(crate) fn insert_unfollow_tx(
        author: RostraId,
        event_order: EventOrder,
        followee: RostraId,
        followees_table: &mut Table<(RostraId, RostraId), IdsFolloweesRecord>,
        followers_table: &mut Table<(RostraId, RostraId), IdsFollowersRecord>,
        follow_events_table: &mut Table<(RostraId, RostraId, Timestamp, ShortEventId), ()>,
        unfollowed_table: &mut Table<(RostraId, RostraId), IdsUnfollowedRecord>,
    ) -> DbResult<bool> {
        let db_key = (author, followee);
        if let Some(unfollowed) = unfollowed_table.get(&db_key)?.map(|v| v.value()) {
            if event_order <= EventOrder::new(unfollowed.ts, unfollowed.event_id) {
                return Ok(false);
            }
        }

        unfollowed_table.insert(
            &db_key,
            &IdsUnfollowedRecord {
                ts: event_order.timestamp(),
                event_id: event_order.event_id(),
            },
        )?;
        Self::prune_follow_events_through_tx(author, followee, event_order, follow_events_table)?;

        let existing = followees_table.get(&db_key)?.map(|v| v.value());
        if let Some(followees) = existing {
            if event_order < EventOrder::new(followees.latest_ts, followees.latest_event_id) {
                let first_ts = Self::first_follow_ts_after_tx(
                    author,
                    followee,
                    Some(event_order),
                    follow_events_table,
                )?
                .unwrap_or(followees.latest_ts);
                followees_table.insert(&db_key, &followees.with_first_ts(first_ts))?;
                debug!(target: LOG_TARGET, follower = %author.to_short(), followee=%followee.to_short(), "Follow epoch boundary update");
                return Ok(true);
            }
        }

        followees_table.remove(&db_key)?;
        followers_table.remove(&(followee, author))?;
        debug!(target: LOG_TARGET, follower = %author.to_short(), followee=%followee.to_short(), "Unfollow update");

        Ok(true)
    }

    /// Find the earliest follow timestamp strictly after an unfollow boundary.
    fn first_follow_ts_after_tx(
        author: RostraId,
        followee: RostraId,
        boundary: Option<EventOrder>,
        follow_events_table: &impl ids_follow_events::ReadableTable,
    ) -> DbResult<Option<Timestamp>> {
        let lower = boundary
            .map(|order| (author, followee, order.timestamp(), order.event_id()))
            .unwrap_or((author, followee, Timestamp::ZERO, ShortEventId::ZERO));
        let upper = (author, followee, Timestamp::MAX, ShortEventId::MAX);

        for entry in follow_events_table.range(lower..=upper)? {
            let (key, _) = entry?;
            let (_, _, timestamp, event_id) = key.value();
            let order = EventOrder::new(timestamp, event_id);
            if boundary.is_none_or(|boundary| boundary < order) {
                return Ok(Some(timestamp));
            }
        }
        Ok(None)
    }

    /// Discard follow history that cannot belong to this or any later epoch.
    fn prune_follow_events_through_tx(
        author: RostraId,
        followee: RostraId,
        boundary: EventOrder,
        follow_events_table: &mut Table<(RostraId, RostraId, Timestamp, ShortEventId), ()>,
    ) -> DbResult<()> {
        const BATCH_SIZE: usize = 256;
        let range = (author, followee, Timestamp::ZERO, ShortEventId::ZERO)
            ..=(author, followee, boundary.timestamp(), boundary.event_id());
        loop {
            // redb does not allow mutation while a range iterator borrows the
            // table. Bound the temporary key set and resume from the beginning
            // after deleting each batch.
            let keys = follow_events_table
                .range(range.clone())?
                .take(BATCH_SIZE)
                .map(|entry| entry.map(|(key, _)| key.value()))
                .collect::<Result<Vec<_>, _>>()?;
            let len = keys.len();
            for key in keys {
                follow_events_table.remove(&key)?;
            }
            if len < BATCH_SIZE {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn insert_latest_value_tx<K, V>(
        timestamp: Timestamp,
        key: &K,
        value: V,
        table: &mut redb_bincode::Table<'_, K, Latest<V>>,
    ) -> DbResult<bool>
    where
        K: bincode::Encode + bincode::Decode<()>,
        V: bincode::Encode + bincode::Decode<()>,
        V: LatestEventValue,
    {
        let event_order = EventOrder::new(timestamp, value.event_id());
        if let Some(existing_value) = table.get(key)?.map(|v| v.value()) {
            if event_order <= EventOrder::new(existing_value.ts, existing_value.inner.event_id()) {
                return Ok(false);
            }
        }

        table.insert(
            key,
            &Latest {
                ts: timestamp,
                inner: value,
            },
        )?;

        Ok(true)
    }

    pub(crate) fn read_self_id_tx(
        id_self_table: &impl ids_self::ReadableTable,
    ) -> Result<Option<IdSelfAccountRecord>, DbError> {
        Ok(id_self_table.get(&())?.map(|v| v.value()))
    }

    pub(crate) fn write_self_id_tx(
        self_id: RostraId,
        id_self_table: &mut Table<(), IdSelfAccountRecord>,
    ) -> DbResult<IdSelfAccountRecord> {
        let id_self_record = IdSelfAccountRecord {
            rostra_id: self_id,
            iroh_secret: rand::rng().random(),
        };
        let _ = id_self_table.insert(&(), &id_self_record)?;
        Ok(id_self_record)
    }

    pub(crate) fn read_head_tx(
        self_id: RostraId,
        events_heads_table: &impl ReadableTable<(RostraId, ShortEventId), EventsHeadsTableRecord>,
    ) -> DbResult<Option<ShortEventId>> {
        Ok(events_heads_table
            .range((self_id, ShortEventId::ZERO)..=(self_id, ShortEventId::MAX))?
            .next()
            .transpose()?
            .map(|(k, _)| k.value().1))
    }

    pub(crate) fn get_heads_tx(
        self_id: RostraId,
        events_heads_table: &impl events_heads::ReadableTable,
    ) -> DbResult<HashSet<ShortEventId>> {
        Ok(events_heads_table
            .range((self_id, ShortEventId::ZERO)..=(self_id, ShortEventId::MAX))?
            .map(|r| r.map(|(k, _)| k.value().1))
            .collect::<Result<HashSet<_>, _>>()?)
    }

    pub(crate) fn get_social_profile_tx(
        id: RostraId,
        table: &impl social_profiles::ReadableTable,
    ) -> DbResult<Option<IdSocialProfileRecord>> {
        Ok(table.get(&id)?.map(|v| v.value().inner))
    }

    pub(crate) fn get_random_table_key<K, V>(
        table: &impl ReadableTable<K, V>,
    ) -> Result<Option<K>, DbError>
    where
        K: RandomTableKey + bincode::Decode<()> + bincode::Encode,
        V: bincode::Decode<()> + bincode::Encode,
    {
        let pivot = K::random_key();

        let before_pivot = K::min_key()..pivot;
        let after_pivot = pivot..=K::max_key();

        if rand::rng().random() {
            if let Some(key) = get_first_in_range(table, after_pivot)? {
                return Ok(Some(key));
            }
            return get_last_in_range(table, before_pivot);
        }

        if let Some(key) = get_last_in_range(table, before_pivot)? {
            return Ok(Some(key));
        }
        get_first_in_range(table, after_pivot)
    }

    pub(crate) fn get_random_self_event(
        events_self_table: &impl ReadableTable<ShortEventId, ()>,
    ) -> Result<Option<ShortEventId>, DbError> {
        Self::get_random_table_key(events_self_table)
    }

    pub(crate) fn read_iroh_secret_tx(
        ids_self_t: &impl ids_self::ReadableTable,
    ) -> DbResult<iroh::SecretKey> {
        let self_id = Self::read_self_id_tx(ids_self_t)?
            .expect("Must have iroh secret generated after opening");
        Ok(iroh::SecretKey::from_bytes(&self_id.iroh_secret))
    }

    /// Increment reference count for content by its hash.
    ///
    /// Called when a new event referencing this content is inserted.
    pub(crate) fn increment_content_rc_tx(
        content_hash: ContentHash,
        content_rc_table: &mut content_rc::Table,
    ) -> DbResult<u64> {
        let current_count = content_rc_table
            .get(&content_hash)?
            .map(|g| g.value_try())
            .transpose()?;
        if current_count == Some(0) {
            return crate::PayloadAccountingInvariantSnafu.fail();
        }
        let current_count = current_count.unwrap_or(0);

        let new_count = current_count.checked_add(1).context(crate::OverflowSnafu)?;
        content_rc_table.insert(&content_hash, &new_count)?;
        Ok(new_count)
    }

    /// Decrement reference count for content by its hash.
    ///
    /// Called when an event's content is deleted or pruned.
    /// Note: This does NOT remove the content from content_store - that should
    /// be done separately via garbage collection when RC reaches 0.
    pub(crate) fn decrement_content_rc_tx(
        content_hash: ContentHash,
        content_rc_table: &mut content_rc::Table,
    ) -> DbResult<u64> {
        let current_count = content_rc_table
            .get(&content_hash)?
            .map(|g| g.value_try())
            .transpose()?
            .context(crate::PayloadAccountingInvariantSnafu)?;
        let new_count = current_count.checked_sub(1).context(crate::OverflowSnafu)?;

        if new_count == 0 {
            // Count reached 0, remove the RC entry
            // (content_store cleanup is separate)
            content_rc_table.remove(&content_hash)?;
            Ok(0)
        } else {
            content_rc_table.insert(&content_hash, &new_count)?;
            Ok(new_count)
        }
    }

    /// Get the reference count for content by its hash.
    #[cfg(test)]
    pub(crate) fn get_content_rc_tx(
        content_hash: ContentHash,
        content_rc_table: &impl content_rc::ReadableTable,
    ) -> DbResult<u64> {
        Ok(content_rc_table
            .get(&content_hash)?
            .map(|g| g.value())
            .unwrap_or(0)) // Default to 0 if missing
    }

    // ========================================================================
    // Data Usage Tracking
    // ========================================================================

    /// Size of event metadata in bytes (Event struct + signature).
    /// See rostra_core::event::Event documentation.
    pub const EVENT_METADATA_SIZE: u64 = 192;

    fn get_usage_mut(
        author: RostraId,
        ids_data_usage_table: &mut ids_data_usage::Table,
    ) -> DbResult<IdsDataUsageRecord> {
        Ok(ids_data_usage_table
            .get(&author)?
            .map(|g| g.value_try())
            .transpose()?
            .unwrap_or_default())
    }

    /// Track a newly inserted event (metadata only).
    ///
    /// Called once per event in `insert_event_tx`.
    pub(crate) fn track_new_event_tx(
        author: RostraId,
        ids_data_usage_table: &mut ids_data_usage::Table,
    ) -> DbResult<()> {
        let mut usage = Self::get_usage_mut(author, ids_data_usage_table)?;

        usage.current_metadata_size = usage
            .current_metadata_size
            .checked_add(Self::EVENT_METADATA_SIZE)
            .context(crate::OverflowSnafu)?;
        usage.total_metadata_size = usage
            .total_metadata_size
            .checked_add(Self::EVENT_METADATA_SIZE)
            .context(crate::OverflowSnafu)?;
        usage.current_metadata_num = usage
            .current_metadata_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;
        usage.total_metadata_num = usage
            .total_metadata_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;

        ids_data_usage_table.insert(&author, &usage)?;
        Ok(())
    }

    /// Track a newly inserted payload (starts as missing).
    ///
    /// Called in `insert_event_tx` when an event with `content_len > 0` is
    /// inserted and not deleted. The payload is counted in total and missing
    /// until content is received and processed.
    pub(crate) fn track_new_payload_tx(
        author: RostraId,
        content_len: u32,
        ids_data_usage_table: &mut ids_data_usage::Table,
    ) -> DbResult<()> {
        let len = u64::from(content_len);
        let mut usage = Self::get_usage_mut(author, ids_data_usage_table)?;

        usage.total_content_size = usage
            .total_content_size
            .checked_add(len)
            .context(crate::OverflowSnafu)?;
        usage.total_payload_num = usage
            .total_payload_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;
        usage.missing_payload_size = usage
            .missing_payload_size
            .checked_add(len)
            .context(crate::OverflowSnafu)?;
        usage.missing_payload_num = usage
            .missing_payload_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;

        ids_data_usage_table.insert(&author, &usage)?;
        Ok(())
    }

    /// Track a newly inserted payload whose event starts in Deleted.
    ///
    /// The payload contributes directly to total and deleted usage without
    /// entering Missing or participating in reference counting.
    pub(crate) fn track_new_deleted_payload_tx(
        author: RostraId,
        content_len: u32,
        ids_data_usage_table: &mut ids_data_usage::Table,
    ) -> DbResult<()> {
        let len = u64::from(content_len);
        let mut usage = Self::get_usage_mut(author, ids_data_usage_table)?;

        usage.total_content_size = usage
            .total_content_size
            .checked_add(len)
            .context(crate::OverflowSnafu)?;
        usage.total_payload_num = usage
            .total_payload_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;
        usage.deleted_payload_size = usage
            .deleted_payload_size
            .checked_add(len)
            .context(crate::OverflowSnafu)?;
        usage.deleted_payload_num = usage
            .deleted_payload_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;

        ids_data_usage_table.insert(&author, &usage)?;
        Ok(())
    }

    /// Track a payload that has been processed (missing → current).
    ///
    /// Called in `process_event_content_tx` when content transitions from
    /// `Missing` to processed.
    pub(crate) fn track_payload_processed_tx(
        author: RostraId,
        content_len: u32,
        ids_data_usage_table: &mut ids_data_usage::Table,
    ) -> DbResult<()> {
        let len = u64::from(content_len);
        let mut usage = Self::get_usage_mut(author, ids_data_usage_table)?;

        usage.missing_payload_size = usage
            .missing_payload_size
            .checked_sub(len)
            .context(crate::OverflowSnafu)?;
        usage.missing_payload_num = usage
            .missing_payload_num
            .checked_sub(1)
            .context(crate::OverflowSnafu)?;
        usage.current_content_size = usage
            .current_content_size
            .checked_add(len)
            .context(crate::OverflowSnafu)?;
        usage.current_payload_num = usage
            .current_payload_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;

        ids_data_usage_table.insert(&author, &usage)?;
        Ok(())
    }

    /// Track a payload that failed validation (missing → invalid).
    ///
    /// Called in `process_event_content_tx` when content fails deserialization.
    pub(crate) fn track_payload_invalid_tx(
        author: RostraId,
        content_len: u32,
        ids_data_usage_table: &mut ids_data_usage::Table,
    ) -> DbResult<()> {
        let len = u64::from(content_len);
        let mut usage = Self::get_usage_mut(author, ids_data_usage_table)?;

        usage.missing_payload_size = usage
            .missing_payload_size
            .checked_sub(len)
            .context(crate::OverflowSnafu)?;
        usage.missing_payload_num = usage
            .missing_payload_num
            .checked_sub(1)
            .context(crate::OverflowSnafu)?;
        usage.invalid_payload_size = usage
            .invalid_payload_size
            .checked_add(len)
            .context(crate::OverflowSnafu)?;
        usage.invalid_payload_num = usage
            .invalid_payload_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;

        ids_data_usage_table.insert(&author, &usage)?;
        Ok(())
    }

    /// Track a payload deletion (missing/current/invalid/pruned → deleted).
    ///
    /// `old_state` determines which bucket the payload moves from:
    /// - `Some(Missing)` → moves from missing to deleted
    /// - `Some(Invalid)` → moves from invalid to deleted
    /// - `Some(Pruned)` → moves from pruned to deleted
    /// - `None` (processed) → moves from current to deleted
    pub(crate) fn track_payload_deletion_tx(
        author: RostraId,
        content_len: u32,
        old_state: Option<&EventContentState>,
        ids_data_usage_table: &mut ids_data_usage::Table,
    ) -> DbResult<()> {
        let len = u64::from(content_len);
        let mut usage = Self::get_usage_mut(author, ids_data_usage_table)?;

        match old_state {
            Some(EventContentState::Missing { .. }) => {
                usage.missing_payload_size = usage
                    .missing_payload_size
                    .checked_sub(len)
                    .context(crate::OverflowSnafu)?;
                usage.missing_payload_num = usage
                    .missing_payload_num
                    .checked_sub(1)
                    .context(crate::OverflowSnafu)?;
            }
            Some(EventContentState::Invalid) => {
                usage.invalid_payload_size = usage
                    .invalid_payload_size
                    .checked_sub(len)
                    .context(crate::OverflowSnafu)?;
                usage.invalid_payload_num = usage
                    .invalid_payload_num
                    .checked_sub(1)
                    .context(crate::OverflowSnafu)?;
            }
            Some(EventContentState::Pruned) => {
                usage.pruned_payload_size = usage
                    .pruned_payload_size
                    .checked_sub(len)
                    .context(crate::OverflowSnafu)?;
                usage.pruned_payload_num = usage
                    .pruned_payload_num
                    .checked_sub(1)
                    .context(crate::OverflowSnafu)?;
            }
            None => {
                usage.current_content_size = usage
                    .current_content_size
                    .checked_sub(len)
                    .context(crate::OverflowSnafu)?;
                usage.current_payload_num = usage
                    .current_payload_num
                    .checked_sub(1)
                    .context(crate::OverflowSnafu)?;
            }
            // Already deleted -- should not happen (caller guards against it)
            Some(EventContentState::Deleted { .. }) => {
                return crate::PayloadAccountingInvariantSnafu.fail();
            }
        }

        usage.deleted_payload_size = usage
            .deleted_payload_size
            .checked_add(len)
            .context(crate::OverflowSnafu)?;
        usage.deleted_payload_num = usage
            .deleted_payload_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;

        ids_data_usage_table.insert(&author, &usage)?;
        Ok(())
    }

    /// Track a payload pruning (missing or current → pruned).
    ///
    /// `old_state` determines which bucket the payload moves from:
    /// - `Some(Missing)` → moves from missing to pruned
    /// - `None` (processed) → moves from current to pruned
    pub(crate) fn track_payload_pruning_tx(
        author: RostraId,
        content_len: u32,
        old_state: Option<&EventContentState>,
        ids_data_usage_table: &mut ids_data_usage::Table,
    ) -> DbResult<()> {
        let len = u64::from(content_len);
        let mut usage = Self::get_usage_mut(author, ids_data_usage_table)?;

        match old_state {
            Some(EventContentState::Missing { .. }) => {
                usage.missing_payload_size = usage
                    .missing_payload_size
                    .checked_sub(len)
                    .context(crate::OverflowSnafu)?;
                usage.missing_payload_num = usage
                    .missing_payload_num
                    .checked_sub(1)
                    .context(crate::OverflowSnafu)?;
            }
            None => {
                usage.current_content_size = usage
                    .current_content_size
                    .checked_sub(len)
                    .context(crate::OverflowSnafu)?;
                usage.current_payload_num = usage
                    .current_payload_num
                    .checked_sub(1)
                    .context(crate::OverflowSnafu)?;
            }
            _ => return crate::PayloadAccountingInvariantSnafu.fail(),
        }

        usage.pruned_payload_size = usage
            .pruned_payload_size
            .checked_add(len)
            .context(crate::OverflowSnafu)?;
        usage.pruned_payload_num = usage
            .pruned_payload_num
            .checked_add(1)
            .context(crate::OverflowSnafu)?;

        ids_data_usage_table.insert(&author, &usage)?;
        Ok(())
    }

    /// Get the data usage for an identity.
    pub(crate) fn get_data_usage_tx(
        author: RostraId,
        ids_data_usage_table: &impl ids_data_usage::ReadableTable,
    ) -> DbResult<IdsDataUsageRecord> {
        Ok(ids_data_usage_table
            .get(&author)?
            .map(|g| g.value())
            .unwrap_or_default())
    }
}
