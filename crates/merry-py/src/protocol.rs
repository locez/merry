//! Strict provider-neutral JSON conversion at the Python boundary.
//!
//! Delegates to [`merry::binding::wire`] so Python and UniFFI share one
//! authoritative serialization contract.

pub(crate) use merry::binding::wire::{
    compaction_outcome_to_json, interactive_input_item_to_json, interactive_input_snapshot_to_json,
    media_summaries_to_json, media_summary_to_json, message_to_json, parse_batch_id,
    parse_ephemeral_turn_context, parse_hook_decision, parse_hook_invocation_id,
    parse_hook_subscriptions, parse_input_schema, parse_structured_output_config,
    parse_tool_results, run_result_to_json, submission_to_json,
};
