use std::sync::Arc;

use gpui::prelude::*;
use gpui::{App, CursorStyle, SharedString, Window, div, px};
use isor_protocol::QuickChoicePrompt;
use isor_ui_kit::StudioTheme;

use crate::selectors::{quick_choice_card_selector, quick_choice_option_selector};
use crate::state::{QuickChoiceSelection, crew_role_accent_color, crew_role_tag};

type QuickChoiceCallback = Box<dyn Fn(&QuickChoiceSelection, &mut Window, &mut App) + 'static>;

/// Non-blocking clarification prompt card rendered in Zone 4 Studio Crew Chat.
///
/// Renders clickable chips for each [`QuickChoiceOption`](isor_protocol::QuickChoiceOption)
/// (`1..=6` options) and emits [`QuickChoiceSelection`] when clicked.
#[derive(IntoElement)]
pub struct QuickChoiceCard {
    card_index: usize,
    prompt: QuickChoicePrompt,
    selected_option_id: Option<Arc<str>>,
    on_select: Option<QuickChoiceCallback>,
}

impl QuickChoiceCard {
    #[must_use]
    pub fn new(card_index: usize, prompt: QuickChoicePrompt) -> Self {
        Self {
            card_index,
            prompt,
            selected_option_id: None,
            on_select: None,
        }
    }

    #[must_use]
    pub fn selected_option_id(mut self, option_id: Option<Arc<str>>) -> Self {
        self.selected_option_id = option_id;
        self
    }

    #[must_use]
    pub fn on_select(
        mut self,
        handler: impl Fn(&QuickChoiceSelection, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for QuickChoiceCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = StudioTheme::global_or_default(cx);
        let role_color = crew_role_accent_color(self.prompt.role, &theme);
        let card_sel = quick_choice_card_selector(self.card_index);
        let card_id = SharedString::from(card_sel.clone());
        let shared_callback = self.on_select.map(Arc::new);

        let has_selection = self.selected_option_id.is_some();
        let chips: Vec<_> = self
            .prompt
            .options
            .iter()
            .map(|opt| {
                let is_selected = self
                    .selected_option_id
                    .as_deref()
                    .is_some_and(|sel| sel == opt.id.as_ref());
                let opt_sel = quick_choice_option_selector(opt);
                let chip_elem_id =
                    SharedString::from(format!("qc-{}-{}", self.card_index, opt.id.as_ref()));

                let (bg, border, label_fg) = if is_selected {
                    (theme.panel_active, role_color, role_color)
                } else {
                    (
                        theme.panel_secondary,
                        theme.border_strong,
                        theme.text_primary,
                    )
                };
                let hover_bg = theme.panel_hover;
                let display_label = if is_selected {
                    format!("✓ {}", opt.label)
                } else {
                    opt.label.to_string()
                };

                let mut chip = div()
                    .id(chip_elem_id)
                    .debug_selector(move || opt_sel.clone())
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(4.0))
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .cursor(CursorStyle::PointingHand)
                    .hover(move |style| style.bg(hover_bg))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(label_fg)
                            .child(SharedString::from(display_label)),
                    );

                if let Some(ref desc) = opt.description {
                    chip = chip.child(
                        div()
                            .text_size(px(10.0))
                            .text_color(theme.text_secondary)
                            .child(SharedString::from(desc.to_string())),
                    );
                }

                if let Some(ref cb) = shared_callback {
                    let cb = Arc::clone(cb);
                    let payload = QuickChoiceSelection {
                        card_index: self.card_index,
                        role: self.prompt.role,
                        turn_id: self.prompt.turn_id,
                        option: opt.clone(),
                    };
                    chip = chip.on_click(move |_, window, cx| {
                        cb(&payload, window, cx);
                    });
                }

                chip.into_any_element()
            })
            .collect();

        div()
            .id(card_id)
            .debug_selector(move || card_sel.clone())
            .p(px(8.0))
            .rounded(px(5.0))
            .bg(theme.surface_elevated)
            .border_1()
            .border_color(role_color)
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(3.0))
                                    .bg(theme.surface_input)
                                    .border_1()
                                    .border_color(role_color)
                                    .text_size(px(10.0))
                                    .text_color(role_color)
                                    .child(crew_role_tag(self.prompt.role)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(theme.text_secondary)
                                    .child("Quick Choice"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(if has_selection {
                                role_color
                            } else {
                                theme.text_muted
                            })
                            .child(if has_selection {
                                "Answered"
                            } else {
                                "Non-blocking"
                            }),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.text_primary)
                    .child(SharedString::from(self.prompt.question.to_string())),
            )
            .child(div().flex().flex_col().gap(px(4.0)).children(chips))
    }
}
