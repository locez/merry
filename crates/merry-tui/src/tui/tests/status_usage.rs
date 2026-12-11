use crate::tui::{
    keymap::Keymap,
    projector::TuiProjector,
    render::{render_to_buffer, render_to_text},
    state::{SessionModel, TuiState},
    status::build_header_layout_for_state,
    tests::{find_text_position, rendered_buffer_text, source},
    theme::TuiTheme,
};
use merry::events::{
    CompactionUsageWindow, ContextWindowSource, InteractiveRunState, ModelOutputRate, ModelUsage,
    OutputTokenSource, RuntimeEvent, SessionUsage, UsageContextWindow,
};
use std::time::{Duration, Instant};

fn repo_state(model: &str) -> TuiState {
    TuiState::new(
        "/repo".into(),
        model.to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

/// The model identity a runtime session hands to the TUI after applying it.
fn session_model(
    label: &str,
    reasoning_effort: Option<&str>,
    context_window_tokens: Option<u64>,
) -> SessionModel {
    SessionModel {
        label: label.to_owned(),
        reasoning_effort_label: reasoning_effort.map(str::to_owned),
        context_window_tokens,
    }
}

fn first_line(state: &TuiState, width: u16) -> String {
    let rendered = render_to_text(state, width, 12);
    rendered
        .lines()
        .next()
        .expect("header line should exist")
        .to_owned()
}

fn observe_rate(state: &mut TuiState) {
    TuiProjector::default().apply(
        RuntimeEvent::ModelOutputRateUpdated {
            rate: Some(ModelOutputRate::new(
                100,
                Duration::from_secs(2),
                OutputTokenSource::ProviderUsage,
            )),
            source: source(),
        },
        state,
    );
}

#[test]
fn projector_updates_queue_preview_and_usage_without_timeline_noise() {
    let mut state = repo_state("gpt-test");
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::QueuedInputsChanged {
            inputs: merry::events::QueuedInputsView {
                items: vec![merry::events::QueuedInputView {
                    id: 1,
                    text: "urgent".to_owned(),
                    position: 0,
                }],
                paused: false,
            },
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::UsageUpdated {
            usage: SessionUsage {
                total: ModelUsage::with_details(20_000, Some(18_000), 1_000, None, 21_000),
                last: ModelUsage::with_details(20_000, Some(18_000), 1_000, None, 21_000),
                context: Some(UsageContextWindow {
                    resolved_model_window_tokens: 64_000,
                    effective_window_tokens: 60_800,
                    source: ContextWindowSource::Fallback,
                }),
                compaction: Some(CompactionUsageWindow {
                    auto_compaction_enabled: true,
                    dynamic_body_estimated_tokens: 20_200,
                    body_budget_tokens: 56_792,
                    compact_at_tokens: 48_274,
                }),
                subagent_total: None,
            },
            source: source(),
        },
        &mut state,
    );

    assert_eq!(state.queue_preview().items[0].text, "urgent");
    assert!(state.timeline().is_empty());
    assert!(state.status_text().contains("ctx 20k/60.8k"));
    assert!(state.status_text().contains("win 64k fallback"));
    assert!(state.status_text().contains("cache 90%"));
    assert!(
        state
            .status_text()
            .contains("last in 20k out 1k | total 21k tok")
    );
}

#[test]
fn context_shows_actual_input_over_safe_window_regardless_of_compaction_metadata() {
    let compaction = CompactionUsageWindow {
        auto_compaction_enabled: true,
        dynamic_body_estimated_tokens: 1_700,
        body_budget_tokens: 229_820,
        compact_at_tokens: 195_347,
    };
    for compaction in [
        None,
        Some(compaction),
        Some(CompactionUsageWindow {
            auto_compaction_enabled: false,
            ..compaction
        }),
    ] {
        let mut state = repo_state("model");
        let last = ModelUsage::with_details(20_800, Some(20_592), 68, None, 20_868);
        state.set_usage(SessionUsage {
            total: last,
            last,
            context: Some(UsageContextWindow {
                resolved_model_window_tokens: 272_000,
                effective_window_tokens: 258_400,
                source: ContextWindowSource::Fallback,
            }),
            compaction,
            subagent_total: None,
        });
        let status = state.status_text();
        assert!(status.contains("ctx 20.8k/258.4k"));
        assert!(status.contains("win 272k fallback · cache 99% | last in 20.8k out 68"));
        assert_eq!(
            status.contains("compact off"),
            compaction.is_some_and(|budget| !budget.auto_compaction_enabled),
        );
    }
}

#[test]
fn narrow_header_preserves_context_pressure_before_secondary_usage() {
    let mut state = TuiState::new(
        "/home/alice/source/rust/merry".into(),
        "gpt-5.6-sol xhigh".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.set_usage(SessionUsage {
        total: ModelUsage::with_details(2_627_620, Some(2_045_312), 31_541, None, 2_659_161),
        last: ModelUsage::with_details(29_021, Some(28_160), 1_301, None, 30_322),
        context: Some(UsageContextWindow {
            resolved_model_window_tokens: 64_000,
            effective_window_tokens: 60_800,
            source: ContextWindowSource::Fallback,
        }),
        compaction: Some(CompactionUsageWindow {
            auto_compaction_enabled: true,
            dynamic_body_estimated_tokens: 20_200,
            body_budget_tokens: 56_792,
            compact_at_tokens: 48_274,
        }),
        subagent_total: None,
    });

    let rendered = render_to_text(&state, 72, 16);

    assert!(rendered.contains("ctx 29k/60.8k"));
    assert!(!rendered.contains("total 2659.1k"));
}

#[test]
fn narrow_header_counts_wide_characters_when_preserving_context() {
    let mut state = TuiState::new(
        "/home/用户/项目/非常长的中文目录/merry".into(),
        "模型-gpt-5.6-超高".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.set_usage(SessionUsage {
        total: ModelUsage::with_details(20_000, Some(18_000), 1_000, None, 21_000),
        last: ModelUsage::with_details(20_000, Some(18_000), 1_000, None, 21_000),
        context: Some(UsageContextWindow {
            resolved_model_window_tokens: 64_000,
            effective_window_tokens: 60_800,
            source: ContextWindowSource::Fallback,
        }),
        compaction: Some(CompactionUsageWindow {
            auto_compaction_enabled: true,
            dynamic_body_estimated_tokens: 20_200,
            body_budget_tokens: 56_792,
            compact_at_tokens: 48_274,
        }),
        subagent_total: None,
    });

    let rendered = render_to_text(&state, 48, 16);

    assert!(rendered.contains("ctx 20k/60.8k"));
}

#[test]
fn status_text_compacts_large_usage_counts_but_keeps_last_in_out_visible() {
    let mut state = repo_state("gpt-test");

    state.set_usage(SessionUsage {
        total: ModelUsage::new(12_000, 1_248),
        last: ModelUsage::new(11_000, 1_000),
        context: None,
        compaction: None,
        subagent_total: None,
    });

    assert!(
        state
            .status_text()
            .contains("last in 11k out 1k | total 13.2k tok")
    );
}

#[test]
fn status_text_shows_model_reasoning_effort() {
    let mut state = repo_state("gpt-5.5");
    state.set_model(session_model("gpt-5.5", Some("medium"), None));

    assert!(state.status_text().contains("gpt-5.5 medium"));
}

#[test]
fn status_text_shows_compact_merry_shuttle_and_elapsed_while_running() {
    let mut state = repo_state("gpt-test");
    let now = Instant::now();

    state.set_run_state_at(InteractiveRunState::RunningModel, now);
    assert_eq!(
        state.interaction_status_text_at(now + Duration::from_secs(37)),
        "Working… · 37s"
    );

    state.push_timeline_item(crate::tui::state::TimelineItem::Thinking {
        text: "analyzing".to_owned(),
        started_at: tokio::time::Instant::now(),
        elapsed: None,
        expanded: false,
    });
    assert_eq!(
        state.interaction_status_text_at(now + Duration::from_secs(38)),
        "Thinking… · 38s"
    );

    state.push_timeline_item(crate::tui::state::TimelineItem::Assistant {
        text: "streaming".to_owned(),
    });
    assert_eq!(
        state.interaction_status_text_at(now + Duration::from_secs(39)),
        "Responding… · 39s"
    );
}

#[test]
fn status_text_uses_quiet_ready_label_when_waiting() {
    let state = repo_state("gpt-test");

    let status = state.interaction_status_text();
    assert_eq!(status, "Ready");
    assert!(!status.contains("Running"));
    assert!(!status.contains("[M"));
}

#[test]
fn interaction_status_keeps_completed_run_elapsed_after_returning_ready() {
    let mut state = repo_state("gpt-test");
    let started = Instant::now();

    state.set_run_state_at(InteractiveRunState::RunningModel, started);
    state.set_run_state_at(
        InteractiveRunState::WaitingForInput,
        started + Duration::from_secs(42),
    );

    assert_eq!(state.interaction_status_text(), "Ready · last 42s");
}

#[test]
fn header_right_aligns_telemetry_group_at_the_inner_edge() {
    let mut state = repo_state("gpt-test");
    let last = ModelUsage::with_details(10_000, Some(7_500), 400, None, 10_400);
    state.set_usage(SessionUsage {
        last,
        total: last,
        context: Some(UsageContextWindow {
            resolved_model_window_tokens: 128_000,
            effective_window_tokens: 100_000,
            source: ContextWindowSource::BundledCatalog,
        }),
        compaction: None,
        subagent_total: None,
    });

    // One width per padding tier: the telemetry ends just inside the right pad
    // and never sits closer than two spaces to what precedes it.
    for (width, last_column) in [(100u16, 97u16), (79, 77), (40, 38), (20, 19)] {
        let buffer = render_to_buffer(&state, width, 12);
        let header = rendered_buffer_text(&buffer);
        let header = header.lines().next().expect("header line should exist");
        let rendered_last = (0..width)
            .rev()
            .find(|&x| buffer[(x, 0)].symbol() != " ")
            .expect("header content should render");
        assert_eq!(
            rendered_last, last_column,
            "w={width}: telemetry should end at the right inner edge: {header:?}"
        );
        let (start, _) =
            find_text_position(&buffer, "ctx 10k/100k").expect("context segment should render");
        assert_eq!(
            buffer[(start - 1, 0)].symbol(),
            " ",
            "w={width}: {header:?}"
        );
        assert_eq!(
            buffer[(start - 2, 0)].symbol(),
            " ",
            "w={width}: {header:?}"
        );
        if width == 40 {
            // The narrowest tier keeps context pressure but drops the lower
            // priority cache segment.
            assert!(!header.contains("cache"), "w={width}: {header:?}");
        }
    }

    // Without a measured sample there is no throughput placeholder.
    let full = render_to_text(&state, 120, 12);
    assert!(full.contains("cache 75%"), "{full}");
    assert!(!full.contains("tok/s"), "{full}");
}

#[test]
fn header_shows_session_context_window_instead_of_empty_placeholders_before_first_turn() {
    let mut state = repo_state("gpt-5");

    // Nothing is known yet, so nothing is claimed.
    let unknown = first_line(&state, 120);
    assert!(!unknown.contains("ctx "), "{unknown}");
    assert!(!unknown.contains("usage -"), "{unknown}");
    assert!(!unknown.contains("tok/s"), "{unknown}");

    state.set_model(session_model("gpt-5", None, Some(380_000)));
    let header = first_line(&state, 120);
    assert!(header.contains("ctx 380k"), "{header}");
    assert!(!header.contains("usage -"), "{header}");
    assert!(!header.contains("tok/s"), "{header}");
    assert!(!header.contains("cache"), "{header}");
    // `/status` reports the same value instead of a placeholder of its own.
    assert!(state.status_text().contains("ctx 380k"));
    assert!(!state.status_text().contains("usage -"));

    // Switching to a model with another resolved window moves the header with it.
    state.set_model(session_model("gpt-5", None, Some(30_400)));
    assert!(first_line(&state, 120).contains("ctx 30.4k"));
}

#[test]
fn header_shows_throughput_only_once_a_sample_is_measured() {
    let mut state = repo_state("gpt-test");
    state.set_model(session_model("gpt-test", None, Some(258_400)));

    // A sample measured during the first response shows before usage arrives.
    observe_rate(&mut state);
    let header = first_line(&state, 120);
    assert!(header.contains("ctx 258.4k · 50.0 tok/s"), "{header}");
    assert!(!header.contains("usage -"), "{header}");
    // `/status` mirrors the header instead of a placeholder of its own.
    assert!(state.status_text().contains("ctx 258.4k · 50.0 tok/s"));
    assert!(!state.status_text().contains("usage -"));

    // Usage without a sample never brings the placeholder back, and without any
    // known window no context segment is claimed.
    let mut unmeasured = repo_state("gpt-test");
    let usage = ModelUsage::new(2_000, 100);
    unmeasured.set_usage(SessionUsage {
        last: usage,
        total: usage,
        context: None,
        compaction: None,
        subagent_total: None,
    });
    let header = first_line(&unmeasured, 120);
    assert!(!header.contains("tok/s"), "{header}");
    assert!(!header.contains("ctx"), "{header}");
    assert!(!unmeasured.status_text().contains("tok/s"));
}

#[test]
fn usage_without_a_window_snapshot_falls_back_to_the_session_context_window() {
    let mut state = repo_state("gpt-test");
    state.set_model(session_model("gpt-test", None, Some(258_400)));
    // Subagent-only usage arrives before the primary model reports its window.
    let subagent = ModelUsage::new(300, 20);
    state.set_usage(SessionUsage {
        total: subagent,
        last: ModelUsage::new(0, 0),
        context: None,
        compaction: None,
        subagent_total: Some(subagent),
    });

    let header = first_line(&state, 120);
    assert!(header.contains("ctx 258.4k"), "{header}");
    assert!(!header.contains("ctx -"), "{header}");
}

#[test]
fn header_keeps_two_spaces_before_telemetry_when_left_content_fills_its_budget() {
    let mut state = TuiState::new(
        "/home/alice/WorkSpace/merry/crates/name-that-is-long".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let last = ModelUsage::with_details(10_000, Some(7_500), 400, None, 10_400);
    state.set_usage(SessionUsage {
        last,
        total: last,
        context: Some(UsageContextWindow {
            resolved_model_window_tokens: 128_000,
            effective_window_tokens: 100_000,
            source: ContextWindowSource::BundledCatalog,
        }),
        compaction: None,
        subagent_total: None,
    });

    // The workspace is compacted to fill its budget, so the right-aligned
    // telemetry must still preserve the two-space minimum gap.
    let layout = build_header_layout_for_state(&state, 60);
    assert_eq!(layout.telemetry_gap, 2);
    assert_eq!(
        layout.telemetry.len(),
        2,
        "context and cache should survive"
    );

    let buffer = render_to_buffer(&state, 60, 12);
    let header = rendered_buffer_text(&buffer);
    let header = header.lines().next().expect("header line should exist");
    assert!(header.contains("ctx 10k/100k"), "{header}");
    assert!(header.contains("cache 75%"), "{header}");
    let rendered_last = (0..60)
        .rev()
        .find(|&x| buffer[(x, 0)].symbol() != " ")
        .expect("header content should render");
    assert_eq!(rendered_last, 58, "{header:?}");
    let (start, _) =
        find_text_position(&buffer, "ctx 10k/100k").expect("context segment should render");
    for offset in [1, 2] {
        assert_eq!(
            buffer[(start - offset, 0)].symbol(),
            " ",
            "offset {offset}: {header:?}"
        );
    }
}

#[test]
fn switching_model_window_discards_stale_usage_context_but_keeps_totals() {
    let last = ModelUsage::with_details(10_000, Some(7_500), 400, None, 10_400);
    let usage = |window: u64| SessionUsage {
        last,
        total: last,
        context: Some(UsageContextWindow {
            resolved_model_window_tokens: window,
            effective_window_tokens: window,
            source: ContextWindowSource::BundledCatalog,
        }),
        compaction: None,
        subagent_total: None,
    };

    let mut state = repo_state("model-a");
    state.set_model(session_model("model-a", None, Some(100_000)));
    state.set_usage(usage(100_000));
    assert!(first_line(&state, 120).contains("ctx 10k/100k"));

    // Live switch: the last request belongs to the old window, so the ratio is
    // dropped while the token totals remain.
    state.set_model(session_model("model-b", None, Some(30_400)));
    let header = first_line(&state, 120);
    assert!(header.contains("ctx 30.4k"), "{header}");
    assert!(!header.contains("ctx 10k/100k"), "{header}");
    let status = state.status_text();
    assert!(status.contains("last in 10k out 400"), "{status}");
    assert!(status.contains("total 10.4k tok"), "{status}");
    assert!(!status.contains("ctx 10k/100k"), "{status}");

    // Resume hydration order: the model identity is applied before the stored
    // usage, so the explicit check clears the mismatched snapshot too.
    let mut resumed = repo_state("model-b");
    resumed.set_model(session_model("model-b", None, Some(30_400)));
    resumed.set_usage(usage(100_000));
    resumed.invalidate_usage_context_if_window_mismatch();
    assert!(first_line(&resumed, 120).contains("ctx 30.4k"));

    // Switching between models that share a window keeps the last-request ratio.
    let mut same_window = repo_state("model-a");
    same_window.set_model(session_model("model-a", None, Some(100_000)));
    same_window.set_usage(usage(100_000));
    same_window.set_model(session_model("model-a-alias", None, Some(100_000)));
    assert!(first_line(&same_window, 120).contains("ctx 10k/100k"));

    // An unresolved session window does not mean the model changed, so the
    // runtime-reported snapshot stays.
    let mut unresolved = repo_state("model-a");
    unresolved.set_usage(usage(100_000));
    unresolved.invalidate_usage_context_if_window_mismatch();
    assert!(first_line(&unresolved, 120).contains("ctx 10k/100k"));
}

#[test]
fn header_keeps_the_compaction_marker_when_usage_has_no_window_snapshot() {
    let last = ModelUsage::new(10_000, 400);
    let compaction = Some(CompactionUsageWindow {
        auto_compaction_enabled: false,
        dynamic_body_estimated_tokens: 0,
        body_budget_tokens: 90_000,
        compact_at_tokens: 76_500,
    });

    // A live switch to a model with another window drops the last request's
    // snapshot; the header then leads with the same text as `/status`.
    let mut switched = repo_state("model-a");
    switched.set_model(session_model("model-a", None, Some(100_000)));
    switched.set_usage(SessionUsage {
        last,
        total: last,
        context: Some(UsageContextWindow {
            resolved_model_window_tokens: 100_000,
            effective_window_tokens: 100_000,
            source: ContextWindowSource::BundledCatalog,
        }),
        compaction,
        subagent_total: None,
    });
    switched.set_model(session_model("model-b", None, Some(30_400)));
    let header = first_line(&switched, 120);
    assert!(header.contains("ctx 30.4k · compact off"), "{header}");
    assert!(switched.status_text().contains("ctx 30.4k · compact off"));

    // With no window known at all the marker still shows, on its own.
    let mut no_window = repo_state("model-b");
    no_window.set_usage(SessionUsage {
        last,
        total: last,
        context: None,
        compaction,
        subagent_total: None,
    });
    let header = first_line(&no_window, 120);
    assert!(header.contains("compact off"), "{header}");
    assert!(!header.contains("ctx"), "{header}");
}

#[test]
fn status_usage_marks_unknown_usage_and_omits_an_unknown_context_ratio() {
    let fresh = repo_state("gpt-test");
    let status = fresh.status_text();
    assert!(status.contains("unknown"), "{status}");
    assert!(!status.contains("usage -"), "{status}");

    let mut usage_without_window = repo_state("gpt-test");
    let last = ModelUsage::new(2_000, 100);
    usage_without_window.set_usage(SessionUsage {
        last,
        total: last,
        context: None,
        compaction: None,
        subagent_total: None,
    });
    let status = usage_without_window.status_text();
    assert!(status.contains("last in 2k out 100"), "{status}");
    assert!(!status.contains("ctx -"), "{status}");
    assert!(!status.contains(" | last in"), "{status}");
}
