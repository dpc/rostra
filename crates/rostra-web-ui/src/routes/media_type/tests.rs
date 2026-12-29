use super::{MAX_INLINE_SVG_BYTES, VerifiedMedia, verify_avatar, verify_browser_media};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
const SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg"><path/></svg>"#;

#[test]
fn verifies_each_inline_format() {
    let mut webm_header = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm".to_vec();
    webm_header.resize(257, 0);
    for (mime, bytes, expected) in [
        (
            "image/avif",
            b"\0\0\0\x10ftypavif\0\0\0\0".as_slice(),
            VerifiedMedia::Image("image/avif"),
        ),
        (
            "image/bmp",
            b"BM".as_slice(),
            VerifiedMedia::Image("image/bmp"),
        ),
        (
            "image/gif",
            b"GIF".as_slice(),
            VerifiedMedia::Image("image/gif"),
        ),
        (
            "image/jpeg",
            b"\xff\xd8\xff".as_slice(),
            VerifiedMedia::Image("image/jpeg"),
        ),
        ("image/png", PNG, VerifiedMedia::Image("image/png")),
        (
            "image/tiff",
            b"II*\0\0\0\0\0\0\0".as_slice(),
            VerifiedMedia::Image("image/tiff"),
        ),
        (
            "image/vnd.microsoft.icon",
            b"\0\0\x01\0".as_slice(),
            VerifiedMedia::Image("image/vnd.microsoft.icon"),
        ),
        (
            "image/webp",
            b"RIFF\0\0\0\0WEBP".as_slice(),
            VerifiedMedia::Image("image/webp"),
        ),
        ("image/svg+xml", SVG, VerifiedMedia::Image("image/svg+xml")),
        (
            "video/mp4",
            b"\0\0\0\x0cftypisom".as_slice(),
            VerifiedMedia::Video("video/mp4"),
        ),
        (
            "video/webm",
            webm_header.as_slice(),
            VerifiedMedia::Video("video/webm"),
        ),
    ] {
        assert_eq!(verify_browser_media(mime, bytes), Some(expected));
    }
}

#[test]
fn rejects_ambiguous_or_non_webm_ebml_headers() {
    assert!(verify_browser_media("video/webm", b"\x1a\x45\xdf\xa3").is_none());
    let mut matroska_header = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska".to_vec();
    matroska_header.resize(257, 0);
    assert!(verify_browser_media("video/webm", &matroska_header).is_none());
}

#[test]
fn accepts_mime_parameters_and_canonicalizes_image_aliases() {
    assert_eq!(
        verify_browser_media("image/png; charset=binary", PNG),
        Some(VerifiedMedia::Image("image/png"))
    );
    for (declared, bytes, canonical) in [
        (
            "image/x-icon",
            b"\0\0\x01\0".as_slice(),
            "image/vnd.microsoft.icon",
        ),
        ("image/vnd.mozilla.apng", PNG, "image/png"),
        ("image/x-png", PNG, "image/png"),
        ("image/pjpeg", b"\xff\xd8\xff".as_slice(), "image/jpeg"),
        ("image/x-MS-bmp", b"BM".as_slice(), "image/bmp"),
        (
            "image/avif-sequence",
            b"\0\0\0\x10ftypavis\0\0\0\0".as_slice(),
            "image/avif",
        ),
    ] {
        assert_eq!(
            verify_browser_media(declared, bytes),
            Some(VerifiedMedia::Image(canonical)),
        );
    }
}

#[test]
fn rejects_mismatched_and_hostile_images() {
    assert!(verify_avatar("image/png", b"<script>alert(1)</script>").is_none());
    assert!(verify_avatar("image/svg+xml", PNG).is_none());
    assert!(verify_avatar("image/svg+xml", br#"<html><svg/></html>"#).is_none());
    assert!(
        verify_avatar(
            "image/svg+xml",
            br#"<!DOCTYPE svg SYSTEM "https://attacker.invalid/evil"><svg/>"#
        )
        .is_none()
    );
}

#[test]
fn rejects_oversized_svg() {
    let mut svg = b"<svg>".to_vec();
    svg.resize(MAX_INLINE_SVG_BYTES, b' ');
    svg.extend_from_slice(b"</svg>");

    assert!(verify_avatar("image/svg+xml", &svg).is_none());
}
