use editor::{Editor, EditorElement, EditorEvent, EditorStyle};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Subscription,
    TextStyle, Window, prelude::*,
};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{
    Button, ButtonStyle, Color, KeyBinding, Label, LabelSize, Modal, ModalFooter, ModalHeader,
    Section, prelude::*,
};
use workspace::ModalView;

use super::super::thread_metadata_store::{ThreadId, ThreadMetadataStore};
use crate::token_usage_page::format_tokens;

const PRESET_TOKEN_LIMITS: [u64; 4] = [100_000, 250_000, 500_000, 1_000_000];

pub(crate) struct TokenLimitModal {
    thread_id: ThreadId,
    spent_tokens: u64,
    limit_editor: Entity<Editor>,
    error: Option<SharedString>,
    _editor_subscription: Subscription,
}

impl TokenLimitModal {
    pub(crate) fn new(
        thread_id: ThreadId,
        current_limit: Option<u64>,
        spent_tokens: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let limit_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("e.g. 500k, 1.5m, or 2000000", window, cx);
            if let Some(limit) = current_limit {
                editor.set_text(limit.to_string(), window, cx);
            }
            editor
        });

        let editor_subscription =
            cx.subscribe(&limit_editor, |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) && this.error.is_some() {
                    this.error = None;
                    cx.notify();
                }
            });

        Self {
            thread_id,
            spent_tokens,
            limit_editor,
            error: None,
            _editor_subscription: editor_subscription,
        }
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let input = self.limit_editor.read(cx).text(cx);
        match parse_token_limit(&input) {
            Ok(limit) => self.apply_limit(limit, cx),
            Err(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }

    fn apply_limit(&mut self, limit: Option<u64>, cx: &mut Context<Self>) {
        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            self.error = Some("Thread metadata storage is unavailable.".into());
            cx.notify();
            return;
        };

        if store.read(cx).entry(self.thread_id).is_none() {
            self.error = Some("This chat has not been saved yet.".into());
            cx.notify();
            return;
        }

        store.update(cx, |store, cx| {
            store.set_token_limit(self.thread_id, limit, cx);
        });
        cx.emit(DismissEvent);
    }

    fn render_modal_content(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        h_flex()
            .gap_1()
            .flex_wrap()
            .child(
                Button::new("token-limit-none", "No limit")
                    .style(ButtonStyle::Outlined)
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, _, cx| this.apply_limit(None, cx))),
            )
            .children(PRESET_TOKEN_LIMITS.into_iter().map(|preset| {
                Button::new(
                    format!("token-limit-preset-{preset}"),
                    format_tokens(preset),
                )
                .style(ButtonStyle::Outlined)
                .label_size(LabelSize::Small)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.apply_limit(Some(preset), cx);
                }))
            }))
    }

    fn render_modal_footer(&self, cx: &mut Context<Self>) -> ModalFooter {
        let focus_handle = self.focus_handle(cx);

        ModalFooter::new().end_slot(
            h_flex()
                .gap_2()
                .child(
                    Button::new("cancel-token-limit", "Cancel")
                        .key_binding(
                            KeyBinding::for_action_in(&menu::Cancel, &focus_handle, cx)
                                .map(|binding| binding.size(rems_from_px(12_f32))),
                        )
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                )
                .child(
                    Button::new("save-token-limit", "Save")
                        .key_binding(
                            KeyBinding::for_action_in(&menu::Confirm, &focus_handle, cx)
                                .map(|binding| binding.size(rems_from_px(12_f32))),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.confirm(cx))),
                ),
        )
    }
}

impl ModalView for TokenLimitModal {}

impl Focusable for TokenLimitModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.limit_editor.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for TokenLimitModal {}

impl Render for TokenLimitModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("token-limit-modal")
            .key_context("TokenLimitModal")
            .w(rems(34.))
            .elevation_3(cx)
            .on_action(cx.listener(|_, _: &menu::Cancel, _window, cx| {
                cx.emit(DismissEvent);
            }))
            .on_action(cx.listener(|this, _: &menu::Confirm, _window, cx| {
                this.confirm(cx);
            }))
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                this.focus_handle(cx).focus(window, cx);
            }))
            .child(
                Modal::new("token-limit", None)
                    .header(
                        ModalHeader::new()
                            .headline("Chat Token Budget")
                            .description(
                                "This chat stops sending requests once its cumulative token usage reaches the budget.",
                            )
                            .show_dismiss_button(true),
                    )
                    .section(
                        Section::new().child(
                            v_flex()
                                .pt_2()
                                .gap_2()
                                .child(
                                    Label::new(format!(
                                        "Tokens used in this chat: {}",
                                        format_tokens(self.spent_tokens)
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                )
                                .child(
                                    div()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(cx.theme().colors().border_variant)
                                        .bg(cx.theme().colors().editor_background)
                                        .child({
                                            let settings = ThemeSettings::get_global(cx);
                                            let text_style = TextStyle {
                                                color: cx.theme().colors().text,
                                                font_family: settings.buffer_font.family.clone(),
                                                font_fallbacks: settings
                                                    .buffer_font
                                                    .fallbacks
                                                    .clone(),
                                                font_size: settings
                                                    .buffer_font_size(cx)
                                                    .into(),
                                                font_weight: settings.buffer_font.weight,
                                                line_height: relative(
                                                    settings.buffer_line_height.value(),
                                                ),
                                                ..Default::default()
                                            };
                                            EditorElement::new(
                                                &self.limit_editor,
                                                EditorStyle {
                                                    background: cx
                                                        .theme()
                                                        .colors()
                                                        .editor_background,
                                                    local_player: cx.theme().players().local(),
                                                    text: text_style,
                                                    syntax: cx.theme().syntax().clone(),
                                                    ..Default::default()
                                                },
                                            )
                                        }),
                                )
                                .when_some(self.error.clone(), |this, error| {
                                    this.child(
                                        Label::new(error)
                                            .size(LabelSize::Small)
                                            .color(Color::Error),
                                    )
                                })
                                .child(
                                    Label::new(
                                        "Enter a number of tokens. You can use k, m, or b suffixes (for example 500k or 1.5m). Leave empty for no limit.",
                                    )
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                                )
                                .child(self.render_modal_content(cx)),
                        ),
                    )
                    .footer(self.render_modal_footer(cx)),
            )
    }
}

/// Parses a free-form token budget entered by the user.
///
/// Accepts plain token counts, `k`/`m`/`b` suffixes (including Cyrillic),
/// thousand separators (`,` and `_`), and decimals when a suffix is present.
/// An empty input means "no limit".
pub(crate) fn parse_token_limit(input: &str) -> Result<Option<u64>, SharedString> {
    let normalized: String = input
        .chars()
        .filter(|character| !character.is_whitespace() && *character != '_' && *character != ',')
        .collect();
    if normalized.is_empty() {
        return Ok(None);
    }

    let (number, multiplier) = match normalized.chars().last() {
        Some(last @ ('k' | 'K' | 'к' | 'К')) => {
            (&normalized[..normalized.len() - last.len_utf8()], 1_000u64)
        }
        Some(last @ ('m' | 'M' | 'м' | 'М')) => (
            &normalized[..normalized.len() - last.len_utf8()],
            1_000_000u64,
        ),
        Some(last @ ('b' | 'B' | 'б' | 'Б')) => (
            &normalized[..normalized.len() - last.len_utf8()],
            1_000_000_000u64,
        ),
        _ => (normalized.as_str(), 1u64),
    };

    let mut parts = number.split('.');
    let integer_part = parts.next().unwrap_or_default();
    let fraction_part = parts.next();
    if parts.next().is_some() || integer_part.is_empty() {
        return Err(invalid_number());
    }
    if !integer_part
        .chars()
        .all(|character| character.is_ascii_digit())
    {
        return Err(invalid_number());
    }

    let mut scale_power = 0u32;
    let mut reduced_multiplier = multiplier;
    while reduced_multiplier > 1 && reduced_multiplier % 10 == 0 {
        scale_power += 1;
        reduced_multiplier /= 10;
    }

    let integer_value = integer_part
        .parse::<u128>()
        .map_err(|_| SharedString::from("Token limit is too large."))?;
    let mut total = integer_value
        .checked_mul(multiplier as u128)
        .ok_or_else(|| SharedString::from("Token limit is too large."))?;

    if let Some(fraction) = fraction_part {
        if scale_power == 0 {
            return Err(SharedString::from(
                "Decimal values require a k, m, or b suffix.",
            ));
        }
        if fraction.is_empty()
            || fraction.len() > scale_power as usize
            || !fraction.chars().all(|character| character.is_ascii_digit())
        {
            return Err(SharedString::from(
                "Too many decimal places for this suffix.",
            ));
        }
        let fraction_value = fraction.parse::<u128>().map_err(|_| invalid_number())?;
        let scale = 10u128.pow(scale_power - fraction.len() as u32);
        total = total
            .checked_add(
                fraction_value
                    .checked_mul(scale)
                    .ok_or_else(|| SharedString::from("Token limit is too large."))?,
            )
            .ok_or_else(|| SharedString::from("Token limit is too large."))?;
    }

    let limit = u64::try_from(total)
        .ok()
        .filter(|limit| *limit <= i64::MAX as u64)
        .ok_or_else(|| SharedString::from("Token limit is too large."))?;
    if limit == 0 {
        return Err(SharedString::from("Token limit must be greater than 0."));
    }

    Ok(Some(limit))
}

fn invalid_number() -> SharedString {
    SharedString::from(
        "Enter a token count, optionally with a k, m, or b suffix (for example 500k).",
    )
}

#[cfg(test)]
mod tests {
    use super::parse_token_limit;

    #[test]
    fn test_parse_token_limit() {
        assert_eq!(parse_token_limit(""), Ok(None));
        assert_eq!(parse_token_limit("   "), Ok(None));
        assert_eq!(parse_token_limit("1234"), Ok(Some(1234)));
        assert_eq!(parse_token_limit(" 2_000_000 "), Ok(Some(2_000_000)));
        assert_eq!(parse_token_limit("5,000,000"), Ok(Some(5_000_000)));
        assert_eq!(parse_token_limit("500k"), Ok(Some(500_000)));
        assert_eq!(parse_token_limit("500K"), Ok(Some(500_000)));
        assert_eq!(parse_token_limit("500к"), Ok(Some(500_000)));
        assert_eq!(parse_token_limit("1.5m"), Ok(Some(1_500_000)));
        assert_eq!(parse_token_limit("2M"), Ok(Some(2_000_000)));
        assert_eq!(parse_token_limit("10b"), Ok(Some(10_000_000_000)));

        assert!(parse_token_limit("abc").is_err());
        assert!(parse_token_limit("-5").is_err());
        assert!(parse_token_limit("0").is_err());
        assert!(parse_token_limit("0k").is_err());
        assert!(parse_token_limit("1.5").is_err());
        assert!(parse_token_limit("1.2345k").is_err());
        assert!(parse_token_limit("1..5m").is_err());
        assert!(parse_token_limit("99999999999999999999999999").is_err());
        assert!(parse_token_limit("99999999999999999999b").is_err());
        assert!(parse_token_limit("9223372036854775808").is_err());
    }
}
