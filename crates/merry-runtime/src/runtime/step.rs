use super::{Runtime, RuntimeInner, journal_emission::*, provider_step};
use crate::{
    RuntimeError, RuntimeModelRole,
    events::{
        ActiveStepPermit, RuntimeJournalEventBatch, RuntimeJournalEventStream,
        runtime_rate_update_channel,
    },
    step::{StepContext, StepInput},
};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::Instrument;

struct StepEventSenders {
    journal: mpsc::Sender<RuntimeJournalEventBatch>,
    rate: crate::events::RuntimeRateUpdateSender,
}

impl Runtime {
    pub(crate) fn step_with_active_permit(
        &self,
        input: StepInput,
        context: StepContext,
        active_permit: ActiveStepPermit,
        length_recovery: Option<provider_step::LengthRecoveryTx>,
    ) -> Result<RuntimeJournalEventStream, RuntimeError> {
        let (
            parent_token,
            generation_config,
            final_output_contract,
            resolved_final_output,
            compaction_user_context,
        ) = context.into_parts();
        let resolved_final_output = match (resolved_final_output, final_output_contract) {
            (Some(resolved), _) => Some(resolved),
            (None, Some(contract)) => Some(self.inner.resolve_final_output_contract(&contract)?),
            (None, None) => None,
        };
        if self
            .inner
            .models
            .set_live_generation_config(generation_config.clone())
        {
            self.inner.models.bump_settings_epoch();
        }
        let step_token = parent_token.child_token();
        let producer_token = step_token.clone();
        let (sender, receiver) = mpsc::channel(self.inner.event_buffer_size.get());
        let (rate_sender, rate_receiver) = runtime_rate_update_channel();
        let inner = Arc::clone(&self.inner);
        let producer_span = tracing::debug_span!(
            "runtime.step",
            session_id = self.inner.session_id.as_str(),
            event_buffer_size = self.inner.event_buffer_size.get(),
            provider_configured = self.inner.models.has_primary(),
            max_output_tokens = ?generation_config.max_output_tokens(),
            allow_parallel_tool_calls = generation_config.allow_parallel_tool_calls(),
        );

        let producer_context = {
            let mut ctx = StepContext::new(producer_token)
                .with_generation_config(generation_config.clone())
                .with_compaction_user_context(compaction_user_context);
            if let Some(resolved) = resolved_final_output {
                ctx = ctx.with_resolved_final_output(resolved);
            }
            ctx
        };
        let producer_handle = tokio::spawn(
            async move {
                run_step(
                    inner,
                    StepEventSenders {
                        journal: sender,
                        rate: rate_sender,
                    },
                    input,
                    producer_context,
                    active_permit,
                    length_recovery,
                )
                .await;
            }
            .instrument(producer_span),
        );

        Ok(RuntimeJournalEventStream::new(
            ReceiverStream::new(receiver),
            rate_receiver,
            step_token,
            producer_handle,
        ))
    }
}

async fn run_step(
    inner: Arc<RuntimeInner>,
    event_senders: StepEventSenders,
    input: StepInput,
    context: StepContext,
    active_permit: ActiveStepPermit,
    length_recovery: Option<provider_step::LengthRecoveryTx>,
) {
    let (token, generation_config, _, resolved_final_output, compaction_user_context) =
        context.into_parts();
    let StepEventSenders {
        journal: sender,
        rate,
    } = event_senders;
    tracing::debug!(category = "started", "runtime step started");

    if token.is_cancelled() {
        tracing::debug!(category = "pre_cancelled", "runtime step pre-cancelled");
        let _ = send_cancelled_event(&inner, &sender).await;
        return;
    }

    if !send_normal_event(&inner, &sender, &token, |session| {
        session.record_session_started_if_needed()
    })
    .await
    {
        tracing::debug!(
            category = "session_start_not_sent",
            "runtime session-start event not sent"
        );
        let _ = send_cancelled_if_requested(&inner, &sender, &token).await;
        return;
    }

    if token.is_cancelled() {
        let _ = send_cancelled_event(&inner, &sender).await;
        return;
    }

    let Some(step_started) = send_step_started_event(&inner, &sender, &rate, &token).await else {
        let _ = send_cancelled_if_requested(&inner, &sender, &token).await;
        return;
    };

    if token.is_cancelled() {
        let _ = send_cancelled_event(&inner, &sender).await;
        return;
    }

    let Some(provider_config) = inner.model_config(RuntimeModelRole::Primary).await else {
        tracing::debug!(
            category = "no_provider_completion",
            "runtime step completing without provider"
        );
        if !send_normal_event(&inner, &sender, &token, |session| {
            Some(session.record_step_completed())
        })
        .await
        {
            let _ = send_cancelled_if_requested(&inner, &sender, &token).await;
        }
        return;
    };

    tracing::debug!(
        category = "provider_path_entered",
        "runtime provider path entered"
    );
    provider_step::run_provider_step(
        &inner,
        &sender,
        provider_step::ProviderStepControl::new(
            &token,
            &active_permit,
            &rate,
            step_started.sequence,
            compaction_user_context,
            length_recovery,
        ),
        input,
        generation_config,
        resolved_final_output,
        provider_config,
    )
    .await;
}
