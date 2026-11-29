use agent_settings::{AgentSettings, SupervisorBackend};
use fs::Fs;
use gpui::{ScrollHandle, prelude::*};
use settings::{Settings as _, SupervisorSettingsContent, update_settings_file};
use ui::{
    ContextMenu, DropdownMenu, DropdownStyle, SwitchField, ToggleState, prelude::*,
};

use crate::SettingsWindow;
use crate::components::{SettingsInputField, SettingsSectionHeader};

pub(crate) fn render_supervisor_settings_page(
    _settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let settings = AgentSettings::get_global(cx).supervisor.clone();

    let backend_label = match settings.backend {
        SupervisorBackend::Auto => "Auto (Antigravity CLI + MCP)",
        SupervisorBackend::AntigravityCli => "Antigravity CLI (agy)",
        SupervisorBackend::McpOnly => "MCP Servers Only",
    };

    let effort_label = settings
        .effort
        .clone()
        .unwrap_or_else(|| "CLI Default".to_string());

    v_flex()
        .id("supervisor-settings-page")
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .gap_6()
        .overflow_y_scroll()
        .track_scroll(scroll_handle)
        .child(
            SwitchField::new(
                "supervisor-enabled-default",
                Some("Enable Supervisor Mode by Default"),
                Some(
                    "Allow the agent to delegate subtasks (investigate, fix, implement) to an external CLI agent or connected MCP servers, verify their changes, and fall back gracefully on rate limits. You can also toggle this per chat."
                        .into(),
                ),
                settings.enabled,
                |state, _window, cx| {
                    let enabled = *state == ToggleState::Selected;
                    update_supervisor_settings(cx, move |supervisor| {
                        supervisor.enabled = Some(enabled);
                    });
                },
            )
            .tab_index(0),
        )
        .child(
            v_flex()
                .gap_2()
                .child(SettingsSectionHeader::new("External Agent Backend"))
                .child(
                    h_flex()
                        .justify_between()
                        .gap_4()
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(Label::new("Delegation Provider / Backend"))
                                .child(
                                    Label::new("Choose whether the supervisor uses Antigravity CLI, connected MCP servers, or both.")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .child({
                            let menu = ContextMenu::build(window, cx, |menu, _, _| {
                                menu.entry("Auto (Antigravity CLI + MCP)", None, |_, cx| {
                                    update_supervisor_settings(cx, |supervisor| {
                                        supervisor.backend = Some(SupervisorBackend::Auto);
                                    });
                                })
                                .entry("Antigravity CLI (agy)", None, |_, cx| {
                                    update_supervisor_settings(cx, |supervisor| {
                                        supervisor.backend =
                                            Some(SupervisorBackend::AntigravityCli);
                                    });
                                })
                                .entry("MCP Servers Only", None, |_, cx| {
                                    update_supervisor_settings(cx, |supervisor| {
                                        supervisor.backend = Some(SupervisorBackend::McpOnly);
                                    });
                                })
                            });
                            DropdownMenu::new("supervisor-backend-dropdown", backend_label, menu)
                                .tab_index(0)
                                .style(DropdownStyle::Outlined)
                                .attach(gpui::Anchor::BottomRight)
                        }),
                )
                .child(
                    SwitchField::new(
                        "supervisor-allow-mcp",
                        Some("Allow Connected MCP Servers"),
                        Some(
                            "When Supervisor mode is enabled in a chat, automatically expose connected MCP servers for delegation."
                                .into(),
                        ),
                        settings.allow_mcp_delegation,
                        |state, _window, cx| {
                            let allow = *state == ToggleState::Selected;
                            update_supervisor_settings(cx, move |supervisor| {
                                supervisor.allow_mcp_delegation = Some(allow);
                            });
                        },
                    )
                    .tab_index(0),
                ),
        )
        .child(
            v_flex()
                .gap_3()
                .child(SettingsSectionHeader::new("External CLI & Model"))
                .child(
                    v_flex()
                        .gap_1()
                        .child(Label::new("CLI Command"))
                        .child(
                            Label::new("Executable name or full path for the external CLI agent (default: agy).")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            SettingsInputField::new("supervisor-cli-command")
                                .with_initial_text(settings.cli_command.clone())
                                .with_placeholder("agy")
                                .with_buffer_font()
                                .tab_index(0)
                                .on_confirm(|value, _window, cx| {
                                    let Some(value) = value else {
                                        return;
                                    };
                                    let trimmed = value.trim().to_string();
                                    let next = if trimmed.is_empty() {
                                        "agy".to_string()
                                    } else {
                                        trimmed
                                    };
                                    update_supervisor_settings(cx, move |supervisor| {
                                        supervisor.cli_command = Some(next);
                                    });
                                }),
                        ),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(Label::new("External Model Override"))
                        .child(
                            Label::new("Optional model ID passed via --model (leave empty to use the CLI's default authorized model).")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            SettingsInputField::new("supervisor-model")
                                .with_initial_text(settings.model.clone().unwrap_or_default())
                                .with_placeholder("Default (authorized CLI model)")
                                .with_buffer_font()
                                .tab_index(0)
                                .on_confirm(|value, _window, cx| {
                                    let next = value
                                        .map(|text| text.trim().to_string())
                                        .filter(|text| !text.is_empty());
                                    update_supervisor_settings(cx, move |supervisor| {
                                        supervisor.model = next;
                                    });
                                }),
                        ),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .gap_4()
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(Label::new("Reasoning Effort"))
                                .child(
                                    Label::new("Optional --effort level passed to Antigravity CLI.")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .child({
                            let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
                                menu = menu.entry("CLI Default", None, |_, cx| {
                                    update_supervisor_settings(cx, |supervisor| {
                                        supervisor.effort = None;
                                    });
                                });
                                for effort in ["low", "medium", "high", "xhigh", "max"] {
                                    let effort_str = effort.to_string();
                                    menu = menu.entry(effort, None, move |_, cx| {
                                        let value = effort_str.clone();
                                        update_supervisor_settings(cx, move |supervisor| {
                                            supervisor.effort = Some(value);
                                        });
                                    });
                                }
                                menu
                            });
                            DropdownMenu::new("supervisor-effort-dropdown", effort_label, menu)
                                .tab_index(0)
                                .style(DropdownStyle::Outlined)
                                .attach(gpui::Anchor::BottomRight)
                        }),
                ),
        )
        .child(
            v_flex()
                .gap_3()
                .child(SettingsSectionHeader::new("Timeouts & Rate-Limit Safety"))
                .child(
                    v_flex()
                        .gap_1()
                        .child(Label::new("Execution Timeout (seconds)"))
                        .child(
                            Label::new("Maximum time to wait for a single delegated CLI call before timing out (minimum 10s).")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            SettingsInputField::new("supervisor-timeout-secs")
                                .with_initial_text(settings.timeout_secs.to_string())
                                .with_placeholder("300")
                                .with_buffer_font()
                                .tab_index(0)
                                .on_confirm(|value, _window, cx| {
                                    let Some(parsed) = value
                                        .and_then(|text| text.trim().parse::<u64>().ok())
                                    else {
                                        return;
                                    };
                                    update_supervisor_settings(cx, move |supervisor| {
                                        supervisor.timeout_secs = Some(parsed.max(10));
                                    });
                                }),
                        ),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(Label::new("Rate-Limit Cooldown (seconds)"))
                        .child(
                            Label::new("After a 429 / quota error, blocks further CLI calls for this duration and falls back to native tools so external services are never spammed.")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            SettingsInputField::new("supervisor-cooldown-secs")
                                .with_initial_text(settings.rate_limit_cooldown_secs.to_string())
                                .with_placeholder("300")
                                .with_buffer_font()
                                .tab_index(0)
                                .on_confirm(|value, _window, cx| {
                                    let Some(parsed) = value
                                        .and_then(|text| text.trim().parse::<u64>().ok())
                                    else {
                                        return;
                                    };
                                    update_supervisor_settings(cx, move |supervisor| {
                                        supervisor.rate_limit_cooldown_secs =
                                            Some(parsed.max(10));
                                    });
                                }),
                        ),
                ),
        )
        .into_any_element()
}

fn update_supervisor_settings(
    cx: &mut App,
    update: impl FnOnce(&mut SupervisorSettingsContent) + Send + 'static,
) {
    let fs = <dyn Fs>::global(cx);
    update_settings_file(fs, cx, move |settings, _| {
        let agent = settings.agent.get_or_insert_default();
        let supervisor = agent.supervisor.get_or_insert_default();
        update(supervisor);
    });
}
