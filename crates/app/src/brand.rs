//! Arke's mark in the UI: 16 px at the top of the sidebar and a larger one on the About page.
//!
//! The mark is multi-color, so it is a PNG (`cargo run -p genicon` renders it from the SVGs at 2x)
//! rather than an SVG drawn as a one-color mask like the UI icons.

use std::sync::{Arc, LazyLock};

use gpui::{AnyElement, Image, ImageFormat, IntoElement, ParentElement, Styled, div, img};

use crate::theme;

static SMALL: LazyLock<Arc<Image>> =
    LazyLock::new(|| png(include_bytes!("../assets/brand/arke-32.png")));
static LARGE: LazyLock<Arc<Image>> =
    LazyLock::new(|| png(include_bytes!("../assets/brand/arke-96.png")));
static WINDOW_ICON: LazyLock<Option<Arc<image::RgbaImage>>> = LazyLock::new(|| {
    image::load_from_memory(include_bytes!("../assets/brand/arke-96.png"))
        .ok()
        .map(|decoded| Arc::new(decoded.into_rgba8()))
});

fn png(bytes: &'static [u8]) -> Arc<Image> {
    Arc::new(Image::from_bytes(ImageFormat::Png, bytes.to_vec()))
}

/// Decoded RGBA window icon (used by X11 `_NET_WM_ICON` via `WindowOptions::icon`).
pub(crate) fn window_icon() -> Option<Arc<image::RgbaImage>> {
    WINDOW_ICON.clone()
}

/// Sidebar mark: 16 px, centered on the sidebar's icon column (the Home row and the tree icons
/// below it), with a little more room before the back button than between the nav buttons.
pub(crate) fn sidebar_mark() -> impl IntoElement {
    div()
        .flex_none()
        .ml(theme::s_4())
        .mr(theme::s_8())
        .child(img(SMALL.clone()).size(theme::icon()))
}

/// About page mark, shown next to the app name and version.
pub(crate) fn about_mark() -> AnyElement {
    img(LARGE.clone())
        .size(crate::theme::scaled_px(56.))
        .flex_none()
        .into_any_element()
}
