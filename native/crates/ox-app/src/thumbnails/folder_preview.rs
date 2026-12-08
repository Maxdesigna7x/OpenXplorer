// SPDX-License-Identifier: AGPL-3.0-only
//! Fast, non-blocking Windows 11-style folder content previews.
//!
//! For local folders in large icon/tile views:
//! - Empty folder -> closed vectorial folder
//! - Folder with non-media files -> closed folder with crisp white paper sheet
//! - Folder containing an image or video -> 3-layer open folder with the media
//!   thumbnail tucked between the back flap and angled front flap.
//!
//! Directory scanning runs off the main thread on a bounded worker pool,
//! inspects at most `MAX_SCAN_ENTRIES` visible entries, skips network mounts
//! when `remote_previews` is off, and caches both folder content state and
//! composed GPU paintables so scrolling is instantaneous.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::time::UNIX_EPOCH;

use gtk::prelude::*;
use gtk::{gdk, gio};

use super::{PreviewPolicy, PreviewRequest, Slots};
use crate::icons::folder_art;

/// Maximum visible directory entries inspected when looking for a previewable
/// image or video inside a folder.
const MAX_SCAN_ENTRIES: usize = 32;
/// Maximum cached folder content scan results.
const MAX_SCAN_CACHE: usize = 1024;
/// Maximum cached composed folder paintables.
const MAX_COMPOSED_CACHE: usize = 512;

#[derive(Debug, Clone)]
struct MediaChild {
    uri: String,
    content_type: String,
    modified: Option<u64>,
}

#[derive(Debug, Clone)]
enum FolderContent {
    Empty,
    HasFiles,
    Media(MediaChild),
}

type ScanKey = (String, Option<u64>);
type ComposedKey = (String, Option<u64>, u32, i32);

thread_local! {
    static SCAN_CACHE: RefCell<HashMap<ScanKey, FolderContent>> = RefCell::new(HashMap::new());
    static COMPOSED_CACHE: RefCell<HashMap<ComposedKey, gdk::Paintable>> = RefCell::new(HashMap::new());
    static SCAN_SLOTS: Rc<Slots> = Rc::new(Slots::new(4));
}

/// Synchronously returns a cached composed folder paintable if already built
/// for `(uri, modified, rgb, pixels)`.
pub(crate) fn cached(uri: &str, modified: Option<u64>, rgb: u32, pixels: i32) -> Option<gdk::Paintable> {
    COMPOSED_CACHE.with_borrow(|cache| cache.get(&(uri.to_owned(), modified, rgb, pixels)).cloned())
}

/// Synchronously returns the highest-resolution cached composed folder
/// paintable for `uri` and `rgb` (used by the Details pane to avoid flashing).
pub(crate) fn cached_for_uri(uri: &str, rgb: u32) -> Option<gdk::Paintable> {
    COMPOSED_CACHE.with_borrow(|cache| {
        cache
            .iter()
            .filter(|((k_uri, _, k_rgb, _), _)| k_uri == uri && *k_rgb == rgb)
            .max_by_key(|((_, _, _, px), _)| *px)
            .map(|(_, paintable)| paintable.clone())
    })
}

/// Asynchronously scans a local folder (using cache when fresh) and returns a
/// composed Windows 11-style paintable (`folder_with_paper` or
/// `open_folder_with_thumbnail`), or `None` if the folder is empty (so the
/// base closed vectorial folder stays shown).
pub(crate) async fn resolve(
    uri: String,
    modified: Option<u64>,
    rgb: u32,
    pixels: i32,
    previews: PreviewPolicy,
) -> Option<gdk::Paintable> {
    if !previews.shown || !uri.starts_with("file:") {
        return None;
    }
    if let Some(hit) = cached(&uri, modified, rgb, pixels) {
        return Some(hit);
    }

    let scan_key = (uri.clone(), modified);
    let content = if let Some(hit) = SCAN_CACHE.with_borrow(|cache| cache.get(&scan_key).cloned()) {
        hit
    } else {
        let uri_clone = uri.clone();
        let allow_pictures = previews.pictures;
        let allow_videos = previews.videos;
        let local_only = !previews.remote;
        let scanned = SCAN_SLOTS
            .with(Rc::clone)
            .blocking(move |_| scan_folder_sync(&uri_clone, allow_pictures, allow_videos, local_only))
            .await
            .flatten()?;
        SCAN_CACHE.with_borrow_mut(|cache| {
            if cache.len() >= MAX_SCAN_CACHE {
                cache.clear();
            }
            cache.insert(scan_key, scanned.clone());
        });
        scanned
    };

    let paintable: Option<gdk::Paintable> = match content {
        FolderContent::Empty => None,
        FolderContent::HasFiles => folder_art::folder_with_paper(rgb, pixels).map(Into::into),
        FolderContent::Media(child) => {
            let req = PreviewRequest {
                uri: child.uri,
                content_type: child.content_type,
                modified: child.modified,
                pixels: pixels.clamp(64, 256),
                local_only: !previews.remote,
                existing_only: false,
                target_uri: None,
            };
            let tex = if let Some((tex, _)) = super::cached_preview(&req) {
                Some(tex)
            } else {
                super::preview(req).await
            };
            match tex {
                Some(tex) => folder_art::compose_folder_with_thumbnail(rgb, &tex, pixels),
                None => folder_art::folder_with_paper(rgb, pixels).map(Into::into),
            }
        }
    };

    if let Some(ref paintable) = paintable {
        COMPOSED_CACHE.with_borrow_mut(|cache| {
            if cache.len() >= MAX_COMPOSED_CACHE {
                cache.clear();
            }
            cache.insert((uri, modified, rgb, pixels), paintable.clone());
        });
    }
    paintable
}

fn scan_folder_sync(
    uri: &str,
    allow_pictures: bool,
    allow_videos: bool,
    local_only: bool,
) -> Option<FolderContent> {
    let path = gio::File::for_uri(uri).path()?;
    if local_only && super::is_on_network_filesystem(&path) {
        return None;
    }
    let entries = std::fs::read_dir(&path).ok()?;
    let mut has_any = false;
    let mut video_fallback: Option<MediaChild> = None;

    for entry in entries.flatten().take(MAX_SCAN_ENTRIES) {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        has_any = true;
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if !file_type.is_file() {
            continue;
        }
        let child_path = entry.path();
        if let Some((mime, is_video)) = media_mime(&child_path, allow_pictures, allow_videos) {
            let modified = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
            let child = MediaChild {
                uri: gio::File::for_path(&child_path).uri().to_string(),
                content_type: mime.to_owned(),
                modified,
            };
            if !is_video {
                // Prefer an image immediately when found.
                return Some(FolderContent::Media(child));
            }
            if video_fallback.is_none() {
                video_fallback = Some(child);
            }
        }
    }

    if let Some(video) = video_fallback {
        Some(FolderContent::Media(video))
    } else if has_any {
        Some(FolderContent::HasFiles)
    } else {
        Some(FolderContent::Empty)
    }
}

fn media_mime(path: &Path, allow_pictures: bool, allow_videos: bool) -> Option<(&'static str, bool)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if allow_pictures {
        let img = match ext.as_str() {
            "jpg" | "jpeg" => Some("image/jpeg"),
            "png" => Some("image/png"),
            "webp" => Some("image/webp"),
            "gif" => Some("image/gif"),
            "bmp" => Some("image/bmp"),
            "avif" => Some("image/avif"),
            "heic" | "heif" => Some("image/heic"),
            "tif" | "tiff" => Some("image/tiff"),
            _ => None,
        };
        if let Some(mime) = img {
            return Some((mime, false));
        }
    }
    if allow_videos {
        let vid = match ext.as_str() {
            "mp4" | "m4v" => Some("video/mp4"),
            "mkv" => Some("video/x-matroska"),
            "webm" => Some("video/webm"),
            "mov" => Some("video/quicktime"),
            "avi" => Some("video/x-msvideo"),
            "wmv" => Some("video/x-ms-wmv"),
            _ => None,
        };
        if let Some(mime) = vid {
            return Some((mime, true));
        }
    }
    None
}
