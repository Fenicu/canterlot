//! Нативный профиль OpenCode Go: пока закрытый шов запуска без побочных действий.

use std::{ffi::OsString, path::PathBuf, sync::Arc};

use canterlot_proto::worker::v1::GoNativeExecutionBinding;

use crate::config::WorkerConfig;

#[allow(dead_code)]
pub(super) struct NativeGoProfile {
    config: Arc<WorkerConfig>,
    binding: GoNativeExecutionBinding,
    inherited_env: Option<Vec<(OsString, OsString)>>,
    root: Option<PathBuf>,
}

#[allow(dead_code)]
impl NativeGoProfile {
    pub(super) fn new(
        config: Arc<WorkerConfig>,
        binding: GoNativeExecutionBinding,
        inherited_env: Option<Vec<(OsString, OsString)>>,
    ) -> Self {
        Self {
            config,
            binding,
            inherited_env,
            root: None,
        }
    }
}
