mod common;

use common::TestServer;
use rostra_client_db::Database;
use rostra_core::ShortEventId;
use rostra_core::event::content_kind::SocialProfileUpdate;
use rostra_core::event::{
    Event, EventContentKind, SocialPost, VerifiedEvent, VerifiedEventContent,
};
use rostra_core::id::{RostraIdSecretKey, ToShort as _};
use scraper::{Html, Selector};

async fn retain(
    db: &Database,
    author: RostraIdSecretKey,
    content: &impl EventContentKind,
    parent: Option<ShortEventId>,
) -> ShortEventId {
    let (event, raw) = Event::builder(content)
        .author(author.id())
        .maybe_parent_prev(parent)
        .build()
        .unwrap();
    let event = VerifiedEvent::verify_received_as_is(event.signed_by(author)).unwrap();
    let verified = VerifiedEventContent::verify(event, raw).unwrap();
    db.try_process_event_with_content(&verified).await.unwrap();
    event.event_id.to_short()
}

#[tokio::test(flavor = "multi_thread")]
async fn author_bio_stays_on_the_profile_page() {
    let server = TestServer::start().await;
    let viewer = server.driver();
    let (viewer_id, _) = viewer.login_new_identity().await;
    let client = server.client(viewer_id).await;
    let author = RostraIdSecretKey::generate();
    let author_short = author.id().to_short();
    let profile_id = retain(
        client.db(),
        author,
        &SocialProfileUpdate {
            display_name: "Maya Chen".into(),
            bio: "I build trail maps and collect odd little rocks.\n\n[Field notes](https://example.org/notes)".into(),
            avatar: None,
        },
        None,
    )
    .await;
    let post = retain(
        client.db(),
        author,
        &SocialPost::new_text(
            "The creek finally dropped enough to cross. The old footbridge is still there, and the trail on the far bank is blooming again.".into(),
            None,
            Default::default(),
        ),
        Some(profile_id),
    )
    .await;
    let permalink = format!("/post/{author_short}/{post}");
    let response = viewer.get(&permalink).await;
    assert_eq!(response.status(), 200);
    let post_page = Html::parse_document(&response.text().await.unwrap());
    for selector in [
        "#profile-summary",
        "summary[aria-label='Author profile']",
        "a[href='https://example.org/notes']",
    ] {
        assert!(
            post_page
                .select(&Selector::parse(selector).unwrap())
                .next()
                .is_none()
        );
    }

    let response = viewer.get(&format!("/profile/{author_short}")).await;
    assert_eq!(response.status(), 200);
    let profile_page = Html::parse_document(&response.text().await.unwrap());
    let bio_link = Selector::parse(
        "#profile-summary .m-profileSummary__bio a[href='https://example.org/notes']",
    )
    .unwrap();
    assert!(profile_page.select(&bio_link).next().is_some());
}
