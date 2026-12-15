mod add_followee;
pub(crate) mod api;
mod avatar;
mod browser_identity;
mod content;
mod cookies;
mod debug;
mod feeds;
pub mod fragment;
mod link;
mod media;
mod media_type;
mod messages;
mod new_post;
mod pending_counts;
mod post;
mod profile;
pub(crate) mod profile_self;
mod recovery;
mod retention;
mod search;
mod settings;
mod shoutbox;
#[cfg(test)]
mod tests;
mod timeline;
pub(crate) mod unlock;
mod url;
mod welcome;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::header::{self, CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use maud::Markup;

use super::SharedState;
use super::error::{RequestError, UserErrorResponse};
use crate::UiState;

#[derive(Clone, Debug)]
#[must_use]
pub struct Maud(pub Markup);

impl IntoResponse for Maud {
    fn into_response(self) -> Response {
        (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            )],
            self.0.0,
        )
            .into_response()
    }
}

#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(RequestError))]
pub struct AppJson<T>(pub T);

impl<T> IntoResponse for AppJson<T>
where
    axum::Json<T>: IntoResponse,
{
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

/// Build headers that isolate bytes supplied by an event's author.
fn untrusted_media_response_headers(content_type: HeaderValue) -> header::HeaderMap {
    header::HeaderMap::from_iter([
        (header::CONTENT_TYPE, content_type),
        (
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
        (
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "sandbox; default-src 'none'; base-uri 'none'; form-action 'none'",
            ),
        ),
    ])
}

/// Build headers that force an unverified media attachment to download.
fn untrusted_media_attachment_headers() -> header::HeaderMap {
    let mut headers =
        untrusted_media_response_headers(HeaderValue::from_static("application/octet-stream"));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static(r#"attachment; filename="rostra-media.bin""#),
    );
    headers
}

pub async fn cache_control(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();

    let mut response = next.run(request).await;

    if path.starts_with("/identity/") {
        return recovery::sensitive_response(response);
    }

    if path == "/messages"
        || path.starts_with("/messages/")
        || path == "/settings/messages"
        || path.starts_with("/settings/messages/")
    {
        return messages::sensitive_response(response);
    }

    // Avatars: long cache, busted by ?v= query param on URL changes
    if path.starts_with("/profile/") && path.ends_with("/avatar") {
        if matches!(
            response.status(),
            StatusCode::OK | StatusCode::NOT_MODIFIED | StatusCode::PERMANENT_REDIRECT
        ) {
            if !response.headers().contains_key(CACHE_CONTROL) {
                response.headers_mut().insert(
                    CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=86400"),
                );
            }
        } else if !response
            .headers()
            .get_all(CACHE_CONTROL)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|directive| directive.trim().eq_ignore_ascii_case("no-store"))
        {
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
        }
        return response;
    }

    // Check if this is a static asset request (always cacheable)
    let is_static_asset = path.starts_with("/assets/");

    if let Some(content_type) = response.headers().get(CONTENT_TYPE) {
        const NON_CACHEABLE_CONTENT_TYPES: &[&str] = &["text/html", "application/json"];
        const SHORT_CACHE_CONTENT_TYPES: &[&str] = &["text/css"];

        let cache_duration_secs = if is_static_asset {
            // Static assets are always cacheable
            Some(60 * 60)
        } else if SHORT_CACHE_CONTENT_TYPES
            .iter()
            .any(|&ct| content_type.as_bytes().starts_with(ct.as_bytes()))
        {
            Some(10 * 60)
        } else if NON_CACHEABLE_CONTENT_TYPES
            .iter()
            .any(|&ct| content_type.as_bytes().starts_with(ct.as_bytes()))
        {
            None
        } else {
            Some(60 * 60)
        };

        if let Some(dur) = cache_duration_secs {
            let value = format!("public, max-age={dur}");

            response.headers_mut().insert(
                "cache-control",
                HeaderValue::from_str(&value).expect("Can't fail"),
            );
        }
    }

    response
}

pub async fn not_found(_state: State<SharedState>, _req: Request<Body>) -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        AppJson(UserErrorResponse {
            message: "Not Found".to_string(),
        }),
    )
}

async fn robots_txt(state: State<SharedState>) -> impl IntoResponse {
    let sitemap_url = state.absolute_url("/sitemap.xml");
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        format!(
            "User-agent: *\n\
             Allow: /\n\
             Disallow: /settings\n\
             Disallow: /unlock\n\
             Disallow: /api/\n\
             Disallow: /media/\n\n\
             Sitemap: {sitemap_url}\n"
        ),
    )
}

async fn sitemap_xml(state: State<SharedState>) -> impl IntoResponse {
    const PATHS: &[&str] = &["/", "/following", "/network", "/news", "/notifications"];

    let urls: String = PATHS
        .iter()
        .map(|path| {
            let loc = state.absolute_url(path);
            format!("  <url><loc>{loc}</loc></url>\n")
        })
        .collect();

    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        )],
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n\
             {urls}\
             </urlset>\n"
        ),
    )
}

pub fn route_handler(state: SharedState) -> Router<Arc<UiState>> {
    Router::new()
        .route("/messages", get(messages::get_messages))
        .route("/messages/open", get(messages::open_conversation))
        .route(
            "/messages/profile-search",
            post(messages::post_profile_search).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/settings/messages/retire/{device}",
            get(messages::get_retirement),
        )
        .route(
            "/messages/{id}",
            get(messages::get_thread)
                .post(messages::post_message)
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/settings/messages",
            get(messages::get_settings)
                .post(messages::post_settings)
                .layer(DefaultBodyLimit::max(4096)),
        )
        .nest("/api", api::api_router())
        .route("/robots.txt", get(robots_txt))
        .route("/sitemap.xml", get(sitemap_xml))
        .route("/", get(welcome::get_landing))
        .route("/home", get(welcome::get_home))
        .route("/following", get(timeline::get_followees))
        .route("/network", get(timeline::get_network))
        .route("/news", get(timeline::get_news))
        .route("/news/vote", post(timeline::post_news_vote))
        .route("/notifications", get(timeline::get_notifications))
        .route("/profile/{id}", get(profile::get_profile))
        .route("/profile/{id}/atom.xml", get(feeds::get_profile_feed_atom))
        .route(
            "/profile/{id}/follow",
            get(profile::get_follow_dialog).post(profile::post_follow),
        )
        .route("/profile/{id}/avatar", get(avatar::get))
        .route("/media/{author}/{event_id}", get(media::get))
        .route("/media/{author}/list", get(media::list))
        .route(
            "/media/publish",
            post(media::publish).layer(DefaultBodyLimit::max(200_000_000)),
        )
        .route("/updates", get(timeline::get_updates))
        .route("/post/{author}/{event}", get(post::get_single_post))
        .route(
            "/post/{post_thread_id}/{author}/{event}/fetch",
            get(post::get_missing_post_fetch).post(post::fetch_missing_post),
        )
        .route("/post/{author}/{event}/delete", post(post::delete_post))
        .route(
            "/post/{author}/{event}/react/heart",
            get(post::get_heart_reaction_confirmation).post(post::post_heart_reaction),
        )
        .route(
            "/post/{author}/{event}/reaction/{reaction}/delete",
            get(post::get_reaction_delete_confirmation).post(post::delete_reaction),
        )
        .route(
            "/post/{author}/{event}/edit",
            get(post::get_edit_post).post(post::post_edit_post),
        )
        .route(
            "/post/{author}/{event}/edit_cancel",
            get(post::get_edit_post_cancel),
        )
        .route(
            "/post/{author}/{event}/edit/preview",
            post(post::post_edit_post_preview),
        )
        .route("/post", post(new_post::post_new_post))
        .route(
            "/post/new_post_preview",
            post(new_post::get_new_post_preview),
        )
        .route(
            "/post/preview_dialog",
            post(new_post::post_post_preview_dialog),
        )
        .route("/post/link_dialog", post(link::post_link_dialog))
        .route("/post/inline_reply", get(new_post::get_inline_reply))
        .route(
            "/post/inline_reply_cancel",
            get(new_post::get_inline_reply_cancel),
        )
        .route(
            "/post/inline_reply_preview",
            post(new_post::post_inline_reply_preview),
        )
        .route("/followee", post(add_followee::add_followee))
        .route("/shoutbox", get(shoutbox::get_shoutbox))
        .route("/shoutbox/post", post(shoutbox::post_shoutbox))
        .route("/shoutbox/preview", post(shoutbox::post_shoutbox_preview))
        .route("/unlock", get(unlock::get).post(unlock::post_unlock))
        .route("/identity/challenge", post(browser_identity::challenge))
        .route("/identity/prove", post(browser_identity::prove))
        .route(
            "/identity/session",
            post(browser_identity::wrapping_session),
        )
        .route("/identity/socket", get(browser_identity::socket))
        .route("/unlock/logout", get(unlock::get).post(unlock::logout))
        .route(
            "/replies/{post_thread_id}/{event_id}",
            get(timeline::get_post_replies),
        )
        .route("/self/edit", post(profile_self::post_self_account_edit))
        .route("/search/profiles", get(search::search_profiles))
        .route("/settings", get(settings::get_settings))
        .route("/settings/identity", get(settings::get_settings_identity))
        .route(
            "/settings/profile",
            get(settings::get_settings_profile).post(settings::post_settings_profile),
        )
        .route(
            "/settings/profile/preview",
            post(settings::post_settings_profile_preview),
        )
        .route("/settings/following", get(settings::get_settings_following))
        .route("/settings/followers", get(settings::get_settings_followers))
        .route("/settings/events", get(settings::get_settings_events))
        .route("/settings/retention", get(retention::get_retention))
        .route(
            "/settings/events/content/{event_id}",
            get(settings::get_event_content_json),
        )
        .route("/settings/p2p", get(settings::get_settings_p2p))
        // .route("/a/", put(account_new))
        // .route("/t/", put(token_new))
        // .route("/m/", put(metric_new).get(metric_find))
        // .route("/m/:metric", post(metric_post).get(metric_get_default_type))
        // .route("/m/:metric/:type", get(metric_get))
        .fallback(not_found)
        .with_state(state)
}
