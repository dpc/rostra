use axum::body::Body;
use axum::extract::{Multipart, OriginalUri, Path, Query, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum_dpc_static_assets::handle_etag;
use maud::{PreEscaped, html};
use rostra_core::ShortEventId;
use rostra_core::event::{EventExt as _, content_kind};
use rostra_core::id::{RostraId, ToShort as _};
use serde::Deserialize;
use snafu::ResultExt as _;

use super::unlock::session::UserSession;
use super::{Maud, fragment, untrusted_media_attachment_headers, untrusted_media_response_headers};
use crate::SharedState;
use crate::error::{OtherSnafu, ReadOnlyModeSnafu, RequestResult};
use crate::routes::media_type::{VerifiedMedia, infer_uploaded_image_mime, verify_browser_media};
use crate::routes::url::{
    EventPathId, RostraPathId, media_list_url, media_url, redirect_to_canonical,
};

pub async fn get(
    state: State<SharedState>,
    session: UserSession,
    req_headers: HeaderMap,
    OriginalUri(original_uri): OriginalUri,
    Path((author, event_id)): Path<(RostraPathId, EventPathId)>,
) -> RequestResult<Response<Body>> {
    let client_handle = state.client(session.id()).await?;
    let client_ref = client_handle.client_ref()?;
    let Some(author) = author.resolve(client_ref.db()).await else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let Some(event_id) = event_id.resolve(client_ref.db()).await else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let Some(event) = client_ref.db().get_event(event_id).await else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if event.author() != author {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    if let Some(response) = redirect_to_canonical(&original_uri, media_url(author, event_id)) {
        return Ok(response);
    }

    // Look up the event content
    let Some(event_content) = client_ref.db().get_event_content(event_id).await else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };

    // Deserialize as SocialMedia content
    let media_content: content_kind::SocialMedia = match event_content.deserialize_cbor() {
        Ok(content) => content,
        Err(_) => return Ok(StatusCode::BAD_REQUEST.into_response()),
    };

    let mut resp_headers =
        if let Some(media) = verify_browser_media(&media_content.mime, &media_content.data) {
            untrusted_media_response_headers(HeaderValue::from_static(media.content_type()))
        } else {
            untrusted_media_attachment_headers()
        };
    let etag = event_id.to_string();

    // Handle ETag and conditional request
    if let Some(response) = handle_etag(&req_headers, &etag, &mut resp_headers) {
        return Ok(response.into_response());
    }

    // Return the media data
    Ok((resp_headers, media_content.data).into_response())
}

pub async fn publish(
    state: State<SharedState>,
    session: UserSession,
    mut multipart: Multipart,
) -> RequestResult<impl IntoResponse> {
    let client_handle = state.client(session.id()).await?;
    let client_ref = client_handle.client_ref()?;

    // Process the multipart form data
    while let Some(field) = multipart.next_field().await.boxed().context(OtherSnafu)? {
        // Check if this is the media_file field
        if field.name() == Some("media_file") {
            if let Some(filename) = field.file_name().map(ToOwned::to_owned) {
                let content_type = field.content_type().map(ToOwned::to_owned);
                let raw_mime = field.headers().get(CONTENT_TYPE).cloned();
                let data = field.bytes().await.boxed().context(OtherSnafu)?;

                // Limit file size to 200MB
                if 200 * 1024 * 1024 < data.len() {
                    return Ok(Maud(html! {
                        div id="ajax-scripts" {
                            script {
                                (PreEscaped(r#"
                                    window.dispatchEvent(new CustomEvent('notify', {
                                        detail: { type: 'error', message: 'File too large. Maximum size is 200MB.' }
                                    }));
                                "#))
                            }
                        }
                    }));
                }

                let id_secret = state
                    .signer(session.session_token())
                    .ok_or_else(|| ReadOnlyModeSnafu.build())?;

                // Create and publish SocialMedia event
                let media_event = content_kind::SocialMedia {
                    mime: infer_uploaded_image_mime(raw_mime.as_ref(), Some(&filename), &data)
                        .map(str::to_owned)
                        .or(content_type)
                        .unwrap_or_else(|| "application/octet-stream".to_owned()),
                    data: data.to_vec(),
                };

                let event = client_ref
                    .publish_event(id_secret, media_event)
                    .call()
                    .await?;

                let event_id = event.event_id.to_short();
                return Ok(Maud(html! {
                    div id="ajax-scripts" {
                        script {
                            (PreEscaped(format!(r#"
                                insertMediaSyntax('{}');
                                window.dispatchEvent(new CustomEvent('notify', {{
                                    detail: {{ type: 'success', message: 'Media uploaded and inserted' }}
                                }}));
                            "#, event_id)))
                        }
                    }
                }));
            }
        }
    }

    Ok(Maud(html! {
        div id="ajax-scripts" {
            script {
                (PreEscaped(r#"
                    window.dispatchEvent(new CustomEvent('notify', {
                        detail: { type: 'error', message: 'No file selected' }
                    }));
                "#))
            }
        }
    }))
}

/// Information about a media item for display
struct MediaInfo {
    event_id: ShortEventId,
    mime: String,
    size: usize,
    is_image: bool,
    is_video: bool,
}

#[derive(Deserialize)]
pub struct ListQuery {
    /// CSS selector for the textarea to insert media into
    target: String,
}

pub async fn list(
    state: State<SharedState>,
    session: UserSession,
    OriginalUri(original_uri): OriginalUri,
    Path(author): Path<RostraPathId>,
    Query(query): Query<ListQuery>,
) -> RequestResult<impl IntoResponse> {
    let target_selector = query.target;
    let client_handle = state.client(session.id()).await?;
    let client_ref = client_handle.client_ref()?;
    let Some(author) = author.resolve(client_ref.db()).await else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if let Some(response) = redirect_to_canonical(&original_uri, media_list_url(author)) {
        return Ok(response);
    }

    let media_event_ids = client_ref
        .db()
        .get_latest_singleton_events(author, rostra_core::event::EventKind::SOCIAL_MEDIA)
        .await;

    // Fetch media info for each event
    let mut media_items = Vec::new();
    for event_id in media_event_ids {
        if let Some(event_content) = client_ref.db().get_event_content(event_id).await {
            if let Ok(media_content) = event_content.deserialize_cbor::<content_kind::SocialMedia>()
            {
                let media_type = verify_browser_media(&media_content.mime, &media_content.data);
                let is_image = matches!(media_type, Some(VerifiedMedia::Image(_)));
                let is_video = matches!(media_type, Some(VerifiedMedia::Video(_)));
                media_items.push(MediaInfo {
                    event_id,
                    mime: media_content.mime,
                    size: media_content.data.len(),
                    is_image,
                    is_video,
                });
            }
        }
    }

    Ok(render_media_list(author, &target_selector, &media_items).into_response())
}

fn render_media_list(author: RostraId, target_selector: &str, media_items: &[MediaInfo]) -> Maud {
    Maud(html! {
        dialog id="media-list" ."o-mediaList -active" data-target=(target_selector)
            aria-labelledby="media-list-title" {
            div ."o-mediaList__content" {
                h4 id="media-list-title" tabindex="-1" ."o-mediaList__title" { "Select media to attach" }
                div ."o-mediaList__items" {
                    @if media_items.is_empty() {
                        div ."o-mediaList__empty" {
                            "No media files uploaded yet."
                        }
                    } @else {
                        @for media in media_items {
                            button type="button" ."o-mediaList__item"
                                aria-label=(format!("Attach {} ({})", media.mime, rostra_util_fmt::format_bytes(media.size as u64)))
                                onclick=(format!("insertMediaSyntax('{}')", media.event_id))
                            {
                                @if media.is_image {
                                    img
                                        src=(media_url(author, media.event_id))
                                        ."o-mediaList__thumbnail"
                                        loading="lazy"
                                        alt=""
                                        {}
                                } @else if media.is_video {
                                    video
                                        src=(media_url(author, media.event_id))
                                        ."o-mediaList__videoThumbnail"
                                        muted
                                        playsinline
                                        {}
                                } @else {
                                    div ."o-mediaList__fileInfo" {
                                        div ."o-mediaList__fileIcon" {}
                                        div ."o-mediaList__fileMeta" {
                                            div ."o-mediaList__fileMime" { (media.mime.as_str()) }
                                            div ."o-mediaList__fileSize" { (rostra_util_fmt::format_bytes(media.size as u64)) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                div id="media-upload-preview" ."o-mediaList__preview" {
                    p ."o-mediaList__previewWarning" {
                        "Media published via Rostra will be publicly available."
                    }
                    div ."o-mediaList__previewMedia" {}
                    div ."o-mediaList__previewName" {}
                }
                div id="upload-progress" ."o-mediaList__progress" {
                    div ."o-mediaList__progressBar" {
                        div id="upload-progress-fill" ."o-mediaList__progressFill" {}
                    }
                    span id="upload-progress-text" ."o-mediaList__progressText" {}
                }
                div ."o-mediaList__actionButtons" {
                    (fragment::button("o-mediaList__uploadButton", "Upload")
                        .button_type("button")
                        .onclick("document.querySelector('#media-list input[name=media_file]')?.click()")
                        .call())
                    (fragment::button("o-mediaList__closeButton", "Close")
                        .button_type("button")
                        .onclick("closeRostraDialog(document.getElementById('media-list'))")
                        .call())
                }
                input name="media_file"
                    type="file"
                    style="display: none;"
                    "@change"="uploadMediaFile($el)"
                    {}
            }
        }
    })
}

#[cfg(test)]
mod tests;
