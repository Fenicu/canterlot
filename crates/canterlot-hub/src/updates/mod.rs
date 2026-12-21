//! Новые выпуски canterlot: хаб сам узнаёт о них на GitHub, хранит последний и отдаёт PWA.
//!
//! Только compose-установки: у остальных свой способ обновления, и в сеть за них хаб не
//! ходит. Выключатель — `CANTERLOT_RELEASE_CHECK=off` в `.env`, он попадает сюда через
//! `hub.toml`, который пишет `bootstrap`.
//!
//! Кнопка обновления говорит с отдельным контейнером-обновлялкой по unix-сокету; пока
//! владелец не включил `compose.updater.yaml`, сокета нет и кнопки нет.

pub mod discovery;
pub mod updater_client;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

pub use discovery::{ApplyError, Checker, ManualError, Outcome};
pub use updater_client::{ApplyOutcome, ClientError, SOCKET_PATH};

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

/// Запись хода обновления (схема 1) — ровно те поля, что отдаёт `/status` обновлялки.
/// Незнакомое состояние и лишние поля читаются терпимо: запись новее этой версии хаба
/// показывается как есть, а не теряется.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunView {
    /// Версия схемы записи; у записей без неё — 1.
    #[serde(default = "default_schema")]
    pub schema: u32,
    /// Номер хода.
    pub id: String,
    /// Установленная версия на момент заявки.
    pub from: String,
    /// Целевая версия обновления.
    pub target: String,
    /// Идентификатор заявки, по которому хаб связал ход со своим ключом.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Ревизия записи хода; растёт при изменении записи.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Состояние хода; незнакомое значение отдаётся как есть.
    pub state: String,
    /// Контейнер helper, если обновлялка уже его запустила.
    #[serde(default)]
    pub helper: Option<String>,
    /// Шаги хода: короткие строки обновлялки, не журнал и не вывод CLI.
    #[serde(default)]
    pub steps: Vec<RunStepView>,
    /// Итог: `done`, `restored` или `failed`.
    #[serde(default)]
    pub outcome: Option<String>,
    /// Машинный код причины отказа или сбоя; незнакомый отдаётся как есть. Известные:
    /// `pull_failed`, `timeout`, `helper_lost`, `restore_failed`, `file_missing`,
    /// `hub_unhealthy`, `service_failed`, `init_not_started`, `init_exit_3`, `init_failed`
    /// и коды отказа обновлялки.
    #[schema(example = "pull_failed")]
    #[serde(default)]
    pub error_code: Option<String>,
    /// Цель отказала после точки невозврата: автоматического отката не будет.
    #[serde(default)]
    pub sticky_no_restore: bool,
    /// Начало хода, RFC 3339.
    pub started_at: String,
    /// Конец хода, RFC 3339; `null`, пока ход идёт.
    #[serde(default)]
    pub finished_at: Option<String>,
}

/// Шаг хода обновления: когда и что сделала обновлялка.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunStepView {
    /// Время шага, RFC 3339.
    pub at: String,
    /// Короткая строка шага обновлялки; журнал CLI сюда не попадает.
    pub text: String,
}

fn default_schema() -> u32 {
    1
}

/// Состояние обновлялки. Пока связи с ней нет, кнопки нет.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct UpdaterView {
    pub available: bool,
    /// Почему кнопки нет; `not_enabled` — обновлялка не включена в `COMPOSE_FILE`.
    pub reason: Option<String>,
    /// Запись хода обновления из обновлялки; `null`, пока связи с ней нет.
    pub run: Option<RunView>,
    /// Ревизия последней записи обновлялки; отсутствует у старой обновлялки.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Текущая активная операция, если она идёт.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<RunView>,
    /// Последняя завершённая операция, сохранённая рядом с текущей.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<RunView>,
    /// Время снимка обновлялки по серверу, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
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
    /// Сколько сессий идёт: их прервёт остановка стека при обновлении.
    pub running_sessions: u32,
    pub updater: UpdaterView,
}

/// Адресное состояние заявки обновления по её `request_id` (или подтверждённому `run_id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ApplyStateView {
    /// Идентификатор заявки; `null` у старой записи только с `run_id`.
    pub request_id: Option<String>,
    /// Неизменная цель исходной заявки; `null` у старой записи без намерения.
    pub version: Option<String>,
    /// Ревизия наблюдённого хода именно этой заявки; чужая ревизия не подставляется.
    pub revision: Option<u64>,
    /// Состояние связи: `reserved`, `refused`, `dispatching`, `pending`, `confirmed` или `ambiguous`.
    pub state: String,
    /// Подтверждённый номер хода; `null`, пока связь не подтверждена.
    pub run_id: Option<String>,
    /// Номер хода, выделенный при регистрации заявки, в том числе до подтверждения.
    pub reserved_run_id: Option<String>,
    /// Активный ход именно этой заявки, если он наблюдён.
    pub current: Option<RunView>,
    /// Последний завершённый ход именно этой заявки, если он наблюдён.
    pub last: Option<RunView>,
    /// Время записи заявки на хабе, RFC 3339.
    pub requested_at: String,
    /// Время этого чтения на хабе, RFC 3339.
    pub observed_at: String,
    /// Оценка ожидания по монотонной шкале того же процесса; `null`, если интервал неизвестен.
    pub elapsed_seconds: Option<u64>,
    /// Источник оценки: `hub_monotonic` или `unknown`.
    pub elapsed_source: String,
}

/// Тело `POST /api/v1/hub-release/apply`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyBody {
    /// Целевая версия; должна совпадать с последним известным выпуском.
    pub version: String,
}

/// Ответ `POST /api/v1/hub-release/apply`: заведённый ход обновления.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ApplyView {
    pub run_id: String,
}
