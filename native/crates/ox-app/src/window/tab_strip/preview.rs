// SPDX-License-Identifier: AGPL-3.0-only
//! In-memory previews of the folder pane, captured at tooltip size.

use std::collections::VecDeque;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, graphene, gsk};

use super::{TabId, TabView};
use crate::window::BrowserWindow;

const WIDTH: i32 = 260;
const HEIGHT: i32 = 156;
const KEPT: usize = 16;

#[derive(Debug, Clone)]
enum CachedPreview {
    Pending {
        node: gsk::RenderNode,
        bounds: graphene::Rect,
    },
    Ready(gdk::Texture),
}

#[derive(Debug, Default)]
pub(super) struct Previews(VecDeque<(TabId, String, CachedPreview)>);

impl Previews {
    pub(super) fn retain(&mut self, tabs: &[TabView]) {
        self.0
            .retain(|(id, uri, _)| tabs.iter().any(|tab| tab.id == *id && tab.uri == *uri));
    }

    fn has(&self, id: TabId, uri: &str) -> bool {
        self.0
            .iter()
            .any(|(kept, kept_uri, _)| *kept == id && kept_uri == uri)
    }

    fn insert(&mut self, id: TabId, uri: String, preview: CachedPreview) {
        self.0.retain(|(kept, _, _)| *kept != id);
        self.0.push_front((id, uri, preview));
        self.0.truncate(KEPT);
    }

    fn take_or_get(&mut self, tab: &TabView, display: &gdk::Display) -> Option<gdk::Texture> {
        let entry = self
            .0
            .iter_mut()
            .find(|(id, uri, _)| *id == tab.id && *uri == tab.uri)?;
        match &entry.2 {
            CachedPreview::Ready(texture) => Some(texture.clone()),
            CachedPreview::Pending { node, bounds } => {
                let texture = rasterize(display, node, bounds)?;
                entry.2 = CachedPreview::Ready(texture.clone());
                Some(texture)
            }
        }
    }
}

impl BrowserWindow {
    pub(in crate::window) fn remember_tab_preview(&self) {
        let active = self
            .imp()
            .session
            .borrow()
            .active()
            .map(|tab| (tab.id, tab.uri().to_owned()));
        let Some((id, uri)) = active else { return };
        if self.tab_strip().imp().previews.borrow().has(id, &uri) {
            return;
        }
        if let Some((node, bounds)) = capture_node(self.folder_pane()) {
            self.tab_strip().imp().previews.borrow_mut().insert(
                id,
                uri,
                CachedPreview::Pending { node, bounds },
            );
        }
    }

    fn tab_preview(&self, tab: &TabView) -> Option<gdk::Texture> {
        if self.imp().session.borrow().active_id() == Some(tab.id) {
            return picture(self.folder_pane());
        }
        let display = WidgetExt::display(self);
        self.tab_strip()
            .imp()
            .previews
            .borrow_mut()
            .take_or_get(tab, &display)
    }
}

/// GTK's hover delay and dismissal also apply to the preview. Keyboard
/// tooltips keep the ordinary address, and a tab's close button keeps its own.
pub(super) fn attach(widget: &gtk::Box, tab: TabView) {
    widget.connect_query_tooltip(move |widget, _, _, keyboard, tooltip| {
        let window = widget.root().and_downcast::<BrowserWindow>();
        let texture = window
            .filter(|_| !keyboard)
            .and_then(|window| window.tab_preview(&tab));
        if !keyboard {
            let preview = gtk::Box::new(gtk::Orientation::Vertical, 5);
            let title = gtk::Label::new(Some(&tab.title));
            title.set_xalign(0.0);
            title.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let address = gtk::Label::new(Some(&tab.tooltip));
            address.set_xalign(0.0);
            address.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            address.add_css_class("dim-label");
            preview.append(&title);
            preview.append(&address);
            if let Some(texture) = texture {
                let image = gtk::Picture::for_paintable(&texture);
                image.set_size_request(texture.width(), texture.height());
                preview.append(&image);
            } else {
                let icon = crate::icons::ArtImage::new(tab.icon, 48);
                icon.set_halign(gtk::Align::Center);
                icon.set_size_request(WIDTH, 92);
                preview.append(&icon);
            }
            tooltip.set_custom(Some(&preview));
        } else {
            tooltip.set_text(Some(&tab.tooltip));
        }
        true
    });
}

#[expect(
    clippy::cast_precision_loss,
    reason = "widget sizes are exact as f32 in this range"
)]
fn capture_node(widget: &impl IsA<gtk::Widget>) -> Option<(gsk::RenderNode, graphene::Rect)> {
    if !widget.is_mapped() {
        return None;
    }
    let width = widget.width() as f32;
    let height = widget.height() as f32;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let scale = (WIDTH as f32 / width).min(HEIGHT as f32 / height).min(1.0);
    let snapshot = gtk::Snapshot::new();
    snapshot.scale(scale, scale);
    let paintable = gtk::WidgetPaintable::new(Some(widget));
    paintable.snapshot(&snapshot, f64::from(width), f64::from(height));
    let node = snapshot.to_node()?;
    let bounds = graphene::Rect::new(0.0, 0.0, (width * scale).ceil(), (height * scale).ceil());
    Some((node, bounds))
}

fn rasterize(
    display: &gdk::Display,
    node: &gsk::RenderNode,
    bounds: &graphene::Rect,
) -> Option<gdk::Texture> {
    // Rasterize the small preview independently on demand, without asking the
    // live GPU renderer for a texture while a tab switch is in progress.
    let renderer = gsk::CairoRenderer::new();
    renderer.realize_for_display(display).ok()?;
    let texture = renderer.render_texture(node, Some(bounds));
    renderer.unrealize();
    Some(texture)
}

fn picture(widget: &impl IsA<gtk::Widget>) -> Option<gdk::Texture> {
    let (node, bounds) = capture_node(widget)?;
    rasterize(&widget.display(), &node, &bounds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::harness::{wait_for_frames, Fixture, TestWindow};

    #[gtk::test]
    fn visited_tabs_keep_a_small_preview_after_switching_away() {
        let fixture = Fixture::standard();
        let test = TestWindow::open(&fixture.uri());
        wait_for_frames(&test.window, 2);
        let strip = test.window.tab_strip();
        let tab = strip.imp().shown.borrow()[0].0.clone();
        let active = test.window.tab_preview(&tab).expect("the active preview");
        assert!(active.width() <= WIDTH && active.height() <= HEIGHT);

        test.activate("new-tab", None);
        let saved = test.window.tab_preview(&tab).expect("the previous tab's preview");
        assert_eq!((saved.width(), saved.height()), (active.width(), active.height()));
        test.window.close_tab(tab.id);
        assert!(test.window.tab_preview(&tab).is_none());
    }
}
