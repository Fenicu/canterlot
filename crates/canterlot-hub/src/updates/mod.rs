//! Новые выпуски canterlot: хаб сам узнаёт о них на GitHub, хранит последний и отдаёт PWA.
//!
//! Только compose-установки: у остальных свой способ обновления, и в сеть за них хаб не
//! ходит. Выключатель — `CANTERLOT_RELEASE_CHECK=off` в `.env`, он попадает сюда через
//! `hub.toml`, который пишет `bootstrap`.

pub mod discovery;

use serde::Serialize;
use utoipa::ToSchema;

pub use discovery::{Checker, ManualError, Outcome};

/// Последний выпуск, о котором стоит сказать владельцу.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct LatestRelease {
    /// Версия без `v`, как в заголовке `compose.yaml`.
    pub version: String,
    /// Публикация выпуска, RFC 3339.
    pub published_at: String,
    /// Заметки выпуска без хвоста «Файлы», Markdown, не больше 32 КиБ.
    pub notes_markdown: String,
}

/// Состояние обновлялки. Пока связи с ней нет, кнопки нет.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct UpdaterView {
    pub available: bool,
    /// Почему кнопки нет; `not_enabled` — обновлялка не включена в `COMPOSE_FILE`.
    pub reason: Option<String>,
    /// Запись хода обновления из обновлялки; `null`, пока связи с ней нет.
    #[schema(value_type = Option<Object>)]
    pub run: Option<serde_json::Value>,
}

/// Ответ `GET /api/v1/hub-release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct UpdatesView {
    /// Версия этого хаба.
    pub current: String,
    /// `on` — хаб проверяет выпуски, `off` — нет.
    pub check: String,
    /// Выпуск новее текущего; `null` — ещё не узнали или выпуск не готов.
    pub latest: Option<LatestRelease>,
    /// Время последней попытки проверки, RFC 3339.
    pub checked_at: Option<String>,
    /// Код последней неудачной проверки; удачная его стирает.
    pub check_error: Option<String>,
    pub updater: UpdaterView,
}
