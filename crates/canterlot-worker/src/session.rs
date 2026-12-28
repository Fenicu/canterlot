use std::{
    collections::{HashSet, VecDeque},
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use canterlot_journal::TruncationDecision;
use canterlot_proto::{
    limits::{
        CAPABILITY_GO_LEGACY_SHUTDOWN_V1, CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
        MAX_EVENT_BATCH_BYTES, MAX_MESSAGE_BYTES, PROTOCOL_VERSION, check_record_batch,
        valid_go_legacy_drain,
    },
    release::ReleaseGates,
    worker::v1::{
        worker_control_client::WorkerControlClient, worker_data_client::WorkerDataClient, *,
    },
};
use prost::Message;
use thiserror::Error;
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};
use tonic::{
    Request, Status,
    metadata::{Ascii, MetadataValue},
    service::Interceptor,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

use crate::{
    attachments::{AttachmentSource, ChunkStream, FetchError},
    config::{ConfigError, ConfigErrorCategory, WorkerConfig, read_token},
    exec::{
        ExecutionManager, MAX_SESSION_CATALOGS_PER_MACHINE, NamedGoOutcome, SESSION_CATALOG_WAIT,
        SessionCatalogBinding, SjRelay, valid_session_catalog_request,
    },
    media::{MediaSink, PutError},
    session_store::{StoreThread, store_mut},
    store::{
        Accept, NamedGoAdmissionAuthorized, NamedGoLocalOptInAuthorized, NamedGoLocalOptInDeferral,
        NamedGoLocalOptInOutcome, StoreError, WorkerStore,
    },
};

mod catalog;
mod data;
mod go_catalog;
mod go_native;
mod go_poll;
#[cfg(feature = "test-seams")]
mod input_audit;

/// Код выхода, когда хранилище снова доступно для записи: служба должна
/// перезапустить воркер штатно, чтобы восстановление после сбоя прошло целиком.
pub const STORAGE_RESTART_EXIT_CODE: u8 = 75;

/// Журнал с потерянным хвостом, который ещё не сверен с курсором хаба.
#[derive(Clone, Debug)]
struct TruncationCandidate {
    journal_id: Uuid,
    kind: JournalKind,
    first_stored_seq: u64,
    last_intact_seq: u64,
    acked_seq: u64,
    dir: PathBuf,
    /// Хвост действительно потерян (маркер, обрыв или порча), а не просто чистый конец
    /// файла: без сверки старый хаб не отличит потерю от нормального рестарта.
    cut: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JournalKind {
    Cj,
    Sj,
}

/// Первый отчёт сторожа после подключения: размеры к этому времени ещё могут меряться.
const WATCH_FIRST_DELAY: Duration = Duration::from_secs(90);

pub const CAPABILITY_LIMITS_FABLE_V1: &str = "limits_fable_v1";
pub const CAPABILITY_PROMPT_SUGGESTIONS_V1: &str = "prompt_suggestions_v1";
/// Статическая инструкция подсказки следующего сообщения для Pi, Codex и OpenCode.
pub const CAPABILITY_INLINE_NEXT_V1: &str = "inline_next_v1";
/// Воркер умеет регистрировать typed multiple-choice инструмент Codex только на
/// доказанном обычном корневом треде владельца и подтверждать его завершением.
pub const CAPABILITY_CODEX_MULTIPLE_CHOICE_V1: &str = "codex_multiple_choice_v1";
pub const CAPABILITY_SIDE_CHAT_V1: &str = "side_chat_v1";
/// `RunFinished` несёт конец хода (`end`): без неё хаб не отличит успех от прерванного хода.
pub const CAPABILITY_RUN_OUTCOME_V1: &str = "run_outcome_v1";
pub const CAPABILITY_SECRET_REQUESTS_V2: &str = "secret_requests_v2";
/// Хаб хранит конец входа провайдера из кадра `result`; без неё старая запись не уходит.
pub const CAPABILITY_CREDENTIAL_EXPIRY_V1: &str = "credential_expiry_v1";
/// Хаб показывает сбросы лимитов Codex; без неё воркер их не шлёт.
pub const CAPABILITY_PROVIDER_CREDITS_V1: &str = "provider_credits_v1";
/// В отчёте машины есть версии CLI и команда обновления; без неё поля пусты.
pub const CAPABILITY_CLI_VERSIONS_V1: &str = "cli_versions_v1";
/// В отчёте машины есть каталог команд и навыков; без него поле пусто.
pub const CAPABILITY_SLASH_CATALOG_V1: &str = "slash_catalog_v1";
/// Отчёт машины несёт `missing_clis`: обещанные образом, но не установленные CLI.
pub const CAPABILITY_CLI_MISSING_V1: &str = "cli_missing_v1";
pub const CAPABILITY_SCHEDULE_PRECHECK_V1: &str = "schedule_precheck_v1";
/// Воркер ведёт состояние цели и принимает команды управления ею.
pub const CAPABILITY_GOALS_V1: &str = canterlot_proto::goals::CAPABILITY_GOALS_V1;

/// Воркер объявляет и присылает полный снимок именованных профилей Go.
pub const CAPABILITY_GO_DECLARATIONS_V1: &str =
    canterlot_proto::go_declarations::CAPABILITY_GO_DECLARATIONS_V1;
/// Воркер объявляет отдельный нативный каталог подготовленных локальных профилей.
pub const CAPABILITY_GO_NATIVE_CATALOG_V1: &str =
    canterlot_proto::go_native_catalog::CAPABILITY_GO_NATIVE_CATALOG_V1;
use canterlot_proto::go_native_execution::{
    CAPABILITY_DATA_INCARNATION_V1, offers_data_incarnation,
};
use canterlot_proto::go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1;

/// Воркер предлагает нативные команды Go только после проверки локальной привязки и V4.
pub const CAPABILITY_GO_NATIVE_EXECUTION_V1: &str =
    canterlot_proto::go_native_execution::CAPABILITY_GO_NATIVE_EXECUTION_V1;

/// Воркер сообщает канонические корни работы и канонический рабочий каталог запуска.
pub const CAPABILITY_MEMORY_SCOPE_V1: &str = "memory_scope_v1";

/// Воркер выполняет команды оболочки на месте (`StartInPlaceJob`) и пишет факты задач.
/// Команды принимаются и факты пишутся только на соединении, где возможность согласована.
pub const CAPABILITY_JOBS_INPLACE_V1: &str = "jobs_inplace_v1";

/// Воркер-носитель ведёт раннеры по SSH: слушает `RunnersAssigned`, просит токены и шлёт
/// наблюдения. Объявляется только с `[[runners.ssh]]`; хаб принимает сообщения лишь от несущей.
pub const CAPABILITY_RUNNERS_V1: &str = "runners_v1";

/// Хаб принимает `stopped(machine_shutdown)`; без неё задержка выключения ничего не
/// останавливает (`shutdown.rs`).
pub const CAPABILITY_SHUTDOWN_STOP_V1: &str = "shutdown_stop_v1";
/// Воркер умеет `ForgetConversation`: убрать записи тредов Codex удалённого разговора.
pub const CAPABILITY_FORGET_CONVERSATION_V1: &str = "forget_conversation_v1";
/// Воркер отдаёт настроенные MCP-серверы CLI по запросу и присылает подключённые.
pub const CAPABILITY_MCP_SERVERS_V1: &str = "mcp_servers_v1";
/// Воркер правит пользовательские MCP-конфигурации по команде владельца.
pub const CAPABILITY_MCP_CONFIG_V1: &str = "mcp_config_v1";
/// Именованное исполнение Go; объявляется при открытом выпускном рубильнике и
/// подтверждённом локальном профиле.
pub const CAPABILITY_GO_EXECUTION_V1: &str = "go_execution_v1";
/// Воркер принимает адресный именованный опрос OpenCode Go.
pub const CAPABILITY_GO_USAGE_POLL_V1: &str = "go_usage_poll_v1";
/// Воркер принимает адресный авторитетный статус своей локальной учётной записи
/// OpenCode Go и прекращает для неё старый опрос CodexBar.
pub const CAPABILITY_GO_LEGACY_SUPPRESSION_V1: &str = "go_legacy_suppression_v1";

/// Безопасное представление исхода именованной команды для хаба: только класс и
/// закрытый код причины, без квитанций и содержимого команды.
fn named_go_outcome_kind(
    outcome: NamedGoOutcome,
) -> Option<(NamedGoCommandOutcomeKind, Option<&'static str>)> {
    use NamedGoCommandOutcomeKind as Kind;
    Some(match outcome {
        NamedGoOutcome::NotNamed => return None,
        NamedGoOutcome::Admitted => (Kind::Admitted, None),
        NamedGoOutcome::Duplicate => (Kind::Duplicate, None),
        NamedGoOutcome::Stale => (Kind::Stale, None),
        NamedGoOutcome::Rejected { reason } => (Kind::Rejected, Some(reason)),
        NamedGoOutcome::Collision => (Kind::Collision, None),
        NamedGoOutcome::DroppedInvalidId => (Kind::DroppedInvalidId, None),
    })
}

/// Собрать и проверить исход до очереди отправки: испорченный ID, чужие
/// идентификаторы соединения/поколения или вне диапазона попытка не занимают
/// ограниченную очередь и не задерживают прогресс сеанса.
fn named_go_outcome_message(
    outcome: NamedGoOutcome,
    command_id: String,
    dispatch_attempt: u32,
    restore_generation: &str,
    connection_id: Uuid,
) -> Option<ControlUp> {
    let (kind, reason) = named_go_outcome_kind(outcome)?;
    let message = NamedGoCommandOutcome {
        command_id,
        dispatch_attempt,
        restore_generation: restore_generation.to_owned(),
        connection_id: connection_id.to_string(),
        kind: kind as i32,
        reason: reason.unwrap_or_default().to_owned(),
    };
    canterlot_proto::limits::valid_named_go_command_outcome(&message).then_some(ControlUp {
        msg: Some(control_up::Msg::NamedGoCommandOutcome(message)),
    })
}

fn native_go_outcome_message(
    accept: &Accept,
    command: &Command,
    restore_generation: &str,
    connection_id: Uuid,
) -> Option<ControlUp> {
    use NativeGoCommandOutcomeKind as Kind;
    let (kind, reason) = match *accept {
        Accept::Stored { .. } | Accept::Redelivered { .. } => (Kind::Admitted, ""),
        Accept::Duplicate => (Kind::Duplicate, ""),
        Accept::Stale => (Kind::Stale, ""),
        Accept::Collision => (Kind::Collision, ""),
        Accept::DroppedInvalidId => (Kind::DroppedInvalidId, ""),
        Accept::Rejected { reason, .. } | Accept::NativeRetryBlocked { reason } => {
            (Kind::Rejected, reason)
        }
    };
    let outcome = NativeGoCommandOutcome {
        command_id: command.command_id.clone(),
        dispatch_attempt: command.dispatch_attempt,
        restore_generation: restore_generation.to_owned(),
        connection_id: connection_id.to_string(),
        kind: kind as i32,
        reason: reason.to_owned(),
    };
    canterlot_proto::go_native_execution::valid_native_go_command_outcome(&outcome).then_some(
        ControlUp {
            msg: Some(control_up::Msg::NativeGoCommandOutcome(outcome)),
        },
    )
}

/// Воркер передаёт хабу разовый запрос каталога навыков активного исполнения
/// Codex. Объявляется только при настроенном `[codex]`; само чтение возможно
/// лишь на живом сопровождении с согласованной возможностью IPC.
pub const CAPABILITY_SESSION_CATALOG_CODEX_V1: &str = "session_catalog_codex_v1";

/// Воркер передаёт хабу разовый запрос каталога навыков активного исполнения
/// Pi. Объявляется только при настроенном `[pi]`; само чтение возможно лишь
/// на живом сопровождении с согласованной возможностью IPC Pi.
pub const CAPABILITY_SESSION_CATALOG_PI_V1: &str = "session_catalog_pi_v1";
/// Воркер передаёт хабу разовый запрос каталога проектных навыков активного
/// исполнения OpenCode 2.4.6. Объявляется только при настроенном `[opencode]`
/// и согласованной возможности IPC живого сопровождения.
pub const CAPABILITY_SESSION_CATALOG_OPENCODE_V1: &str = "session_catalog_opencode_v1";

/// Воркер принимает настройку каталога моделей OpenCode из приложения и отвечает, какие
/// провайдеры ему доступны. Объявляется и без таблицы `[opencode]`: тогда ответ на запрос
/// честно говорит `not_configured`.
pub const CAPABILITY_OPENCODE_CATALOG_V1: &str = "opencode_catalog_v1";

/// Воркер умеет вход в OpenCode из приложения: короткоживущий сервер, вход по коду
/// устройства, пометка `auth_required` в каталоге и задержанный список моделей. Только на
/// проверенных версиях CLI (2.4.1, 2.4.6, 2.6.0, 2.6.1, 2.6.3 и 2.6.7): версия решает,
/// объявлять ли её.
pub const CAPABILITY_OPENCODE_LOGIN_V1: &str = "opencode_login_v1";

/// Носитель раннеров и его связь с потоком управления; создаётся только с `[[runners.ssh]]`.
struct RunnersLink {
    bridge: std::sync::Arc<crate::carrier::bridge::ControlBridge>,
    assigned: Option<watch::Receiver<Vec<crate::carrier::AssignedRunner>>>,
}

/// Останавливает задачу носителя при любом выходе из `run`.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Снимает согласованность команд носителя при любом выходе из сеанса.
struct CarrierGate(Option<std::sync::Arc<crate::carrier::commands::CarrierCommands>>);

impl Drop for CarrierGate {
    fn drop(&mut self) {
        if let Some(carrier) = &self.0 {
            carrier.set_enabled(false);
        }
    }
}

/// Снимает согласованность задач на месте при любом выходе из сеанса.
struct JobsGate(Option<std::sync::Arc<crate::jobs::JobManager>>);

impl Drop for JobsGate {
    fn drop(&mut self) {
        if let Some(jobs) = &self.0 {
            jobs.set_enabled(false);
        }
    }
}

/// Сколько запросов инструкций одного семейства ждёт обработки. Хаб держит не
/// больше четырёх на машину, поэтому очередь не растёт без предела.
const MAX_PENDING_INSTRUCTIONS: usize = 8;

/// Не вытеснять уже стоящий запрос: при полной очереди новый получает `busy`.
fn push_bounded<T>(queue: &mut std::collections::VecDeque<T>, item: T, max: usize) -> bool {
    if queue.len() >= max {
        return false;
    }
    queue.push_back(item);
    true
}

/// Ожидание каталога навыков, привязанное к этому управляющему соединению.
/// Вместе с ответом едет абсолютный срок, чтобы затор отправки не отдал
/// хабу запоздавший снимок.
type SessionCatalogFuture<'a> = Pin<
    Box<dyn Future<Output = (SessionCatalogBinding, Instant, SessionCatalogReply)> + Send + 'a>,
>;

/// Не больше машинного предела ожиданий: лишняя просьба получает отказ, а не
/// вытесняет уже идущую.
fn push_session_catalog<'a>(
    operations: &mut Vec<SessionCatalogFuture<'a>>,
    future: SessionCatalogFuture<'a>,
) -> bool {
    if operations.len() >= MAX_SESSION_CATALOGS_PER_MACHINE {
        return false;
    }
    operations.push(future);
    true
}

/// Готовый ответ снимает ровно своё ожидание; остальные продолжают идти.
async fn next_session_catalog_reply<'a>(
    operations: &mut Vec<SessionCatalogFuture<'a>>,
) -> (SessionCatalogBinding, Instant, SessionCatalogReply) {
    std::future::poll_fn(|cx| {
        let mut index = 0;
        while index < operations.len() {
            if let std::task::Poll::Ready(reply) = operations[index].as_mut().poll(cx) {
                drop(operations.swap_remove(index));
                return std::task::Poll::Ready(reply);
            }
            index += 1;
        }
        std::task::Poll::Pending
    })
    .await
}

/// Ответ каталога в очереди отправки: срок и привязка проверяются при
/// постановке и при выдаче, поэтому затор не отдаёт снимок заменённого
/// соединения.
struct CatalogOutbound {
    binding: Option<SessionCatalogBinding>,
    deadline: Instant,
    message: ControlUp,
}

fn push_catalog_outbound(
    outbound: &mut VecDeque<CatalogOutbound>,
    binding: Option<SessionCatalogBinding>,
    deadline: Instant,
    reply: SessionCatalogReply,
) {
    if Instant::now() < deadline && outbound.len() < MAX_SESSION_CATALOGS_PER_MACHINE {
        outbound.push_back(CatalogOutbound {
            binding,
            deadline,
            message: ControlUp {
                msg: Some(control_up::Msg::SessionCatalog(reply)),
            },
        });
    }
}

/// Снимает просроченные и относящиеся к заменённому соединению ответы:
/// держать их до отправки нельзя, даже если канал освободится позже.
fn prune_catalog_outbound<F: Fn(&SessionCatalogBinding) -> bool>(
    outbound: &mut VecDeque<CatalogOutbound>,
    current: &F,
) {
    let now = Instant::now();
    outbound.retain(|item| now < item.deadline && item.binding.as_ref().is_none_or(current));
}

/// Следующий живой ответ. Привязка перепроверяется после ожидания permit:
/// снимок, чьё соединение сменилось, не уходит хабу.
fn pop_catalog_outbound<F: Fn(&SessionCatalogBinding) -> bool>(
    outbound: &mut VecDeque<CatalogOutbound>,
    current: &F,
) -> Option<ControlUp> {
    let now = Instant::now();
    while let Some(item) = outbound.pop_front() {
        if now >= item.deadline {
            continue;
        }
        if let Some(binding) = &item.binding
            && !current(binding)
        {
            continue;
        }
        return Some(item.message);
    }
    None
}

#[cfg(test)]
mod session_catalog_queue_tests {
    use super::*;

    fn reply() -> SessionCatalogReply {
        SessionCatalogReply {
            request: None,
            status: SessionCatalogStatus::Busy as i32,
            snapshot_id: String::new(),
            entries: Vec::new(),
        }
    }

    fn binding() -> SessionCatalogBinding {
        SessionCatalogBinding {
            execution_id: Uuid::now_v7(),
            conversation_id: Uuid::now_v7(),
            generation: 1,
            attachment: 7,
        }
    }

    #[test]
    fn expired_catalog_replies_are_not_sent() {
        let mut outbound = VecDeque::new();
        let deadline = crate::exec::session_catalog_deadline(Duration::ZERO);
        push_catalog_outbound(&mut outbound, None, deadline, reply());
        let current = |_: &SessionCatalogBinding| true;
        prune_catalog_outbound(&mut outbound, &current);
        assert!(outbound.is_empty());
        assert!(pop_catalog_outbound(&mut outbound, &current).is_none());
    }

    #[test]
    fn live_catalog_reply_keeps_its_slot() {
        let mut outbound = VecDeque::new();
        push_catalog_outbound(
            &mut outbound,
            None,
            crate::exec::session_catalog_deadline(Duration::from_secs(1)),
            reply(),
        );
        let current = |_: &SessionCatalogBinding| true;
        prune_catalog_outbound(&mut outbound, &current);
        assert_eq!(outbound.len(), 1);
        assert!(pop_catalog_outbound(&mut outbound, &current).is_some());
        assert!(outbound.is_empty());
    }

    #[test]
    fn a_reply_bound_to_a_replaced_link_is_dropped_even_when_ready() {
        let mut outbound = VecDeque::new();
        push_catalog_outbound(
            &mut outbound,
            Some(binding()),
            crate::exec::session_catalog_deadline(Duration::from_secs(1)),
            reply(),
        );
        let replaced = |_: &SessionCatalogBinding| false;
        assert!(pop_catalog_outbound(&mut outbound, &replaced).is_none());
        assert!(outbound.is_empty());
    }

    #[tokio::test]
    async fn a_completed_operation_keeps_its_binding_until_final_dequeue() {
        let binding = binding();
        let deadline = crate::exec::session_catalog_deadline(Duration::from_secs(1));
        let mut operations: Vec<SessionCatalogFuture<'_>> = Vec::new();
        operations.push(Box::pin(async move { (binding, deadline, reply()) }));
        let (binding, deadline, reply) = next_session_catalog_reply(&mut operations).await;
        let mut outbound = VecDeque::new();
        push_catalog_outbound(&mut outbound, Some(binding), deadline, reply);
        let live = |_: &SessionCatalogBinding| true;
        prune_catalog_outbound(&mut outbound, &live);
        assert_eq!(outbound.len(), 1);
        assert!(pop_catalog_outbound(&mut outbound, &live).is_some());
    }

    #[test]
    fn a_replaced_link_is_pruned_before_waiting_for_a_permit() {
        let mut outbound = VecDeque::new();
        push_catalog_outbound(
            &mut outbound,
            Some(binding()),
            crate::exec::session_catalog_deadline(Duration::from_secs(1)),
            reply(),
        );
        let replaced = |_: &SessionCatalogBinding| false;
        prune_catalog_outbound(&mut outbound, &replaced);
        assert!(outbound.is_empty());
    }
}

/// Воркер понимает `StartExecution.remote` и отказывает пути, не равному своему
/// каноническому виду (`workdir_not_canonical`).
pub const CAPABILITY_REMOTE_SPAWN_V1: &str = "remote_spawn_v1";

pub const OPTIONAL_CAPABILITIES: &[&str] = &[
    "exec_v1",
    "pilot_v1",
    CAPABILITY_LIMITS_FABLE_V1,
    "instructions_v1",
    "workdir_suggest_v1",
    "todo_v1",
    "compact_v1",
    "background_v1",
    "session_tools_v1",
    "owner_exit_v1",
    "owner_instructions_v1",
    "instructions_write_v1",
    "claude_histories_v1",
    "send_now_v1",
    "guarded_interrupt_v1",
    "alarms_v1",
    "nudge_v1",
    "path_probe_v1",
    "git_merge_probe_v1",
    "resource_lease_v1",
    "watchdog_v1",
    CAPABILITY_PROMPT_SUGGESTIONS_V1,
    CAPABILITY_INLINE_NEXT_V1,
    CAPABILITY_CODEX_MULTIPLE_CHOICE_V1,
    CAPABILITY_SIDE_CHAT_V1,
    CAPABILITY_RUN_OUTCOME_V1,
    CAPABILITY_SECRET_REQUESTS_V2,
    CAPABILITY_CREDENTIAL_EXPIRY_V1,
    CAPABILITY_PROVIDER_CREDITS_V1,
    CAPABILITY_CLI_VERSIONS_V1,
    CAPABILITY_SLASH_CATALOG_V1,
    CAPABILITY_CLI_MISSING_V1,
    CAPABILITY_SCHEDULE_PRECHECK_V1,
    CAPABILITY_GOALS_V1,
    CAPABILITY_MEMORY_SCOPE_V1,
    CAPABILITY_MCP_SERVERS_V1,
    CAPABILITY_MCP_CONFIG_V1,
    CAPABILITY_OPENCODE_CATALOG_V1,
    CAPABILITY_OPENCODE_LOGIN_V1,
    CAPABILITY_JOBS_INPLACE_V1,
    CAPABILITY_REMOTE_SPAWN_V1,
    CAPABILITY_RUNNERS_V1,
    CAPABILITY_SHUTDOWN_STOP_V1,
    CAPABILITY_FORGET_CONVERSATION_V1,
    CAPABILITY_JOURNAL_SEAL_V1,
];

/// Точка обрезки журнала сверяется с курсором хаба на рукопожатии: без неё воркер с
/// потерянным хвостом не пишет и не может отличить продолжение от запечатывания.
pub const CAPABILITY_JOURNAL_SEAL_V1: &str = "journal_seal_v1";

/// Возможности, которые воркер объявляет хабу. Без таблицы `[claude_code]` Claude Code
/// игнорируется целиком, поэтому истории его бесед не объявляются. Вход OpenCode — только
/// на версии CLI, которую проверили T0: на другой API входа не обещан.
pub fn advertised_capabilities(config: &WorkerConfig, opencode_login: bool) -> Vec<String> {
    OPTIONAL_CAPABILITIES
        .iter()
        .filter(|cap| **cap != "claude_histories_v1" || config.claude_code.is_some())
        .filter(|cap| **cap != CAPABILITY_RUNNERS_V1 || !config.runners.ssh.is_empty())
        .filter(|cap| **cap != CAPABILITY_OPENCODE_LOGIN_V1 || opencode_login)
        .filter(|cap| **cap != CAPABILITY_CODEX_MULTIPLE_CHOICE_V1 || config.codex.is_some())
        .map(|cap| (*cap).to_owned())
        .collect()
}

/// Возможности с явным выпускным набором: выпуск открывает возможности Go и
/// выключает отложенный каталог навыков на рукопожатии. Тестовый шов добавляет
/// каталоги только при включённом рубильнике и настроенном харнессе.
fn advertised_capabilities_with(
    config: &WorkerConfig,
    opencode_login: bool,
    release: ReleaseGates,
    go_execution_active: bool,
    native_go_active: bool,
) -> Vec<String> {
    let mut capabilities = advertised_capabilities(config, opencode_login);
    if release.project_skills_catalog() && config.codex.is_some() {
        capabilities.push(CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned());
    }
    if release.project_skills_catalog() && config.pi.is_some() {
        capabilities.push(CAPABILITY_SESSION_CATALOG_PI_V1.to_owned());
    }
    if release.project_skills_catalog() && config.opencode.is_some() {
        capabilities.push(CAPABILITY_SESSION_CATALOG_OPENCODE_V1.to_owned());
    }
    if release.go_declarations() {
        capabilities.push(CAPABILITY_GO_DECLARATIONS_V1.to_owned());
        if !config.go_profiles.is_empty() {
            capabilities.push(CAPABILITY_GO_NATIVE_CATALOG_V1.to_owned());
        }
    }
    if release.go_execution() && go_execution_active {
        capabilities.push(CAPABILITY_GO_EXECUTION_V1.to_owned());
    }
    if release.go_native_execution() && native_go_active {
        capabilities.push(CAPABILITY_GO_NATIVE_EXECUTION_V1.to_owned());
        capabilities.push(CAPABILITY_DATA_INCARNATION_V1.to_owned());
        capabilities.push(CAPABILITY_GO_NATIVE_INPUT_READY_V1.to_owned());
    }
    if release.go_usage_poll() {
        capabilities.push(CAPABILITY_GO_USAGE_POLL_V1.to_owned());
        capabilities.push(CAPABILITY_GO_LEGACY_SUPPRESSION_V1.to_owned());
        capabilities.push(CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1.to_owned());
        capabilities.push(CAPABILITY_GO_LEGACY_SHUTDOWN_V1.to_owned());
    }
    capabilities
}

/// Нативный форк родной сессии для «Ветки отсюда». Как и в контракте хаба, возможность
/// объявляется отдельной записью на харнесс: `fork_at_v1:claude_code`, `fork_at_v1:codex`.
pub const CAPABILITY_FORK_AT_V1: &str = "fork_at_v1";

/// Возможность нативного форка для одного харнесса.
pub fn fork_at_capability(harness: &str) -> String {
    format!("{CAPABILITY_FORK_AT_V1}:{harness}")
}

/// Возможности нативного форка по установленным версиям CLI: харнесс без таблицы или
/// без поддержки флагов форка не объявляется. OpenCode и Pi нативный форк не объявляют.
pub fn fork_at_capabilities(
    config: &WorkerConfig,
    claude: Option<&crate::adapter::claude_code::version::CliVersion>,
    codex: Option<&crate::adapter::codex::version::CliVersion>,
) -> Vec<String> {
    let mut capabilities = Vec::new();
    if config.claude_code.is_some()
        && claude.is_some_and(crate::adapter::claude_code::version::supports_fork)
    {
        capabilities.push(fork_at_capability("claude_code"));
    }
    if config.codex.is_some() && codex.is_some_and(crate::adapter::codex::version::supports_fork) {
        capabilities.push(fork_at_capability("codex"));
    }
    capabilities
}

/// Провайдеры, чьи лимиты воркер опрашивает вне сессий: по одному на включённый харнесс.
pub fn polled_providers(config: &WorkerConfig) -> Vec<&'static str> {
    let mut providers = Vec::new();
    if config.claude_code.is_some() && !config.container.enabled {
        providers.push("claude");
    }
    if config.codex.is_some() {
        providers.push("codex");
    }
    if config.opencode.is_some() && !config.container.enabled {
        providers.push("opencode");
    }
    providers
}

/// Корни инструкций владельца для обзора и чтения: без `[claude_code]` пути Claude Code выключены.
pub fn owner_roots(
    config: &WorkerConfig,
    home: &std::path::Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> crate::machine::owner_instructions::OwnerRoots {
    let roots = crate::machine::owner_instructions::OwnerRoots::from_env(
        home,
        env,
        config.codex.as_ref().and_then(|c| c.owner_home.as_deref()),
        config
            .opencode
            .as_ref()
            .and_then(|c| c.owner_config.as_deref()),
    );
    if config.claude_code.is_some() {
        roots
    } else {
        roots.without_claude()
    }
}

/// Ответ на список историй Claude Code. Выключенный харнесс отвечает пустым списком и
/// каталога не читает, даже если хаб прислал запрос напрямую.
pub fn claude_histories_reply(
    enabled: bool,
    request: ListClaudeHistories,
    excluded: std::collections::HashSet<String>,
    config_dir: std::path::PathBuf,
) -> ClaudeHistories {
    let items = if enabled {
        crate::machine::claude_history::list_histories(&request.workdir, &config_dir, &excluded)
    } else {
        Vec::new()
    };
    ClaudeHistories {
        request_id: request.request_id,
        items: items
            .into_iter()
            .map(|item| ClaudeHistory {
                id: item.id,
                modified_at_ms: item.modified_at_ms,
                size: item.size,
                preview: item.preview,
            })
            .collect(),
    }
}

/// Историческая пустая метка старого хаба значит `owner` только у машины, чья
/// локальная запись провайдера действительно `owner`. Чужая метка не становится
/// своим адресом и не выбирается по умолчанию; без раздела OpenCode старого
/// адреса нет вовсе.
fn legacy_address_matches(config: &WorkerConfig, provider: &str, account: &str) -> Option<String> {
    let local = match provider {
        "opencode" => config.opencode.as_ref().map(|cfg| cfg.account.as_str())?,
        _ => config.account_for_provider(provider),
    };
    if account.is_empty() {
        (local == canterlot_proto::limits::OWNER_ACCOUNT).then(|| local.to_owned())
    } else {
        (account == local).then(|| local.to_owned())
    }
}

/// Снимок применяется целиком: все вложенные окна должны называть тот же
/// провайдер и тот же подтверждённый адрес. Чужая метка внутри не стирает и не
/// заменяет локальную запись.
fn legacy_snapshot_matches(config: &WorkerConfig, snapshot: &LimitsSnapshot) -> bool {
    let Some(account) = legacy_address_matches(config, &snapshot.provider, &snapshot.account)
    else {
        return false;
    };
    snapshot.current.iter().all(|observation| {
        let inner = if observation.account.is_empty() {
            canterlot_proto::limits::OWNER_ACCOUNT
        } else {
            observation.account.as_str()
        };
        (observation.provider.is_empty() || observation.provider == snapshot.provider)
            && inner == account.as_str()
    })
}

#[derive(Clone)]
pub struct CachedLimits {
    pub observations: Vec<LimitObservation>,
    pub weekly_reserve_active: bool,
    pub received_at: Instant,
}
#[derive(Clone, Default)]
pub struct LimitsCache(
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, CachedLimits>>>,
);
impl LimitsCache {
    pub fn get(&self, provider: &str) -> Option<CachedLimits> {
        self.0
            .lock()
            .expect("limits cache lock")
            .get(provider)
            .cloned()
    }
    pub fn update(&self, snapshot: LimitsSnapshot) {
        self.0.lock().expect("limits cache lock").insert(
            snapshot.provider,
            CachedLimits {
                observations: snapshot.current,
                weekly_reserve_active: snapshot.weekly_reserve_active,
                received_at: Instant::now(),
            },
        );
    }
    pub fn clear(&self, provider: &str) {
        self.0.lock().expect("limits cache lock").remove(provider);
    }
}
#[derive(Clone, Default)]
pub(super) struct JournalDiagnostics(
    std::sync::Arc<std::sync::Mutex<std::collections::HashSet<Uuid>>>,
    std::sync::Arc<std::sync::Mutex<std::collections::HashSet<Uuid>>>,
);
impl JournalDiagnostics {
    /// Журнал, чью запись хаб не принимает, ждёт нового сеанса: новая версия хаба или воркера
    /// начинает именно его. Диапазон не подтверждён и остаётся в журнале.
    pub(super) fn refused(&self, journal: Uuid, reason: &str) {
        if self
            .1
            .lock()
            .expect("journal diagnostics lock")
            .insert(journal)
        {
            tracing::error!(journal_id=%journal,kind="journal_refused",reason,"hub refused a journal record; journal parked until the next session");
        }
    }

    pub(super) fn parked(&self) -> std::collections::HashSet<Uuid> {
        self.1.lock().expect("journal diagnostics lock").clone()
    }

    pub(super) fn withheld(&self, journal: Uuid) {
        if self
            .0
            .lock()
            .expect("journal diagnostics lock")
            .insert(journal)
        {
            tracing::warn!(journal_id=%journal,kind="journal_withheld","journal capability missing");
        }
    }
}

/// Отказ определяется записью журнала: повтор упрётся в неё же до обновления хаба или воркера.
pub const REFUSED_RECORDS: [&str; 7] = [
    "unknown_record",
    "invalid_record",
    "rejected_value",
    "foreign_journal",
    "foreign_execution",
    "journal_kind_mismatch",
    "execution",
];

fn refused_record(message: &str) -> bool {
    REFUSED_RECORDS.contains(&message)
}

pub fn try_send_metrics(tx: &mpsc::Sender<ControlUp>, metrics: MachineMetrics) -> bool {
    let message = ControlUp {
        msg: Some(control_up::Msg::MachineMetrics(metrics)),
    };
    message.encoded_len() <= MAX_MESSAGE_BYTES && tx.try_send(message).is_ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionState {
    Disconnected,
    Connecting,
    Handshaking,
    Reconciling,
    Live,
    ControlOnly,
    Backoff { last_error: ErrorKind },
    Rejected { reason: i32, retryable: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreErrorKind {
    InsecureDataDir,
    NeedsReopen,
    Io,
    Journal,
    CjAckBeyondEnd,
    CjSealed,
    LocalSealed,
    InvalidCommandId,
    Limits,
    Decode,
    Metadata,
    EncodeMetadata,
    MetadataUtf8,
}

impl StoreError {
    pub fn kind(&self) -> StoreErrorKind {
        match self {
            Self::InsecureDataDir => StoreErrorKind::InsecureDataDir,
            Self::NeedsReopen => StoreErrorKind::NeedsReopen,
            Self::Io(_) => StoreErrorKind::Io,
            Self::Journal(_) => StoreErrorKind::Journal,
            Self::CjAckBeyondEnd => StoreErrorKind::CjAckBeyondEnd,
            Self::CjSealed => StoreErrorKind::CjSealed,
            Self::LocalSealed(_) => StoreErrorKind::LocalSealed,
            Self::InvalidCommandId(_) => StoreErrorKind::InvalidCommandId,
            Self::Limits(_) => StoreErrorKind::Limits,
            Self::Decode(_) => StoreErrorKind::Decode,
            Self::Metadata(_) => StoreErrorKind::Metadata,
            Self::EncodeMetadata(_) => StoreErrorKind::EncodeMetadata,
            Self::MetadataUtf8(_) => StoreErrorKind::MetadataUtf8,
            Self::ReaderFloor(_)
            | Self::ReaderFloorBlocked
            | Self::NativeRestoreGenerationMismatch => StoreErrorKind::Metadata,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Hub(tonic::Code),
    Store(StoreErrorKind),
    Rejected(i32),
    Config,
    Io,
    Transport,
    Timeout,
    Protocol,
    RestoreGenerationChanged,
    GenerationMismatch,
    StateDivergence,
    InvalidConfig,
    StoreThread,
    Execution,
    Storage,
    JournalSealUnsupported,
}

#[derive(Debug, Error)]
pub enum WorkerError {
    #[error("handshake rejected: reason={reason}, retryable={retryable}")]
    Rejected { reason: i32, retryable: bool },
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("worker I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("session transport failed")]
    Transport,
    #[error("hub status: {code}: {message}")]
    Hub { code: tonic::Code, message: String },
    #[error("execution manager failed")]
    Execution,
    #[error("store thread failed")]
    StoreThread,
    #[error("worker data store is writable again; restarting worker")]
    StorageRestart,
    #[error("session receipt or handshake timed out")]
    Timeout,
    #[error("invalid session message")]
    Protocol,
    #[error("hub restore generation changed; restore reconciliation is required")]
    RestoreGenerationChanged,
    #[error(
        "configured restore generation differs from persisted generation; re-pairing is required"
    )]
    GenerationMismatch,
    #[error("hub and worker journal cursors diverged")]
    StateDivergence,
    #[error("hub does not reconcile lost journal tails; updating the hub first is required")]
    JournalSealUnsupported,
    #[error("CJ is sealed; local recovery is required")]
    CjSealed,
    #[error("invalid worker timers or credential metadata")]
    InvalidConfig,
}

impl WorkerError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Hub { code, .. } => ErrorKind::Hub(*code),
            Self::Store(error) => ErrorKind::Store(error.kind()),
            Self::Rejected { reason, .. } => ErrorKind::Rejected(*reason),
            Self::Config(_) => ErrorKind::Config,
            Self::Io(_) => ErrorKind::Io,
            Self::Transport => ErrorKind::Transport,
            Self::Timeout => ErrorKind::Timeout,
            Self::Protocol => ErrorKind::Protocol,
            Self::RestoreGenerationChanged => ErrorKind::RestoreGenerationChanged,
            Self::GenerationMismatch => ErrorKind::GenerationMismatch,
            Self::StateDivergence => ErrorKind::StateDivergence,
            Self::JournalSealUnsupported => ErrorKind::JournalSealUnsupported,
            Self::CjSealed => ErrorKind::Store(StoreErrorKind::CjSealed),
            Self::InvalidConfig => ErrorKind::InvalidConfig,
            Self::StoreThread => ErrorKind::StoreThread,
            Self::Execution => ErrorKind::Execution,
            Self::StorageRestart => ErrorKind::Storage,
        }
    }

    /// Слово для `<data_dir>/fatal`, если воркер сам не оправится и носителю нужно действие.
    pub fn fatal_reason(&self) -> Option<&'static str> {
        match self {
            Self::Hub {
                code: tonic::Code::Unauthenticated,
                ..
            }
            | Self::Rejected {
                retryable: false, ..
            } => Some(crate::fatal::UNAUTHENTICATED),
            Self::RestoreGenerationChanged | Self::GenerationMismatch | Self::StateDivergence => {
                Some(crate::fatal::RESTORE_GENERATION)
            }
            Self::JournalSealUnsupported => Some(crate::fatal::JOURNAL_SEAL_UNSUPPORTED),
            Self::CjSealed => Some(crate::fatal::JOURNAL_SEALED),
            Self::InvalidConfig => Some(crate::fatal::CONFIG),
            Self::Config(error) => error.fatal_reason(),
            Self::Store(error) => error.fatal_reason(),
            _ => None,
        }
    }

    /// Код выхода процесса, если ошибка требует штатного перезапуска службы.
    pub fn exit_code(&self) -> Option<u8> {
        matches!(self, Self::StorageRestart).then_some(STORAGE_RESTART_EXIT_CODE)
    }
}

/// Соединитель `hub_dial`: любой адрес из `hub_url` ведёт в один Unix-сокет. Имя из `hub_url`
/// остаётся только для TLS, поэтому сертификат хаба проверяется как при прямом соединении.
fn unix_connector(
    path: &std::path::Path,
) -> impl tower::Service<
    tonic::codegen::http::Uri,
    Response = hyper_util::rt::TokioIo<tokio::net::UnixStream>,
    Error = std::io::Error,
    Future = impl Send,
> + Send
+ 'static {
    let path = path.to_path_buf();
    tower::service_fn(move |_: tonic::codegen::http::Uri| {
        let path = path.clone();
        async move {
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(
                tokio::net::UnixStream::connect(path).await?,
            ))
        }
    })
}

async fn dial_hub(
    endpoint: &Endpoint,
    dial: Option<&std::path::Path>,
) -> Result<tonic::transport::Channel, tonic::transport::Error> {
    match dial {
        Some(path) => endpoint.connect_with_connector(unix_connector(path)).await,
        None => endpoint.connect().await,
    }
}

fn dial_hub_lazy(endpoint: &Endpoint, dial: Option<&std::path::Path>) -> tonic::transport::Channel {
    match dial {
        Some(path) => endpoint.connect_with_connector_lazy(unix_connector(path)),
        None => endpoint.connect_lazy(),
    }
}

#[derive(Clone)]
struct Bearer(MetadataValue<Ascii>);

pub struct GrpcAttachmentSource {
    client: WorkerDataClient<
        tonic::service::interceptor::InterceptedService<tonic::transport::Channel, Bearer>,
    >,
}

impl GrpcAttachmentSource {
    pub fn from_data_channel(
        channel: tonic::transport::Channel,
        credential: MetadataValue<Ascii>,
    ) -> Self {
        Self {
            client: WorkerDataClient::with_interceptor(channel, Bearer(credential))
                .max_encoding_message_size(MAX_MESSAGE_BYTES)
                .max_decoding_message_size(MAX_MESSAGE_BYTES),
        }
    }
}

fn fetch_error(status: Status) -> FetchError {
    match status.code() {
        tonic::Code::NotFound | tonic::Code::PermissionDenied => FetchError::NotFound,
        tonic::Code::OutOfRange | tonic::Code::InvalidArgument => FetchError::SizeMismatch,
        _ => FetchError::Transport,
    }
}

#[async_trait::async_trait]
impl AttachmentSource for GrpcAttachmentSource {
    async fn open(&self, attachment_id: Uuid, offset: u64) -> Result<ChunkStream, FetchError> {
        use tokio_stream::StreamExt;
        let stream = self
            .client
            .clone()
            .fetch_attachment(FetchAttachmentRequest {
                attachment_id: attachment_id.to_string(),
                offset,
            })
            .await
            .map_err(fetch_error)?
            .into_inner();
        Ok(Box::pin(stream.map(|chunk| chunk.map_err(fetch_error))))
    }
}

/// Загрузка картинок агента по отдельному соединению HTTP/2: поток SJ и управление её не ждут.
pub struct GrpcMediaSink {
    client: WorkerDataClient<
        tonic::service::interceptor::InterceptedService<tonic::transport::Channel, Bearer>,
    >,
}

/// Вызовы инструментов агента в хаб через канал данных: то же соединение, что и вложения.
pub struct GrpcAgentCaller {
    client: WorkerDataClient<
        tonic::service::interceptor::InterceptedService<tonic::transport::Channel, Bearer>,
    >,
}

#[async_trait::async_trait]
impl crate::exec::AgentCaller for GrpcAgentCaller {
    async fn call(
        &self,
        request: canterlot_proto::worker::v1::AgentCallRequest,
    ) -> Result<canterlot_proto::worker::v1::AgentCallResponse, tonic::Status> {
        self.client
            .clone()
            .agent_call(request)
            .await
            .map(|response| response.into_inner())
    }
}

fn put_error(status: &Status) -> PutError {
    match status.code() {
        tonic::Code::AlreadyExists => PutError::Conflict,
        tonic::Code::DataLoss => PutError::Corrupt,
        tonic::Code::InvalidArgument => PutError::from_invalid_argument(status.message()),
        tonic::Code::NotFound
        | tonic::Code::PermissionDenied
        | tonic::Code::FailedPrecondition
        | tonic::Code::OutOfRange
        | tonic::Code::Unimplemented => PutError::Rejected,
        _ => PutError::Transport,
    }
}

#[async_trait::async_trait]
impl MediaSink for GrpcMediaSink {
    async fn put(&self, header: MediaHeader, mut file: tokio::fs::File) -> Result<(), PutError> {
        use tokio::io::AsyncReadExt;
        let media_id = header.media_id.clone();
        let (frames, rx) = mpsc::channel(2);
        // Файл читается кусками по мере отправки: в памяти не больше пары чанков.
        let producer = tokio::spawn(async move {
            let first = MediaChunk {
                part: Some(media_chunk::Part::Header(header)),
            };
            if frames.send(first).await.is_err() {
                return Ok(());
            }
            loop {
                let mut data = vec![0; canterlot_proto::limits::MAX_FILE_CHUNK_BYTES];
                let read = file.read(&mut data).await?;
                if read == 0 {
                    return Ok::<_, std::io::Error>(());
                }
                data.truncate(read);
                let chunk = MediaChunk {
                    part: Some(media_chunk::Part::Data(data)),
                };
                if frames.send(chunk).await.is_err() {
                    return Ok(());
                }
            }
        });
        let response = self.client.clone().put_media(ReceiverStream::new(rx)).await;
        producer.abort();
        match response {
            Ok(stored) if stored.get_ref().media_id == media_id => Ok(()),
            Ok(_) => Err(PutError::Rejected),
            Err(status) => Err(put_error(&status)),
        }
    }
}

impl Interceptor for Bearer {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        request
            .metadata_mut()
            .insert("authorization", self.0.clone());
        Ok(request)
    }
}

#[cfg(all(test, feature = "test-seams"))]
type InstallTestActor = Box<dyn FnOnce(&ExecutionManager) + Send>;

pub struct Worker {
    #[cfg(feature = "fault-injection")]
    probe: crate::fault_injection::SessionProbe,
    #[cfg(test)]
    command_gate: Option<std::sync::Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    pub(super) machine_send_gate: Option<std::sync::Arc<MachineSendGate>>,
    /// Выпускные рубильники: в бою всегда [`ReleaseGates::RELEASE`].
    release: ReleaseGates,
    #[cfg(feature = "test-seams")]
    input_reconciliation: bool,
    #[cfg(feature = "test-seams")]
    control_opened: bool,
    config: WorkerConfig,
    config_path: Option<PathBuf>,
    store: StoreThread,
    state: watch::Sender<SessionState>,
    runtime_dir: Option<PathBuf>,
    /// Оболочка задач на месте; `None` — этот же исполняемый файл.
    job_shim_exe: Option<PathBuf>,
    #[cfg(feature = "test-seams")]
    native_cli_identity_checkpoint: Option<tokio::sync::oneshot::Sender<()>>,
    manager: Option<ExecutionManager>,
    relay: Option<mpsc::Receiver<SjRelay>>,
    limits_cache: LimitsCache,
    limits_source: std::sync::Arc<dyn crate::machine::limits::LimitsSource>,
    live_limits: crate::machine::limits::LiveLimits,
    idle_ticker: crate::machine::limits::IdleTicker,
    metrics: std::sync::Arc<dyn crate::machine::metrics::MetricsSource>,
    /// Сбор метрик живёт дольше одного подключения: в полёте не больше одного.
    /// Эпоха отличает результат, начатый до переподключения.
    metrics_task: Option<(u64, MetricsFuture)>,
    metrics_epoch: u64,
    /// Конец `CJ` при открытии уже сверен с курсором хаба на первом рукопожатии.
    cj_open_checked: bool,
    watchdog: std::sync::Arc<crate::machine::watch::Watchdog>,
    /// systemd watchdog: пинги шлёт только главный цикл сессии.
    systemd_watchdog: crate::watchdog::SystemdWatchdog,
    workdirs: crate::machine::workdirs::WorkdirSuggester,
    catalogs: std::sync::Arc<catalog::Catalogs>,
    /// Одна попытка входа в OpenCode на машину: живёт дольше соединения.
    login: std::sync::Arc<crate::adapter::opencode::login::Login>,
    catalog_retry_delays: Option<Vec<Duration>>,
    catalog_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Общий на каталог данных предел блокирующих сверок нативного каталога.
    native_catalog_runtime: std::sync::Arc<go_native::NativeCatalogRuntime>,
    #[cfg(feature = "fault-injection")]
    native_refresh: Option<Duration>,
    /// Фоновые задачи нативного каталога: старые перерабатываются без
    /// ожидания блокирующей сверки на пути нового соединения.
    native_catalog_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Уборка файлов секретов: живёт столько же, сколько менеджер исполнений.
    sweeper: Option<tokio::task::JoinHandle<()>>,
    lease: Option<crate::lease::server::LeaseServer>,
    /// Версия хаба и время последнего принятого рукопожатия для `canterlot-worker status`.
    hub_link: std::sync::Arc<std::sync::Mutex<(Option<String>, Option<String>)>>,
    /// Сокет `canterlot-worker job run`; только у несущей.
    owner_jobs: Option<crate::owner_jobs::server::OwnerJobServer>,
    runners: Option<RunnersLink>,
    /// Общий ленивый опросчик именованных профилей Go: живёт дольше одного соединения.
    go_poll_starter: std::sync::Arc<go_poll::SharedNamedGoPollStarter>,
    // Обрыв потока не доказывает, что CodexBar уже закончил опрос.
    legacy_go_operation: Option<LegacyGoOperation>,
    legacy_go_uncertain: Option<LegacyGoUncertain>,
    /// Допуск именованных команд после локального первого включения под барьером.
    named_go_authorization: Option<NamedGoAdmissionAuthorized>,
    #[cfg(test)]
    go_poll_test_start: Option<go_poll::NamedGoPollStart>,
    #[cfg(all(test, feature = "test-seams"))]
    install_test_actor: Option<InstallTestActor>,
    #[cfg(all(test, feature = "test-seams", feature = "fault-injection"))]
    pause_test_readiness: Option<mpsc::Receiver<ControlUp>>,
    #[cfg(all(test, feature = "test-seams"))]
    audit_events: Option<mpsc::Sender<input_audit::Event>>,
    #[cfg(feature = "test-seams")]
    legacy_go_status_watch: Option<tokio::sync::watch::Sender<Option<bool>>>,
    #[cfg(feature = "test-seams")]
    go_catalog_source: Option<std::sync::Arc<dyn crate::machine::go_discovery::GoCatalogDiscovery>>,
    #[cfg(feature = "test-seams")]
    go_catalog_prober: Option<std::sync::Arc<dyn crate::machine::go_catalog::GoCatalogProber>>,
    #[cfg(feature = "test-seams")]
    go_catalog_schedule: Option<crate::machine::go_catalog::GoCatalogSchedule>,
    /// Триггер немедленного обновления каталогов Go после переподключения.
    go_catalog_refresh: Option<std::sync::Arc<tokio::sync::Notify>>,
}

type MetricsFuture = Pin<
    Box<dyn Future<Output = Result<MachineMetrics, crate::machine::metrics::MetricsError>> + Send>,
>;

type LimitsFuture = Pin<Box<dyn Future<Output = crate::machine::limits::LimitsFetch> + Send>>;

/// Кто просит опрос лимитов: тик простоя, проверка пробуждения хаба или владелец кнопкой.
#[derive(Clone, Copy)]
enum PollKind {
    Idle,
    Hub,
    OwnerRefresh,
}

const LEGACY_GO_RETIRED: &str = "legacy-go-retired";

// При umask 0002 обычное создание оставляет группу с правом записи,
// и воркер отвергает собственную отметку при проверке квитанции.
fn create_legacy_go_marker(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn legacy_go_retired(dir: &Path) -> bool {
    !matches!(fs::symlink_metadata(dir.join(LEGACY_GO_RETIRED)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn read_legacy_shutdown(dir: &Path) -> std::io::Result<(fs::File, String)> {
    use crate::machine::nofollow;
    use std::{
        io::{ErrorKind, Read},
        os::unix::fs::MetadataExt,
    };
    let root = nofollow::open_dir(&fs::canonicalize(dir)?)?;
    let mut file = nofollow::open_file(&root, LEGACY_GO_RETIRED)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.len() != 36
        || meta.nlink() != 1
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o022 != 0
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut fence = String::new();
    file.read_to_string(&mut fence)?;
    if !Uuid::parse_str(&fence).is_ok_and(|id| !id.is_nil() && id.to_string() == fence) {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok((file, fence))
}

// Новая отметка получает новый UUID. Потеря файла между подключениями
// требует повторной проверки владельцем, даже при том же журнале.
fn persist_legacy_shutdown(dir: &Path) -> std::io::Result<String> {
    use std::io::{ErrorKind, Write};
    let path = dir.join(LEGACY_GO_RETIRED);
    let fence = match create_legacy_go_marker(&path) {
        Ok(mut file) => {
            let fence = Uuid::now_v7().to_string();
            file.write_all(fence.as_bytes())?;
            file.sync_all()?;
            fence
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let (file, fence) = read_legacy_shutdown(dir)?;
            file.sync_all()?;
            fence
        }
        Err(e) => return Err(e),
    };
    fs::File::open(dir)?.sync_all()?;
    Ok(fence)
}

const LEGACY_GO_IN_FLIGHT: &str = "legacy-go-in-flight";

struct LegacyGoOperation {
    current: bool,
    account: String,
    stopping: watch::Sender<bool>,
    read: LimitsFuture,
}

#[derive(Clone, Eq, PartialEq)]
enum LegacyGoUncertain {
    Interrupted { account: String, identity: String },
    Unknown,
}

impl LegacyGoUncertain {
    fn load(data_dir: &Path) -> Option<Self> {
        use crate::machine::nofollow;
        use std::{io::Read, os::unix::fs::MetadataExt};
        let Ok(dir) = fs::canonicalize(data_dir)
            .and_then(|path| nofollow::open_dir(&path).map_err(std::io::Error::from))
        else {
            return Some(Self::Unknown);
        };
        let mut file = match nofollow::open_file(&dir, LEGACY_GO_IN_FLIGHT) {
            Ok(file) => file,
            Err(rustix::io::Errno::NOENT) => return None,
            Err(_) => return Some(Self::Unknown),
        };
        let Ok(meta) = file.metadata() else {
            return Some(Self::Unknown);
        };
        let mut account = String::new();
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o022 != 0
            || meta.len() > canterlot_proto::limits::MAX_ACCOUNT_BYTES as u64
            || file.read_to_string(&mut account).is_err()
            || !canterlot_proto::limits::valid_account(&account)
        {
            return Some(Self::Unknown);
        }
        let identity = format!(
            "{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec()
        );
        Some(Self::Interrupted { account, identity })
    }

    fn concerns(&self, account: &str) -> bool {
        match self {
            Self::Interrupted {
                account: exposed, ..
            } => exposed == account,
            Self::Unknown => true,
        }
    }

    // Квитанция о запрете не заменяет проверку владельцем. Даже повторное
    // появление отметки того же адреса требует новой проверки.
    fn fence(dir: &Path, expected: Option<&Self>) -> std::io::Result<String> {
        let retired = persist_legacy_shutdown(dir)?;
        if expected.is_none() {
            return Ok(retired);
        }
        Self::receipt(dir, expected, retired)
    }

    fn intact(dir: &Path, expected: Option<&Self>, fence: &str) -> bool {
        read_legacy_shutdown(dir)
            .and_then(|(_, retired)| Self::receipt(dir, expected, retired))
            .is_ok_and(|current| current == fence)
    }

    fn receipt(dir: &Path, expected: Option<&Self>, retired: String) -> std::io::Result<String> {
        match expected {
            None if Self::load(dir).is_none() => Ok(retired),
            Some(Self::Interrupted { account, identity })
                if Self::load(dir).as_ref() == expected =>
            {
                let namespace =
                    Uuid::parse_str(&retired).map_err(|_| std::io::ErrorKind::InvalidData)?;
                Ok(Uuid::new_v5(
                    &namespace,
                    format!("interrupted:{account}:{identity}").as_bytes(),
                )
                .to_string())
            }
            _ => Err(std::io::ErrorKind::InvalidData.into()),
        }
    }
}

fn queue_limits_poll(polls: &mut VecDeque<(String, PollKind)>, provider: String, kind: PollKind) {
    // Один адрес на провайдера. Ручная просьба сохраняет приоритет над тиком.
    if let Some((_, queued)) = polls.iter_mut().find(|(name, _)| *name == provider) {
        if matches!(kind, PollKind::OwnerRefresh) || matches!(queued, PollKind::Idle) {
            *queued = kind;
        }
    } else {
        polls.push_back((provider, kind));
    }
}

async fn legacy_go_poll(
    data_dir: PathBuf,
    account: String,
    source: std::sync::Arc<dyn crate::machine::limits::LimitsSource>,
    kind: PollKind,
    stopping: watch::Receiver<bool>,
) -> crate::machine::limits::LimitsFetch {
    // В очереди могла остаться операция с предыдущего подключения.
    if *stopping.borrow() || legacy_go_retired(&data_dir) {
        return Default::default();
    }
    let path = data_dir.join(LEGACY_GO_IN_FLIGHT);
    let begin = path.clone();
    let dir = data_dir.clone();
    let started = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        let mut marker = create_legacy_go_marker(&begin)?;
        marker.write_all(account.as_bytes())?;
        marker.sync_all()?;
        fs::File::open(dir)?.sync_all()
    })
    .await;
    if !matches!(started, Ok(Ok(()))) {
        tracing::error!(
            kind = "legacy_go_marker_create_failed",
            "cannot establish legacy Go drain proof"
        );
        return std::future::pending().await;
    }
    let fetched = if *stopping.borrow() || legacy_go_retired(&data_dir) {
        Default::default()
    } else {
        match kind {
            PollKind::Idle => source.poll_report("opencode", true).await,
            PollKind::Hub => source.poll_report("opencode", false).await,
            PollKind::OwnerRefresh => source.poll_refresh("opencode").await,
        }
    };
    let finished = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        fs::remove_file(path)?;
        fs::File::open(data_dir)?.sync_all()
    })
    .await;
    if !matches!(finished, Ok(Ok(()))) {
        tracing::error!(
            kind = "legacy_go_marker_clear_failed",
            "cannot establish legacy Go drain proof"
        );
        return std::future::pending().await;
    }
    fetched
}

struct Pending {
    message: ControlUp,
    seq: u64,
    deadline: Option<Instant>,
    retried: bool,
}

impl Pending {
    fn new(message: ControlUp, seq: u64, after: Duration) -> Self {
        Self {
            message,
            seq,
            deadline: Some(Instant::now() + after),
            retried: false,
        }
    }

    fn resend(&mut self, after: Duration) -> Result<ControlUp, WorkerError> {
        if self.retried {
            return Err(WorkerError::Timeout);
        }
        self.retried = true;
        self.deadline = Some(Instant::now() + after);
        Ok(self.message.clone())
    }

    fn reset(&mut self, after: Duration) {
        self.retried = false;
        self.deadline = Some(Instant::now() + after);
    }
}

#[cfg(test)]
pub(super) struct MachineSendGate {
    entered: tokio::sync::watch::Sender<bool>,
    notified: std::sync::atomic::AtomicBool,
    permit: tokio::sync::Semaphore,
    armed: std::sync::atomic::AtomicBool,
    done: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl MachineSendGate {
    pub(super) fn new() -> Self {
        Self {
            entered: tokio::sync::watch::channel(false).0,
            notified: std::sync::atomic::AtomicBool::new(false),
            permit: tokio::sync::Semaphore::new(0),
            armed: std::sync::atomic::AtomicBool::new(false),
            done: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(super) fn watch_entered(&self) -> tokio::sync::watch::Receiver<bool> {
        self.entered.subscribe()
    }

    pub(super) fn arm(&self) {
        self.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) async fn wait(&self) {
        use std::sync::atomic::Ordering;
        if self.done.load(Ordering::SeqCst) || !self.armed.load(Ordering::SeqCst) {
            return;
        }
        if !self.notified.swap(true, Ordering::SeqCst) {
            self.entered.send_replace(true);
        }
        if !self.done.load(Ordering::SeqCst) {
            let _ = self.permit.acquire().await;
        }
    }

    pub(super) fn release(&self) {
        use std::sync::atomic::Ordering;
        self.done.store(true, Ordering::SeqCst);
        self.permit.add_permits(1);
    }
}

/// Юнит-тесты не трогают общий `XDG_RUNTIME_DIR`: сокеты лежат рядом с их хранилищем.
#[cfg(test)]
fn default_runtime_dir(data_dir: &Path) -> Option<PathBuf> {
    Some(data_dir.join("runtime"))
}

#[cfg(not(test))]
fn default_runtime_dir(_: &Path) -> Option<PathBuf> {
    None
}

/// Границы журнала умершего сопровождения: последняя целая запись, первая хранимая,
/// сохранённый ACK и признак настоящей потери. Только чтение: оборванный или
/// запечатанный хвост остаётся как есть.
struct DeadJournal {
    journal_id: Uuid,
    first_stored_seq: u64,
    last_intact_seq: u64,
    acked_seq: u64,
    cut: bool,
}

fn scan_dead_journal(dir: &Path) -> Result<Option<DeadJournal>, canterlot_journal::JournalError> {
    if !canterlot_journal::is_unlocked(dir)? {
        // Живое сопровождение: его журнал не наш.
        return Ok(None);
    }
    if let Some(pending) = canterlot_journal::pending_truncation(dir)? {
        // Старая версия могла дописать журнал поверх маркера: тогда маркер устарел,
        // и сверка идёт по чистому концу, а не по низкой точке.
        if let Ok(journal) = canterlot_journal::Journal::open_read_only(dir)
            && journal.last_seq() > pending.last_intact_seq
        {
            return Ok(Some(DeadJournal {
                journal_id: journal.id().0,
                first_stored_seq: journal.first_seq(),
                last_intact_seq: journal.last_seq(),
                acked_seq: journal.acked_seq(),
                cut: false,
            }));
        }
        return Ok(Some(DeadJournal {
            journal_id: pending.journal_id.0,
            first_stored_seq: pending.first_stored_seq,
            last_intact_seq: pending.last_intact_seq,
            acked_seq: pending.acked_seq,
            cut: true,
        }));
    }
    // Запечатанный журнал уже не пишется: писать нечего, а потерянный хвост называет
    // объявление журнала при восстановлении исполнения.
    if dir.join("sealed").try_exists()? {
        return Ok(None);
    }
    match canterlot_journal::Journal::open_read_only(dir) {
        Ok(journal) => Ok(Some(DeadJournal {
            journal_id: journal.id().0,
            first_stored_seq: journal.first_seq(),
            last_intact_seq: journal.last_seq(),
            acked_seq: journal.acked_seq(),
            cut: journal.incomplete(),
        })),
        // Порча до хвоста: объявление потерянного журнала назовёт снимок неполным.
        Err(canterlot_journal::JournalError::Corrupted { .. }) => Ok(None),
        Err(canterlot_journal::JournalError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

impl Worker {
    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    pub fn new(config: WorkerConfig, store: WorkerStore) -> Worker {
        let profiles = crate::go_profiles::GoProfiles::new(config.data_dir.clone());
        let factory: go_poll::NamedGoPollPollerFactory = std::sync::Arc::new(move || {
            crate::machine::go_poll::GoUsagePoller::new(profiles.clone()).map(std::sync::Arc::new)
        });
        Self::build(
            config,
            store,
            std::sync::Arc::new(go_poll::SharedNamedGoPollStarter::new(factory)),
        )
    }

    #[cfg(test)]
    fn new_with_go_poll_factory(
        config: WorkerConfig,
        store: WorkerStore,
        factory: go_poll::NamedGoPollPollerFactory,
    ) -> Worker {
        Self::build(
            config,
            store,
            std::sync::Arc::new(go_poll::SharedNamedGoPollStarter::new(factory)),
        )
    }

    fn build(
        config: WorkerConfig,
        store: WorkerStore,
        go_poll_starter: std::sync::Arc<go_poll::SharedNamedGoPollStarter>,
    ) -> Worker {
        use std::collections::HashMap;
        use std::sync::Arc;

        #[cfg(feature = "synthetic-adapter")]
        let default_source: Arc<dyn crate::machine::limits::LimitsSource> = Arc::new(
            crate::machine::limits::FileLimitsSource::new(config.data_dir.clone()),
        );
        #[cfg(not(feature = "synthetic-adapter"))]
        let default_source: Arc<dyn crate::machine::limits::LimitsSource> =
            Arc::new(crate::machine::limits::NoLimitsSource);
        let live_limits = crate::machine::limits::LiveLimits::default();
        let limits_cache = LimitsCache::default();
        let mut idle_ticker = crate::machine::limits::IdleTicker::default();
        let mut routes: HashMap<String, Arc<dyn crate::machine::limits::LimitsSource>> =
            HashMap::new();
        let catalogs = Arc::new(catalog::Catalogs::new());
        let codexbar_path = config.machine.codexbar_path.clone();
        let limits_interval = config.machine.limits_poll_interval();
        let codexbar = |fallback: Option<Arc<dyn crate::machine::limits::LimitsSource>>| {
            if config.container.enabled {
                Arc::new(crate::machine::limits::NoLimitsSource)
                    as Arc<dyn crate::machine::limits::LimitsSource>
            } else {
                Arc::new(crate::machine::codexbar::CodexBarLimitsSource::new(
                    codexbar_path.clone(),
                    limits_interval,
                    fallback,
                )) as Arc<dyn crate::machine::limits::LimitsSource>
            }
        };
        for provider in polled_providers(&config) {
            idle_ticker.register(provider, limits_interval);
        }
        if let Some(claude) = &config.claude_code {
            routes.insert(
                "claude".into(),
                if config.container.enabled {
                    Arc::new(crate::machine::limits::NoLimitsSource)
                        as Arc<dyn crate::machine::limits::LimitsSource>
                } else {
                    crate::machine::limits::claude_limits_route(
                        claude.executable.clone(),
                        codexbar_path.clone(),
                        limits_interval,
                    )
                },
            );
        }
        if let Some(codex) = &config.codex {
            let cache_for_hub = limits_cache.clone();
            let hub_age: crate::machine::limits::HubLimitsAge =
                Arc::new(move |provider| cache_for_hub.get(provider).map(|c| c.received_at));
            routes.insert(
                "codex".into(),
                if config.container.enabled {
                    Arc::new(crate::machine::limits::CodexRateLimitsSource::new(
                        codex,
                        live_limits.clone(),
                        hub_age,
                    )) as Arc<dyn crate::machine::limits::LimitsSource>
                } else {
                    crate::machine::limits::codex_limits_route(
                        codex,
                        codexbar_path.clone(),
                        limits_interval,
                        live_limits.clone(),
                        hub_age,
                    )
                },
            );
        }
        if config.opencode.is_some() {
            routes.insert("opencode".into(), codexbar(None));
        }
        if let Some(pi) = &config.pi {
            use crate::machine::limits::{
                KIMI_PI_PROVIDER, KIMI_POLL_INTERVAL, KIMI_PROVIDER, KimiUsageSource,
            };
            let models = catalogs.clone();
            idle_ticker.register(KIMI_PROVIDER, KIMI_POLL_INTERVAL);
            routes.insert(
                KIMI_PROVIDER.into(),
                Arc::new(KimiUsageSource::new(
                    pi.clone(),
                    config.data_dir.clone(),
                    Arc::new(move || models.has_pi_provider(KIMI_PI_PROVIDER)),
                )),
            );
        }
        let limits_source: Arc<dyn crate::machine::limits::LimitsSource> = if routes.is_empty() {
            default_source
        } else {
            Arc::new(crate::machine::limits::RoutedLimitsSource::new(
                routes,
                default_source,
            ))
        };
        let collector = if config.container.enabled {
            crate::machine::metrics::MetricsCollector::new_container(
                config.data_dir.clone(),
                config.execution.allowed_workdir_roots.clone(),
                "/proc".into(),
                "/sys/fs/cgroup".into(),
            )
        } else {
            crate::machine::metrics::MetricsCollector::new(
                config.data_dir.clone(),
                config.execution.allowed_workdir_roots.clone(),
                "/proc".into(),
            )
        };
        let metrics = crate::machine::metrics::ProcMetricsSource::new(collector);
        let workdirs = crate::machine::workdirs::WorkdirSuggester::new(
            config.execution.allowed_workdir_roots.clone(),
        );
        let runtime_dir = default_runtime_dir(&config.data_dir);
        let legacy_go_uncertain = LegacyGoUncertain::load(&config.data_dir);
        let watchdog = crate::machine::watch::Watchdog::new(
            PathBuf::from(crate::machine::worktree_root(&config.data_dir)),
            config.machine.hotspot_roots(),
            config.lease_slots(),
        );
        let runners = (!config.runners.ssh.is_empty()).then(|| {
            let (bridge, assigned) = crate::carrier::bridge::ControlBridge::new();
            RunnersLink {
                bridge,
                assigned: Some(assigned),
            }
        });
        Self {
            config_path: None,
            runners,
            watchdog: std::sync::Arc::new(watchdog),
            systemd_watchdog: crate::watchdog::SystemdWatchdog::from_env(),
            limits_cache,
            limits_source,
            live_limits,
            idle_ticker,
            metrics: std::sync::Arc::new(metrics),
            metrics_task: None,
            metrics_epoch: 0,
            cj_open_checked: false,
            workdirs,
            catalogs,
            login: crate::adapter::opencode::login::Login::new(),
            catalog_retry_delays: None,
            catalog_tasks: Vec::new(),
            native_catalog_runtime: std::sync::Arc::new(go_native::NativeCatalogRuntime::new()),
            #[cfg(feature = "fault-injection")]
            native_refresh: None,
            native_catalog_tasks: Vec::new(),
            sweeper: None,
            lease: None,
            hub_link: Default::default(),
            owner_jobs: None,
            #[cfg(feature = "fault-injection")]
            probe: Default::default(),
            #[cfg(test)]
            command_gate: None,
            #[cfg(test)]
            machine_send_gate: None,
            release: ReleaseGates::RELEASE,
            #[cfg(feature = "test-seams")]
            input_reconciliation: false,
            #[cfg(feature = "test-seams")]
            control_opened: false,
            config,
            store: StoreThread::new(store),
            state: watch::channel(SessionState::Disconnected).0,
            runtime_dir,
            job_shim_exe: None,
            #[cfg(feature = "test-seams")]
            native_cli_identity_checkpoint: None,
            manager: None,
            relay: None,
            go_poll_starter,
            legacy_go_operation: None,
            legacy_go_uncertain,
            named_go_authorization: None,
            #[cfg(test)]
            go_poll_test_start: None,
            #[cfg(all(test, feature = "test-seams"))]
            install_test_actor: None,
            #[cfg(all(test, feature = "test-seams", feature = "fault-injection"))]
            pause_test_readiness: None,
            #[cfg(all(test, feature = "test-seams"))]
            audit_events: None,
            #[cfg(feature = "test-seams")]
            legacy_go_status_watch: None,
            #[cfg(feature = "test-seams")]
            go_catalog_source: None,
            #[cfg(feature = "test-seams")]
            go_catalog_prober: None,
            #[cfg(feature = "test-seams")]
            go_catalog_schedule: None,
            go_catalog_refresh: None,
        }
    }

    pub fn limits_cache(&self) -> LimitsCache {
        self.limits_cache.clone()
    }

    pub fn with_limits_source(
        mut self,
        source: std::sync::Arc<dyn crate::machine::limits::LimitsSource>,
    ) -> Self {
        self.limits_source = source;
        self
    }

    pub fn with_metrics_source(
        mut self,
        source: std::sync::Arc<dyn crate::machine::metrics::MetricsSource>,
    ) -> Self {
        self.metrics = source;
        self
    }

    /// Тестовый шов: только тесты, доказывающие положительный путь каталога.
    #[cfg(feature = "test-seams")]
    pub fn with_release_gates(mut self, gates: ReleaseGates) -> Self {
        self.release = gates;
        self
    }

    /// Отдельный выбор сверки только для первого синтетического соединения.
    #[cfg(feature = "test-seams")]
    #[doc(hidden)]
    pub fn with_input_reconciliation_for_tests(mut self) -> Self {
        self.input_reconciliation = true;
        self
    }

    /// Тестовый шов: наблюдать применённый авторитетный статус старого канала
    /// OpenCode без обхода согласования и без опроса состояния в обход потока.
    #[cfg(feature = "test-seams")]
    pub fn with_legacy_go_status_watch(
        mut self,
        watch: tokio::sync::watch::Sender<Option<bool>>,
    ) -> Self {
        self.legacy_go_status_watch = Some(watch);
        self
    }

    /// Тестовый шов: доверенный синтетический источник каталогов профилей.
    #[cfg(feature = "test-seams")]
    pub fn with_go_catalog_source(
        mut self,
        source: std::sync::Arc<dyn crate::machine::go_discovery::GoCatalogDiscovery>,
    ) -> Self {
        self.go_catalog_source = Some(source);
        self
    }

    /// Тестовый шов: синтетический исполнитель проб на пути настоящего
    /// конвейера обновления, а не подмена готовых объявлений.
    #[cfg(feature = "test-seams")]
    pub fn with_go_catalog_prober(
        mut self,
        prober: std::sync::Arc<dyn crate::machine::go_catalog::GoCatalogProber>,
    ) -> Self {
        self.go_catalog_prober = Some(prober);
        self
    }

    /// Тестовый шов: короткое расписание обновления без долгих пауз.
    #[cfg(feature = "test-seams")]
    pub fn with_go_catalog_schedule(
        mut self,
        schedule: crate::machine::go_catalog::GoCatalogSchedule,
    ) -> Self {
        self.go_catalog_schedule = Some(schedule);
        self
    }

    /// Тестовый шов: в тестах «этот же исполняемый файл» — бинарник тестов.
    pub fn with_job_shim_exe(mut self, exe: impl Into<PathBuf>) -> Self {
        self.job_shim_exe = Some(exe.into());
        self
    }

    pub fn with_runtime_dir(mut self, runtime_dir: impl Into<PathBuf>) -> Self {
        self.runtime_dir = Some(runtime_dir.into());
        self
    }

    /// Короткий период настоящих проб для проверки смены занятости на одном соединении.
    #[cfg(feature = "fault-injection")]
    pub fn with_native_refresh_for_tests(mut self, interval: Duration) -> Self {
        self.native_refresh = Some(interval);
        self
    }

    /// Паузы повторов пробы каталога; в тестах короче, чтобы не ждать минуты.
    #[cfg(feature = "fault-injection")]
    pub fn with_catalog_retry_delays(mut self, delays: Vec<Duration>) -> Self {
        self.catalog_retry_delays = Some(delays);
        self
    }

    #[cfg(feature = "test-seams")]
    #[doc(hidden)]
    pub fn with_native_cli_identity_checkpoint(
        mut self,
        reached: tokio::sync::oneshot::Sender<()>,
    ) -> Self {
        self.native_cli_identity_checkpoint = Some(reached);
        self
    }

    pub fn state(&self) -> watch::Receiver<SessionState> {
        self.state.subscribe()
    }

    #[cfg(feature = "fault-injection")]
    pub fn with_session_probe(mut self, probe: crate::fault_injection::SessionProbe) -> Self {
        self.probe = probe;
        self
    }

    fn transition(&self, state: SessionState) {
        transition(&self.state, state);
    }

    /// Снимок для `canterlot-worker status`: только чтение состояния сеанса и исполнений.
    fn status_source(&self, manager: &ExecutionManager) -> crate::status::StatusSource {
        let state = self.state.subscribe();
        let hub = self.hub_link.clone();
        let executions = manager.status_source();
        crate::status::StatusSource::new(move || {
            let (hub_version, connected_since) = hub.lock().expect("hub link lock").clone();
            crate::status::WorkerStatusView {
                version: env!("CARGO_PKG_VERSION").to_owned(),
                connected: matches!(
                    *state.borrow(),
                    SessionState::Live | SessionState::ControlOnly
                ),
                connected_since,
                hub_version,
                executions: executions(),
            }
        })
    }

    async fn start_go_declarations(&mut self, shutdown: watch::Receiver<bool>) {
        let default_prober =
            || -> std::sync::Arc<dyn crate::machine::go_catalog::GoCatalogProber> {
                std::sync::Arc::new(go_catalog::RealGoCatalogProber::new(self.config.clone()))
            };
        #[cfg(feature = "test-seams")]
        let prober = self
            .go_catalog_prober
            .clone()
            .unwrap_or_else(default_prober);
        #[cfg(not(feature = "test-seams"))]
        let prober = default_prober();

        let default_schedule =
            || crate::machine::go_catalog::GoCatalogSchedule::for_config(&self.config);
        #[cfg(feature = "test-seams")]
        let schedule = self
            .go_catalog_schedule
            .clone()
            .unwrap_or_else(default_schedule);
        #[cfg(not(feature = "test-seams"))]
        let schedule = default_schedule();
        let pipeline = std::sync::Arc::new(
            crate::machine::go_catalog::GoCatalogPipeline::new(prober)
                .with_schedule(schedule.clone())
                .with_usage_only_sources(self.config.usage_only_sources()),
        );
        let profiles = crate::go_profiles::GoProfiles::new(self.config.data_dir.clone());
        go_catalog::initial_publish(&profiles, &self.config, &self.catalogs, &pipeline).await;
        let refresh = std::sync::Arc::new(tokio::sync::Notify::new());
        self.go_catalog_refresh = Some(std::sync::Arc::clone(&refresh));
        self.catalog_tasks
            .push(tokio::spawn(go_catalog::run_refresh_loop(
                pipeline,
                profiles,
                self.config.clone(),
                self.catalogs.clone(),
                schedule,
                shutdown,
                refresh,
            )));
    }

    pub async fn run(mut self, shutdown: watch::Receiver<bool>) -> Result<(), WorkerError> {
        let result = self.run_inner(shutdown).await;
        // Даём уже начатому чтению закончить запись. Не запускаем очередь
        // при остановке и не считаем истечение срока доказательством выхода.
        if let Some(operation) = self.legacy_go_operation.take() {
            operation.stopping.send_replace(true);
            let budget = self
                .config
                .execution
                .supervisor
                .stop_grace
                .min(Duration::from_secs(8));
            if timeout(budget, operation.read).await.is_err() {
                tracing::warn!(
                    kind = "legacy_go_interrupted",
                    "legacy Go read interrupted during shutdown"
                );
            }
        }
        let tasks = std::mem::take(&mut self.catalog_tasks);
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        let native_tasks = std::mem::take(&mut self.native_catalog_tasks);
        for task in native_tasks {
            let _ = task.await;
        }
        // Зависший сбор метрик не должен держать ни переподключение, ни остановку:
        // его результат сеансу больше не нужен.
        self.metrics_task = None;
        // Уборка держит клиент хранилища: снять её нужно до закрытия хранилища.
        if let Some(sweeper) = self.sweeper.take() {
            sweeper.abort();
            let _ = sweeper.await;
        }
        if let Some(lease) = self.lease.take() {
            lease.stop().await;
        }
        if let Some(manager) = self.manager.take() {
            manager.set_attachment_source(None);
            manager.set_media_sink(None);
            manager.set_agent_caller(None);
            manager.shutdown().await;
        }
        let closed = self.store.close().await;
        result.and(closed)
    }

    async fn run_inner(&mut self, mut shutdown: watch::Receiver<bool>) -> Result<(), WorkerError> {
        // Изоляция агентских деревьев до первого запуска: пробы каталогов и служебные
        // команды запускаются из `control`, а сопровождения должны попасть в `agents`.
        crate::machine::cgroup_isolation::start(&self.config);
        let configured = self.config.restore_generation;
        self.store
            .call(move |slot| initialize_generation(store_mut(slot)?, configured))
            .await?;
        let (sender, relay) = mpsc::channel(8);
        self.catalogs.restore_opencode_filter(&self.config);
        self.catalogs.restore_opencode_auth(&self.config);
        if self.release.go_declarations() {
            #[cfg(feature = "test-seams")]
            let legacy_source = self.go_catalog_source.clone();
            #[cfg(feature = "test-seams")]
            if let Some(source) = legacy_source {
                use crate::machine::go_discovery::{
                    GoDiscoveryError, declarations_from_status_excluding,
                };
                let profiles = crate::go_profiles::GoProfiles::new(self.config.data_dir.clone());
                let usage_only = self.config.usage_only_sources();
                let declarations = tokio::task::spawn_blocking(move || {
                    profiles.status_nonblocking(&usage_only).ok().map(|status| {
                        declarations_from_status_excluding(&status, source.as_ref(), &usage_only)
                    })
                })
                .await;
                match declarations {
                    Ok(Some(Ok(declarations))) => {
                        self.catalogs
                            .set_go_declarations(&self.config, Some(declarations));
                    }
                    Ok(Some(Err(GoDiscoveryError::OverCapacity))) => {
                        tracing::warn!(
                            kind = "go_declarations_over_capacity",
                            "Go profile declarations exceed hub bounds; withholding snapshot"
                        );
                        self.catalogs.set_go_declarations(&self.config, None);
                    }
                    Ok(None) | Err(_) => {
                        tracing::warn!(
                            kind = "go_declarations_discovery_failed",
                            "Go profile registry unavailable; withholding snapshot"
                        );
                        self.catalogs.set_go_declarations(&self.config, None);
                    }
                }
            } else {
                self.start_go_declarations(shutdown.clone()).await;
            }
            #[cfg(not(feature = "test-seams"))]
            self.start_go_declarations(shutdown.clone()).await;
        }
        let mut catalogs = catalog::CatalogState::default();
        let mut retry = Vec::new();
        for probe in catalog::Probe::configured(&self.config) {
            match probe
                .discover(
                    &self.config.data_dir,
                    &self.catalogs,
                    self.config.container.enabled,
                )
                .await
            {
                Ok(mut slot) => {
                    // Первая проба после загрузки машины может вернуть встроенный список Codex.
                    self.catalogs.hold_codex_models(&self.config, &mut slot);
                    let version = slot.version_label().to_owned();
                    catalog::log_no_models(&probe, &slot);
                    catalogs.set(slot);
                    self.catalog_tasks.push(catalog::spawn_catalog_probe(
                        &probe,
                        &version,
                        &self.config,
                        &self.catalogs,
                        shutdown.clone(),
                    ));
                    // Pi, OpenCode и Codex: повторные пробы каталога без перезапуска воркера.
                    if let Some(refresh) =
                        catalog::Refresh::for_probe(&probe, &self.config, &self.catalogs)
                    {
                        self.catalog_tasks.push(tokio::spawn(catalog::refresh_loop(
                            refresh,
                            catalog::Schedule::from_config(&self.config),
                            self.catalogs.clone(),
                            self.config.clone(),
                            shutdown.clone(),
                        )));
                    }
                }
                Err(reason) => {
                    tracing::warn!(
                        kind = probe.failure_kind(),
                        reason = %reason,
                        "{}",
                        probe.omitted()
                    );
                    retry.push(probe);
                }
            }
        }
        self.catalogs.publish(&self.config, catalogs);
        let delays = self
            .catalog_retry_delays
            .clone()
            .unwrap_or_else(catalog::retry_delays);
        for probe in retry {
            self.catalog_tasks
                .push(tokio::spawn(catalog::retry_until_discovered(
                    probe,
                    self.config.clone(),
                    self.catalogs.clone(),
                    shutdown.clone(),
                    delays.clone(),
                )));
        }
        let runtime_dir = self
            .runtime_dir
            .clone()
            .or_else(crate::exec::runtime_dir_from_env);
        let lease_socket = Some(crate::lease::socket_path(
            runtime_dir.as_deref(),
            &self.config.data_dir,
        ));
        // Итоги задач владельца (`canterlot-worker job run`) и сокет для команды: только на
        // несущей, то есть с `[[runners.ssh]]`.
        let owner_store = self.runners.as_ref().and_then(|_| {
            crate::owner_jobs::Store::open(&self.config.data_dir)
                .inspect_err(|error| {
                    tracing::warn!(kind = ?error.kind(), "owner job store is unavailable; job run is off");
                })
                .ok()
        });
        // Тестовая сборка не поднимает сокет аренды в общем каталоге сокетов.
        let runtime_allowed =
            crate::exec::maintenance::ensure_test_runtime_allowed(runtime_dir.as_deref()).is_ok();
        let jobs_socket =
            crate::owner_jobs::socket_path(runtime_dir.as_deref(), &self.config.data_dir);
        // Предел сборки сессии: явный ключ или вывод из машины. Обе величины нужны до
        // создания менеджера, потому что он передаёт их сопровождениям.
        let lease_slots = self.config.lease_slots();
        let mut execution = self.config.execution.clone();
        if execution.build_jobs.is_none() {
            execution.build_jobs = Some(crate::lease::build_jobs_default(
                crate::lease::nproc(),
                lease_slots,
            ));
        }
        let manager = ExecutionManager::new_with_attachments_and_runtime_dir(
            execution,
            self.store.client(),
            sender,
            self.config.attachments.clone(),
            runtime_dir.clone(),
        );
        manager.set_native_config(
            std::sync::Arc::new(self.config.clone()),
            self.config_path.clone(),
        );
        #[cfg(feature = "test-seams")]
        if let Some(reached) = self.native_cli_identity_checkpoint.take() {
            *manager
                .shared()
                .native_cli_identity_checkpoint
                .lock()
                .unwrap() = Some(reached);
        }
        manager.set_usage_only_sources(self.config.usage_only_sources());
        if runtime_allowed {
            let mut lease = crate::lease::server::ServerConfig::new(
                runtime_dir.as_deref(),
                &self.config.data_dir,
                lease_slots,
            );
            lease.worker_status = Some(self.status_source(&manager));
            self.lease = Some(crate::lease::server::LeaseServer::start(
                lease,
                shutdown.clone(),
            ));
        }
        // Облачные подключения переживают соединения и рестарт воркера: состояние лежит в
        // каталоге данных, а задача носителя поднимает раннеров по тем же записям.
        let cloud = self.runners.as_ref().map(|_| {
            std::sync::Arc::new(crate::carrier::cloud::CloudState::open(
                crate::carrier::cloud::CloudConfig {
                    data_dir: self.config.data_dir.clone(),
                    ssh_key: self.config.runners.ssh_key.clone(),
                    ..crate::carrier::cloud::CloudConfig::default()
                },
            ))
        });
        // Сокет задач владельца отказывает процессам внутри исполнений: сессия агента не
        // должна сама запускать работу на других машинах, да ещё выбирая домен.
        if runtime_allowed && let (Some(link), Some(store)) = (&self.runners, &owner_store) {
            let shared = manager.shared();
            self.owner_jobs = Some(crate::owner_jobs::server::OwnerJobServer::start(
                jobs_socket,
                store.clone(),
                link.bridge.clone(),
                std::sync::Arc::new(move || {
                    shared
                        .probes
                        .lock()
                        .expect("probes lock")
                        .values()
                        .flat_map(|probe| probe.members.iter().copied())
                        .collect()
                }),
                shutdown.clone(),
            ));
        }
        manager.set_cache_ages(crate::exec::CacheAges {
            idle: Duration::from_secs(self.config.machine.idle_cache_hours.saturating_mul(3600)),
            released: Duration::from_secs(
                self.config
                    .machine
                    .released_target_hours
                    .saturating_mul(3600),
            ),
        });
        manager.set_codex_sandbox(self.catalogs.codex_sandbox());
        manager.configure_adapters(
            self.config.claude_code.clone(),
            self.config.codex.clone(),
            self.config.opencode.clone(),
            self.config.pi.clone(),
        );
        // Файлы секретов: конфигурация ставится до проверки владения, потому что
        // startup_verify заново проигрывает сохранённые отзывы, а без неё отзыв
        // пошёл бы в каталог по умолчанию.
        // Корень секретов мог смениться между запусками: прежний и новый
        // очищаются до записи новой идентичности, иначе старый tmpfs остался бы
        // с открытым текстом, а отзыв подтвердил бы отсутствие в новом.
        {
            let secrets = self.config.secrets.clone();
            let data_dir = self.config.data_dir.clone();
            match tokio::task::spawn_blocking(move || {
                crate::secret::prepare_storage(&secrets, &data_dir)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(failure)) => tracing::error!(
                    kind = "secret_storage_disabled",
                    reason = failure.code(),
                    "secret storage is not confirmed; deliveries and revokes are refused"
                ),
                Err(_) => {
                    crate::secret::disable_storage(&self.config.secrets);
                    tracing::error!(
                        kind = "secret_storage_disabled",
                        reason = "join",
                        "secret storage is not confirmed; deliveries and revokes are refused"
                    );
                }
            }
        }
        manager.set_secrets(self.config.secrets.clone());
        // Задачи на месте: оболочкой попытки служит этот же исполняемый файл. Незавершённые
        // попытки подбираются с диска до первого соединения, факты они пишут уже на согласованном.
        manager.set_jobs(crate::jobs::JobsRuntime::new(
            self.config.data_dir.clone(),
            self.config.execution.allowed_workdir_roots.clone(),
            self.config.jobs.clone(),
            self.job_shim_exe
                .clone()
                .unwrap_or_else(|| std::env::current_exe().unwrap_or_default()),
            lease_socket,
        ));
        if let Some(jobs) = manager.jobs() {
            jobs.recover().await;
        }
        // Команды несущей: исходники, результаты, уборка и итоги задач владельца. Возможность
        // включается на каждом соединении отдельно.
        if let (Some(link), Some(store), Some(cloud)) = (&self.runners, &owner_store, &cloud) {
            let timings = crate::carrier::Timings::default();
            let stager =
                crate::carrier::stage::Stager::new(crate::carrier::stage::StagerSettings {
                    ssh_config: self.config.runners.ssh_config.clone(),
                    outputs_root: self.config.data_dir.join("job-outputs"),
                    targets: crate::carrier::targets(
                        self.config.runners.ssh.clone(),
                        link.bridge.assigned_rx(),
                        Some(cloud.clone()),
                    ),
                    ssh_limit: timings.ssh_limit,
                    push_limit: timings.upload_limit,
                    allowed_roots: self.config.execution.allowed_workdir_roots.clone(),
                });
            manager.set_carrier(stager, store.clone(), cloud.clone());
        }
        // Восстановление до приёма любых доставок: брошенные временные файлы,
        // значения без манифеста и неполные публикации убираются раньше, чем
        // хаб успеет прислать новое поколение.
        {
            let secrets = self.config.secrets.clone();
            match tokio::task::spawn_blocking(move || crate::secret::recover(&secrets)).await {
                Ok(stats) if stats.temps > 0 || stats.values > 0 || stats.failed > 0 => {
                    tracing::info!(
                        kind = "secret_recovery",
                        temps = stats.temps,
                        values = stats.values,
                        failed = stats.failed,
                        "incomplete secret files retired"
                    );
                }
                _ => {}
            }
        }
        // До проверки владения: она отличает остановку с контейнером от гибели сопровождения.
        manager.set_container(self.config.container.clone());
        let boot_id =
            tokio::task::spawn_blocking(|| fs::read_to_string("/proc/sys/kernel/random/boot_id"))
                .await
                .map_err(|_| WorkerError::StoreThread)??;
        let boot_id = Uuid::parse_str(boot_id.trim())
            .map_err(|_| WorkerError::Protocol)?
            .to_string();
        // Потерянный хвост сверяется с курсором хаба до первой записи: `startup_verify`
        // дописывает `CJ`, и новый номер не должен лечь в закоммиченный хабом диапазон.
        // Готовность не ждёт сверки: без хаба она может длиться долго, а служба должна
        // видеть пинги сторожа, а не убивать воркер по `TimeoutStartSec`.
        self.systemd_watchdog.ready();
        let sealed_journals = match self.reconcile_truncation(&boot_id, &mut shutdown).await? {
            Some(sealed) => sealed,
            None => {
                self.transition(SessionState::Disconnected);
                return Ok(());
            }
        };
        manager
            .startup_verify()
            .await
            .map_err(|_| WorkerError::Execution)?;
        for journal in sealed_journals {
            manager.mark_sealed(journal);
        }
        // Уборка файлов секретов при старте и раз в 10 минут: срок жизни и каталоги
        // разговоров, которых воркер больше не ведёт.
        self.sweeper = Some(tokio::spawn(crate::secret::run_sweeper(
            self.config.secrets.clone(),
            manager.shared(),
            manager.shared().shutdown.clone(),
        )));
        // В контейнере сигнал остановки сначала заканчивает сессии и задачи; соединение с хабом
        // тем временем живёт, и итоги уходят сразу, если он отвечает.
        let mut _container_drain = None;
        if self.config.container.enabled {
            let (drained, after_drain) = watch::channel(false);
            let drain = manager.container_drain();
            let mut signal = std::mem::replace(&mut shutdown, after_drain);
            _container_drain = Some(AbortOnDrop(tokio::spawn(async move {
                stopped(&mut signal).await;
                drain.await;
                let _ = drained.send(true);
            })));
        }
        #[cfg(feature = "test-seams")]
        if self.input_reconciliation && crate::exec::supports_input_reconciliation(self.release) {
            manager.set_release_gates(self.release);
            manager.set_input_reconciliation_for_tests(self.release);
        }
        #[cfg(all(test, feature = "test-seams"))]
        if let Some(install) = self.install_test_actor.take() {
            install(&manager);
        }
        self.manager = Some(manager);
        self.relay = Some(relay);
        let hub_url =
            url::Url::parse(&self.config.hub_url).map_err(|_| WorkerError::InvalidConfig)?;
        if hub_url.scheme() != "https"
            || hub_url.host_str().is_none()
            || !hub_url.username().is_empty()
            || hub_url.password().is_some()
        {
            return Err(WorkerError::InvalidConfig);
        }
        let timers = &self.config.timers;
        if [
            timers.handshake,
            timers.heartbeat,
            timers.heartbeat_ack,
            timers.range_ack,
            timers.backoff_min,
            timers.backoff_max,
            timers.backoff_reset_after,
            timers.http2_keepalive_interval,
            timers.http2_keepalive_timeout,
            self.config.machine.metrics_interval,
        ]
        .contains(&Duration::ZERO)
            || timers.backoff_min > timers.backoff_max
            || !self.config.attachments.valid()
        {
            return Err(WorkerError::InvalidConfig);
        }
        let mut cap = self.config.timers.backoff_min;
        let mut read_retries = 0;
        let mut refusal = None;
        // Носитель живёт дольше одного соединения и останавливается вместе с воркером.
        let _carrier = self.runners.as_mut().and_then(|link| {
            let assigned = link.assigned.take()?;
            let mut settings = crate::carrier::CarrierSettings::from_config(&self.config);
            settings.cloud = cloud.clone();
            settings.facts = self
                .manager
                .as_ref()
                .and_then(|manager| manager.carrier())
                .map(|commands| commands.sink());
            Some(AbortOnDrop(tokio::spawn(crate::carrier::run(
                settings,
                link.bridge.clone(),
                assigned,
                shutdown.clone(),
            ))))
        });
        // Задержка выключения у logind. Без `shutdown_inhibit` к системной шине никто не
        // подключается: ни тесты, ни контейнеры, ни раннеры её не видят.
        let _shutdown_inhibit = self.config.shutdown_inhibit.then(|| {
            let drain = self.manager.as_ref().unwrap().shutdown_drain();
            let shutdown = shutdown.clone();
            AbortOnDrop(tokio::spawn(async move {
                match crate::shutdown::SystemLogind::connect().await {
                    Ok(logind) => crate::shutdown::run(logind, drain, shutdown).await,
                    Err(error) => tracing::info!(
                        kind = "shutdown_inhibit_unavailable",
                        reason = %error,
                        "sessions are not stopped before shutdown"
                    ),
                }
            }))
        });
        // Собранные результаты задач живут `[jobs].output_retention`; чистит и носитель без раннеров:
        // задача на самой несущей тоже собирает результаты.
        let _outputs_sweep = AbortOnDrop(tokio::spawn(crate::carrier::stage::sweep_loop(
            self.config.data_dir.join("job-outputs"),
            self.config.jobs.output_retention,
            shutdown.clone(),
        )));
        // Итоги задач владельца живут тот же срок.
        let _owner_sweep = owner_store.as_ref().map(|store| {
            AbortOnDrop(tokio::spawn(crate::owner_jobs::sweep_loop(
                store.clone(),
                self.config.jobs.output_retention,
                shutdown.clone(),
            )))
        });
        // Воркер готов принимать работу; главный цикл шлёт пинги с этого места.
        // Наблюдатель за задержкой: отдельный поток ОС, потому что под перегрузкой
        // памяти голодает сам tokio-runtime, а сказать о зависании нужно до сторожа.
        let _lag_observer = self.systemd_watchdog.start_lag_observer();
        loop {
            self.systemd_watchdog.ping();
            self.metrics_epoch = self.metrics_epoch.wrapping_add(1);
            if *shutdown.borrow() {
                self.transition(SessionState::Disconnected);
                return Ok(());
            }
            let mut live_since = None;
            // Соединение и рукопожатие ограничены сроком; отклик на недоступный хаб —
            // не задержка цикла, пока не истёк этот срок с запасом. Две попытки
            // рукопожатия (control и data) идут подряд, каждая со своим сроком.
            self.systemd_watchdog
                .wait_start(self.config.timers.handshake.saturating_mul(2));
            self.transition(SessionState::Connecting);
            let result = tokio::select! {
                biased;
                _ = stopped(&mut shutdown) => {
                    self.transition(SessionState::Disconnected);
                    return Ok(());
                }
                result = self.attempt(&boot_id, &mut live_since) => result,
            };
            // Пинг сразу после попытки: до следующего цикла впереди может быть
            // длинная пауза переподключения.
            self.systemd_watchdog.ping();
            // Зависший сбор метрик не держит переподключение: задача остаётся в полёте
            // одна, а её результат из прошлой эпохи будет отброшен при завершении.
            self.manager.as_ref().unwrap().set_attachment_source(None);
            self.manager.as_ref().unwrap().set_media_sink(None);
            self.manager.as_ref().unwrap().set_agent_caller(None);
            let error = result.err().unwrap_or(WorkerError::Transport);
            let store_failed = self.store.take_failed() || matches!(&error, WorkerError::Store(_));
            let last_error = error.kind();
            if live_since.is_some() {
                refusal = None;
            }
            if let WorkerError::Hub { code, message } = &error {
                if refused_record(message) && refusal.as_ref() != Some(message) {
                    tracing::error!(kind = "journal_refused", reason = %message,
                        "hub refused a journal record; retrying until hub or worker is updated");
                    refusal = Some(message.clone());
                }
                tracing::warn!(error_kind = ?last_error, code = ?code, "session attempt failed");
            } else {
                tracing::warn!(error_kind = ?last_error, "session attempt failed");
            }
            let read_error = matches!(
                &error,
                WorkerError::Config(ConfigError {
                    category: ConfigErrorCategory::Io(_) | ConfigErrorCategory::TokenPermissions,
                    ..
                }) | WorkerError::Io(_)
            );
            let read_delay = if read_error {
                if read_retries == 3 {
                    return Err(error);
                }
                read_retries += 1;
                Some(Duration::from_secs(1))
            } else {
                read_retries = 0;
                None
            };
            let fatal = matches!(
                &error,
                WorkerError::Hub {
                    code: tonic::Code::Unauthenticated,
                    ..
                } | WorkerError::Rejected {
                    retryable: false,
                    ..
                } | WorkerError::RestoreGenerationChanged
                    | WorkerError::GenerationMismatch
                    | WorkerError::StateDivergence
                    | WorkerError::InvalidConfig
                    | WorkerError::JournalSealUnsupported
                    | WorkerError::CjSealed
                    | WorkerError::StoreThread
            ) || (matches!(&error, WorkerError::Config(_)) && !read_error);
            if store_failed && !fatal {
                return self.storage_wait(&mut shutdown, &error).await;
            }
            match error {
                error @ WorkerError::Hub {
                    code: tonic::Code::Unauthenticated,
                    ..
                } => {
                    self.transition(SessionState::Rejected {
                        reason: RejectReason::CredentialRevoked as i32,
                        retryable: false,
                    });
                    return Err(error);
                }
                error @ WorkerError::Rejected {
                    reason,
                    retryable: false,
                } => {
                    self.transition(SessionState::Rejected {
                        reason,
                        retryable: false,
                    });
                    return Err(error);
                }
                WorkerError::Rejected {
                    reason,
                    retryable: true,
                } => {
                    self.transition(SessionState::Rejected {
                        reason,
                        retryable: true,
                    });
                }
                error @ (WorkerError::RestoreGenerationChanged
                | WorkerError::GenerationMismatch
                | WorkerError::StateDivergence
                | WorkerError::InvalidConfig
                | WorkerError::JournalSealUnsupported
                | WorkerError::CjSealed
                | WorkerError::StoreThread) => return Err(error),
                error @ WorkerError::Config(_) if !read_error => return Err(error),
                _ => {}
            }
            if live_since.is_some_and(|since: Instant| {
                since.elapsed() >= self.config.timers.backoff_reset_after
            }) {
                cap = self.config.timers.backoff_min;
            }
            self.transition(SessionState::Backoff { last_error });
            let delay = read_delay.unwrap_or_else(|| {
                Duration::from_nanos(rand::random_range(
                    self.config
                        .timers
                        .backoff_min
                        .as_nanos()
                        .min(u64::MAX as u128) as u64
                        ..=cap.as_nanos().min(u64::MAX as u128) as u64,
                ))
            });
            // Пауза переподключения — намеренное ожидание, а не задержка главного цикла:
            // и прибор в цикле, и наблюдатель молчат, пока идёт этот сон, и говорят,
            // только если цикл не вернулся к его сроку с запасом.
            self.systemd_watchdog.wait_start(delay);
            tokio::select! {
                biased;
                _ = stopped(&mut shutdown) => {
                    self.transition(SessionState::Disconnected);
                    return Ok(());
                }
                _ = sleep(delay) => {},
            }
            self.systemd_watchdog.ping_after_wait();
            cap = cap.saturating_mul(2).min(self.config.timers.backoff_max);
        }
    }

    /// Ждёт, пока каталог данных снова переживёт запись, и просит службу
    /// перезапустить воркер: восстановление после сбоя выполняется только при старте.
    async fn storage_wait(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
        error: &WorkerError,
    ) -> Result<(), WorkerError> {
        let data_dir = self.config.data_dir.clone();
        tracing::warn!(
            kind = "disk_full",
            error_kind = ?error.kind(),
            "worker data store is unavailable; waiting for writable storage"
        );
        self.transition(SessionState::Backoff {
            last_error: error.kind(),
        });
        let mut cap = self.config.timers.backoff_min;
        loop {
            let delay = Duration::from_nanos(rand::random_range(
                self.config
                    .timers
                    .backoff_min
                    .as_nanos()
                    .min(u64::MAX as u128) as u64
                    ..=cap.as_nanos().min(u64::MAX as u128) as u64,
            ));
            // Ожидание диска — намеренная пауза: она не задержка главного цикла, пока
            // цикл просыпается к своему сроку с запасом.
            self.systemd_watchdog.wait_start(delay);
            tokio::select! {
                biased;
                _ = stopped(shutdown) => {
                    self.transition(SessionState::Disconnected);
                    return Ok(());
                }
                _ = sleep(delay) => {}
            }
            self.systemd_watchdog.ping_after_wait();
            if crate::exec::storage_probe(&data_dir).is_ok() {
                tracing::warn!(
                    kind = "disk_recovered",
                    "worker data store is writable again; restarting worker"
                );
                return Err(WorkerError::StorageRestart);
            }
            cap = cap.saturating_mul(2).min(self.config.timers.backoff_max);
        }
    }

    /// Кандидаты на сверку точки обрезки: `CJ` с маркером и `SJ` умерших сопровождений
    /// с диска. Снимок только для чтения называет последнюю целую запись, ничего не пишет.
    /// Целый конец `CJ` без маркера сверяется на обычном рукопожатии. Журналы умерших
    /// читаются без открытия на запись: такое открытие обрезало бы оборванный хвост и
    /// стёрло бы единственный признак потери.
    async fn truncation_candidates(&mut self) -> Result<Vec<TruncationCandidate>, WorkerError> {
        let mut candidates = Vec::new();
        let (cursor, pending) = self
            .store
            .call(|slot| {
                let store = store_mut(slot)?;
                Ok((store.cj_cursor()?, store.cj_pending_truncation()?))
            })
            .await?;
        // Чистый конец `CJ` сверяется на обычном рукопожатии, а не здесь: иначе
        // каждый старт ждал бы хаб зря. Предполётная сверка — только при настоящей потере.
        if let Some(pending) = pending {
            candidates.push(TruncationCandidate {
                journal_id: Uuid::parse_str(&cursor.journal_id)
                    .map_err(|_| WorkerError::Protocol)?,
                kind: JournalKind::Cj,
                first_stored_seq: pending.first_stored_seq,
                last_intact_seq: pending.last_intact_seq,
                acked_seq: pending.acked_seq,
                dir: self.config.data_dir.join("cj"),
                cut: true,
            });
        }
        let executions = self.config.data_dir.join("executions");
        let scanned = tokio::task::spawn_blocking(move || Self::scan_dead_supervisors(&executions))
            .await
            .map_err(|_| WorkerError::StoreThread)??;
        candidates.extend(scanned);
        Ok(candidates)
    }

    /// Один control-сеанс без `data`: `Hello` называет потерянные хвосты, ответ даёт
    /// закоммиченный номер каждого журнала. Данные после этого не нужны.
    async fn truncation_handshake(
        &mut self,
        boot_id: &str,
        candidates: &[TruncationCandidate],
    ) -> Result<Accepted, WorkerError> {
        let configured = self.config.restore_generation;
        let (cursor, generation) = self
            .store
            .call(move |slot| {
                let store = store_mut(slot)?;
                initialize_generation(store, configured)?;
                Ok((
                    store.cj_cursor()?,
                    store.restore_generation()?.ok_or(WorkerError::Protocol)?,
                ))
            })
            .await?;
        let token_file = self.config.token_file.clone();
        let ca_cert = self.config.ca_cert.clone();
        let (token, ca) = tokio::task::spawn_blocking(move || {
            Ok::<_, WorkerError>((read_token(&token_file)?, fs::read(ca_cert)?))
        })
        .await
        .map_err(|_| WorkerError::StoreThread)??;
        let mut metadata: MetadataValue<Ascii> = format!("Bearer {token}")
            .parse()
            .map_err(|_| WorkerError::InvalidConfig)?;
        metadata.set_sensitive(true);
        let auth = Bearer(metadata);
        let endpoint = Endpoint::from_shared(self.config.hub_url.clone())
            .map_err(|_| WorkerError::InvalidConfig)?
            .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
            .map_err(|_| WorkerError::Transport)?
            .connect_timeout(self.config.timers.handshake)
            .http2_keep_alive_interval(self.config.timers.http2_keepalive_interval)
            .keep_alive_timeout(self.config.timers.http2_keepalive_timeout)
            .keep_alive_while_idle(true)
            .buffer_size(8);
        let dial = self
            .config
            .hub_dial_path()
            .map_err(|_| WorkerError::InvalidConfig)?;
        let connection_id = Uuid::now_v7();
        let hello = Hello {
            machine_time_ms: crate::machine::now_ms(),
            installation_id: self.config.installation_id.to_string(),
            machine_id: self.config.machine_id.to_string(),
            restore_generation: generation.to_string(),
            protocol_version: PROTOCOL_VERSION,
            data_incarnation: None,
            connection_id: connection_id.to_string(),
            cj_journal_id: cursor.journal_id.clone(),
            cursors: candidates
                .iter()
                .map(|candidate| JournalCursor {
                    journal_id: candidate.journal_id.to_string(),
                    first_stored_seq: candidate.first_stored_seq,
                    last_seq: candidate.last_intact_seq,
                    acked_seq_known_to_worker: candidate.acked_seq,
                })
                .collect(),
            boot_id: boot_id.to_owned(),
            secrets_epoch: crate::secret::epoch(&self.config.secrets, boot_id),
            stream_kind: StreamKind::Control as i32,
            required_capabilities: vec![],
            optional_capabilities: advertised_capabilities_with(
                &self.config,
                self.catalogs.opencode_login_capable(&self.config),
                self.release,
                self.named_go_authorization.is_some(),
                false,
            ),
            truncated: candidates
                .iter()
                .map(|candidate| JournalTruncation {
                    journal_id: candidate.journal_id.to_string(),
                    last_intact_seq: candidate.last_intact_seq,
                })
                .collect(),
        };
        timeout(self.config.timers.handshake, async {
            let control = dial_hub(&endpoint, dial.as_deref())
                .await
                .map_err(|_| WorkerError::Transport)?;
            let mut control = WorkerControlClient::with_interceptor(control, auth)
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .max_encoding_message_size(MAX_MESSAGE_BYTES);
            let (tx, rx) = mpsc::channel(1);
            let restore_generation = hello.restore_generation.clone();
            send(
                &tx,
                ControlUp {
                    msg: Some(control_up::Msg::Hello(hello)),
                },
                self.config.timers.handshake,
            )
            .await?;
            let mut inbound = control
                .control(ReceiverStream::new(rx))
                .await
                .map_err(status_error)?
                .into_inner();
            match inbound
                .message()
                .await
                .map_err(status_error)?
                .and_then(|message| message.msg)
            {
                Some(control_down::Msg::HelloReply(reply)) => {
                    let accepted = accept(reply)?;
                    check_generation(
                        Uuid::parse_str(&restore_generation).map_err(|_| WorkerError::Protocol)?,
                        &accepted,
                    )?;
                    Ok(accepted)
                }
                _ => Err(WorkerError::Protocol),
            }
        })
        .await
        .map_err(|_| WorkerError::Timeout)?
    }

    /// Сверяет точку обрезки с курсором хаба: выше точки — журнал запечатывается и новых
    /// номеров не получает, иначе нумерация продолжается как раньше. Без возможности
    /// `journal_seal_v1` у хаба воркер не пишет и останавливается: хаб обновляют первым.
    /// `None` — службу остановили во время ожидания: главный цикл выходит штатно.
    async fn reconcile_truncation(
        &mut self,
        boot_id: &str,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<Vec<Uuid>>, WorkerError> {
        let candidates = self.truncation_candidates().await?;
        if candidates.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut cap = self.config.timers.backoff_min;
        loop {
            self.systemd_watchdog.ping();
            if *shutdown.borrow() {
                return Ok(None);
            }
            self.transition(SessionState::Connecting);
            let handshake = tokio::select! {
                _ = stopped(shutdown) => return Ok(None),
                result = self.truncation_handshake(boot_id, &candidates) => result,
            };
            match handshake {
                Ok(accepted) => {
                    return self
                        .apply_truncation(&candidates, &accepted)
                        .await
                        .map(Some);
                }
                Err(
                    error @ (WorkerError::RestoreGenerationChanged
                    | WorkerError::GenerationMismatch
                    | WorkerError::StateDivergence
                    | WorkerError::InvalidConfig
                    | WorkerError::JournalSealUnsupported),
                ) => return Err(error),
                Err(
                    error @ WorkerError::Hub {
                        code: tonic::Code::Unauthenticated,
                        ..
                    },
                ) => {
                    self.transition(SessionState::Rejected {
                        reason: RejectReason::CredentialRevoked as i32,
                        retryable: false,
                    });
                    return Err(error);
                }
                Err(
                    error @ WorkerError::Rejected {
                        retryable: false, ..
                    },
                ) => {
                    self.transition(SessionState::Rejected {
                        reason: match &error {
                            WorkerError::Rejected { reason, .. } => *reason,
                            _ => RejectReason::Unspecified as i32,
                        },
                        retryable: false,
                    });
                    return Err(error);
                }
                Err(error) => {
                    tracing::warn!(error_kind = ?error.kind(), "journal truncation reconcile failed");
                    let delay = Duration::from_nanos(rand::random_range(
                        0..=cap.as_nanos().min(u64::MAX as u128) as u64,
                    ));
                    tokio::select! {
                        _ = stopped(shutdown) => return Ok(None),
                        _ = sleep(delay) => {}
                    }
                    self.systemd_watchdog.ping();
                    cap = cap.saturating_mul(2).min(self.config.timers.backoff_max);
                }
            }
        }
    }

    async fn apply_truncation(
        &mut self,
        candidates: &[TruncationCandidate],
        accepted: &Accepted,
    ) -> Result<Vec<Uuid>, WorkerError> {
        // Возможность нужна только там, где есть что сверять: чистый конец файла и
        // курсор не выше него — обычный рестарт, старый хаб его переживает.
        let decisions: Vec<u64> = candidates
            .iter()
            .map(|candidate| {
                accepted
                    .committed
                    .iter()
                    .find(|cursor| cursor.journal_id == candidate.journal_id.to_string())
                    .map_or(0, |cursor| cursor.committed_seq)
            })
            .collect();
        let needs_reconciliation = candidates
            .iter()
            .zip(&decisions)
            .any(|(candidate, committed)| candidate.cut || *committed > candidate.last_intact_seq);
        if needs_reconciliation
            && !accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_JOURNAL_SEAL_V1)
        {
            tracing::error!(
                kind = "journal_seal_unsupported",
                "hub does not reconcile lost journal tails; updating the hub first is required"
            );
            return Err(WorkerError::JournalSealUnsupported);
        }
        let mut sealed_cj = false;
        let mut sealed_sj = Vec::new();
        for (candidate, committed) in candidates.iter().zip(decisions) {
            let decision = if committed > candidate.last_intact_seq {
                TruncationDecision::Seal
            } else {
                TruncationDecision::Resume
            };
            if decision == TruncationDecision::Seal {
                tracing::error!(
                    kind = "journal_sealed",
                    journal_id = %candidate.journal_id,
                    journal_kind = match candidate.kind {
                        JournalKind::Cj => "cj",
                        JournalKind::Sj => "sj",
                    },
                    last_intact_seq = candidate.last_intact_seq,
                    committed_seq = committed,
                    "storage lost journal records below the hub cursor; the journal is sealed"
                );
            } else {
                tracing::warn!(
                    kind = "journal_truncation_resumed",
                    journal_id = %candidate.journal_id,
                    last_intact_seq = candidate.last_intact_seq,
                    committed_seq = committed,
                    "journal continues after a lost tail"
                );
            }
            match candidate.kind {
                JournalKind::Cj => {
                    sealed_cj = decision == TruncationDecision::Seal;
                    let last_intact_seq = candidate.last_intact_seq;
                    self.store
                        .call(move |slot| {
                            store_mut(slot)?.resolve_cj_truncation(decision, last_intact_seq)?;
                            Ok(())
                        })
                        .await?;
                }
                JournalKind::Sj => {
                    canterlot_journal::resolve_truncation_at(
                        &candidate.dir,
                        candidate.last_intact_seq,
                        decision,
                    )
                    .map_err(StoreError::from)?;
                    if decision == TruncationDecision::Seal {
                        sealed_sj.push(candidate.journal_id);
                    }
                }
            }
        }
        if sealed_cj {
            // Запечатанный `CJ` не пишется: владельцу нужно сбросить локальное состояние.
            return Err(WorkerError::Store(StoreError::CjSealed));
        }
        Ok(sealed_sj)
    }

    /// Снимок умерших сопровождений: только чтение, в отдельном потоке. Живой писатель
    /// держит замок и пропускается; запечатанный журнал уже не пишется и тоже не нужен.
    fn scan_dead_supervisors(executions: &Path) -> Result<Vec<TruncationCandidate>, WorkerError> {
        let entries = match std::fs::read_dir(executions) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut candidates = Vec::new();
        for entry in entries {
            let dir = entry?.path().join("sj");
            if !dir.join("header").try_exists()? {
                continue;
            }
            match scan_dead_journal(&dir) {
                Ok(Some(dead)) => {
                    candidates.push(TruncationCandidate {
                        journal_id: dead.journal_id,
                        kind: JournalKind::Sj,
                        first_stored_seq: dead.first_stored_seq,
                        last_intact_seq: dead.last_intact_seq,
                        acked_seq: dead.acked_seq,
                        dir,
                        cut: dead.cut,
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    // Порчу до хвоста назовёт объявление потерянного журнала; здесь важно
                    // не спутать её с обрывом и не стереть признак открытием на запись.
                    let journal_id = canterlot_journal::journal_id(&dir)
                        .map(|id| id.0.to_string())
                        .unwrap_or_default();
                    tracing::warn!(
                        kind = "journal_preflight_unreadable",
                        journal_id = %journal_id,
                        error_kind = ?std::mem::discriminant(&error),
                        "dead supervisor journal skipped by the truncation preflight"
                    );
                }
            }
        }
        Ok(candidates)
    }

    /// Первое локальное включение именованного Go: только при открытом выпускном
    /// рубильнике, под закрытым выпуском выдачи и не раньше появления менеджера.
    /// Обычный запуск, чтение конфига и открытие хранилища барьер не поднимают.
    async fn prepare_named_go(&mut self) {
        if !self.release.go_execution() || self.named_go_authorization.is_some() {
            return;
        }
        let Some(authorization) = NamedGoLocalOptInAuthorized::from_release_gate(self.release)
        else {
            return;
        };
        let Some(manager) = self.manager.as_ref() else {
            return;
        };
        match manager.activate_local_named_go(authorization).await {
            Ok(result) => {
                if let Some(admission) = result.admission() {
                    #[cfg(any(test, feature = "test-seams"))]
                    if let Some(manager) = self.manager.as_ref() {
                        manager.set_release_gates(self.release);
                    }
                    self.named_go_authorization = Some(admission);
                    tracing::info!(
                        kind = "named_go_local_opt_in_activated",
                        "named Go local opt-in activated"
                    );
                } else {
                    let reason = match result.outcome {
                        NamedGoLocalOptInOutcome::Deferred(deferral) => match deferral {
                            NamedGoLocalOptInDeferral::RollbackIntent => "rollback_intent",
                            NamedGoLocalOptInDeferral::ActiveOwnership => "active_ownership",
                            NamedGoLocalOptInDeferral::AmbiguousOwnership => "ambiguous_ownership",
                            NamedGoLocalOptInDeferral::UnfinishedJournal => "unfinished_journal",
                            NamedGoLocalOptInDeferral::LocalProfileRequired => {
                                "local_profile_required"
                            }
                            NamedGoLocalOptInDeferral::LocalProfileUnavailable => {
                                "local_profile_unavailable"
                            }
                        },
                        NamedGoLocalOptInOutcome::Activated => "unexpected",
                    };
                    tracing::info!(
                        kind = "named_go_local_opt_in_deferred",
                        reason,
                        "named Go local opt-in deferred; ordinary work continues"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    kind = "named_go_local_opt_in_error",
                    error_kind = ?std::mem::discriminant(&error),
                    "named Go local opt-in is not confirmed; ordinary work continues"
                );
            }
        }
    }

    async fn attempt(
        &mut self,
        boot_id: &str,
        live_since: &mut Option<Instant>,
    ) -> Result<(), WorkerError> {
        // Перерабатываем только уже завершённые задачи: живая блокирующая
        // сверка в фоне не должна задерживать следующее соединение.
        let mut index = 0;
        while index < self.native_catalog_tasks.len() {
            if self.native_catalog_tasks[index].is_finished() {
                let task = self.native_catalog_tasks.swap_remove(index);
                let _ = task.await;
            } else {
                index += 1;
            }
        }
        self.prepare_named_go().await;
        if let Some(manager) = self.manager.as_ref() {
            manager.set_hub_go_execution(false);
        }
        let connection_id = Uuid::now_v7();
        let configured = self.config.restore_generation;
        let (cursor, generation, open_last_seq) = self
            .store
            .call(move |slot| {
                let store = store_mut(slot)?;
                initialize_generation(store, configured)?;
                Ok((
                    store.cj_cursor()?,
                    store.restore_generation()?.ok_or(WorkerError::Protocol)?,
                    store.cj_open_last_seq(),
                ))
            })
            .await?;
        let token_file = self.config.token_file.clone();
        let ca_cert = self.config.ca_cert.clone();
        let (token, ca) = tokio::task::spawn_blocking(move || {
            Ok::<_, WorkerError>((read_token(&token_file)?, fs::read(ca_cert)?))
        })
        .await
        .map_err(|_| WorkerError::StoreThread)??;
        let mut metadata: MetadataValue<Ascii> = format!("Bearer {token}")
            .parse()
            .map_err(|_| WorkerError::InvalidConfig)?;
        metadata.set_sensitive(true);
        let auth = Bearer(metadata);
        let endpoint = Endpoint::from_shared(self.config.hub_url.clone())
            .map_err(|_| WorkerError::InvalidConfig)?
            .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
            .map_err(|_| WorkerError::Transport)?
            .connect_timeout(self.config.timers.handshake)
            .http2_keep_alive_interval(self.config.timers.http2_keepalive_interval)
            .keep_alive_timeout(self.config.timers.http2_keepalive_timeout)
            .keep_alive_while_idle(true)
            .buffer_size(8);
        let dial = self
            .config
            .hub_dial_path()
            .map_err(|_| WorkerError::InvalidConfig)?;
        let (control, data) = timeout(self.config.timers.handshake, async {
            let control = dial_hub(&endpoint, dial.as_deref())
                .await
                .map_err(|_| WorkerError::Transport)?;
            let data = dial_hub(&endpoint, dial.as_deref())
                .await
                .map_err(|_| WorkerError::Transport)?;
            Ok::<_, WorkerError>((control, data))
        })
        .await
        .map_err(|_| WorkerError::Timeout)??;
        self.transition(SessionState::Handshaking);
        tracing::info!(%connection_id, "session connected");
        let cj_pilot = self
            .store
            .call(|slot| {
                let store = store_mut(slot)?;
                Ok(store.journal_next_requires_pilot(store.cj_journal_id()?)?)
            })
            .await?;
        let initial_sj = self
            .manager
            .as_ref()
            .unwrap()
            .permitted_cursors(false)
            .await?;
        // Нативный форк объявляется только на проверенной версии CLI: проба та же, что
        // у запуска, и делит с ним кэш по бинарнику.
        let version_cache = self.config.data_dir.join(".cli-versions.json");
        let version_probe = self.config.execution.supervisor.cli_version_probe;
        let claude_version = match &self.config.claude_code {
            Some(cfg) => crate::adapter::claude_code::version::check_with_cache(
                &cfg.executable,
                version_probe,
                Some(&version_cache),
            )
            .await
            .ok(),
            None => None,
        };
        let codex_version = match &self.config.codex {
            Some(cfg) => crate::adapter::codex::version::check_with_cache(
                &cfg.executable,
                version_probe,
                Some(&version_cache),
            )
            .await
            .ok(),
            None => None,
        };
        let native_go_authorization = if self.release.go_native_execution() {
            match self
                .manager
                .as_ref()
                .unwrap()
                .activate_local_native_go(self.release)
                .await
            {
                Ok(authorization) => authorization,
                Err(error) => {
                    tracing::warn!(kind = "native_go_local_opt_in_error",
                        error_kind = ?std::mem::discriminant(&error), "native Go local opt-in unavailable");
                    None
                }
            }
        } else {
            None
        };
        let mut optional_capabilities = advertised_capabilities_with(
            &self.config,
            self.catalogs.opencode_login_capable(&self.config),
            self.release,
            self.named_go_authorization.is_some(),
            native_go_authorization.is_some(),
        );
        #[cfg(feature = "test-seams")]
        if !self.control_opened
            && crate::exec::supports_input_reconciliation(self.release)
            && optional_capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_NATIVE_INPUT_READY_V1)
            && self
                .manager
                .as_ref()
                .unwrap()
                .input_reconciliation_enabled()
        {
            optional_capabilities.push(input_audit::CAP.to_owned());
        }
        optional_capabilities.extend(fork_at_capabilities(
            &self.config,
            claude_version.as_ref(),
            codex_version.as_ref(),
        ));
        let mut hello = Hello {
            machine_time_ms: crate::machine::now_ms(),
            installation_id: self.config.installation_id.to_string(),
            machine_id: self.config.machine_id.to_string(),
            restore_generation: generation.to_string(),
            protocol_version: PROTOCOL_VERSION,
            data_incarnation: None,
            connection_id: connection_id.to_string(),
            cj_journal_id: cursor.journal_id.clone(),
            cursors: (!cj_pilot)
                .then_some(cursor.clone())
                .into_iter()
                .chain(initial_sj)
                .collect(),
            boot_id: boot_id.to_owned(),
            // Эпоха хранилища: хаб по ней узнаёт, что tmpfs очищен и файлы исчезли.
            secrets_epoch: crate::secret::epoch(&self.config.secrets, boot_id),
            stream_kind: StreamKind::Control as i32,
            required_capabilities: vec![],
            optional_capabilities,
            // Чистый конец `CJ` тоже мог провалиться ниже курсора хаба (потерян
            // последний сегмент или откатился снимок): хаб сверяет его и, если он
            // выше, запечатывает журнал, а воркер проверяет ответ до первой записи.
            // Только на первом рукопожатии: после него конец уже сверен.
            truncated: (!self.cj_open_checked)
                .then(|| JournalTruncation {
                    journal_id: cursor.journal_id.clone(),
                    last_intact_seq: open_last_seq,
                })
                .into_iter()
                .collect(),
        };
        let mut control = WorkerControlClient::with_interceptor(control, auth.clone())
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES);
        // Третье соединение подключается при первой загрузке картинки.
        let media = WorkerDataClient::with_interceptor(
            dial_hub_lazy(&endpoint, dial.as_deref()),
            auth.clone(),
        )
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
        let mut data = WorkerDataClient::with_interceptor(data, auth)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES);
        // Ещё одно место только на тестовом Control. Замер не занимает последнее.
        #[cfg(feature = "test-seams")]
        let capacity = 1 + usize::from(
            hello
                .optional_capabilities
                .iter()
                .any(|c| c == input_audit::CAP),
        );
        #[cfg(not(feature = "test-seams"))]
        let capacity = 1;
        let (tx, rx) = mpsc::channel(capacity);
        // Актор отдаёт ответ без ожидания. Heartbeat и отчёты не должны
        // занимать его место в очереди того же соединения.
        // MAX_PROBES на хабе допускает 16 одновременных проб разных исполнений машины.
        const READINESS_REPLY_CAPACITY: usize = 16;
        let (readiness_tx, readiness_rx) = if hello
            .optional_capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_GO_NATIVE_INPUT_READY_V1)
        {
            let (send, receive) = mpsc::channel(READINESS_REPLY_CAPACITY);
            (Some(send), Some(receive))
        } else {
            (None, None)
        };
        let (data_tx, data_rx) = mpsc::channel(8);
        let (mut inbound, data_inbound, accepted) = timeout(self.config.timers.handshake, async {
            hello.machine_time_ms = crate::machine::now_ms();
            send(
                &tx,
                ControlUp {
                    msg: Some(control_up::Msg::Hello(hello.clone())),
                },
                self.config.timers.handshake,
            )
            .await?;
            let main = ReceiverStream::new(rx);
            let reply = match readiness_rx {
                Some(replies) => {
                    let replies = ReceiverStream::new(replies);
                    // Тест держит чтение Ready до закрытия пустого потока.
                    #[cfg(all(test, feature = "test-seams", feature = "fault-injection"))]
                    let replies = ReceiverStream::new(
                        self.pause_test_readiness.take().unwrap_or_else(|| {
                            let (_, receive) = mpsc::channel(1);
                            receive
                        }),
                    )
                    .chain(replies);
                    control.control(main.merge(replies)).await
                }
                None => control.control(main).await,
            };
            let mut inbound = reply.map_err(status_error)?.into_inner();
            let mut accepted = match inbound
                .message()
                .await
                .map_err(status_error)?
                .and_then(|message| message.msg)
            {
                Some(control_down::Msg::HelloReply(reply)) => accept(reply)?,
                _ => return Err(WorkerError::Protocol),
            };
            check_generation(generation, &accepted)?;
            let pilot = accepted.capabilities.iter().any(|c| c == "pilot_v1");
            if pilot {
                hello.cursors = std::iter::once(cursor.clone())
                    .chain(self.manager.as_ref().unwrap().journal_cursors())
                    .collect();
            }
            let bind_data = offers_data_incarnation(&hello.optional_capabilities)
                && offers_data_incarnation(&accepted.capabilities);
            hello.data_incarnation = match accepted.data_incarnation.take() {
                Some(proof)
                    if bind_data && Uuid::parse_str(&proof).is_ok_and(|id| !id.is_nil()) =>
                {
                    Some(proof)
                }
                None if !bind_data => None,
                _ => return Err(WorkerError::Protocol),
            };
            hello.truncated.clear();
            hello.stream_kind = StreamKind::Data as i32;
            hello.machine_time_ms = crate::machine::now_ms();
            send(
                &data_tx,
                DataUp {
                    msg: Some(data_up::Msg::Hello(hello.clone())),
                },
                self.config.timers.handshake,
            )
            .await?;
            let mut data_inbound = data
                .data(ReceiverStream::new(data_rx))
                .await
                .map_err(status_error)?
                .into_inner();
            let data_accepted = match data_inbound
                .message()
                .await
                .map_err(status_error)?
                .and_then(|message| message.msg)
            {
                Some(data_down::Msg::HelloReply(reply)) => accept(reply)?,
                _ => return Err(WorkerError::Protocol),
            };
            if data_accepted.data_incarnation.is_some() {
                return Err(WorkerError::Protocol);
            }
            if data_accepted.restore_generation != accepted.restore_generation {
                return Err(WorkerError::RestoreGenerationChanged);
            }
            for remote in data_accepted.committed {
                if !accepted
                    .committed
                    .iter()
                    .any(|c| c.journal_id == remote.journal_id)
                {
                    accepted.committed.push(remote);
                }
            }
            Ok((inbound, data_inbound, accepted))
        })
        .await
        .map_err(|_| WorkerError::Timeout)??;
        if !self.cj_open_checked {
            let committed = accepted
                .committed
                .iter()
                .find(|remote| remote.journal_id == hello.cj_journal_id)
                .map_or(0, |remote| remote.committed_seq);
            if committed > open_last_seq {
                if !accepted
                    .capabilities
                    .iter()
                    .any(|cap| cap == CAPABILITY_JOURNAL_SEAL_V1)
                {
                    return Err(WorkerError::JournalSealUnsupported);
                }
                let last_intact_seq = open_last_seq;
                self.store
                    .call(move |slot| {
                        store_mut(slot)?
                            .resolve_cj_truncation(TruncationDecision::Seal, last_intact_seq)?;
                        Ok(())
                    })
                    .await?;
                tracing::error!(
                    kind = "journal_sealed",
                    journal_id = %hello.cj_journal_id,
                    journal_kind = "cj",
                    last_intact_seq = open_last_seq,
                    committed_seq = committed,
                    "storage lost journal records below the hub cursor; the journal is sealed"
                );
                return Err(WorkerError::CjSealed);
            }
            self.cj_open_checked = true;
        }
        *self.hub_link.lock().expect("hub link lock") = (
            Some(accepted.hub_version.clone()).filter(|v| !v.is_empty()),
            Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        );
        let pilot = accepted.capabilities.iter().any(|cap| cap == "pilot_v1");
        let named_go_enabled = self.release.go_execution()
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_EXECUTION_V1);
        self.manager
            .as_ref()
            .unwrap()
            .set_hub_go_execution(named_go_enabled);
        let native_go_enabled = hello.data_incarnation.is_some()
            && canterlot_proto::go_native_execution::hub_worker_capability(
                self.release,
                hello
                    .optional_capabilities
                    .iter()
                    .any(|cap| cap == CAPABILITY_GO_NATIVE_EXECUTION_V1),
                &accepted.capabilities,
            );
        let native_hub_link = self.manager.as_ref().unwrap().native_hub_link(
            connection_id,
            native_go_authorization.filter(|_| native_go_enabled),
        );
        #[cfg(feature = "test-seams")]
        {
            self.control_opened = true;
        }
        let native_probe_enabled = native_go_enabled
            && hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_NATIVE_INPUT_READY_V1)
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_NATIVE_INPUT_READY_V1);
        let readiness_tx = readiness_tx.filter(|_| native_probe_enabled);
        let native_enabled = self.release.go_declarations()
            && !self.config.go_profiles.is_empty()
            && hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_NATIVE_CATALOG_V1)
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_NATIVE_CATALOG_V1)
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_DECLARATIONS_V1);
        let mut _native_catalog_guard = None;
        let mut native_epoch = None;
        if native_enabled {
            let prober: std::sync::Arc<dyn go_native::NativeCatalogProber> = {
                #[cfg(test)]
                {
                    self.native_catalog_runtime
                        .prober_override
                        .clone()
                        .unwrap_or_else(|| std::sync::Arc::new(go_native::RealNativeCatalogProber))
                }
                #[cfg(not(test))]
                {
                    std::sync::Arc::new(go_native::RealNativeCatalogProber)
                }
            };
            let (guard, task) = go_native::start_native_catalog(
                std::sync::Arc::clone(&self.native_catalog_runtime),
                self.config.clone(),
                self.catalogs.clone(),
                prober,
                #[cfg(feature = "fault-injection")]
                self.native_refresh,
            );
            self.native_catalog_tasks.push(task);
            native_epoch = Some(guard.epoch());
            _native_catalog_guard = Some(guard);
        }
        let named_go_authorization = self.named_go_authorization;
        let hub_records = data::HubRecords::from_capabilities(&accepted.capabilities);
        // Последнее рукопожатие решает и тогда, когда к выключению связи с хабом уже нет:
        // итоги дойдут после загрузки.
        self.manager.as_ref().unwrap().set_hub_shutdown_stop(
            accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_SHUTDOWN_STOP_V1),
        );
        let limits_fable = hub_records.limits_fable;
        let provider_credits = accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_PROVIDER_CREDITS_V1);
        let diagnostics = JournalDiagnostics::default();
        if cj_pilot && !pilot {
            diagnostics
                .withheld(Uuid::parse_str(&cursor.journal_id).map_err(|_| WorkerError::Protocol)?);
        }
        if !pilot {
            for local in self.manager.as_ref().unwrap().journal_cursors() {
                if !hello
                    .cursors
                    .iter()
                    .any(|c| c.journal_id == local.journal_id)
                {
                    diagnostics.withheld(
                        Uuid::parse_str(&local.journal_id).map_err(|_| WorkerError::Protocol)?,
                    );
                }
            }
        }
        let exec_enabled = accepted.capabilities.iter().any(|cap| cap == "exec_v1");
        let suggest_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == "workdir_suggest_v1");
        let owner_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == "owner_instructions_v1");
        let write_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == "instructions_write_v1");
        let mcp_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_MCP_SERVERS_V1);
        let mcp_config_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_MCP_CONFIG_V1);
        let opencode_catalog_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_OPENCODE_CATALOG_V1);
        // Хаб без этой возможности настройку не пришлёт и не снимет: действует worker.toml.
        if !opencode_catalog_enabled {
            self.catalogs.set_opencode_filter(&self.config, None);
        }
        // Удержание списка и сообщения входа — только с новым хабом: старый
        // маршрутизировал бы на мёртвые модели.
        let opencode_login_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_OPENCODE_LOGIN_V1);
        self.catalogs
            .set_opencode_login(&self.config, opencode_login_enabled);
        // Без таблицы `[claude_code]` прямой запрос истории не принимается, что бы ни
        // согласовал хаб.
        let histories_enabled = self.config.claude_code.is_some()
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == "claude_histories_v1");
        let probe_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == "path_probe_v1");
        let precheck_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_SCHEDULE_PRECHECK_V1);
        let secret_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_SECRET_REQUESTS_V2);
        let lease_enabled = accepted
            .capabilities
            .iter()
            .any(|cap| cap == "resource_lease_v1");
        // Каталог навыков Codex/Pi/OpenCode: выпускной рубильник, настроенный
        // харнесс и согласованная возможность; живое сопровождение докажет
        // свою IPC-возможность.
        let session_catalog_enabled = self.release.project_skills_catalog()
            && self.config.codex.is_some()
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_SESSION_CATALOG_CODEX_V1);
        let session_catalog_pi_enabled = self.release.project_skills_catalog()
            && self.config.pi.is_some()
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_SESSION_CATALOG_PI_V1);
        let session_catalog_opencode_enabled = self.release.project_skills_catalog()
            && self.config.opencode.is_some()
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_SESSION_CATALOG_OPENCODE_V1);
        // Задачи на месте включены ровно на время этого соединения: охрана выключает их
        // при любом выходе из сеанса, и факты задач больше не пишутся.
        let jobs_enabled = exec_enabled
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_JOBS_INPLACE_V1);
        self.manager
            .as_ref()
            .unwrap()
            .set_jobs_enabled(jobs_enabled);
        let _jobs_gate = JobsGate(self.manager.as_ref().unwrap().jobs());
        let mut chunk_updates = self
            .manager
            .as_ref()
            .unwrap()
            .jobs()
            .filter(|_| jobs_enabled)
            .map(|jobs| jobs.subscribe_chunks());
        let mut jobs_outbound: Option<ControlUp> = None;
        let mut chunk_outbound: VecDeque<ControlUp> = VecDeque::new();
        // Мост носителя принимает запросы только на соединении, где `runners_v1` согласована:
        // иначе хаб закрыл бы поток отказом `capability_missing`.
        let runners_bridge = self
            .runners
            .as_ref()
            .filter(|_| {
                accepted
                    .capabilities
                    .iter()
                    .any(|cap| cap == CAPABILITY_RUNNERS_V1)
            })
            .map(|link| link.bridge.clone());
        let _runners_link = runners_bridge.as_ref().map(|bridge| bridge.connect());
        // Команды и факты носителя живут ровно на согласованном соединении.
        let runners_enabled = runners_bridge.is_some();
        let carrier = self.manager.as_ref().unwrap().carrier();
        if let Some(carrier) = &carrier {
            carrier.set_enabled(runners_enabled);
        }
        let _carrier_gate = CarrierGate(carrier);
        let mut runners_outbound: Option<ControlUp> = None;
        let watch_enabled = pilot && accepted.capabilities.iter().any(|cap| cap == "watchdog_v1");
        if watch_enabled {
            self.watchdog.ensure_started();
        }
        self.manager
            .as_ref()
            .unwrap()
            .set_attachment_source(pilot.then(|| {
                std::sync::Arc::new(GrpcAttachmentSource {
                    client: data.clone(),
                }) as std::sync::Arc<dyn AttachmentSource>
            }));
        self.manager
            .as_ref()
            .unwrap()
            .set_media_sink(pilot.then(|| {
                std::sync::Arc::new(GrpcMediaSink {
                    client: media.clone(),
                }) as std::sync::Arc<dyn MediaSink>
            }));
        self.manager
            .as_ref()
            .unwrap()
            .set_agent_caller(pilot.then(|| {
                std::sync::Arc::new(GrpcAgentCaller {
                    client: data.clone(),
                }) as std::sync::Arc<dyn crate::exec::AgentCaller>
            }));
        self.manager.as_ref().unwrap().set_enabled(exec_enabled);
        if let Some(refresh) = &self.go_catalog_refresh {
            refresh.notify_one();
        }
        self.transition(SessionState::Reconciling);
        check_generation(generation, &accepted)?;
        let withheld_cj = cj_pilot && !pilot;
        let committed = accepted
            .committed
            .iter()
            .find(|c| c.journal_id == cursor.journal_id)
            .map_or(
                if withheld_cj {
                    cursor.acked_seq_known_to_worker
                } else {
                    0
                },
                |c| c.committed_seq,
            );
        if committed > cursor.last_seq
            || committed < cursor.acked_seq_known_to_worker
            || cursor.first_stored_seq > committed.saturating_add(1)
        {
            return Err(WorkerError::StateDivergence);
        }
        self.store
            .call(move |slot| {
                store_mut(slot)?.on_cj_ack(committed)?;
                Ok(())
            })
            .await?;
        self.manager.as_ref().unwrap().on_cj_ack(committed);
        let replay_end = if withheld_cj {
            committed
        } else {
            cursor.last_seq
        };
        let mut acknowledged = committed;
        let mut received_ack = committed;
        let mut next_seq = committed + 1;
        let mut pending_batches: VecDeque<Pending> = VecDeque::new();
        let mut pending_heartbeat: Option<Pending> = None;
        let mut heartbeat_seq = 0u64;
        let mut heartbeat_at = Instant::now() + self.config.timers.heartbeat;
        let journal_id = cursor.journal_id;
        let mut commands = VecDeque::new();
        // Непостоянные типизированные исходы именованных команд: ограничены,
        // пока не отправлены, приём новых команд приостанавливается.
        let mut named_go_outcomes: VecDeque<ControlUp> = VecDeque::new();
        let mut native_go_outcomes: VecDeque<ControlUp> = VecDeque::new();
        let mut store_ack: Option<u64> = None;
        let mut dirty = true;
        let cj_grown = self.store.cj_grown();
        let mut ready_batch: Option<(ControlUp, u64)> = None;
        let mut heartbeat_outbound = None;
        let mut range_outbound = None;
        let mut report_outbound = None;
        let mut report_created = false;
        let mut reconciled = false;
        let mut catalog_updates = self.catalogs.subscribe();
        let _ = catalog_updates.borrow_and_update();
        let mut machine_dirty = pilot;
        #[cfg(test)]
        let _ = &machine_dirty;
        #[cfg(test)]
        let machine_send_gate = self.machine_send_gate.clone();
        // Полное состояние очереди при подключении и при каждом изменении.
        let mut lease_updates = self
            .lease
            .as_ref()
            .filter(|_| lease_enabled)
            .map(|lease| lease.snapshot());
        let mut lease_outbound = lease_updates
            .as_mut()
            .map(|updates| lease_state_message(&updates.borrow_and_update()));
        let mut metrics_at = Instant::now() + self.config.machine.metrics_interval;
        // Провайдер и источник запроса: `true` — тикер простоя, `false` — запрос хаба.
        let mut polls: VecDeque<(String, PollKind)> = VecDeque::new();
        let mut limits_outbound = None;
        let mut legacy_limits_outbound = None;
        // Провайдер текущего опроса: по нему назначается свой повтор после сбоя.
        let mut limits_provider: Option<String> = None;
        let mut limits_operation: Option<LimitsFuture> = None;
        // Ждёт только последний запрос: пока идёт листинг, ввод уже ушёл дальше.
        let mut suggest_next: Option<SuggestWorkdirs> = None;
        let mut suggest_outbound = None;
        type SuggestFuture = Pin<Box<dyn Future<Output = WorkdirSuggestions> + Send>>;
        let mut suggest_operation: Option<SuggestFuture> = None;
        // История Claude Code: тоже только последний запрос.
        let mut histories_next: Option<ListClaudeHistories> = None;
        let mut histories_outbound = None;
        type HistoriesFuture = Pin<Box<dyn Future<Output = ClaudeHistories> + Send>>;
        let mut histories_operation: Option<HistoriesFuture> = None;
        // Проба пути: тоже только последний запрос; чтение файла идёт в отдельном потоке.
        let mut probe_queue =
            crate::machine::probe::PendingProbes::new(crate::machine::probe::MAX_CONCURRENT_PROBES);
        let mut probe_outbound: VecDeque<ControlUp> = VecDeque::new();
        let probe_permits = crate::machine::probe::process_permits();
        type ProbeFuture = Pin<Box<dyn Future<Output = PathProbe> + Send>>;
        let mut probe_operation: Option<ProbeFuture> = None;
        // Предпроверка расписания: одна попытка за раз с зарезервированным
        // слотом ответа; новая просьба при занятом слоте получает `busy`,
        // готовый ответ никогда не затирается.
        let mut precheck_next: Option<SchedulePrecheck> = None;
        let mut precheck_outbound: VecDeque<ControlUp> = VecDeque::new();
        type PrecheckFuture = Pin<Box<dyn Future<Output = PrecheckResult> + Send>>;
        let mut precheck_operation: Option<PrecheckFuture> = None;
        // Каталог навыков активного исполнения: ожидания живут только на этом
        // соединении и снимаются вместе с ним; ответы ограничены той же
        // очередью, чтобы затор отправки не копил непостоянные кадры.
        let mut catalog_operations: Vec<SessionCatalogFuture<'_>> = Vec::new();
        let mut catalog_outbound: VecDeque<CatalogOutbound> = VecDeque::new();
        // Чтение инструкций владельца: тоже только последний запрос.
        let mut owner_next: Option<ReadOwnerInstructions> = None;
        let mut owner_outbound: Option<ControlUp> = None;
        type OwnerFuture = Pin<Box<dyn Future<Output = ControlUp> + Send>>;
        let mut owner_operation: Option<OwnerFuture> = None;
        // Запись инструкций: только при согласованной instructions_write_v1.
        let mut owner_write_next: std::collections::VecDeque<
            canterlot_proto::worker::v1::WriteOwnerInstructions,
        > = std::collections::VecDeque::new();
        let mut owner_write_outbound: std::collections::VecDeque<ControlUp> =
            std::collections::VecDeque::new();
        type OwnerWriteFuture = Pin<Box<dyn Future<Output = ControlUp> + Send>>;
        let mut owner_write_operation: Option<OwnerWriteFuture> = None;
        let mut project_next: std::collections::VecDeque<
            canterlot_proto::worker::v1::ProjectInstructionsRequest,
        > = std::collections::VecDeque::new();
        let mut project_outbound: std::collections::VecDeque<ControlUp> =
            std::collections::VecDeque::new();
        type ProjectFuture = Pin<Box<dyn Future<Output = ControlUp> + Send>>;
        let mut project_operation: Option<ProjectFuture> = None;
        // Список настроенных MCP-серверов: тоже только последний запрос.
        let mut mcp_next: Option<RequestMcpServers> = None;
        let mut mcp_outbound: Option<ControlUp> = None;
        // Ответы о каталоге OpenCode считаются сразу по последней пробе.
        let mut opencode_outbound: std::collections::VecDeque<ControlUp> =
            std::collections::VecDeque::new();
        // Вход в OpenCode: одна попытка на машину. Она живёт на воркере, поэтому обрыв
        // управления её не рвёт, а новое соединение переотправляет хабу последнее
        // состояние под его `request_id`.
        let login = self.login.clone();
        let mut login_updates = login.connect();
        let mut login_outbound: std::collections::VecDeque<ControlUp> =
            std::collections::VecDeque::new();
        if opencode_login_enabled && let Some(update) = &login_updates.current {
            login_outbound.push_back(opencode_login_message(&update.request_id, &update.state));
        }
        type McpFuture = Pin<Box<dyn Future<Output = ControlUp> + Send>>;
        let mut mcp_operation: Option<McpFuture> = None;
        // Правки конфигураций идут по одной на машину: файлы и команды CLI не любят гонок.
        let mut mcp_config_queue: VecDeque<McpConfigRequest> = VecDeque::new();
        let mut mcp_config_outbound: Option<ControlUp> = None;
        type McpConfigFuture = Pin<Box<dyn Future<Output = ControlUp> + Send>>;
        let mut mcp_config_operation: Option<McpConfigFuture> = None;
        // Отчёт сторожа: первый вскоре после подключения, затем раз в 5 минут и сразу,
        // когда свободное место пересекло порог вниз.
        let mut watch_at = Instant::now() + WATCH_FIRST_DELAY;
        let mut watch_outbound: Option<ControlUp> = None;
        type WatchFuture<'a> = Pin<Box<dyn Future<Output = Option<MachineWatch>> + Send + 'a>>;
        let mut watch_operation: Option<WatchFuture> = None;
        let mut disk_above: Option<bool> = None;
        let disk_warn = self
            .config
            .machine
            .disk_warn_free_gb
            .saturating_mul(1_000_000_000);
        let session_state = self.state.clone();
        let manager = self.manager.as_ref().unwrap();
        let (data_state, mut data_attached) = watch::channel(true);
        #[cfg(any(feature = "test-seams", feature = "fault-injection"))]
        let native_hub_link = {
            let mut link = native_hub_link;
            #[cfg(feature = "test-seams")]
            {
                link.original_data = Some(data_attached.clone());
            }
            #[cfg(feature = "fault-injection")]
            {
                link.probe_trace = Some(self.probe.native_readiness.clone());
            }
            link
        };
        #[cfg(feature = "test-seams")]
        let mut audit = input_audit::Lane::new(
            &native_hub_link,
            &tx,
            &hello.optional_capabilities,
            &accepted.capabilities,
            native_probe_enabled,
        );
        #[cfg(all(test, feature = "test-seams"))]
        {
            audit.events.clone_from(&self.audit_events);
        }
        let (activate_data, data_active) = watch::channel(false);
        let data_loop = data::run(
            data::Stream {
                #[cfg(feature = "fault-injection")]
                probe: self.probe.clone(),
                pilot,
                hub_records,
                diagnostics: diagnostics.clone(),
                live_limits: self.live_limits.clone(),
                client: data,
                hello: hello.clone(),
                tx: data_tx,
                inbound: data_inbound,
                committed: data::session_committed(
                    &hello,
                    &accepted,
                    self.manager.as_ref().unwrap(),
                )?,
            },
            manager,
            self.relay.as_mut().unwrap(),
            &self.config.timers,
            data_state,
            self.store.client(),
            data_active,
        );
        tokio::pin!(data_loop);
        let go_poll_enabled = self.release.go_usage_poll()
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_USAGE_POLL_V1);
        let go_suppression_enabled = self.release.go_usage_poll()
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_V1);
        let go_drain_enabled = go_suppression_enabled
            && accepted
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1);
        let shutdown_enabled = go_drain_enabled
            && accepted
                .capabilities
                .iter()
                .any(|c| c == CAPABILITY_GO_LEGACY_SHUTDOWN_V1);
        let mut shutdown_fence = None;
        let mut inspected: Option<String> = None;
        let mut shutdown_requested = legacy_go_retired(&self.config.data_dir);
        let legacy_go_gate = if shutdown_requested {
            self.limits_cache.clear("opencode");
            crate::machine::limits::LegacyOpencodeGate::retired()
        } else if go_suppression_enabled {
            crate::machine::limits::LegacyOpencodeGate::awaiting_status()
        } else {
            crate::machine::limits::LegacyOpencodeGate::disabled()
        };
        let mut pending_go_drain = None;
        let legacy_go_operation = &mut self.legacy_go_operation;
        let legacy_go_uncertain = self.legacy_go_uncertain.as_ref();
        if let Some(operation) = legacy_go_operation.as_mut() {
            operation.current = false;
        }
        let legacy_opencode_account = self.config.opencode.as_ref().map(|cfg| cfg.account.clone());
        let mut legacy_go_account_outbound = legacy_opencode_account
            .clone()
            .or_else(|| shutdown_enabled.then(String::new))
            .filter(|_| {
                go_suppression_enabled
                    && !matches!(legacy_go_uncertain, Some(LegacyGoUncertain::Unknown))
            })
            .map(|account| ControlUp {
                msg: Some(control_up::Msg::GoLegacyAccount(GoLegacyAccount {
                    account,
                    interrupted_account: match legacy_go_uncertain {
                        Some(LegacyGoUncertain::Interrupted { account, .. })
                            if shutdown_enabled =>
                        {
                            account.clone()
                        }
                        _ => String::new(),
                    },
                })),
            });
        #[cfg(feature = "test-seams")]
        let legacy_go_status_watch = self.legacy_go_status_watch.clone();
        #[cfg(test)]
        let mut go_poll_lane = match self.go_poll_test_start.clone() {
            Some(start) => go_poll::NamedGoPollLane::from_start(
                connection_id,
                generation,
                go_poll_enabled,
                start,
            ),
            None => go_poll::NamedGoPollLane::new(
                connection_id,
                generation,
                go_poll_enabled,
                std::sync::Arc::clone(&self.go_poll_starter),
            ),
        };
        #[cfg(not(test))]
        let mut go_poll_lane = go_poll::NamedGoPollLane::new(
            connection_id,
            generation,
            go_poll_enabled,
            std::sync::Arc::clone(&self.go_poll_starter),
        );
        let mut go_poll_take_limits = false;
        let idle_ticker = &mut self.idle_ticker;
        let live_limits = self.live_limits.clone();
        let limits_source = self.limits_source.clone();
        type StoreFuture = Pin<Box<dyn Future<Output = Result<StoreReply, WorkerError>> + Send>>;
        let mut operation: Option<StoreFuture> = None;
        type ExecutionFuture<'a> = Pin<
            Box<
                dyn Future<
                        Output = Result<Option<(NamedGoOutcome, String, u32, bool)>, WorkerError>,
                    > + Send
                    + 'a,
            >,
        >;
        let mut execution_operation: Option<ExecutionFuture<'_>> = None;
        // Сохранённые обычные команды идут раньше новых через общий слот
        // исполнения. Нативную попытку хаб должен явно выдать на этой связи.
        let mut replay: VecDeque<Command> = self
            .store
            .call(|slot| Ok(store_mut(slot)?.stored_commands()?))
            .await?
            .into_iter()
            .filter(|command| {
                !canterlot_proto::go_native_execution::is_native_command(command)
                    && (exec_enabled
                        || matches!(command.kind, Some(command::Kind::StartExecution(_))))
            })
            .collect();
        let mut native_retry_due = false;
        loop {
            self.systemd_watchdog.ping();
            if !legacy_go_gate.allows_legacy("opencode") || legacy_go_uncertain.is_some() {
                polls.retain(|(provider, _)| provider != "opencode");
                legacy_limits_outbound = None;
            }
            if limits_operation.is_none()
                && limits_outbound.is_none()
                && let Some(index) = polls.iter().position(|(provider, _)| {
                    provider != "opencode"
                        || (legacy_go_operation.is_none()
                            && legacy_limits_outbound.is_none()
                            && legacy_opencode_account
                                .as_deref()
                                .is_some_and(|account| !go_poll_lane.has_active_account(account)))
                })
                && let Some((provider, kind)) = polls.remove(index)
            {
                let source = limits_source.clone();
                if provider == "opencode" {
                    if let Some(account) = legacy_opencode_account.clone() {
                        let (stopping, stop) = watch::channel(false);
                        let future = legacy_go_poll(
                            self.config.data_dir.clone(),
                            account.clone(),
                            source,
                            kind,
                            stop,
                        );
                        *legacy_go_operation = Some(LegacyGoOperation {
                            current: true,
                            account,
                            stopping,
                            read: Box::pin(future),
                        });
                    }
                } else {
                    limits_provider = Some(provider.clone());
                    limits_operation = Some(Box::pin(async move {
                        match kind {
                            PollKind::Idle => source.poll_report(&provider, true).await,
                            PollKind::Hub => source.poll_report(&provider, false).await,
                            PollKind::OwnerRefresh => source.poll_refresh(&provider).await,
                        }
                    }));
                }
            }
            if suggest_operation.is_none()
                && suggest_outbound.is_none()
                && let Some(request) = suggest_next.take()
            {
                let workdirs = self.workdirs.clone();
                suggest_operation = Some(Box::pin(async move {
                    WorkdirSuggestions {
                        directories: workdirs.suggest(request.path).await,
                        request_id: request.request_id,
                    }
                }));
            }
            if histories_operation.is_none()
                && histories_outbound.is_none()
                && let Some(request) = histories_next.take()
            {
                let excluded: HashSet<String> = manager.live_native_ids().into_iter().collect();
                let home = std::env::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/"));
                let config_dir = crate::config::claude_config_dir(
                    &home,
                    std::env::var_os("CLAUDE_CONFIG_DIR").as_deref(),
                );
                let enabled = histories_enabled;
                histories_operation = Some(Box::pin(async move {
                    let request_id = request.request_id.clone();
                    tokio::task::spawn_blocking(move || {
                        claude_histories_reply(enabled, request, excluded, config_dir)
                    })
                    .await
                    .unwrap_or(ClaudeHistories {
                        request_id,
                        items: Vec::new(),
                    })
                }));
            }
            if owner_operation.is_none()
                && owner_outbound.is_none()
                && let Some(request) = owner_next.take()
            {
                let owner_config = self.config.clone();
                owner_operation = Some(Box::pin(async move {
                    let request_id = request.request_id.clone();
                    tokio::task::spawn_blocking(move || {
                        let home =
                            std::env::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/"));
                        let env: Vec<(std::ffi::OsString, std::ffi::OsString)> =
                            ["HOME", "CODEX_HOME", "XDG_CONFIG_HOME", "CLAUDE_CONFIG_DIR"]
                                .into_iter()
                                .filter_map(|key| {
                                    std::env::var_os(key).map(|value| (key.into(), value))
                                })
                                .collect();
                        let roots = owner_roots(&owner_config, &home, &env);
                        if request.kind == crate::machine::owner_instructions::KIND_OVERVIEW {
                            let mut view = crate::machine::owner_instructions::overview(&roots);
                            view.request_id = request.request_id.clone();
                            ControlUp {
                                msg: Some(control_up::Msg::OwnerOverview(view)),
                            }
                        } else {
                            let mut file = crate::machine::owner_instructions::read_one(
                                &request.kind,
                                &request.project,
                                &request.name,
                                &roots,
                                &request.request_id,
                            );
                            file.request_id = request.request_id.clone();
                            ControlUp {
                                msg: Some(control_up::Msg::OwnerFile(file)),
                            }
                        }
                    })
                    .await
                    .unwrap_or(ControlUp {
                        msg: Some(control_up::Msg::OwnerFile(
                            crate::machine::owner_instructions::read_one(
                                "invalid",
                                "",
                                "",
                                &crate::machine::owner_instructions::OwnerRoots::new(
                                    std::path::PathBuf::from("/"),
                                    std::path::PathBuf::from("/"),
                                    std::path::PathBuf::from("/"),
                                    std::path::PathBuf::from("/"),
                                ),
                                &request_id,
                            ),
                        )),
                    })
                }));
            }
            if owner_write_operation.is_none()
                && let Some(request) = owner_write_next.pop_front()
            {
                let owner_config = self.config.clone();
                owner_write_operation = Some(Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        let home =
                            std::env::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/"));
                        let env: Vec<(std::ffi::OsString, std::ffi::OsString)> =
                            ["HOME", "CODEX_HOME", "XDG_CONFIG_HOME", "CLAUDE_CONFIG_DIR"]
                                .into_iter()
                                .filter_map(|key| {
                                    std::env::var_os(key).map(|value| (key.into(), value))
                                })
                                .collect();
                        let roots = owner_roots(&owner_config, &home, &env);
                        let outcome = crate::machine::owner_instructions::write_global(
                            &request.kind,
                            &request.content,
                            &request.base_digest,
                            &roots,
                        );
                        ControlUp {
                            msg: Some(control_up::Msg::OwnerWrite(
                                canterlot_proto::worker::v1::OwnerWriteResult {
                                    request_id: request.request_id,
                                    kind: request.kind,
                                    path: outcome.path,
                                    ok: outcome.ok,
                                    digest: outcome.digest,
                                    size: outcome.size,
                                    mtime_ms: outcome.mtime_ms,
                                    code: outcome.code.into(),
                                    current_digest: outcome.current_digest,
                                },
                            )),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| ControlUp {
                        msg: Some(control_up::Msg::OwnerWrite(
                            canterlot_proto::worker::v1::OwnerWriteResult {
                                code: "io".into(),
                                ..Default::default()
                            },
                        )),
                    })
                }));
            }
            if project_operation.is_none()
                && let Some(request) = project_next.pop_front()
            {
                project_operation = Some(Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        use canterlot_proto::worker::v1::{
                            ProjectInstructionsOp, ProjectInstructionsReply,
                        };
                        let op = ProjectInstructionsOp::try_from(request.op)
                            .unwrap_or(ProjectInstructionsOp::Unspecified);
                        let reply = match op {
                            ProjectInstructionsOp::List => {
                                match crate::machine::project_instructions::list(&request.workdir) {
                                    Ok((root, files)) => ProjectInstructionsReply {
                                        request_id: request.request_id,
                                        op: request.op,
                                        root,
                                        files,
                                        ..Default::default()
                                    },
                                    Err(code) => ProjectInstructionsReply {
                                        request_id: request.request_id,
                                        op: request.op,
                                        code: code.into(),
                                        ..Default::default()
                                    },
                                }
                            }
                            ProjectInstructionsOp::Read => {
                                let read = crate::machine::project_instructions::read(
                                    &request.workdir,
                                    &request.file_id,
                                );
                                ProjectInstructionsReply {
                                    request_id: request.request_id,
                                    op: request.op,
                                    file: read.file,
                                    content: read.content,
                                    truncated: read.truncated,
                                    code: read.code.into(),
                                    ..Default::default()
                                }
                            }
                            ProjectInstructionsOp::Write => {
                                let written = crate::machine::project_instructions::write(
                                    &request.workdir,
                                    &request.file_id,
                                    &request.base_digest,
                                    &request.content,
                                );
                                ProjectInstructionsReply {
                                    request_id: request.request_id,
                                    op: request.op,
                                    file: written.file,
                                    code: written.code.into(),
                                    current_digest: written.current_digest,
                                    ..Default::default()
                                }
                            }
                            ProjectInstructionsOp::Unspecified => ProjectInstructionsReply {
                                request_id: request.request_id,
                                op: request.op,
                                code: "invalid".into(),
                                ..Default::default()
                            },
                        };
                        ControlUp {
                            msg: Some(control_up::Msg::ProjectInstructions(reply)),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| ControlUp {
                        msg: Some(control_up::Msg::ProjectInstructions(
                            canterlot_proto::worker::v1::ProjectInstructionsReply {
                                code: "io".into(),
                                ..Default::default()
                            },
                        )),
                    })
                }));
            }
            if mcp_operation.is_none()
                && mcp_outbound.is_none()
                && let Some(request) = mcp_next.take()
            {
                let mcp_config = self.config.clone();
                mcp_operation = Some(Box::pin(async move {
                    let request_id = request.request_id.clone();
                    let inside_id = request_id.clone();
                    tokio::task::spawn_blocking(move || {
                        let home =
                            std::env::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/"));
                        let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = [
                            "HOME",
                            "CODEX_HOME",
                            "XDG_CONFIG_HOME",
                            "CLAUDE_CONFIG_DIR",
                            "PI_CODING_AGENT_DIR",
                        ]
                        .into_iter()
                        .filter_map(|key| std::env::var_os(key).map(|value| (key.into(), value)))
                        .collect();
                        let roots = crate::machine::mcp_servers::McpRoots::from_env(
                            &mcp_config,
                            &home,
                            &env,
                        );
                        let mut view = crate::machine::mcp_servers::overview(&mcp_config, &roots);
                        view.request_id = inside_id;
                        ControlUp {
                            msg: Some(control_up::Msg::McpServers(view)),
                        }
                    })
                    .await
                    .unwrap_or(ControlUp {
                        msg: Some(control_up::Msg::McpServers(McpServersOverview {
                            request_id,
                            clis: Vec::new(),
                            delegate_defaults: Vec::new(),
                        })),
                    })
                }));
            }
            if mcp_config_operation.is_none()
                && mcp_config_outbound.is_none()
                && let Some(request) = mcp_config_queue.pop_front()
            {
                let mcp_config = self.config.clone();
                mcp_config_operation = Some(Box::pin(async move {
                    let fallback_id = request.request_id.clone();
                    let fallback_harness = request.harness.clone();
                    tokio::task::spawn_blocking(move || {
                        let home =
                            std::env::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/"));
                        let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = [
                            "HOME",
                            "CODEX_HOME",
                            "XDG_CONFIG_HOME",
                            "CLAUDE_CONFIG_DIR",
                            "PI_CODING_AGENT_DIR",
                        ]
                        .into_iter()
                        .filter_map(|key| std::env::var_os(key).map(|value| (key.into(), value)))
                        .collect();
                        let roots = crate::machine::mcp_servers::McpRoots::from_env(
                            &mcp_config,
                            &home,
                            &env,
                        );
                        ControlUp {
                            msg: Some(control_up::Msg::McpConfigResult(
                                crate::machine::mcp_config::apply(&roots, &mcp_config, &request),
                            )),
                        }
                    })
                    .await
                    .unwrap_or(ControlUp {
                        msg: Some(control_up::Msg::McpConfigResult(McpConfigResult {
                            request_id: fallback_id,
                            harness: fallback_harness,
                            code: "not_applied".into(),
                            detail: String::new(),
                        })),
                    })
                }));
            }
            if probe_operation.is_none()
                && let Some(request) = probe_queue.start_next()
            {
                let roots = self.config.execution.allowed_workdir_roots.clone();
                let permits = probe_permits.clone();
                probe_operation = Some(Box::pin(async move {
                    let request_id = request.request_id.clone();
                    let outcome = crate::machine::probe::run(
                        request.path,
                        roots,
                        request.read_head_bytes,
                        permits,
                    )
                    .await;
                    crate::machine::probe::reply(request_id, outcome)
                }));
            }
            if precheck_operation.is_none()
                && precheck_outbound.is_empty()
                && let Some(request) = precheck_next.take()
            {
                let roots = self.config.execution.allowed_workdir_roots.clone();
                precheck_operation = Some(Box::pin(crate::machine::precheck::run(request, roots)));
            }
            if !report_created && acknowledged >= replay_end {
                report_created = true;
                // Отчёт о задачах идёт после доигрывания журнала и применяется хабом только вперёд.
                if jobs_enabled && let Some(jobs) = manager.jobs() {
                    let report = jobs.report().await;
                    let message = ControlUp {
                        msg: Some(control_up::Msg::JobsReport(report)),
                    };
                    if message.encoded_len() > MAX_MESSAGE_BYTES {
                        return Err(WorkerError::Protocol);
                    }
                    jobs_outbound = Some(message);
                }
                if exec_enabled {
                    let report = ControlUp {
                        msg: Some(control_up::Msg::ReconcileReport(ReconcileReport {
                            executions: manager
                                .observations()
                                .into_iter()
                                .map(|mut observation| {
                                    if !pilot
                                        && !hello
                                            .cursors
                                            .iter()
                                            .any(|c| c.journal_id == observation.sj_journal_id)
                                    {
                                        observation.sj_journal_id.clear();
                                    }
                                    observation
                                })
                                .collect(),
                        })),
                    };
                    if report.encoded_len() > MAX_MESSAGE_BYTES {
                        return Err(WorkerError::Protocol);
                    }
                    report_outbound = Some(report);
                } else {
                    manager.on_hub_session(data::session_committed(
                        &hello,
                        &accepted,
                        self.manager.as_ref().unwrap(),
                    )?);
                    activate_data.send_replace(true);
                    reconciled = true;
                    if *data_attached.borrow() {
                        *live_since = Some(Instant::now());
                        transition(&session_state, SessionState::Live);
                    }
                }
            }
            // Здесь видны и вынутая на запись команда, и последующая
            // передача исполнению. Пустая очередь сама по себе их не исключает.
            #[cfg(feature = "test-seams")]
            audit.advance(
                reconciled
                    && operation.is_none()
                    && execution_operation.is_none()
                    && replay.is_empty()
                    && commands.is_empty()
                    && !native_retry_due,
            );
            if operation.is_none() {
                if let Some(up_to) = store_ack.take() {
                    operation = Some(Box::pin(self.store.call(move |slot| {
                        store_mut(slot)?
                            .on_cj_ack(up_to)
                            .map_err(|error| match error {
                                StoreError::CjAckBeyondEnd => WorkerError::Protocol,
                                error => WorkerError::Store(error),
                            })?;
                        Ok(StoreReply::Ack(up_to))
                    })));
                } else if dirty && ready_batch.is_none() && pending_batches.len() < 8 {
                    let from = next_seq;
                    operation = Some(Box::pin(self.store.call(move |slot| {
                        let store = store_mut(slot)?;
                        let head = store.cj_records_from(from, 0)?.into_iter().next();
                        let head = head.as_ref().and_then(|r| r.body.as_ref());
                        let withheld = (!pilot && head.is_some_and(crate::store::requires_pilot))
                            || (!jobs_enabled && head.is_some_and(crate::store::requires_jobs))
                            || (!runners_enabled
                                && head.is_some_and(crate::store::requires_runners));
                        Ok(StoreReply::Batch(
                            from,
                            batch_for_session(store, from, pilot, jobs_enabled, runners_enabled)?
                                .map(Box::new),
                            withheld,
                        ))
                    })));
                    dirty = false;
                } else if native_retry_due
                    && execution_operation.is_none()
                    && replay.is_empty()
                    && commands.is_empty()
                {
                    native_retry_due = false;
                    let dispatch = native_hub_link.dispatch.clone();
                    operation = Some(Box::pin(self.store.call(move |slot| {
                        let store = store_mut(slot)?;
                        let commands = if let Some(dispatch) = dispatch {
                            dispatch.prune(store);
                            store
                                .stored_commands()?
                                .into_iter()
                                .filter(|command| dispatch.permits(command))
                                .collect()
                        } else {
                            Vec::new()
                        };
                        Ok(StoreReply::NativeReplay(commands))
                    })));
                } else if execution_operation.is_none()
                    && named_go_outcomes.len() < 32
                    && native_go_outcomes.len() < 32
                    && let Some((command, replayed)) = replay
                        .pop_front()
                        .map(|command| (command, true))
                        .or_else(|| commands.pop_front().map(|command| (command, false)))
                {
                    let native_dispatch = native_hub_link.dispatch.clone();
                    operation = Some(Box::pin(self.store.call(move |slot| {
                        let store = store_mut(slot)?;
                        let accept =
                            if matches!(command.kind, Some(command::Kind::GoNativeInput(_))) {
                                Accept::NativeRetryBlocked {
                                    reason: "unsupported_command",
                                }
                            } else if canterlot_proto::go_native_execution::is_native_command(
                                &command,
                            ) {
                                if replayed {
                                    Accept::Duplicate
                                } else {
                                    match native_dispatch {
                                        Some(dispatch) => dispatch.admit(store, &command, pilot)?,
                                        None => store.accept_native_command(&command, false)?,
                                    }
                                }
                            } else if crate::go_execution::named_kind(&command).is_some() {
                                match named_go_authorization {
                                    Some(authorization) if named_go_enabled => store
                                        .accept_named_command_authorized(&command, authorization)?,
                                    _ => store.accept_command_with_pilot(&command, pilot)?,
                                }
                            } else {
                                store.accept_command_with_pilot(&command, pilot)?
                            };
                        Ok(StoreReply::Command(Box::new(command), accept, replayed))
                    })));
                }
            }
            let heartbeat_deadline = pending_heartbeat
                .as_ref()
                .map_or(heartbeat_at, |p| p.deadline.unwrap());
            let batch_deadline = pending_batches.front().and_then(|p| p.deadline);
            prune_catalog_outbound(&mut catalog_outbound, &|binding| {
                manager.session_catalog_binding_current(binding)
            });
            let running_legacy_account = legacy_go_operation.as_ref().map(|op| op.account.clone());
            let machine_draining = pending_go_drain
                .as_ref()
                .is_some_and(|request: &GoLegacyDrain| request.machine_shutdown);
            let legacy_blocks_account = |account: &str| {
                legacy_go_uncertain.is_some_and(|uncertain| uncertain.concerns(account))
                    || running_legacy_account.as_deref() == Some(account)
            };
            let go_drain_ready = pending_go_drain.as_ref().is_some_and(|request| {
                if request.machine_shutdown {
                    running_legacy_account.is_none()
                        && shutdown_fence.as_deref().is_some_and(|fence| {
                            LegacyGoUncertain::intact(
                                &self.config.data_dir,
                                legacy_go_uncertain,
                                fence,
                            )
                        })
                } else {
                    !legacy_blocks_account(&request.account)
                }
            });
            let can_send = heartbeat_outbound.is_some()
                || go_drain_ready
                || legacy_go_account_outbound.is_some()
                || machine_dirty
                || limits_outbound.is_some()
                || legacy_limits_outbound.is_some()
                || go_poll_lane.has_ready()
                || suggest_outbound.is_some()
                || histories_outbound.is_some()
                || owner_outbound.is_some()
                || !owner_write_outbound.is_empty()
                || !project_outbound.is_empty()
                || mcp_outbound.is_some()
                || !opencode_outbound.is_empty()
                || !login_outbound.is_empty()
                || mcp_config_outbound.is_some()
                || !probe_outbound.is_empty()
                || !precheck_outbound.is_empty()
                || !catalog_outbound.is_empty()
                || lease_outbound.is_some()
                || jobs_outbound.is_some()
                || !chunk_outbound.is_empty()
                || runners_outbound.is_some()
                || watch_outbound.is_some()
                || report_outbound.is_some()
                || !named_go_outcomes.is_empty()
                || !native_go_outcomes.is_empty()
                || range_outbound.is_some()
                || (ready_batch.is_some() && pending_batches.len() < 8);
            #[cfg(test)]
            let wait_gate = if machine_dirty {
                machine_send_gate.clone()
            } else {
                None
            };
            #[cfg(feature = "test-seams")]
            let audit_busy = audit.busy();
            #[cfg(not(feature = "test-seams"))]
            let audit_busy = false;
            tokio::select! {
                () = async {
                    #[cfg(feature = "test-seams")]
                    audit.progress().await;
                }, if audit_busy => {}
                () = cj_grown.notified() => {
                    dirty = true;
                }
                changed = catalog_updates.changed(), if pilot => {
                    changed.map_err(|_| WorkerError::Transport)?;
                    let _ = catalog_updates.borrow_and_update();
                    machine_dirty = true;
                }
                message = inbound.message(), if commands.len() < 32 => {
                    let message = message.map_err(status_error)?.ok_or(WorkerError::Transport)?;
                    match message.msg {
                        Some(control_down::Msg::GoNativeInputReconcileRequest(_request)) => {
                            #[cfg(feature = "test-seams")]
                            audit.submit(_request);
                            #[cfg(all(test, feature = "test-seams"))]
                            audit.received(commands.len(), operation.is_some(), execution_operation.is_some());
                        }
                        Some(control_down::Msg::GoNativeInputProbe(probe)) => {
                            if let Some(reply_to) = &readiness_tx {
                                #[cfg(feature = "fault-injection")]
                                self.probe.native_probe_received(&probe.request_id, &tx).await;
                                #[cfg(feature = "test-seams")]
                                audit.probe(probe, reply_to);
                                #[cfg(not(feature = "test-seams"))]
                                native_hub_link.try_probe(probe, reply_to);
                            }
                        }
                        Some(control_down::Msg::GoNativeInputDelivery(delivery)) => {
                            if native_probe_enabled {
                                native_hub_link.try_input_delivery(delivery, pilot);
                            }
                        }
                        // Корректная просьба старого формата не по адресу этой машины
                        // отбрасывается без вызова источника и без разрыва связи.
                        Some(control_down::Msg::PollLimits(request)) => {
                            if !pilot { return Err(WorkerError::Protocol); }
                            if (matches!(request.provider.as_str(), "opencode" | "codex" | "claude" | "pi")
                                || request.provider == crate::machine::limits::KIMI_PROVIDER)
                                && legacy_address_matches(&self.config, &request.provider, &request.account).is_some()
                            {
                                if legacy_go_gate.allows_legacy(&request.provider) {
                                    let kind = if request.owner_refresh { PollKind::OwnerRefresh } else { PollKind::Hub };
                                    queue_limits_poll(&mut polls, request.provider, kind);
                                }
                            } else {
                                tracing::debug!(kind = "limits_poll_ignored", reason = "address", provider = %request.provider, "legacy limits poll for another address ignored");
                            }
                        }
                        Some(control_down::Msg::GoUsagePoll(request)) => {
                            let blocked = if shutdown_requested {
                                !inspected.as_deref().is_some_and(|fence|
                                    LegacyGoUncertain::intact(&self.config.data_dir, legacy_go_uncertain, fence))
                            } else {
                                legacy_blocks_account(&request.account)
                            };
                            if blocked {
                                go_poll_lane.reject_legacy_conflict(request);
                            } else {
                                go_poll_lane.submit(request);
                            }
                        }
                        Some(control_down::Msg::GoLegacyDrain(request)) if go_drain_enabled => {
                            if valid_go_legacy_drain(&request)
                                && request.connection_id == hello.connection_id
                                && (if request.machine_shutdown {
                                    shutdown_enabled && legacy_opencode_account.as_deref().unwrap_or_default() == request.account
                                } else {
                                    !shutdown_requested && legacy_opencode_account.as_deref() == Some(request.account.as_str())
                                })
                            {
                                legacy_go_gate.apply_status(true, true);
                                self.limits_cache.clear("opencode");
                                if request.machine_shutdown {
                                    shutdown_requested = true;
                                    inspected = None;
                                    let dir = self.config.data_dir.clone();
                                    let expected = legacy_go_uncertain.cloned();
                                    shutdown_fence = tokio::task::spawn_blocking(move || LegacyGoUncertain::fence(&dir,expected.as_ref()))
                                        .await.ok().and_then(Result::ok);
                                    if shutdown_fence.is_none() {
                                        tracing::error!(kind="legacy_shutdown_failed", "cannot persist legacy polling shutdown");
                                    }
                                }
                                pending_go_drain = Some(request);
                                #[cfg(feature = "test-seams")]
                                if let Some(watch) = &legacy_go_status_watch {
                                    watch.send_replace(Some(true));
                                }
                            }
                        }
                        Some(control_down::Msg::GoLegacySuppression(status)) => {
                            if go_suppression_enabled {
                                let valid = canterlot_proto::limits::valid_go_legacy_suppression(&status)
                                    && legacy_opencode_account.as_deref()
                                        == Some(status.account.as_str());
                                legacy_go_gate.apply_status(valid, valid && status.suppressed);
                                if valid && status.suppressed {
                                    // Окончательное подавление новой версии: прежняя
                                    // запись вместе с окнами, резервом и временем больше
                                    // не действует на этом соединении.
                                    self.limits_cache.clear("opencode");
                                }
                                #[cfg(feature = "test-seams")]
                                if let Some(watch) = &legacy_go_status_watch {
                                    watch.send_replace(if valid { Some(status.suppressed) } else { None });
                                }
                                if !valid {
                                    tracing::debug!(kind = "go_legacy_suppression_invalid", "invalid legacy Go suppression status ignored");
                                }
                            }
                        }
                        Some(control_down::Msg::LimitsSnapshot(snapshot)) => {
                            if !pilot { return Err(WorkerError::Protocol); }
                            if !legacy_snapshot_matches(&self.config, &snapshot) {
                                tracing::debug!(kind = "limits_snapshot_ignored", reason = "address", provider = %snapshot.provider, "legacy limits snapshot for another address ignored");
                            } else if !legacy_go_gate.allows_legacy(&snapshot.provider) {
                                tracing::debug!(kind = "limits_snapshot_ignored", reason = "suppressed", provider = %snapshot.provider, "legacy limits snapshot held by local gate ignored");
                            } else {
                                self.limits_cache.update(snapshot);
                            }
                        }
                        Some(control_down::Msg::SuggestWorkdirs(request)) if suggest_enabled => {suggest_next = Some(request);}
                        Some(control_down::Msg::ListClaudeHistories(request)) if histories_enabled => {histories_next = Some(request);}
                        Some(control_down::Msg::ReadOwner(request)) if owner_enabled => {owner_next = Some(request);}
                        Some(control_down::Msg::WriteOwner(request)) if write_enabled => {
                            let request_id = request.request_id.clone();
                            let kind = request.kind.clone();
                            if !push_bounded(&mut owner_write_next, request, MAX_PENDING_INSTRUCTIONS) {
                                owner_write_outbound.push_back(ControlUp { msg: Some(control_up::Msg::OwnerWrite(
                                    canterlot_proto::worker::v1::OwnerWriteResult { request_id, kind, code: "busy".into(), ..Default::default() },
                                )) });
                            }
                        }
                        Some(control_down::Msg::ProjectInstructions(request)) if write_enabled => {
                            let request_id = request.request_id.clone();
                            let op = request.op;
                            if !push_bounded(&mut project_next, request, MAX_PENDING_INSTRUCTIONS) {
                                project_outbound.push_back(ControlUp { msg: Some(control_up::Msg::ProjectInstructions(
                                    canterlot_proto::worker::v1::ProjectInstructionsReply { request_id, op, code: "busy".into(), ..Default::default() },
                                )) });
                            }
                        }
                        Some(control_down::Msg::RequestMcpServers(request)) if mcp_enabled => {mcp_next = Some(request);}
                        Some(control_down::Msg::OpencodeCatalogSetting(setting)) if opencode_catalog_enabled => {
                            self.catalogs.set_opencode_filter(
                                &self.config,
                                setting.filter.map(catalog::filter_from_message),
                            );
                        }
                        Some(control_down::Msg::RequestOpencodeCatalog(request)) if opencode_catalog_enabled && opencode_outbound.len() < MAX_PENDING_INSTRUCTIONS => {
                            opencode_outbound.push_back(ControlUp { msg: Some(control_up::Msg::OpencodeCatalog(
                                self.catalogs.opencode_overview(&self.config, &request),
                            )) });
                        }
                        Some(control_down::Msg::RequestOpencodeLogin(request)) if opencode_login_enabled => {
                            match self.config.opencode.clone() {
                                Some(opencode) => {
                                    let started = login.request(
                                        &request.request_id,
                                        opencode,
                                        self.config.data_dir.clone(),
                                    );
                                    // Повторный старт того же запроса отдаёт идущую попытку
                                    // с её последним состоянием.
                                    if let crate::adapter::opencode::login::Started::Running(Some(state)) = started {
                                        login_outbound.push_back(opencode_login_message(&request.request_id, &state));
                                    }
                                }
                                None => login_outbound.push_back(opencode_login_message(
                                    &request.request_id,
                                    &crate::adapter::opencode::login::LoginState {
                                        state: "failed",
                                        url: String::new(),
                                        user_code: String::new(),
                                        expires_at_ms: 0,
                                        account_label: String::new(),
                                        reason: "server_error",
                                    },
                                )),
                            }
                        }
                        Some(control_down::Msg::CancelOpencodeLogin(request)) if opencode_login_enabled => {
                            // Отменить можно только идущую попытку с тем же запросом; её
                            // исход задача сообщит сама.
                            if !login.cancel(&request.request_id) {
                                login_outbound.push_back(opencode_login_message(
                                    &request.request_id,
                                    &crate::adapter::opencode::login::LoginState {
                                        state: "cancelled",
                                        url: String::new(),
                                        user_code: String::new(),
                                        expires_at_ms: 0,
                                        account_label: String::new(),
                                        reason: "cancelled",
                                    },
                                ));
                            }
                        }
                        Some(control_down::Msg::McpConfig(request)) if mcp_config_enabled => {
                            if mcp_config_queue.len() < 8 {
                                mcp_config_queue.push_back(request);
                            } else {
                                mcp_config_outbound = Some(ControlUp {
                                    msg: Some(control_up::Msg::McpConfigResult(McpConfigResult {
                                        request_id: request.request_id,
                                        harness: request.harness,
                                        code: "busy".into(),
                                        detail: String::new(),
                                    })),
                                });
                            }
                        }
                        Some(control_down::Msg::ProbePath(request)) if probe_enabled => {
                            if let Err(request) = probe_queue.submit(request) {
                                let request_id = request.request_id;
                                probe_outbound.push_back(ControlUp{msg:Some(control_up::Msg::PathProbe(
                                    crate::machine::probe::reply(request_id, crate::machine::probe::Outcome::Error("busy")),
                                ))});
                            }
                        }
                        Some(control_down::Msg::SchedulePrecheck(request)) if precheck_enabled => {
                            if precheck_next.is_some()
                                || precheck_operation.is_some()
                                || !precheck_outbound.is_empty()
                            {
                                // Слот ответа зарезервирован: новая просьба получает
                                // `busy` в очередь (ограниченную), готовый ответ не затирается.
                                queue_precheck_busy(&mut precheck_outbound, request.attempt_id);
                            } else {
                                precheck_next = Some(request);
                            }
                        }
                        Some(control_down::Msg::Command(command)) => {
                            #[cfg(feature = "test-seams")]
                            audit.command();
                            commands.push_back(command);
                        }
                        Some(control_down::Msg::RunnersAssigned(list)) if runners_bridge.is_some() => {
                            runners_bridge.as_ref().unwrap().on_assigned(list);
                        }
                        Some(control_down::Msg::RunnerToken(token)) if runners_bridge.is_some() => {
                            runners_bridge.as_ref().unwrap().on_token(token);
                        }
                        Some(control_down::Msg::OwnerJobAccepted(accepted)) if runners_bridge.is_some() => {
                            runners_bridge.as_ref().unwrap().on_owner_accepted(accepted);
                        }
                        Some(control_down::Msg::OwnerJobRefused(refused)) if runners_bridge.is_some() => {
                            runners_bridge.as_ref().unwrap().on_owner_refused(refused);
                        }
                        Some(control_down::Msg::RunnerTokenRefused(refused)) if runners_bridge.is_some() => {
                            runners_bridge.as_ref().unwrap().on_refused(refused);
                        }
                        Some(control_down::Msg::SecretDeliver(request)) if secret_enabled => {
                            // Запись файла коротка и не держит пульс: значение живёт
                            // только в этом сообщении и в файле.
                            let config = self.config.secrets.clone();
                            let live: std::collections::HashSet<Uuid> = self
                                .manager
                                .as_ref()
                                .and_then(|manager| {
                                    manager
                                        .shared()
                                        .infos
                                        .lock()
                                        .ok()
                                        .map(|infos| crate::secret::live_conversations(&infos))
                                })
                                .unwrap_or_default()
                                .into_iter()
                                .collect();
                            let body = match crate::secret::deliver(&config, &request, &live) {
                                Ok(written) => {
                                    canterlot_proto::worker::v1::record_body::Body::SecretDelivered(
                                        crate::secret::delivered_fact(&request, &written),
                                    )
                                }
                                Err(failure) => {
                                    tracing::warn!(
                                        kind = "secret_file_failed",
                                        reason = failure.code(),
                                        "secret file was not written"
                                    );
                                    canterlot_proto::worker::v1::record_body::Body::SecretFailed(
                                        crate::secret::failed_fact(&request, failure),
                                    )
                                }
                            };
                            self.store.call(move |slot| {
                                store_mut(slot)?.append_cj_fact(body)?;
                                Ok(())
                            })
                            .await?;
                            dirty = true;
                        }
                        Some(control_down::Msg::CjAck(ack)) => {
                            if ack.journal_id != journal_id { return Err(WorkerError::Protocol); }
                            store_ack = Some(store_ack.unwrap_or(0).max(ack.up_to_seq));
                            next_seq = next_seq.max(ack.up_to_seq.saturating_add(1));
                            while pending_batches.front().is_some_and(|p| ack.up_to_seq >= p.seq) { pending_batches.pop_front(); }
                            if ack.up_to_seq > received_ack {
                                received_ack = ack.up_to_seq;
                                for pending in &mut pending_batches { pending.deadline = None; pending.retried = false; }
                                if let Some(head) = pending_batches.front_mut() { head.reset(self.config.timers.range_ack); }
                                range_outbound = None;
                            }
                            if ready_batch.as_ref().is_some_and(|(m, _)| batch_first(m) < next_seq) {
                                ready_batch = None;
                            }
                            dirty = true;
                            tracing::debug!(up_to_seq = ack.up_to_seq, "journal acknowledged");
                        }
                        Some(control_down::Msg::HeartbeatAck(ack)) => {
                            if pending_heartbeat.as_ref().is_some_and(|p| ack.seq == p.seq) {
                                #[cfg(feature = "fault-injection")]
                                self.probe.ack(ack.seq);
                                pending_heartbeat = None;
                                heartbeat_outbound = None;
                                // Повтор ждёт следующего подтверждённого пульса, чтобы
                                // занятый профиль не задерживал остановку и другие команды.
                                native_retry_due |= native_go_enabled;
                                tracing::debug!(seq = ack.seq, "heartbeat acknowledged");
                            }
                        }
                        // Каталог исполнения: только на согласованном соединении
                        // после сверки, в точной форме и через актор живого
                        // исполнения. Срок отсчитывается от приёма запроса.
                        Some(control_down::Msg::RequestSessionCatalog(request)) => {
                            let catalog_enabled = match request.harness.as_str() {
                                "codex" => session_catalog_enabled,
                                "pi" => session_catalog_pi_enabled,
                                "opencode" => session_catalog_opencode_enabled,
                                _ => false,
                            };
                            if !catalog_enabled || !reconciled {
                                // Старый хаб или ещё не сверенное соединение:
                                // возможность не согласована, молча мимо.
                            } else if !valid_session_catalog_request(&request) {
                                tracing::debug!(
                                    kind = "session_catalog_dropped",
                                    "malformed session catalog request dropped"
                                );
                            } else if catalog_operations.len() + catalog_outbound.len()
                                >= MAX_SESSION_CATALOGS_PER_MACHINE
                            {
                                // Предел машины покрывает и ожидания, и готовые,
                                // ещё не отправленные ответы: лишнее получает
                                // отказ, не занимая успешный слот.
                                let deadline =
                                    crate::exec::session_catalog_deadline(SESSION_CATALOG_WAIT);
                                push_catalog_outbound(
                                    &mut catalog_outbound,
                                    None,
                                    deadline,
                                    crate::adapter::session_catalog_refusal(
                                        request,
                                        SessionCatalogStatus::Busy,
                                    ),
                                );
                            } else {
                                let deadline =
                                    crate::exec::session_catalog_deadline(SESSION_CATALOG_WAIT);
                                // Привязка снимается синхронно здесь, до любого
                                // ленивого будущего: замена соединения после
                                // приёма не должна достать запрос новому.
                                if let Some(binding) = manager.session_catalog_binding(&request) {
                                    let future = {
                                        let request = request.clone();
                                        async move {
                                            let reply = manager
                                                .request_session_catalog(
                                                    request, binding, deadline,
                                                )
                                                .await;
                                            (binding, deadline, reply)
                                        }
                                    };
                                    if !push_session_catalog(
                                        &mut catalog_operations,
                                        Box::pin(future),
                                    ) {
                                        tracing::debug!(
                                            kind = "session_catalog_dropped",
                                            "session catalog operation limit reached"
                                        );
                                    }
                                } else if Instant::now() < deadline {
                                    push_catalog_outbound(
                                        &mut catalog_outbound,
                                        None,
                                        deadline,
                                        crate::adapter::session_catalog_refusal(
                                            request,
                                            SessionCatalogStatus::Unavailable,
                                        ),
                                    );
                                }
                            }
                        }
                        _ => return Err(WorkerError::Protocol),
                    }
                }
                result = async { operation.as_mut().unwrap().await }, if operation.is_some() => {
                    operation = None;
                    match result? {
                        StoreReply::Command(command, accept, replayed) => {
                            dirty |= matches!(accept, Accept::Stored { .. } | Accept::Redelivered { .. } | Accept::Rejected { .. });
                            let native = canterlot_proto::go_native_execution::is_native_command(&command);
                            if native && native_go_enabled && !replayed
                                && let Some(message) = native_go_outcome_message(
                                    &accept, &command, &accepted.restore_generation, connection_id,
                                )
                            {
                                native_go_outcomes.push_back(message);
                            }
                            if native {
                                if let Some(dispatch) = native_hub_link.dispatch.clone()
                                    && (replayed || matches!(accept, Accept::Stored { .. } | Accept::Redelivered { .. } | Accept::Duplicate))
                                    && dispatch.permits(&command)
                                {
                                    #[cfg(test)]
                                    let gate = self.command_gate.clone();
                                    execution_operation = Some(Box::pin(async move {
                                        #[cfg(test)]
                                        if let Some(gate) = gate {
                                            gate.notified().await;
                                        }
                                        manager.route_durable_native(*command, dispatch).await
                                            .map_err(|_| WorkerError::Execution)?;
                                        Ok(None)
                                    }));
                                }
                                continue;
                            }
                            // Без exec_v1 сохраняется протокол воркеров 1.2a.
                            if exec_enabled || matches!(command.kind, Some(command::Kind::StartExecution(_))) {
                                // Только для тестов: пауза перед передачей команды
                                // исполнению; цикл сеанса при этом продолжает работу.
                                #[cfg(test)]
                                let gate = self.command_gate.clone();
                                let command_id = command.command_id.clone();
                                let dispatch_attempt = command.dispatch_attempt;
                                let named_managed = crate::go_execution::named_kind(&command).is_some();
                                execution_operation = Some(Box::pin(async move {
                                    #[cfg(test)]
                                    if let Some(gate) = gate {
                                        gate.notified().await;
                                    }
                                    let outcome = manager
                                        .handle_with_outcome(*command, accept)
                                        .await
                                        .map_err(|_| WorkerError::Execution)?;
                                    Ok(Some((outcome, command_id, dispatch_attempt, named_managed)))
                                }));
                            }
                        },
                        StoreReply::NativeReplay(commands) => replay.extend(commands),
                        StoreReply::Ack(up_to) => {
                            acknowledged = acknowledged.max(up_to);
                            self.manager.as_ref().unwrap().on_cj_ack(up_to);
                        },
                        StoreReply::Batch(from, result,withheld) => {
                            if withheld {diagnostics.withheld(Uuid::parse_str(&journal_id).map_err(|_|WorkerError::Protocol)?);}
                            if from == next_seq { ready_batch = result.map(|batch| *batch); }
                            else { dirty = true; }
                        }
                    }
                }
                result = async { execution_operation.as_mut().unwrap().await }, if execution_operation.is_some() => {
                    execution_operation = None;
                    if let Some((outcome, command_id, dispatch_attempt, named_managed)) = result?
                        && named_go_enabled
                        && named_managed
                    {
                        if let Some(message) = named_go_outcome_message(
                            outcome,
                            command_id,
                            dispatch_attempt,
                            &accepted.restore_generation,
                            connection_id,
                        ) {
                            named_go_outcomes.push_back(message);
                        } else if !matches!(outcome, NamedGoOutcome::NotNamed) {
                            tracing::debug!(
                                kind = "named_go_outcome_dropped_invalid",
                                "named go outcome rejected before enqueue"
                            );
                        }
                    }
                    dirty = true;
                }
                progress = go_poll_lane.wait_progress(), if go_poll_lane.needs_poll() => {
                    let _ = progress;
                }
                permit = async {
                    #[cfg(test)]
                    if let Some(gate) = wait_gate.as_ref() {
                        gate.wait().await;
                    }
                    tx.reserve().await
                }, if can_send => {
                    let permit = permit.map_err(|_| WorkerError::Transport)?;
                    let mut machine_lane = false;
                    let selected: Option<ControlUp>;
                    if let Some(message) = heartbeat_outbound.take() {selected=Some(message);}
                    else if let Some(message)=legacy_go_account_outbound.take() {selected=Some(message);}
                    else if go_drain_ready {
                        if machine_draining {
                            inspected = shutdown_fence.clone().filter(|fence|
                                pending_go_drain.as_ref().is_some_and(|request| request.inspected_fence == *fence));
                        }
                        selected=Some(ControlUp {
                        msg: Some(control_up::Msg::GoLegacySuppressionAck(GoLegacySuppressionAck {
                            worker_fence: if machine_draining { shutdown_fence.take().unwrap_or_default() } else { String::new() },
                            request: pending_go_drain.take(),
                        })),
                    });}
                    else if let Some(message)=named_go_outcomes.pop_front() {selected=Some(message);}
                    else if let Some(message)=native_go_outcomes.pop_front() {selected=Some(message);}
                    else if machine_dirty { machine_dirty = false; machine_lane=true; selected=None; }
                    else if let Some(message)=go_poll::take_named_or_legacy(&mut go_poll_lane, &mut limits_outbound, &mut go_poll_take_limits).or_else(|| legacy_limits_outbound.take()) {selected=Some(message);}
                    else if let Some(message)=suggest_outbound.take() {selected=Some(message);}
                    else if let Some(message)=histories_outbound.take() {selected=Some(message);}
                    else if let Some(message)=owner_outbound.take() {selected=Some(message);}
                    else if let Some(message)=owner_write_outbound.pop_front() {selected=Some(message);}
                    else if let Some(message)=project_outbound.pop_front() {selected=Some(message);}
                    else if let Some(message)=mcp_outbound.take() {selected=Some(message);}
                    else if let Some(message)=opencode_outbound.pop_front() {selected=Some(message);}
                    else if let Some(message)=login_outbound.pop_front() {selected=Some(message);}
                    else if let Some(message)=mcp_config_outbound.take() {selected=Some(message);}
                    else if let Some(message)=probe_outbound.pop_front() {selected=Some(message);}
                    else if let Some(message)=precheck_outbound.pop_front() {selected=Some(message);}
                    else if let Some(message)=pop_catalog_outbound(&mut catalog_outbound, &|binding| manager.session_catalog_binding_current(binding)) {selected=Some(message);}
                    else if let Some(message)=lease_outbound.take() {selected=Some(message);}
                    else if let Some(message)=jobs_outbound.take() {selected=Some(message);}
                    else if let Some(message)=chunk_outbound.pop_front() {selected=Some(message);}
                    else if let Some(message)=runners_outbound.take() {selected=Some(message);}
                    else if let Some(message)=watch_outbound.take() {selected=Some(message);}
                    else if let Some(message) = report_outbound.take() {
                        manager.on_hub_session(data::session_committed(&hello, &accepted,self.manager.as_ref().unwrap())?);
                        activate_data.send_replace(true);
                        reconciled = true;
                        if *data_attached.borrow() {
                            *live_since = Some(Instant::now());
                            transition(&session_state, SessionState::Live);
                        }
                        selected=Some(message)
                    }
                    else if let Some(message) = range_outbound.take() { selected=Some(message) }
                    else {
                        // Живой кадр каталога мог истечь, пока ждали permit:
                        // тогда отправлять нечего, цикл продолжается.
                        let Some((message, last)) = ready_batch.take() else { continue; };
                        let mut pending = Pending::new(message.clone(), last, self.config.timers.range_ack);
                        if !pending_batches.is_empty() { pending.deadline = None; }
                        pending_batches.push_back(pending);
                        next_seq = last + 1;
                        dirty = true;
                        selected=Some(message)
                    };
                    if machine_lane {
                        self.catalogs.send_machine_report(
                            &accepted.capabilities,
                            native_epoch,
                            &mut catalog_updates,
                            |message| permit.send(message),
                        )?;
                        continue;
                    }
                    let mut message = selected.expect("selected outbound message");
                    if message.encoded_len() > MAX_MESSAGE_BYTES { return Err(WorkerError::Protocol); }
                    if let Some(control_up::Msg::Heartbeat(heartbeat))=&mut message.msg {heartbeat.machine_time_ms=crate::machine::now_ms();}
                    permit.send(message);
                }
                _ = sleep_until(metrics_at), if pilot => {
                    metrics_at=Instant::now()+self.config.machine.metrics_interval;
                    if self.metrics_task.is_none() {
                        let source=self.metrics.clone();let probes=manager.probes();
                        self.metrics_task=Some((self.metrics_epoch,Box::pin(async move{source.sample(probes).await})));
                    }
                }
                result = async {self.metrics_task.as_mut().unwrap().1.as_mut().await}, if self.metrics_task.is_some() => {
                    let (epoch, _) = self.metrics_task.take().expect("metrics task");
                    // Результат сбора, пережившего переподключение, относится к оборванной
                    // попытке: метрики исполнений могли устареть, поэтому он отбрасывается.
                    let current = epoch == self.metrics_epoch;
                    if current && watch_enabled && let Ok(sample)=&result && let Some(free)=sample.disks.iter().map(|d| d.free_bytes).min() {
                        let (fire, above) = crate::machine::watch::crossed_below(disk_above, free, disk_warn);
                        disk_above = Some(above);
                        if fire { watch_at = Instant::now(); }
                    }
                    if current && let Ok(sample)=result && heartbeat_outbound.is_none() && Instant::now()<heartbeat_deadline {try_send_metrics(&tx,sample);}
                }
                due = idle_ticker.tick(), if pilot => {
                    for provider in due {
                        if legacy_go_gate.allows_legacy(&provider) {
                            queue_limits_poll(&mut polls, provider, PollKind::Idle);
                        }
                    }
                }
                _ = live_limits.kimi_turn_ended(), if pilot => {
                    let provider = crate::machine::limits::KIMI_PROVIDER;
                    queue_limits_poll(&mut polls, provider.into(), PollKind::Hub);
                }
                fetched = async {
                    tokio::select! {
                        fetched = async { limits_operation.as_mut().unwrap().await },
                            if limits_operation.is_some() => (None, fetched),
                        fetched = async {
                            let operation = legacy_go_operation.as_mut().unwrap();
                            (Some(operation.current), operation.read.as_mut().await)
                        }, if legacy_go_operation.is_some() => fetched,
                    }
                }, if limits_operation.is_some() || legacy_go_operation.is_some() => {
                    let (legacy_current, fetched) = fetched;
                    let (provider, outbound) = if let Some(current) = legacy_current {
                        *legacy_go_operation = None;
                        if !current {
                            continue;
                        }
                        ("opencode".to_owned(), &mut legacy_limits_outbound)
                    } else {
                        limits_operation = None;
                        (limits_provider.take().unwrap_or_default(), &mut limits_outbound)
                    };
                    if legacy_go_gate.allows_legacy(&provider) {
                        // Временный сбой не ждёт следующего тика: воркер сам назначает ранний повтор.
                        if let Some(delay)=limits_source.retry_in(&provider) { idle_ticker.reschedule(&provider, delay); }
                        // Хаб держит один необработанный отчёт: пустой вытеснил бы настоящий.
                        let mut fetched = fetched;
                        let mut observations = std::mem::take(&mut fetched.observations);
                        if !limits_fable {
                            observations.retain(|o| o.window != LimitWindow::WeeklyFable as i32);
                        }
                        // Каждое показание называет учётную запись харнесса, который его дал:
                        // хаб не угадывает её по порядку отчётов.
                        crate::machine::limits::stamp_report(&self.config, &mut observations, &mut fetched.absent, &mut fetched.plans);
                        let mut credits = fetched.provider_credits;
                        if !provider_credits {
                            credits.clear();
                        }
                        if !observations.is_empty() || !fetched.absent.is_empty() || !fetched.credentials.is_empty() || !credits.is_empty() || !fetched.plans.is_empty() {
                            *outbound = Some(ControlUp { msg: Some(control_up::Msg::LimitsReport(LimitsReport {
                                observations, absent: fetched.absent, credentials: fetched.credentials, provider_credits: credits, plans: fetched.plans,
                            })) });
                        }
                    }
                }
                reply=async{suggest_operation.as_mut().unwrap().await}, if suggest_operation.is_some()=>{
                    suggest_operation=None;suggest_outbound=Some(ControlUp{msg:Some(control_up::Msg::WorkdirSuggestions(reply))});
                }
                reply=async{histories_operation.as_mut().unwrap().await}, if histories_operation.is_some()=>{
                    histories_operation=None;histories_outbound=Some(ControlUp{msg:Some(control_up::Msg::ClaudeHistories(reply))});
                }
                owned=async{owner_operation.as_mut().unwrap().await}, if owner_operation.is_some()=>{
                    owner_operation=None;owner_outbound=Some(owned);
                }
                written=async{owner_write_operation.as_mut().unwrap().await}, if owner_write_operation.is_some()=>{
                    owner_write_operation=None;owner_write_outbound.push_back(written);
                }
                project=async{project_operation.as_mut().unwrap().await}, if project_operation.is_some()=>{
                    project_operation=None;project_outbound.push_back(project);
                }
                reply=async{mcp_operation.as_mut().unwrap().await}, if mcp_operation.is_some()=>{
                    mcp_operation=None;mcp_outbound=Some(reply);
                }
                reply=async{mcp_config_operation.as_mut().unwrap().await}, if mcp_config_operation.is_some()=>{
                    mcp_config_operation=None;mcp_config_outbound=Some(reply);
                }
                update = login_updates.recv() => {
                    if let Some(update) = update {
                        login_outbound.push_back(opencode_login_message(&update.request_id, &update.state));
                    }
                }
                changed = async { lease_updates.as_mut().unwrap().changed().await }, if lease_updates.is_some() => {
                    match changed {
                        Ok(()) => lease_outbound = lease_updates.as_mut().map(|updates| lease_state_message(&updates.borrow_and_update())),
                        Err(_) => lease_updates = None,
                    }
                }
                chunk = async { chunk_updates.as_mut().unwrap().recv().await }, if chunk_updates.is_some() => {
                    match chunk {
                        // Живой вывод непостоянен: переполненная очередь теряет кусок, а не держит поток.
                        Ok(chunk) => if chunk_outbound.len() < 8 {
                            chunk_outbound.push_back(ControlUp{msg:Some(control_up::Msg::JobLogChunk(chunk))});
                        },
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => chunk_updates = None,
                    }
                }
                up = async { runners_bridge.as_ref().unwrap().next_up().await }, if runners_bridge.is_some() && runners_outbound.is_none() => {
                    runners_outbound = up;
                }
                _ = sleep_until(watch_at), if watch_enabled && watch_operation.is_none() => {
                    watch_at = Instant::now() + crate::machine::watch::SHORT_PASS;
                    let watchdog = self.watchdog.clone();
                    let records = manager.watch_records();
                    watch_operation = Some(Box::pin(async move {
                        let records = match records.await {
                            Ok(records) => records,
                            Err(error) => {
                                tracing::warn!(reason = %error, "watch records unavailable");
                                return None;
                            }
                        };
                        tokio::task::spawn_blocking(move || watchdog.observe(&records)).await.ok()
                    }));
                }
                watch=async{watch_operation.as_mut().unwrap().await}, if watch_operation.is_some()=>{
                    watch_operation=None;
                    if let Some(watch)=watch { watch_outbound=Some(ControlUp{msg:Some(control_up::Msg::MachineWatch(watch))}); }
                }
                reply=async{probe_operation.as_mut().unwrap().await}, if probe_operation.is_some()=>{
                    probe_operation=None;probe_queue.finish();
                    probe_outbound.push_back(ControlUp{msg:Some(control_up::Msg::PathProbe(reply))});
                }
                reply=async{precheck_operation.as_mut().unwrap().await}, if precheck_operation.is_some()=>{
                    precheck_operation=None;
                    queue_precheck_result(&mut precheck_outbound, reply);
                }
                reply=next_session_catalog_reply(&mut catalog_operations), if !catalog_operations.is_empty()=>{
                    let (binding, deadline, reply) = reply;
                    push_catalog_outbound(&mut catalog_outbound, Some(binding), deadline, reply);
                }
                result = &mut data_loop => return result,
                changed = data_attached.changed() => {
                    changed.map_err(|_| WorkerError::Transport)?;
                    if *data_attached.borrow_and_update() {
                        if reconciled {
                            *live_since = Some(Instant::now());
                            transition(&session_state, SessionState::Live);
                        }
                    } else {
                        *live_since = None;
                        transition(&session_state, SessionState::ControlOnly);
                    }
                }
                _ = sleep_until(heartbeat_deadline) => {
                    dirty = true;
                    if let Some(pending) = &mut pending_heartbeat {
                        heartbeat_outbound = Some(pending.resend(self.config.timers.heartbeat_ack)?);
                    } else {
                        heartbeat_seq += 1;
                        #[cfg(feature = "fault-injection")]
                        self.probe.sent(heartbeat_seq);
                        let message = ControlUp { msg: Some(control_up::Msg::Heartbeat(Heartbeat { seq: heartbeat_seq, machine_time_ms: crate::machine::now_ms() })) };
                        heartbeat_outbound = Some(message.clone());
                        pending_heartbeat = Some(Pending::new(message, heartbeat_seq, self.config.timers.heartbeat_ack));
                        heartbeat_at = Instant::now() + self.config.timers.heartbeat;
                    }
                }
                _ = async {
                    if let Some(deadline) = batch_deadline { sleep_until(deadline).await; }
                    else { std::future::pending::<()>().await; }
                } => {
                    range_outbound = Some(pending_batches.front_mut().unwrap().resend(self.config.timers.range_ack)?);
                }
            }
        }
    }
}

enum StoreReply {
    NativeReplay(Vec<Command>),
    Command(Box<Command>, Accept, bool),
    Ack(u64),
    Batch(u64, Option<Box<(ControlUp, u64)>>, bool),
}

/// Сколько ответов `busy` держит очередь исходящих предпроверки: при
/// заторе отправки хаб, не дождавшийся ответа, освобождает слоты и шлёт
/// новые просьбы, и без предела очередь росла бы вместе с ними.
const PRECHECK_BUSY_REPLY_CAP: usize = 3;

/// `busy` на лишнюю просьбу. Сверх предела ответ не ставится: хаб сам
/// завершит такую попытку по таймеру. Место под итог идущей проверки
/// (`queue_precheck_result`) предела не знает, он всегда принимается.
fn queue_precheck_busy(outbound: &mut VecDeque<ControlUp>, attempt_id: String) -> bool {
    if outbound.len() >= PRECHECK_BUSY_REPLY_CAP {
        return false;
    }
    let mut reply = crate::machine::precheck::error("busy");
    reply.attempt_id = attempt_id;
    outbound.push_back(ControlUp {
        msg: Some(control_up::Msg::PrecheckResult(reply)),
    });
    true
}

/// Итог идущей проверки: единственный, зарезервированный слот сверх предела `busy`.
fn queue_precheck_result(outbound: &mut VecDeque<ControlUp>, reply: PrecheckResult) {
    outbound.push_back(ControlUp {
        msg: Some(control_up::Msg::PrecheckResult(reply)),
    });
}

#[cfg(test)]
mod precheck_queue_tests {
    use super::*;

    fn attempt_of(message: &ControlUp) -> String {
        match &message.msg {
            Some(control_up::Msg::PrecheckResult(result)) => result.attempt_id.clone(),
            other => panic!("not a precheck reply: {other:?}"),
        }
    }

    #[test]
    fn busy_replies_are_bounded_and_the_active_result_keeps_its_slot() {
        let mut outbound = VecDeque::new();
        for n in 0..10 {
            queue_precheck_busy(&mut outbound, format!("busy-{n}"));
        }
        assert_eq!(
            outbound.len(),
            PRECHECK_BUSY_REPLY_CAP,
            "busy replies are capped"
        );
        let mut result = crate::machine::precheck::error("done");
        result.attempt_id = "active".to_owned();
        queue_precheck_result(&mut outbound, result);
        assert_eq!(outbound.len(), PRECHECK_BUSY_REPLY_CAP + 1);
        assert_eq!(attempt_of(outbound.back().unwrap()), "active");
        // Ответ идущей проверки не вытесняется и после новых просьб.
        assert!(!queue_precheck_busy(&mut outbound, "late".to_owned()));
        assert!(outbound.iter().any(|m| attempt_of(m) == "active"));
    }
}

fn batch_first(message: &ControlUp) -> u64 {
    match &message.msg {
        Some(control_up::Msg::CjRecords(batch)) => batch.records[0].seq,
        _ => unreachable!(),
    }
}

fn initialize_generation(store: &mut WorkerStore, configured: Uuid) -> Result<(), WorkerError> {
    match store.restore_generation()? {
        None => store.set_restore_generation(configured)?,
        Some(persisted) if persisted == configured => {}
        Some(_) => return Err(WorkerError::GenerationMismatch),
    }
    Ok(())
}

fn lease_state_message(snapshot: &crate::lease::Snapshot) -> ControlUp {
    ControlUp {
        msg: Some(control_up::Msg::LeaseState(crate::lease::to_proto(
            snapshot,
        ))),
    }
}

fn opencode_login_message(
    request_id: &str,
    state: &crate::adapter::opencode::login::LoginState,
) -> ControlUp {
    ControlUp {
        msg: Some(control_up::Msg::OpencodeLogin(
            canterlot_proto::worker::v1::OpenCodeLoginState {
                request_id: request_id.to_owned(),
                state: state.state.to_owned(),
                url: state.url.clone(),
                user_code: state.user_code.clone(),
                expires_at_ms: state.expires_at_ms,
                account_label: state.account_label.clone(),
                reason: state.reason.to_owned(),
            },
        )),
    }
}

fn check_generation(generation: Uuid, accepted: &Accepted) -> Result<(), WorkerError> {
    let accepted =
        Uuid::parse_str(&accepted.restore_generation).map_err(|_| WorkerError::Protocol)?;
    if accepted != generation {
        return Err(WorkerError::RestoreGenerationChanged);
    }
    Ok(())
}

fn state_kind(state: &SessionState) -> &'static str {
    match state {
        SessionState::Disconnected => "disconnected",
        SessionState::Connecting => "connecting",
        SessionState::Handshaking => "handshaking",
        SessionState::Reconciling => "reconciling",
        SessionState::Live => "live",
        SessionState::ControlOnly => "control_only",
        SessionState::Backoff { .. } => "backoff",
        SessionState::Rejected { .. } => "rejected",
    }
}

fn transition(sender: &watch::Sender<SessionState>, state: SessionState) {
    tracing::info!(state = state_kind(&state), "session state");
    sender.send_replace(state);
}

fn batch_for_session(
    store: &WorkerStore,
    from: u64,
    pilot: bool,
    jobs: bool,
    runners: bool,
) -> Result<Option<(ControlUp, u64)>, WorkerError> {
    let mut batch = JournalRecords {
        journal_id: store.cj_journal_id()?.to_string(),
        records: vec![],
    };
    for record in store
        .cj_records_from(from, MAX_EVENT_BATCH_BYTES)?
        .into_iter()
        .take(256)
    {
        if (!pilot
            && record
                .body
                .as_ref()
                .is_some_and(crate::store::requires_pilot))
            || (!jobs
                && record
                    .body
                    .as_ref()
                    .is_some_and(crate::store::requires_jobs))
            || (!runners
                && record
                    .body
                    .as_ref()
                    .is_some_and(crate::store::requires_runners))
        {
            break;
        }
        batch.records.push(record);
        if check_record_batch(&batch).is_err() {
            let record = batch.records.pop().expect("just pushed");
            if batch.records.is_empty() {
                // Запись больше пакета не влезает ни в один: без замены она
                // навсегда запирает управляющий поток на одном и том же месте.
                let journal =
                    Uuid::parse_str(&batch.journal_id).map_err(|_| WorkerError::Protocol)?;
                batch.records.push(data::shippable(journal, record));
                check_record_batch(&batch).map_err(|_| WorkerError::Protocol)?;
            } else {
                break;
            }
        }
    }
    let Some(last) = batch.records.last().map(|r| r.seq) else {
        return Ok(None);
    };
    check_record_batch(&batch).map_err(|_| WorkerError::Protocol)?;
    Ok(Some((
        ControlUp {
            msg: Some(control_up::Msg::CjRecords(batch)),
        },
        last,
    )))
}

async fn stopped(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow_and_update() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

async fn send<T: Message>(
    tx: &mpsc::Sender<T>,
    message: T,
    after: Duration,
) -> Result<(), WorkerError> {
    if message.encoded_len() > MAX_MESSAGE_BYTES {
        return Err(WorkerError::Protocol);
    }
    timeout(after, tx.send(message))
        .await
        .map_err(|_| WorkerError::Timeout)?
        .map_err(|_| WorkerError::Transport)
}

fn accept(reply: HelloReply) -> Result<Accepted, WorkerError> {
    match reply.result {
        Some(hello_reply::Result::Accepted(accepted)) => Ok(accepted),
        Some(hello_reply::Result::Rejected(rejected)) => Err(WorkerError::Rejected {
            reason: rejected.reason,
            retryable: rejected.retryable,
        }),
        None => Err(WorkerError::Protocol),
    }
}

fn status_error(status: Status) -> WorkerError {
    WorkerError::Hub {
        code: status.code(),
        message: status.message().to_owned(),
    }
}

#[cfg(test)]
mod tests;
#[cfg(all(test, feature = "test-seams"))]
pub(crate) use tests::native_go_protocol_tests::input_audit::ControlPeer;
