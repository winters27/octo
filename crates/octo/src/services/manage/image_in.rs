//! Pictures sent to Octo. The checks run in this order: the request's type from its headers,
//! the sign-in from its query (the caller's job), then the body, at most 25 MiB. The picture is
//! named by its own bytes, its pixel size is read from its header before it is decoded, and it
//! is re-encoded as a JPEG on a blocking thread, one picture at a time.

use std::io::Cursor;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use http_body_util::BodyExt;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};

use super::errors::{ManageError, octo_code};

/// The largest picture body read.
pub const UPLOAD_LIMIT: usize = 25 << 20;
/// The most pixels a picture may have (width times height), read from its header.
pub const PIXEL_LIMIT: u64 = 64_000_000;
/// The most memory the decoder may take for one picture.
pub const DECODE_ALLOC: u64 = 512 << 20;

pub const TOO_LARGE: &str = "That picture is too large. Use one under 25 MB.";
pub const TOO_MANY_PIXELS: &str = "That picture is too big to use. Choose one under 64 megapixels.";
pub const NOT_READABLE: &str = "Octo can't read HEIC pictures. Choose a JPEG, PNG or WebP.";
pub const NOT_DECODABLE: &str = "Octo couldn't read that picture. Try another file.";
pub const WRONG_TYPE: &str = "Send the picture as a JPEG, PNG or WebP.";
pub const BOTH: &str = "Send a picture or pick one, not both.";

/// The body types an upload may carry.
pub const IMAGE_TYPES: &[&str] = &["image/jpeg", "image/png", "image/webp"];
/// The endpoints whose body the family gate leaves unread (`.view` is stripped before matching).
pub const UPLOAD_ENDPOINTS: &[&str] = &["setCover", "setArtistImage"];

/// Pictures are decoded and encoded one at a time.
static ENCODING: parking_lot::Mutex<()> = parking_lot::const_mutex(());

pub fn too_large() -> ManageError {
    ManageError::new(10, octo_code::PICTURE_SIZE, TOO_LARGE)
}

pub fn too_many_pixels() -> ManageError {
    ManageError::new(10, octo_code::PICTURE_PIXELS, TOO_MANY_PIXELS)
}

pub fn not_readable() -> ManageError {
    ManageError::new(10, octo_code::PICTURE_TYPE, NOT_READABLE)
}

pub fn not_decodable() -> ManageError {
    ManageError::new(10, octo_code::PICTURE_TYPE, NOT_DECODABLE)
}

pub fn both() -> ManageError {
    ManageError::new(10, octo_code::PICTURE_BOTH, BOTH)
}

/// Whether `name` (an endpoint name without `.view`) is one of the upload routes.
pub fn is_upload_endpoint(name: &str) -> bool {
    UPLOAD_ENDPOINTS
        .iter()
        .any(|upload| upload.eq_ignore_ascii_case(name))
}

/// The body of an upload the family gate left unread, for the handler to read once the query's
/// sign-in checks out.
#[derive(Clone)]
pub struct UploadBody(Arc<parking_lot::Mutex<Option<Body>>>);

impl UploadBody {
    pub fn new(body: Body) -> Self {
        Self(Arc::new(parking_lot::Mutex::new(Some(body))))
    }

    /// The body, the first time only.
    pub fn take(&self) -> Option<Body> {
        self.0.lock().take()
    }
}

/// What an upload request carries, as its headers say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Branch {
    /// A cover found by `findCovers`, by its token; no body.
    Candidate(String),
    /// A picture in the body.
    Upload,
}

/// The body length the request states, when it states one that parses.
pub fn stated_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// The first check, from the headers alone. A `candidate` carries no body, so a positive stated
/// length is refused; anything else must be one of [`IMAGE_TYPES`].
pub fn content_gate(headers: &HeaderMap, candidate: Option<&str>) -> Result<Branch, ManageError> {
    if let Some(token) = candidate.map(str::trim).filter(|token| !token.is_empty()) {
        if stated_length(headers).is_some_and(|length| length > 0) {
            return Err(both());
        }
        return Ok(Branch::Candidate(token.to_string()));
    }
    let kind = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let media = kind.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if IMAGE_TYPES.contains(&media.as_str()) {
        Ok(Branch::Upload)
    } else {
        Err(ManageError::new(10, octo_code::PICTURE_TYPE, WRONG_TYPE))
    }
}

/// The picture body: refused unread when its stated length is over [`UPLOAD_LIMIT`], and cut
/// off there when it is chunked.
pub async fn read_upload(headers: &HeaderMap, body: Body) -> Result<Bytes, ManageError> {
    if stated_length(headers).is_some_and(|length| length > UPLOAD_LIMIT as u64) {
        return Err(too_large());
    }
    axum::body::to_bytes(body, UPLOAD_LIMIT)
        .await
        .map_err(|_| too_large())
}

/// A `candidate` request's body, which must be empty: the first piece of data refuses it, so at
/// most one piece is read.
pub async fn read_empty(body: Body) -> Result<(), ManageError> {
    let mut body = body;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| both())?;
        if frame.data_ref().is_some_and(|data| !data.is_empty()) {
            return Err(both());
        }
    }
    Ok(())
}

/// A picture ready to store: a JPEG and its size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// The picture's format from its own first bytes: JPEG, PNG or WebP, else refused.
pub fn sniff(bytes: &[u8]) -> Result<ImageFormat, ManageError> {
    match image::guess_format(bytes) {
        Ok(format @ (ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)) => Ok(format),
        _ => Err(not_readable()),
    }
}

/// Refuses a picture of more than [`PIXEL_LIMIT`] pixels.
pub fn check_pixels(width: u32, height: u32) -> Result<(), ManageError> {
    if u64::from(width) * u64::from(height) > PIXEL_LIMIT {
        Err(too_many_pixels())
    } else {
        Ok(())
    }
}

/// The picture as a JPEG of at most `max_side` px on its longer side at `quality`, upright by
/// its EXIF orientation. The size comes from the header and is checked before any decoding.
/// Blocking: call through [`prepare`].
pub fn to_jpeg(bytes: &[u8], max_side: u32, quality: u8) -> Result<Picture, ManageError> {
    let format = sniff(bytes)?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_alloc = Some(DECODE_ALLOC);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|_| not_decodable())?;
    let (width, height) = decoder.dimensions();
    check_pixels(width, height)?;
    let orientation = decoder.orientation().map_err(|_| not_decodable())?;
    let _one = ENCODING.lock();
    let mut image = DynamicImage::from_decoder(decoder).map_err(|_| not_decodable())?;
    image.apply_orientation(orientation);
    if image.width().max(image.height()) > max_side {
        image = image.resize(max_side, max_side, FilterType::CatmullRom);
    }
    let rgb = image.to_rgb8();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, quality)
        .encode_image(&rgb)
        .map_err(|_| not_decodable())?;
    Ok(Picture {
        width: rgb.width(),
        height: rgb.height(),
        jpeg,
    })
}

/// [`to_jpeg`] on a blocking thread.
pub async fn prepare(bytes: Bytes, max_side: u32, quality: u8) -> Result<Picture, ManageError> {
    tokio::task::spawn_blocking(move || to_jpeg(&bytes, max_side, quality))
        .await
        .map_err(|error| ManageError::new(0, "", format!("Octo couldn't read that picture: {error}")))?
}
