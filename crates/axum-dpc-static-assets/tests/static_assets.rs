use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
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
