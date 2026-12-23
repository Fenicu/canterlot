//! Нативное исполнение подготовленного профиля Pi без управляемой проекции.
//!
//! Режим хранит точную привязку и конфигурацию на всё время жизни дочернего
//! процесса, но не удерживает замок профиля на простое: локальная сверка
//! берётся заново перед каждым действием.

use crate::config::WorkerConfig;
use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use std::{ffi::OsString, sync::Arc};

pub(crate) struct NativeGoMode {
    #[allow(dead_code)]
    config: Arc<WorkerConfig>,
    #[allow(dead_code)]
    binding: GoNativeExecutionBinding,
    #[allow(dead_code)]
    inherited_env: Option<Vec<(OsString, OsString)>>,
}

impl NativeGoMode {
    pub(crate) fn new(config: Arc<WorkerConfig>, binding: GoNativeExecutionBinding) -> Self {
        Self {
            config,
            binding,
            inherited_env: None,
        }
    }

    pub(crate) fn set_inherited_env(&mut self, env: Vec<(OsString, OsString)>) {
        self.inherited_env = Some(env);
    }
}
