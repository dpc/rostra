mod common;

use std::collections::BTreeSet;

use common::TestServer;
use reqwest::StatusCode;
use rostra_core::ExternalEventId;
use rostra_core::event::PersonaTag;
use rostra_core::id::ToShort as _;
use scraper::{ElementRef, Html, Selector};

fn element<'a>(document: &'a Html, selector: &str) -> ElementRef<'a> {
    document
        .select(&Selector::parse(selector).unwrap())
        .next()
        .unwrap_or_else(|| panic!("missing {selector}"))
}

fn tag_values<'a>(document: &'a Html, selector: &str) -> BTreeSet<&'a str> {
    document
        .select(&Selector::parse(selector).unwrap())
        .map(|input| input.value().attr("value").unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_post_previews_before_replacing_and_can_change_tags() {
    let server = TestServer::start().await;
    let driver = server.driver();
    let (author, secret) = driver.login_new_identity().await;
    let client = server.client(author).await;
    let original_tags = BTreeSet::from([PersonaTag::new("old-tag").unwrap()]);
    let post = client
        .social_post(secret, "Original post".to_owned(), None, original_tags)
        .await
        .unwrap();
    let post_id = post.event_id.to_short();
    let edit = format!("/post/{}/{post_id}/edit", author.to_short());
    let post_id_string = post_id.to_string();
    let target = format!("post-{post_id}-{post_id}");
    let draft = "\n*Changed post*\n\nA second paragraph.";

    let focused_post = format!("#{target} .m-postView__main:not([data-href])");
    let focal_flag = "input[type=hidden][name=focal_post][value=true]";
    let response = driver.get(edit.strip_suffix("/edit").unwrap()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let permalink = Html::parse_document(&response.text().await.unwrap());
    element(&permalink, &format!("form[action='{edit}'] {focal_flag}"));

    let response = driver
        .ajax_get(&format!(
            "{edit}_cancel?post_thread_id={post_id}&focal_post=true"
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    element(
        &Html::parse_fragment(&response.text().await.unwrap()),
        &focused_post,
    );

    let response = driver
        .ajax_get(&format!("{edit}?post_thread_id={post_id}&focal_post=true"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let editor = Html::parse_fragment(&response.text().await.unwrap());
    element(
        &editor,
        &format!("form[action='{edit}_cancel'] {focal_flag}"),
    );
    element(&editor, &format!("form[method=post] {focal_flag}"));
    let preview_url = element(&editor, "form.m-inlineReply__form[method=post]")
        .value()
        .attr("action")
        .unwrap();
    assert_ne!(preview_url, edit);
    assert_eq!(
        tag_values(&editor, "input[type=hidden][name=persona_tags]"),
        BTreeSet::from(["old-tag"])
    );
    let input = [
        ("content", draft),
        ("post_thread_id", &post_id_string),
        ("post_target_id", &target),
        ("focal_post", "true"),
    ];
    let response = driver
        .ajax_post_form(
            preview_url,
            &[input.as_slice(), &[("persona_tags", "old-tag")]].concat(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let preview = Html::parse_fragment(&response.text().await.unwrap());
    element(&preview, &format!("form[action='{edit}'] {focal_flag}"));
    assert_eq!(
        element(&preview, "dialog#post-preview-dialog.-active strong")
            .text()
            .collect::<String>(),
        "Changed post"
    );
    assert_eq!(
        tag_values(&preview, "input[type=checkbox][name=persona_tags][checked]"),
        BTreeSet::from(["old-tag"])
    );
    assert_eq!(
        element(&preview, "form.o-previewDialog__form")
            .value()
            .attr("action"),
        Some(edit.as_str())
    );
    assert_eq!(
        client.db().get_social_post(post_id).await.unwrap().event_id,
        post_id
    );

    let response = driver
        .ajax_post_form(
            &edit,
            &[
                input.as_slice(),
                &[("back", "true"), ("persona_tags", "professional")],
            ]
            .concat(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let editor = Html::parse_fragment(&response.text().await.unwrap());
    element(&editor, "#post-preview-dialog:not(.-active)");
    element(&editor, &format!("form[method=post] {focal_flag}"));
    assert_eq!(
        element(&editor, "textarea[name=content]")
            .text()
            .collect::<String>(),
        draft
    );
    assert_eq!(
        tag_values(&editor, "input[type=hidden][name=persona_tags]"),
        BTreeSet::from(["professional"])
    );
    assert_eq!(
        client.db().get_social_post(post_id).await.unwrap().event_id,
        post_id
    );

    let response = driver
        .ajax_post_form(
            &edit,
            &[
                input.as_slice(),
                &[("persona_tags", "professional"), ("persona_tags", "other")],
            ]
            .concat(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let updated_page = Html::parse_fragment(&response.text().await.unwrap());
    element(&updated_page, "#post-preview-dialog:not(.-active)");
    element(&updated_page, &format!("#{target} strong"));
    element(&updated_page, &focused_post);
    let updated = client.db().get_social_post(post_id).await.unwrap();
    assert_ne!(updated.event_id, post_id);
    assert_eq!(updated.content.djot_content.as_deref(), Some(draft));
    assert_eq!(
        updated.content.persona_tags(),
        BTreeSet::from([
            PersonaTag::new("professional").unwrap(),
            PersonaTag::new("other").unwrap(),
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_comment_can_return_from_preview_and_save_without_javascript() {
    let server = TestServer::start().await;
    let driver = server.driver();
    let (author, secret) = driver.login_new_identity().await;
    let client = server.client(author).await;
    let parent = client
        .social_post(secret, "Parent post".to_owned(), None, BTreeSet::new())
        .await
        .unwrap();
    let thread = parent.event_id.to_short().to_string();
    let reply_to = ExternalEventId::new(author, parent.event_id.to_short());
    let comment = client
        .social_post(
            secret,
            "Original reply".to_owned(),
            Some(reply_to),
            BTreeSet::from([PersonaTag::new("old-comment-tag").unwrap()]),
        )
        .await
        .unwrap();
    let comment_id = comment.event_id.to_short();
    let edit = format!("/post/{}/{comment_id}/edit", author.to_short());
    let target = format!("post-{thread}-{comment_id}");
    let input = [
        ("content", "Edited *reply*"),
        ("post_thread_id", &thread),
        ("post_target_id", &target),
    ];
    let response = driver
        .post_form(
            &format!("{edit}/preview"),
            &[input.as_slice(), &[("persona_tags", "old-comment-tag")]].concat(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let preview = Html::parse_document(&response.text().await.unwrap());
    element(&preview, "main strong");
    element(&preview, "main button[name=back][value=true]");
    let action = element(&preview, "main form[method=post]:not([x-target])")
        .value()
        .attr("action")
        .unwrap();
    assert_eq!(action, edit);

    let response = driver
        .post_form(action, &[input.as_slice(), &[("back", "true")]].concat())
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let editor = Html::parse_document(&response.text().await.unwrap());
    assert_eq!(
        element(&editor, "main textarea[name=content]")
            .text()
            .collect::<String>(),
        "Edited *reply*"
    );
    assert!(tag_values(&editor, "input[type=hidden][name=persona_tags]").is_empty());
    assert_eq!(
        client
            .db()
            .get_social_post(comment_id)
            .await
            .unwrap()
            .event_id,
        comment_id
    );

    let response = driver.post_form(&format!("{edit}/preview"), &input).await;
    assert_eq!(response.status(), StatusCode::OK);
    let preview = Html::parse_document(&response.text().await.unwrap());
    assert!(tag_values(&preview, "input[type=checkbox][name=persona_tags][checked]").is_empty());

    let response = driver.post_form(action, &input).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let updated = client.db().get_social_post(comment_id).await.unwrap();
    assert_ne!(updated.event_id, comment_id);
    assert_eq!(updated.reply_to, Some(reply_to));
    assert_eq!(
        updated.content.djot_content.as_deref(),
        Some("Edited *reply*")
    );
    assert_eq!(
        updated.content.persona_tags(),
        BTreeSet::from([PersonaTag::personal()])
    );
    assert_eq!(
        response.headers()["location"],
        format!("/post/{}/{}", author.to_short(), updated.event_id)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_edit_save_keeps_the_preview_and_requires_the_requesting_sessions_signer() {
    let server = TestServer::start().await;
    let writer = server.driver();
    let reader = server.driver();
    let (author, secret) = writer.login_new_identity().await;
    reader.login_readonly(author).await;
    let client = server.client(author).await;
    let post = client
        .social_post(secret, "Original post".to_owned(), None, BTreeSet::new())
        .await
        .unwrap();
    let post_id = post.event_id.to_short();
    let edit = format!("/post/{}/{post_id}/edit", author.to_short());
    let post_id_string = post_id.to_string();
    let input = [
        ("content", "Still my *draft*"),
        ("post_thread_id", &post_id_string),
        ("post_target_id", "post-target"),
        ("persona_tags", "professional"),
    ];

    for ajax in [false, true] {
        let response = if ajax {
            reader.ajax_post_form(&edit, &input).await
        } else {
            reader.post_form(&edit, &input).await
        };
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response.text().await.unwrap();
        let preview = if ajax {
            Html::parse_fragment(&body)
        } else {
            Html::parse_document(&body)
        };
        let scope = if ajax {
            "dialog#post-preview-dialog.-active"
        } else {
            "main"
        };
        element(&preview, &format!("{scope} strong"));
        element(&preview, &format!("{scope} p[role=alert]"));
        element(&preview, &format!("{scope} button[name=back]"));
        assert_eq!(
            tag_values(&preview, "input[type=checkbox][name=persona_tags][checked]"),
            BTreeSet::from(["professional"])
        );
    }
    assert_eq!(
        client.db().get_social_post(post_id).await.unwrap().event_id,
        post_id
    );
}
