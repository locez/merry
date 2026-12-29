use super::{
    command::{self, PaletteCommand, SlashCommandMatch},
    controller::{ControllerEffect, handle_key_action},
    input::TuiSubmission,
    keymap::KeyAction,
    plan_controller::PlanEffect,
    provider_overlay::ProviderOverlayAction,
    state::{TimelineItem, TuiState},
};
use merry::profiles::CodingWorkflowCommand;

pub(crate) fn slash_input_effect(state: &mut TuiState) -> Option<ControllerEffect> {
    let raw_input = state.plain_input_text().map(str::to_owned)?;
    let matched = command::match_slash_input(&raw_input);
    match matched {
        SlashCommandMatch::NotCommand => None,
        SlashCommandMatch::Known(command, args) => {
            let owned_args = args.map(str::to_owned);
            state.clear_input();
            match command.command {
                PaletteCommand::TogglePlanMode if owned_args.is_some() => {
                    if state.is_distilling_handoff() {
                        prepare_timeline_feedback(state);
                        state.push_timeline_item(TimelineItem::LocalCommand {
                            title: "Handoff in progress".to_owned(),
                            body: "Cancel handoff distillation before starting Plan Mode with a prompt."
                                .to_owned(),
                        });
                        return Some(ControllerEffect::None);
                    }
                    state.close_overlay();
                    state.follow_latest_if_detached();
                    Some(ControllerEffect::Plan(PlanEffect::SetMode {
                        enabled: true,
                        initial_prompt: owned_args,
                    }))
                }
                PaletteCommand::CompactContext => Some(compact_effect(state, owned_args)),
                PaletteCommand::Handoff => Some(handoff_effect(state, owned_args)),
                PaletteCommand::RenameSession => Some(rename_session_effect(state, owned_args)),
                PaletteCommand::Attach => Some(match owned_args.filter(|p| !p.trim().is_empty()) {
                    Some(path) => {
                        state.close_overlay();
                        ControllerEffect::AttachFile(path)
                    }
                    None => run_palette_command(PaletteCommand::Attach, state),
                }),
                PaletteCommand::SwitchReasoning => {
                    Some(reasoning_command_effect(state, owned_args))
                }
                PaletteCommand::SwitchServiceTier => {
                    Some(service_tier_command_effect(state, owned_args))
                }
                PaletteCommand::ShowTips => Some(tips_command_effect(state, owned_args)),
                PaletteCommand::Expand => Some(workflow_submit_effect(
                    state,
                    CodingWorkflowCommand::Expand,
                    owned_args.as_deref(),
                    raw_input.trim().to_owned(),
                )),
                PaletteCommand::Orchestrate => Some(workflow_submit_effect(
                    state,
                    CodingWorkflowCommand::Orchestrate,
                    owned_args.as_deref(),
                    raw_input.trim().to_owned(),
                )),
                PaletteCommand::CodeReview => Some(workflow_submit_effect(
                    state,
                    CodingWorkflowCommand::CodeReview,
                    owned_args.as_deref(),
                    raw_input.trim().to_owned(),
                )),
                PaletteCommand::SecurityReview => Some(workflow_submit_effect(
                    state,
                    CodingWorkflowCommand::SecurityReview,
                    owned_args.as_deref(),
                    raw_input.trim().to_owned(),
                )),
                _ => Some(run_palette_command(command.command, state)),
            }
        }
        SlashCommandMatch::Unknown(name) => {
            let detail = if name.is_empty() {
                "Type /help to list commands, or prefix the text with a space to send it."
                    .to_owned()
            } else {
                format!(
                    "/{name} is not available. Type /help, or prefix the text with a space to send it."
                )
            };
            prepare_timeline_feedback(state);
            state.close_completion_menu();
            state.push_timeline_item(TimelineItem::Muted {
                title: "Unknown command".to_owned(),
                detail,
            });
            Some(ControllerEffect::None)
        }
        SlashCommandMatch::ArgumentsNotSupported(name) => {
            let detail = format!("/{name} does not accept arguments.");
            prepare_timeline_feedback(state);
            state.close_completion_menu();
            state.push_timeline_item(TimelineItem::Muted {
                title: "Command not run".to_owned(),
                detail,
            });
            Some(ControllerEffect::None)
        }
    }
}

pub(crate) fn run_palette_command(
    command: PaletteCommand,
    state: &mut TuiState,
) -> ControllerEffect {
    if let Some(effect) = super::plan_controller::palette_effect(command, state) {
        return effect;
    }
    match command {
        PaletteCommand::OpenSettings => {
            state.close_overlay();
            state.open_settings();
            ControllerEffect::None
        }
        PaletteCommand::OpenPermissions => {
            state.close_overlay();
            state.open_settings_category(
                crate::tui::settings_overlay::SettingsCategory::Permissions,
            );
            ControllerEffect::RefreshPermissions
        }
        PaletteCommand::SwitchModel => {
            state.close_overlay();
            if let Some(alias) = state.active_or_first_provider_alias() {
                ControllerEffect::Provider(ProviderOverlayAction::OpenModelPicker {
                    alias,
                    target: crate::tui::provider_selection::ModelPickerTarget::QuickSwitch,
                })
            } else {
                ControllerEffect::Provider(ProviderOverlayAction::OpenProviderManager)
            }
        }
        PaletteCommand::SwitchReasoning => reasoning_command_effect(state, None),
        PaletteCommand::SwitchServiceTier => service_tier_command_effect(state, None),
        PaletteCommand::RefreshModelCards => {
            state.close_overlay();
            ControllerEffect::RefreshModelCards
        }
        PaletteCommand::OpenSkills => {
            state.close_overlay();
            if !state.open_skills_picker() {
                prepare_timeline_feedback(state);
                state.push_timeline_item(TimelineItem::LocalCommand {
                    title: "Skills".to_owned(),
                    body: "No skills loaded. Add SKILL.md files under a configured [skills] root (see config.toml), or reference skills inline with $skill-name.".to_owned(),
                });
            }
            ControllerEffect::None
        }
        PaletteCommand::OpenProviders => {
            ControllerEffect::Provider(ProviderOverlayAction::OpenProviderManager)
        }
        PaletteCommand::ShowShortcuts => {
            state.close_overlay();
            state.open_settings_category(crate::tui::settings_overlay::SettingsCategory::Shortcuts);
            ControllerEffect::None
        }
        PaletteCommand::ShowTips => tips_command_effect(state, None),
        PaletteCommand::ShowHelp => {
            prepare_timeline_feedback(state);
            let body = command::slash_help_body(state.keymap());
            state.push_timeline_item(TimelineItem::LocalCommand {
                title: "Command help".to_owned(),
                body,
            });
            ControllerEffect::None
        }
        PaletteCommand::ShowStatus => {
            prepare_timeline_feedback(state);
            let body = state.command_status_body();
            state.push_timeline_item(TimelineItem::LocalCommand {
                title: "Session status".to_owned(),
                body,
            });
            ControllerEffect::None
        }
        PaletteCommand::ShowTasks => {
            prepare_timeline_feedback(state);
            ControllerEffect::ShowTasks
        }
        #[cfg(feature = "web")]
        PaletteCommand::OpenSessionInBrowser => {
            state.close_overlay();
            handle_key_action(KeyAction::OpenSessionInBrowser, state)
        }
        PaletteCommand::ReviewPreviousUserInput => {
            state.close_overlay();
            handle_key_action(KeyAction::ReviewPreviousUserInput, state)
        }
        PaletteCommand::JumpToLatestResponse => {
            state.close_overlay();
            handle_key_action(KeyAction::JumpToLatestResponse, state)
        }
        PaletteCommand::OpenCommandDetails => {
            handle_key_action(KeyAction::OpenCommandDetails, state)
        }
        PaletteCommand::FollowLatest => {
            state.close_overlay();
            state.follow_latest();
            ControllerEffect::None
        }
        PaletteCommand::Interrupt => {
            prepare_timeline_feedback(state);
            if state.can_interrupt_run() {
                state.begin_stop_feedback();
                ControllerEffect::Interrupt
            } else if state.is_distilling_handoff() {
                ControllerEffect::Interrupt
            } else if state.is_interrupting() {
                state.repeat_stop_feedback();
                ControllerEffect::None
            } else {
                state.push_timeline_item(TimelineItem::LocalCommand {
                    title: "Nothing to stop".to_owned(),
                    body: "No model or tool run is active.".to_owned(),
                });
                ControllerEffect::None
            }
        }
        PaletteCommand::NewSession => require_idle_effect(
            state,
            "New session unavailable",
            "starting a new session",
            ControllerEffect::NewSession,
        ),
        PaletteCommand::ResumeSession => require_idle_effect(
            state,
            "Resume unavailable",
            "switching sessions",
            ControllerEffect::ResumeSession,
        ),
        PaletteCommand::RenameSession | PaletteCommand::Attach => {
            let prefix = if command == PaletteCommand::Attach {
                "/attach "
            } else {
                "/rename "
            };
            state.close_overlay();
            state.clear_input();
            state.insert_input_paste(prefix);
            state.close_completion_menu();
            ControllerEffect::None
        }
        PaletteCommand::CompactContext => compact_effect(state, None),
        PaletteCommand::Handoff => handoff_effect(state, None),
        PaletteCommand::CopyLastResponse => copy_last_response_effect(state),
        PaletteCommand::SaveSession => require_idle_effect(
            state,
            "Save unavailable",
            "saving the session",
            ControllerEffect::SaveSession,
        ),
        PaletteCommand::Expand => workflow_submit_effect(
            state,
            CodingWorkflowCommand::Expand,
            None,
            format!("/{}", CodingWorkflowCommand::Expand.name()),
        ),
        PaletteCommand::Orchestrate => workflow_submit_effect(
            state,
            CodingWorkflowCommand::Orchestrate,
            None,
            format!("/{}", CodingWorkflowCommand::Orchestrate.name()),
        ),
        PaletteCommand::CodeReview => workflow_submit_effect(
            state,
            CodingWorkflowCommand::CodeReview,
            None,
            format!("/{}", CodingWorkflowCommand::CodeReview.name()),
        ),
        PaletteCommand::SecurityReview => workflow_submit_effect(
            state,
            CodingWorkflowCommand::SecurityReview,
            None,
            format!("/{}", CodingWorkflowCommand::SecurityReview.name()),
        ),
        PaletteCommand::TogglePlanMode | PaletteCommand::ViewPlans => {
            unreachable!("plan command handled above")
        }
        PaletteCommand::Quit => {
            state.close_overlay();
            ControllerEffect::Quit
        }
    }
}

fn copy_last_response_effect(state: &mut TuiState) -> ControllerEffect {
    state.close_overlay();
    match state.latest_assistant_response() {
        Some(text) => match crate::tui::copy_controls::validate_copy_text(text) {
            Ok(valid) => ControllerEffect::CopyText(valid),
            Err(crate::tui::copy_controls::CopyTextError::TooLarge) => {
                ControllerEffect::CopyTextTooLarge
            }
        },
        None => {
            state.show_clipboard_feedback(
                "Nothing to copy: no assistant response yet".to_owned(),
                true,
            );
            ControllerEffect::None
        }
    }
}

fn reasoning_command_effect(state: &mut TuiState, arg: Option<String>) -> ControllerEffect {
    let Some(alias) = state.active_or_first_provider_alias() else {
        state.close_overlay();
        return ControllerEffect::Provider(ProviderOverlayAction::OpenProviderManager);
    };
    let model = state
        .preferences()
        .model_for_provider(&alias)
        .map(str::to_owned)
        .unwrap_or_else(|| state.model_label().to_owned());
    if let Some(raw) = arg.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw.to_ascii_lowercase();
        let effort = if matches!(lower.as_str(), "default" | "inherit" | "off" | "none") {
            None
        } else {
            match merry::providers::ReasoningEffort::new(raw) {
                Ok(effort) => Some(effort),
                Err(err) => {
                    prepare_timeline_feedback(state);
                    state.push_timeline_item(TimelineItem::Muted {
                        title: "Invalid reasoning effort".to_owned(),
                        detail: err.to_string(),
                    });
                    return ControllerEffect::None;
                }
            }
        };
        state.close_overlay();
        return ControllerEffect::Provider(ProviderOverlayAction::SelectReasoning {
            alias,
            model,
            reasoning_effort: effort,
            target: crate::tui::provider_selection::ModelPickerTarget::QuickReasoning,
        });
    }
    let current = state
        .preferences()
        .reasoning_effort_for_model(&alias, &model)
        .map(merry::providers::ReasoningEffort::as_str)
        .or_else(|| state.reasoning_effort_label())
        .map(str::to_owned);
    let capability = state
        .active_model_card()
        .and_then(|card| card.reasoning.clone());
    state.open_reasoning_picker_with_initial(
        alias,
        model,
        current.as_deref(),
        capability.as_ref(),
        crate::tui::provider_selection::ModelPickerTarget::QuickReasoning,
    );
    ControllerEffect::None
}

fn service_tier_command_effect(state: &mut TuiState, arg: Option<String>) -> ControllerEffect {
    let muted = |state: &mut TuiState, title: &str, detail: &str| {
        prepare_timeline_feedback(state);
        state.push_timeline_item(TimelineItem::Muted {
            title: title.to_owned(),
            detail: detail.to_owned(),
        });
        ControllerEffect::None
    };
    let Some(alias) = state.current_provider_alias().map(str::to_owned) else {
        if state.settings_defaults().provider_aliases.is_empty() {
            state.close_overlay();
            return ControllerEffect::Provider(ProviderOverlayAction::OpenProviderManager);
        }
        return muted(
            state,
            "Service tier unavailable",
            "Select an active provider first (/providers).",
        );
    };
    let Some(spec) = state.active_tier_spec() else {
        let msg = "Active provider does not support configurable service tiers.";
        return muted(state, "Service tier unavailable", msg);
    };
    let Some(raw) = arg.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        state.open_settings_item(crate::tui::settings_overlay::SettingItem::ServiceTier);
        return ControllerEffect::None;
    };
    let lower = raw.to_ascii_lowercase();
    let tier = if matches!(lower.as_str(), "inherit" | "unset" | "off" | "none") {
        None
    } else if spec.supports(&lower) {
        Some(lower)
    } else {
        let label = crate::tui::state::tier_display_label(spec).to_ascii_lowercase();
        let opts = spec.options.join(", ");
        let msg = format!("Unsupported value \"{raw}\" for {alias}. Valid: {opts} (or off).");
        return muted(state, &format!("Invalid {label}"), &msg);
    };
    prepare_timeline_feedback(state);
    ControllerEffect::ApplyProviderTier { alias, tier, spec }
}

fn rename_session_effect(state: &mut TuiState, title: Option<String>) -> ControllerEffect {
    prepare_timeline_feedback(state);
    let cleaned = title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(title) = cleaned {
        return ControllerEffect::RenameSession(title.to_owned());
    }
    let current = state
        .session_topic()
        .filter(|topic| !topic.trim().is_empty())
        .unwrap_or("Untitled session");
    state.push_timeline_item(TimelineItem::LocalCommand {
        title: "Rename session".to_owned(),
        body: format!("Current title: {current}\nUsage: /rename <new title>"),
    });
    ControllerEffect::None
}

fn require_idle_effect(
    state: &mut TuiState,
    title: &str,
    verb: &str,
    effect: ControllerEffect,
) -> ControllerEffect {
    prepare_timeline_feedback(state);
    if state.is_active_run() || state.is_distilling_handoff() {
        let blocker = if state.is_distilling_handoff() {
            "Cancel handoff distillation"
        } else {
            "Stop the active run"
        };
        state.push_timeline_item(TimelineItem::LocalCommand {
            title: title.to_owned(),
            body: format!("{blocker} before {verb}."),
        });
        ControllerEffect::None
    } else {
        effect
    }
}

fn compact_effect(state: &mut TuiState, focus: Option<String>) -> ControllerEffect {
    require_idle_effect(
        state,
        "Compaction unavailable",
        "compacting context",
        ControllerEffect::CompactContext { focus },
    )
}

fn handoff_effect(state: &mut TuiState, focus: Option<String>) -> ControllerEffect {
    require_idle_effect(
        state,
        "Handoff unavailable",
        "handing off this session",
        ControllerEffect::StartHandoff { focus },
    )
}

fn workflow_submit_effect(
    state: &mut TuiState,
    workflow: CodingWorkflowCommand,
    scope: Option<&str>,
    history_text: String,
) -> ControllerEffect {
    prepare_timeline_feedback(state);
    if state.is_distilling_handoff() {
        state.push_timeline_item(TimelineItem::LocalCommand {
            title: "Handoff in progress".to_owned(),
            body: "Cancel handoff distillation before running a workflow command.".to_owned(),
        });
        return ControllerEffect::None;
    }
    ControllerEffect::Submit(TuiSubmission {
        text: workflow.build_prompt(scope),
        history_text,
        images: Vec::new(),
    })
}

fn prepare_timeline_feedback(state: &mut TuiState) {
    state.close_overlay();
    state.follow_latest();
}

fn tips_command_effect(state: &mut TuiState, arg: Option<String>) -> ControllerEffect {
    let Some(raw) = arg.as_deref().map(str::trim).filter(|v| !v.is_empty()) else {
        prepare_timeline_feedback(state);
        let el = state.tip_eligibility();
        let body = crate::tui::tips::format_tips_reference(state.keymap(), el, state.show_tips());
        let item = TimelineItem::LocalCommand {
            title: "Tips".into(),
            body,
        };
        state.push_timeline_item(item);
        return ControllerEffect::None;
    };
    let lower = raw.to_ascii_lowercase();
    let off =
        "Auto tips are off. Run /tips on (or Settings -> Interaction -> Tips) to enable them.";
    let (title, detail, pref) = match lower.as_str() {
        "next" if state.show_tips() => {
            state.close_overlay();
            state.cycle_tip_now(std::time::Instant::now());
            return ControllerEffect::None;
        }
        "next" => ("Tips", off.into(), None),
        "on" => ("Tips", "Auto tips enabled.".into(), Some(true)),
        "off" => (
            "Tips",
            "Auto tips disabled. Run /tips on to re-enable.".into(),
            Some(false),
        ),
        _ => (
            "Invalid /tips argument",
            format!("Unknown option \"{raw}\". Usage: /tips [next|on|off]"),
            None,
        ),
    };
    if let Some(enabled) = pref {
        state.set_show_tips_preference(enabled);
    }
    prepare_timeline_feedback(state);
    state.push_timeline_item(TimelineItem::Muted {
        title: title.into(),
        detail,
    });
    match pref {
        Some(_) => ControllerEffect::PersistPreferences(state.preferences().clone()),
        None => ControllerEffect::None,
    }
}
