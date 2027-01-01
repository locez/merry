//! Repeated-failure (doom-loop) detection and circuit-breaking for [`super::actor::AgentActor`].

use crate::FINAL_OUTPUT_TOOL_NAME;
use merry_core::{
    ErrorInfo, PendingToolCall, RuntimeJournalEvent, RuntimeJournalPayload as Payload,
    TOOL_CANCELLED_BY_USER_CODE as USER_CANCEL, ToolCallId, ToolCallResult,
    ToolCallResultStatus as Status, ToolName,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};

/// Tracks consecutive failing tool calls in one turn to nudge or circuit-break loops.
#[derive(Debug, Default)]
pub(crate) struct LoopGuard {
    nudge: Option<u32>,
    abort: Option<u32>,
    pending: HashMap<ToolCallId, (ToolName, u64)>,
    identical: Option<(ToolName, u64, String, u32)>,
    same_tool: Option<(ToolName, String, u32)>,
    nudged: bool,
}

impl LoopGuard {
    pub(crate) fn from_config(config: &super::AgentConfig) -> Self {
        Self {
            nudge: config.doom_loop_nudge_threshold.filter(|&n| n > 0),
            abort: config.doom_loop_abort_threshold.filter(|&n| n > 0),
            ..Self::default()
        }
    }

    pub(crate) fn reset(&mut self) {
        self.pending.clear();
        (self.identical, self.same_tool, self.nudged) = (None, None, false);
    }

    pub(crate) fn observe_journal_events(&mut self, events: &[RuntimeJournalEvent]) {
        for ev in events {
            match &ev.payload {
                Payload::ToolCallPending { call } => self.track(std::slice::from_ref(call)),
                Payload::ToolCallBatchPending { batch } => self.track(batch.calls()),
                Payload::ToolCallResolved { result } => self.record(result),
                _ => {}
            }
        }
    }

    fn track(&mut self, calls: &[PendingToolCall]) {
        for c in calls {
            if c.name().as_str() != FINAL_OUTPUT_TOOL_NAME {
                let (mut h, id, name) = (DefaultHasher::new(), c.id().clone(), c.name().clone());
                hash_map(&mut h, c.arguments().as_object());
                self.pending.insert(id, (name, h.finish()));
            }
        }
    }

    fn record(&mut self, res: &ToolCallResult) {
        let Some((tool, hash)) = self.pending.remove(res.call_id()) else {
            return;
        };
        if res.status() == Status::Succeeded {
            return (self.identical, self.same_tool, self.nudged) = (None, None, false);
        }
        let code = res.diagnostic().map_or("tool_failed", ErrorInfo::code);
        if [USER_CANCEL, "tool_execution_cancelled", "tool_abandoned"].contains(&code) {
            return;
        }
        match &mut self.identical {
            Some((t, h, c, n)) if *t == tool && *h == hash && c == code => *n += 1,
            slot => *slot = Some((tool.clone(), hash, code.to_owned(), 1)),
        }
        match &mut self.same_tool {
            Some((t, last, n)) if *t == tool => (*last, *n) = (code.to_owned(), *n + 1),
            slot => (*slot, self.nudged) = (Some((tool, code.to_owned(), 1)), false),
        }
    }

    /// Evaluates failure streaks: `Err` trips abort, `Ok(Some)` emits one nudge.
    pub(crate) fn evaluate_after_tools(&mut self) -> Result<Option<String>, ErrorInfo> {
        if let Some(msg) = self.abort.and_then(|l| self.breach(l)) {
            return Err(ErrorInfo::new("doom_loop_detected", &msg).expect("valid static code"));
        }
        let msg = (!self.nudged)
            .then(|| self.nudge.and_then(|l| self.breach(l)))
            .flatten();
        Ok(msg.map(|m| {
            self.nudged = true;
            format!("Repeated tool failure: {m}. Stop repeating failing calls; inspect the error, change arguments or strategy, or ask the user.")
        }))
    }

    fn breach(&self, lim: u32) -> Option<String> {
        if let Some((t, _, c, n)) = self.identical.as_ref().filter(|x| x.3 >= lim) {
            return Some(format!("`{t}` failed {n}x with identical args ({c})"));
        }
        let (t, c, n) = self.same_tool.as_ref().filter(|x| x.2 >= lim)?;
        Some(format!("`{t}` failed {n}x consecutively ({c})"))
    }
}

fn hash_map(h: &mut impl Hasher, map: &Map<String, Value>) {
    (5u8, map.len()).hash(h);
    for (k, v) in BTreeMap::from_iter(map) {
        k.hash(h);
        hash_json(h, v);
    }
}

fn hash_json(h: &mut impl Hasher, value: &Value) {
    match value {
        Value::Array(items) => {
            (4u8, items.len()).hash(h);
            items.iter().for_each(|i| hash_json(h, i));
        }
        Value::Object(map) => hash_map(h, map),
        other => other.to_string().hash(h),
    }
}
