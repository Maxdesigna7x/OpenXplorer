// SPDX-License-Identifier: AGPL-3.0-only
//! Layered vectorial Windows 11-style folder icons rendered with Cairo and
//! cached as GPU textures (`gdk::Texture`).
//!
//! Because each layer (back flap, white paper sheet or media thumbnail, front
//! flap with gradient + bevel) is drawn vectorially from a base RGB color,
//! recoloring a folder produces rich, natural highlights and shadows without
//! tinting the paper sheet or media preview inside.

use std::cell::RefCell;
use std::collections::HashMap;

use gtk::prelude::*;
use gtk::{cairo, gdk, glib, graphene, gsk};

/// Default Windows 11 warm gold folder color.
pub(crate) const DEFAULT_FOLDER_COLOR: u32 = 0xff_cb42;

/// Maximum cached base folder layer textures.
const MAX_LAYER_CACHE: usize = 192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LayerKind {
    Closed,
    WithPaper,
    OpenBack,
    OpenFront,
}

type LayerKey = (LayerKind, u32, i32);

thread_local! {
    static LAYER_CACHE: RefCell<HashMap<LayerKey, gdk::Texture>> = RefCell::new(HashMap::new());
}

#[derive(Debug, Clone, Copy)]
struct Rgb {
    r: f64,
    g: f64,
    b: f64,
}

impl Rgb {
    fn from_u32(rgb: u32) -> Self {
        let [_, r, g, b] = rgb.to_be_bytes();
        Self {
            r: f64::from(r) / 255.0,
            g: f64::from(g) / 255.0,
            b: f64::from(b) / 255.0,
        }
    }

    fn to_hsl(self) -> (f64, f64, f64) {
        let max = self.r.max(self.g).max(self.b);
        let min = self.r.min(self.g).min(self.b);
        let l = (max + min) * 0.5;
        let d = max - min;
        if d < 1e-6 {
            return (0.0, 0.0, l);
        }
        let s = if l > 0.5 {
            d / (2.0 - max - min)
        } else {
            d / (max + min)
        };
        let h = if (max - self.r).abs() < 1e-6 {
            ((self.g - self.b) / d + if self.g < self.b { 6.0 } else { 0.0 }) / 6.0
        } else if (max - self.g).abs() < 1e-6 {
            ((self.b - self.r) / d + 2.0) / 6.0
        } else {
            ((self.r - self.g) / d + 4.0) / 6.0
        };
        (h, s, l)
    }

    fn from_hsl(h: f64, s: f64, l: f64) -> Self {
        let s = s.clamp(0.0, 1.0);
        let l = l.clamp(0.0, 1.0);
        if s < 1e-6 {
            return Self { r: l, g: l, b: l };
        }
        let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
        let p = 2.0 * l - q;
        let hue2rgb = |mut t: f64| {
            if t < 0.0 {
                t += 1.0;
            }
            if t > 1.0 {
                t -= 1.0;
            }
            if t < 1.0 / 6.0 {
                p + (q - p) * 6.0 * t
            } else if t < 0.5 {
                q
            } else if t < 2.0 / 3.0 {
                p + (q - p) * (2.0 / 3.0 - t) * 6.0
            } else {
                p
            }
        };
        Self {
            r: hue2rgb(h + 1.0 / 3.0),
            g: hue2rgb(h),
            b: hue2rgb(h - 1.0 / 3.0),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FolderPalette {
    back_top: Rgb,
    back_bottom: Rgb,
    front_top: Rgb,
    front_bottom: Rgb,
    bottom_lip: Rgb,
    bevel_alpha: f64,
}

impl FolderPalette {
    fn from_rgb(rgb: u32) -> Self {
        let base = Rgb::from_u32(rgb);
        let (h, s, l) = base.to_hsl();
        if s < 0.08 && l > 0.88 {
            // Crisp neutral white/silver folder (e.g. Details default white).
            return Self {
                back_top: Rgb::from_hsl(h, 0.0, (l - 0.16).max(0.55)),
                back_bottom: Rgb::from_hsl(h, 0.0, (l - 0.24).max(0.45)),
                front_top: Rgb::from_hsl(h, 0.0, l.min(0.99)),
                front_bottom: Rgb::from_hsl(h, 0.0, (l - 0.08).max(0.75)),
                bottom_lip: Rgb::from_hsl(h, 0.0, (l - 0.20).max(0.50)),
                bevel_alpha: 0.65,
            };
        }
        Self {
            back_top: Rgb::from_hsl(h, (s + 0.08).min(1.0), (l - 0.14).max(0.14)),
            back_bottom: Rgb::from_hsl(h, (s + 0.10).min(1.0), (l - 0.22).max(0.10)),
            front_top: Rgb::from_hsl(h, (s - 0.04).max(0.0), (l + 0.13).min(0.92)),
            front_bottom: Rgb::from_hsl(h, (s + 0.03).min(1.0), (l - 0.02).clamp(0.18, 0.85)),
            bottom_lip: Rgb::from_hsl(h, (s + 0.08).min(1.0), (l - 0.16).max(0.12)),
            bevel_alpha: 0.48,
        }
    }
}

/// Closed Windows 11-style vectorial folder (used for empty folders, Details, List, Quick access).
pub(crate) fn closed_folder(rgb: u32, pixel_size: i32) -> Option<gdk::Texture> {
    cached_layer(LayerKind::Closed, rgb, pixel_size)
}

/// Closed Windows 11-style vectorial folder with a crisp white paper sheet peeking inside
/// (never tinted by the folder color).
pub(crate) fn folder_with_paper(rgb: u32, pixel_size: i32) -> Option<gdk::Texture> {
    cached_layer(LayerKind::WithPaper, rgb, pixel_size)
}

/// Composes an open Windows 11-style folder with `thumbnail` neatly tucked between
/// the back flap and the angled front flap in GPU (`GtkSnapshot`).
pub(crate) fn compose_folder_with_thumbnail(
    rgb: u32,
    thumbnail: &gdk::Texture,
    pixel_size: i32,
) -> Option<gdk::Paintable> {
    let px = pixel_size.clamp(16, 512);
    let back = cached_layer(LayerKind::OpenBack, rgb, px)?;
    let front = cached_layer(LayerKind::OpenFront, rgb, px)?;

    let size = px as f32;
    let snapshot = gtk::Snapshot::new();
    let full = graphene::Rect::new(0.0, 0.0, size, size);

    // Layer 1: open folder back flap.
    snapshot.append_texture(&back, &full);

    // Layer 2: thumbnail tucked inside the folder cavity with rounded corners & cover-fit.
    let slot_x = size * (26.0 / 256.0);
    let slot_y = size * (58.0 / 256.0);
    let slot_w = size * (204.0 / 256.0);
    let slot_h = size * (146.0 / 256.0);
    let radius = size * (10.0 / 256.0);
    let slot_rect = graphene::Rect::new(slot_x, slot_y, slot_w, slot_h);
    let rounded = gsk::RoundedRect::from_rect(slot_rect, radius);

    snapshot.push_rounded_clip(&rounded);
    // Subtle neutral paper backing behind transparent images.
    snapshot.append_color(&gdk::RGBA::new(0.95, 0.96, 0.98, 1.0), &slot_rect);

    let tw = thumbnail.width().max(1) as f32;
    let th = thumbnail.height().max(1) as f32;
    let scale = (slot_w / tw).max(slot_h / th);
    let draw_w = tw * scale;
    let draw_h = th * scale;
    let draw_x = slot_x + (slot_w - draw_w) * 0.5;
    let draw_y = slot_y + (slot_h - draw_h) * 0.35;
    snapshot.append_texture(thumbnail, &graphene::Rect::new(draw_x, draw_y, draw_w, draw_h));
    snapshot.pop();

    // Subtle hairline border around the thumbnail so bright photos stand out cleanly.
    snapshot.append_border(&rounded, &[1.0; 4], &[gdk::RGBA::new(0.0, 0.0, 0.0, 0.12); 4]);

    // Layer 3: angled open folder front flap overlapping the lower half of the thumbnail.
    snapshot.append_texture(&front, &full);

    snapshot.to_paintable(Some(&graphene::Size::new(size, size)))
}

fn cached_layer(kind: LayerKind, rgb: u32, pixel_size: i32) -> Option<gdk::Texture> {
    let px = pixel_size.clamp(16, 512);
    let key = (kind, rgb, px);
    if let Some(tex) = LAYER_CACHE.with_borrow(|cache| cache.get(&key).cloned()) {
        return Some(tex);
    }
    let tex = render_layer(kind, rgb, px)?;
    LAYER_CACHE.with_borrow_mut(|cache| {
        if cache.len() >= MAX_LAYER_CACHE {
            cache.clear();
        }
        cache.insert(key, tex.clone());
    });
    Some(tex)
}

fn render_layer(kind: LayerKind, rgb: u32, px: i32) -> Option<gdk::Texture> {
    let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, px, px).ok()?;
    {
        let cr = cairo::Context::new(&surface).ok()?;
        let s = f64::from(px) / 256.0;
        cr.scale(s, s);
        let palette = FolderPalette::from_rgb(rgb);
        match kind {
            LayerKind::Closed => draw_closed_folder(&cr, palette, false),
            LayerKind::WithPaper => draw_closed_folder(&cr, palette, true),
            LayerKind::OpenBack => draw_open_folder_back(&cr, palette),
            LayerKind::OpenFront => draw_open_folder_front(&cr, palette),
        }
    }
    surface.flush();
    let stride = surface.stride() as usize;
    let data = surface.data().ok()?;
    let bytes = glib::Bytes::from(&*data);
    Some(gdk::MemoryTexture::new(px, px, gdk::MemoryFormat::B8g8r8a8Premultiplied, &bytes, stride).upcast())
}

/// Draws the Windows 11 closed folder (Image 2), optionally with a crisp white
/// paper sheet tucked between the back flap and front flap.
fn draw_closed_folder(cr: &cairo::Context, p: FolderPalette, with_paper: bool) {
    // 1. Back flap with top-left tab
    let back_grad = cairo::LinearGradient::new(0.0, 34.0, 0.0, 140.0);
    back_grad.add_color_stop_rgb(0.0, p.back_top.r, p.back_top.g, p.back_top.b);
    back_grad.add_color_stop_rgb(1.0, p.back_bottom.r, p.back_bottom.g, p.back_bottom.b);
    closed_back_path(cr);
    let _ = cr.set_source(&back_grad);
    let _ = cr.fill();

    // 2. Optional crisp white paper sheet peeking between back and front flaps
    if with_paper {
        // Subtle shadow behind the paper
        rounded_rect(cr, 28.0, 62.0, 196.0, 74.0, 8.0);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.14);
        let _ = cr.fill();

        let paper_grad = cairo::LinearGradient::new(0.0, 58.0, 0.0, 128.0);
        paper_grad.add_color_stop_rgb(0.0, 1.0, 1.0, 1.0);
        paper_grad.add_color_stop_rgb(1.0, 0.91, 0.93, 0.96);
        rounded_rect(cr, 28.0, 59.0, 196.0, 74.0, 8.0);
        let _ = cr.set_source(&paper_grad);
        let _ = cr.fill();
    }

    // 3. Subtle bottom lip (grounding edge of the folder)
    closed_front_path(cr, 224.0);
    cr.set_source_rgb(p.bottom_lip.r, p.bottom_lip.g, p.bottom_lip.b);
    let _ = cr.fill();

    // 4. Main front flap with diagonal luminous gradient
    let front_grad = cairo::LinearGradient::new(18.0, 68.0, 236.0, 220.0);
    front_grad.add_color_stop_rgb(0.0, p.front_top.r, p.front_top.g, p.front_top.b);
    front_grad.add_color_stop_rgb(1.0, p.front_bottom.r, p.front_bottom.g, p.front_bottom.b);
    closed_front_path(cr, 219.0);
    let _ = cr.set_source(&front_grad);
    let _ = cr.fill();

    // 5. Subtle top bevel highlight along the front flap curve
    let _ = cr.save();
    closed_front_path(cr, 219.0);
    cr.clip();
    cr.move_to(14.0, 96.0);
    cr.curve_to(14.0, 84.0, 22.0, 78.0, 32.0, 78.0);
    cr.line_to(90.0, 78.0);
    cr.curve_to(97.0, 78.0, 102.0, 76.0, 107.0, 72.0);
    cr.line_to(117.0, 65.0);
    cr.curve_to(121.0, 62.0, 125.0, 61.0, 130.0, 61.0);
    cr.line_to(228.0, 61.0);
    cr.curve_to(237.0, 61.0, 242.0, 67.0, 242.0, 76.0);
    cr.set_source_rgba(1.0, 1.0, 1.0, p.bevel_alpha);
    cr.set_line_width(4.5);
    let _ = cr.stroke();
    let _ = cr.restore();
}

fn closed_back_path(cr: &cairo::Context) {
    cr.new_path();
    cr.move_to(28.0, 34.0);
    cr.line_to(84.0, 34.0);
    cr.curve_to(93.0, 34.0, 100.0, 38.0, 106.0, 44.0);
    cr.line_to(114.0, 52.0);
    cr.curve_to(118.0, 55.0, 122.0, 57.0, 128.0, 57.0);
    cr.line_to(228.0, 57.0);
    cr.curve_to(237.0, 57.0, 242.0, 63.0, 242.0, 72.0);
    cr.line_to(242.0, 206.0);
    cr.curve_to(242.0, 216.0, 234.0, 224.0, 224.0, 224.0);
    cr.line_to(32.0, 224.0);
    cr.curve_to(22.0, 224.0, 14.0, 216.0, 14.0, 206.0);
    cr.line_to(14.0, 48.0);
    cr.curve_to(14.0, 40.0, 20.0, 34.0, 28.0, 34.0);
    cr.close_path();
}

fn closed_front_path(cr: &cairo::Context, bottom: f64) {
    cr.new_path();
    cr.move_to(32.0, 78.0);
    cr.line_to(90.0, 78.0);
    cr.curve_to(97.0, 78.0, 102.0, 76.0, 107.0, 72.0);
    cr.line_to(117.0, 65.0);
    cr.curve_to(121.0, 62.0, 125.0, 61.0, 130.0, 61.0);
    cr.line_to(228.0, 61.0);
    cr.curve_to(236.0, 61.0, 242.0, 67.0, 242.0, 75.0);
    cr.line_to(242.0, bottom - 14.0);
    cr.curve_to(242.0, bottom - 5.0, 235.0, bottom, 226.0, bottom);
    cr.line_to(30.0, bottom);
    cr.curve_to(21.0, bottom, 14.0, bottom - 5.0, 14.0, bottom - 14.0);
    cr.line_to(14.0, 94.0);
    cr.curve_to(14.0, 84.0, 22.0, 78.0, 32.0, 78.0);
    cr.close_path();
}

/// Draws the back layer of the Windows 11 open folder (Image 3).
fn draw_open_folder_back(cr: &cairo::Context, p: FolderPalette) {
    let grad = cairo::LinearGradient::new(0.0, 34.0, 0.0, 210.0);
    grad.add_color_stop_rgb(0.0, p.back_top.r, p.back_top.g, p.back_top.b);
    grad.add_color_stop_rgb(1.0, p.back_bottom.r, p.back_bottom.g, p.back_bottom.b);

    cr.new_path();
    cr.move_to(30.0, 36.0);
    cr.line_to(102.0, 36.0);
    cr.curve_to(110.0, 36.0, 116.0, 39.0, 121.0, 45.0);
    cr.line_to(129.0, 54.0);
    cr.curve_to(132.0, 57.0, 136.0, 59.0, 141.0, 59.0);
    cr.line_to(226.0, 59.0);
    cr.curve_to(234.0, 59.0, 240.0, 65.0, 240.0, 73.0);
    cr.line_to(240.0, 206.0);
    cr.curve_to(240.0, 214.0, 234.0, 220.0, 226.0, 220.0);
    cr.line_to(30.0, 220.0);
    cr.curve_to(22.0, 220.0, 16.0, 214.0, 16.0, 206.0);
    cr.line_to(16.0, 50.0);
    cr.curve_to(16.0, 42.0, 22.0, 36.0, 30.0, 36.0);
    cr.close_path();

    let _ = cr.set_source(&grad);
    let _ = cr.fill();
}

/// Draws the angled front flap of the Windows 11 open folder (Image 3).
fn draw_open_folder_front(cr: &cairo::Context, p: FolderPalette) {
    // Subtle cast shadow over the thumbnail directly under the top edge of the front flap.
    let _ = cr.save();
    cr.translate(0.0, -2.5);
    open_front_path(cr, 220.0);
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.14);
    let _ = cr.fill();
    let _ = cr.restore();

    // Bottom grounding lip
    open_front_path(cr, 222.0);
    cr.set_source_rgb(p.bottom_lip.r, p.bottom_lip.g, p.bottom_lip.b);
    let _ = cr.fill();

    // Main luminous front flap
    let front_grad = cairo::LinearGradient::new(14.0, 102.0, 242.0, 220.0);
    front_grad.add_color_stop_rgb(0.0, p.front_top.r, p.front_top.g, p.front_top.b);
    front_grad.add_color_stop_rgb(1.0, p.front_bottom.r, p.front_bottom.g, p.front_bottom.b);
    open_front_path(cr, 218.0);
    let _ = cr.set_source(&front_grad);
    let _ = cr.fill();

    // Crisp top bevel along the angled front flap
    let _ = cr.save();
    open_front_path(cr, 218.0);
    cr.clip();
    cr.move_to(8.0, 124.0);
    cr.line_to(126.0, 124.0);
    cr.line_to(146.0, 104.0);
    cr.line_to(240.0, 104.0);
    cr.set_source_rgba(1.0, 1.0, 1.0, p.bevel_alpha);
    cr.set_line_width(4.0);
    let _ = cr.stroke();
    let _ = cr.restore();
}

fn open_front_path(cr: &cairo::Context, bottom: f64) {
    cr.new_path();
    // Left top corner slightly wider than bottom for the classic open-folder perspective.
    cr.move_to(11.0, 123.0);
    cr.line_to(125.0, 123.0);
    cr.curve_to(129.0, 123.0, 132.0, 121.0, 135.0, 118.0);
    cr.line_to(147.0, 106.0);
    cr.curve_to(150.0, 103.0, 153.0, 102.0, 157.0, 102.0);
    cr.line_to(237.0, 102.0);
    cr.curve_to(245.0, 102.0, 250.0, 108.0, 249.0, 116.0);
    cr.line_to(240.0, bottom - 12.0);
    cr.curve_to(239.0, bottom - 4.0, 233.0, bottom, 225.0, bottom);
    cr.line_to(31.0, bottom);
    cr.curve_to(23.0, bottom, 17.0, bottom - 4.0, 16.0, bottom - 12.0);
    cr.line_to(6.0, 130.0);
    cr.curve_to(5.5, 126.0, 7.5, 123.0, 11.0, 123.0);
    cr.close_path();
}

fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let pi = std::f64::consts::PI;
    cr.new_path();
    cr.arc(x + w - r, y + r, r, -pi / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, pi / 2.0);
    cr.arc(x + r, y + h - r, r, pi / 2.0, pi);
    cr.arc(x + r, y + r, r, pi, 1.5 * pi);
    cr.close_path();
}
