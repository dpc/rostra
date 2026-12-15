use std::path::Path;

use reqwest::{StatusCode, header};
use rostra_client::Client;
use rostra_client::multiclient::MultiClient;
use rostra_util_bind_addr::BindAddr;
use rostra_web_ui::{Opts, UiServer, WebUiServerError};
use scraper::{Html, Selector};

async fn start(data_dir: &Path, source_assets: bool) -> Result<UiServer, WebUiServerError> {
    let clients = MultiClient::new(
        data_dir.to_path_buf(),
        10,
        false,
        Client::make_pkarr_client().expect("create pkarr client"),
    );
    let opts = Opts::new(
        BindAddr::Tcp(([127, 0, 0, 1], 0).into()),
        None,
        None,
        false,
        data_dir.to_path_buf(),
        None,
        10,
        None,
    );
    let opts = if source_assets {
        opts.with_source_assets()
    } else {
        opts
    };
    rostra_web_ui::start_ui(opts, clients).await
}

#[tokio::test]
async fn first_run_creates_nested_data_directory_and_can_restart() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().join("missing/rostra");
    assert!(!data_dir.exists());

    let server = start(&data_dir, true).await.expect("first-run startup");
    assert!(data_dir.join("webui.redb").is_file());
    let response = rostra_client::http::mozilla_root_client_builder()
        .unwrap()
        .build()
        .unwrap()
        .get(format!("http://{}/", server.local_addr()))
        .send()
        .await
        .expect("serve first-run HTTP request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    server.shutdown().await.unwrap();

    let server = start(&data_dir, true)
        .await
        .expect("restart with existing store");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn data_directory_failure_preserves_path_and_io_error() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().join("rostra");
    std::fs::write(&data_dir, b"not a directory").unwrap();

    let error = match start(&data_dir, true).await {
        Ok(server) => {
            server.shutdown().await.unwrap();
            panic!("startup should reject a file as its data directory");
        }
        Err(error) => error,
    };
    match error {
        WebUiServerError::DataDir { path, source } => {
            assert_eq!(path, data_dir);
            assert_eq!(source.kind(), std::io::ErrorKind::AlreadyExists);
        }
        error => panic!("unexpected startup error: {error}"),
    }
    assert_eq!(std::fs::read(&data_dir).unwrap(), b"not a directory");
}

#[tokio::test]
async fn pages_link_to_cacheable_versioned_stylesheets() {
    let temp_dir = tempfile::tempdir().unwrap();
    let server = start(temp_dir.path(), false).await.unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = rostra_client::http::mozilla_root_client_builder()
        .unwrap()
        .build()
        .unwrap();
    let style_link = Selector::parse("link[rel=stylesheet][href^='/assets/style.css?v=']").unwrap();
    let mut style_urls = Vec::new();
    for page in ["/", "/unlock"] {
        let response = client.get(format!("{origin}{page}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let document = Html::parse_document(&response.text().await.unwrap());
        style_urls.push(stylesheet_href(&document, &style_link));
        if page == "/unlock" {
            let noscript = Selector::parse("head noscript").unwrap();
            let noscript = document.select(&noscript).next().unwrap();
            let noscript = Html::parse_fragment(&noscript.text().collect::<String>());
            let nojs_link =
                Selector::parse("link[rel=stylesheet][href^='/assets/nojs.css?v=']").unwrap();
            style_urls.push(stylesheet_href(&noscript, &nojs_link));
        }
    }
    assert_eq!(style_urls[0], style_urls[1]);

    for href in &style_urls[1..] {
        let url = format!("{origin}{href}");
        let stylesheet = client.get(&url).send().await.unwrap();
        assert_eq!(stylesheet.status(), StatusCode::OK);
        assert_eq!(stylesheet.headers()[header::CONTENT_TYPE], "text/css");
        assert_eq!(
            stylesheet.headers()[header::CACHE_CONTROL],
            "public, max-age=3600"
        );
        let etag = stylesheet.headers()[header::ETAG].clone();
        assert!(!stylesheet.bytes().await.unwrap().is_empty());

        let cached = client
            .get(&url)
            .header(header::IF_NONE_MATCH, &etag)
            .send()
            .await
            .unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[header::ETAG], etag);
        assert_eq!(
            cached.headers()[header::CACHE_CONTROL],
            "public, max-age=3600"
        );
        assert!(cached.bytes().await.unwrap().is_empty());
    }

    let favicon = format!("{origin}/assets/favicon.png");
    let compressed = client
        .get(&favicon)
        .header(header::ACCEPT_ENCODING, "br")
        .send()
        .await
        .unwrap();
    assert_eq!(compressed.status(), StatusCode::OK);
    assert_eq!(compressed.headers()[header::CONTENT_ENCODING], "br");
    let unmodified = client
        .get(&favicon)
        .header(header::ACCEPT_ENCODING, "br")
        .header(header::IF_NONE_MATCH, &compressed.headers()[header::ETAG])
        .send()
        .await
        .unwrap();
    assert_eq!(unmodified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(compressed.headers()[header::VARY], "accept-encoding");
    assert_eq!(unmodified.headers()[header::VARY], "accept-encoding");
    server.shutdown().await.unwrap();
}

fn stylesheet_href(document: &Html, selector: &Selector) -> String {
    let link = document
        .select(selector)
        .next()
        .expect("versioned stylesheet");
    let href = link.value().attr("href").unwrap();
    assert!(!href.ends_with("?v="));
    href.to_owned()
}
