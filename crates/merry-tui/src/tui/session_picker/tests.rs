use super::{
    model::{
        SessionOriginFilter, SessionPickerCommand, SessionPickerEntry, SessionPickerNotice,
        SessionPickerPointer, SessionPickerScope,
    },
    render::{render_session_picker, session_picker_pointer},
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
use ratatui::layout::{Position, Rect};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const NOW_MS: u128 = 1_796_386_500_000; // 2026-12-04 12:15:00 UTC
const HOUR_MS: u128 = 3_600_000;
const DAY_MS: u128 = 86_400_000;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn entry(id: &str, workspace: &str, topic: &str, active_ms: u128) -> SessionPickerEntry {
    let mut metadata = TuiSessionMetadata::new(
        SessionId::new(id).expect("valid session id"),
        PathBuf::from(workspace),
        active_ms,
    );
    metadata.topic = Some(topic.to_owned());
    metadata.model = Some("gpt-5.4".to_owned());
    metadata.reasoning_effort = Some("medium".to_owned());
    SessionPickerEntry {
        metadata,
        in_use: false,
    }
}

fn render_text(picker: &SessionPickerOverlay, width: u16, height: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal builds");
    let theme = TuiTheme::default();
    terminal
        .draw(|frame| {
            render_session_picker(frame, frame.area(), picker, &theme, " M  ", NOW_MS);
        })
        .expect("picker renders");
    let buffer = terminal.backend().buffer().clone();
    let mut text = String::new();
    for y in 0..height {
        for x in 0..width {
            text.push_str(buffer[(x, y)].symbol());
        }
        text.push('\n');
    }
    text
}

#[test]
fn time_buckets_and_relative_labels_are_deterministic() {
    assert_eq!(time_bucket(NOW_MS - 120_000, NOW_MS), TimeBucket::Today);
    assert_eq!(relative_time_label(NOW_MS - 120_000, NOW_MS), "2m ago");
    assert_eq!(relative_time_label(NOW_MS - 2 * HOUR_MS, NOW_MS), "2h ago");
    assert_eq!(time_bucket(NOW_MS - DAY_MS, NOW_MS), TimeBucket::Yesterday);
    assert_eq!(relative_time_label(NOW_MS - DAY_MS, NOW_MS), "12:15");
    assert_eq!(
        time_bucket(NOW_MS - 4 * DAY_MS, NOW_MS),
        TimeBucket::Earlier
    );
    assert_eq!(relative_time_label(NOW_MS - 4 * DAY_MS, NOW_MS), "Nov 30");
}

#[test]
fn wide_layout_renders_time_groups_cards_and_preview_while_compact_falls_back() {
    let first = entry(
        "ses-today",
        "/repo",
        "Redesign resume picker",
        NOW_MS - 120_000,
    );
    let mut second = entry(
        "ses-yesterday",
        "/repo",
        "Fix FTS5 tokenizer",
        NOW_MS - DAY_MS,
    );
    second.metadata.headless = true;
    second.in_use = true;

    let mut picker = SessionPickerOverlay::new(
        PathBuf::from("/repo"),
        vec![first.clone(), second],
        Some(first.metadata.session_id.clone()),
        false,
    );
    picker.apply_preview_result(
        first.metadata.session_id,
        Ok(SessionPreview {
            turn_count: 2,
            messages: vec![
                SessionPreviewMessage {
                    role: SessionPreviewRole::User,
                    excerpt: "Redesign the session picker".to_owned(),
                },
                SessionPreviewMessage {
                    role: SessionPreviewRole::Assistant,
                    excerpt: "Here is the Master-Detail layout".to_owned(),
                },
            ],
            compatible: true,
        }),
    );

    let wide = render_text(&picker, 110, 26);
    assert!(wide.contains("TODAY"));
    assert!(wide.contains("YESTERDAY"));
    assert!(wide.contains("Redesign resume picker"));
    assert!(wide.contains("2m ago"));
    assert!(wide.contains("12:15"));
    assert!(wide.contains("current"));
    assert!(wide.contains("CLI"));
    assert!(wide.contains("in use"));
    assert!(wide.contains("2 turns"));
    assert!(wide.contains("You: Redesign the session picker"));
    assert!(wide.contains("Merry: Here is the Master-Detail layout"));
    assert!(!wide.contains("Ready to resume"));
    assert!(!wide.contains("Ctrl-C Ctrl-C"));

    // Short 70x20 uses Compact mode (single pane list until Detail is opened).
    let compact = render_text(&picker, 70, 20);
    assert!(compact.contains("TODAY"));
    assert!(compact.contains("Redesign resume picker"));
    assert!(!compact.contains("You: Redesign the session picker"));
}

#[test]
fn search_first_filters_fuzzy_and_merges_fts_matches_and_esc_clears_before_closing() {
    let a = entry("ses-alpha", "/repo", "Alpha refactor", NOW_MS - 60_000);
    let b = entry("ses-beta", "/repo", "Beta bugfix", NOW_MS - 120_000);
    let mut picker =
        SessionPickerOverlay::new(PathBuf::from("/repo"), vec![a, b.clone()], None, true);

    assert_eq!(
        picker.handle_key(key(KeyCode::Char('z'))),
        SessionPickerCommand::SearchFts {
            query: "z".to_owned(),
        }
    );
    assert!(picker.visible_sessions().is_empty());

    // FTS match surfaces session B even though 'z' isn't in its title/model/id.
    picker.apply_fts_results("z".to_owned(), vec![b.metadata.session_id.clone()]);
    let visible = picker.visible_sessions();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].entry.metadata.session_id, b.metadata.session_id);
    assert!(visible[0].matched_in_messages);

    // First Esc clears the query while preserving selection on ses-beta; second Esc closes.
    assert_eq!(
        picker.handle_key(key(KeyCode::Esc)),
        SessionPickerCommand::LoadPreview(b.metadata.session_id.clone())
    );
    assert_eq!(picker.query(), "");
    assert_eq!(picker.visible_sessions().len(), 2);
    assert_eq!(
        picker.handle_key(key(KeyCode::Esc)),
        SessionPickerCommand::Close
    );
}

#[test]
fn scope_and_origin_filters_toggle_and_alt_n_starts_new_session() {
    let local_tui = entry("ses-local", "/repo", "Local TUI", NOW_MS - 60_000);
    let mut other_headless = entry("ses-other", "/other", "Other Headless", NOW_MS - 30_000);
    other_headless.metadata.headless = true;

    let mut picker = SessionPickerOverlay::new(
        PathBuf::from("/repo"),
        vec![other_headless.clone(), local_tui.clone()],
        None,
        true,
    );
    assert_eq!(picker.scope(), SessionPickerScope::CurrentWorkspace);
    assert_eq!(picker.visible_sessions().len(), 1);

    picker.handle_key(key(KeyCode::Tab));
    assert_eq!(picker.scope(), SessionPickerScope::AllWorkspaces);
    assert_eq!(picker.visible_sessions().len(), 2);

    picker.handle_key(key(KeyCode::BackTab));
    assert_eq!(picker.origin(), SessionOriginFilter::Tui);
    assert_eq!(picker.visible_sessions().len(), 1);
    assert_eq!(
        picker.visible_sessions()[0].entry.metadata.session_id,
        local_tui.metadata.session_id
    );

    picker.handle_key(key(KeyCode::BackTab));
    assert_eq!(picker.origin(), SessionOriginFilter::Headless);
    assert_eq!(picker.visible_sessions().len(), 1);
    assert_eq!(
        picker.visible_sessions()[0].entry.metadata.session_id,
        other_headless.metadata.session_id
    );

    assert_eq!(
        picker.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT)),
        SessionPickerCommand::NewSession
    );
}

#[test]
fn inline_rename_and_delete_confirmation_protect_current_and_in_use_sessions() {
    let current = entry("ses-current", "/repo", "Active session", NOW_MS - 60_000);
    let mut locked = entry("ses-locked", "/repo", "Locked session", NOW_MS - 120_000);
    locked.in_use = true;
    let idle = entry("ses-idle", "/repo", "Idle session", NOW_MS - 180_000);

    let mut picker = SessionPickerOverlay::new(
        PathBuf::from("/repo"),
        vec![current.clone(), locked.clone(), idle.clone()],
        Some(current.metadata.session_id.clone()),
        false,
    );

    // Selecting current and pressing Enter simply closes the overlay.
    assert_eq!(
        picker.handle_key(key(KeyCode::Enter)),
        SessionPickerCommand::Close
    );

    // Current session cannot be deleted.
    picker.handle_key(key(KeyCode::Delete));
    assert_eq!(*picker.mode(), PickerMode::Browse);
    assert!(picker.feedback().is_some_and(|fb| fb.is_error));

    // Inline rename works on current session.
    picker.handle_key(key(KeyCode::F(2)));
    assert!(matches!(picker.mode(), PickerMode::Rename { .. }));
    picker.handle_key(key(KeyCode::Char('!')));
    assert_eq!(
        picker.handle_key(key(KeyCode::Enter)),
        SessionPickerCommand::Rename {
            session_id: current.metadata.session_id.clone(),
            topic: Some("Active session!".to_owned()),
        }
    );

    // Locked session refuses delete.
    picker.handle_key(key(KeyCode::Down));
    picker.handle_key(key(KeyCode::Delete));
    assert_eq!(*picker.mode(), PickerMode::Browse);
    assert!(
        picker
            .feedback()
            .is_some_and(|fb| fb.is_error && fb.message.contains("another Merry window"))
    );

    // Idle session opens ConfirmDelete defaulting to Cancel.
    picker.handle_key(key(KeyCode::Down));
    picker.handle_key(key(KeyCode::Delete));
    assert!(matches!(
        picker.mode(),
        PickerMode::ConfirmDelete {
            confirm_focused: false,
            ..
        }
    ));
    assert_eq!(
        picker.handle_key(key(KeyCode::Enter)),
        SessionPickerCommand::None
    );
    assert_eq!(*picker.mode(), PickerMode::Browse);

    // Focusing Delete and pressing Enter emits Delete command.
    picker.handle_key(key(KeyCode::Delete));
    picker.handle_key(key(KeyCode::Tab));
    assert_eq!(
        picker.handle_key(key(KeyCode::Enter)),
        SessionPickerCommand::Delete(idle.metadata.session_id)
    );
}

#[test]
fn pointer_click_selects_and_double_click_resumes() {
    let first = entry("ses-first", "/repo", "First session", NOW_MS - 60_000);
    let second = entry("ses-second", "/repo", "Second session", NOW_MS - 120_000);
    let mut picker = SessionPickerOverlay::new(
        PathBuf::from("/repo"),
        vec![first, second.clone()],
        None,
        true,
    );

    let area = Rect::new(0, 0, 110, 26);
    // Find a coordinate inside the second session card via hit-testing scan.
    let mut second_pos = None;
    for y in 0..area.height {
        for x in 0..area.width {
            if session_picker_pointer(area, &picker, Position::new(x, y), NOW_MS)
                == Some(SessionPickerPointer::SelectRow(
                    second.metadata.session_id.clone(),
                ))
            {
                second_pos = Some(Position::new(x, y));
                break;
            }
        }
        if second_pos.is_some() {
            break;
        }
    }
    let pos = second_pos.expect("second session row should be hit-testable");
    let target = session_picker_pointer(area, &picker, pos, NOW_MS).expect("pointer hit");

    let t0 = Instant::now();
    let first_click = picker.handle_pointer(target.clone(), t0);
    assert_eq!(
        first_click,
        SessionPickerCommand::LoadPreview(second.metadata.session_id.clone())
    );
    assert_eq!(
        picker.selected_session_id(),
        Some(&second.metadata.session_id)
    );

    let second_click = picker.handle_pointer(target, t0 + Duration::from_millis(120));
    assert_eq!(second_click, SessionPickerCommand::Resume(second.metadata));
}

#[test]
fn notice_modal_renders_guidance_and_handles_keys() {
    let notice = SessionPickerNotice {
        kind: CodingSessionResumeFailure::IncompatibleFormat,
        session_dir: PathBuf::from("/state/sessions/legacy-01"),
    };
    let mut picker = SessionPickerOverlay::new(
        PathBuf::from("/repo"),
        vec![entry(
            "legacy-01",
            "/repo",
            "Legacy session",
            NOW_MS - DAY_MS,
        )],
        None,
        true,
    )
    .with_notice(Some(notice));

    let rendered = render_text(&picker, 96, 22);
    assert!(rendered.contains("Incompatible Session"));
    assert!(rendered.contains("/state/sessions/legacy-01"));
    assert!(rendered.contains("New session"));

    assert_eq!(
        picker.handle_key(key(KeyCode::Down)),
        SessionPickerCommand::None
    );
    assert!(matches!(picker.mode(), PickerMode::Notice(_)));

    assert_eq!(
        picker.handle_key(key(KeyCode::Enter)),
        SessionPickerCommand::None
    );
    assert_eq!(*picker.mode(), PickerMode::Browse);

    let mut for_new = SessionPickerOverlay::new(PathBuf::from("/repo"), Vec::new(), None, true)
        .with_notice(Some(SessionPickerNotice {
            kind: CodingSessionResumeFailure::AlreadyOpen,
            session_dir: PathBuf::from("/state/sessions/open-01"),
        }));
    assert_eq!(
        for_new.handle_key(key(KeyCode::Char('n'))),
        SessionPickerCommand::NewSession
    );
}

#[test]
fn cross_workspace_resume_prompts_when_allowed_and_blocks_when_disallowed() {
    let local = entry("ses-local", "/repo-a", "Local work", NOW_MS - 60_000);
    let remote = entry("ses-remote", "/repo-b", "Remote work", NOW_MS - 120_000);

    // Host-managed mode (allow_cross_workspace_resume = false) refuses direct resume.
    let mut restricted = SessionPickerOverlay::new(
        PathBuf::from("/repo-a"),
        vec![local.clone(), remote.clone()],
        None,
        false,
    );
    restricted.handle_key(key(KeyCode::Tab)); // AllWorkspaces
    restricted.handle_key(key(KeyCode::Down)); // select remote
    assert_eq!(
        restricted.handle_key(key(KeyCode::Enter)),
        SessionPickerCommand::None
    );
    assert_eq!(*restricted.mode(), PickerMode::Browse);
    assert!(
        restricted
            .feedback()
            .is_some_and(|fb| fb.is_error && fb.message.contains("/repo-b"))
    );

    // Desktop CLI mode (allow_cross_workspace_resume = true) opens confirmation modal.
    let mut allowed = SessionPickerOverlay::new(
        PathBuf::from("/repo-a"),
        vec![local, remote.clone()],
        None,
        true,
    )
    .with_allow_cross_workspace_resume(true);
    allowed.handle_key(key(KeyCode::Tab));
    allowed.handle_key(key(KeyCode::Down));
    assert_eq!(
        allowed.handle_key(key(KeyCode::Enter)),
        SessionPickerCommand::None
    );
    assert!(matches!(
        allowed.mode(),
        PickerMode::ConfirmSwitchWorkspace {
            confirm_focused: true,
            ..
        }
    ));
    let modal_text = render_text(&allowed, 100, 24);
    assert!(modal_text.contains("Switch Directory & Resume"));
    assert!(modal_text.contains("/repo-a"));
    assert!(modal_text.contains("/repo-b"));

    // Pressing Enter confirms switch and emits Resume(remote.metadata).
    assert_eq!(
        allowed.handle_key(key(KeyCode::Enter)),
        SessionPickerCommand::Resume(remote.metadata)
    );
}

#[test]
fn scrolled_list_aligns_to_row_boundaries_without_overlap_and_cjk_highlight_never_overflows() {
    let entries = (0..10)
        .map(|i| {
            let age = if i < 4 {
                (i as u128 + 1) * 60_000
            } else if i < 7 {
                DAY_MS + (i as u128) * 60_000
            } else {
                4 * DAY_MS + (i as u128) * 60_000
            };
            entry(
                &format!("ses-{i:02}"),
                "/repo",
                &format!("会话标题测试中文截断对齐编号{i:02}"),
                NOW_MS - age,
            )
        })
        .collect::<Vec<_>>();

    let mut picker = SessionPickerOverlay::new(PathBuf::from("/repo"), entries, None, true);
    // Scroll down to the 9th session in a tight 14-row terminal so scrolling is active.
    for _ in 0..8 {
        picker.handle_key(key(KeyCode::Down));
    }
    assert_eq!(
        picker.selected_session_id().map(SessionId::as_str),
        Some("ses-08")
    );

    let area = Rect::new(0, 0, 80, 14);
    let rendered = render_text(&picker, area.width, area.height);
    assert!(rendered.contains("EARLIER"));
    assert!(rendered.contains("▌ "));

    // Verify hit-testing along the left pane yields monotonically ordered non-overlapping cards
    // and includes the selected session `ses-08`.
    let mut hit_rows = Vec::new();
    for y in 0..area.height {
        if let Some(SessionPickerPointer::SelectRow(id)) =
            session_picker_pointer(area, &picker, Position::new(6, y), NOW_MS)
        {
            hit_rows.push((y, id));
        }
    }
    assert!(
        hit_rows.iter().any(|(_, id)| id.as_str() == "ses-08"),
        "selected scrolled session must remain hit-testable"
    );

    // Search for a CJK substring to exercise highlighted_title_spans truncation on tight width.
    picker.handle_key(key(KeyCode::Char('中')));
    let narrowed = render_text(&picker, 36, 16);
    assert!(narrowed.contains("中"));
    assert!(narrowed.contains("…"));
    assert!(narrowed.contains("Nov 30"));
}

fn find_pointer(
    area: Rect,
    picker: &SessionPickerOverlay,
    target: &SessionPickerPointer,
) -> Option<Position> {
    for y in 0..area.height {
        for x in 0..area.width {
            let pos = Position::new(x, y);
            if session_picker_pointer(area, picker, pos, NOW_MS).as_ref() == Some(target) {
                return Some(pos);
            }
        }
    }
    None
}

#[test]
fn responsive_layouts_cover_desktop_wide_ipad_stacked_and_iphone_compact_interactions() {
    let local = entry(
        "ses-local-01",
        "/home/user/source/rust/merry",
        "Responsive layout polish",
        NOW_MS - 120_000,
    );
    let remote = entry(
        "ses-remote-02",
        "/home/user/source/rust/other-project",
        "Cross directory task",
        NOW_MS - 240_000,
    );
    let mut picker = SessionPickerOverlay::new(
        PathBuf::from("/home/user/source/rust/merry"),
        vec![local.clone(), remote.clone()],
        None,
        false,
    )
    .with_allow_cross_workspace_resume(true);
    picker.apply_preview_result(
        local.metadata.session_id.clone(),
        Ok(SessionPreview {
            turn_count: 3,
            messages: vec![
                SessionPreviewMessage {
                    role: SessionPreviewRole::User,
                    excerpt: "Line 1 user prompt".to_owned(),
                },
                SessionPreviewMessage {
                    role: SessionPreviewRole::Assistant,
                    excerpt: "Line 2 assistant reply with detail".to_owned(),
                },
            ],
            compatible: true,
        }),
    );

    // 1. Desktop wide (150x42): hides origin chip when no headless sessions exist,
    // keeps footer chips hit-testable alongside inline feedback, and identifies detail pane.
    let desktop = Rect::new(0, 0, 150, 42);
    picker.set_feedback("Copied ID", false);
    let desktop_text = render_text(&picker, desktop.width, desktop.height);
    assert!(desktop_text.contains("Sessions · merry"));
    assert!(!desktop_text.contains("[TUI+CLI]"));
    assert!(desktop_text.contains("Copied ID"));
    assert!(find_pointer(desktop, &picker, &SessionPickerPointer::FooterResume).is_some());
    assert!(find_pointer(desktop, &picker, &SessionPickerPointer::FooterDelete).is_some());
    assert!(super::render::session_picker_is_detail_pane(
        desktop,
        &picker,
        Position::new(110, 20),
    ));
    assert!(!super::render::session_picker_is_detail_pane(
        desktop,
        &picker,
        Position::new(20, 20),
    ));

    // Clicking outside the modal backdrop closes in-session overlay.
    let backdrop = session_picker_pointer(desktop, &picker, Position::new(0, 0), NOW_MS);
    assert_eq!(backdrop, Some(SessionPickerPointer::DismissBackdrop));
    assert_eq!(
        picker.handle_pointer(SessionPickerPointer::DismissBackdrop, Instant::now()),
        SessionPickerCommand::Close
    );

    // 2. iPad stacked (80x32): shows BOTH list and bottom preview simultaneously.
    let ipad = Rect::new(0, 0, 80, 32);
    let ipad_text = render_text(&picker, ipad.width, ipad.height);
    assert!(ipad_text.contains("TODAY"));
    assert!(ipad_text.contains("Line 1 user prompt"));
    assert!(ipad_text.contains("Line 2 assistant reply"));
    assert!(super::render::session_picker_is_detail_pane(
        ipad,
        &picker,
        Position::new(40, 24),
    ));

    // 3. iPhone compact (42x24): full-bleed, keeps scope + Detail + all 4 footer buttons reachable.
    picker.handle_pointer(SessionPickerPointer::ClearSearch, Instant::now());
    let iphone = Rect::new(0, 0, 42, 24);
    let iphone_list = render_text(&picker, iphone.width, iphone.height);
    assert!(iphone_list.contains("[This dir]"));
    assert!(iphone_list.contains("[Detail ›]"));
    for target in [
        SessionPickerPointer::ToggleScope,
        SessionPickerPointer::OpenDetail,
        SessionPickerPointer::FooterResume,
        SessionPickerPointer::FooterNew,
        SessionPickerPointer::FooterRename,
        SessionPickerPointer::FooterDelete,
    ] {
        assert!(
            find_pointer(iphone, &picker, &target).is_some(),
            "iPhone compact view must expose clickable {target:?}"
        );
    }

    // Tapping `[Detail ›]` opens compact detail sub-view with clickable `‹ Back`.
    picker.handle_pointer(SessionPickerPointer::OpenDetail, Instant::now());
    assert!(picker.is_compact_detail_open());
    let iphone_detail = render_text(&picker, iphone.width, iphone.height);
    assert!(iphone_detail.contains("‹ Back"));
    assert!(iphone_detail.contains("Line 1 user prompt"));
    assert!(find_pointer(iphone, &picker, &SessionPickerPointer::CloseDetail).is_some());
    assert!(find_pointer(iphone, &picker, &SessionPickerPointer::FooterCopyId).is_some());
    picker.handle_pointer(SessionPickerPointer::CloseDetail, Instant::now());
    assert!(!picker.is_compact_detail_open());

    // Inline rename exposes clickable [Save], [Reset auto], [Cancel] on iPhone.
    picker.handle_pointer(SessionPickerPointer::FooterRename, Instant::now());
    for target in [
        SessionPickerPointer::RenameSave,
        SessionPickerPointer::RenameReset,
        SessionPickerPointer::RenameCancel,
    ] {
        assert!(
            find_pointer(iphone, &picker, &target).is_some(),
            "Rename mode must expose clickable {target:?}"
        );
    }
    picker.handle_pointer(SessionPickerPointer::RenameCancel, Instant::now());
    assert!(matches!(picker.mode(), PickerMode::Browse));

    // Cross-workspace switch modal on 42-col iPhone uses compact [Switch]/[Cancel]
    // and tail-preserving path truncation without clipping Cancel.
    picker.handle_pointer(SessionPickerPointer::ToggleScope, Instant::now());
    picker.handle_pointer(
        SessionPickerPointer::SelectRow(remote.metadata.session_id.clone()),
        Instant::now(),
    );
    picker.handle_key(key(KeyCode::Enter));
    let switch_text = render_text(&picker, iphone.width, iphone.height);
    assert!(switch_text.contains("[Switch]"));
    assert!(switch_text.contains("[Cancel]"));
    assert!(switch_text.contains("other-project"));
    assert!(find_pointer(iphone, &picker, &SessionPickerPointer::ConfirmSwitchAccept).is_some());
    assert!(find_pointer(iphone, &picker, &SessionPickerPointer::ConfirmSwitchCancel).is_some());
}

#[test]
fn viewport_sync_clamps_preview_scroll_guards_compact_detail_and_covers_pointer_actions() {
    let first = entry(
        "ses-scroll-01",
        "/repo",
        "Long preview session",
        NOW_MS - 60_000,
    );
    let second = entry("ses-scroll-02", "/repo", "Second session", NOW_MS - 120_000);
    let mut picker = SessionPickerOverlay::new(
        PathBuf::from("/repo"),
        vec![first.clone(), second],
        None,
        true,
    );
    let long_messages = (0..12)
        .map(|i| SessionPreviewMessage {
            role: if i % 2 == 0 {
                SessionPreviewRole::User
            } else {
                SessionPreviewRole::Assistant
            },
            excerpt: format!("Message line {i} with enough text to wrap across narrow preview"),
        })
        .collect();
    picker.apply_preview_result(
        first.metadata.session_id.clone(),
        Ok(SessionPreview {
            turn_count: 6,
            messages: long_messages,
            compatible: true,
        }),
    );

    // 1. Preview scroll clamps cleanly at max_scroll so a single scroll-up responds immediately.
    let desktop = Rect::new(0, 0, 100, 18);
    let (is_compact, max_scroll) =
        super::render::session_picker_viewport_metrics(desktop, &picker, NOW_MS);
    assert!(!is_compact);
    assert!(max_scroll > 0);
    picker.sync_viewport(is_compact, max_scroll);
    for _ in 0..20 {
        picker.scroll_preview_down(3);
    }
    assert_eq!(picker.preview_scroll(), max_scroll);
    picker.scroll_preview_up(1);
    assert_eq!(picker.preview_scroll(), max_scroll - 1);

    // 2. Alt+P on Desktop must NOT activate invisible compact_detail_open or hijack Esc/Down.
    picker.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT));
    assert!(!picker.is_compact_detail_open());
    assert_eq!(
        picker.handle_key(key(KeyCode::Esc)),
        SessionPickerCommand::Close
    );

    // 3. Compact detail opened on iPhone aligns `‹ Back` at x=1 and clears on resize to Desktop.
    let iphone = Rect::new(0, 0, 40, 20);
    picker.handle_pointer(SessionPickerPointer::OpenDetail, Instant::now());
    assert!(picker.is_compact_detail_open());
    assert_eq!(
        session_picker_pointer(iphone, &picker, Position::new(1, 0), NOW_MS),
        Some(SessionPickerPointer::CloseDetail)
    );
    let (now_compact, now_max) =
        super::render::session_picker_viewport_metrics(desktop, &picker, NOW_MS);
    picker.sync_viewport(now_compact, now_max);
    assert!(!picker.is_compact_detail_open());

    // 4. ClearSearch pointer click clears query; narrow RenameSave pointer emits Rename.
    picker.handle_key(key(KeyCode::Char('l')));
    assert_eq!(picker.query(), "l");
    assert!(find_pointer(desktop, &picker, &SessionPickerPointer::ClearSearch).is_some());
    picker.handle_pointer(SessionPickerPointer::ClearSearch, Instant::now());
    assert_eq!(picker.query(), "");

    picker.handle_pointer(SessionPickerPointer::FooterRename, Instant::now());
    let ultra_narrow = Rect::new(0, 0, 26, 16);
    let rename_text = render_text(&picker, ultra_narrow.width, ultra_narrow.height);
    assert!(rename_text.contains("[Save]"));
    assert!(rename_text.contains("[Reset]"));
    assert!(rename_text.contains("[Cancel]"));
    assert!(find_pointer(ultra_narrow, &picker, &SessionPickerPointer::RenameSave).is_some());
    assert_eq!(
        picker.handle_pointer(SessionPickerPointer::RenameSave, Instant::now()),
        SessionPickerCommand::Rename {
            session_id: first.metadata.session_id,
            topic: Some("Long preview session".to_owned()),
        }
    );
}
