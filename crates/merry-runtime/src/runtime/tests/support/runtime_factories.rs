use crate::runtime::{
    Runtime,
    tests::support::{
        common::{model_configs_with_primary, runtime_inner_with, session_id},
        model_provider::RecordingModelProvider,
    },
};
use std::{num::NonZeroUsize, sync::Arc};

pub(in crate::runtime::tests) fn runtime_with_provider(
    session: &str,
    provider: RecordingModelProvider,
) -> Runtime {
    Runtime {
        inner: Arc::new(runtime_inner_with(
            session_id(session),
            NonZeroUsize::new(16).expect("non-zero buffer"),
            model_configs_with_primary(provider),
        )),
    }
}
