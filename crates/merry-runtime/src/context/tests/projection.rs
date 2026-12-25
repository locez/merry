use crate::{
    CompactedCheckpoint, ContextCompiler, ContextEntry, ContextSummary, SessionContextSnapshot,
};

#[test]
fn compacted_checkpoint_renders_before_summaries() {
    let checkpoint = CompactedCheckpoint::new("Checkpoint context.").expect("valid");
    let summary = ContextEntry::summary(
        ContextSummary::new("summary-a", "Summary projection.").expect("summary fields are valid"),
    );
    let snapshot = SessionContextSnapshot::new(vec![summary], Some(checkpoint));

    let compiled = ContextCompiler::new()
        .compile(&snapshot)
        .expect("context compiles")
        .to_snapshot();

    assert!(
        compiled.starts_with(
            "compacted-checkpoint:\nguidance:This summary is the record of the turns that were removed."
        ),
        "compacted checkpoint should render before summary sections"
    );
    assert!(
        compiled.contains("\ntext:Checkpoint context.\nsummary:summary-a"),
        "checkpoint text should still render before summary sections"
    );
}
