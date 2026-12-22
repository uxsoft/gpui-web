//! A Chromium web view for GPUI, built on CEF.
//!
//! GPUI never touches the page's pixels on Wayland and Windows: the page
//! lives in a native layer under GPUI's window, and GPUI leaves a hole in
//! its background where the page shows through ([`HoleBackground`]), so
//! GPUI's menus and popovers still draw over it. On macOS the page is a
//! GPU surface GPUI composites; on X11 it is a CPU image.
//!
//! Setup:
//! 1. First thing in `main`: `if let Some(code) = gpui_web::handle_subprocess(true) { exit(code) }`
//!    (CEF runs its renderer and GPU processes from the same executable).
//! 2. At app start: [`init`], and [`window_background`] for the window;
//!    [`keep_reading_display`] once it is open.
//! 3. [`HoleBackground`] as the window root's background.
//! 4. [`WebView::new`] for each page; [`shutdown`] and
//!    [`stop_reading_display`] when the app quits.
//!
//! See `docs/webview-spikes.md` for what each platform path relies on.
//!
//! Without the `cef` feature (on by default) the crate builds without
//! downloading Chromium: the API stays, and every page reports
//! [`WebView::error`].

#[cfg(feature = "gpui-fast")]
extern crate gpui_fast as gpui;

#[cfg(feature = "cef")]
mod browser;
#[cfg(feature = "cef")]
mod chrome;
mod devtools;
mod display;
#[cfg(feature = "cef")]
mod element;
#[cfg(feature = "cef")]
mod input;
#[cfg(all(feature = "cef", target_os = "linux", target_env = "gnu"))]
mod mallinfo_shim;
#[cfg(feature = "cef")]
mod platform;
#[cfg(feature = "cef")]
mod runtime;
#[cfg(not(feature = "cef"))]
mod stub;
mod types;
#[cfg(feature = "cef")]
mod webview;

pub use devtools::{devtools_url, take_devtools_pipe};
pub use display::{keep_reading_display, stop_reading_display};
#[cfg(feature = "cef")]
pub use element::HoleBackground;
#[cfg(feature = "cef")]
pub use runtime::{
    Profile, engine_error, handle_subprocess, init, reserve_devtools_pipe, retry_engine, shutdown,
    window_background,
};
#[cfg(not(feature = "cef"))]
pub use stub::{
    HoleBackground, Profile, WebView, chromium_version, engine_error, handle_subprocess, init,
    reserve_devtools_pipe, retry_engine, shutdown, window_background,
};
pub use types::{
    ContextMenu, DialogKind, Disposition, FileChooser, JsDialog, LogLevel, MediaKind,
    RemoteDebugging, RuntimeOptions, WebViewEvent,
};
#[cfg(feature = "cef")]
pub use webview::WebView;

/// The Chromium version pages run in, e.g. `158.0.8127.108`.
#[cfg(feature = "cef")]
pub fn chromium_version() -> &'static str {
    let full = std::str::from_utf8(cef::sys::CEF_VERSION)
        .unwrap_or_default()
        .trim_end_matches('\0');
    full.rsplit_once("chromium-").map_or(full, |(_, v)| v)
}
