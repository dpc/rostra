use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum_dpc_static_assets::{StaticAssetService, StaticAssets};
use tower_service::Service as _;

#[tokio::test]
async fn serves_nested_assets_at_forward_slash_urls() {
    let root = tempfile::tempdir().unwrap();
    let files = [
        (
            ["libs", "prismjs", "prism.min.css"].as_slice(),
            "/libs/prismjs/prism.min.css",
            ".token {}",
        ),
        (
            ["libs", "alpinejs-intersect@3.14.3.js"].as_slice(),
            "/libs/alpinejs-intersect@3.14.3.js",
            "/* intersect */",
        ),
        (["style.css"].as_slice(), "/style.css", "body {}"),
    ];
    for (components, _, contents) in files {
        let path = root
            .path()
            .join(components.iter().collect::<std::path::PathBuf>());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    let assets = StaticAssets::load(root.path()).await.unwrap();
    let mut service = StaticAssetService::new(Arc::new(assets));
    for (_, url, contents) in files {
        let response = service
            .call(Request::get(url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{url}");
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), contents.as_bytes(), "{url}");
    }
}

#[tokio::test]
async fn versioned_assets_negotiate_encoding_and_revalidate() {
    let root = tempfile::tempdir().unwrap();
    let css = "body { color: purple; }";
    std::fs::write(root.path().join("style.css"), css).unwrap();

    let assets = StaticAssets::load(root.path()).await.unwrap();
    let mut service = StaticAssetService::new(Arc::new(assets));
    let url = "/style.css?v=1";
    let compressed = service
        .call(
            Request::get(url)
                .header(header::ACCEPT_ENCODING, "gzip, br")
                .body(())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(compressed.status(), StatusCode::OK);
    assert_eq!(compressed.headers()[header::CONTENT_ENCODING], "br");
    assert_eq!(compressed.headers()[header::VARY], "accept-encoding");
    let etag = compressed.headers()[header::ETAG].clone();
    let body = to_bytes(compressed.into_body(), 1024).await.unwrap();
    let mut decoded = String::new();
    std::io::Read::read_to_string(
        &mut brotli::Decompressor::new(body.as_ref(), 4096),
        &mut decoded,
    )
    .unwrap();
    assert_eq!(decoded, css);

    let weak = etag.to_str().unwrap();
    let strong = weak.strip_prefix("W/").unwrap();
    let list = format!("\"old,tag\", {strong}, W/\"another\"");
    for condition in [weak, strong, &list, "*"] {
        let unmodified = service
            .call(
                Request::get(url)
                    .header(header::ACCEPT_ENCODING, "br")
                    .header(header::IF_NONE_MATCH, condition)
                    .body(())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unmodified.status(), StatusCode::NOT_MODIFIED, "{condition}");
        assert_eq!(unmodified.headers()[header::ETAG], etag);
        assert_eq!(unmodified.headers()[header::VARY], "accept-encoding");
        assert!(
            to_bytes(unmodified.into_body(), 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    let identity = service
        .call(
            Request::get(url)
                .header(header::IF_NONE_MATCH, "\"old\"")
                .body(())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(identity.status(), StatusCode::OK);
    assert!(!identity.headers().contains_key(header::CONTENT_ENCODING));
    assert_eq!(identity.headers()[header::VARY], "accept-encoding");
    assert_eq!(to_bytes(identity.into_body(), 1024).await.unwrap(), css);
}
