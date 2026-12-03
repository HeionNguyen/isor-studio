use gpui::prelude::*;
use gpui::{App, ClickEvent, CursorStyle, ElementId, Rgba, SharedString, Window, div, px};

use crate::theme::StudioTheme;

/// Visual emphasis variant for [`StudioButton`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum StudioButtonVariant {
    #[default]
    Neutral,
    Primary,
    Play,
    ToggleActive,
    PreviewB,
    Danger,
    Ghost,
}

/// Sizing preset for [`StudioButton`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum StudioButtonSize {
    Compact,
    #[default]
    Regular,
}

type ClickCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Reusable Dark Metal push/toggle button for transport, mixer, and Studio Crew actions.
#[derive(IntoElement)]
pub struct StudioButton {
    id: ElementId,
    label: SharedString,
    variant: StudioButtonVariant,
    size: StudioButtonSize,
    active: bool,
    disabled: bool,
    selector: Option<&'static str>,
    on_click: Option<ClickCallback>,
}

impl StudioButton {
    #[must_use]
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            variant: StudioButtonVariant::Neutral,
            size: StudioButtonSize::Regular,
            active: false,
            disabled: false,
            selector: None,
            on_click: None,
        }
    }

    #[must_use]
    pub fn variant(mut self, variant: StudioButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    #[must_use]
    pub fn size(mut self, size: StudioButtonSize) -> Self {
        self.size = size;
        self
    }

    #[must_use]
    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    #[must_use]
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    #[must_use]
    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.selector = Some(selector);
        self
    }

    #[must_use]
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }

    fn resolve_colors(&self, theme: &StudioTheme) -> (Rgba, Rgba, Rgba, Rgba) {
        if self.disabled {
            return (
                theme.panel_primary,
                theme.panel_primary,
                theme.border_subtle,
                theme.text_muted,
            );
        }

        match (self.variant, self.active) {
            (StudioButtonVariant::Play, true) => (
                theme.accent_play,
                theme.accent_play,
                theme.accent_play,
                theme.text_on_accent,
            ),
            (StudioButtonVariant::Primary | StudioButtonVariant::ToggleActive, true)
            | (StudioButtonVariant::Primary, false) => (
                theme.accent_primary,
                theme.accent_primary,
                theme.accent_primary,
                theme.text_on_accent,
            ),
            (StudioButtonVariant::PreviewB, true) => (
                theme.accent_preview_b,
                theme.accent_preview_b,
                theme.accent_preview_b,
                theme.text_on_accent,
            ),
            (StudioButtonVariant::Danger, _) => (
                theme.accent_danger,
                theme.accent_danger,
                theme.accent_danger,
                theme.text_on_accent,
            ),
            (StudioButtonVariant::Ghost, true) => (
                theme.panel_active,
                theme.panel_hover,
                theme.border_focus,
                theme.text_primary,
            ),
            (StudioButtonVariant::Ghost, false) => (
                theme.surface_chrome,
                theme.panel_hover,
                theme.border_subtle,
                theme.text_secondary,
            ),
            (_, true) => (
                theme.panel_active,
                theme.panel_hover,
                theme.border_focus,
                theme.text_primary,
            ),
            (_, false) => (
                theme.panel_secondary,
                theme.panel_hover,
                theme.border_strong,
                theme.text_primary,
            ),
        }
    }
}

impl RenderOnce for StudioButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let (bg, hover_bg, border, fg) = self.resolve_colors(&theme);
        let (height, pad_x, font_px) = match self.size {
            StudioButtonSize::Compact => (px(22.0), px(6.0), px(11.0)),
            StudioButtonSize::Regular => (px(28.0), px(10.0), px(12.0)),
        };

        let mut el = div()
            .id(self.id)
            .h(height)
            .px(pad_x)
            .rounded(px(4.0))
            .border_1()
            .border_color(border)
            .bg(bg)
            .text_color(fg)
            .text_size(font_px)
            .flex()
            .items_center()
            .justify_center()
            .child(self.label);

        if let Some(sel) = self.selector {
            el = el.debug_selector(move || sel.to_owned());
        }

        if !self.disabled {
            el = el
                .cursor(CursorStyle::PointingHand)
                .hover(move |style| style.bg(hover_bg));
            if let Some(callback) = self.on_click {
                el = el.on_click(move |evt, window, cx| callback(evt, window, cx));
            }
        } else {
            el = el.cursor(CursorStyle::Arrow);
        }

        el
    }
}
