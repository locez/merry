use super::*;
use crate::config::{ConfiguredProviderKind, TuiKeymapToml, TuiThemeToml, provider_tier_spec};
use crate::tui::{
    click_target::{PointerTarget, pointer_target},
    command::{PaletteCommand, SlashCommandMatch, match_slash_input},
    command_controller::{run_palette_command, slash_input_effect},
    controller::{ControllerEffect, handle_key_event, handle_mouse_input},
    overlay::{Overlay, SettingItem},
    preferences::{ProviderDefaults, TuiPreferences, TuiSettingsDefaults},
    render::{
        cockpit_rects, prepare_viewport, render_to_buffer, render_to_text, status_middle_free_at,
        status_tip_rect,
    },
    settings_overlay::SettingsCategory,
    state::TimelineItem,
    text_interaction::MouseInput,
    theme::{ThemePreset, TuiTheme},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{AgentRunState, SkillMetadata};
use merry::permissions::{
    ActivePermissionGrants, SessionGrantId, SessionPermissionGrant, SessionPermissionGrantKind,
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Size},
    style::Color,
};
use std::collections::{BTreeMap, BTreeSet};

fn seeded(seed: u64, preset: ThemePreset, transparent: bool) -> TuiState {
    let cfg = TuiThemeToml {
        preset: Some(preset),
        transparent: Some(transparent),
        ..Default::default()
    };
    let th = TuiTheme::from_config(&cfg).unwrap();
    let mut st = TuiState::new("/h/merry".into(), "m".into(), Keymap::default(), th)
        .with_home_dir(Some("/h".into()))
        .with_animations(false);
    st.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults {
            sandbox: crate::coding::SandboxMode::Workspace,
            permission_mode: crate::coding::PermissionMode::Auto,
            ..TuiSettingsDefaults::default()
        },
    );
    *st.tips_mut() = TipSessionState::new_seeded(seed);
    st.ensure_welcome_tip();
    st
}

fn row(b: &Buffer, y: u16) -> String {
    (b.area.x..b.area.right())
        .map(|x| b[(x, y)].symbol())
        .collect()
}
fn srow(st: &TuiState, w: u16) -> String {
    row(&render_to_buffer(st, w, 24), 23)
}
fn plain(s: &str) -> String {
    split_tip_tokens(s).map(|(p, _)| p).collect()
}
fn push_user(st: &mut TuiState, text: &str) {
    st.push_timeline_item(TimelineItem::User { text: text.into() });
}
fn grant_net(st: &mut TuiState) {
    let id = SessionGrantId::from_u64(1);
    let g = SessionPermissionGrant::new(id, SessionPermissionGrantKind::Network);
    st.sync_active_permission_grants(ActivePermissionGrants::new(vec![g], Vec::new()));
}

#[test]
fn catalog_budgets_keymap_shuffle_and_hydration() {
    let (km, el0) = (Keymap::default(), TipEligibility::default());
    let all = TipEligibility {
        has_skills: true,
        has_service_tier: true,
        has_multiple_providers: true,
    };
    let count = |k: &Keymap, e| {
        TIP_CATALOG
            .iter()
            .filter(|t| resolve_tip(t, k, e).is_some())
            .count()
    };
    let mut seen = BTreeSet::new();
    for e in TIP_CATALOG {
        assert!(seen.insert(e.full) && e.full.matches('`').count() % 2 == 0);
        assert_eq!(e.short.matches('`').count() % 2, 0);
        let (full, short) = resolve_tip(e, &km, all).unwrap();
        let alt = matches!(e.gate, TipGate::Key(a) if !cfg!(target_os = "macos")
            && km.binding_label_for(a).is_some_and(|l| l.starts_with("Alt+")));
        let d = usize::from(alt) * 3; // macOS Option+ is +3 cols wider than Alt+.
        let fw = tip_display_width(&full) + usize::from(e.full.contains("{key}")) * d;
        let sw = tip_display_width(&short) + usize::from(e.short.contains("{key}")) * d;
        assert!(fw <= 48 && sw <= 25, "over ({fw}/{sw}): {full} | {short}");
    }

    let rb = Keymap::from_config(&TuiKeymapToml {
        open_command_details: Some("ctrl+k".into()),
        insert_newline: Some("ctrl+r".into()),
        ..Default::default()
    })
    .unwrap();
    let by = |q: &str| TIP_CATALOG.iter().find(|e| e.full.contains(q)).unwrap();
    let cmd_out = resolve_tip(by("command output"), &rb, el0).unwrap().0;
    assert!(cmd_out.contains("Ctrl+K") && resolve_tip(by("prompt history"), &rb, el0).is_none());

    let n = count(&km, el0);
    let mut deck = TipSessionState::new_seeded(42);
    let c1: Vec<_> = (0..n)
        .map(|_| deck.draw_next(&km, el0, None).unwrap())
        .collect();
    assert_eq!(c1.iter().copied().collect::<BTreeSet<_>>().len(), n);
    assert_ne!(deck.draw_next(&km, el0, None).unwrap(), *c1.last().unwrap());

    // Startup hydration unlocks skills, service-tier, and multi-provider tips in cycle 1.
    let mut st = seeded(17, ThemePreset::Sakura, false);
    let sk = SkillMetadata::new("d", "D", "s/d/SKILL.md".into(), "/s".into()).unwrap();
    st.set_completion_skills(vec![sk]);
    let prov = ProviderDefaults {
        kind: Some(ConfiguredProviderKind::Anthropic),
        tier_spec: Some(provider_tier_spec(ConfiguredProviderKind::Anthropic, None)),
        ..Default::default()
    };
    let defs = TuiSettingsDefaults {
        provider_aliases: vec!["a".into(), "b".into()],
        provider: Some("a".into()),
        providers: BTreeMap::from([("a".into(), prov)]),
        ..Default::default()
    };
    st.configure_preferences(TuiPreferences::default(), defs);
    let total = count(st.keymap(), st.tip_eligibility());
    let mut cyc = BTreeSet::from([st.tip_resolved(false).unwrap().0]);
    push_user(&mut st, "go");
    for _ in 1..total {
        assert!(st.cycle_tip_now(Instant::now()));
        cyc.insert(st.tip_resolved(true).unwrap().0);
    }
    assert_eq!(cyc.len(), total);
    for needle in ["/skills", "/tier", "filter by provider", "toggle all dirs"] {
        assert!(cyc.iter().any(|s| s.contains(needle)), "missing {needle}");
    }
}

#[test]
fn scheduler_cadence_streaming_negative_outcomes_and_narrow_cooldown_guard() {
    let (t0, s) = (Instant::now(), Duration::from_secs);
    let mut st = seeded(7, ThemePreset::Sakura, false);
    push_user(&mut st, "go");
    st.set_run_state_at(AgentRunState::RunningModel, t0);

    // < 6s wait & < 3s stream delta skip; >= 6s quiet triggers; streaming keeps shown tip.
    assert!(!st.on_tip_active_tick(t0 + s(5)));
    st.append_assistant_delta(None, "tok");
    st.tips_mut().last_assistant_delta_at = Some(t0 + s(5));
    assert!(!st.on_tip_active_tick(t0 + s(7)));
    let tw = t0 + s(9);
    assert!(st.on_tip_active_tick(tw));
    let shown = st.tip_resolved(true).unwrap().0;
    st.tips_mut().last_assistant_delta_at = Some(tw);
    assert!(srow(&st, 120).contains("✦ Tip:"));

    // Settling keeps wait tip; submit clears; 5-min cooldown blocks Turn 1; failure never counts.
    st.set_run_state_at(AgentRunState::WaitingForInput, tw + s(2));
    assert_eq!(st.tip_resolved(true).unwrap().0, shown);
    st.on_tip_user_submit();
    assert!(st.tip_resolved(true).is_none());
    st.set_run_state_at(AgentRunState::RunningModel, tw + s(30));
    st.set_run_state_at(AgentRunState::WaitingForInput, tw + s(35));
    assert!(st.tip_resolved(true).is_none());

    let after = tw + TIP_COOLDOWN + s(1);
    st.set_run_state_at(AgentRunState::RunningModel, after);
    st.record_run_failed("provider_error", "boom");
    st.acknowledge_turn_outcome();
    st.set_run_state_at(AgentRunState::WaitingForInput, after + s(1));
    assert!(st.tip_resolved(true).is_none());
    st.set_run_state_at(AgentRunState::RunningModel, after + s(2));
    st.set_run_state_at(AgentRunState::WaitingForInput, after + s(3));
    assert!(st.tip_resolved(true).is_some());

    // Handoff cancel clears wait tip; crowded bar (< 26) never burns cooldown -> Ready fires Turn 1.
    let mut hf = seeded(23, ThemePreset::Sakura, false);
    push_user(&mut hf, "hf");
    let _ = hf.begin_handoff_distillation();
    assert!(hf.on_tip_active_tick(Instant::now() + LONG_WAIT_THRESHOLD + s(1)));
    let _ = hf.cancel_handoff_distillation();
    assert!(hf.tip_resolved(true).is_none());

    let mut tight = seeded(29, ThemePreset::Sakura, false);
    push_user(&mut tight, "sleep");
    grant_net(&mut tight);
    let now = Instant::now();
    tight.set_run_state_at(AgentRunState::RunningTool, now - s(9));
    let w = (60..=115u16)
        .find(|&w| status_middle_free_at(&tight, w, now) == 24)
        .unwrap();
    prepare_viewport(&mut tight, Size::new(w, 24));
    assert!(!tight.on_tip_active_tick(now));
    tight.set_run_state_at(AgentRunState::WaitingForInput, now + s(1));
    assert!(tight.tip_resolved(true).is_some() && srow(&tight, w).contains("✦ "));
}

#[test]
fn status_bar_tiers_themes_exact_hit_rects_and_auto_hide() {
    let now = Instant::now();
    let tip_r = |s: &TuiState, w| status_tip_rect(s, cockpit_rects(Size::new(w, 24), s).status);
    let tap = |s: &mut TuiState, w, x, y| {
        let p = Position::new(x, y);
        handle_mouse_input(MouseInput::Down(p), Size::new(w, 24), s)
    };
    let mut st = seeded(11, ThemePreset::Sakura, false);
    push_user(&mut st, "go");
    assert!(st.cycle_tip_now(now));
    let (full, _) = st.tip_resolved(true).unwrap();

    // 120 idle: full copy, clean hairline, [commands], tokens, exact hit-rect & click-to-cycle.
    let buf = render_to_buffer(&st, 120, 24);
    let line = row(&buf, 23);
    assert!(line.contains(&format!("✦ Tip: {}", plain(&full))) && line.contains("[commands]"));
    assert!(!line.contains("comment]") && !line.contains('…'));
    assert!(row(&buf, 22).chars().all(|c| c == '─'));
    let r = tip_r(&st, 120).unwrap();
    let sx = line[..line.find("✦ Tip:").unwrap()].width() as u16;
    assert_eq!(
        (r.x, r.right()),
        (sx, sx + 7 + tip_display_width(&full) as u16)
    );
    let (c0, c2) = (buf[(sx, 23)].style(), buf[(sx + 2, 23)].style());
    assert_eq!(c0.fg, st.theme().color(SemanticColor::ToolKeyword));
    assert_eq!(c2.fg, st.theme().color(SemanticColor::Muted));
    assert_eq!(c0.bg, st.theme().bg_color(SemanticColor::StatusBackground));
    assert!(!c0.add_modifier.contains(Modifier::BOLD) && !c2.add_modifier.contains(Modifier::DIM));
    let sz = Size::new(120, 24);
    assert!(pointer_target(&st, sz, Position::new(r.x - 1, r.y)) != PointerTarget::StatusTip);
    assert!(pointer_target(&st, sz, Position::new(r.right(), r.y)) != PointerTarget::StatusTip);
    assert_eq!(tap(&mut st, 120, r.x + 2, r.y), ControllerEffect::None);
    assert_ne!(st.tip_resolved(true).unwrap().0, full);

    // 96 active fits tip with [commands] + [stop]; 60 active auto-hides cleanly.
    st.set_run_state_at(AgentRunState::RunningModel, now - Duration::from_secs(9));
    let (af, as_) = st.tip_resolved(true).unwrap();
    let s96 = srow(&st, 96);
    assert!(s96.contains("[commands]") && s96.contains("[stop]"));
    let has_full = s96.contains(&format!("✦ Tip: {}", plain(&af)));
    assert!(has_full || s96.contains(&format!("✦ Tip: {}", plain(&as_))));
    assert!(!srow(&st, 60).contains("✦ ") && tip_r(&st, 60).is_none());

    // Compact iPad tier (middle_free == 30): omits `Tip: `, preserves chips, exact hit-rect & click.
    let mut cmp = seeded(13, ThemePreset::Sakura, false);
    push_user(&mut cmp, "run");
    grant_net(&mut cmp);
    cmp.set_run_state_at(AgentRunState::RunningTool, now - Duration::from_secs(9));
    let cw = (60..=120u16)
        .find(|&w| status_middle_free_at(&cmp, w, now) == 30)
        .unwrap();
    prepare_viewport(&mut cmp, Size::new(cw, 24));
    assert!(cmp.on_tip_active_tick(now));
    let (_, cshort) = cmp.tip_resolved(true).unwrap();
    let cbuf = render_to_buffer(&cmp, cw, 24);
    let cs = row(&cbuf, 23);
    let exp = format!("✦ {}", plain(&cshort));
    assert!(cs.contains(&format!("  {exp}")) && !cs.contains("✦ Tip:"));
    assert!(cs.contains("[commands]") && cs.contains("[perms: net]") && cs.contains("[stop]"));
    let cr = tip_r(&cmp, cw).unwrap();
    let hit: String = (cr.x..cr.right())
        .map(|x| cbuf[(x, cr.y)].symbol())
        .collect();
    assert_eq!(hit, exp);
    assert_eq!(tap(&mut cmp, cw, cr.x + 2, cr.y), ControllerEffect::None);
    assert!(tip_r(&cmp, cw).is_some());

    // Terminal & transparent themes leave status background unset/Reset.
    for (p, tr) in [(ThemePreset::Terminal, false), (ThemePreset::Sakura, true)] {
        let mut s = seeded(3, p, tr);
        push_user(&mut s, "hi");
        assert!(s.cycle_tip_now(now));
        let b = render_to_buffer(&s, 120, 24);
        let l = row(&b, 23);
        let x = l[..l.find("✦ Tip:").unwrap()].width() as u16;
        assert!(b[(x, 23)].style().bg.is_none_or(|c| c == Color::Reset));
    }
}

#[test]
fn welcome_suppression_slash_tips_and_settings_toggle() {
    let mut st = seeded(19, ThemePreset::Sakura, false);
    let sk = SkillMetadata::new("d", "D", "s/d/SKILL.md".into(), "/s".into()).unwrap();
    st.set_completion_skills(vec![sk]);
    let w = render_to_text(&st, 100, 24);
    assert!(w.contains("✦ Tip  ") && w.contains("/tips") && !srow(&st, 100).contains("✦ Tip:"));
    assert!(status_tip_rect(&st, cockpit_rects(Size::new(100, 24), &st).status).is_none());
    assert!(!render_to_text(&st, 100, 10).contains("✦ Tip"));
    assert!(!render_to_text(&st.clone().with_show_tips(false), 100, 24).contains("✦ Tip"));

    let run = |s: &mut TuiState, cmd: &str| {
        s.insert_input_str(cmd);
        slash_input_effect(s)
    };
    let w0 = st.tip_resolved(false).unwrap().0;
    assert_eq!(run(&mut st, "/tips next"), Some(ControllerEffect::None));
    assert!(st.timeline().is_empty() && st.tip_resolved(false).unwrap().0 != w0);
    let eff = run_palette_command(PaletteCommand::ShowTips, &mut st);
    assert_eq!(eff, ControllerEffect::None);
    let Some(TimelineItem::LocalCommand { title, body }) = st.timeline().last() else {
        panic!("expected Tips LocalCommand");
    };
    assert!(title == "Tips" && body.contains("**Navigation**") && body.contains("/skills"));

    let shown = |s: &TuiState| srow(s, 120).contains("✦ Tip:");
    assert!(st.cycle_tip_now(Instant::now()) && shown(&st));
    st.insert_input_str("x");
    assert!(!shown(&st));
    st.clear_input();
    st.open_command_palette();
    assert!(!shown(&st));
    st.close_overlay();
    st.set_run_state(AgentRunState::RunningModel);
    st.set_model_retry_scheduled(1, 2, 4, 5_000, "rate_limited".into());
    assert!(!shown(&st));
    st.clear_model_retry();
    st.set_run_state(AgentRunState::WaitingForInput);
    st.arm_or_confirm_quit_preserving_input();
    assert!(!shown(&st));

    let pref = |e, want| matches!(e, Some(ControllerEffect::PersistPreferences(p)) if p.show_tips == Some(want));
    assert!(pref(run(&mut st, "/tips off"), false));
    assert_eq!(run(&mut st, "/tips next"), Some(ControllerEffect::None));
    let off_note = matches!(st.timeline().last(), Some(TimelineItem::Muted { detail, .. }) if detail.contains("/tips on"));
    assert!(off_note && pref(run(&mut st, "/tips on"), true));
    let parsed = matches!(match_slash_input("/tips next"), SlashCommandMatch::Known(s, Some("next")) if s.command == PaletteCommand::ShowTips);
    assert!(parsed);

    st.open_settings_category(SettingsCategory::Interaction);
    if let Some(Overlay::Settings(s)) = st.overlay_mut() {
        s.select_item(SettingItem::ShowTips);
    }
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(st.setting_value(SettingItem::ShowTips), "On");
    assert!(pref(Some(handle_key_event(enter, &mut st)), false));
    assert!(!st.show_tips() && st.setting_value(SettingItem::ShowTips) == "Off");
}
