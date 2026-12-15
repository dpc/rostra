mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{TestServer, UiDriver};
use futures::StreamExt as _;
use rostra_client::Client;
use rostra_core::ExternalEventId;
use rostra_core::event::{
    EventExt as _, PersonasTagsSelector, VerifiedEvent, VerifiedEventContent,
};
use rostra_core::id::{RostraIdSecretKey, ToShort as _};
use scraper::{Html, Selector};

async fn retain(viewer: &Client, author: &Client, event: VerifiedEvent) {
    let content = author.db().get_event_content(event.event_id).await.unwrap();
    let content = VerifiedEventContent::verify(event, content).unwrap();
    viewer
        .store_event_with_content(content.event_id(), &content)
        .await
        .unwrap();
}

async fn assert_badges(driver: &UiDriver, path: &str, expected: [&str; 4]) -> Html {
    let response = driver.get(path).await;
    assert_eq!(response.status(), 200, "{path}");
    let document = Html::parse_document(&response.text().await.unwrap());
    for (destination, count) in ["/following", "/network", "/notifications", "/shoutbox"]
        .into_iter()
        .zip(expected)
    {
        let selector = Selector::parse(&format!(
            "nav[aria-label=Primary] a[href='{destination}'] .o-mainBarTimeline__countBadge"
        ))
        .unwrap();
        let badge = document.select(&selector).next().unwrap();
        assert_eq!(
            badge.text().collect::<String>(),
            count,
            "{path}: {destination}"
        );
    }
    document
}

#[tokio::test(flavor = "multi_thread")]
async fn unread_badges_survive_navigation_and_only_the_visited_tab_is_cleared() {
    let server = TestServer::start().await;
    let driver = server.driver();
    let (viewer_id, viewer_secret) = driver.login_new_identity().await;
    let viewer = server.client(viewer_id).await;
    let author_secret = RostraIdSecretKey::generate();
    let author_id = author_secret.id();
    let author = server.client(author_id).await;
    viewer
        .follow(viewer_secret, author_id, PersonasTagsSelector::default())
        .await
        .unwrap();
    let root = viewer
        .social_post(viewer_secret, "My post".to_owned(), None, BTreeSet::new())
        .await
        .unwrap();
    let root_url = format!(
        "/post/{}/{}",
        viewer_id.to_short(),
        root.event_id.to_short()
    );
    let reply_to = ExternalEventId::new(viewer_id, root.event_id);
    let reply = author
        .social_post(
            author_secret,
            "First reply".to_owned(),
            Some(reply_to),
            BTreeSet::new(),
        )
        .await
        .unwrap();
    retain(&viewer, &author, reply).await;
    let shout = author
        .post_shoutbox(author_secret, "Incoming shout".to_owned())
        .await
        .unwrap();
    retain(&viewer, &author, shout).await;
    viewer
        .post_shoutbox(viewer_secret, "My shout".to_owned())
        .await
        .unwrap();

    let unread = ["1", "1", "1", "1"];
    assert_badges(&driver, "/news", unread).await;
    assert_badges(
        &driver,
        &format!("/profile/{}", author_id.to_short()),
        unread,
    )
    .await;
    assert_badges(&driver, &root_url, unread).await;
    assert_badges(&driver, "/messages", unread).await;
    assert_badges(
        &driver,
        &format!(
            "/following?ts={}&event_id={}",
            reply.event.timestamp(),
            reply.event_id.to_short()
        ),
        unread,
    )
    .await;
    let cursor = viewer
        .db()
        .get_latest_shoutbox_received_at_cursor()
        .await
        .unwrap();
    let older = assert_badges(
        &driver,
        &format!("/shoutbox?ts={}&seq={}&older=true", cursor.ts, cursor.seq),
        unread,
    )
    .await;
    let form = older
        .select(&Selector::parse("form[action='/shoutbox/post']").unwrap())
        .next()
        .unwrap();
    assert!(form.value().attr("x-target.nofocus").is_none());
    let shoutbox = assert_badges(&driver, "/shoutbox", ["1", "1", "1", ""]).await;

    // Use the URL from the page, then wait for the initial live badge update
    // before publishing another event.
    let url = shoutbox
        .select(&Selector::parse("[x-data^=\"websocket('/updates\"]").unwrap())
        .next()
        .unwrap()
        .value()
        .attr("x-data")
        .unwrap()
        .strip_prefix("websocket('")
        .unwrap()
        .strip_suffix("')")
        .unwrap();
    let mut updates = driver.updates_websocket_at(url).await;
    let initial = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = updates.next().await.unwrap().unwrap();
            if let Ok(text) = frame.into_text()
                && text.contains("badges:updated")
            {
                break text;
            }
        }
    })
    .await
    .expect("initial badge update");
    assert!(
        initial.contains("followees: 1, network: 1, notifications: 1, shoutbox: 0"),
        "{initial}"
    );

    let mention = author
        .social_post(
            author_secret,
            format!("Hello <rostra:{viewer_id}>"),
            None,
            BTreeSet::new(),
        )
        .await
        .unwrap();
    retain(&viewer, &author, mention).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = updates.next().await.unwrap().unwrap();
            if let Ok(text) = frame.into_text()
                && text.contains("followees: 2, network: 2, notifications: 2, shoutbox: 0")
            {
                break;
            }
        }
    })
    .await
    .expect("live update on top of the unread counts");

    assert_badges(&driver, "/following", ["", "2", "2", ""]).await;
    assert_badges(&driver, "/network", ["", "", "2", ""]).await;
    assert_badges(&driver, "/notifications", ["", "", "", ""]).await;
    assert_badges(&driver, "/news", ["", "", "", ""]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn network_badge_is_exact_through_99_then_shows_overflow() {
    let server = TestServer::start().await;
    let driver = server.driver();
    let (viewer_id, _) = driver.login_new_identity().await;
    let viewer = server.client(viewer_id).await;
    let author_secret = RostraIdSecretKey::generate();
    let author = server.client(author_secret.id()).await;

    for i in 1..=100 {
        let post = author
            .social_post(author_secret, format!("Post {i}"), None, BTreeSet::new())
            .await
            .unwrap();
        retain(&viewer, &author, post).await;

        match i {
            11 => {
                assert_badges(&driver, "/news", ["", "11", "", ""]).await;
            }
            99 => {
                assert_badges(&driver, "/news", ["", "99", "", ""]).await;
            }
            100 => {
                assert_badges(&driver, "/news", ["", "99+", "", ""]).await;
            }
            _ => {}
        }
    }
}
