use merry::events::{ModelOutputRate, RuntimeEvent};

/// Presentation of the last measurable runtime-owned throughput sample.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OutputRate {
    last_measurable_sample: Option<ModelOutputRate>,
}

impl OutputRate {
    pub(crate) fn observe(&mut self, event: &RuntimeEvent) {
        let RuntimeEvent::ModelOutputRateUpdated {
            rate: Some(rate), ..
        } = event
        else {
            return;
        };
        self.observe_sample(*rate);
    }

    pub(crate) fn observe_sample(&mut self, rate: ModelOutputRate) {
        if rate.tokens_per_second().is_some() || self.last_measurable_sample.is_none() {
            self.last_measurable_sample = Some(rate);
        }
    }

    /// Label of the last measurable sample; `None` until one has been observed.
    pub(crate) fn measured_label(&self) -> Option<String> {
        let sample = self.last_measurable_sample?;
        let rate = sample.tokens_per_second()?;
        let prefix = if sample.is_estimated() { "≈" } else { "" };
        Some(format!("{prefix}{rate:.1} tok/s"))
    }
}
