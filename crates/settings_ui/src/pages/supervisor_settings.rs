use agent::{
    cached_cli_models, detect_installed_clis, has_attempted_cli_models, refresh_cli_models,
};
use agent_settings::{AgentSettings, SupervisorBackend};
use fs::Fs;
use gpui::{ScrollHandle, prelude::*};
use settings::{Settings as _, SupervisorSettingsContent, update_settings_file};
use ui::{ContextMenu, DropdownMenu, DropdownStyle, SwitchField, ToggleState, Tooltip, prelude::*};

use crate::SettingsWindow;
use crate::components::{SettingsInputField, SettingsSectionHeader};

pub(crate) fn render_supervisor_settings_page(
    _settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let settings = AgentSettings::get_global(cx).supervisor.clone();
    let detected_clis = detect_installed_clis();
    let cached_models = cached_cli_models(&settings.cli_command);
    if cached_models.is_empty() && !has_attempted_cli_models(&settings.cli_command) {
        let cli_cmd = settings.cli_command.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async move {
                    let _ = refresh_cli_models(&cli_cmd);
                })
                .await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    let backend_label = match settings.backend {
        SupervisorBackend::Auto => "Auto (CLI + MCP)",
        SupervisorBackend::AntigravityCli => "External CLI Only",
        SupervisorBackend::McpOnly => "MCP Servers Only",
    };

    let primary_cli_display = detected_clis
        .iter()
        .find(|cli| cli.command == settings.cli_command || cli.id == settings.cli_command)
        .map(|cli| cli.display_name.to_string())
        .unwrap_or_else(|| settings.cli_command.clone());

    let model_label = settings
        .model
        .clone()
        .unwrap_or_else(|| "CLI Default (authorized)".to_string());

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
                    "Allow the agent to delegate subtasks (investigate, fix, implement) to external CLI agents or connected MCP servers, verify their changes, and fall back automatically on rate limits."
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
                .child(SettingsSectionHeader::new("Detected External CLIs"))
                .children(detected_clis.iter().map(|cli| {
                    let is_primary =
                        cli.command == settings.cli_command || cli.id == settings.cli_command;
                    let status_text = match &cli.resolved_path {
                        Some(path) => format!("Installed ({})", path.display()),
                        None => "Not found on PATH".to_string(),
                    };
                    let cli_command = cli.command.clone();
                    h_flex()
                        .justify_between()
                        .gap_3()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(cx.theme().colors().elevated_surface_background)
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(Label::new(cli.display_name))
                                        .when(cli.available, |this| {
                                            this.child(
                                                Label::new("Ready")
                                                    .size(LabelSize::XSmall)
                                                    .color(Color::Accent),
                                            )
                                        }),
                                )
                                .child(
                                    Label::new(status_text)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .child(
                            Button::new(
                                format!("set-primary-cli-{}", cli.id),
                                if is_primary { "Primary" } else { "Use as Primary" },
                            )
                            .style(if is_primary {
                                ButtonStyle::Filled
                            } else {
                                ButtonStyle::Outlined
                            })
                            .disabled(is_primary || !cli.available)
                            .on_click(move |_, _window, cx| {
                                let cmd = cli_command.clone();
                                update_supervisor_settings(cx, move |supervisor| {
                                    supervisor.cli_command = Some(cmd);
                                    supervisor.model = None;
                                });
                            }),
                        )
                })),
        )
        .child(
            v_flex()
                .gap_3()
                .child(SettingsSectionHeader::new("Primary CLI & Model"))
                .child(
                    h_flex()
                        .justify_between()
                        .gap_4()
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(Label::new("Delegation Backend"))
                                .child(
                                    Label::new("Choose whether the supervisor uses external CLIs, connected MCP servers, or both.")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .child({
                            let menu = ContextMenu::build(window, cx, |menu, _, _| {
                                menu.entry("Auto (CLI + MCP)", None, |_, cx| {
                                    update_supervisor_settings(cx, |supervisor| {
                                        supervisor.backend = Some(SupervisorBackend::Auto);
                                    });
                                })
                                .entry("External CLI Only", None, |_, cx| {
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
                    h_flex()
                        .justify_between()
                        .gap_4()
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(Label::new("Primary External CLI"))
                                .child(
                                    Label::new("Select from detected CLIs installed on this machine.")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .child({
                            let clis_for_menu = detected_clis.clone();
                            let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
                                for cli in clis_for_menu.iter().filter(|cli| cli.available) {
                                    let cmd = cli.command.clone();
                                    menu = menu.entry(cli.display_name, None, move |_, cx| {
                                        let next = cmd.clone();
                                        update_supervisor_settings(cx, move |supervisor| {
                                            supervisor.cli_command = Some(next);
                                            supervisor.model = None;
                                        });
                                    });
                                }
                                menu
                            });
                            DropdownMenu::new(
                                "supervisor-primary-cli-dropdown",
                                primary_cli_display,
                                menu,
                            )
                            .tab_index(0)
                            .style(DropdownStyle::Outlined)
                            .attach(gpui::Anchor::BottomRight)
                        }),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .gap_4()
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(Label::new("External CLI Model"))
                                .child(
                                    Label::new("Choose a detected model or leave on CLI Default. Click Detect Models to query the CLI.")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child({
                                    let models_for_menu = cached_models.clone();
                                    let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
                                        menu = menu.entry(
                                            "CLI Default (authorized)",
                                            None,
                                            |_, cx| {
                                                update_supervisor_settings(cx, |supervisor| {
                                                    supervisor.model = None;
                                                });
                                            },
                                        );
                                        for model_id in &models_for_menu {
                                            let id_for_entry = model_id.clone();
                                            menu = menu.entry(
                                                model_id.clone(),
                                                None,
                                                move |_, cx| {
                                                    let next = id_for_entry.clone();
                                                    update_supervisor_settings(
                                                        cx,
                                                        move |supervisor| {
                                                            supervisor.model = Some(next);
                                                        },
                                                    );
                                                },
                                            );
                                        }
                                        menu
                                    });
                                    DropdownMenu::new(
                                        "supervisor-model-dropdown",
                                        model_label,
                                        menu,
                                    )
                                    .tab_index(0)
                                    .style(DropdownStyle::Outlined)
                                    .attach(gpui::Anchor::BottomRight)
                                })
                                .child({
                                    let cli_for_refresh = settings.cli_command.clone();
                                    Button::new("supervisor-refresh-models", "Detect Models")
                                        .style(ButtonStyle::Outlined)
                                        .on_click(cx.listener(move |_, _, _window, cx| {
                                            let cli_cmd = cli_for_refresh.clone();
                                            cx.spawn(async move |this, cx| {
                                                cx.background_executor()
                                                    .spawn(async move {
                                                        let _ = refresh_cli_models(&cli_cmd);
                                                    })
                                                    .await;
                                                let _ = this.update(cx, |_, cx| cx.notify());
                                            })
                                            .detach();
                                        }))
                                }),
                        ),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .child(SettingsSectionHeader::new("Quick Pick Models"))
                        .child(
                            Label::new(
                                "Starred models appear at the top of the in-chat supervisor model menu, however many models the CLI reports. Entries match case-insensitively as substrings of the model id. Add a model id by hand to keep one the CLI does not list.",
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        )
                        .child({
                            let settings_for_add = settings.clone();
                            SettingsInputField::new("supervisor-add-model-input")
                                .with_placeholder("Add a model id or substring (e.g. mimo)…")
                                .tab_index(0)
                                .with_buffer_font()
                                .display_clear_button()
                                .display_confirm_button()
                                .clear_on_confirm()
                                .on_confirm(move |model_id, _window, cx| {
                                    let Some(model_id) = model_id else {
                                        return;
                                    };
                                    let model_id = model_id.trim();
                                    if model_id.is_empty() {
                                        return;
                                    }
                                    let next = settings_for_add.with_pinned_model(model_id);
                                    update_supervisor_settings(cx, move |supervisor| {
                                        supervisor.pinned_models = Some(next);
                                    });
                                })
                        })
                        .child(
                            v_flex()
                                .id("supervisor-quick-pick-models")
                                .gap_1()
                                .max_h(px(260.))
                                .overflow_y_scroll()
                                .children(cached_models.iter().enumerate().map(
                                    |(index, model_id)| {
                                        let is_pinned = settings.is_model_pinned(model_id);
                                        let settings_for_toggle = settings.clone();
                                        let all_models = cached_models.clone();
                                        let model_for_toggle = model_id.clone();
                                        h_flex()
                                            .gap_2()
                                            .px_2()
                                            .py_1()
                                            .rounded_sm()
                                            .hover(|style| {
                                                style.bg(cx.theme().colors().element_hover)
                                            })
                                            .child(
                                                IconButton::new(
                                                    format!("supervisor-pin-model-{index}"),
                                                    if is_pinned {
                                                        IconName::StarFilled
                                                    } else {
                                                        IconName::Star
                                                    },
                                                )
                                                .icon_size(IconSize::Small)
                                                .icon_color(if is_pinned {
                                                    Color::Accent
                                                } else {
                                                    Color::Muted
                                                })
                                                .tooltip(Tooltip::text(if is_pinned {
                                                    "Remove from the quick picker"
                                                } else {
                                                    "Show in the quick picker"
                                                }))
                                                .on_click(move |_, _window, cx| {
                                                    let next = settings_for_toggle
                                                        .toggled_pinned_models(
                                                            &all_models,
                                                            &model_for_toggle,
                                                            !is_pinned,
                                                        );
                                                    update_supervisor_settings(
                                                        cx,
                                                        move |supervisor| {
                                                            supervisor.pinned_models = Some(next);
                                                        },
                                                    );
                                                }),
                                            )
                                            .child(
                                                Label::new(model_id.clone())
                                                    .size(LabelSize::Small),
                                            )
                                    },
                                ))
                                .children({
                                    let unlisted = settings.unlisted_pinned_models(&cached_models);
                                    unlisted.into_iter().enumerate().map(|(index, model_id)| {
                                        let settings_for_remove = settings.clone();
                                        let model_for_remove = model_id.clone();
                                        h_flex()
                                            .gap_2()
                                            .px_2()
                                            .py_1()
                                            .rounded_sm()
                                            .hover(|style| {
                                                style.bg(cx.theme().colors().element_hover)
                                            })
                                            .child(
                                                IconButton::new(
                                                    format!("supervisor-unpin-unlisted-{index}"),
                                                    IconName::StarFilled,
                                                )
                                                .icon_size(IconSize::Small)
                                                .icon_color(Color::Accent)
                                                .tooltip(Tooltip::text(
                                                    "Remove from the quick picker",
                                                ))
                                                .on_click(move |_, _window, cx| {
                                                    let next = settings_for_remove
                                                        .with_pinned_model_removed(&model_for_remove);
                                                    update_supervisor_settings(
                                                        cx,
                                                        move |supervisor| {
                                                            supervisor.pinned_models = Some(next);
                                                        },
                                                    );
                                                }),
                                            )
                                            .child(Label::new(model_id).size(LabelSize::Small))
                                            .child(
                                                Label::new("added manually, not listed by the CLI")
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                            )
                                    })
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
                                    Label::new("Optional effort / variant level passed to the CLI.")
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
                                for effort in ["off", "low", "medium", "high", "xhigh", "max"] {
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
                .child(SettingsSectionHeader::new("Fallback Chain"))
                .child(
                    SwitchField::new(
                        "supervisor-auto-fallback",
                        Some("Auto-Fallback on Rate Limit or Error"),
                        Some(
                            "If the primary CLI hits rate limits, quota errors, auth errors, or is unavailable, automatically try the enabled fallback CLIs below before falling back to native tools."
                                .into(),
                        ),
                        settings.auto_fallback,
                        |state, _window, cx| {
                            let enabled = *state == ToggleState::Selected;
                            update_supervisor_settings(cx, move |supervisor| {
                                supervisor.auto_fallback = Some(enabled);
                            });
                        },
                    )
                    .tab_index(0),
                )
                .children(
                    detected_clis
                        .iter()
                        .filter(|cli| {
                            cli.command != settings.cli_command && cli.id != settings.cli_command
                        })
                        .map(|cli| {
                            let is_enabled = settings.fallback_clis.iter().any(|item| {
                                item == &cli.command || item == cli.id
                            });
                            let current_fallbacks = settings.fallback_clis.clone();
                            let cmd = cli.command.clone();
                            let cli_id = cli.id;
                            let subtitle = if cli.available {
                                format!("Use {} as a fallback when primary fails", cli.command)
                            } else {
                                format!("{} (not currently found on PATH)", cli.command)
                            };
                            SwitchField::new(
                                format!("supervisor-fallback-{}", cli.id),
                                Some(cli.display_name),
                                Some(subtitle.into()),
                                is_enabled,
                                move |state, _window, cx| {
                                    let checked = *state == ToggleState::Selected;
                                    let mut next = current_fallbacks.clone();
                                    next.retain(|item| item != &cmd && item != cli_id);
                                    if checked {
                                        next.push(cmd.clone());
                                    }
                                    update_supervisor_settings(cx, move |supervisor| {
                                        supervisor.fallback_clis = Some(next);
                                    });
                                },
                            )
                            .tab_index(0)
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
                            Label::new("After a 429 / quota error, blocks further calls to that specific CLI for this duration and switches to fallback CLIs or native tools.")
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
