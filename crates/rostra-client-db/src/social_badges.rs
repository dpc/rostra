//! Count social badges in one pass over the shared reception-order index.

use std::ops::Bound;

use rostra_core::event::{EventExt as _, SocialPost};

use crate::social::ReceivedAtPaginationCursor;
use crate::{
    Database, content_store, events, events_content_state, ids_followees,
    social_posts_by_received_at, social_posts_replaced_by, social_posts_self_mention,
};

/// Independent counts against the three timeline cursors.
#[derive(Default)]
pub struct SocialBadgeCounts {
    /// Posts by followed authors that match their persona selectors.
    pub following: usize,
    /// Posts from other authors.
    pub network: usize,
    /// Replies and mentions addressed to this account.
    pub notifications: usize,
}

impl Database {
    /// Count current posts after each tab's cursor, up to \`limit\` per tab.
    ///
    /// Walk the shared suffix once, skipping full post materialization and
    /// reply tallies. This may still examine the whole unread suffix when
    /// qualifying posts are sparse.
    pub async fn count_social_badges(
        &self,
        following: Option<ReceivedAtPaginationCursor>,
        network: Option<ReceivedAtPaginationCursor>,
        notifications: Option<ReceivedAtPaginationCursor>,
        limit: usize,
    ) -> SocialBadgeCounts {
        let mut counts = SocialBadgeCounts::default();
        if limit == 0 {
            return counts;
        }

        self.read_with(|tx| {
            let index = tx.open_table(&social_posts_by_received_at::TABLE)?;
            let events = tx.open_table(&events::TABLE)?;
            let states = tx.open_table(&events_content_state::TABLE)?;
            let replaced = tx.open_table(&social_posts_replaced_by::TABLE)?;
            let store = tx.open_table(&content_store::TABLE)?;
            let mentions = tx.open_table(&social_posts_self_mention::TABLE)?;
            let followees = tx.open_table(&ids_followees::TABLE)?;
            let has_followees = Self::read_followees_tx_iter(self.self_id, &followees)?
                .next()
                .transpose()?
                .is_some();
            let lowest = [following, network, notifications]
                .into_iter()
                .min()
                .flatten();
            let start = lowest.map_or(Bound::Unbounded, |c| Bound::Excluded((c.ts, c.seq)));

            for row in index.range((start, Bound::Unbounded))? {
                let (key, event_id) = row?;
                let (ts, seq) = key.value_try()?;
                let pos = ReceivedAtPaginationCursor { ts, seq };
                let eligible = |after: Option<ReceivedAtPaginationCursor>, count| {
                    count < limit && after.is_none_or(|after| pos > after)
                };
                let in_network = eligible(network, counts.network);
                let check_reply = eligible(notifications, counts.notifications);
                let check_follow = has_followees && eligible(following, counts.following);
                if !in_network && !check_reply && !check_follow {
                    continue;
                }
                let event_id = event_id.value_try()?;
                let Some(event) = Self::get_event_tx(event_id, &events)? else {
                    continue;
                };
                let author = event.author();
                if author == self.self_id
                    || Self::is_social_post_replaced_tx(author, event_id, &replaced)?
                    || states.get(&event_id)?.is_some()
                {
                    continue;
                }
                let mention = check_reply && mentions.get(&event_id)?.is_some();
                let selector = if check_follow {
                    followees.get(&(self.self_id, author))?
                } else {
                    None
                };
                if !in_network && !check_reply && selector.is_none() {
                    continue;
                }
                let key = crate::payload_admission::encode_content_hash_key(event.content_hash());
                let Some(raw) = store.as_raw().get(key.as_slice())? else {
                    continue;
                };

                // The index only contains successfully processed posts. Only
                // decode CBOR when the envelope and mention index aren't
                // enough.
                let mut matches_follow = false;
                let mut matches_notification = mention;
                if selector.is_some() || (check_reply && !mention) {
                    let fields =
                        crate::payload_admission::decode_stored_payload_after_length_guard(
                            raw.value(),
                            event.content_len(),
                            SocialPost::decode_badge_fields,
                        )?;
                    let Ok((reply_to, tags)) = fields else {
                        continue;
                    };
                    matches_notification |= check_reply
                        && reply_to.is_some_and(|target| target.rostra_id() == self.self_id);
                    if let Some(selector) = selector {
                        let selector = selector.value_try()?.effective_tags_selector();
                        matches_follow = tags.is_empty() || selector.matches_tags(&tags);
                    }
                }

                counts.following += usize::from(matches_follow);
                counts.network += usize::from(in_network);
                counts.notifications += usize::from(matches_notification);
                if (!has_followees || counts.following == limit)
                    && counts.network == limit
                    && counts.notifications == limit
                {
                    break;
                }
            }
            Ok(counts)
        })
        .await
        .expect("Storage error")
    }
}
