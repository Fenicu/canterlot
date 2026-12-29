use crate::containment::{Containment, ContainmentError};
use canterlot_proto::goals::GoalState;
use canterlot_proto::requests::{AnswerValue, DecisionPayload, PermissionBehavior};
use canterlot_proto::worker::v1::LimitWindow as ProtoLimitWindow;
use canterlot_proto::worker::v1::{
    RequestSessionCatalog, SessionCatalogReply, SessionCatalogStatus,
};
use std::{fmt, path::PathBuf, time::Duration};
use uuid::Uuid;

pub mod canterlot_mcp;
pub mod claude_code;
pub mod cli_version;
pub mod codex;
pub(crate) mod dil_guidance;
pub mod frame_names;
pub mod held_tool;
pub(crate) mod inline_next_guidance;
pub mod jsonrpc;
pub mod labels;
pub mod limit_note;
pub mod opencode;
pub mod pi;
pub mod retry;
#[cfg(feature = "synthetic-adapter")]
pub mod synthetic;
#[cfg(feature = "synthetic-adapter")]
pub mod synthetic_cli;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Support {
    Supported,
    Unsupported,
    Unavailable(&'static str),
}
#[derive(Clone, Debug)]
pub struct Capabilities {
    pub streaming: Support,
    pub resume: Support,
    pub interrupt: Support,
    pub approvals: Support,
    pub questions: Support,
    pub background_work: Support,
    pub interrupt_keeps_process: bool,
}
#[derive(Clone)]
pub struct StartSpec {
    pub execution_id: Uuid,
    pub generation: u64,
    pub workdir: PathBuf,
    pub native_conversation_id: Option<String>,
    pub profile: String,
    pub model: String,
    pub effort: String,
    pub permission_mode: String,
    pub instructions: InstructionSpec,
    /// Делегированная сессия: ни один MCP-сервер владельца не грузится, остаётся только canterlot.
    pub isolate_mcp: bool,
    /// Подсказки следующего сообщения: только Claude Code, только если хаб их включил.
    pub prompt_suggestions: bool,
    /// Действующая ревизия согласия на подсказку в основном ответе для Pi, Codex и
    /// OpenCode; ноль — инструкции нет.
    pub inline_suggestion_revision: u64,
    /// Владелец выключил встроенную автопамять Claude Code (действует в режиме «как у владельца»).
    pub disable_claude_auto_memory: bool,
    /// Боковой чат: стартовать форком из нативной сессии родителя, а не resume/созданием.
    /// `None` — обычный запуск; неизвестное или отсутствующее поле у старого хаба — то же самое.
    pub fork: Option<ForkSpec>,
}

/// Форк родной сессии: боковой чат или нативная ветка.
#[derive(Clone)]
pub struct ForkSpec {
    pub parent_native_id: String,
    /// Профиль MCP canterlot `"side"`: только мост разрешений и вопросов.
    pub side_mcp: bool,
    /// Точка разреза нативной ветки: `parentUuid` у Claude Code, `turnId` у Codex.
    /// `None` у бокового чата и обычного форка без разреза.
    pub cut: Option<String>,
}

impl ForkSpec {
    /// Нативная ветка «Ветка отсюда»: форк с точкой разреза, не боковой чат.
    pub fn is_branch(&self) -> bool {
        self.cut.is_some()
    }
}
#[derive(Debug)]
pub struct Started {
    pub native_conversation_id: String,
    pub cli_pid: u32,
    pub cli_start_ticks: u64,
    /// Запуск был свежим форком (первый старт или перефорк при невозможном resume):
    /// хаб показывает «Начато заново от свежей копии сессии».
    pub fresh_fork: bool,
}
pub struct Transmission {
    pub command_id: Uuid,
    pub attempt: u32,
    pub text: String,
    pub files: Vec<LocalFile>,
    pub settings: Option<SettingsChange>,
}
impl fmt::Debug for Transmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transmission")
            .field("command_id", &self.command_id)
            .field("attempt", &self.attempt)
            .field("text_bytes", &self.text.len())
            .finish()
    }
}
#[derive(Debug)]
pub struct Proof {
    pub command_id: Uuid,
    pub kind: &'static str,
}

/// Одноразовое типизированное доказательство устоявшегося хода для поздней
/// точки разреза (`RunFinished.resolved_fork_cut`, #107). Адаптеры Pi и
/// OpenCode собирают его из своих захватов (#258/#259); сопровождение
/// потребляет ровно один раз на завершение хода и публикует манифест #250.
/// Единицы полей жёсткие: `transmitted_sha256` — SHA-256 байтов именно
/// обычного переданного текста (не сериализованного тела запроса и не
/// типизированного отпечатка записи), `before`/`through` — дайджесты и
/// счётчики нативных записей префикса харнесса (не счётчики вводов хаба).
/// Сырой текст, тела снимков и пути сюда не попадают: пути и родной
/// идентификатор представлены только своими SHA-256, а родной идентификатор
/// сессии отдельно нужен точке разреза хаба как есть.
pub struct LateSettledEvidence {
    pub harness: crate::native_checkpoint::NativeCheckpointHarness,
    pub execution_id: Uuid,
    pub generation: u64,
    pub command_id: Uuid,
    pub attempt: u32,
    /// Родная сессия хода как строка в точности так, как её назвал `Started`
    /// адаптера (хаб сверяет побайтно): у OpenCode это идентификатор сессии,
    /// у Pi — строка закреплённого файла сессии из привязки запуска. Она же
    /// уйдёт в `ForkCut`, а в манифест — только её отпечаток. У Pi это не
    /// заголовок JSONL и не путь из кадра CLI.
    pub native_session_id: String,
    /// Процесс, отдавший ход: номер и тики старта из собственного запуска
    /// адаптера, а не из кадра CLI.
    pub pid: u32,
    pub start_ticks: u64,
    /// SHA-256 канонического нативного хранилища и рабочего каталога.
    pub store_sha256: [u8; 32],
    pub cwd_sha256: [u8; 32],
    /// SHA-256 байтов обычного текста именно переданного ввода.
    pub transmitted_sha256: [u8; 32],
    /// SHA-256 родного якоря пользовательского сообщения.
    pub anchor_sha256: [u8; 32],
    pub before_sha256: [u8; 32],
    pub before_count: u64,
    pub through_sha256: [u8; 32],
    pub through_count: u64,
    /// Сессия создана этим запуском (Pi: обязательно; OpenCode: свежая пустая
    /// либо доказанно устоявшийся префикс до передачи).
    pub fresh: bool,
}

impl fmt::Debug for LateSettledEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LateSettledEvidence")
            .field("harness", &self.harness.code())
            .field("attempt", &self.attempt)
            .field("generation", &self.generation)
            .field("before_count", &self.before_count)
            .field("through_count", &self.through_count)
            .finish_non_exhaustive()
    }
}
#[derive(Debug)]
pub enum TransmitOutcome {
    Accepted(Proof),
    Rejected(String),
    Undetermined,
    /// Сообщение записано, процесс жив, а CLI держит его в своей очереди за собственным
    /// ходом (пробуждающий ход Claude Code): доказательство придёт, когда ход кончится.
    /// Сопровождение не ждёт его в `transmit`, чтобы прерывание и прочие управляющие
    /// запросы не стояли в очереди. Позднее доказательство — `InputAccepted`; если процесс
    /// умрёт или ход ввода кончится без него, сопровождение само назовёт приём неподтверждённым.
    Transmitting,
}
pub enum DecisionOutcome {
    Applied(DecisionProof),
    NotApplied(String),
    Undetermined,
}
impl fmt::Debug for DecisionOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Applied(proof) => f.debug_tuple("Applied").field(proof).finish(),
            Self::NotApplied(_) => f.debug_tuple("NotApplied").field(&"[REDACTED]").finish(),
            Self::Undetermined => f.write_str("Undetermined"),
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct DecisionProof {
    pub proof_kind: String,
    pub payload: serde_json::Value,
}
impl fmt::Debug for DecisionProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecisionProof")
            .field("proof_kind", &self.proof_kind)
            .field("payload", &"[REDACTED]")
            .finish()
    }
}

pub(crate) fn valid_decision(
    kind: &str,
    payload: &serde_json::Value,
    decision: &DecisionPayload,
) -> bool {
    match (kind, decision) {
        ("permission", DecisionPayload::Permission { .. }) => true,
        ("question", DecisionPayload::Question { answers }) => {
            let Some(questions) = payload["questions"].as_array() else {
                return false;
            };
            if questions.is_empty() || questions.len() > 4 || answers.len() != questions.len() {
                return false;
            }
            let mut ids = std::collections::HashSet::new();
            questions.iter().all(|q| {
                let Some(id) = q["id"].as_str().filter(|id| !id.is_empty()) else {
                    return false;
                };
                if !ids.insert(id) {
                    return false;
                }
                let valid = |answer: &str| {
                    q["allow_custom"].as_bool() == Some(true)
                        || q["is_other"].as_bool() == Some(true)
                        || q["options"].as_array().is_some_and(|options| {
                            options.iter().any(|option| {
                                option.as_str().or_else(|| option["label"].as_str()) == Some(answer)
                            })
                        })
                };
                match answers.get(id) {
                    Some(AnswerValue::Single(answer)) => {
                        q["multi_select"].as_bool() != Some(true) && valid(answer)
                    }
                    Some(AnswerValue::Multiple(values)) => {
                        q["multi_select"].as_bool() == Some(true)
                            && !values.is_empty()
                            && values
                                .iter()
                                .collect::<std::collections::HashSet<_>>()
                                .len()
                                == values.len()
                            && values.iter().all(|value| valid(value))
                    }
                    None => false,
                }
            })
        }
        _ => false,
    }
}
#[derive(Debug)]
pub enum InterruptOutcome {
    Acknowledged,
    Undetermined,
    NotApplicable,
}
/// Исход вливания ожидающего ввода в идущий ход («Отправить сейчас»).
/// В отличие от `transmit`, ход не открывается: доказательство приписывает
/// ввод чужому ходу, а конец хода его не закрывает.
#[derive(Debug)]
pub enum SteerOutcome {
    Accepted(Proof),
    /// Кадр записан, процесс жив, но доказательство придёт на границе шага
    /// идущего хода: ввод передаётся. Позднее доказательство — `InputAccepted`;
    /// если его не будет (процесс умер или ход кончился), сопровождение само
    /// назовёт приём неподтверждённым.
    Transmitting,
    Rejected(String),
    /// Вливать некуда (хода уже нет, запрос открыт, сжатие) или нечего:
    /// ввод остаётся в очереди и уйдёт следующим ходом.
    NotApplicable(String),
    Undetermined,
}
#[derive(Debug, PartialEq, Eq)]
pub enum CompactOutcome {
    /// Сервер принял запрос, итог придёт событием `Compacted`.
    Accepted,
    NotApplicable,
    /// Отказ или неизвестный исход: можно попробовать снова, запрос идемпотентен.
    Failed,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    AwaitingInput,
    Generating,
    RunningTool,
    AwaitingPermission,
    AwaitingAnswer,
    ContextMaintenance,
    Unknown,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Text,
    Reasoning,
    ToolCall,
    ToolResult,
    Warning,
    Error,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelUsage {
    pub model: String,
    pub agent: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Цена хода в микродолларах, которую назвал сам CLI. `None` — CLI цену не назвал.
    #[serde(default)]
    pub cost_micro_usd: Option<u64>,
    /// Цену назвали не все шаги: `cost_micro_usd` — известная часть, нижняя граница.
    #[serde(default)]
    pub cost_partial: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitWindow {
    // Значения берутся из proto: приведение `as i32` не может дать чужое окно.
    FiveHour = ProtoLimitWindow::FiveHour as isize,
    Weekly = ProtoLimitWindow::Weekly as isize,
    Monthly = ProtoLimitWindow::Monthly as isize,
    WeeklyFable = ProtoLimitWindow::WeeklyFable as isize,
}

impl From<LimitWindow> for ProtoLimitWindow {
    fn from(window: LimitWindow) -> Self {
        match window {
            LimitWindow::FiveHour => Self::FiveHour,
            LimitWindow::Weekly => Self::Weekly,
            LimitWindow::Monthly => Self::Monthly,
            LimitWindow::WeeklyFable => Self::WeeklyFable,
        }
    }
}

impl From<LimitWindow> for i32 {
    fn from(window: LimitWindow) -> Self {
        ProtoLimitWindow::from(window).into()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LimitFact {
    Observed {
        window: LimitWindow,
        used_permille: u16,
        resets_at_ms: Option<u64>,
    },
    Reached {
        window: LimitWindow,
        resets_at_ms: Option<u64>,
    },
    /// Упор в бесплатный лимит провайдера моделей (OpenCode): подписка провайдера жива, платные модели
    /// работают, а лимит общий для бесплатных. `model` — та, что в него упёрлась. `window` и сброс заполнены, чтобы старый хаб вёл себя
    /// как при `Reached`.
    ModelReached {
        model: String,
        window: LimitWindow,
        resets_at_ms: Option<u64>,
    },
    /// Конец входа провайдера (claude.ai) на этой машине: дата из кадра `result`.
    CredentialExpires { expires_at_ms: u64 },
}
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SettingsChange {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub instructions: Option<InstructionSpec>,
}

/// Инструкции агента на исполнение: режим, текст и версия пресета.
/// Текст — данные уровня сообщения: в Debug только длина.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionMode {
    Clean,
    Owner,
    Preset,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstructionSpec {
    pub mode: InstructionMode,
    pub text: String,
    pub preset_id: Option<Uuid>,
    pub revision: u64,
    pub title: String,
}

impl fmt::Debug for InstructionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstructionSpec")
            .field("mode", &self.mode)
            .field("preset_id", &self.preset_id)
            .field("revision", &self.revision)
            .field("text_bytes", &self.text.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstructionError {
    UnknownMode,
    EmptyText,
    TextTooLarge,
    UnexpectedText,
    BadPresetId,
}

impl InstructionSpec {
    /// Разбирает proto-инструкции хаба; `None` — старший хаб, значит «Как у владельца».
    pub fn from_proto(
        proto: Option<&canterlot_proto::worker::v1::Instructions>,
    ) -> Result<Self, InstructionError> {
        use canterlot_proto::limits::MAX_PRESET_TEXT_BYTES;
        let Some(proto) = proto else {
            return Ok(Self {
                mode: InstructionMode::Owner,
                text: String::new(),
                preset_id: None,
                revision: 0,
                title: String::new(),
            });
        };
        match proto.mode.as_str() {
            "clean" | "owner" => {
                if !proto.text.is_empty() || !proto.preset_id.is_empty() || proto.revision != 0 {
                    return Err(InstructionError::UnexpectedText);
                }
                Ok(Self {
                    mode: if proto.mode == "clean" {
                        InstructionMode::Clean
                    } else {
                        InstructionMode::Owner
                    },
                    text: String::new(),
                    preset_id: None,
                    revision: 0,
                    title: String::new(),
                })
            }
            "preset" => {
                if proto.text.trim().is_empty() {
                    return Err(InstructionError::EmptyText);
                }
                if proto.text.len() > MAX_PRESET_TEXT_BYTES {
                    return Err(InstructionError::TextTooLarge);
                }
                Ok(Self {
                    mode: InstructionMode::Preset,
                    text: proto.text.clone(),
                    preset_id: Some(
                        proto
                            .preset_id
                            .parse()
                            .map_err(|_| InstructionError::BadPresetId)?,
                    ),
                    revision: proto.revision,
                    title: proto.title.clone(),
                })
            }
            _ => Err(InstructionError::UnknownMode),
        }
    }

    pub fn to_proto(&self) -> canterlot_proto::worker::v1::Instructions {
        canterlot_proto::worker::v1::Instructions {
            mode: match self.mode {
                InstructionMode::Clean => "clean".into(),
                InstructionMode::Owner => "owner".into(),
                InstructionMode::Preset => "preset".into(),
            },
            text: self.text.clone(),
            preset_id: self.preset_id.map(|id| id.to_string()).unwrap_or_default(),
            revision: self.revision,
            title: self.title.clone(),
        }
    }

    /// Одинаковый эффект: режим, пресет и версия совпали; текст из хаба всегда свежий.
    pub fn same_effect(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.preset_id == other.preset_id
            && self.revision == other.revision
    }
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct LocalFile {
    pub path: PathBuf,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub image: bool,
}
impl fmt::Debug for LocalFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalFile")
            .field("size", &self.size)
            .finish()
    }
}
/// Источник картинки: байты из результата инструмента или путь, который сопровождение читает сразу.
#[derive(Clone)]
pub enum MediaSource {
    Bytes(Vec<u8>),
    Path(PathBuf),
    /// Картинка в base64: декодирует подготовка вне цикла сопровождения.
    Base64(String),
}
impl fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes(bytes) => f
                .debug_struct("Bytes")
                .field("bytes", &bytes.len())
                .finish(),
            Self::Path(_) => f.write_str("Path"),
            Self::Base64(text) => f.debug_struct("Base64").field("len", &text.len()).finish(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
}
/// Пункт собственного списка задач харнесса; текст — данные сообщения.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TodoItem {
    pub text: String,
    pub status: TodoStatus,
}
impl fmt::Debug for TodoItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TodoItem")
            .field("text_bytes", &self.text.len())
            .field("status", &self.status)
            .finish()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundKind {
    Agent,
    Bash,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundState {
    Running,
    Completed,
    Failed,
    Stopped,
}
/// Фоновая задача агента; описание — данные сообщения.
#[derive(Clone, PartialEq, Eq)]
pub struct BackgroundTask {
    pub task_id: String,
    pub kind: BackgroundKind,
    /// Блок вызова Agent или Bash.
    pub block_id: Option<Uuid>,
    pub parent_task_id: Option<String>,
    pub description: String,
    pub state: BackgroundState,
}
impl fmt::Debug for BackgroundTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundTask")
            .field("task_id", &self.task_id)
            .field("kind", &self.kind)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}
/// Чем кончился ход: успехом доказывается только `Completed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEnd {
    #[default]
    Completed,
    Failed,
    Interrupted,
}

#[derive(Clone)]
pub enum AdapterEvent {
    RequestOpened {
        request_id: String,
        kind: String,
        payload: serde_json::Value,
    },
    RequestClosed {
        request_id: String,
        reason: String,
    },
    Phase {
        phase: Phase,
        tool_name: Option<String>,
        summary: Option<String>,
    },
    /// Повтор запроса к модели: фаза генерации с причиной и числами повтора.
    Retry {
        info: canterlot_proto::worker::v1::RetryInfo,
    },
    /// Ход жив, хотя видимого вывода нет: размышление без текста, повтор запроса,
    /// начало рассуждения. Сопровождение редко пишет его в журнал как прогресс, чтобы хаб
    /// не принял думающий ход за зависший.
    Progress,
    BlockStarted {
        block_id: Uuid,
        kind: BlockKind,
        input_command_id: Option<Uuid>,
        parent: Option<Uuid>,
        agent: String,
        model: String,
        tool_name: Option<String>,
        summary: Option<String>,
        /// Set to `"cli_policy"` when the tool ran without an `approve` prompt
        /// while the effective mode was not `bypassPermissions`.
        approved_by: Option<String>,
        /// Подтверждённое происхождение основного видимого ответа. Адаптер ставит true,
        /// только опознав текст ответа основного потока; по умолчанию false.
        main_assistant_text: bool,
    },
    BlockDelta {
        block_id: Uuid,
        append: String,
    },
    BlockFinal {
        block_id: Uuid,
        text: String,
        summary: Option<String>,
    },
    Media {
        block_id: Uuid,
        source: MediaSource,
    },
    /// Агент работает без ввода (завершилась фоновая задача): для сопровождения это ход
    /// последней команды, его можно прервать, а новый ввод ждёт его конца.
    RunAdopted {
        input_command_id: Uuid,
    },
    /// Прогон CLI, не приписанный ни одной команде, кончился прерыванием: `RunFinished`
    /// у него не будет. Так кончается пробуждающий ход, за которым уже ждёт записанное
    /// сообщение: ход команды продолжается, а прерывание этого прогона закончено.
    InterruptedRunEnded,
    RunFinished {
        input_command_id: Uuid,
        usage: Vec<ModelUsage>,
        context_tokens: u64,
        context_window_tokens: u64,
        end: RunEnd,
        /// Категория финальной ошибки модели; `None` у успешного хода.
        error_category: Option<&'static str>,
    },
    Limit(LimitFact),
    ContextExhausted,
    Diagnostic {
        kind: &'static str,
        event_type: String,
        required: bool,
        /// Имена ключей неизвестного кадра, без значений; см. `frame_names`.
        field_names: Vec<String>,
    },
    ProcessExited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    /// Доказательство доставки пришло после того, как `transmit` вернул
    /// `Undetermined` (срок вышел раньше первого кадра ответа), или после
    /// `steer`, вернувшего `Transmitting`.
    InputAccepted {
        command_id: Uuid,
    },
    /// CLI сам снял с очереди уже переданный ввод, не начав его исполнять (влитое
    /// сообщение отменено вместе с прерванным ходом). Это точный отказ после `steer`,
    /// вернувшего `Transmitting`: дубля быть не может, ввод возвращается в очередь.
    InputRejected {
        command_id: Uuid,
        reason: String,
    },
    /// Агент перезапущен между ходами со сменой инструкций; нативный ID тот же.
    CliRestarted {
        cli_pid: u32,
        cli_start_ticks: u64,
    },
    /// Агент вызывает инструмент canterlot через хаб; аргументы — данные сообщения.
    AgentCall {
        call_id: Uuid,
        tool: String,
        arguments: serde_json::Value,
    },
    /// Файл для владельца: читает и загружает супервизор.
    ShareFile {
        call_id: Uuid,
        arguments: serde_json::Value,
    },
    /// Лимиты всех провайдеров: ответ хаба, при отказе — местный снимок.
    Limits {
        call_id: Uuid,
    },
    /// Какие MCP-серверы CLI подключил: имя и слово статуса самого CLI.
    McpServers {
        servers: Vec<canterlot_proto::worker::v1::McpServerStatus>,
    },
    /// Полный список задач агента. `lane` — блок вызова субагента, у основного агента `None`.
    TodoUpdated {
        lane: Option<Uuid>,
        items: Vec<TodoItem>,
    },
    /// Предсказанное следующее сообщение владельца, уже обрезанное до `MAX_PROMPT_SUGGESTION_BYTES`.
    PromptSuggested {
        text: String,
    },
    /// Все работающие фоновые задачи и закончившиеся с прошлого события; `wake_turn` — идёт
    /// ход, который агент начал сам.
    BackgroundWork {
        tasks: Vec<BackgroundTask>,
        wake_turn: bool,
    },
    /// Отложенная смена настроек дождалась: фоновой работы нет, ход не идёт. Сопровождение
    /// решает, можно ли останавливать CLI, и зовёт `apply_deferred`.
    DeferredRestartDue,
    /// Один и тот же отказ подряд: владельцу предлагается сжать контекст, очередь встаёт.
    SessionStuck,
    /// Сжатие, запрошенное через `compact`, закончилось.
    Compacted {
        ok: bool,
    },
    /// Контекст сжимается (автоматически или по кнопке): начало эпизода для
    /// durable ленты. Транзиентная фаза `ContextMaintenance` шлётся отдельно.
    CompactionStarted {
        manual: bool,
    },
    /// Эпизод сжатия закончен. `pre_tokens` — токенов до сжатия, если CLI дал
    /// (0 — неизвестно). Приходит и без `CompactionStarted` (переподключение):
    /// сопровождение тогда открывает и закрывает эпизод сразу.
    CompactionFinished {
        manual: bool,
        ok: bool,
        pre_tokens: u64,
        /// Токенов после сжатия, если CLI дал (0 — неизвестно): индикатор ждёт новый размер.
        post_tokens: u64,
    },
    /// Живой расход контекста в ходу; адаптер ограничивает частоту, хаб держит
    /// последнее, итог хода в `RunFinished` главнее.
    ContextProgress {
        context_tokens: u64,
        context_window_tokens: u64,
    },
    /// Цель исполнения изменилась; `None` — цель снята. Полный снимок, не дельта.
    Goal {
        goal: Option<GoalState>,
    },
}

/// Итог команды владельца с целью: адаптер сообщает, передал ли он команду в CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalCommandOutcome {
    Applied,
    /// CLI занят ходом: команду сейчас передать нельзя, владелец может повторить позже.
    Busy,
    NotApplicable,
    Failed,
}
impl fmt::Debug for AdapterEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequestOpened {
                request_id, kind, ..
            } => f
                .debug_struct("RequestOpened")
                .field("request_id", request_id)
                .field("kind", kind)
                .field("payload", &"[REDACTED]")
                .finish(),
            Self::McpServers { servers } => f
                .debug_struct("McpServers")
                .field("count", &servers.len())
                .finish(),
            Self::RequestClosed { request_id, .. } => f
                .debug_struct("RequestClosed")
                .field("request_id", request_id)
                .finish_non_exhaustive(),
            Self::Phase { phase, .. } => f
                .debug_struct("Phase")
                .field("phase", phase)
                .finish_non_exhaustive(),
            Self::Retry { info } => f
                .debug_struct("Retry")
                .field("attempt", &info.attempt)
                .field("category", &info.category)
                .finish_non_exhaustive(),
            Self::Progress => f.write_str("Progress"),
            Self::BlockStarted {
                block_id,
                kind,
                parent,
                ..
            } => f
                .debug_struct("BlockStarted")
                .field("block_id", block_id)
                .field("kind", kind)
                .field("parent", parent)
                .finish_non_exhaustive(),
            Self::BlockDelta { block_id, append } => f
                .debug_struct("BlockDelta")
                .field("block_id", block_id)
                .field("append_bytes", &append.len())
                .finish(),
            Self::BlockFinal { block_id, text, .. } => f
                .debug_struct("BlockFinal")
                .field("block_id", block_id)
                .field("text_bytes", &text.len())
                .finish_non_exhaustive(),
            Self::Media { block_id, source } => f
                .debug_struct("Media")
                .field("block_id", block_id)
                .field("source", source)
                .finish(),
            Self::RunAdopted { input_command_id } => f
                .debug_struct("RunAdopted")
                .field("input_command_id", input_command_id)
                .finish(),
            Self::InterruptedRunEnded => f.write_str("InterruptedRunEnded"),
            Self::RunFinished {
                input_command_id, ..
            } => f
                .debug_struct("RunFinished")
                .field("input_command_id", input_command_id)
                .finish_non_exhaustive(),
            Self::Limit(fact) => f.debug_tuple("Limit").field(fact).finish(),
            Self::ContextExhausted => f.write_str("ContextExhausted"),
            Self::Diagnostic { kind, required, .. } => f
                .debug_struct("Diagnostic")
                .field("kind", kind)
                .field("required", required)
                .finish_non_exhaustive(),
            Self::ProcessExited { code, signal } => f
                .debug_struct("ProcessExited")
                .field("code", code)
                .field("signal", signal)
                .finish(),
            Self::InputAccepted { command_id } => f
                .debug_struct("InputAccepted")
                .field("command_id", command_id)
                .finish(),
            Self::InputRejected { command_id, reason } => f
                .debug_struct("InputRejected")
                .field("command_id", command_id)
                .field("reason", reason)
                .finish(),
            Self::CliRestarted {
                cli_pid,
                cli_start_ticks,
            } => f
                .debug_struct("CliRestarted")
                .field("cli_pid", cli_pid)
                .field("cli_start_ticks", cli_start_ticks)
                .finish(),
            Self::AgentCall { call_id, tool, .. } => f
                .debug_struct("AgentCall")
                .field("call_id", call_id)
                .field("tool", tool)
                .finish_non_exhaustive(),
            Self::ShareFile { call_id, .. } => f
                .debug_struct("ShareFile")
                .field("call_id", call_id)
                .finish_non_exhaustive(),
            Self::Limits { call_id } => f
                .debug_struct("Limits")
                .field("call_id", call_id)
                .finish_non_exhaustive(),
            Self::BackgroundWork { tasks, wake_turn } => f
                .debug_struct("BackgroundWork")
                .field("tasks", &tasks.len())
                .field("wake_turn", wake_turn)
                .finish(),
            Self::DeferredRestartDue => f.write_str("DeferredRestartDue"),
            Self::SessionStuck => f.write_str("SessionStuck"),
            Self::Compacted { ok } => f.debug_struct("Compacted").field("ok", ok).finish(),
            Self::CompactionStarted { manual } => f
                .debug_struct("CompactionStarted")
                .field("manual", manual)
                .finish(),
            Self::CompactionFinished { manual, ok, .. } => f
                .debug_struct("CompactionFinished")
                .field("manual", manual)
                .field("ok", ok)
                .finish_non_exhaustive(),
            Self::ContextProgress { .. } => f.write_str("ContextProgress"),
            Self::Goal { goal } => f
                .debug_struct("Goal")
                .field("present", &goal.is_some())
                .finish(),
            Self::TodoUpdated { lane, items } => f
                .debug_struct("TodoUpdated")
                .field("lane", lane)
                .field("items", &items.len())
                .finish(),
            Self::PromptSuggested { text } => f
                .debug_struct("PromptSuggested")
                .field("text_bytes", &text.len())
                .finish(),
        }
    }
}

/// Ответ хаба на вызов инструмента агента; результат — данные сообщения.
pub enum AgentCallResult {
    Ok(serde_json::Value),
    Err { code: String, message: String },
}

/// Отказ хаба по `limits.report` заменяется местным снимком: старый хаб не знает
/// многопровайдерный отчёт, а `canterlot_limits` должен отвечать и там.
pub fn limits_fallback(
    pending: &mut std::collections::HashMap<uuid::Uuid, String>,
    call_id: uuid::Uuid,
    result: AgentCallResult,
) -> AgentCallResult {
    let Some(text) = pending.remove(&call_id) else {
        return result;
    };
    match result {
        AgentCallResult::Ok(value) if value.get("text").is_some() => AgentCallResult::Ok(value),
        _ => AgentCallResult::Ok(serde_json::json!({"text": text})),
    }
}

impl fmt::Debug for AgentCallResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok(_) => f.debug_tuple("Ok").field(&"[REDACTED]").finish(),
            Self::Err { code, .. } => f
                .debug_struct("Err")
                .field("code", code)
                .finish_non_exhaustive(),
        }
    }
}
#[derive(Default)]
pub struct ModelCatalog {
    pub id: String,
    pub title: String,
    pub efforts: Vec<String>,
    /// Модель принимает картинки; `None`: у харнесса это не свойство модели.
    pub images: Option<bool>,
    /// Окно контекста модели в токенах, если харнесс его знает.
    pub context_window: Option<u64>,
    /// Модель бесплатная; `None`: харнесс этого не знает.
    pub free: Option<bool>,
}
pub struct HarnessCatalog {
    pub harness: &'static str,
    pub provider: &'static str,
    pub title: &'static str,
    pub images: bool,
    pub settings_midsession: bool,
    pub settings_midsession_effort: bool,
    pub permission_modes: Vec<&'static str>,
    pub models: Vec<ModelCatalog>,
    /// Харнесс умеет ставить и снимать цель; OpenCode — нет.
    pub goals: bool,
    /// Почему песочница харнесса не работает (сейчас только Codex); пусто — работает.
    pub sandbox_unavailable: &'static str,
    /// Провайдеры с потерянным входом: их модели держатся прошлым списком.
    pub auth_required: Vec<AuthRequired>,
}

/// Потерянный вход провайдера каталога: имя провайдера и причина пометки.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct AuthRequired {
    pub provider: String,
    /// Пусто — вход OpenCode потерян; `sso_required` — вход через SSO.
    pub reason: String,
}
// Первая модель харнесса — выбор формы по умолчанию. `haiku[1m]` CLI отказывает в
// `set_model`, поэтому у Haiku варианта 1M нет. Обычные варианты убраны из каталога,
// но сессии на них продолжают работать: каталог ограничивает только новый выбор.
/// Окно контекста моделей Claude Code: варианты 1M отдают 1M, а не 200K.
const CLAUDE_MODELS: &[(&str, &str, u64)] = &[
    ("opus[1m]", "Opus 1M", 1_000_000),
    ("sonnet[1m]", "Sonnet 1M", 1_000_000),
    ("fable[1m]", "Fable 1M", 1_000_000),
    ("haiku", "Haiku", 200_000),
];

/// Харнессы боевой сборки в порядке каталога: те же строки хаб хранит в
/// `machine_harnesses.harness`. Синтетические сюда не входят.
pub const HARNESSES: &[&str] = &["claude_code", "codex", "opencode", "pi"];

pub fn catalog() -> Vec<HarnessCatalog> {
    catalog_with(None, None, None, None, None)
}

pub fn catalog_with(
    cfg: Option<&crate::config::ClaudeCodeConfig>,
    cli: Option<&claude_code::version::CliVersion>,
    codex: Option<&codex::CodexCatalog>,
    opencode: Option<&opencode::OpenCodeCatalog>,
    pi: Option<&pi::catalog::PiCatalog>,
) -> Vec<HarnessCatalog> {
    let mut entries = Vec::new();
    if cfg.is_some() && cli.is_some() {
        entries.push(HarnessCatalog {
            harness: "claude_code",
            provider: "claude",
            title: "Claude Code",
            images: true,
            settings_midsession: true,
            settings_midsession_effort: true,
            goals: true,
            sandbox_unavailable: "",
            auth_required: Vec::new(),
            permission_modes: vec!["owner", "ask", "bypass", "read_only"],
            models: CLAUDE_MODELS
                .iter()
                .map(|&(id, title, context_window)| ModelCatalog {
                    id: id.into(),
                    title: title.into(),
                    efforts: ["low", "medium", "high", "xhigh", "max"]
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                    context_window: Some(context_window),
                    ..Default::default()
                })
                .collect(),
        });
    }
    if let Some(catalog) = codex {
        entries.push(HarnessCatalog {
            harness: "codex",
            provider: "codex",
            title: "Codex",
            images: true,
            settings_midsession: true,
            settings_midsession_effort: true,
            goals: true,
            sandbox_unavailable: catalog.sandbox_unavailable,
            auth_required: Vec::new(),
            // Без песочницы режим «только чтение» не исполним: его не предлагают.
            permission_modes: ["owner", "ask", "bypass", "read_only"]
                .into_iter()
                .filter(|mode| *mode != "read_only" || catalog.sandbox_unavailable.is_empty())
                .collect(),
            models: catalog.models(),
        });
    }
    if let Some(catalog) = opencode {
        entries.push(catalog.harness());
    }
    if let Some(catalog) = pi {
        entries.push(HarnessCatalog {
            harness: "pi",
            provider: "pi",
            title: "Pi",
            images: catalog.models.iter().any(|model| model.images),
            settings_midsession: true,
            settings_midsession_effort: true,
            goals: false,
            sandbox_unavailable: "",
            auth_required: Vec::new(),
            permission_modes: vec!["owner", "ask", "bypass", "read_only"],
            models: catalog
                .models
                .iter()
                .map(|model| ModelCatalog {
                    id: model.id.clone(),
                    title: model.title.clone(),
                    efforts: model.efforts.clone(),
                    images: Some(model.images),
                    context_window: model.context_window,
                    free: None,
                })
                .collect(),
        });
    }
    #[cfg(feature = "synthetic-adapter")]
    entries.extend(
        [
            "synthetic",
            "synthetic-exit-on-interrupt",
            "synthetic-codex",
            "synthetic-pi",
        ]
        .into_iter()
        .map(|harness| HarnessCatalog {
            harness,
            provider: canterlot_proto::harness::provider_of(harness).expect("known harness"),
            title: match harness {
                "synthetic-codex" => "Синтетический Codex",
                "synthetic-pi" => "Синтетический Pi",
                "synthetic-exit-on-interrupt" => "Синтетический с выходом при прерывании",
                _ => "Синтетический",
            },
            images: true,
            settings_midsession: true,
            settings_midsession_effort: true,
            goals: false,
            sandbox_unavailable: "",
            auth_required: Vec::new(),
            permission_modes: vec!["owner", "ask", "bypass", "read_only"],
            models: vec![
                ModelCatalog {
                    id: "synthetic-large".into(),
                    title: "Большая синтетическая".into(),
                    efforts: ["low", "medium", "high"]
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                    ..Default::default()
                },
                ModelCatalog {
                    id: "synthetic-small".into(),
                    title: "Малая синтетическая".into(),
                    efforts: ["low", "medium"].into_iter().map(str::to_owned).collect(),
                    ..Default::default()
                },
            ],
        }),
    );
    entries
}
#[derive(Clone, Copy)]
pub enum CloseMode {
    Graceful,
    Force,
}
#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    #[error("{0}")]
    StartFailed(&'static str),
    /// Форк нативной ветки не создался до передачи первого ввода: хаб повторит ветку
    /// текстом. Отдельный вариант — чтобы свободный текст отказа не выдал себя за него.
    #[error("native branch fork failed")]
    ForkFailed,
    #[error("adapter I/O failed")]
    Io(#[from] std::io::Error),
    #[error("containment failed")]
    Containment(#[from] ContainmentError),
    #[error("invalid adapter protocol")]
    Protocol,
    #[error("adapter deadline expired")]
    Deadline,
    #[error("adapter already started")]
    AlreadyStarted,
}

pub const DEFAULT_TRANSMIT_DEADLINE: Duration = Duration::from_secs(10);

/// Отзыв снимка: адаптер отзывает стражу при обесценивании, и готовый
/// `Ready` в ручке превращается в отказ, даже если его уже предзабрали
/// опросом готовности. Сам по себе страж права не даёт — только отнимает.
pub(crate) struct SessionCatalogGuard {
    revoked: std::sync::Mutex<bool>,
}

impl SessionCatalogGuard {
    pub(crate) fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            revoked: std::sync::Mutex::new(false),
        })
    }

    pub(crate) fn revoke(&self) {
        *self.revoked.lock().expect("catalog guard lock") = true;
    }

    pub(crate) fn revoked(&self) -> bool {
        *self.revoked.lock().expect("catalog guard lock")
    }
}

/// Абсолютный срок каталога от текущего момента.
pub(crate) fn catalog_deadline_after(timeout: Duration) -> tokio::time::Instant {
    tokio::time::Instant::now() + timeout
}

/// Одна операция каталога исполнения: ответ приходит максимум один раз,
/// опрос ручки не требует хода `next_event` и не ждёт CLI сам.
pub struct SessionCatalogHandle {
    receiver: Option<tokio::sync::oneshot::Receiver<SessionCatalogReply>>,
    taken: Option<SessionCatalogReply>,
    guard: Option<std::sync::Arc<SessionCatalogGuard>>,
    /// Абсолютный срок ответа: готовый, но не забранный вовремя снимок —
    /// протухший, даже если событий больше не было.
    deadline: Option<tokio::time::Instant>,
}

impl SessionCatalogHandle {
    /// Уже готовый ответ: немедленные отказы и умолчание харнесса.
    pub fn ready(reply: SessionCatalogReply) -> Self {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let _ = sender.send(reply);
        Self {
            receiver: Some(receiver),
            taken: None,
            guard: None,
            deadline: None,
        }
    }

    pub(crate) fn pending(
        deadline: tokio::time::Instant,
    ) -> (
        Self,
        tokio::sync::oneshot::Sender<SessionCatalogReply>,
        std::sync::Arc<SessionCatalogGuard>,
    ) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let guard = SessionCatalogGuard::new();
        (
            Self {
                receiver: Some(receiver),
                taken: None,
                guard: Some(guard.clone()),
                deadline: Some(deadline),
            },
            sender,
            guard,
        )
    }

    /// Проверка срока и отзыва в момент забора: готовый, но ещё не забранный
    /// снимок после отзыва или срока отдаётся временным отказом, в том числе
    /// если его уже предзабрал `is_finished`.
    fn finish_reply(&self, reply: SessionCatalogReply) -> SessionCatalogReply {
        let expired = self
            .deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
        let revoked = self.guard.as_ref().is_some_and(|guard| guard.revoked());
        if (expired || revoked) && reply.status == SessionCatalogStatus::Ready as i32 {
            return match reply.request {
                Some(request) => session_catalog_refusal(request, SessionCatalogStatus::Busy),
                None => SessionCatalogReply {
                    request: None,
                    status: SessionCatalogStatus::Busy as i32,
                    snapshot_id: String::new(),
                    entries: Vec::new(),
                },
            };
        }
        reply
    }

    /// Неблокирующий опрос: `Some` ровно один раз, когда ответ готов.
    /// Отозванный снимок отдаётся временным отказом, а не готовым списком.
    pub fn try_take(&mut self) -> Option<SessionCatalogReply> {
        let reply = if self.taken.is_some() {
            self.taken.take()?
        } else {
            let mut receiver = self.receiver.take()?;
            match receiver.try_recv() {
                Ok(reply) => reply,
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    self.receiver = Some(receiver);
                    return None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => return None,
            }
        };
        Some(self.finish_reply(reply))
    }

    /// Ожидающий опрос для цикла сопровождения: `Ready` — ответ уже лежит
    /// в ручке и заберётся `try_take` (или отправитель закрылся без ответа),
    /// `Pending` — ответа ещё нет, и пробуждение придёт от отправителя.
    /// Готовность кэшируется, а не отдаётся из опроса: проигравший в
    /// `select!` опрос ответ не теряет. Срок и отзыв по-прежнему
    /// проверяются в момент забора `try_take`.
    pub fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        use std::future::Future;
        if self.taken.is_some() || self.receiver.is_none() {
            return std::task::Poll::Ready(());
        }
        let mut receiver = self.receiver.take().expect("receiver checked above");
        match std::pin::Pin::new(&mut receiver).poll(cx) {
            std::task::Poll::Pending => {
                self.receiver = Some(receiver);
                std::task::Poll::Pending
            }
            std::task::Poll::Ready(Ok(reply)) => {
                self.taken = Some(reply);
                std::task::Poll::Ready(())
            }
            // Отправитель закрылся без ответа: ручка завершена пустой,
            // `is_finished` и дальнейший `try_take` это покажут.
            std::task::Poll::Ready(Err(_)) => std::task::Poll::Ready(()),
        }
    }

    /// Готов ли ответ или закрыт отправитель без него.
    pub fn is_finished(&mut self) -> bool {
        if self.taken.is_some() || self.receiver.is_none() {
            return true;
        }
        match self.try_take() {
            Some(reply) => {
                self.taken = Some(reply);
                true
            }
            None => self.receiver.is_none(),
        }
    }
}

impl fmt::Debug for SessionCatalogHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCatalogHandle")
            .field("ready", &(self.taken.is_some() || self.receiver.is_none()))
            .finish()
    }
}

#[cfg(test)]
mod catalog_handle_tests {
    use super::*;
    use canterlot_proto::worker::v1::{SessionCatalogEntry, SessionCatalogEntryKind};

    fn ready_reply() -> SessionCatalogReply {
        SessionCatalogReply {
            request: Some(RequestSessionCatalog {
                request_id: Uuid::now_v7().to_string(),
                conversation_id: Uuid::now_v7().to_string(),
                execution_id: Uuid::now_v7().to_string(),
                execution_generation: 1,
                harness: "codex".into(),
            }),
            status: SessionCatalogStatus::Ready as i32,
            snapshot_id: Uuid::now_v7().to_string(),
            entries: vec![SessionCatalogEntry {
                selection_id: Uuid::now_v7().to_string(),
                kind: SessionCatalogEntryKind::CodexProjectSkill as i32,
                name: "synthetic".into(),
            }],
        }
    }

    #[test]
    fn ready_taken_after_its_absolute_deadline_is_busy() {
        let (mut handle, sender, _guard) =
            SessionCatalogHandle::pending(catalog_deadline_after(Duration::ZERO));
        sender.send(ready_reply()).unwrap();
        let reply = handle.try_take().expect("answered");
        assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
        assert!(reply.snapshot_id.is_empty());
        assert!(reply.entries.is_empty());
    }

    #[test]
    fn ready_before_its_deadline_passes_unchanged() {
        let deadline = catalog_deadline_after(Duration::from_secs(60));
        let (mut handle, sender, _guard) = SessionCatalogHandle::pending(deadline);
        sender.send(ready_reply()).unwrap();
        let reply = handle.try_take().expect("answered");
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.entries.len(), 1);
    }

    #[test]
    fn poll_ready_waits_then_caches_for_one_take() {
        let deadline = catalog_deadline_after(Duration::from_secs(60));
        let (mut handle, sender, _guard) = SessionCatalogHandle::pending(deadline);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert_eq!(handle.poll_ready(&mut cx), std::task::Poll::Pending);
        sender.send(ready_reply()).unwrap();
        assert_eq!(handle.poll_ready(&mut cx), std::task::Poll::Ready(()));
        // Проигравший опрос кэшированный ответ не теряет и не отдаёт дважды.
        assert_eq!(handle.poll_ready(&mut cx), std::task::Poll::Ready(()));
        let reply = handle.try_take().expect("cached reply taken once");
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.entries.len(), 1);
        assert!(handle.try_take().is_none());
    }

    #[test]
    fn poll_ready_after_revoke_is_busy_on_take() {
        let deadline = catalog_deadline_after(Duration::from_secs(60));
        let (mut handle, sender, guard) = SessionCatalogHandle::pending(deadline);
        sender.send(ready_reply()).unwrap();
        assert!(handle.is_finished(), "ready reply is prefetched");
        guard.revoke();
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert_eq!(handle.poll_ready(&mut cx), std::task::Poll::Ready(()));
        let reply = handle.try_take().expect("revoked reply taken");
        assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
        assert!(reply.snapshot_id.is_empty());
        assert!(reply.entries.is_empty());
    }
}

/// Ответ без снимка: недоступно или занято; запрос повторяется целиком,
/// чтобы получатель сверил привязку, а не поверил голому статусу.
pub(crate) fn session_catalog_refusal(
    request: RequestSessionCatalog,
    status: SessionCatalogStatus,
) -> SessionCatalogReply {
    SessionCatalogReply {
        request: Some(request),
        status: status as i32,
        snapshot_id: String::new(),
        entries: Vec::new(),
    }
}

#[async_trait::async_trait]
pub trait Adapter: Send {
    fn capabilities(&self) -> Capabilities;
    /// Ревизия согласия, с которой процесс действительно установил инструкцию подсказки.
    /// По умолчанию ноль: адаптер без инструкции не подтверждает даже запрошенную ревизию.
    fn inline_suggestion_revision(&self) -> u64 {
        0
    }
    /// Точка разреза родной сессии для принятого ввода: `parentUuid` у Claude Code,
    /// `turnId` у Codex. `None` у харнесса без нативного форка, у влитого ввода и
    /// когда ввод не открыл свой ход.
    fn fork_cut(&self, _command_id: Uuid) -> Option<String> {
        None
    }
    /// Забрать одноразовое доказательство устоявшегося хода Pi/OpenCode для
    /// поздней точки разреза: ровно один раз на команду и попытку, только
    /// совпадающие с ожидаемыми; чужое доказательство сбрасывается, а не
    /// выдаётся. Умолчание инертно (`None`): харнессы без захвата и выключенный
    /// режим доказательства не меняют обычный ход. Вызывающий обязан сверить
    /// остальную привязку сам; метод только отдаёт собранное адаптером.
    fn take_late_settled_evidence(
        &mut self,
        _command_id: Uuid,
        _attempt: u32,
    ) -> Option<LateSettledEvidence> {
        None
    }
    /// Хаб подтвердил обычный корневой разговор владельца для этого запуска.
    /// Остальные адаптеры поле не используют.
    fn set_multiple_choice_scope(&mut self, _conversation_id: Uuid, _enabled: bool) {}
    /// Включает локальный список Codex только при согласованном todo_v1.
    fn set_todo_capability(&mut self, _enabled: bool) {}
    /// Обычный прямой ввод владельца для этой команды, переданный хабом.
    fn set_direct_owner_input(&mut self, _command_id: Uuid, _direct: bool) {}
    /// Согласованный хабом нативный форк ветки. Без бита адаптер не ищет точку
    /// разреза и не сканирует историю: старый хаб её не ждёт.
    fn set_fork_at(&mut self, _enabled: bool) {}
    /// Рабочий каталог источника нативной ветки: там CLI хранит запись, которую
    /// ветка форкает. Путь не нужен остальным запускам.
    fn set_source_workdir(&mut self, _workdir: Option<std::path::PathBuf>) {}
    /// Рецепт нативного форка израсходован: ввод этого исполнения мог уйти ребёнку.
    /// Перезапуск CLI продолжает родную сессию ребёнка, а источник больше не форкается.
    /// Сопровождение зовёт это до первого байта передачи и при доказанном приёме.
    fn retire_fork_recipe(&mut self) {}
    /// Подготовить перезапуск CLI к первой передаче, пока рецепт форка ещё цел.
    /// Смена инструкций на первом вводе ветки должна поднять новый процесс с тем же
    /// форком, а не `--resume` ребёнка, у которого ещё нет записи.
    async fn prepare_transmission(
        &mut self,
        _input: &Transmission,
        _group: &dyn Containment,
    ) -> Result<(), &'static str> {
        Ok(())
    }
    /// Разрешить ровно одну новую модель для согласованной смены внутри того же
    /// именованного исполнения. Вызывается только после проверки привязки.
    fn authorize_go_switch(&mut self, _model: &str) -> Result<(), &'static str> {
        Ok(())
    }
    /// Умеет ли адаптер запуститься без MCP-серверов владельца. Без этого делегированная
    /// сессия не стартует: молчаливый запуск с серверами владельца запрещён.
    fn isolates_mcp(&self) -> bool {
        false
    }
    async fn start(
        &mut self,
        spec: &StartSpec,
        group: &dyn Containment,
    ) -> Result<Started, AdapterError>;
    /// Текущее поколение готовности нативного ввода. Потеря готовности должна
    /// менять поколение, даже если следующий опрос снова застанет простой.
    fn native_input_ready_epoch(&self) -> Option<u64> {
        Some(0)
    }

    fn validate_transmission(&self, _input: &Transmission) -> Result<(), &'static str> {
        Ok(())
    }
    async fn transmit(&mut self, input: &Transmission, group: &dyn Containment) -> TransmitOutcome;

    async fn transmit_native(
        &mut self,
        input: &Transmission,
        attachments: &crate::attachments::NativeAttachments,
        group: &dyn Containment,
    ) -> TransmitOutcome {
        if let Err(reason) = attachments.verify(&input.files).await {
            return TransmitOutcome::Rejected(reason.into());
        }
        self.transmit(input, group).await
    }
    async fn deliver_decision(
        &mut self,
        request_id: &str,
        decision: &DecisionPayload,
    ) -> DecisionOutcome;
    /// Отказать в запросе без участия владельца: он его не видел или уже не может
    /// ответить, а CLI ждёт. Журнал этого запроса ведёт сопровождение: `RequestClosed`
    /// адаптер не шлёт.
    async fn refuse_request(&mut self, request_id: &str, message: &str) {
        let deny = DecisionPayload::Permission {
            behavior: PermissionBehavior::Deny,
            message: Some(message.to_owned()),
        };
        let _ = self.deliver_decision(request_id, &deny).await;
    }
    async fn interrupt(&mut self) -> InterruptOutcome;
    /// Влить ожидающий ввод в идущий ход («Отправить сейчас»). Вызывается,
    /// только когда ход идёт; новый ход не открывается, слот хода не трогается.
    /// Отказ — через `NotApplicable` с причиной для подписи в очереди.
    async fn steer(&mut self, input: &Transmission) -> SteerOutcome;

    async fn steer_native(
        &mut self,
        input: &Transmission,
        attachments: &crate::attachments::NativeAttachments,
    ) -> SteerOutcome {
        if let Err(reason) = attachments.verify(&input.files).await {
            return SteerOutcome::Rejected(reason.into());
        }
        self.steer(input).await
    }
    /// Сжать контекст по действию владельца. Сжимает только адаптер, который это умеет.
    async fn compact(&mut self, _command: Uuid) -> CompactOutcome {
        CompactOutcome::NotApplicable
    }
    /// Управление целью. По умолчанию харнесс целей не поддерживает.
    async fn goal_command(
        &mut self,
        _action: canterlot_proto::goals::GoalAction,
        _objective: Option<&str>,
        _token_budget: Option<i64>,
    ) -> GoalCommandOutcome {
        GoalCommandOutcome::NotApplicable
    }
    /// Объявляет цель в отчёте машины: без неё PWA прячет управление целью.
    fn supports_goals(&self) -> bool {
        false
    }
    /// Запрос каталога живого исполнения (`RequestSessionCatalog` →
    /// `SessionCatalogReply`). Умолчание инертно: немедленный отказ без
    /// журнала, события, нового треда и ожидания; произвольный метод CLI
    /// этот хук не открывает. Реализация обязана сама доказать совпадение
    /// исполнения, поколения и харнесса, а вызывающий (супервизор/хаб)
    /// перед вызовом независимо доказывает корень разговора и текущее
    /// рукопожатие: адаптер их из `StartSpec` не видит. Ручку опрашивают
    /// отдельно от `next_event`; готовность наступает, пока супервизор
    /// качает события. Никакого действия выбора здесь не исполняется.
    fn request_session_catalog(&mut self, request: RequestSessionCatalog) -> SessionCatalogHandle {
        SessionCatalogHandle::ready(session_catalog_refusal(
            request,
            SessionCatalogStatus::Unavailable,
        ))
    }
    /// Ввод ждёт итога сжатия: служебный ввод этого CLI идёт тем же каналом между
    /// ходами, и чужой итог приписался бы ходу владельца. По умолчанию сжатие
    /// серверное (`delivery: "queue"`), гонки нет, hold не нужен.
    fn holds_input_during_compaction(&self) -> bool {
        false
    }
    /// Следующее событие адаптера. Должен быть безопасен к отмене (cancel-safe):
    /// сопровождение опрашивает его в `select!` и бросает будущее на любом
    /// ожидании, если выиграл другой участник. Кадр, прочитанный из CLI, и
    /// порождённые им события к этому моменту должны лежать в `self`; терять их
    /// в локальных переменных, переживших `.await`, нельзя: следующий вызов
    /// обязан отдать всё, что уже принято.
    async fn next_event(&mut self) -> AdapterEvent;
    /// Применить смену настроек, отложенную до конца фоновой работы; см. `DeferredRestartDue`.
    async fn apply_deferred(&mut self, _group: &dyn Containment) {}
    async fn agent_call_result(&mut self, _call_id: Uuid, _result: AgentCallResult) {}
    /// Срок мягкой остановки из таймеров сопровождения: сколько `Graceful`
    /// close ждёт выхода после SIGTERM, прежде чем убить CLI.
    fn set_stop_grace(&mut self, _grace: Duration) {}
    /// Первый срок пробы `<cli> --version`; повтор идёт с удвоенным сроком.
    fn set_cli_version_probe(&mut self, _deadline: Duration) {}
    /// Общий на процессы файл успешных проб версии; `None` — только память.
    fn set_cli_version_cache(&mut self, _cache: Option<PathBuf>) {}
    async fn close(&mut self, mode: CloseMode, group: &dyn Containment)
    -> Result<(), AdapterError>;
}

pub fn registry(profile: &str) -> Option<Box<dyn Adapter>> {
    registry_with_deadline(profile, DEFAULT_TRANSMIT_DEADLINE)
}

pub fn registry_with_deadline(
    profile: &str,
    transmit_deadline: Duration,
) -> Option<Box<dyn Adapter>> {
    registry_with(
        profile,
        &AdapterContext {
            transmit_deadline,
            ready_deadline: transmit_deadline,
            exec_dir: PathBuf::new(),
            claude_code: None,
            codex: None,
            opencode: None,
            pi: None,
            delegate_mcp_servers: Vec::new(),
        },
    )
}

pub struct AdapterContext {
    pub transmit_deadline: Duration,
    /// Срок запуска CLI: пока агент не показал себя, передача ждёт его, а не `transmit_deadline`.
    pub ready_deadline: Duration,
    pub exec_dir: PathBuf,
    pub claude_code: Option<crate::config::ClaudeCodeConfig>,
    pub codex: Option<crate::config::CodexConfig>,
    pub opencode: Option<crate::config::OpenCodeConfig>,
    pub pi: Option<crate::config::PiConfig>,
    /// Серверы MCP владельца, разрешённые делегированной сессии рядом с canterlot (D24).
    pub delegate_mcp_servers: Vec<String>,
}

/// Разрешённые имена без повторов и без негодных: canterlot владелец не подменит.
pub(crate) fn delegate_mcp_names(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        if crate::config::valid_delegate_mcp_name(name) && !out.contains(name) {
            out.push(name.clone());
        }
    }
    out
}

pub fn known_harness(profile: &str) -> bool {
    #[cfg(feature = "synthetic-adapter")]
    {
        HARNESSES.contains(&profile)
            || matches!(
                profile,
                "synthetic" | "synthetic-exit-on-interrupt" | "synthetic-codex" | "synthetic-pi"
            )
    }
    #[cfg(not(feature = "synthetic-adapter"))]
    {
        HARNESSES.contains(&profile)
    }
}

/// Создаёт адаптер именованного исполнения Go только из проверенной
/// закреплённой версии реестра, а не из строки профиля. Ключ и путь профиля
/// остаются внутри локального реестра и адаптера.
pub(crate) fn registry_with_named_go(
    profile: &str,
    ctx: &AdapterContext,
    data_dir: &std::path::Path,
    binding: &canterlot_proto::worker::v1::GoExecutionBinding,
) -> Result<Option<Box<dyn Adapter>>, &'static str> {
    if !canterlot_proto::limits::valid_go_binding(binding) || profile != binding.harness {
        return Err("go_profile_binding_invalid");
    }
    let allowed_models = vec![binding.model.clone()];
    match profile {
        "pi" => {
            let Some(cfg) = ctx.pi.clone() else {
                return Err("go_profile_config_missing");
            };
            let named = pi::go_profile::GoProfileBinding::new(
                data_dir,
                &binding.account,
                &binding.profile_id,
                &binding.binding_revision,
                allowed_models,
            )?;
            let adapter = pi::PiAdapter::new(cfg, ctx.exec_dir.clone(), ctx.transmit_deadline)
                .with_ready_wait(ctx.ready_deadline)
                .with_delegate_mcp_servers(&ctx.delegate_mcp_servers)
                .with_data_dir(data_dir.to_path_buf())
                .with_go_profile(named);
            Ok(Some(Box::new(adapter)))
        }
        "opencode" => {
            let Some(cfg) = ctx.opencode.clone() else {
                return Err("go_profile_config_missing");
            };
            let lease = opencode::go_warmup::GoOpenCodeLease::from_registry(
                &crate::go_profiles::GoProfiles::new(data_dir),
                &binding.account,
                &binding.profile_id,
                &binding.binding_revision,
            )
            .map_err(|error| error.code())?;
            let adapter =
                opencode::OpenCodeAdapter::new(cfg, ctx.exec_dir.clone(), ctx.transmit_deadline)
                    .with_delegate_mcp_servers(&ctx.delegate_mcp_servers)
                    .with_go_registry_profile(lease, allowed_models)?;
            #[cfg(feature = "opencode-live")]
            let adapter = if std::env::var("CANTERLOT_GO_L2_ISOLATED").ok().as_deref() == Some("1")
                && let Ok(url) = std::env::var("CANTERLOT_OPENCODE_GO_LOOPBACK")
            {
                adapter
                    .with_go_profile_loopback(&url)
                    .map_err(|_| "go_profile_test_loopback_invalid")?
            } else {
                adapter
            };
            Ok(Some(Box::new(adapter)))
        }
        _ => Err("go_profile_harness_disabled"),
    }
}

/// Подготовленные корни выбираются только нативными адаптерами.
pub(crate) fn registry_with_native_go(
    ctx: &AdapterContext,
    config: std::sync::Arc<crate::config::WorkerConfig>,
    binding: &canterlot_proto::worker::v1::GoNativeExecutionBinding,
) -> Option<Box<dyn Adapter>> {
    match binding.harness.as_str() {
        "pi" => ctx.pi.clone().map(|cfg| {
            Box::new(
                pi::PiAdapter::new(cfg, ctx.exec_dir.clone(), ctx.transmit_deadline)
                    .with_ready_wait(ctx.ready_deadline)
                    .with_delegate_mcp_servers(&ctx.delegate_mcp_servers)
                    .with_data_dir(config.data_dir.clone())
                    .with_native_go_profile(config, binding.clone()),
            ) as Box<dyn Adapter>
        }),
        "opencode" => ctx.opencode.clone().map(|cfg| {
            Box::new(
                opencode::OpenCodeAdapter::new(cfg, ctx.exec_dir.clone(), ctx.transmit_deadline)
                    .with_delegate_mcp_servers(&ctx.delegate_mcp_servers)
                    .with_native_go_profile(config, binding.clone()),
            ) as Box<dyn Adapter>
        }),
        _ => None,
    }
}

pub fn registry_with(profile: &str, ctx: &AdapterContext) -> Option<Box<dyn Adapter>> {
    if profile == "claude_code" {
        return ctx.claude_code.clone().map(|cfg| {
            Box::new(
                claude_code::ClaudeCodeAdapter::new(
                    cfg,
                    ctx.exec_dir.clone(),
                    ctx.transmit_deadline,
                )
                .with_ready_deadline(ctx.ready_deadline)
                .with_delegate_mcp_servers(&ctx.delegate_mcp_servers),
            ) as Box<dyn Adapter>
        });
    }
    if profile == "codex" {
        return ctx.codex.clone().map(|cfg| {
            Box::new(
                codex::CodexAdapter::new(cfg, ctx.exec_dir.clone(), ctx.transmit_deadline)
                    .with_delegate_mcp_servers(&ctx.delegate_mcp_servers),
            ) as Box<dyn Adapter>
        });
    }
    if profile == "opencode" {
        return ctx.opencode.clone().map(|cfg| {
            Box::new(
                opencode::OpenCodeAdapter::new(cfg, ctx.exec_dir.clone(), ctx.transmit_deadline)
                    .with_delegate_mcp_servers(&ctx.delegate_mcp_servers),
            ) as Box<dyn Adapter>
        });
    }
    if profile == "pi" {
        return ctx.pi.clone().map(|cfg| {
            Box::new(
                pi::PiAdapter::new(cfg, ctx.exec_dir.clone(), ctx.transmit_deadline)
                    .with_ready_wait(ctx.ready_deadline)
                    .with_delegate_mcp_servers(&ctx.delegate_mcp_servers),
            ) as Box<dyn Adapter>
        });
    }
    #[cfg(feature = "synthetic-adapter")]
    if profile == "synthetic-pi" {
        let cfg = ctx.pi.clone().unwrap_or_default();
        return Some(Box::new(
            pi::PiAdapter::new(cfg, ctx.exec_dir.clone(), ctx.transmit_deadline)
                .with_ready_wait(ctx.ready_deadline)
                .with_delegate_mcp_servers(&ctx.delegate_mcp_servers),
        ));
    }
    #[cfg(feature = "synthetic-adapter")]
    if matches!(
        profile,
        "synthetic" | "synthetic-exit-on-interrupt" | "synthetic-codex"
    ) {
        return Some(Box::new(
            synthetic::SyntheticAdapter::new(profile)
                .with_transmit_deadline(ctx.transmit_deadline)
                .with_ready_deadline(ctx.ready_deadline),
        ));
    }
    None
}

#[cfg(all(test, not(feature = "synthetic-adapter")))]
mod tests {
    #[test]
    fn synthetic_profiles_are_disabled_without_feature() {
        assert!(super::registry("synthetic").is_none());
        assert!(super::registry("synthetic-exit-on-interrupt").is_none());
    }
}

#[cfg(test)]
mod harness_list_tests {
    use super::*;

    fn real(harness: &&str) -> bool {
        !harness.starts_with("synthetic")
    }

    #[test]
    fn harness_list_matches_full_catalog_and_proto() {
        let claude = crate::config::ClaudeCodeConfig::default();
        let claude_cli = claude_code::version::CliVersion::Verified("2.1.311".into());
        let version = || cli_version::CliVersion::Verified("1.0.0".into());
        let codex = codex::CodexCatalog {
            version: version(),
            models: vec![],
            sandbox_unavailable: "",
        };
        let opencode = opencode::OpenCodeCatalog {
            version: version(),
            models: vec![],
            available: vec![],
            auth_required: vec![],
        };
        let pi = pi::catalog::PiCatalog {
            version: version(),
            install: pi::PiInstall {
                package_dir: PathBuf::from("/srv/pi-test/pi-coding-agent"),
                node: PathBuf::from("/usr/bin/node"),
                version: (1, 7, 0),
                version_label: "1.7.0".into(),
                method: crate::machine::cli_versions::InstallMethod::Native,
            },
            models: vec![],
            commands: vec![],
        };
        let listed: Vec<&str> = catalog_with(
            Some(&claude),
            Some(&claude_cli),
            Some(&codex),
            Some(&opencode),
            Some(&pi),
        )
        .iter()
        .map(|entry| entry.harness)
        .filter(real)
        .collect();
        assert_eq!(listed, HARNESSES);
        let proto: Vec<&str> = canterlot_proto::harness::HARNESS_PROVIDERS
            .iter()
            .map(|&(harness, _)| harness)
            .filter(real)
            .collect();
        assert_eq!(proto, HARNESSES);
        assert!(HARNESSES.iter().all(|harness| known_harness(harness)));
    }
}

// Общий вспомогательный код адаптеров.

use std::io;

/// Ребёнок уже убран другой проверкой members (общий супервизор тестового
/// процесса): `ECHILD` означает, что процесса точно нет.
pub(crate) fn reaped(error: &io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::CHILD.raw_os_error())
}

/// Выполнить `spawn` с повторами при ETXTBSY/`ExecutableFileBusy`.
pub async fn spawn_with_retry_io<F, Fut, T>(mut spawn: F) -> io::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let mut attempts = 0;
    loop {
        match spawn().await {
            Ok(v) => return Ok(v),
            Err(err) => {
                if err.kind() == io::ErrorKind::ExecutableFileBusy {
                    attempts += 1;
                    if attempts < 5 {
                        tokio::time::sleep(Duration::from_millis(25 * attempts as u64)).await;
                        continue;
                    }
                }
                return Err(err);
            }
        }
    }
}

/// Синхронный вариант для мест запуска без асинхронного контекста
/// (`AppServerProcess::spawn`, запуск супервизора): спящий поток блокируется
/// только в редкой ветви ETXTBSY при старте процесса, обычный путь без задержек.
pub fn spawn_with_retry_sync<T>(mut spawn: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut attempts = 0u64;
    loop {
        match spawn() {
            Ok(v) => return Ok(v),
            Err(err) => {
                if err.kind() == io::ErrorKind::ExecutableFileBusy && attempts < 4 {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(25 * attempts));
                    continue;
                }
                return Err(err);
            }
        }
    }
}

#[cfg(test)]
mod spawn_retry_tests {
    use super::{spawn_with_retry_io, spawn_with_retry_sync};
    use std::cell::Cell;
    use std::io;

    fn busy() -> io::Error {
        io::Error::from(io::ErrorKind::ExecutableFileBusy)
    }

    #[test]
    fn sync_retry_recovers_after_transient_busy() {
        let attempts = Cell::new(0);
        let result = spawn_with_retry_sync(|| {
            attempts.set(attempts.get() + 1);
            if attempts.get() < 3 {
                Err(busy())
            } else {
                Ok(42)
            }
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(attempts.get(), 3);
    }

    #[test]
    fn sync_retry_gives_up_and_keeps_the_error() {
        let attempts = Cell::new(0);
        let result = spawn_with_retry_sync(|| {
            attempts.set(attempts.get() + 1);
            Err::<(), _>(busy())
        });
        assert_eq!(
            result.unwrap_err().kind(),
            io::ErrorKind::ExecutableFileBusy
        );
        assert_eq!(attempts.get(), 5);
    }

    #[test]
    fn sync_retry_passes_other_errors_through_at_once() {
        let attempts = Cell::new(0);
        let result = spawn_with_retry_sync(|| {
            attempts.set(attempts.get() + 1);
            Err::<(), _>(io::Error::from(io::ErrorKind::NotFound))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(attempts.get(), 1);
    }

    #[tokio::test]
    async fn async_retry_recovers_after_transient_busy() {
        let attempts = Cell::new(0);
        let result = spawn_with_retry_io(|| {
            attempts.set(attempts.get() + 1);
            let attempt = attempts.get();
            async move { if attempt < 3 { Err(busy()) } else { Ok(7) } }
        })
        .await;
        assert_eq!(result.unwrap(), 7);
        assert_eq!(attempts.get(), 3);
    }

    #[tokio::test]
    async fn async_retry_gives_up_and_keeps_the_error() {
        let attempts = Cell::new(0);
        let result = spawn_with_retry_io(|| {
            attempts.set(attempts.get() + 1);
            async { Err::<(), _>(busy()) }
        })
        .await;
        assert_eq!(
            result.unwrap_err().kind(),
            io::ErrorKind::ExecutableFileBusy
        );
        assert_eq!(attempts.get(), 5);
    }

    #[tokio::test]
    async fn async_retry_passes_other_errors_through_at_once() {
        let attempts = Cell::new(0);
        let result = spawn_with_retry_io(|| {
            attempts.set(attempts.get() + 1);
            async { Err::<(), _>(io::Error::from(io::ErrorKind::NotFound)) }
        })
        .await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(attempts.get(), 1);
    }
}
