use gpui::{App, Global, Rgba, rgb, rgba};

use crate::error::UiKitError;

/// Dark Metal studio theme palette tokens shared across all `isor-studio` GPUI crates.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct StudioTheme {
    // --- Surface tokens ---
    pub surface_canvas: Rgba,
    pub surface_chrome: Rgba,
    pub surface_elevated: Rgba,
    pub surface_input: Rgba,

    // --- Panel tokens ---
    pub panel_primary: Rgba,
    pub panel_secondary: Rgba,
    pub panel_hover: Rgba,
    pub panel_active: Rgba,

    // --- Border tokens ---
    pub border_subtle: Rgba,
    pub border_strong: Rgba,
    pub border_focus: Rgba,

    // --- Text tokens ---
    pub text_primary: Rgba,
    pub text_secondary: Rgba,
    pub text_muted: Rgba,
    pub text_on_accent: Rgba,

    // --- Accent tokens ---
    pub accent_primary: Rgba,
    pub accent_play: Rgba,
    pub accent_loop: Rgba,
    pub accent_preview_a: Rgba,
    pub accent_preview_b: Rgba,
    pub accent_solo: Rgba,
    pub accent_mute: Rgba,
    pub accent_danger: Rgba,

    // --- Meter tokens ---
    pub meter_trough: Rgba,
    pub meter_nominal: Rgba,
    pub meter_warn: Rgba,
    pub meter_clip: Rgba,
    pub meter_rms_overlay: Rgba,
}

impl Global for StudioTheme {}

impl StudioTheme {
    /// Canonical macOS Dark Metal ProMotion studio palette.
    #[must_use]
    pub fn dark_metal() -> Self {
        Self {
            surface_canvas: rgb(0x0d0f13),
            surface_chrome: rgb(0x141820),
            surface_elevated: rgb(0x1c222d),
            surface_input: rgb(0x090b0f),

            panel_primary: rgb(0x12161e),
            panel_secondary: rgb(0x171c26),
            panel_hover: rgb(0x222938),
            panel_active: rgb(0x2a3346),

            border_subtle: rgb(0x232936),
            border_strong: rgb(0x333b4d),
            border_focus: rgb(0x4ea1ff),

            text_primary: rgb(0xeef2f8),
            text_secondary: rgb(0x9ba5b7),
            text_muted: rgb(0x5e6778),
            text_on_accent: rgb(0x080b10),

            accent_primary: rgb(0x4ea1ff),
            accent_play: rgb(0x34d399),
            accent_loop: rgb(0xf59e0b),
            accent_preview_a: rgb(0x60a5fa),
            accent_preview_b: rgb(0xa78bfa),
            accent_solo: rgb(0xfacc15),
            accent_mute: rgb(0xf97316),
            accent_danger: rgb(0xf43f5e),

            meter_trough: rgba(0x080a0dff),
            meter_nominal: rgb(0x22c55e),
            meter_warn: rgb(0xf59e0b),
            meter_clip: rgb(0xef4444),
            meter_rms_overlay: rgb(0x4ade80),
        }
    }

    /// Reads the active [`StudioTheme`] from [`App`] globals or falls back to [`Self::dark_metal`].
    #[must_use]
    pub fn global_or_default(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }
}

impl Default for StudioTheme {
    fn default() -> Self {
        Self::dark_metal()
    }
}

/// Parses `#RRGGBB` or `#RRGGBBAA` strings (such as `SongSection::color`) into [`Rgba`].
pub fn parse_hex_color(raw: &str) -> Result<Rgba, UiKitError> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix('#')
        .ok_or_else(|| UiKitError::InvalidHexColor(raw.to_owned()))?;
    match hex.len() {
        6 => {
            let value = u32::from_str_radix(hex, 16)
                .map_err(|_| UiKitError::InvalidHexColor(raw.to_owned()))?;
            Ok(rgb(value))
        }
        8 => {
            let value = u32::from_str_radix(hex, 16)
                .map_err(|_| UiKitError::InvalidHexColor(raw.to_owned()))?;
            Ok(rgba(value))
        }
        _ => Err(UiKitError::InvalidHexColor(raw.to_owned())),
    }
}
