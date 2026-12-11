use super::source;
use crate::tui::{
    keymap::Keymap, output_rate::OutputRate, projector::TuiProjector, render::render_to_text,
    state::TuiState, theme::TuiTheme,
};
use merry::events::{
    ContextWindowSource, ModelOutputRate, ModelUsage, OutputTimingQuality, OutputTokenSource,
    RuntimeEvent, SessionUsage, UsageContextWindow,
};
use std::time::Duration;

fn rate_event(tokens: u64, seconds: u64, estimated: bool) -> RuntimeEvent {
    RuntimeEvent::ModelOutputRateUpdated {
        rate: Some(ModelOutputRate::new(
            tokens,
            Duration::from_secs(seconds),
            if estimated {
                OutputTokenSource::Estimated
            } else {
                OutputTokenSource::ProviderUsage
            },
        )),
        source: source(),
    }
}

#[test]
fn output_rate_formats_estimates_actuals_zero_bounds_and_retains_last_valid_sample() {
    let mut rate = OutputRate::default();
    assert_eq!(rate.measured_label(), None);

    rate.observe(&rate_event(100, 0, false));
    assert_eq!(rate.measured_label(), None);

    rate.observe(&rate_event(0, 2, false));
    assert_eq!(rate.measured_label().as_deref(), Some("0.0 tok/s"));

    rate.observe(&rate_event(400, 8, true));
    assert_eq!(rate.measured_label().as_deref(), Some("≈50.0 tok/s"));

    rate.observe(&rate_event(2_400, 8, false));
    assert_eq!(rate.measured_label().as_deref(), Some("300.0 tok/s"));

    // Resetting or receiving an unmeasurable sample retains the last measurable rate.
    rate.observe(&RuntimeEvent::ModelOutputRateUpdated {
        rate: None,
        source: source(),
    });
    rate.observe(&rate_event(50, 0, true));
    assert_eq!(rate.measured_label().as_deref(), Some("300.0 tok/s"));

    // Timing limitations (partial / consumer-limited) render as estimates.
    for quality in [
        OutputTimingQuality::PartialOutput,
        OutputTimingQuality::ConsumerLimited,
    ] {
        rate.observe(&RuntimeEvent::ModelOutputRateUpdated {
            rate: Some(
                ModelOutputRate::new(
                    100,
                    Duration::from_secs(2),
                    OutputTokenSource::ProviderUsage,
                )
                .with_timing_quality(quality),
            ),
            source: source(),
        });
        assert_eq!(rate.measured_label().as_deref(), Some("≈50.0 tok/s"));
    }
}

#[test]
fn header_shows_output_rate_and_preserves_context_on_narrow_screens() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    projector.apply(RuntimeEvent::StepStarted { source: source() }, &mut state);
    projector.apply(rate_event(100, 2, false), &mut state);
    projector.apply(
        RuntimeEvent::UsageUpdated {
            usage: SessionUsage {
                total: ModelUsage::new(20_800, 100),
                last: ModelUsage::new(20_800, 100),
                context: Some(UsageContextWindow {
                    resolved_model_window_tokens: 272_000,
                    effective_window_tokens: 258_400,
                    source: ContextWindowSource::Fallback,
                }),
                compaction: None,
                subagent_total: None,
            },
            source: source(),
        },
        &mut state,
    );
    for width in [160, 72] {
        let rendered = render_to_text(&state, width, 16);
        assert!(rendered.contains("50.0 tok/s"));
        assert!(rendered.contains("ctx 20.8k/258.4k"));
    }
    let narrow = render_to_text(&state, 48, 16);
    assert!(narrow.contains("ctx 20.8k/258.4k"));
    assert!(!narrow.contains("50.0 tok/s"));
    assert!(
        state
            .status_text()
            .contains("last in 20.8k out 100 | total 20.9k tok")
    );
}
