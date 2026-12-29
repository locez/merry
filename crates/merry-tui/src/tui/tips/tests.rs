use super::{
    LONG_WAIT_THRESHOLD, MIN_DWELL, POST_TURN_INTERVAL, QUIET_STREAM_THRESHOLD, TIP_COOLDOWN,
    TipScheduleInput, TipSessionState,
    catalog::{TIP_CATALOG, TipContext, TipEligibility, resolve_tip, resolve_tip_index},
};
use crate::{
    config::{TuiKeymapToml, TuiThemeToml},
    tui::{
        click_target::{PointerTarget, pointer_target},
        command::{PaletteCommand, match_slash_input},
        command_controller::{run_palette_command, slash_input_effect},
        controller::{ControllerEffect, handle_key_event, handle_mouse_input},
        keymap::{KeyAction, Keymap},
        overlay::SettingItem,
        render::{
            cockpit_rects, render_to_buffer, render_to_text, status_middle_free_at, status_tip_rect,
        },
        settings_overlay::SettingsCategory,
        state::{TimelineItem, TuiState},
        text_interaction::MouseInput,
        theme::{SemanticColor, ThemePreset, TuiTheme},
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::{
    events::{
        AgentRunState, ContextWindowSource, ModelUsage, SessionUsage, SkillMetadata,
        UsageContextWindow,
    },
    permissions::{
        ActivePermissionGrants, SessionGrantId, SessionPermissionGrant, SessionPermissionGrantKind,
    },
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Size},
    style::{Color, Modifier},
};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

fn state_with_seed(seed: u64) -> TuiState {
    TuiState::new(
        PathBuf::from("/home/alice/WorkSpace/merry"),
        "claude-sonnet-4".to_owned(),
        Keymap::default(),
        TuiTheme::from_preset(ThemePreset::Sakura),
    )
    .with_home_dir(Some(PathBuf::from("/home/alice")))
    .with_animations(false)
    .with_tip_seed(seed)
}

fn active_state_with_tip(seed: u64) -> TuiState {
    let mut state = state_with_seed(seed);
    state.push_timeline_item(TimelineItem::User {
        text: "Explain the layout".to_owned(),
    });
    state.push_timeline_item(TimelineItem::Assistant {
        text: "Done.".to_owned(),
    });
    assert!(state.cycle_tip_now());
    state
}

fn row_text(buf: &Buffer, y: u16) -> String {
    (buf.area.x..buf.area.right())
        .map(|x| buf[(x, y)].symbol())
        .collect()
}

fn find_in_row(buf: &Buffer, y: u16, needle: &str) -> Option<u16> {
    let line = row_text(buf, y);
    let byte_idx = line.find(needle)?;
    let cols = UnicodeWidthStr::width(&line[..byte_idx]);
    u16::try_from(cols).ok().map(|c| buf.area.x + c)
}

#[test]
fn catalog_entries_have_unique_ids_valid_markup_and_strict_width_budgets() {
    let keymap = Keymap::default();
    let eligibility = TipEligibility {
        has_skills: true,
        has_service_tier: true,
        has_multiple_providers: true,
    };
    let mut ids = BTreeSet::new();
    for entry in TIP_CATALOG {
        assert!(ids.insert(entry.id), "duplicate tip id: {}", entry.id);
        assert_eq!(
            entry.full.matches('`').count() % 2,
            0,
            "unclosed backtick in full copy for {}",
            entry.id
        );
        assert_eq!(
            entry.short.matches('`').count() % 2,
            0,
            "unclosed backtick in short copy for {}",
            entry.id
        );
        let resolved =
            resolve_tip(entry, &keymap, eligibility).expect("tip should resolve with full elig");
        let alt_key_delta = if cfg!(target_os = "macos") {
            0
        } else if entry.key_action.is_some_and(|a| {
            keymap
                .binding_label_for(a)
                .is_some_and(|label| label.starts_with("Alt+"))
        }) {
            // Account for "Option+" being 3 columns wider than "Alt+" on macOS.
            3
        } else {
            0
        };
        let full_extra = if entry.full.contains("{key}") {
            alt_key_delta
        } else {
            0
        };
        let short_extra = if entry.short.contains("{key}") {
            alt_key_delta
        } else {
            0
        };
        assert!(
            resolved.full.display_width + full_extra <= 48,
            "tip {} full copy too wide ({} + macOS {full_extra} > 48): {:?}",
            entry.id,
            resolved.full.display_width,
            resolved.full.plain_text()
        );
        assert!(
            resolved.short.display_width + short_extra <= 25,
            "tip {} short copy too wide ({} + macOS {short_extra} > 25): {:?}",
            entry.id,
            resolved.short.display_width,
            resolved.short.plain_text()
        );
    }
    assert!(TIP_CATALOG.len() >= 22);
}

#[test]
fn dynamic_keymap_and_runtime_eligibility_filter_and_interpolate_tips() {
    let custom_keymap = Keymap::from_config(&TuiKeymapToml {
        open_command_details: Some("ctrl+k".to_owned()),
        ..TuiKeymapToml::default()
    })
    .expect("valid keymap");
    let details_entry = TIP_CATALOG
        .iter()
        .find(|entry| entry.id == "command-details")
        .expect("command-details tip");
    let resolved = resolve_tip(details_entry, &custom_keymap, TipEligibility::default())
        .expect("command-details should resolve");
    assert!(
        resolved.full.plain_text().contains("Ctrl+K"),
        "expected rebound Ctrl+K in {:?}",
        resolved.full.plain_text()
    );

    // Rebinding another action onto Ctrl+R unbinds HistorySearch -> history-search tip must skip.
    let unbound_history = Keymap::from_config(&TuiKeymapToml {
        insert_newline: Some("ctrl+r".to_owned()),
        ..TuiKeymapToml::default()
    })
    .expect("valid keymap");
    assert_eq!(
        unbound_history.binding_label_for(KeyAction::HistorySearch),
        None
    );
    let history_entry = TIP_CATALOG
        .iter()
        .find(|entry| entry.id == "history-search")
        .expect("history-search tip");
    assert!(resolve_tip(history_entry, &unbound_history, TipEligibility::default()).is_none());

    // Runtime prerequisites gate skills / service-tier / multi-provider tips.
    for (id, field_elig) in [
        (
            "skills-picker",
            TipEligibility {
                has_skills: true,
                ..TipEligibility::default()
            },
        ),
        (
            "service-tier",
            TipEligibility {
                has_service_tier: true,
                ..TipEligibility::default()
            },
        ),
        (
            "multi-provider",
            TipEligibility {
                has_multiple_providers: true,
                ..TipEligibility::default()
            },
        ),
    ] {
        let entry = TIP_CATALOG.iter().find(|e| e.id == id).expect(id);
        assert!(resolve_tip(entry, &Keymap::default(), TipEligibility::default()).is_none());
        assert!(resolve_tip(entry, &Keymap::default(), field_elig).is_some());
    }
}

#[test]
fn deck_shuffle_visits_every_eligible_tip_once_and_avoids_boundary_repeats() {
    let keymap = Keymap::default();
    let elig = TipEligibility::default();
    let eligible_count = (0..TIP_CATALOG.len())
        .filter(|&i| resolve_tip_index(i, &keymap, elig).is_some())
        .count();

    let mut scheduler = TipSessionState::new_seeded(42);
    let base = Instant::now();
    let mut cycle1 = Vec::new();
    for step in 0..eligible_count {
        let idx = scheduler
            .cycle_now(
                base + Duration::from_secs(step as u64),
                false,
                &keymap,
                elig,
                TipContext::default(),
                None,
            )
            .expect("tip index");
        cycle1.push(idx);
    }
    let unique1: BTreeSet<usize> = cycle1.iter().copied().collect();
    assert_eq!(unique1.len(), eligible_count, "first cycle must not repeat");

    let first_of_cycle2 = scheduler
        .cycle_now(
            base + Duration::from_secs(eligible_count as u64),
            false,
            &keymap,
            elig,
            TipContext::default(),
            None,
        )
        .expect("second cycle tip");
    assert_ne!(
        first_of_cycle2,
        *cycle1.last().expect("non-empty cycle"),
        "reshuffle must avoid back-to-back repeat across cycle boundary"
    );

    // Context boost must also avoid repeating `last_shown_index` across a reshuffle boundary.
    let cmd_details_idx = TIP_CATALOG
        .iter()
        .position(|e| e.id == "command-details")
        .expect("command-details tip");
    let mut boost_sched = TipSessionState::new_seeded(99);
    boost_sched.deck = vec![cmd_details_idx];
    boost_sched.cycle_seen = (0..TIP_CATALOG.len())
        .filter(|&i| i != cmd_details_idx)
        .collect();
    let finish_cmd_ctx = TipContext {
        has_finished_command: true,
        ..TipContext::default()
    };
    assert_eq!(
        boost_sched.cycle_now(base, false, &keymap, elig, finish_cmd_ctx, None),
        Some(cmd_details_idx),
        "last item of cycle 1 should be command-details"
    );
    let next_after_reshuffle = boost_sched
        .cycle_now(
            base + Duration::from_secs(1),
            false,
            &keymap,
            elig,
            finish_cmd_ctx,
            None,
        )
        .expect("cycle 2 first tip");
    assert_ne!(
        next_after_reshuffle, cmd_details_idx,
        "context boost must not immediately repeat command-details across a reshuffle boundary"
    );
}

#[test]
fn startup_hydration_and_mid_session_eligibility_include_gated_tips_in_cycle_one() {
    use crate::config::{ConfiguredProviderKind, provider_tier_spec};
    use crate::tui::preferences::{ProviderDefaults, TuiPreferences, TuiSettingsDefaults};
    use std::collections::BTreeMap;

    let mut state = state_with_seed(17);
    state.set_completion_skills(vec![
        SkillMetadata::new(
            "demo-skill",
            "Demo skill",
            PathBuf::from("skills/demo/SKILL.md"),
            PathBuf::from("/skills"),
        )
        .unwrap(),
    ]);
    let tier_spec = provider_tier_spec(ConfiguredProviderKind::Anthropic, None);
    let defaults = TuiSettingsDefaults {
        provider_aliases: vec!["claude".to_owned(), "openai".to_owned()],
        provider: Some("claude".to_owned()),
        providers: BTreeMap::from([(
            "claude".to_owned(),
            ProviderDefaults {
                kind: Some(ConfiguredProviderKind::Anthropic),
                tier_spec: Some(tier_spec),
                ..ProviderDefaults::default()
            },
        )]),
        ..TuiSettingsDefaults::default()
    };
    state.configure_preferences(TuiPreferences::default(), defaults);

    let full_elig = state.tip_eligibility();
    assert!(full_elig.has_skills && full_elig.has_service_tier && full_elig.has_multiple_providers);

    // Collect the welcome tip + remaining cycle-1 draws; all 3 gated tips must appear in cycle 1.
    let mut seen_ids = BTreeSet::new();
    seen_ids.insert(state.welcome_tip_resolved().expect("welcome tip").id);
    state.push_timeline_item(TimelineItem::User {
        text: "go".to_owned(),
    });
    let total_eligible = (0..TIP_CATALOG.len())
        .filter(|&i| resolve_tip_index(i, state.keymap(), full_elig).is_some())
        .count();
    for _ in 1..total_eligible {
        assert!(state.cycle_tip_now());
        seen_ids.insert(state.active_status_tip_resolved().expect("tip").id);
    }
    assert_eq!(seen_ids.len(), total_eligible);
    for gated in ["skills-picker", "service-tier", "multi-provider"] {
        assert!(
            seen_ids.contains(gated),
            "hydrated gated tip {gated} must appear within cycle 1"
        );
    }
}

#[test]
fn acknowledged_failure_never_miscounts_as_completed_and_handoff_cancel_clears_tip() {
    let mut state = state_with_seed(23);
    state.push_timeline_item(TimelineItem::User {
        text: "turn".to_owned(),
    });
    let base = Instant::now();

    // Turn 1 fails, then user activity clears `unseen_turn_outcome` BEFORE `WaitingForInput` arrives.
    // Even with POST_TURN_INTERVAL == 1, a failed turn must never trigger a post-turn tip.
    state.set_run_state_at(AgentRunState::RunningModel, base);
    state.record_run_failed("provider_error", "boom");
    state.acknowledge_turn_outcome();
    state.set_run_state_at(
        AgentRunState::WaitingForInput,
        base + Duration::from_secs(1),
    );
    assert!(
        state.active_status_tip_resolved().is_none(),
        "failed turn must not miscount as completed after acknowledge_turn_outcome()"
    );

    // Handoff distillation wait tip must clear on cancel_handoff_distillation().
    let _gen = state.begin_handoff_distillation();
    let after_wait = Instant::now() + LONG_WAIT_THRESHOLD + Duration::from_secs(1);
    assert!(state.on_tip_active_tick_at(after_wait));
    assert!(state.active_status_tip_resolved().is_some());
    let _ = state.cancel_handoff_distillation();
    assert!(
        state.active_status_tip_resolved().is_none(),
        "cancel_handoff_distillation must clear active wait tip"
    );
}

#[test]
fn scheduler_enforces_wait_stream_quiet_cooldown_post_turn_dwell_and_context_boost() {
    assert_eq!(POST_TURN_INTERVAL, 1);
    let keymap = Keymap::default();
    let elig = TipEligibility::default();
    let mut scheduler = TipSessionState::new_seeded(7);
    let t0 = Instant::now();
    let input_at = |now: Instant, suppressed: bool, context: TipContext| TipScheduleInput {
        now,
        show_tips: true,
        has_timeline: true,
        suppressed,
        max_body_width: None,
        keymap: &keymap,
        eligibility: elig,
        context,
    };

    // 1. Wait < 6s does not trigger.
    assert!(!scheduler.on_active_tick(
        input_at(t0 + Duration::from_secs(5), false, TipContext::default()),
        Some(Duration::from_secs(5)),
    ));
    assert!(scheduler.active_tip_index().is_none());

    // 2. Active delta within 3s suppresses >= 6s wait trigger.
    scheduler.on_assistant_delta(t0 + Duration::from_secs(5));
    assert!(!scheduler.on_active_tick(
        input_at(t0 + Duration::from_secs(7), false, TipContext::default()),
        Some(Duration::from_secs(7)),
    ));
    assert!(scheduler.active_tip_index().is_none());

    // 3. Once quiet >= 3s and wait >= 6s, triggers with contextual boost (HighContext -> compact/handoff).
    let t_wait = t0 + LONG_WAIT_THRESHOLD + QUIET_STREAM_THRESHOLD;
    let high_ctx = TipContext {
        high_context: true,
        ..TipContext::default()
    };
    assert!(scheduler.on_active_tick(
        input_at(t_wait, false, high_ctx),
        Some(LONG_WAIT_THRESHOLD + QUIET_STREAM_THRESHOLD),
    ));
    let wait_tip_idx = scheduler.active_tip_index().expect("wait tip shown");
    assert!(
        matches!(
            TIP_CATALOG[wait_tip_idx].id,
            "compact-context" | "handoff-session"
        ),
        "expected context-boosted tip, got {}",
        TIP_CATALOG[wait_tip_idx].id
    );

    // 4. Turn settling keeps the wait tip calm through idle, and early Submit respects 15s MIN_DWELL.
    assert!(!scheduler.on_turn_settled(
        input_at(
            t_wait + Duration::from_secs(2),
            false,
            TipContext::default()
        ),
        true,
    ));
    assert_eq!(scheduler.active_tip_index(), Some(wait_tip_idx));
    scheduler.on_user_submit(t_wait + Duration::from_secs(5));
    assert_eq!(
        scheduler.active_tip_index(),
        Some(wait_tip_idx),
        "tip must survive Submit before 15s MIN_DWELL elapses"
    );
    assert!(!scheduler.on_active_tick(
        input_at(
            t_wait + MIN_DWELL - Duration::from_secs(1),
            false,
            TipContext::default()
        ),
        Some(Duration::from_secs(1)),
    ));
    assert_eq!(scheduler.active_tip_index(), Some(wait_tip_idx));
    assert!(scheduler.on_active_tick(
        input_at(t_wait + MIN_DWELL, false, TipContext::default()),
        Some(Duration::from_secs(2)),
    ));
    assert!(
        scheduler.active_tip_index().is_none(),
        "deferred clear must fire once 15s MIN_DWELL elapses"
    );

    // 5. Cooldown (300s) blocks post-turn triggers inside 5-min window even with POST_TURN_INTERVAL == 1;
    //    errors never trigger, and the first completed turn after cooldown triggers immediately.
    for turn in 1..=2u32 {
        let now = t_wait + Duration::from_secs(30 + u64::from(turn) * 10);
        assert!(
            !scheduler.on_turn_settled(input_at(now, false, TipContext::default()), true),
            "cooldown must block turn {turn} inside 5-min window"
        );
    }
    let after_cooldown = t_wait + TIP_COOLDOWN + Duration::from_secs(1);
    assert!(!scheduler.on_turn_settled(
        input_at(after_cooldown, false, TipContext::default()),
        false,
    ));
    assert!(scheduler.active_tip_index().is_none());

    assert!(scheduler.on_turn_settled(
        input_at(
            after_cooldown + Duration::from_secs(5),
            false,
            TipContext::default()
        ),
        true,
    ));
    let post_turn_idx = scheduler.active_tip_index().expect("post-turn tip");
    assert_ne!(post_turn_idx, wait_tip_idx);

    // Submitting after >= 15s clears immediately.
    scheduler.on_user_submit(after_cooldown + Duration::from_secs(5) + MIN_DWELL);
    assert!(scheduler.active_tip_index().is_none());
}

#[test]
fn status_bar_tips_respect_width_budgets_preserve_chips_and_never_truncate() {
    let mut state = active_state_with_tip(11);
    let resolved = state.active_status_tip_resolved().expect("active tip");
    let full_plain = resolved.full.plain_text();
    let short_plain = resolved.short.plain_text();

    // 140 & 120 cols (idle): full copy renders cleanly alongside all chips, clean composer bottom hairline.
    for width in [140u16, 120u16] {
        let buf = render_to_buffer(&state, width, 24);
        let status = row_text(&buf, 23);
        let bottom_hairline = row_text(&buf, 22);
        assert!(
            status.contains(&format!("✦ Tip: {full_plain}")),
            "width {width} idle should show full tip:\n{status}"
        );
        assert!(
            status.contains("[commands]") && status.contains("[Alt+C comment]")
                || status.contains("[Option+C comment]"),
            "width {width} must preserve right chips:\n{status}"
        );
        assert!(
            !status.contains('…'),
            "status tip must never emit ellipsis stub at width {width}:\n{status}"
        );
        assert!(
            bottom_hairline.chars().all(|ch| ch == '─'),
            "composer bottom hairline must stay clean ────:\n{bottom_hairline}"
        );
    }

    // 100 cols active (`Merry Thinking… · 9s` + `[commands] [Alt+C comment] [stop]`):
    // must show exact-fit full or short without ellipsis and keep all 3 chips intact.
    let now = Instant::now();
    state.set_run_state_at(AgentRunState::RunningModel, now - Duration::from_secs(9));
    state.push_timeline_item(TimelineItem::Thinking {
        text: "analyzing".to_owned(),
        started_at: tokio::time::Instant::now(),
        elapsed: None,
        expanded: false,
    });
    let buf_100 = render_to_buffer(&state, 100, 24);
    let status_100 = row_text(&buf_100, 23);
    assert!(
        status_100.contains("[commands]") && status_100.contains("[stop]"),
        "100-col active must preserve chips:\n{status_100}"
    );
    assert!(
        status_100.contains(&format!("✦ Tip: {short_plain}"))
            || status_100.contains(&format!("✦ Tip: {full_plain}")),
        "100-col active should fit short or full tip cleanly:\n{status_100}"
    );

    // 80 cols active & 60 cols active/idle: auto-hide cleanly, zero chip eviction, no hit rect.
    for width in [80u16, 60u16] {
        let buf = render_to_buffer(&state, width, 24);
        let status = row_text(&buf, 23);
        let rects = cockpit_rects(Size::new(width, 24), &state);
        assert!(
            !status.contains("✦ Tip:"),
            "width {width} active must auto-hide status tip:\n{status}"
        );
        assert!(
            status_tip_rect(&state, rects.status).is_none(),
            "width {width} active must have no clickable tip rect"
        );
        assert!(
            status.contains("[commands]") && status.contains("[stop]"),
            "width {width} active must keep chips intact:\n{status}"
        );
    }

    // 60 cols idle: also auto-hides cleanly.
    state.set_run_state_at(AgentRunState::WaitingForInput, now);
    let buf_60_idle = render_to_buffer(&state, 60, 24);
    let status_60_idle = row_text(&buf_60_idle, 23);
    assert!(
        !status_60_idle.contains("✦ Tip:"),
        "60-col idle must auto-hide:\n{status_60_idle}"
    );
}

#[test]
fn status_tip_uses_style2_semantic_tokens_across_themes() {
    for (preset, transparent) in [
        (ThemePreset::Sakura, false),
        (ThemePreset::PaperLight, false),
        (ThemePreset::Terminal, false),
        (ThemePreset::Sakura, true),
    ] {
        let theme = TuiTheme::from_config(&TuiThemeToml {
            preset: Some(preset),
            transparent: Some(transparent),
            ..TuiThemeToml::default()
        })
        .expect("theme");
        let mut state = TuiState::new(
            PathBuf::from("/repo"),
            "claude-sonnet-4".to_owned(),
            Keymap::default(),
            theme,
        )
        .with_animations(false)
        .with_tip_seed(3);
        state.push_timeline_item(TimelineItem::User {
            text: "hi".to_owned(),
        });
        assert!(state.cycle_tip_now());

        let buf = render_to_buffer(&state, 120, 24);
        let spark_x = find_in_row(&buf, 23, "✦ Tip:").expect("rendered status tip");
        let spark_cell = &buf[(spark_x, 23)];
        assert_eq!(
            spark_cell.style().fg,
            state.theme().color(SemanticColor::ToolKeyword)
        );
        assert!(!spark_cell.style().add_modifier.contains(Modifier::BOLD));

        let tip_word_cell = &buf[(spark_x + 2, 23)]; // 'T' of "Tip:"
        assert_eq!(
            tip_word_cell.style().fg,
            state.theme().color(SemanticColor::Muted)
        );
        assert!(!tip_word_cell.style().add_modifier.contains(Modifier::DIM));

        if transparent || preset == ThemePreset::Terminal {
            assert!(
                spark_cell.style().bg.is_none_or(|c| c == Color::Reset),
                "transparent/Terminal should leave status bg unset/Reset, got {:?}",
                spark_cell.style().bg
            );
        } else {
            assert_eq!(
                spark_cell.style().bg,
                state.theme().bg_color(SemanticColor::StatusBackground)
            );
        }
    }
}

#[test]
fn welcome_shows_editorial_tip_with_zero_status_bar_duplicate_and_hides_when_disabled() {
    let mut state = state_with_seed(9);
    let buf = render_to_buffer(&state, 100, 24);
    let rendered = render_to_text(&state, 100, 24);
    let status = row_text(&buf, 23);

    assert!(
        rendered.contains("✦ Tip  "),
        "welcome tip missing:\n{rendered}"
    );
    assert!(
        rendered.contains("/tips"),
        "welcome /tips cue missing:\n{rendered}"
    );
    assert!(
        !status.contains("✦ Tip:"),
        "empty session must not duplicate tip in status bar:\n{status}"
    );

    // Compact height (10 rows -> body height 4): hides welcome tip cleanly without breaking bow/info.
    let short_rendered = render_to_text(&state, 100, 10);
    assert!(!short_rendered.contains("✦ Tip"));

    // Disabling tips hides welcome tip immediately.
    state = state.with_show_tips(false);
    let disabled = render_to_text(&state, 100, 24);
    assert!(!disabled.contains("✦ Tip"));
}

#[test]
fn hard_suppression_hides_status_tip_during_typing_overlays_and_retries() {
    let mut state = active_state_with_tip(5);
    assert!(
        row_text(&render_to_buffer(&state, 120, 24), 23).contains("✦ Tip:"),
        "baseline idle state should render tip"
    );

    // Non-empty composer suppresses tip.
    state.insert_input_str("hello");
    assert!(!row_text(&render_to_buffer(&state, 120, 24), 23).contains("✦ Tip:"));
    state.clear_input();
    assert!(row_text(&render_to_buffer(&state, 120, 24), 23).contains("✦ Tip:"));

    // Overlay suppresses tip.
    state.open_command_palette();
    assert!(!row_text(&render_to_buffer(&state, 120, 24), 23).contains("✦ Tip:"));
    state.close_overlay();

    // Model retry suppresses tip.
    state.set_run_state(AgentRunState::RunningModel);
    state.set_model_retry_scheduled(1, 2, 4, 5_000, "rate_limited".to_owned());
    assert!(!row_text(&render_to_buffer(&state, 120, 24), 23).contains("✦ Tip:"));
    state.clear_model_retry();

    // Quit arm suppresses tip.
    state.set_run_state(AgentRunState::WaitingForInput);
    state.arm_or_confirm_quit_preserving_input();
    assert!(!row_text(&render_to_buffer(&state, 120, 24), 23).contains("✦ Tip:"));
}

#[test]
fn slash_tips_commands_settings_toggle_and_click_to_cycle_work_end_to_end() {
    let mut state = state_with_seed(19);
    state.set_completion_skills(vec![
        SkillMetadata::new(
            "demo-skill",
            "Demo skill",
            PathBuf::from("skills/demo/SKILL.md"),
            PathBuf::from("/skills"),
        )
        .unwrap(),
    ]);

    // 1. `/tips next` on empty Welcome cycles the welcome tip without polluting timeline
    //    and leaves status_tip_rect empty.
    let size = Size::new(120, 24);
    assert!(
        status_tip_rect(&state, cockpit_rects(size, &state).status).is_none(),
        "empty welcome session must have no clickable status tip rect"
    );
    let initial_welcome = state.welcome_tip_resolved().expect("initial welcome").id;
    state.insert_input_str("/tips next");
    assert_eq!(slash_input_effect(&mut state), Some(ControllerEffect::None));
    assert!(
        state.timeline().is_empty(),
        "/tips next on welcome must keep welcome banner empty"
    );
    let next_welcome = state.welcome_tip_resolved().expect("next welcome").id;
    assert_ne!(initial_welcome, next_welcome);

    // 2. `/tips` pushes a categorized LocalCommand card with live bindings & skills entry.
    assert_eq!(
        run_palette_command(PaletteCommand::ShowTips, &mut state),
        ControllerEffect::None
    );
    let Some(TimelineItem::LocalCommand { title, body }) = state.timeline().last() else {
        panic!("expected LocalCommand card for /tips");
    };
    assert_eq!(title, "Tips");
    assert!(body.contains("**Navigation**") && body.contains("/skills"));

    // 3. `/tips next` on non-empty timeline puts a tip in the status bar, and clicking it cycles!
    //    Verify exact hit-rect boundaries against the rendered buffer.
    state.insert_input_str("/tips next");
    assert_eq!(slash_input_effect(&mut state), Some(ControllerEffect::None));
    let resolved_before = state.active_status_tip_resolved().expect("status tip");
    let before_click = resolved_before.id;
    let buf = render_to_buffer(&state, size.width, size.height);
    let rects = cockpit_rects(size, &state);
    let tip_rect = status_tip_rect(&state, rects.status).expect("clickable tip rect");
    let spark_x = find_in_row(&buf, 23, "✦ Tip:").expect("rendered status tip");
    let expected_w = u16::try_from(7 + resolved_before.full.display_width).expect("width fits u16");
    assert_eq!(tip_rect.x, spark_x);
    assert_eq!(tip_rect.right(), spark_x + expected_w);
    assert_ne!(
        pointer_target(&state, size, Position::new(tip_rect.x - 1, tip_rect.y)),
        PointerTarget::StatusTip
    );
    assert_ne!(
        pointer_target(&state, size, Position::new(tip_rect.right(), tip_rect.y)),
        PointerTarget::StatusTip
    );
    let click_pos = Position::new(tip_rect.x + 2, tip_rect.y);
    assert_eq!(
        pointer_target(&state, size, click_pos),
        PointerTarget::StatusTip
    );
    assert_eq!(
        handle_mouse_input(MouseInput::Down(click_pos), size, &mut state),
        ControllerEffect::None
    );
    let after_click = state.active_status_tip_resolved().expect("cycled tip").id;
    assert_ne!(before_click, after_click);

    // Non-empty composer suppresses status tip and removes its hit rect.
    state.insert_input_str("typing");
    assert!(status_tip_rect(&state, rects.status).is_none());
    state.clear_input();

    // 4. `/tips off` persists show_tips = Some(false), hides tip, and `/tips next` guides user to `/tips on`.
    state.insert_input_str("/tips off");
    match slash_input_effect(&mut state) {
        Some(ControllerEffect::PersistPreferences(prefs)) => {
            assert_eq!(prefs.show_tips, Some(false));
        }
        other => panic!("expected PersistPreferences(false), got {other:?}"),
    }
    assert!(!state.show_tips());
    assert!(status_tip_rect(&state, rects.status).is_none());

    state.insert_input_str("/tips next");
    assert_eq!(slash_input_effect(&mut state), Some(ControllerEffect::None));
    assert!(matches!(
        state.timeline().last(),
        Some(TimelineItem::Muted { detail, .. }) if detail.contains("/tips on")
    ));

    // 5. `/tips on` re-enables and persists show_tips = Some(true).
    state.insert_input_str("/tips on");
    match slash_input_effect(&mut state) {
        Some(ControllerEffect::PersistPreferences(prefs)) => {
            assert_eq!(prefs.show_tips, Some(true));
        }
        other => panic!("expected PersistPreferences(true), got {other:?}"),
    }
    assert!(state.show_tips());

    // 6. Settings -> Interaction -> Tips toggles live and persists.
    state.open_settings_category(SettingsCategory::Interaction);
    if let Some(crate::tui::overlay::Overlay::Settings(settings)) = state.overlay_mut() {
        settings.select_item(SettingItem::ShowTips);
    }
    assert_eq!(state.setting_value(SettingItem::ShowTips), "On");
    match handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    ) {
        ControllerEffect::PersistPreferences(prefs) => {
            assert_eq!(prefs.show_tips, Some(false));
        }
        other => panic!("expected Settings toggle to persist show_tips=false, got {other:?}"),
    }
    assert!(!state.show_tips());
    assert_eq!(state.setting_value(SettingItem::ShowTips), "Off");

    // Verify slash parser accepts `/tips` with and without args.
    assert!(matches!(
        match_slash_input("/tips next"),
        crate::tui::command::SlashCommandMatch::Known(spec, Some("next"))
            if spec.command == PaletteCommand::ShowTips
    ));

    // Verify high-context signal computes >= 65% properly.
    let usage_sample = ModelUsage::with_details(70_000, None, 1_000, None, 71_000);
    state.set_usage(SessionUsage {
        total: usage_sample,
        last: usage_sample,
        context: Some(UsageContextWindow {
            resolved_model_window_tokens: 100_000,
            effective_window_tokens: 100_000,
            source: ContextWindowSource::Fallback,
        }),
        compaction: None,
        subagent_total: None,
    });
    assert!(state.tip_context().high_context);
}

#[test]
fn compact_ipad_tier_renders_without_tip_prefix_and_keeps_exact_hit_rect() {
    let mut state = state_with_seed(13);
    state.push_timeline_item(TimelineItem::User {
        text: "run sleep 120".to_owned(),
    });
    state.sync_active_permission_grants(ActivePermissionGrants::new(
        vec![SessionPermissionGrant::new(
            SessionGrantId::from_u64(1),
            SessionPermissionGrantKind::Network,
        )],
        Vec::new(),
    ));
    let now = Instant::now();
    state.set_run_state_at(AgentRunState::RunningTool, now - Duration::from_secs(9));

    // Find the crowded active iPad width where middle_free == 30 (compact tier: 26..36, budget 24).
    let compact_w = (80..=120u16)
        .find(|&w| status_middle_free_at(&state, w, now) == 30)
        .expect("crowded active bar should hit compact tier middle_free == 30");
    let _ = render_to_buffer(&state, compact_w, 24);
    assert!(
        state.on_tip_active_tick_at(now),
        "long-wait tip should trigger in compact tier (budget 24)"
    );

    let resolved = state.active_status_tip_resolved().expect("compact tip");
    assert!(resolved.short.display_width <= 24);
    let buf = render_to_buffer(&state, compact_w, 24);
    let status = row_text(&buf, 23);
    let short_plain = resolved.short.plain_text();
    assert!(
        status.contains(&format!("  ✦ {short_plain}")) && !status.contains("✦ Tip:"),
        "compact tier must render `  ✦ <short>` without `Tip: `:\n{status}"
    );
    assert!(
        status.contains("[commands]")
            && status.contains("[perms: net]")
            && status.contains("[stop]"),
        "compact tier must preserve all right-side chips:\n{status}"
    );
    let size = Size::new(compact_w, 24);
    let rects = cockpit_rects(size, &state);
    let tip_rect = status_tip_rect(&state, rects.status).expect("compact hit rect");
    let spark_x = find_in_row(&buf, 23, "✦ ").expect("compact spark");
    let expected_w = u16::try_from(2 + resolved.short.display_width).expect("fits u16");
    assert_eq!(tip_rect.x, spark_x);
    assert_eq!(tip_rect.right(), spark_x + expected_w);
    let hit_text: String = (tip_rect.x..tip_rect.right())
        .map(|x| buf[(x, tip_rect.y)].symbol())
        .collect();
    assert_eq!(hit_text, format!("✦ {short_plain}"));
    assert_ne!(
        pointer_target(&state, size, Position::new(tip_rect.x - 1, tip_rect.y)),
        PointerTarget::StatusTip
    );
    assert_ne!(
        pointer_target(&state, size, Position::new(tip_rect.right(), tip_rect.y)),
        PointerTarget::StatusTip
    );

    // Clicking a compact-tier tip cycles to another tip that still fits and stays visible.
    let before = resolved.id;
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(tip_rect.x + 2, tip_rect.y)),
            size,
            &mut state,
        ),
        ControllerEffect::None
    );
    let after = state.active_status_tip_resolved().expect("cycled compact");
    assert_ne!(after.id, before);
    assert!(status_tip_rect(&state, rects.status).is_some());
}

#[test]
fn narrow_active_run_never_burns_cooldown_and_streaming_keeps_shown_tip_visible() {
    let mut state = state_with_seed(29);
    state.push_timeline_item(TimelineItem::User {
        text: "sleep 120".to_owned(),
    });
    state.sync_active_permission_grants(ActivePermissionGrants::new(
        vec![SessionPermissionGrant::new(
            SessionGrantId::from_u64(1),
            SessionPermissionGrantKind::Network,
        )],
        Vec::new(),
    ));
    let now = Instant::now();
    state.set_run_state_at(AgentRunState::RunningTool, now - Duration::from_secs(9));

    // Crowded active bar with middle_free == 24 (< 26): must NOT trigger and must NOT burn cooldown.
    let tight_w = (70..=115u16)
        .find(|&w| status_middle_free_at(&state, w, now) == 24)
        .expect("crowded bar width with middle_free == 24");
    let _ = render_to_buffer(&state, tight_w, 24);
    assert!(!state.on_tip_active_tick_at(now));
    assert!(state.active_status_tip_resolved().is_none());

    // Once the turn finishes and `[stop]` disappears on `Merry Ready`, space opens up
    // and the unburned post-turn tip triggers immediately on Turn 1!
    state.set_run_state_at(AgentRunState::WaitingForInput, now + Duration::from_secs(1));
    assert!(
        state.active_status_tip_resolved().is_some(),
        "post-turn tip must trigger on Ready when active wait could not fit"
    );
    let ready_status = row_text(&render_to_buffer(&state, tight_w, 24), 23);
    assert!(
        ready_status.contains("✦ "),
        "Ready status bar should render the tip:\n{ready_status}"
    );

    // Already-displayed wait tip stays visible after streaming AssistantMessageDelta arrives,
    // while a fresh active stream still prevents a NEW wait tip from popping up.
    let mut stream_state = state_with_seed(31);
    stream_state.push_timeline_item(TimelineItem::User {
        text: "stream".to_owned(),
    });
    let t0 = Instant::now();
    stream_state.set_run_state_at(AgentRunState::RunningModel, t0 - Duration::from_secs(9));
    let _ = render_to_buffer(&stream_state, 120, 24);
    assert!(stream_state.on_tip_active_tick_at(t0));
    stream_state.on_tip_assistant_delta_at(t0);
    assert!(stream_state.can_render_status_tip());
    let streaming_status = row_text(&render_to_buffer(&stream_state, 120, 24), 23);
    assert!(
        streaming_status.contains("✦ Tip:"),
        "already-shown wait tip must stay visible during streaming:\n{streaming_status}"
    );
}
