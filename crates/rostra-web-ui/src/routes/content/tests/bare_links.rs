use scraper::{Html, Selector};

use super::super::{LinkOrigin, PostRenderExt, make_base_renderer};

async fn render(src: &str) -> Html {
    let renderer = make_base_renderer(jotup::html::tokio::Renderer::default());
    let out = renderer
        .render_post_document(src, &LinkOrigin::default())
        .await
        .unwrap();
    Html::parse_fragment(&String::from_utf8(out.into_inner()).unwrap())
}

fn anchors(doc: &Html) -> Vec<(&str, String)> {
    doc.select(&Selector::parse("a").unwrap())
        .map(|a| (a.value().attr("href").unwrap(), a.text().collect()))
        .collect()
}

#[tokio::test]
async fn links_prose_and_leaves_sentence_punctuation_outside() {
    let src = concat!(
        "See (https://en.wikipedia.org/wiki/Rust_(programming_language)), ",
        "“http://example.test/?q=a&b=x#section” and *HTTPS://ex--ample.test/a...b.* ",
        "Try http://[::1]:8080/path! *https://example.test/a...*"
    );
    let doc = render(src).await;
    let expected = [
        "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        "http://example.test/?q=a&b=x#section",
        "HTTPS://ex--ample.test/a...b",
        "http://[::1]:8080/path",
        "https://example.test/a",
    ];
    assert_eq!(anchors(&doc), expected.map(|url| (url, url.to_owned())));
    assert_eq!(
        doc.select(&Selector::parse("p").unwrap())
            .next()
            .unwrap()
            .text()
            .collect::<String>(),
        concat!(
            "See (https://en.wikipedia.org/wiki/Rust_(programming_language)), ",
            "“http://example.test/?q=a&b=x#section” and HTTPS://ex--ample.test/a...b. ",
            "Try http://[::1]:8080/path! https://example.test/a…"
        )
    );
    assert_eq!(
        doc.select(&Selector::parse("strong > a").unwrap()).count(),
        2
    );
}

#[tokio::test]
async fn preserves_existing_links_and_keeps_non_prose_literal() {
    let doc = render(concat!(
        "[*https://label.test*](https://destination.test) ",
        "<https://angle.test> [explicit](javascript:alert) ",
        "`https://inline-code.test` ![https://alt.test](https://image.test)\n\n",
        "```text\nhttps://code-block.test\n```\n\n",
        "foohttps://not-a-link.test ftp://https://other.test http://"
    ))
    .await;
    assert_eq!(
        anchors(&doc),
        [
            ("https://destination.test", "https://label.test".to_owned()),
            ("https://angle.test", "https://angle.test".to_owned()),
            ("#", "explicit".to_owned()),
        ]
    );
    assert!(
        doc.root_element()
            .text()
            .collect::<String>()
            .contains("https://code-block.test")
    );
    assert_eq!(
        doc.select(&Selector::parse("img").unwrap())
            .next()
            .unwrap()
            .value()
            .attr("alt"),
        Some("https://alt.test")
    );
}

#[tokio::test]
async fn link_text_and_destinations_remain_html_escaped() {
    let doc = render("https://example.test/?v=&quot;&amp;onclick=&lt;script&gt;#fragment").await;
    let url = "https://example.test/?v=&quot;&amp;onclick=&lt;script&gt;#fragment";
    assert_eq!(anchors(&doc), [(url, url.to_owned())]);
    assert_eq!(
        doc.select(&Selector::parse("[onclick], script").unwrap())
            .count(),
        0
    );
}

#[tokio::test]
async fn adjacent_table_cells_and_long_tokens_do_not_create_partial_links() {
    let long_url = format!("https://example.test/{}", "é".repeat(4500));
    let src = format!("|https://first.test|https://second.test|\n\n{long_url} http://last.test");
    let doc = render(&src).await;
    assert_eq!(
        anchors(&doc),
        [
            ("https://first.test", "https://first.test".to_owned()),
            ("https://second.test", "https://second.test".to_owned()),
            ("http://last.test", "http://last.test".to_owned()),
        ]
    );
    assert!(
        doc.root_element()
            .text()
            .collect::<String>()
            .contains(&long_url)
    );
}

#[tokio::test]
async fn keeps_apostrophes_inside_urls_and_closing_quotes_in_prose() {
    let path = "https://en.wikipedia.org/wiki/O'Reilly_Media";
    let query = "https://example.test/search?q='hello'&lang=en";
    let quoted = "https://example.test/x";
    let doc = render(&format!(
        "See '{path}', or {query}. Try *'{quoted}'*. And '{quoted}'…"
    ))
    .await;
    assert_eq!(
        anchors(&doc),
        [path, query, quoted, quoted].map(|url| (url, url.to_owned()))
    );
    assert_eq!(
        doc.select(&Selector::parse("p").unwrap())
            .next()
            .unwrap()
            .text()
            .collect::<String>(),
        format!("See ‘{path}’, or {query}. Try ’{quoted}’. And ‘{quoted}’…")
    );
}
