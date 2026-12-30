use super::{
    model::{
        SessionOriginFilter, SessionPickerCommand as Cmd, SessionPickerEntry, SessionPickerNotice,
        SessionPickerPointer as P, SessionPickerScope,
    },
    render::{
        render_session_picker, session_picker_is_detail_pane, session_picker_pointer,
        session_picker_viewport_metrics,
    },
    state::{PickerMode, SessionPickerOverlay},
    time::{TimeBucket, relative_time_label, time_bucket},
};
use crate::tui::theme::TuiTheme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::{
    SessionPreview, SessionPreviewMessage, SessionPreviewRole, coding::CodingSessionResumeFailure,
    events::SessionId,
};
use merry_app::session_list::TuiSessionMetadata;
use ratatui::{
    Terminal,
    backend::TestBackend,
    layout::{Position, Rect},
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const NOW_MS: u128 = 1_796_386_500_000; // 2026-12-04 12:15:00 UTC
const HOUR_MS: u128 = 3_600_000;
const DAY_MS: u128 = 86_400_000;

fn k(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn alt(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT)
}

fn entry(id: &str, dir: &str, topic: &str, ts: u128) -> SessionPickerEntry {
    let mut m = TuiSessionMetadata::new(SessionId::new(id).unwrap(), PathBuf::from(dir), ts);
    m.topic = Some(topic.into());
    m.model = Some("gpt-5.4".into());
    m.reasoning_effort = Some("high".into());
    SessionPickerEntry {
        metadata: m,
        in_use: false,
    }
}

fn render_text(picker: &SessionPickerOverlay, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| render_session_picker(f, f.area(), picker, &TuiTheme::default(), "🎀 ", NOW_MS))
        .unwrap();
    let buf = term.backend().buffer();
    (0..h)
        .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn find_ptr(area: Rect, picker: &SessionPickerOverlay, target: &P) -> Option<Position> {
    (0..area.height).find_map(|y| {
        (0..area.width).find_map(|x| {
            let p = Position::new(x, y);
            (session_picker_pointer(area, picker, p, NOW_MS).as_ref() == Some(target)).then_some(p)
        })
    })
}

fn sample_preview(turns: usize, msgs: &[(SessionPreviewRole, &str)]) -> SessionPreview {
    SessionPreview {
        turn_count: turns,
        messages: msgs
            .iter()
            .map(|(role, text)| SessionPreviewMessage {
                role: *role,
                excerpt: (*text).into(),
            })
            .collect(),
        compatible: true,
    }
}

#[test]
fn time_buckets_and_relative_labels_are_deterministic() {
    let cases = [
        (NOW_MS - 120_000, TimeBucket::Today, "2m ago"),
        (NOW_MS - 2 * HOUR_MS, TimeBucket::Today, "2h ago"),
        (NOW_MS - DAY_MS, TimeBucket::Yesterday, "12:15"),
        (NOW_MS - 4 * DAY_MS, TimeBucket::Earlier, "Nov 30"),
    ];
    for (ts, bucket, label) in cases {
        assert_eq!(
            (time_bucket(ts, NOW_MS), relative_time_label(ts, NOW_MS)),
            (bucket, label.into())
        );
    }
}

#[test]
fn search_filters_scope_origin_and_double_click_work_end_to_end() {
    let a = entry("ses-alpha", "/repo", "Alpha refactor", NOW_MS - 60_000);
    let mut b = entry("ses-beta", "/other", "Beta bugfix", NOW_MS - 30_000);
    b.metadata.headless = true;
    let mut p = SessionPickerOverlay::new("/repo".into(), vec![b.clone(), a.clone()], None, true);
    assert_eq!(
        (p.scope, p.visible_sessions().len()),
        (SessionPickerScope::CurrentWorkspace, 1)
    );

    p.handle_key(k(KeyCode::Tab));
    assert_eq!(
        (p.scope, p.visible_sessions().len()),
        (SessionPickerScope::AllWorkspaces, 2)
    );
    p.handle_key(k(KeyCode::BackTab));
    assert_eq!(
        (
            p.origin,
            p.visible_sessions()[0].entry.metadata.session_id.as_str()
        ),
        (SessionOriginFilter::Tui, "ses-alpha")
    );
    p.handle_key(k(KeyCode::BackTab));
    assert_eq!(
        (
            p.origin,
            p.visible_sessions()[0].entry.metadata.session_id.as_str()
        ),
        (SessionOriginFilter::Headless, "ses-beta")
    );
    p.handle_key(k(KeyCode::BackTab));
    assert_eq!(p.handle_key(alt('n')), Cmd::NewSession);

    // Hybrid FTS match + Esc clears query before closing.
    assert_eq!(
        p.handle_key(k(KeyCode::Char('z'))),
        Cmd::SearchFts { query: "z".into() }
    );
    assert!(p.visible_sessions().is_empty());
    p.apply_fts_results("z".into(), vec![a.metadata.session_id.clone()]);
    assert!(p.visible_sessions()[0].matched_in_messages);
    assert_eq!(p.handle_key(k(KeyCode::Esc)), Cmd::None);
    assert_eq!((p.query(), p.visible_sessions().len()), ("", 2));
    assert_eq!(p.handle_key(k(KeyCode::Esc)), Cmd::Close);

    // Single click selects + loads preview on uncached entry; double click within window resumes.
    let area = Rect::new(0, 0, 110, 26);
    let mut p2 = SessionPickerOverlay::new("/repo".into(), vec![a.clone(), b.clone()], None, false);
    p2.scope = SessionPickerScope::AllWorkspaces;
    let (ta, tb) = (
        P::SelectRow(a.metadata.session_id.clone()),
        P::SelectRow(b.metadata.session_id.clone()),
    );
    assert!(find_ptr(area, &p2, &ta).is_some());
    let t0 = Instant::now();
    assert_eq!(
        p2.handle_pointer(tb, t0),
        Cmd::LoadPreview(b.metadata.session_id.clone())
    );
    assert_eq!(
        p2.handle_pointer(ta.clone(), t0 + Duration::from_millis(50)),
        Cmd::LoadPreview(a.metadata.session_id.clone())
    );
    assert_eq!(
        p2.handle_pointer(ta, t0 + Duration::from_millis(120)),
        Cmd::Resume(a.metadata)
    );
}

#[test]
fn rename_delete_notice_and_cross_workspace_guards_enforce_safety() {
    let cur = entry("ses-cur", "/repo", "Active", NOW_MS - 60_000);
    let mut locked = entry("ses-lock", "/repo", "Locked", NOW_MS - 120_000);
    locked.in_use = true;
    let idle = entry("ses-idle", "/repo", "Idle", NOW_MS - 180_000);
    let remote = entry("ses-rem", "/repo-b", "Remote", NOW_MS - 240_000);
    let mut p = SessionPickerOverlay::new(
        "/repo".into(),
        vec![cur.clone(), locked, idle.clone(), remote.clone()],
        Some(cur.metadata.session_id.clone()),
        false,
    );

    assert_eq!(p.handle_key(k(KeyCode::Enter)), Cmd::Close);
    p.handle_key(k(KeyCode::Delete));
    assert!(p.feedback.as_ref().is_some_and(|f| f.is_error));

    p.handle_key(k(KeyCode::F(2)));
    p.handle_key(k(KeyCode::Char('!')));
    assert_eq!(
        p.handle_key(k(KeyCode::Enter)),
        Cmd::Rename {
            session_id: cur.metadata.session_id,
            topic: Some("Active!".into())
        }
    );

    p.handle_key(k(KeyCode::Down));
    p.handle_key(k(KeyCode::Delete));
    assert!(
        p.feedback
            .as_ref()
            .is_some_and(|f| f.is_error && f.message.contains("another Merry window"))
    );

    p.handle_key(k(KeyCode::Down));
    p.handle_key(k(KeyCode::Delete));
    assert!(matches!(
        p.mode,
        PickerMode::ConfirmDelete {
            confirm_focused: false,
            ..
        }
    ));
    assert_eq!(p.handle_key(k(KeyCode::Enter)), Cmd::None);
    p.handle_key(k(KeyCode::Delete));
    p.handle_key(k(KeyCode::Tab));
    assert_eq!(
        p.handle_key(k(KeyCode::Enter)),
        Cmd::Delete(idle.metadata.session_id)
    );

    p.handle_key(k(KeyCode::Tab));
    p.selected_id = Some(remote.metadata.session_id.clone());
    assert_eq!(p.handle_key(k(KeyCode::Enter)), Cmd::None);
    assert!(
        p.feedback
            .as_ref()
            .is_some_and(|f| f.is_error && f.message.contains("/repo-b"))
    );

    let mut allowed = p.with_allow_cross_workspace_resume(true);
    assert_eq!(allowed.handle_key(k(KeyCode::Enter)), Cmd::None);
    assert!(matches!(
        allowed.mode,
        PickerMode::ConfirmSwitchWorkspace {
            confirm_focused: true,
            ..
        }
    ));
    let sw = render_text(&allowed, 100, 24);
    assert!(
        sw.contains("Switch Directory & Resume") && sw.contains("/repo") && sw.contains("/repo-b")
    );
    assert_eq!(
        allowed.handle_key(k(KeyCode::Enter)),
        Cmd::Resume(remote.metadata)
    );

    let notice = |kind, dir: &str| SessionPickerNotice {
        kind,
        session_dir: dir.into(),
    };
    let mut n = SessionPickerOverlay::new("/repo".into(), Vec::new(), None, true).with_notice(
        Some(notice(
            CodingSessionResumeFailure::IncompatibleFormat,
            "/state/legacy-01",
        )),
    );
    let nt = render_text(&n, 96, 22);
    assert!(nt.contains("Incompatible Session") && nt.contains("/state/legacy-01"));
    assert_eq!(n.handle_key(k(KeyCode::Enter)), Cmd::None);
    assert_eq!(n.mode, PickerMode::Browse);
    let mut n2 = n.with_notice(Some(notice(
        CodingSessionResumeFailure::AlreadyOpen,
        "/state/open-01",
    )));
    assert_eq!(n2.handle_key(k(KeyCode::Char('n'))), Cmd::NewSession);
}

#[test]
fn responsive_breakpoints_scrolling_cjk_truncation_and_pointer_controls() {
    let entries: Vec<_> = (0..10)
        .map(|i| {
            let age = if i < 4 {
                (i as u128 + 1) * 60_000
            } else if i < 7 {
                DAY_MS + i as u128 * 60_000
            } else {
                4 * DAY_MS + i as u128 * 60_000
            };
            let dir = if i == 1 {
                "/home/user/source/rust/other-project"
            } else {
                "/home/user/source/rust/merry"
            };
            entry(
                &format!("ses-{i:02}"),
                dir,
                &format!("会话标题测试中文截断对齐编号{i:02}"),
                NOW_MS - age,
            )
        })
        .collect();
    let mut p = SessionPickerOverlay::new(
        "/home/user/source/rust/merry".into(),
        entries.clone(),
        Some(entries[0].metadata.session_id.clone()),
        false,
    )
    .with_allow_cross_workspace_resume(true);
    let long_msgs: Vec<_> = (0..12)
        .map(|i| {
            (
                if i % 2 == 0 {
                    SessionPreviewRole::User
                } else {
                    SessionPreviewRole::Assistant
                },
                "Line with enough text to wrap cleanly across preview",
            )
        })
        .collect();
    p.apply_preview_result(
        entries[0].metadata.session_id.clone(),
        Ok(sample_preview(6, &long_msgs)),
    );

    // Desktop Wide (150x42): hides unused origin chip, shows inline feedback with chips, clamps scroll, guards Alt+P.
    let desktop = Rect::new(0, 0, 150, 42);
    p.set_feedback("Copied ID", false);
    let wide = render_text(&p, desktop.width, desktop.height);
    assert!(
        wide.contains("Sessions · merry")
            && !wide.contains("[TUI+CLI]")
            && wide.contains("Tab All dirs")
            && wide.contains("Copied ID")
            && wide.contains("6 turns")
            && !wide.contains("Ready to resume")
    );
    let footer_y = find_ptr(desktop, &p, &P::FooterResume).unwrap().y;
    assert!((0..desktop.width).any(|x| {
        session_picker_pointer(desktop, &p, Position::new(x, footer_y), NOW_MS)
            == Some(P::ToggleScope)
    }));
    assert!(session_picker_is_detail_pane(
        desktop,
        &p,
        Position::new(110, 20)
    ));
    assert!(!session_picker_is_detail_pane(
        desktop,
        &p,
        Position::new(20, 20)
    ));
    assert_eq!(
        session_picker_pointer(desktop, &p, Position::new(0, 0), NOW_MS),
        Some(P::DismissBackdrop)
    );

    let (is_c, max_s) = session_picker_viewport_metrics(Rect::new(0, 0, 100, 18), &p, NOW_MS);
    assert!(!is_c && max_s > 0);
    p.sync_viewport(is_c, max_s);
    for _ in 0..20 {
        p.scroll_preview_down(3);
    }
    assert_eq!(p.preview_scroll, max_s);
    p.scroll_preview_up(1);
    assert_eq!(p.preview_scroll, max_s - 1);
    p.handle_key(alt('p'));
    assert!(!p.compact_detail_open);

    // iPad Stacked (80x32): renders both list and bottom preview.
    let ipad = Rect::new(0, 0, 80, 32);
    let ipad_txt = render_text(&p, ipad.width, ipad.height);
    assert!(
        ipad_txt.contains("TODAY")
            && ipad_txt.contains("You: Line with enough")
            && ipad_txt.contains("Tab All dirs")
    );
    assert!(session_picker_is_detail_pane(
        ipad,
        &p,
        Position::new(40, 24)
    ));

    // iPhone Compact (42x24): full-bleed, reachable scope/Detail/4 footer buttons, aligned ‹ Back, compact Rename & Switch modal.
    p.handle_pointer(P::ClearSearch, Instant::now());
    let min_wide = render_text(&p, 92, 24);
    assert!(min_wide.contains("Tab All dirs") && min_wide.contains("Del Delete"));
    let min_stacked = render_text(&p, 64, 24);
    assert!(min_stacked.contains("Tab All dirs") && min_stacked.contains("Delete"));
    let iphone = Rect::new(0, 0, 42, 24);
    for t in [
        P::ToggleScope,
        P::OpenDetail,
        P::FooterResume,
        P::FooterNew,
        P::FooterRename,
        P::FooterDelete,
    ] {
        assert!(find_ptr(iphone, &p, &t).is_some(), "missing {t:?}");
    }
    p.handle_pointer(P::OpenDetail, Instant::now());
    assert_eq!(
        session_picker_pointer(iphone, &p, Position::new(1, 0), NOW_MS),
        Some(P::CloseDetail)
    );
    assert!(render_text(&p, iphone.width, iphone.height).contains("‹ Back"));
    p.sync_viewport(false, max_s);
    assert!(!p.compact_detail_open);

    // ClearSearch + 26-col compact RenameSave + 42-col compact Switch modal + scrolled CJK hits.
    p.handle_key(k(KeyCode::Char('中')));
    assert!(find_ptr(desktop, &p, &P::ClearSearch).is_some());
    let narrow = render_text(&p, 36, 16);
    assert!(narrow.contains("中") && narrow.contains("…"));
    p.handle_pointer(P::ClearSearch, Instant::now());
    assert_eq!(p.query(), "");

    p.handle_pointer(P::FooterRename, Instant::now());
    let tiny = Rect::new(0, 0, 26, 16);
    let rn = render_text(&p, tiny.width, tiny.height);
    assert!(rn.contains("[Save]") && rn.contains("[Reset]") && rn.contains("[Cancel]"));
    assert!(find_ptr(tiny, &p, &P::RenameSave).is_some());
    assert!(matches!(
        p.handle_pointer(P::RenameSave, Instant::now()),
        Cmd::Rename { .. }
    ));

    p.handle_pointer(P::ToggleScope, Instant::now());
    assert!(render_text(&p, desktop.width, desktop.height).contains("Tab This dir"));
    p.selected_id = Some(entries[1].metadata.session_id.clone());
    p.handle_key(k(KeyCode::Enter));
    let sw = render_text(&p, iphone.width, iphone.height);
    assert!(sw.contains("[Switch]") && sw.contains("[Cancel]") && sw.contains("other-project"));
    assert!(find_ptr(iphone, &p, &P::ConfirmSwitchCancel).is_some());

    p.handle_pointer(P::ConfirmSwitchCancel, Instant::now());
    p.selected_id = Some(entries[8].metadata.session_id.clone());
    let id8 = P::SelectRow(entries[8].metadata.session_id.clone());
    assert!((0..14).any(|y| session_picker_pointer(
        Rect::new(0, 0, 80, 14),
        &p,
        Position::new(6, y),
        NOW_MS
    ) == Some(id8.clone())));
}
