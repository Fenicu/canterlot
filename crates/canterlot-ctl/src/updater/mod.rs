//! Обновление compose-установки: запись прогона, проверки, сокет и helper.

pub mod api;
pub mod docker;
pub mod helper;
pub mod preflight;
pub mod record;
pub mod serve;

pub use serve::{ApplyAccepted, Config, Serve, StatusView};

/// Версия схемы записи и argv helper — контракт между старым и новым `serve`.
pub const SCHEMA: u32 = record::SCHEMA;
/// Каталог состояния внутри helper-контейнера.
pub const HELPER_STATE: &str = "/state";
/// Группа хаба: сокет доступен ему и только ему.
pub const HUB_GID: u32 = 980;
/// Метки helper: по ним уборка отличает свои контейнеры от чужих.
pub const HELPER_PROJECT_LABEL: &str = "io.github.fenicu.canterlot.update-project";
pub const HELPER_RUN_LABEL: &str = "io.github.fenicu.canterlot.update-run";
/// Файлы выпуска, которые обновление заменяет в каталоге установки.
pub const RELEASE_FILES: [&str; 4] = [
    "compose.yaml",
    "compose.grpc.yaml",
    "compose.sandbox.yaml",
    "compose.updater.yaml",
];
