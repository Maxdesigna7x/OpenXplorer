// SPDX-License-Identifier: AGPL-3.0-only
//! The content preview of the details pane (PROP-011), as Dolphin's
//! Information panel and Explorer's Preview pane show it: a scaled picture
//! of an image, the cached thumbnail of another document, and an inline
//! player for audio and video, which never starts on its own. An image's
//! dimensions and a recording's length join the Properties rows
//! (PROP-013).
//!
//! Everything is read off the main thread, and a preview that arrives
//! after the selection changed is dropped. Pictures are decoded through
//! [`picture_guard`]: one over its pixel limit, damaged, slow or
//! animated keeps the type icon (an animation shows its first frame), as
//! Explorer's Preview pane does, and a picture too large to preview
//! still lists its dimensions, read from its header.

use std::path::PathBuf;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib};
use ox_core::entry::{thumbnail_path, THUMBNAIL_ATTRIBUTES};

use super::content::MediaPreview;
use super::DetailsPane;
use crate::folder_view::cells::CUSTOM_ICON;
use crate::icons::{Art, ArtImage};
use crate::picture_guard::{self, Limits, Refusal};

/// Images larger than this are not decoded for the pane.
const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
/// The art above the controls of an audio file.
const AUDIO_ART_SIZE: i32 = 64;
/// Decoding bounds wide enough to stay sharp when the user widens the Details pane.
const PREVIEW_WIDTH: i32 = 440;
const PREVIEW_HEIGHT: i32 = 340;
/// Horizontal padding inside `.details-inner` (12px each side).
const PANE_HORIZONTAL_PADDING: i32 = 24;
/// Minimum visual height of a picture preview in the Details pane.
const MIN_DISPLAY_HEIGHT: i32 = 72;
/// Maximum visual height of a picture preview so Details rows remain visible below.
const MAX_DISPLAY_HEIGHT: i32 = 220;
/// Default visual height of a video stage inside the Details pane.
const VIDEO_STAGE_HEIGHT: i32 = 150;

impl DetailsPane {
    /// Available inner width of the preview frame inside the pane.
    fn preview_frame_width(&self) -> i32 {
        let pane_w = self.width();
        let effective = if pane_w > 0 { pane_w } else { super::PANE_WIDTH };
        (effective - PANE_HORIZONTAL_PADDING).clamp(180, PREVIEW_WIDTH)
    }

    /// Shows `media` in the preview area, or the item's art without one.
    /// The same media as before stays as it is, so a player keeps playing
    /// and a picture is not decoded again when the pane is redrawn for
    /// another reason; nothing is read while the pane is hidden.
    pub(super) fn show_media(&self, media: Option<&MediaPreview>) {
        let imp = self.imp();
        let media = media.filter(|_| self.is_visible());
        if imp.shown_media.borrow().as_ref() == media {
            // The rows it found stay with the Details rows.
            return;
        }
        imp.shown_media.replace(media.cloned());
        if !imp.media_rows.borrow().is_empty() {
            imp.media_rows.borrow_mut().clear();
            self.redraw_properties();
        }
        let generation = imp.media_generation.get().wrapping_add(1);
        imp.media_generation.set(generation);
        let Some(media) = media else {
            self.set_preview_widget(None);
            return;
        };

        // Synchronous fast-path: if the main folder view already decoded a
        // thumbnail or composed a folder preview in memory, show it immediately
        // so switching selection never flashes the default placeholder icon.
        let showed_cached = match media {
            MediaPreview::Image { path, .. } => {
                let uri = gio::File::for_path(path).uri().to_string();
                if let Some(tex) = crate::thumbnails::cached_preview_for_uri(&uri) {
                    self.show_paintable_preview(tex.upcast_ref(), tex.width(), tex.height());
                    true
                } else {
                    false
                }
            }
            MediaPreview::Document { uri } => {
                if let Some(tex) = crate::thumbnails::cached_preview_for_uri(uri) {
                    self.show_paintable_preview(tex.upcast_ref(), tex.width(), tex.height());
                    true
                } else {
                    false
                }
            }
            MediaPreview::Folder { uri } => {
                let rgb = imp
                    .icon_options
                    .get()
                    .folder_color
                    .unwrap_or(crate::icons::folder_art::DEFAULT_FOLDER_COLOR);
                if let Some(paintable) = crate::thumbnails::folder_preview::cached_for_uri(uri, rgb) {
                    self.show_folder_preview_paintable(&paintable);
                    true
                } else {
                    false
                }
            }
            MediaPreview::Recording { .. } => false,
        };
        if !showed_cached {
            self.set_preview_widget(None);
        }

        match media {
            MediaPreview::Image { path, size } if *size <= MAX_IMAGE_BYTES => {
                self.load_picture(generation, Some(path.clone()), None, true);
            }
            // Too many bytes to decode for the pane: the thumbnail the
            // views made of it, when there is one, as for a document.
            MediaPreview::Image { path, .. } => {
                let uri = gio::File::for_path(path).uri().to_string();
                self.load_picture(generation, None, Some(uri), false);
            }
            MediaPreview::Document { uri } => self.load_picture(generation, None, Some(uri.clone()), false),
            MediaPreview::Folder { uri } => self.load_folder_picture(generation, uri.clone()),
            MediaPreview::Recording {
                uri,
                local_only,
                is_video,
                art,
            } => self.load_player(generation, uri.clone(), *local_only, *is_video, *art),
        }
    }

    fn show_paintable_preview(&self, paintable: &gdk::Paintable, width: i32, height: i32) {
        let picture = gtk::Picture::for_paintable(paintable);
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_can_shrink(true);
        picture.set_hexpand(true);
        picture.set_size_request(
            -1,
            preview_height_for_width(self.preview_frame_width(), width, height),
        );
        picture.add_css_class("detail-picture");
        picture.update_property(&[gtk::accessible::Property::Label(&ox_core::i18n::gettext(
            "Preview",
        ))]);
        self.set_preview_widget(Some(picture.upcast_ref()));
    }

    fn show_folder_preview_paintable(&self, paintable: &gdk::Paintable) {
        let picture = gtk::Picture::for_paintable(paintable);
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_can_shrink(true);
        picture.set_halign(gtk::Align::Center);
        picture.set_size_request(92, 92);
        picture.add_css_class("detail-folder-preview");
        picture.update_property(&[gtk::accessible::Property::Label(&ox_core::i18n::gettext(
            "Preview",
        ))]);
        self.set_preview_widget(Some(picture.upcast_ref()));
    }

    /// Puts `widget` in the preview area in place of the art, or the art
    /// back for `None`.
    pub(super) fn set_preview_widget(&self, widget: Option<&gtk::Widget>) {
        let imp = self.imp();
        let art = imp.preview.upcast_ref::<gtk::Widget>();
        let widget = widget.unwrap_or(art);
        if imp.preview_area.center_widget().as_ref() != Some(widget) {
            imp.preview_area.set_center_widget(Some(widget));
        }
        let is_picture = widget.is::<gtk::Picture>();
        crate::window::widget_tree::toggle_class(&*imp.preview_area, "has-picture", is_picture);
    }

    /// Shows the folder's custom icon, explicit folder picture, or layered
    /// Windows 11-style open/paper folder preview matching the large icon view.
    fn load_folder_picture(&self, generation: u64, uri: String) {
        let pane = self.downgrade();
        let display = self.display();
        let scale = self.scale_factor().max(1);
        let direction = self.direction();
        let options = self.imp().icon_options.get();
        let rgb = options
            .folder_color
            .unwrap_or(crate::icons::folder_art::DEFAULT_FOLDER_COLOR);
        glib::spawn_future_local(async move {
            // 1. Custom icon takes priority (matches the folder view).
            let custom = crate::folder_view::cells::CustomIcon::for_local_uri(&uri).await;
            if let Some(paintable) = custom.paintable(&display, 120, scale, direction).await {
                if let Some(pane) = pane.upgrade() {
                    if pane.imp().media_generation.get() == generation {
                        pane.show_folder_preview_paintable(&paintable);
                    }
                }
                return;
            }
            // 2. Explicit metadata::folder-picture.
            let picture = folder_picture(&uri).await;
            let Some(pane) = pane.upgrade() else {
                return;
            };
            if pane.imp().media_generation.get() != generation {
                return;
            }
            if let Some(path) = picture.and_then(|picture| local_picture_path(&picture)) {
                pane.load_picture(generation, Some(path), None, false);
                return;
            }
            // 3. Layered Windows 11 folder preview (paper sheet or media thumbnail).
            let use_vector = options.theme == ox_core::settings::IconThemeChoice::Desktop
                || options.folder_color.is_some();
            if use_vector {
                let policy = crate::thumbnails::PreviewPolicy {
                    shown: true,
                    remote: false,
                    size_limit: Some(ox_core::settings::PREVIEW_SIZE_LIMIT),
                    pictures: true,
                    videos: true,
                    documents: false,
                };
                let pixels = (128 * scale).clamp(128, 256);
                if let Some(paintable) =
                    crate::thumbnails::folder_preview::resolve(uri, None, rgb, pixels, policy).await
                {
                    if pane.imp().media_generation.get() == generation {
                        pane.show_folder_preview_paintable(&paintable);
                    }
                }
            }
        });
    }

    /// Reads again the picture of the item at `uri`, if the pane shows
    /// it: its custom icon or folder picture changed. True when it did.
    pub(in crate::window) fn reread_picture_of(&self, uri: &str) -> bool {
        let imp = self.imp();
        let shown = imp.shown_media.borrow().clone();
        let Some(media) = shown.filter(|media| media.is_of(uri)) else {
            return false;
        };
        imp.shown_media.replace(None);
        self.show_media(Some(&media));
        true
    }

    /// Decodes the image at `path`, or the cached thumbnail of the item at
    /// `uri`, scaled to the preview area, and shows it if the selection is
    /// still `generation`'s; an image's own size, from its header, joins
    /// the rows when `names_dimensions`.
    fn load_picture(
        &self,
        generation: u64,
        path: Option<PathBuf>,
        uri: Option<String>,
        names_dimensions: bool,
    ) {
        let pane = self.downgrade();
        let is_image = names_dimensions;
        let scale = self.scale_factor().max(1);
        glib::spawn_future_local(async move {
            let decoded = gio::spawn_blocking(move || {
                // A file of the item's own (an image, a folder's picture)
                // may be as large as a picture shown in the app; one from
                // the thumbnail cache no larger than a thumbnail.
                let (path, limits) = match path {
                    Some(path) => (path, Limits::DISPLAY),
                    None => (cached_thumbnail(uri.as_deref()?)?, Limits::THUMBNAIL_FILE),
                };
                let preview = (PREVIEW_WIDTH * scale, PREVIEW_HEIGHT * scale);
                let file = gio::File::for_path(&path);
                match picture_guard::decode_to_fit(&file, preview.0, preview.1, limits, None) {
                    Ok(picture) => Some((
                        Some(gdk::Texture::for_pixbuf(&picture.pixbuf)),
                        (picture.width, picture.height),
                    )),
                    // Too large to decode: the thumbnail a desktop
                    // thumbnailer made of it for the views, when there is
                    // one, else the type icon; the header's size is still
                    // listed.
                    Err(Refusal::TooLarge { width, height }) if width > 0 && height > 0 => {
                        let thumbnail = cached_thumbnail(&file.uri()).and_then(|thumbnail| {
                            let file = gio::File::for_path(thumbnail);
                            picture_guard::decode_to_fit(
                                &file,
                                preview.0,
                                preview.1,
                                Limits::THUMBNAIL_FILE,
                                None,
                            )
                            .ok()
                        });
                        Some((
                            thumbnail.map(|thumbnail| gdk::Texture::for_pixbuf(&thumbnail.pixbuf)),
                            (width, height),
                        ))
                    }
                    Err(_) => None,
                }
            })
            .await;
            let (Some(pane), Ok(Some((texture, size)))) = (pane.upgrade(), decoded) else {
                return;
            };
            if pane.imp().media_generation.get() != generation {
                return;
            }
            if is_image {
                pane.add_media_property(
                    "Dimensions",
                    ox_core::i18n::format_message(
                        "{width} × {height} pixels",
                        &[("width", &size.0.to_string()), ("height", &size.1.to_string())],
                    ),
                );
            }
            let Some(texture) = texture else {
                return;
            };
            pane.show_paintable_preview(texture.upcast_ref(), texture.width(), texture.height());
        });
    }

    /// Finds the path of the recording at `uri` off the main thread, as
    /// the Preview pane's pages find theirs (a share's through its mount,
    /// and with `local_only` none on a network file system), and shows its
    /// player if the selection is still `generation`'s; the item keeps its
    /// art without one.
    fn load_player(&self, generation: u64, uri: String, local_only: bool, is_video: bool, art: Art) {
        let pane = self.downgrade();
        glib::spawn_future_local(async move {
            let path = gio::spawn_blocking(move || {
                ox_core::network::local_path(&uri).filter(|path| super::contents::allowed(path, local_only))
            })
            .await
            .ok()
            .flatten();
            let Some(pane) = pane.upgrade() else {
                return;
            };
            if let Some(path) = path.filter(|_| pane.imp().media_generation.get() == generation) {
                pane.show_player(&path, is_video, art);
            }
        });
    }

    /// An inline player for the audio or video file at `path`; its length
    /// joins the Properties once the stream knows it.
    fn show_player(&self, path: &std::path::Path, is_video: bool, art: Art) {
        let stream = gtk::MediaFile::for_filename(path);
        let player: gtk::Widget = if is_video {
            let column = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(6)
                .hexpand(true)
                .css_classes(["detail-video-box"])
                .build();

            // Aspect-ratio-preserving video surface inside a dark letterbox stage.
            let picture = gtk::Picture::for_paintable(&stream);
            picture.set_content_fit(gtk::ContentFit::Contain);
            picture.set_can_shrink(true);
            picture.set_hexpand(true);
            picture.set_vexpand(true);
            picture.set_size_request(-1, VIDEO_STAGE_HEIGHT);

            let play_btn = gtk::Button::builder()
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .css_classes(["detail-video-play"])
                .build();
            play_btn.set_child(Some(
                &gtk::Label::builder()
                    .label("▶")
                    .css_classes(["detail-video-play-glyph"])
                    .build(),
            ));
            play_btn.connect_clicked(glib::clone!(
                #[weak]
                stream,
                move |_| {
                    if stream.is_playing() {
                        stream.pause();
                    } else {
                        stream.play();
                    }
                }
            ));
            stream.connect_playing_notify(glib::clone!(
                #[weak]
                play_btn,
                move |s| play_btn.set_visible(!s.is_playing())
            ));

            let click = gtk::GestureClick::new();
            click.connect_released(glib::clone!(
                #[weak]
                stream,
                move |_, _, _, _| {
                    if stream.is_playing() {
                        stream.pause();
                    } else {
                        stream.play();
                    }
                }
            ));
            picture.add_controller(click);

            let stage = gtk::Overlay::builder()
                .child(&picture)
                .hexpand(true)
                .overflow(gtk::Overflow::Hidden)
                .css_classes(["detail-video-stage"])
                .build();
            stage.add_overlay(&play_btn);

            let controls = gtk::MediaControls::new(Some(&stream));
            controls.add_css_class("detail-video-controls");

            column.append(&stage);
            column.append(&controls);
            column.upcast()
        } else {
            let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
            column.append(&ArtImage::new(art, AUDIO_ART_SIZE));
            column.append(&gtk::MediaControls::new(Some(&stream)));
            column.set_hexpand(true);
            column.upcast()
        };
        self.set_preview_widget(Some(&player));
        // Dolphin's "auto-play": off unless the user turned it on.
        if self.imp().options.borrow().auto_play {
            stream.play();
        }
        let generation = self.imp().media_generation.get();
        let pane = self.downgrade();
        stream.connect_prepared_notify(move |stream| {
            let Some(pane) = pane.upgrade() else {
                return;
            };
            let micros = stream.duration();
            if pane.imp().media_generation.get() == generation && stream.is_prepared() && micros > 0 {
                pane.add_media_property("Length", length_text(micros));
            }
        });
    }
}

impl DetailsPane {
    /// Adds the row `name` that the media shown says, unless the reader
    /// gave it already, and keeps it for when the rows are drawn again.
    fn add_media_property(&self, name: &'static str, value: String) {
        self.imp().media_rows.borrow_mut().push((name, value));
        self.redraw_properties();
    }
}

/// The picture the pane shows for the local folder at `uri` in place of
/// its art, as Windows' Details pane shows a customized folder: its
/// custom icon (PROP-016, `metadata::custom-icon`, which the file list
/// draws too), read at low priority.
///
/// Shared hook (PROP-037): the Customize tab's folder picture, read by
/// `folder_view::cells::folder_picture_of` on the customize-tab branch,
/// comes first once both branches are merged:
/// `if let Some(picture) = folder_picture_of(uri).await { return Some(picture); }`.
/// Both are announced the same way: OK or Apply on the Customize tab
/// calls `BrowserWindow::refresh_item_icon` in every window, which has
/// the pane read its picture again ([`DetailsPane::reread_picture_of`]).
async fn folder_picture(uri: &str) -> Option<String> {
    let info = gio::File::for_uri(uri)
        .query_info_future(CUSTOM_ICON, gio::FileQueryInfoFlags::NONE, glib::Priority::LOW)
        .await
        .ok()?;
    info.attribute_string(CUSTOM_ICON)
        .filter(|picture| !picture.is_empty())
        .map(|picture| picture.to_string())
}

/// The local file a picture's location names: a `file:` URI or a path.
fn local_picture_path(picture: &str) -> Option<PathBuf> {
    if picture.starts_with('/') {
        return Some(PathBuf::from(picture));
    }
    gio::File::for_uri(picture)
        .path()
        .filter(|_| picture.starts_with("file:"))
}

/// The valid cached thumbnail of the item at `uri`.
fn cached_thumbnail(uri: &str) -> Option<PathBuf> {
    let info = gio::File::for_uri(uri)
        .query_info(
            THUMBNAIL_ATTRIBUTES,
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok()?;
    thumbnail_path(&info)
}

/// The display height of a picture `width` by `height` pixels shown inside a
/// preview frame of `frame_width` logical pixels: wide photos hug their exact
/// aspect ratio vertically (zero wasted vertical letterboxing), while square
/// and portrait images cap at a compact maximum so Details rows stay visible.
fn preview_height_for_width(frame_width: i32, width: i32, height: i32) -> i32 {
    let max_h = (frame_width * 4 / 5).clamp(132, MAX_DISPLAY_HEIGHT);
    if width <= 0 || height <= 0 {
        return max_h;
    }
    let scaled = i64::from(frame_width) * i64::from(height) / i64::from(width);
    let min_h = MIN_DISPLAY_HEIGHT.min(max_h);
    i32::try_from(scaled.clamp(i64::from(min_h), i64::from(max_h))).unwrap_or(max_h)
}

/// A length in microseconds as `1:02:03` or `2:03`.
fn length_text(micros: i64) -> String {
    let seconds = micros / 1_000_000;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_as_tall_as_its_shape_needs() {
        let frame_w = 238;
        let cap = (frame_w * 4 / 5).clamp(132, MAX_DISPLAY_HEIGHT);
        assert_eq!(preview_height_for_width(frame_w, 4000, 3000), 178);
        assert_eq!(preview_height_for_width(frame_w, 1920, 1080), 133);
        assert_eq!(
            preview_height_for_width(frame_w, 1000, 1000),
            cap,
            "a square picture is held to the compact cap"
        );
        assert_eq!(
            preview_height_for_width(frame_w, 1000, 3000),
            cap,
            "a tall picture is held"
        );
        assert_eq!(preview_height_for_width(frame_w, 0, 0), cap);
    }

    #[test]
    fn a_length_reads_as_a_clock() {
        assert_eq!(length_text(125_000_000), "2:05");
        assert_eq!(length_text(3_723_000_000), "1:02:03");
    }
}
