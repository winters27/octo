use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use image::{DynamicImage, ImageFormat, RgbImage};

use super::candidates::fetch_capped;
use super::errors::octo_code;
use super::image_in::*;

const CHUNK: usize = 64 * 1024;

/// A body of `total` bytes in 64 KiB pieces, `read` counting each piece as it is taken.
fn counted_body(total: usize, read: Arc<AtomicUsize>) -> Body {
    counted_body_in(total, CHUNK, read)
}

fn counted_body_in(total: usize, chunk: usize, read: Arc<AtomicUsize>) -> Body {
    let pieces = total.div_ceil(chunk);
    let stream = futures::stream::iter((0..pieces).map(move |n| {
        let len = chunk.min(total - n * chunk);
        read.fetch_add(len, Ordering::SeqCst);
        Ok::<_, std::io::Error>(Bytes::from(vec![b'a'; len]))
    }));
    Body::from_stream(stream)
}

fn headers(content_type: &str, length: Option<usize>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, content_type.parse().expect("a header"));
    if let Some(length) = length {
        headers.insert(CONTENT_LENGTH, length.to_string().parse().expect("a header"));
    }
    headers
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, image::Rgb([200, 40, 40])))
        .write_to(&mut out, ImageFormat::Png)
        .expect("a png");
    out.into_inner()
}

fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, image::Rgb([10, 120, 220])))
        .write_to(&mut out, ImageFormat::Jpeg)
        .expect("a jpeg");
    out.into_inner()
}

fn encoded(format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        4,
        4,
        image::Rgba([30, 160, 90, 255]),
    ))
    .write_to(&mut out, format)
    .expect("a picture");
    out.into_inner()
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&u32::try_from(data.len()).expect("small").to_be_bytes());
    let mut typed = kind.to_vec();
    typed.extend_from_slice(data);
    out.extend_from_slice(&typed);
    out.extend_from_slice(&crc32(&typed).to_be_bytes());
}

/// A PNG that states `width` x `height` and holds no pixels at all.
fn png_header_only(width: u32, height: u32) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &[]);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

/// `jpeg` with an EXIF block saying "turn 90 degrees clockwise" (orientation 6) right after SOI.
fn with_orientation_6(jpeg: &[u8]) -> Vec<u8> {
    let mut exif = b"Exif\0\0".to_vec();
    exif.extend_from_slice(b"MM\0\x2a\0\0\0\x08");
    exif.extend_from_slice(&[0, 1]);
    exif.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0]);
    exif.extend_from_slice(&[0, 0, 0, 0]);
    let length = u16::try_from(exif.len() + 2).expect("small");
    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(&exif);
    out.extend_from_slice(&jpeg[2..]);
    out
}

#[test]
fn the_type_gate_takes_pictures_and_refuses_the_rest() {
    for kind in [
        "image/jpeg",
        "image/png",
        "image/webp",
        "IMAGE/JPEG; charset=binary",
    ] {
        assert_eq!(
            content_gate(&headers(kind, Some(10)), None).expect("taken"),
            Branch::Upload,
            "{kind}"
        );
    }
    for kind in [
        "application/x-www-form-urlencoded",
        "multipart/form-data; boundary=x",
        "image/heic",
        "text/plain",
        "",
    ] {
        let error = content_gate(&headers(kind, Some(10)), None).expect_err(kind);
        assert_eq!(error.message, WRONG_TYPE, "{kind}");
        assert_eq!(error.octo_code, octo_code::PICTURE_TYPE, "{kind}");
        assert_eq!(error.code, 10, "{kind}");
    }
}

#[test]
fn a_candidate_with_a_body_is_refused_from_the_headers() {
    let error = content_gate(&headers("image/jpeg", Some(5)), Some("abc")).expect_err("both");
    assert_eq!(error.message, BOTH);
    assert_eq!(error.octo_code, octo_code::PICTURE_BOTH);
    let taken = content_gate(&headers("", Some(0)), Some(" abc ")).expect("a candidate");
    assert_eq!(taken, Branch::Candidate("abc".into()));
    let taken = content_gate(&HeaderMap::new(), Some("abc")).expect("a candidate");
    assert_eq!(taken, Branch::Candidate("abc".into()));
    // An empty candidate is no candidate: the type gate decides.
    assert_eq!(
        content_gate(&headers("image/png", None), Some("  ")).expect("an upload"),
        Branch::Upload
    );
}

#[tokio::test]
async fn a_stated_length_over_the_cap_is_refused_unread() {
    let read = Arc::new(AtomicUsize::new(0));
    let body = counted_body(UPLOAD_LIMIT + 1, Arc::clone(&read));
    let error = read_upload(&headers("image/png", Some(UPLOAD_LIMIT + 1)), body)
        .await
        .expect_err("too large");
    assert_eq!(error.message, TOO_LARGE);
    assert_eq!(error.octo_code, octo_code::PICTURE_SIZE);
    assert_eq!(read.load(Ordering::SeqCst), 0, "not one byte was read");
}

#[tokio::test]
async fn a_chunked_body_is_cut_off_at_the_cap() {
    let read = Arc::new(AtomicUsize::new(0));
    let body = counted_body(UPLOAD_LIMIT * 2, Arc::clone(&read));
    let error = read_upload(&headers("image/png", None), body)
        .await
        .expect_err("too large");
    assert_eq!(error.message, TOO_LARGE);
    let taken = read.load(Ordering::SeqCst);
    assert!(
        taken <= UPLOAD_LIMIT + CHUNK,
        "read {taken} of {}",
        UPLOAD_LIMIT * 2
    );
}

#[tokio::test]
async fn exactly_the_cap_is_taken() {
    let read = Arc::new(AtomicUsize::new(0));
    let body = counted_body(UPLOAD_LIMIT, Arc::clone(&read));
    let bytes = read_upload(&headers("image/png", Some(UPLOAD_LIMIT)), body)
        .await
        .expect("taken");
    assert_eq!(bytes.len(), UPLOAD_LIMIT);
    assert_eq!(UPLOAD_LIMIT, 25 << 20);
}

#[tokio::test]
async fn a_candidate_body_is_refused_at_its_first_byte() {
    let read = Arc::new(AtomicUsize::new(0));
    let body = counted_body_in(4096, 1, Arc::clone(&read));
    let error = read_empty(body).await.expect_err("both");
    assert_eq!(error.message, BOTH);
    assert_eq!(read.load(Ordering::SeqCst), 1);
    read_empty(Body::empty()).await.expect("an empty body is fine");
}

#[tokio::test]
async fn heic_and_avif_get_the_heic_words() {
    for brand in [&b"heic"[..], b"mif1", b"avif"] {
        let mut bytes = vec![0, 0, 0, 0x18];
        bytes.extend_from_slice(b"ftyp");
        bytes.extend_from_slice(brand);
        bytes.extend_from_slice(&[0; 64]);
        let error = prepare(Bytes::from(bytes), 3000, 90)
            .await
            .expect_err("not readable");
        assert_eq!(error.message, NOT_READABLE, "{}", String::from_utf8_lossy(brand));
        assert_eq!(error.octo_code, octo_code::PICTURE_TYPE);
    }
    for format in [ImageFormat::Gif, ImageFormat::Bmp] {
        let bytes = encoded(format);
        assert_eq!(image::guess_format(&bytes).expect("named by its bytes"), format);
        let error = prepare(Bytes::from(bytes), 3000, 90)
            .await
            .expect_err("only a JPEG, PNG or WebP is taken, whatever its header said");
        assert_eq!(error.message, NOT_READABLE, "{format:?}");
        assert_eq!(error.octo_code, octo_code::PICTURE_TYPE);
    }
}

#[tokio::test]
async fn a_picture_that_will_not_decode_gets_its_own_words() {
    let mut cut = jpeg(64, 64);
    cut.truncate(20);
    assert_eq!(sniff(&cut).expect("a JPEG by its first bytes"), ImageFormat::Jpeg);
    let error = prepare(Bytes::from(cut), 3000, 90)
        .await
        .expect_err("not decodable");
    assert_eq!(error.message, NOT_DECODABLE);
    assert_eq!(error.octo_code, octo_code::PICTURE_TYPE);
}

#[tokio::test]
async fn too_many_pixels_is_read_from_the_header_alone() {
    // 70 million pixels stated, no pixel data: decoding would fail with other words.
    let error = prepare(Bytes::from(png_header_only(10_000, 7_000)), 3000, 90)
        .await
        .expect_err("too many pixels");
    assert_eq!(error.message, TOO_MANY_PIXELS);
    assert_eq!(error.octo_code, octo_code::PICTURE_PIXELS);
    check_pixels(8_000, 8_000).expect("exactly 64 MP is taken");
    assert!(check_pixels(8_001, 8_000).is_err());
}

#[tokio::test]
async fn a_wide_picture_is_stored_3000_wide_as_a_jpeg() {
    let picture = prepare(Bytes::from(png(3200, 100)), 3000, 90)
        .await
        .expect("a picture");
    assert_eq!(picture.width, 3000);
    assert!((93..=94).contains(&picture.height), "{}", picture.height);
    assert_eq!(
        image::guess_format(&picture.jpeg).expect("a format"),
        ImageFormat::Jpeg
    );
    let small = prepare(Bytes::from(png(40, 30)), 3000, 90)
        .await
        .expect("a picture");
    assert_eq!(
        (small.width, small.height),
        (40, 30),
        "a small picture is not enlarged"
    );
}

#[tokio::test]
async fn an_exif_turned_picture_comes_out_upright() {
    let turned = with_orientation_6(&jpeg(4, 2));
    let picture = prepare(Bytes::from(turned), 3000, 90).await.expect("a picture");
    assert_eq!((picture.width, picture.height), (2, 4));
    let plain = prepare(Bytes::from(jpeg(4, 2)), 3000, 90)
        .await
        .expect("a picture");
    assert_eq!((plain.width, plain.height), (4, 2));
}

#[tokio::test]
async fn a_found_cover_over_the_cap_is_refused_while_it_streams() {
    use axum::routing::get;
    let read = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&read);
    let app = axum::Router::new()
        .route(
            "/big",
            get(move || {
                let counted = Arc::clone(&counted);
                async move { counted_body(UPLOAD_LIMIT * 2, counted) }
            }),
        )
        .route(
            "/stated",
            get(|| async {
                (
                    [(CONTENT_LENGTH, (UPLOAD_LIMIT + 1).to_string())],
                    vec![0u8; UPLOAD_LIMIT + 1],
                )
            }),
        )
        .route("/small", get(|| async { vec![7u8; 1000] }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("an address");
    tokio::spawn(async move { axum::serve(listener, app).await });
    let http = reqwest::Client::new();
    let error = fetch_capped(&http, &format!("http://{address}/big"))
        .await
        .expect_err("too large");
    assert_eq!(error.message, TOO_LARGE);
    assert!(
        read.load(Ordering::SeqCst) < UPLOAD_LIMIT * 2,
        "the stream was cut short"
    );
    let error = fetch_capped(&http, &format!("http://{address}/stated"))
        .await
        .expect_err("too large");
    assert_eq!(error.message, TOO_LARGE);
    let bytes = fetch_capped(&http, &format!("http://{address}/small"))
        .await
        .expect("taken");
    assert_eq!(bytes.len(), 1000);
}
