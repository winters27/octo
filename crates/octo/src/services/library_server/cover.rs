//! Cover art extraction, sidecar lookup, resizing, and HTTP cache headers for Octo's own library.
//!
//! Embedded art is read from audio files via `octo_media::tags::TagFile` (with a `lofty` fallback
//! for containers `TagFile` does not open) on Tokio's blocking pool so worker threads never wait
//! on disk I/O or image decoding. Sidecar images in the track's or album's folder act as fallback
//! (or primary for albums without embedded art). Real artwork always returns `Last-Modified` and
//! `ETag` headers; missing artwork returns `None` so callers can answer with a stand-in that
//! carries no `Last-Modified` header and is never cached as real art.

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use lofty::config::{ParseOptions, ParsingMode};
use lofty::file::TaggedFileExt;
use lofty::picture::PictureType;
use octo_media::cover::cover_image;
use octo_media::tags::{TagFile, front_cover};
use tokio::sync::Semaphore;

use crate::services::gate::file_lock::with_header_lock;

use super::query::CoverTarget;

/// Allowed bounds for the Subsonic `size` cover parameter (pixels on the longer side).
const MIN_COVER_SIZE: u32 = 32;
const MAX_COVER_SIZE: u32 = 2400;
const RESIZE_JPEG_QUALITY: u8 = 85;
pub const MAX_CONCURRENT_COVER_EXTRACTS: usize = 16;
const MAX_SIDECAR_BYTES: u64 = 32 * 1024 * 1024;

static COVER_EXTRACT_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_COVER_EXTRACTS)));

/// Returns the number of currently available cover-extraction semaphore permits.
pub fn available_cover_extract_permits() -> usize {
    COVER_EXTRACT_SEMAPHORE.available_permits()
}

/// Standard sidecar cover filenames checked when `folder.images` is empty or unavailable.
const FALLBACK_SIDECAR_NAMES: &[&str] = &[
    "cover.jpg",
    "cover.jpeg",
    "cover.png",
    "cover.webp",
    "folder.jpg",
    "folder.jpeg",
    "folder.png",
    "folder.webp",
    "front.jpg",
    "front.jpeg",
    "front.png",
    "album.jpg",
    "album.jpeg",
    "album.png",
    "artwork.jpg",
    "artwork.png",
];

/// Preferred sidecar filename stems in priority order when selecting from `folder.images`.
const PREFERRED_STEMS: &[&str] = &["cover", "folder", "front", "album", "artwork", "thumb"];

/// Extracted (and optionally resized) artwork ready to send as an HTTP image response.
#[derive(Debug, Clone)]
pub struct CoverArtBytes {
    pub bytes: Bytes,
    pub content_type: String,
    pub last_modified: String,
    pub etag: String,
}

/// Extracts cover art for `target` on the blocking pool, resizing when `requested_size` is
/// positive (clamped to `32..=2400`). Returns `None` when no readable artwork exists.
pub async fn extract_cover(target: CoverTarget, requested_size: Option<i32>) -> Option<CoverArtBytes> {
    let permit = COVER_EXTRACT_SEMAPHORE.clone().acquire_owned().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        extract_cover_sync(&target, requested_size)
    })
    .await
    .ok()
    .flatten()
}

fn extract_cover_sync(target: &CoverTarget, requested_size: Option<i32>) -> Option<CoverArtBytes> {
    let clamped_size = requested_size
        .filter(|&sz| sz > 0)
        .map(|sz| (sz as u32).clamp(MIN_COVER_SIZE, MAX_COVER_SIZE));

    let found = if target.prefer_embedded {
        read_embedded_from_target(target).or_else(|| read_sidecar_from_target(target))
    } else {
        read_sidecar_from_target(target).or_else(|| read_embedded_from_target(target))
    };

    let (raw_bytes, source_path) = found?;
    if raw_bytes.is_empty() {
        return None;
    }

    let (final_bytes, content_type) = match clamped_size {
        Some(max_side) => match cover_image::shrink_to(&raw_bytes, max_side, RESIZE_JPEG_QUALITY) {
            Some(shrunk) => (shrunk, "image/jpeg".to_string()),
            None => {
                let mime = cover_image::mime_type(&raw_bytes).to_string();
                (raw_bytes, mime)
            }
        },
        None => {
            let mime = cover_image::mime_type(&raw_bytes).to_string();
            (raw_bytes, mime)
        }
    };

    let (last_modified, etag) = cache_headers_for(&source_path, final_bytes.len(), clamped_size);
    Some(CoverArtBytes {
        bytes: Bytes::from(final_bytes),
        content_type,
        last_modified,
        etag,
    })
}

fn read_embedded_from_target(target: &CoverTarget) -> Option<(Vec<u8>, PathBuf)> {
    let path = target.audio_path.as_deref()?;
    let data = read_embedded_picture(path)?;
    Some((data, path.to_path_buf()))
}

fn read_embedded_picture(path: &Path) -> Option<Vec<u8>> {
    with_header_lock(path, || read_embedded_picture_unlocked(path))
}

fn read_embedded_picture_unlocked(path: &Path) -> Option<Vec<u8>> {
    // Fast path: 64 KB buffered reader + `read_properties(false)` skips audio-frame decoding and
    // unbuffered syscalls when extracting only embedded artwork.
    if let Ok(file) = std::fs::File::open(path) {
        let reader = BufReader::with_capacity(64 * 1024, file);
        let options = ParseOptions::new()
            .parsing_mode(ParsingMode::Relaxed)
            .read_properties(false)
            .read_cover_art(true);
        if let Ok(probe) = lofty::probe::Probe::new(reader)
            .options(options)
            .guess_file_type()
            && let Ok(tagged) = probe.read()
            && let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag())
        {
            let pictures = tag.pictures();
            if let Some(chosen) = pictures
                .iter()
                .find(|p| p.pic_type() == PictureType::CoverFront)
                .or_else(|| pictures.first())
                && !chosen.data().is_empty()
            {
                return Some(chosen.data().to_vec());
            }
        }
    }
    if let Ok(file) = TagFile::open(path)
        && let Some(picture) = front_cover(&file)
        && !picture.data.is_empty()
    {
        return Some(picture.data);
    }
    None
}

fn read_bounded_sidecar(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SIDECAR_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

fn read_sidecar_from_target(target: &CoverTarget) -> Option<(Vec<u8>, PathBuf)> {
    let dir = target.folder_dir.as_deref()?;
    if !dir.is_dir() {
        return None;
    }
    if !target.folder_images.is_empty() {
        let mut candidates: Vec<&str> = target.folder_images.iter().map(String::as_str).collect();
        candidates.sort_by_key(|name| sidecar_rank(name));
        for name in candidates {
            let candidate = dir.join(name);
            if let Some(bytes) = read_bounded_sidecar(&candidate) {
                return Some((bytes, candidate));
            }
        }
    }
    if target.folder_indexed {
        return None;
    }
    for name in FALLBACK_SIDECAR_NAMES {
        let candidate = dir.join(name);
        if let Some(bytes) = read_bounded_sidecar(&candidate) {
            return Some((bytes, candidate));
        }
    }
    None
}

fn sidecar_rank(filename: &str) -> (usize, String) {
    let lower = filename.to_ascii_lowercase();
    let stem = Path::new(&lower)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let pos = PREFERRED_STEMS
        .iter()
        .position(|&p| p == stem)
        .unwrap_or(PREFERRED_STEMS.len());
    (pos, lower)
}

fn cache_headers_for(path: &Path, byte_len: usize, size: Option<u32>) -> (String, String) {
    let modified = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .unwrap_or_else(|_| SystemTime::now());
    let last_modified = httpdate::fmt_http_date(modified);
    let nanos = modified
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let size_tag = size.unwrap_or(0);
    let etag = format!("\"{byte_len:x}-{nanos:x}-{size_tag}\"");
    (last_modified, etag)
}

#[cfg(test)]
pub(crate) fn embedded_picture_for_tests(path: &Path) -> Option<Vec<u8>> {
    read_embedded_picture(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    static PERMIT_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn sidecar_exceeding_32_mib_is_skipped_in_favor_of_bounded_candidate() {
        let _guard = PERMIT_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let huge = dir.path().join("cover.jpg");
        let f = std::fs::File::create(&huge).expect("create huge sidecar");
        f.set_len(MAX_SIDECAR_BYTES + 1).expect("set huge length");
        drop(f);

        let small = dir.path().join("folder.jpg");
        let jpeg_stub = [0xFFu8, 0xD8, 0xFF, 0xD9];
        std::fs::write(&small, jpeg_stub).expect("write fallback sidecar");

        let target = CoverTarget {
            audio_path: None,
            folder_dir: Some(dir.path().to_path_buf()),
            folder_images: vec!["cover.jpg".to_string(), "folder.jpg".to_string()],
            folder_indexed: true,
            prefer_embedded: false,
        };
        let extracted = extract_cover(target, None).await.expect("fallback sidecar");
        assert_eq!(extracted.bytes.as_ref(), &jpeg_stub);
        assert_eq!(
            COVER_EXTRACT_SEMAPHORE.available_permits(),
            MAX_CONCURRENT_COVER_EXTRACTS
        );
    }

    #[tokio::test]
    async fn cancelled_extract_cover_holds_owned_permit_until_blocking_work_finishes() {
        let _guard = PERMIT_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let audio = dir.path().join("blocked.flac");
        std::fs::write(&audio, b"not-a-valid-flac").expect("seed audio");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let locked_path = audio.clone();
        let holder = std::thread::spawn(move || {
            with_header_lock(&locked_path, || {
                entered_tx.send(()).expect("signal entered");
                let _ = release_rx.recv();
            });
        });
        entered_rx.recv().expect("header lock acquired");

        let target = CoverTarget {
            audio_path: Some(audio),
            folder_dir: None,
            folder_images: Vec::new(),
            folder_indexed: false,
            prefer_embedded: true,
        };
        let task = tokio::spawn(extract_cover(target, None));

        for _ in 0..200 {
            if COVER_EXTRACT_SEMAPHORE.available_permits() == MAX_CONCURRENT_COVER_EXTRACTS - 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            COVER_EXTRACT_SEMAPHORE.available_permits(),
            MAX_CONCURRENT_COVER_EXTRACTS - 1,
            "extract_cover must acquire a semaphore permit before entering spawn_blocking"
        );

        task.abort();
        let _ = task.await;
        assert_eq!(
            COVER_EXTRACT_SEMAPHORE.available_permits(),
            MAX_CONCURRENT_COVER_EXTRACTS - 1,
            "dropping the async future must not release the permit while blocking work still runs"
        );

        release_tx.send(()).expect("release header lock");
        holder.join().expect("holder thread joined");

        for _ in 0..200 {
            if COVER_EXTRACT_SEMAPHORE.available_permits() == MAX_CONCURRENT_COVER_EXTRACTS {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            COVER_EXTRACT_SEMAPHORE.available_permits(),
            MAX_CONCURRENT_COVER_EXTRACTS
        );
    }
}
