//! Colors and type from Zed's default "One Dark" theme.
//!
//! Values are taken from `assets/themes/one/one.json` and the semantic
//! color roles in `crates/ui/src/styles`, copied here so the kit has no
//! dependency on the Zed checkout.

use gpui::{rgb, rgba, Rgba};

pub const UI_FONT: &str = "Noto Sans";
pub const MONO_FONT: &str = "DejaVu Sans Mono";

pub fn background() -> Rgba {
    rgb(0x3b414d)
}

pub fn editor_background() -> Rgba {
    rgb(0x282c33)
}

pub fn panel_background() -> Rgba {
    rgb(0x2f343e)
}

pub fn title_bar_background() -> Rgba {
    rgb(0x3b414d)
}

pub fn border() -> Rgba {
    rgb(0x464b57)
}

pub fn border_variant() -> Rgba {
    rgb(0x363c46)
}

pub fn border_disabled() -> Rgba {
    rgb(0x414754)
}

pub fn border_transparent() -> Rgba {
    rgba(0x00000000)
}

pub fn text() -> Rgba {
    rgb(0xdce0e5)
}

pub fn text_muted() -> Rgba {
    rgb(0xa9afbc)
}

pub fn text_disabled() -> Rgba {
    rgb(0x878a98)
}

pub fn text_accent() -> Rgba {
    rgb(0x74ade8)
}

pub fn element_hover() -> Rgba {
    rgb(0x363c46)
}

pub fn element_disabled() -> Rgba {
    rgb(0x2e343e)
}

pub fn ghost_hover() -> Rgba {
    rgb(0x363c46)
}

pub fn ghost_active() -> Rgba {
    rgb(0x454a56)
}

pub fn tab_bar_background() -> Rgba {
    rgb(0x2f343e)
}

pub fn tab_active_background() -> Rgba {
    rgb(0x282c33)
}

pub fn tab_inactive_background() -> Rgba {
    rgb(0x2f343e)
}

pub fn status_error() -> Rgba {
    rgb(0xd07277)
}

pub fn status_success() -> Rgba {
    rgb(0xa1c181)
}

pub fn status_warning() -> Rgba {
    rgb(0xdec184)
}

pub fn accent_soft() -> Rgba {
    rgba(0x74ade81f)
}

pub fn accent_soft_hover() -> Rgba {
    rgba(0x74ade82e)
}

pub fn error_soft() -> Rgba {
    rgba(0xd0727717)
}

pub fn success_soft() -> Rgba {
    rgba(0xa1c18117)
}

pub fn warning_soft() -> Rgba {
    rgba(0xdec18422)
}

pub fn info_soft() -> Rgba {
    rgba(0x74ade817)
}

pub fn accent_hover() -> Rgba {
    rgb(0x8ab9ec)
}

pub fn accent_active() -> Rgba {
    rgb(0x5c98d7)
}

pub fn error_hover() -> Rgba {
    rgb(0xdc8a8f)
}

pub fn error_active() -> Rgba {
    rgb(0xbf656a)
}
