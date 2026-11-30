use crate::process::{ProcessActionIntent, ProcessEnvPolicy};

#[cfg(feature = "bash-ast")]
mod bash_ast;
mod classification;
mod contracts;
mod output;

fn intent() -> ProcessActionIntent {
    ProcessActionIntent::new(
        vec!["cargo".to_owned(), "test".to_owned()],
        Some("crates/merry-runtime".to_owned()),
        ProcessEnvPolicy::empty(),
        Some("stdin text".to_owned()),
        1024,
        2048,
    )
    .expect("valid process intent")
}
