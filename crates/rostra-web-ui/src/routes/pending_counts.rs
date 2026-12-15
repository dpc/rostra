//! Read-only snapshots of the independent navigation badges.

use rostra_client::ClientRef;
use tower_cookies::Cookies;

use super::cookies::CookiesExt as _;
use super::unlock::session::UserSession;
use crate::UiState;

/// Stop counting at the first value rendered as 99+.
pub(super) const BADGE_COUNT_LIMIT: usize = 100;

/// Format a saturated count the same way in static badges and labels.
pub(super) fn badge_count_label(count: usize) -> String {
    if count >= BADGE_COUNT_LIMIT {
        format!("{}+", BADGE_COUNT_LIMIT - 1)
    } else {
        count.to_string()
    }
}

/// Counts for one browser's read cursors and message session.
#[derive(Default, Clone, Copy)]
pub(super) struct PendingCounts {
    /// Posts from followed authors.
    pub(super) followees: usize,
    /// Other authors' posts in the network timeline.
    pub(super) network: usize,
    /// Replies and mentions addressed to this account.
    pub(super) notifications: usize,
    /// Shouts from other authors.
    pub(super) shoutbox: usize,
    /// Unread direct messages authorized for this session.
    pub(super) messages: usize,
}

impl PendingCounts {
    /// Read badges without advancing any timeline cursor.
    pub(super) async fn read(
        state: &UiState,
        session: &UserSession,
        client: &ClientRef<'_>,
        cookies: &Cookies,
    ) -> Self {
        let mut counts = Self::read_public(client, cookies).await;
        counts.messages = super::messages::unread_count(state, session).await;
        counts
    }

    /// Read the public badges independently of direct-message authority.
    pub(super) async fn read_public(client: &ClientRef<'_>, cookies: &Cookies) -> Self {
        let id = client.rostra_id();
        let social = client
            .db()
            .count_social_badges(
                cookies.get_followees_last_seen(id),
                cookies.get_network_last_seen(id),
                cookies.get_notifications_last_seen(id),
                BADGE_COUNT_LIMIT,
            )
            .await;
        Self {
            followees: social.following,
            network: social.network,
            notifications: social.notifications,
            shoutbox: client
                .db()
                .count_shoutbox_posts_since(
                    cookies.get_shoutbox_last_seen(id),
                    id,
                    BADGE_COUNT_LIMIT,
                )
                .await,
            messages: 0,
        }
    }

    /// Seed live badges with the same counts as the server-rendered navbar.
    pub(super) fn websocket(self, on_shoutbox: bool) -> String {
        let Self {
            followees,
            network,
            notifications,
            shoutbox,
            messages,
        } = self;
        format!(
            "websocket('/updates?followees={followees}&network={network}&notifications={notifications}&shoutbox={shoutbox}&messages={messages}&on_shoutbox={on_shoutbox}')"
        )
    }
}
