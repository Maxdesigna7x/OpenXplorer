// SPDX-License-Identifier: AGPL-3.0-only
//! The native desktop application: its widgets, windows and application
//! lifetime.
//!
//! Only [`application::run`] is public; `main.rs` calls it. Every other
//! module is private to the crate, so the compiler reports anything the
//! app no longer uses. The GTK tests of the window live beside it in
//! `window::tests` and reach its internals directly.
//!
//! Since no other crate can reach an item here, a plain `pub` would claim
//! a visibility no item has; `unreachable_pub` makes the compiler ask for
//! `pub(crate)` or narrower on every item, so the declared visibility is
//! the real one.
#![warn(unreachable_pub)]
// The test harness lists every unit test in one generated array, and with
// more than 2,048 tests that array passes Clippy's 16 KiB stack limit.
#![cfg_attr(test, allow(clippy::large_stack_arrays))]

mod announcement;
mod app_context;
pub mod application;
mod archive_view;
mod arguments;
mod config;
mod devices;
mod dialog;
mod dialogs;
mod folder_view;
mod history;
mod i18n;
mod icons;
mod integration;
mod launcher_progress;
mod locations;
mod media_details;
mod modal;
mod network;
mod operation_session;
mod picture_guard;
mod places;
mod properties;
mod resize_edges;
mod resizer_control;
mod search;
mod settings_page;
mod settings_store;
mod snapshot;
mod text_size;
mod theme;
mod thumbnails;
mod typeahead;
mod update;
mod volume_monitor;
mod volumes;
mod window;
mod write_inhibitor;

#[cfg(test)]
mod test_support;
