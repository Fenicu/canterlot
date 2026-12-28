//! `session_spawn`: новая сессия из белого списка или карточка владельцу (D14).
//!
//! Разрешённый запуск выполняют два задания: `spawn` создаёт сессию, держа только её очередь,
//! `spawn_close` закрывает запрос под очередью родителя. Так две очереди не блокируются вместе.

use std::{collections::BTreeSet, fmt};

#[path = "spawn/native.rs"]
pub(crate) mod native;

use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use super::{
    Caller, ToolContext, ToolError, ToolErrorCode, access, catalog, guard, nudge, origin,
    parse_arguments, routing, send, spawn_queue, subs, whitelist,
};
use crate::{
    config::LimitsConfig,
    conversations::{
        self, CreateError, CrunchSetting, NewConversation, ParentLink, WorktreeSource,
    },
    crunch::JobOutcome,
    delivery::{
        ContentBlock, SubmitError, SubmitInput, submit_forwarded_message_input_in_tx,
        submit_input_in_tx,
    },
    events::{self, NewEvent, Scope},
    go_accounts,
    go_intent::{GoIntentInput, GoIntentKind},
    go_named::{AuthorizedGoChoice, NamedValidationContext},
    go_policy,
    presets::PresetRef,
    requests::{self, RequestKind, RequestState},
    scheduler::ClaimedJob,
    session::{CAPABILITY_GO_EXECUTION_V1, CAPABILITY_SESSION_TOOLS_V1, Registry},
    session_tools::go_selection::{AccountIntent, Actor, SelectionBasis},
};

const MAX_BRIEF_BYTES: usize = 64 * 1024;
const MAX_TITLE_CHARS: usize = 256;
const MAX_BASE_BYTES: usize = 256;
const MAX_MACHINE_BYTES: usize = 256;
const DEFAULT_PRESET: &str = "clean";
const DEFAULT_EFFORT: &str = "medium";
const DEFAULT_BASE: &str = "HEAD";
const OWNER_MODE: &str = "owner";
const MODES: [&str; 4] = ["read_only", "ask", "bypass", OWNER_MODE];
const REASON_APPLIED: &str = "applied";
pub(crate) const WIDEST_RANK: u8 = 2;

pub(crate) const HINT_STARTED: &str = "Session created. You are subscribed to its completion; the summary arrives in your queue. Do not poll.";
const HINT_NOT_SUBSCRIBED: &str =
    "Session created. You are not subscribed: no [canterlot] message will tell you the result.";
const HINT_PENDING: &str = "This harness or model is outside the owner's list. The owner decides in the app; the outcome arrives in your queue. Carry on with other work.";

fn subscribe_by_default() -> bool {
    true
}

fn queue_by_default() -> bool {
    true
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct RouteArg {
    pub(crate) task_type: String,
    pub(crate) level: Option<String>,
}

/// Короткая форма маршрута, как у `route_preview`: `route` — строка типа задачи,
/// а `level` — рядом с ней. Приводится к прежней вложенной форме
/// `{"route": {"task_type", "level"}}` до разбора аргументов, чтобы очередь,
/// сохранённые аргументы и маршрутизация видели один и тот же вид.
fn normalise_route(mut arguments: Value) -> Result<Value, ToolError> {
    let Some(object) = arguments.as_object_mut() else {
        return Ok(arguments);
    };
    let level = object.remove("level").filter(|level| !level.is_null());
    let Some(route) = object.get("route").filter(|route| !route.is_null()) else {
        if level.is_some() {
            return Err(ToolError::with_message(
                ToolErrorCode::InvalidArguments,
                "session_spawn: `level` needs `route`; give the task type first, as in route_preview",
            ));
        }
        return Ok(arguments);
    };
    let mut route = match route.clone() {
        Value::String(task_type) => json!({"task_type": task_type}),
        Value::Object(route) => Value::Object(route),
        _ => {
            return Err(ToolError::with_message(
                ToolErrorCode::InvalidArguments,
                "session_spawn: argument 'route' must be a task type string or an object {task_type, level}",
            ));
        }
    };
    if let Some(level) = level {
        match route
            .get("level")
            .filter(|route_level| !route_level.is_null())
        {
            Some(route_level) if route_level != &level => {
                return Err(ToolError::with_message(
                    ToolErrorCode::InvalidArguments,
                    "session_spawn: `level` conflicts with `route.level`; give one of them",
                ));
            }
            Some(_) => {}
            None => {
                if let Some(object) = route.as_object_mut() {
                    object.insert("level".to_owned(), level);
                }
            }
        }
    }
    object.insert("route".to_owned(), route);
    Ok(arguments)
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpawnArgs {
    // Только для аутентифицированного вызова. В старую очередь этот путь не попадает.
    #[serde(skip)]
    native_auto: bool,
    pub(crate) harness: Option<String>,
    #[serde(default)]
    pub(crate) route: Option<RouteArg>,
    pub(crate) brief: String,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) workdir: Option<String>,
    /// Машина запуска: имя или id. Без неё или с машиной вызывающего всё как раньше.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) machine: Option<String>,
    /// Другая машина запуска, найденная хабом по `machine` при вызове; очередь хранит её,
    /// а не имя. Модель её не передаёт.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) machine_id: Option<Uuid>,
    /// Поколение допуска удалённой работы целевой машины на момент заявки; ставит хаб, а то,
    /// что пришло от модели, перезаписывается. Запуск отказывает, если поколение выросло.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) admission_generation: Option<i64>,
    #[serde(default)]
    pub(crate) isolated: Option<bool>,
    pub(crate) base: Option<String>,
    pub(crate) preset: Option<String>,
    pub(crate) permission_mode: Option<String>,
    #[serde(default = "subscribe_by_default")]
    pub(crate) subscribe: bool,
    /// Ставить в очередь, когда мешает частота, занятость, лимит или машина.
    #[serde(default = "queue_by_default")]
    pub(crate) queue: bool,
    #[serde(default)]
    pub(crate) attachment_ids: Vec<Uuid>,
    /// `true`, `false` или поля `nudge_set` без `session_id`.
    pub(crate) nudge: Option<Value>,
    pub(crate) watchdog_minutes: Option<i64>,
    /// Номер задачи плана вызывающего: ребёнок станет её исполнителем.
    #[serde(default)]
    pub(crate) plan_task: Option<i32>,
    /// ID той же задачи, найденный хабом при вызове; модель его не передаёт.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) plan_task_id: Option<Uuid>,
    /// Выбор подписки OpenCode Go для прямой или маршрутной модели Go;
    /// отсутствие поля — прежний путь, не Авто.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) go_intent: Option<GoIntentInput>,
}

/// Закреплённая выдача Go в заявке, карточке и очереди.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PinnedGo {
    pub(crate) choice: AuthorizedGoChoice,
    pub(crate) intent: GoIntentInput,
    pub(crate) basis: SelectionBasis,
    pub(crate) effort: String,
    /// Число ходов, посчитанное для выбранного варианта; перепроверяется при выдаче.
    #[serde(default)]
    pub(crate) turn_cost: u8,
    /// Кандидат сохранённой политики маршрута; у прямого запуска пусто.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) route: Option<go_accounts::PinnedRoute>,
    /// Разрешён ли мягкий порог только явным «Запустить сейчас».
    #[serde(default)]
    pub(crate) bypass_soft_threshold: bool,
    /// Свежесть показаний маршрута на момент закрепления, мс.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stale_ms: Option<u64>,
    /// Трасса выбора на момент закрепления; при выдаче пересчитывается заново.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) candidates: Vec<go_accounts::CandidateTrace>,
    /// Ожидает разового согласия владельца на явную пару делегата.
    #[serde(default)]
    pub(crate) needs_explicit_approval: bool,
    /// Строка разового согласия после открытия карточки.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) explicit_approval: Option<PinnedGoApproval>,
    /// Эпохи прав, при которых закреплён этот выбор; повторное включение их не оживляет.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) permission_pin: Option<go_policy::PermissionPin>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PinnedGoApproval {
    pub(crate) approval_id: Uuid,
    pub(crate) requester_conversation_id: Uuid,
    pub(crate) operation_key: String,
}

impl PinnedGo {
    pub(crate) fn from_parts(
        choice: AuthorizedGoChoice,
        intent: AccountIntent,
        basis: SelectionBasis,
        effort: String,
        turn_cost: u8,
        needs_explicit_approval: bool,
    ) -> Option<Self> {
        let intent = GoIntentInput::from_intent(&intent)?;
        Some(Self {
            choice,
            intent,
            basis,
            effort,
            turn_cost,
            route: None,
            bypass_soft_threshold: false,
            stale_ms: None,
            candidates: Vec::new(),
            needs_explicit_approval,
            explicit_approval: None,
            permission_pin: None,
        })
    }

    pub(crate) async fn stamp_permission_in_tx(
        &mut self,
        conn: &mut PgConnection,
        owner_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        let auto_required = matches!(self.account_intent(), AccountIntent::Auto);
        self.permission_pin = Some(
            go_policy::stamp_pinned_permission_in_tx(
                conn,
                owner_id,
                &self.choice.account,
                auto_required,
                true,
            )
            .await?,
        );
        Ok(())
    }

    pub(crate) async fn permission_epoch_valid_in_tx(
        &self,
        conn: &mut PgConnection,
        owner_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let Some(pin) = self.permission_pin.as_ref() else {
            return Ok(true);
        };
        go_policy::verify_pinned_permission_in_tx(conn, owner_id, &self.choice.account, pin).await
    }

    pub(crate) fn account_intent(&self) -> AccountIntent {
        self.intent.to_intent()
    }

    pub(crate) fn approval_use(&self) -> Option<go_policy::ExplicitApprovalUse> {
        self.explicit_approval
            .as_ref()
            .map(|approval| go_policy::ExplicitApprovalUse {
                approval_id: approval.approval_id,
                requester_conversation_id: approval.requester_conversation_id,
                operation_key: approval.operation_key.clone(),
            })
    }
}

/// Проверенный запуск с уже выбранным режимом: `request_payload` карточки.
#[derive(Clone, Serialize, Deserialize)]
pub struct SpawnSpec {
    pub(crate) harness: String,
    pub(crate) model: String,
    pub(crate) effort: String,
    pub(crate) title: Option<String>,
    pub(crate) workdir: String,
    pub(crate) isolated: bool,
    pub(crate) base: Option<String>,
    pub(crate) preset: String,
    pub(crate) permission_mode: String,
    pub(crate) brief: String,
    pub(crate) subscribe: bool,
    #[serde(default)]
    pub(crate) attachment_ids: Vec<Uuid>,
    /// Правило автопинка для потомка; `false` — без правила.
    #[serde(default)]
    pub(crate) nudge: Value,
    /// Решение маршрута, сохранённое в `conversations.routing` ребёнка.
    #[serde(default)]
    pub(crate) routing: Option<Value>,
    /// Сторож-будильник родителя по ребёнку, минуты; взводится после создания.
    #[serde(default)]
    pub(crate) watchdog_minutes: Option<i64>,
    /// Глубина хода родителя: с неё подписка и бриф считают цепочку.
    pub(crate) chain_depth: i32,
    /// Режим у CLI потомка сильнее, чем у родителя: запуск только через карточку.
    #[serde(default)]
    pub(crate) wider_than_parent: bool,
    /// Задача плана родителя, найденная при вызове: `start_child` перепроверяет и связывает.
    #[serde(default)]
    pub(crate) plan_task_id: Option<Uuid>,
    /// Машина запуска, если это не машина родителя. Карточка, очередь и `replayed` читают
    /// только её; пусто — машина родителя (так выглядят все прежние карточки).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) machine_id: Option<Uuid>,
    /// Поколение допуска удалённой работы машины запуска на момент заявки (см. `SpawnArgs`);
    /// пусто у карточек до миграции 0126, это поколение 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) admission_generation: Option<i64>,
    /// Точная закреплённая пара Go для именованного запуска; пусто у прежних заявок.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) go: Option<PinnedGo>,
    /// Исходное поле `go_intent` вызывающего, отдельно от разрешённой цели заявки.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) caller_go_intent: Option<GoIntentInput>,
    /// Новые заявки всегда записывают исходное поле, даже если оно отсутствовало;
    /// у прежних записей поле признака пусто и сравнение идёт по старой цели.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) caller_go_intent_recorded: bool,
}

impl SpawnSpec {
    /// Где живёт ребёнок: названная машина или машина родителя.
    pub(crate) fn launch_machine(&self, parent_machine: Uuid) -> Uuid {
        self.machine_id.unwrap_or(parent_machine)
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl fmt::Debug for SpawnSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpawnSpec")
            .field("harness", &self.harness)
            .field("model", &self.model)
            .field("isolated", &self.isolated)
            .field("permission_mode", &self.permission_mode)
            .field("brief_bytes", &self.brief.len())
            .finish_non_exhaustive()
    }
}

fn rank(mode: &str) -> Option<u8> {
    match mode {
        "read_only" => Some(0),
        "ask" => Some(1),
        "bypass" => Some(WIDEST_RANK),
        _ => None,
    }
}

/// Сила режима у конкретного CLI: что агент делает без вопроса владельцу.
/// У Codex `ask` идёт без песочницы, и команды он почти никогда не спрашивает
/// (`approvalPolicy: on-request` при `dangerFullAccess`), поэтому он равен `bypass`.
/// `owner` неизвестен заранее: сравнивается как `ask`.
pub(crate) fn power(harness: &str, mode: &str) -> u8 {
    match (harness, rank(mode)) {
        ("codex", Some(1)) => WIDEST_RANK,
        (_, Some(rank)) => rank,
        (_, None) => 1,
    }
}

/// Более узкий из действующего и ожидающего (D11). `owner` с рангами не сравним:
/// ограниченный режим считается уже него, `bypass` ничего не сужает.
pub(crate) fn parent_mode<'a>(effective: &'a str, pending: Option<&'a str>) -> &'a str {
    let effective = if effective.is_empty() {
        OWNER_MODE
    } else {
        effective
    };
    let Some(pending) = pending.filter(|mode| !mode.is_empty()) else {
        return effective;
    };
    match (rank(effective), rank(pending)) {
        (Some(a), Some(b)) if b < a => pending,
        (Some(_), Some(_)) => effective,
        (None, Some(b)) if b < WIDEST_RANK => pending,
        (Some(WIDEST_RANK), None) => pending,
        _ => effective,
    }
}

pub(crate) struct ChildMode {
    pub(crate) mode: String,
    /// Режим по названию не шире родителя, но у CLI потомка сильнее: нужна карточка.
    pub(crate) wider_than_parent: bool,
}

/// Режим по умолчанию: самый широкий из не сильнее родителя.
/// `owner` значит разное у разных CLI, поэтому через границу харнесса он становится `ask`.
/// Другая машина — тоже граница: настройки CLI там не родительские, `owner` не наследуется.
/// Без явного режима Codex от родителя в `ask` или `owner` получает `read_only`.
pub(crate) fn resolve_default_mode(
    parent_harness: &str,
    parent: &str,
    child_harness: &str,
    remote: bool,
) -> String {
    let same_harness = !remote && parent_harness == child_harness;
    let ceiling = if parent == OWNER_MODE && !same_harness {
        "ask"
    } else {
        parent
    };
    if ceiling == OWNER_MODE {
        return OWNER_MODE.to_owned();
    }
    let limit = power(parent_harness, parent);
    let ceiling_rank = rank(ceiling).unwrap_or(0);
    ["bypass", "ask", "read_only"]
        .into_iter()
        .find(|mode| {
            rank(mode).is_some_and(|rank| rank <= ceiling_rank)
                && power(child_harness, mode) <= limit
        })
        .unwrap_or("read_only")
        .to_owned()
}
/// Режим потомка: по названию не шире родителя, по силе у его CLI не сильнее без карточки.
/// На другой машине (`remote`) явный `owner` отказывается, а чужой харнесс считается всегда.
pub(crate) fn resolve_mode(
    parent_harness: &str,
    parent: &str,
    child_harness: &str,
    requested: Option<&str>,
    remote: bool,
) -> Result<ChildMode, ToolError> {
    let same_harness = !remote && parent_harness == child_harness;
    let ceiling = if parent == OWNER_MODE && !same_harness {
        "ask"
    } else {
        parent
    };
    let limit = power(parent_harness, parent);
    let Some(requested) = requested else {
        return Ok(ChildMode {
            mode: resolve_default_mode(parent_harness, parent, child_harness, remote),
            wider_than_parent: false,
        });
    };
    if remote && requested == OWNER_MODE {
        return Err(ToolError::with_message(
            ToolErrorCode::PermissionModeTooWide,
            "the owner mode cannot be requested for a session on another machine: its CLI settings are not yours; pick ask, bypass or read_only",
        ));
    }
    let fits = requested == ceiling
        || match (rank(requested), rank(ceiling)) {
            (Some(asked), Some(limit)) => asked <= limit,
            (Some(asked), None) => asked < WIDEST_RANK,
            _ => false,
        };
    if !fits {
        return Err(ToolError::new(ToolErrorCode::PermissionModeTooWide));
    }
    let wider_than_parent =
        !(same_harness && requested == parent) && power(child_harness, requested) > limit;
    Ok(ChildMode {
        mode: requested.to_owned(),
        wider_than_parent,
    })
}

fn invalid() -> ToolError {
    ToolError::new(ToolErrorCode::InvalidArguments)
}

fn check_arguments(args: &SpawnArgs) -> Result<(), ToolError> {
    if args.harness.is_none() == args.route.is_none() {
        return Err(ToolError::new(ToolErrorCode::InvalidArguments));
    }
    if args.route.is_some() && (args.model.is_some() || args.effort.is_some()) {
        return Err(ToolError::new(ToolErrorCode::InvalidArguments));
    }
    if args.route.as_ref().is_some_and(|route| {
        route.task_type.trim().is_empty()
            || route.task_type.contains('\0')
            || route
                .level
                .as_deref()
                .is_some_and(|level| !super::routing::LEVELS.contains(&level))
    }) {
        return Err(ToolError::new(ToolErrorCode::InvalidArguments));
    }
    if let Some(watchdog) = args.watchdog_minutes
        && !(5..=1440).contains(&watchdog)
    {
        return Err(ToolError::new(ToolErrorCode::InvalidArguments));
    }
    if args.plan_task_id.is_some() || args.plan_task.is_some_and(|number| number < 1) {
        return Err(ToolError::new(ToolErrorCode::InvalidArguments));
    }
    if args.machine_id.is_some()
        || args.machine.as_deref().is_some_and(|machine| {
            machine.trim().is_empty() || machine.len() > MAX_MACHINE_BYTES || machine.contains('\0')
        })
    {
        return Err(ToolError::new(ToolErrorCode::InvalidArguments));
    }
    let usable = args.nudge.clone().unwrap_or(Value::Null);
    if nudge::brief_with_marker(&args.brief, &usable).len() > MAX_BRIEF_BYTES {
        return Err(ToolError::new(ToolErrorCode::TextTooLarge));
    }
    let isolated = args.isolated.unwrap_or(false);
    let bad_base = args.base.as_deref().is_some_and(|base| {
        !isolated
            || base.is_empty()
            || base.len() > MAX_BASE_BYTES
            || base.starts_with('-')
            || base.chars().any(char::is_control)
    });
    let bad_title = args
        .title
        .as_deref()
        .is_some_and(|title| title.contains('\0') || title.chars().count() > MAX_TITLE_CHARS);
    let bad_mode = args
        .permission_mode
        .as_deref()
        .is_some_and(|mode| !MODES.contains(&mode));
    if let Some(intent) = &args.go_intent {
        intent.validate_shape().map_err(|_| invalid())?;
        if args.route.is_none()
            && let (Some(harness), Some(model)) = (args.harness.as_deref(), args.model.as_deref())
            && intent.validate_for(harness, model).is_err()
        {
            return Err(invalid());
        }
    }
    nudge::validate_spawn_arg(&args.nudge)?;
    if args.brief.trim().is_empty()
        || args.brief.contains('\0')
        || bad_base
        || bad_title
        || bad_mode
    {
        return Err(invalid());
    }
    Ok(())
}

fn create_error(error: CreateError) -> ToolError {
    let code = match error {
        CreateError::MachineNotFound | CreateError::MachineUnavailable => {
            ToolErrorCode::MachineUnavailable
        }
        CreateError::MachineIsRunner => ToolErrorCode::MachineIsRunner,
        CreateError::CapabilityMissing => ToolErrorCode::CapabilityMissing,
        CreateError::CodexSandboxUnavailable => ToolErrorCode::CodexSandboxUnavailable,
        CreateError::HarnessUnknown => ToolErrorCode::HarnessUnknown,
        CreateError::ModelUnknown => ToolErrorCode::ModelUnknown,
        CreateError::ModelNotInCatalog { .. } => ToolErrorCode::ModelNotInCatalog,
        CreateError::EffortNotAllowed => ToolErrorCode::EffortNotAllowed,
        CreateError::ProfileUnknown => ToolErrorCode::ProfileUnknown,
        CreateError::WorkdirNotAllowed | CreateError::ResumeHarnessUnsupported => {
            ToolErrorCode::WorkdirNotAllowed
        }
        CreateError::DomainMismatch => ToolErrorCode::DomainMismatch,
        CreateError::PermissionModeUnknown
        | CreateError::GroupNotFound
        | CreateError::Invalid(_)
        // Ветки и сессии по маршруту создаёт только владелец: делегату эти отказы не достаются.
        | CreateError::Route(_)
        | CreateError::Branch(_)
        | CreateError::Submit(_)
        | CreateError::Owner(_)
        | CreateError::IdempotencyConflict => ToolErrorCode::InvalidArguments,
        CreateError::Db(error) => return error.into(),
    };
    ToolError::new(code)
}

/// Каталог харнесса на машине родителя.
pub(crate) struct Catalog {
    machine: Uuid,
    models: Vec<Value>,
    modes: Vec<Value>,
    /// `sandbox_unavailable` харнесса: пусто — песочница работает.
    sandbox_unavailable: String,
    /// Провайдеры с потерянным входом по пометке воркера.
    auth_required: std::collections::BTreeSet<String>,
    machine_name: String,
}

impl Catalog {
    async fn load(
        conn: &mut PgConnection,
        machine: Uuid,
        harness: &str,
    ) -> Result<Self, ToolError> {
        let row: Option<(Value, Value, String, Value, String)> = sqlx::query_as(
            "select h.models,h.permission_modes,h.sandbox_unavailable,h.auth_required,m.name
               from machine_harnesses h join machines m on m.id=h.machine_id
              where h.machine_id=$1 and h.harness=$2",
        )
        .bind(machine)
        .bind(harness)
        .fetch_optional(conn)
        .await?;
        let (models, modes, sandbox_unavailable, auth, machine_name) =
            row.ok_or_else(|| ToolError::new(ToolErrorCode::HarnessUnknown))?;
        let auth_required = auth
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["provider"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            machine,
            models: models.as_array().cloned().unwrap_or_default(),
            modes: modes.as_array().cloned().unwrap_or_default(),
            sandbox_unavailable,
            auth_required,
            machine_name,
        })
    }

    fn first_model(&self) -> Option<&str> {
        self.models.first().and_then(|model| model["id"].as_str())
    }

    fn entries(&self) -> Vec<catalog::ModelRef<'_>> {
        self.models
            .iter()
            .map(|model| catalog::ModelRef {
                id: model["id"].as_str().unwrap_or_default(),
                title: model["title"].as_str(),
            })
            .collect()
    }

    fn resolve_model(&self, harness: &str, requested: Option<&str>) -> Result<&Value, ToolError> {
        let models = self.entries();
        match catalog::resolve_model(requested, &models) {
            Ok(index) => Ok(&self.models[index]),
            Err(catalog::ResolveError::Ambiguous(ids)) => Err(ToolError::with_message(
                ToolErrorCode::ModelUnknown,
                catalog::ambiguous_message(requested.unwrap_or_default(), harness, &ids),
            )),
            Err(catalog::ResolveError::Unknown) => {
                // Для OpenCode каталог машины и есть список допустимых идентификаторов:
                // отдельный код говорит, что модель выключена в «Модели OpenCode».
                let code = if harness == "opencode" && !self.models.is_empty() {
                    ToolErrorCode::ModelNotInCatalog
                } else {
                    ToolErrorCode::ModelUnknown
                };
                Err(ToolError::with_message(
                    code,
                    match code {
                        ToolErrorCode::ModelNotInCatalog => format!(
                            "{} Machine {}.",
                            catalog::unknown_message(
                                requested.unwrap_or(whitelist::DEFAULT_MODEL),
                                harness,
                                &models,
                            ),
                            self.machine
                        ),
                        _ => catalog::unknown_message(
                            requested.unwrap_or(whitelist::DEFAULT_MODEL),
                            harness,
                            &models,
                        ),
                    },
                ))
            }
        }
    }

    fn has_mode(&self, mode: &str) -> bool {
        self.modes.iter().any(|known| known == mode)
    }
}

/// `medium`, если он есть у модели, иначе её первое усилие (D23).
fn resolve_effort(model: &Value, requested: Option<&str>) -> Result<String, ToolError> {
    let efforts: Vec<&str> = model["efforts"]
        .as_array()
        .map(|efforts| efforts.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let chosen = match requested {
        Some(effort) => efforts.iter().find(|known| **known == effort),
        None => efforts
            .iter()
            .find(|known| **known == DEFAULT_EFFORT)
            .or(efforts.first()),
    };
    chosen
        .map(|effort| (*effort).to_owned())
        .ok_or_else(|| ToolError::new(ToolErrorCode::EffortNotAllowed))
}

async fn resolve_preset(
    conn: &mut PgConnection,
    owner: Uuid,
    requested: Option<&str>,
) -> Result<String, ToolError> {
    let unknown = || ToolError::new(ToolErrorCode::ProfileUnknown);
    let reference = PresetRef::parse(requested.unwrap_or(DEFAULT_PRESET)).map_err(|_| unknown())?;
    // Пресет owner включает память владельца, а потомок всегда делегирован.
    if reference == PresetRef::Owner {
        return Err(ToolError::with_message(
            ToolErrorCode::ProfileUnknown,
            "The owner preset is not available to delegated sessions",
        ));
    }
    if let PresetRef::Custom(id) = &reference {
        let alive: bool = sqlx::query_scalar(
            "select exists(select 1 from instruction_presets
                           where owner_id=$1 and id=$2 and deleted_at is null)",
        )
        .bind(owner)
        .bind(id)
        .fetch_one(conn)
        .await?;
        if !alive {
            return Err(unknown());
        }
    }
    Ok(reference.as_str().to_owned())
}

/// Где работает сессия-родитель: сама в рабочей копии или в обычном каталоге.
struct ParentPlace {
    workdir: String,
    worktree: Option<Value>,
    allowed_roots: Value,
    worktree_root: Option<String>,
}

async fn parent_place(
    conn: &mut PgConnection,
    parent: Uuid,
    machine: Uuid,
) -> Result<ParentPlace, ToolError> {
    let (workdir, worktree, allowed_roots, worktree_root) = sqlx::query_as(
        "select c.workdir,c.worktree,m.allowed_roots,m.worktree_root
         from conversations c join machines m on m.id=c.machine_id
         where c.id=$1 and m.id=$2",
    )
    .bind(parent)
    .bind(machine)
    .fetch_one(conn)
    .await?;
    Ok(ParentPlace {
        workdir,
        worktree,
        allowed_roots,
        worktree_root,
    })
}

/// Место запуска на другой машине: родитель ни при чём, каталог называют явно и он обязан
/// лежать в корнях той машины. Рабочую копию там делает воркер цели; ветку по умолчанию
/// (`HEAD`) он берёт в исходном репозитории на своей машине.
async fn remote_place(
    conn: &mut PgConnection,
    machine: Uuid,
    workdir: Option<&str>,
) -> Result<ParentPlace, ToolError> {
    let Some(workdir) = workdir else {
        return Err(ToolError::with_message(
            ToolErrorCode::WorkdirNotAllowed,
            "a session on another machine needs `workdir`: an absolute path inside that machine's allowed roots",
        ));
    };
    let row: Option<(Value, Option<String>)> =
        sqlx::query_as("select allowed_roots,worktree_root from machines where id=$1")
            .bind(machine)
            .fetch_optional(conn)
            .await?;
    let (allowed_roots, worktree_root) =
        row.ok_or_else(|| ToolError::new(ToolErrorCode::MachineUnavailable))?;
    Ok(ParentPlace {
        workdir: workdir.to_owned(),
        worktree: None,
        allowed_roots,
        worktree_root,
    })
}

/// Где работает ребёнок: у машины родителя это место родителя, у другой машины — её корни.
async fn place_for(
    conn: &mut PgConnection,
    parent: Uuid,
    caller_machine: Uuid,
    target: Uuid,
    workdir: Option<&str>,
) -> Result<ParentPlace, ToolError> {
    if target == caller_machine {
        parent_place(conn, parent, caller_machine).await
    } else {
        remote_place(conn, target, workdir).await
    }
}

/// Каталог предпросмотра на другой машине: тот же отказ, что и у запуска.
pub(crate) async fn remote_workdir(
    conn: &mut PgConnection,
    machine: Uuid,
    workdir: Option<&str>,
) -> Result<String, ToolError> {
    let place = remote_place(conn, machine, workdir).await?;
    if !conversations::workdir_allowed(&place.workdir, &place.allowed_roots) {
        return Err(ToolError::new(ToolErrorCode::WorkdirNotAllowed));
    }
    Ok(place.workdir)
}

/// `machine` → машина владельца: по id или по имени. Своя машина вызывающего и отсутствие
/// аргумента дают `None` (всё как прежде); неизвестная называет известные имена.
pub(crate) async fn resolve_machine(
    conn: &mut PgConnection,
    caller: &Caller,
    requested: Option<&str>,
) -> Result<Option<Uuid>, ToolError> {
    let Some(requested) = requested.map(str::trim) else {
        return Ok(None);
    };
    let machines: Vec<(Uuid, String)> =
        sqlx::query_as("select id,name from machines where owner_id=$1 order by name,id")
            .bind(caller.owner_id)
            .fetch_all(conn)
            .await?;
    let by_id = Uuid::parse_str(requested).ok();
    let exact: Vec<&(Uuid, String)> = machines
        .iter()
        .filter(|(id, name)| Some(*id) == by_id || name == requested)
        .collect();
    let folded: Vec<&(Uuid, String)> = machines
        .iter()
        .filter(|(_, name)| name.eq_ignore_ascii_case(requested))
        .collect();
    let found = match (exact.as_slice(), folded.as_slice()) {
        ([one], _) | ([], [one]) => Some(one.0),
        _ => None,
    };
    let Some(found) = found else {
        let names: Vec<&str> = machines.iter().map(|(_, name)| name.as_str()).collect();
        return Err(ToolError::with_message(
            ToolErrorCode::InvalidArguments,
            format!(
                "session_spawn: unknown or ambiguous machine {requested:?}; known machines: {}",
                names.join(", ")
            ),
        ));
    };
    Ok((found != caller.machine_id).then_some(found))
}

/// Сессий на раннере нет (решение 1: готовые команды, агент на раннере не работает): отказ
/// `machine_is_runner` для `session_spawn` и `route_preview`, что бы раннер о себе ни сообщал.
/// `job_run` сюда не ходит: задача на раннер с явным `machine` разрешена.
pub(crate) async fn refuse_runner(
    conn: &mut PgConnection,
    machine: Option<Uuid>,
) -> Result<(), ToolError> {
    let Some(machine) = machine else {
        return Ok(());
    };
    let runner: bool = sqlx::query_scalar(
        "select exists(select 1 from machines where id = $1 and role = 'runner')",
    )
    .bind(machine)
    .fetch_one(conn)
    .await?;
    if runner {
        return Err(ToolError::new(ToolErrorCode::MachineIsRunner));
    }
    Ok(())
}

/// Допуск удалённой работы: единственная точка, общая для запуска и очереди. Строка машины
/// читается `for share`, а выключатель меняют `for update`. Владелец уже заблокирован.
///
/// `recorded` — поколение допуска, которое запомнила заявка: запуск, ждавший в очереди или в
/// карточке, отказывает, если машину с тех пор выключали (поколение выросло), даже когда
/// выключатель включён снова. Свежая заявка передаёт `None`. Возвращает текущее поколение.
pub(crate) async fn admit_remote_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    recorded: Option<i64>,
) -> Result<i64, ToolError> {
    conversations::lock_owner(conn, owner).await?;
    let (accepts, generation) = crate::machines::remote_admission_for_share(conn, machine).await?;
    if accepts && recorded.is_none_or(|recorded| recorded >= generation) {
        Ok(generation)
    } else {
        Err(ToolError::new(ToolErrorCode::RemoteWorkDisabled))
    }
}

/// Рабочая копия родителя вне разрешённых корней: дочерняя копия строится от его исходного
/// репозитория и его ветки, а без изоляции каталог надо назвать явно.
fn resolve_workdir(
    workdir: Option<&str>,
    isolated: bool,
    place: &ParentPlace,
) -> Result<(String, Option<String>), ToolError> {
    let source = place.worktree.as_ref().and_then(|worktree| {
        Some((
            worktree["source_workdir"].as_str()?,
            worktree["branch"].as_str()?,
        ))
    });
    let (workdir, parent_branch) = match (workdir, source) {
        (Some(workdir), _) => (workdir.to_owned(), None),
        (None, None) => (place.workdir.clone(), None),
        (None, Some((source, branch))) if isolated => (source.to_owned(), Some(branch.to_owned())),
        (None, Some(_)) => {
            let path = serde_json::to_string(&place.workdir).unwrap_or_default();
            return Err(ToolError::with_message(
                ToolErrorCode::WorkdirNotAllowed,
                format!(
                    "This session works in a git worktree: pass \"isolated\": true for a new worktree, or \"workdir\": {path} to share it"
                ),
            ));
        }
    };
    if !conversations::workdir_allowed(&workdir, &place.allowed_roots) {
        return Err(ToolError::new(ToolErrorCode::WorkdirNotAllowed));
    }
    Ok((workdir, parent_branch))
}

fn check_isolation(
    registry: &Registry,
    machine: Uuid,
    place: &ParentPlace,
) -> Result<(), ToolError> {
    if place.worktree_root.is_none()
        || !registry.has_capability(machine, CAPABILITY_SESSION_TOOLS_V1)
    {
        return Err(ToolError::new(ToolErrorCode::CapabilityMissing));
    }
    Ok(())
}

/// Что нужно проверке запуска, кроме соединения: реестр и настройки маршрута.
/// Очередь строит его из планировщика, инструмент — из `ToolContext`.
pub(crate) struct SpawnContext<'a> {
    pub(crate) registry: &'a Registry,
    pub(crate) routing_enabled: bool,
    pub(crate) routing_stale: std::time::Duration,
    pub(crate) limits: LimitsConfig,
}

impl<'a> SpawnContext<'a> {
    pub(crate) fn of(context: &'a ToolContext) -> Self {
        Self {
            registry: &context.registry,
            routing_enabled: context.routing_enabled,
            routing_stale: context.routing_stale,
            limits: (*context.limits).clone(),
        }
    }
}

/// Доверенный контекст проверки именованного запуска: соединение машины,
/// поколение восстановления, свежесть из настроек и общий шов прав из Registry.
pub(crate) async fn named_context_for_machine(
    conn: &mut PgConnection,
    registry: &Registry,
    machine: Uuid,
    stale_after: std::time::Duration,
) -> Result<NamedValidationContext, ToolError> {
    let connection_id = registry
        .connection_id(machine)
        .ok_or_else(|| ToolError::new(ToolErrorCode::MachineUnavailable))?;
    let restore_generation: Option<Uuid> =
        sqlx::query_scalar("select restore_generation from installation")
            .fetch_optional(&mut *conn)
            .await?;
    let restore_generation =
        restore_generation.ok_or_else(|| ToolError::new(ToolErrorCode::MachineUnavailable))?;
    Ok(NamedValidationContext::with_authority(
        connection_id,
        restore_generation,
        stale_after,
        registry.named_authority(),
    ))
}

fn named_capability_present(registry: &Registry, machine: Uuid) -> bool {
    registry.has_capability(machine, CAPABILITY_GO_EXECUTION_V1)
}

pub(crate) fn go_policy_tool_error(error: go_policy::GoPolicyError) -> ToolError {
    match error {
        go_policy::GoPolicyError::Db(error) => error.into(),
        other => ToolError::with_message(ToolErrorCode::NoExecutorAvailable, other.to_string()),
    }
}

pub(crate) fn map_go_account_error(error: go_accounts::GoAccountError) -> ToolError {
    match error {
        go_accounts::GoAccountError::Route(super::routing::RouteError::NoExecutor {
            considered,
            reset,
        }) => ToolError::with_message(
            ToolErrorCode::NoExecutorAvailable,
            super::routing::no_executor_message(&considered, reset),
        ),
        go_accounts::GoAccountError::Route(super::routing::RouteError::UnknownTask { .. }) => {
            ToolError::new(ToolErrorCode::TaskTypeUnknown)
        }
        go_accounts::GoAccountError::Invalid(reason) => {
            ToolError::with_message(ToolErrorCode::InvalidArguments, reason.to_owned())
        }
        go_accounts::GoAccountError::LegacySelected => ToolError::with_message(
            ToolErrorCode::NoExecutorAvailable,
            "legacy account intent selected",
        ),
        go_accounts::GoAccountError::Policy(error) => {
            ToolError::with_message(ToolErrorCode::NoExecutorAvailable, error.to_string())
        }
        go_accounts::GoAccountError::Named(error) => {
            ToolError::with_message(ToolErrorCode::NoExecutorAvailable, error.to_string())
        }
        go_accounts::GoAccountError::Db(error) => error.into(),
    }
}

pub(crate) async fn validate_named_direct(
    conn: &mut PgConnection,
    context: &SpawnContext<'_>,
    caller: &Caller,
    parent: &access::Session,
    args: SpawnArgs,
    chain_depth: i32,
) -> Result<(SpawnSpec, Catalog), ToolError> {
    let harness = args.harness.clone().ok_or_else(invalid)?;
    let model = args.model.clone().ok_or_else(invalid)?;
    let caller_go_intent = args.go_intent.clone();
    let intent_input = args.go_intent.clone().ok_or_else(invalid)?;
    if !args.attachment_ids.is_empty() {
        return Err(ToolError::new(ToolErrorCode::AttachmentNotAvailable));
    }
    intent_input
        .validate_for(&harness, &model)
        .map_err(|_| invalid())?;
    let intent = intent_input.to_intent();
    let machine = args.machine_id.unwrap_or(caller.machine_id);
    let remote = machine != caller.machine_id;
    let catalog = Catalog::load(conn, machine, &harness).await?;
    if context.registry.session_info(machine).is_some()
        && !named_capability_present(context.registry, machine)
    {
        return Err(ToolError::new(ToolErrorCode::CapabilityMissing));
    }
    let ChildMode {
        mode,
        wider_than_parent,
    } = resolve_mode(
        &parent.harness,
        parent_mode(&parent.permission_mode, parent.pending_mode.as_deref()),
        &harness,
        args.permission_mode.as_deref(),
        remote,
    )?;
    if conversations::needs_missing_sandbox(&harness, &mode, &catalog.sandbox_unavailable) {
        return Err(ToolError::new(ToolErrorCode::CodexSandboxUnavailable));
    }
    if !catalog.has_mode(&mode) {
        return Err(invalid());
    }
    let preset = resolve_preset(conn, caller.owner_id, args.preset.as_deref()).await?;
    let place = place_for(
        conn,
        parent.id,
        caller.machine_id,
        machine,
        args.workdir.as_deref(),
    )
    .await?;
    let isolated = args.isolated.unwrap_or(false);
    let (workdir, parent_branch) = resolve_workdir(args.workdir.as_deref(), isolated, &place)?;
    if isolated {
        check_isolation(context.registry, machine, &place)?;
    }
    let base = isolated.then(|| args.base.or(parent_branch)).flatten();
    let nudge_arg = args.nudge.unwrap_or(Value::Bool(false));
    let brief = nudge::brief_with_marker(&args.brief, &nudge_arg);
    let named_context =
        named_context_for_machine(conn, context.registry, machine, context.limits.stale_after)
            .await?;
    let request = super::routing::RouteRequest {
        task_type: "__direct".to_owned(),
        level: None,
        parent_harness: parent.harness.clone(),
        parent_mode: parent_mode(&parent.permission_mode, parent.pending_mode.as_deref())
            .to_owned(),
        explicit_mode: Some(mode.clone()),
        workdir: workdir.clone(),
        remote,
    };
    let direct = go_accounts::GoDirectQuery {
        owner_id: caller.owner_id,
        machine_id: machine,
        harness: harness.clone(),
        model,
        effort: args.effort.clone(),
        intent,
        actor: Actor::Delegate {
            can_request_approval: true,
        },
        now: Utc::now(),
        stale: context.routing_stale,
        request,
    };
    let mut savepoint = conn.begin().await?; // db::begin: savepoint
    let result =
        go_accounts::preview_direct_go_route_in_tx(&mut savepoint, &direct, &named_context).await;
    if let Err(error) = savepoint.rollback().await {
        return Err(error.into());
    }
    let preview = result.map_err(map_go_account_error)?;
    let preview_candidates = preview.candidates.clone();
    let (decision, mut pin) = if let Some(approval) = preview.approval_required {
        let effort = approval.decision.effort.clone();
        let pin = PinnedGo::from_parts(
            approval.choice,
            approval.intent,
            approval.basis,
            effort,
            preview.turn_cost,
            true,
        )
        .ok_or_else(|| ToolError::new(ToolErrorCode::Internal))?;
        (approval.decision, pin)
    } else {
        let decision = match preview.decision {
            Ok(decision) => decision,
            Err(super::routing::RouteError::UnknownTask { .. }) => {
                return Err(ToolError::new(ToolErrorCode::TaskTypeUnknown));
            }
            Err(super::routing::RouteError::NoExecutor { considered, reset }) => {
                return Err(ToolError::with_message(
                    ToolErrorCode::NoExecutorAvailable,
                    super::routing::no_executor_message(&considered, reset),
                ));
            }
        };
        let choice = preview
            .selected_choice
            .ok_or_else(|| ToolError::new(ToolErrorCode::NoExecutorAvailable))?;
        let effort = decision.effort.clone();
        let pin = PinnedGo::from_parts(
            choice,
            preview
                .selected_intent
                .unwrap_or_else(|| direct.intent.clone()),
            preview.selected_basis.unwrap_or(SelectionBasis::Explicit),
            effort,
            preview.turn_cost,
            false,
        )
        .ok_or_else(|| ToolError::new(ToolErrorCode::Internal))?;
        (decision, pin)
    };
    pin.stale_ms = Some(context.routing_stale.as_millis() as u64);
    pin.candidates = preview_candidates;
    pin.stamp_permission_in_tx(conn, caller.owner_id).await?;
    Ok((
        SpawnSpec {
            harness: decision.harness,
            model: decision.model,
            effort: decision.effort,
            title: args.title,
            workdir,
            isolated,
            base,
            preset,
            permission_mode: mode,
            brief,
            subscribe: args.subscribe,
            attachment_ids: args.attachment_ids,
            nudge: nudge_arg,
            routing: None,
            watchdog_minutes: args.watchdog_minutes,
            chain_depth,
            wider_than_parent,
            plan_task_id: args.plan_task_id,
            machine_id: remote.then_some(machine),
            admission_generation: remote.then_some(args.admission_generation).flatten(),
            go: Some(pin),
            caller_go_intent,
            caller_go_intent_recorded: true,
        },
        catalog,
    ))
}

pub(crate) async fn validate(
    conn: &mut PgConnection,
    context: &SpawnContext<'_>,
    caller: &Caller,
    parent: &access::Session,
    args: SpawnArgs,
    chain_depth: i32,
) -> Result<(SpawnSpec, Catalog), ToolError> {
    if args.go_intent.is_some() {
        return validate_named_direct(conn, context, caller, parent, args, chain_depth).await;
    }
    let harness = args.harness.clone().ok_or_else(invalid)?;
    let caller_go_intent = args.go_intent.clone();
    // Каталог, режимы и каталоги запуска берутся с машины запуска, а не вызывающего.
    let machine = args.machine_id.unwrap_or(caller.machine_id);
    let remote = machine != caller.machine_id;
    let catalog = Catalog::load(conn, machine, &harness).await?;
    let model = catalog.resolve_model(&harness, args.model.as_deref())?;
    let model_id = model["id"].as_str().unwrap_or_default();
    let provider = model_id
        .split_once('/')
        .map(|(provider, _)| provider)
        .unwrap_or_else(|| canterlot_proto::harness::provider_of(&harness).unwrap_or_default());
    if catalog.auth_required.contains(provider) {
        // Модель ещё в каталоге (воркер держит прошлый список), но вход потерян: вход
        // начинается только из приложения, поэтому подсказка ведёт владельца туда.
        return Err(ToolError::with_message(
            ToolErrorCode::HarnessAuthRequired,
            format!("OpenCode на машине {} потерял вход", catalog.machine_name),
        ));
    }
    let effort = resolve_effort(model, args.effort.as_deref())?;
    let model = model["id"].as_str().unwrap_or_default().to_owned();
    let ChildMode {
        mode,
        wider_than_parent,
    } = resolve_mode(
        &parent.harness,
        parent_mode(&parent.permission_mode, parent.pending_mode.as_deref()),
        &harness,
        args.permission_mode.as_deref(),
        remote,
    )?;
    if conversations::needs_missing_sandbox(&harness, &mode, &catalog.sandbox_unavailable) {
        return Err(ToolError::new(ToolErrorCode::CodexSandboxUnavailable));
    }
    if !catalog.has_mode(&mode) {
        return Err(invalid());
    }
    let preset = resolve_preset(conn, caller.owner_id, args.preset.as_deref()).await?;
    let place = place_for(
        conn,
        parent.id,
        caller.machine_id,
        machine,
        args.workdir.as_deref(),
    )
    .await?;
    let isolated = args.isolated.unwrap_or(false);
    let (workdir, parent_branch) = resolve_workdir(args.workdir.as_deref(), isolated, &place)?;
    if isolated {
        check_isolation(context.registry, machine, &place)?;
    }
    let base = isolated.then(|| args.base.or(parent_branch)).flatten();
    let nudge_arg = args.nudge.unwrap_or(Value::Bool(false));
    let brief = nudge::brief_with_marker(&args.brief, &nudge_arg);
    Ok((
        SpawnSpec {
            harness,
            model,
            effort,
            title: args.title,
            workdir,
            isolated,
            base,
            preset,
            permission_mode: mode,
            brief,
            subscribe: args.subscribe,
            attachment_ids: args.attachment_ids,
            nudge: nudge_arg,
            routing: None,
            watchdog_minutes: args.watchdog_minutes,
            chain_depth,
            wider_than_parent,
            plan_task_id: args.plan_task_id,
            machine_id: remote.then_some(machine),
            admission_generation: remote.then_some(args.admission_generation).flatten(),
            go: None,
            caller_go_intent,
            caller_go_intent_recorded: true,
        },
        catalog,
    ))
}

/// Отказ маршрута: ошибка инструмента или пустой выбор с разбором кандидатов.
pub(crate) enum RouteFailure {
    Tool(ToolError),
    NoExecutor {
        considered: Vec<super::routing::Considered>,
        reset: Option<DateTime<Utc>>,
    },
}

impl From<ToolError> for RouteFailure {
    fn from(error: ToolError) -> Self {
        Self::Tool(error)
    }
}

impl From<sqlx::Error> for RouteFailure {
    fn from(error: sqlx::Error) -> Self {
        Self::Tool(error.into())
    }
}

/// Маршрутизированный запуск: выбор исполнителя по политике владельца (§C1 п. 9).
#[allow(clippy::too_many_arguments)]
/// Явные `preset`, `isolated`, `title`, `workdir`, `base`, `permission_mode`,
/// `nudge` и `watchdog_minutes` важнее политики.
pub(crate) async fn validate_routed(
    conn: &mut PgConnection,
    context: &SpawnContext<'_>,
    caller: &Caller,
    parent: &access::Session,
    args: SpawnArgs,
    route: RouteArg,
    chain_depth: i32,
    now: DateTime<Utc>,
    // «Запустить сейчас»: лимиты и занятость не мешают выбору (белый список и режим — да).
    bypass_queue: bool,
) -> Result<(SpawnSpec, String), RouteFailure> {
    if !context.routing_enabled {
        return Err(RouteFailure::Tool(ToolError::with_message(
            ToolErrorCode::InvalidArguments,
            "Routing is disabled on this hub",
        )));
    }
    let caller_go_intent = args.go_intent.clone();
    let (policy, revision) = super::routing::load_policy(conn, caller.owner_id).await?;
    let task = policy
        .task_types
        .get(&route.task_type)
        .cloned()
        .ok_or_else(|| {
            let mut types: Vec<&str> = policy.task_types.keys().map(String::as_str).collect();
            types.sort_unstable();
            ToolError::with_message(
                ToolErrorCode::TaskTypeUnknown,
                format!(
                    "Unknown task type {:?}. Available: {}",
                    route.task_type,
                    types.join(", ")
                ),
            )
        })?;
    // Кандидаты, каталоги, исключения, лимиты и занятость — по целевой машине и её учётным записям.
    let machine = args.machine_id.unwrap_or(caller.machine_id);
    let remote = machine != caller.machine_id;
    let catalogs = super::routing::load_catalogs(conn, machine).await?;
    let place = place_for(
        conn,
        parent.id,
        caller.machine_id,
        machine,
        args.workdir.as_deref(),
    )
    .await?;
    let workdir = args
        .workdir
        .clone()
        .unwrap_or_else(|| place.workdir.clone());
    let parent_mode_value =
        parent_mode(&parent.permission_mode, parent.pending_mode.as_deref()).to_owned();
    let request = super::routing::RouteRequest {
        task_type: route.task_type.clone(),
        level: route.level.clone(),
        parent_harness: parent.harness.clone(),
        parent_mode: parent_mode_value,
        explicit_mode: args.permission_mode.clone(),
        workdir,
        remote,
    };
    let intents =
        super::routing::candidate_intents(&policy, &route.task_type, args.go_intent.as_ref())
            .map_err(|_| ToolError::new(ToolErrorCode::InvalidArguments))?;
    let any_named = intents
        .iter()
        .any(|intent| !matches!(intent, AccountIntent::Absent));
    if any_named && !args.attachment_ids.is_empty() {
        return Err(RouteFailure::Tool(ToolError::new(
            ToolErrorCode::AttachmentNotAvailable,
        )));
    }
    let mut go_pin = None;
    let mut preview_candidates = Vec::new();
    let mut selected_candidate_index: Option<usize> = None;
    let mut decision = if any_named {
        if context.registry.session_info(machine).is_some()
            && !named_capability_present(context.registry, machine)
        {
            return Err(RouteFailure::Tool(ToolError::new(
                ToolErrorCode::CapabilityMissing,
            )));
        }
        let named_context =
            named_context_for_machine(conn, context.registry, machine, context.limits.stale_after)
                .await?;
        let query = go_accounts::GoRouteQuery {
            owner_id: caller.owner_id,
            machine_id: machine,
            request: request.clone(),
            intents,
            actor: Actor::Delegate {
                can_request_approval: true,
            },
            now,
            stale: context.routing_stale,
            force_busy: Vec::new(),
            schedule_rules: None,
        };
        let mut savepoint = conn.begin().await?; // db::begin: savepoint
        let result = go_accounts::preview_go_route_with_bypass_in_tx(
            &mut savepoint,
            &query,
            &named_context,
            bypass_queue,
        )
        .await;
        if let Err(error) = savepoint.rollback().await {
            return Err(RouteFailure::Tool(error.into()));
        }
        let preview = result.map_err(|error| RouteFailure::Tool(map_go_account_error(error)))?;
        let preview_turn_cost = preview.turn_cost;
        preview_candidates = preview.candidates.clone();
        let preview_candidate_index = preview.selected_candidate_index;
        if let Some(approval) = preview.approval_required {
            selected_candidate_index = Some(approval.candidate_index);
            let effort = approval.decision.effort.clone();
            go_pin = Some(
                PinnedGo::from_parts(
                    approval.choice,
                    approval.intent,
                    approval.basis,
                    effort,
                    preview_turn_cost,
                    true,
                )
                .ok_or_else(|| RouteFailure::Tool(ToolError::new(ToolErrorCode::Internal)))?,
            );
            approval.decision
        } else {
            match preview.decision {
                Ok(decision) => {
                    if let Some(choice) = preview.selected_choice {
                        selected_candidate_index = preview_candidate_index;
                        let intent = preview
                            .selected_intent
                            .unwrap_or_else(|| AccountIntent::Explicit(choice.account.clone()));
                        let basis = preview.selected_basis.unwrap_or(SelectionBasis::Explicit);
                        let effort = decision.effort.clone();
                        go_pin = Some(
                            PinnedGo::from_parts(
                                choice,
                                intent,
                                basis,
                                effort,
                                preview_turn_cost,
                                false,
                            )
                            .ok_or_else(|| {
                                RouteFailure::Tool(ToolError::new(ToolErrorCode::Internal))
                            })?,
                        );
                    }
                    decision
                }
                Err(super::routing::RouteError::UnknownTask { available }) => {
                    return Err(RouteFailure::Tool(ToolError::with_message(
                        ToolErrorCode::TaskTypeUnknown,
                        format!(
                            "Unknown task type {:?}. Available: {}",
                            route.task_type,
                            available.join(", ")
                        ),
                    )));
                }
                Err(super::routing::RouteError::NoExecutor { considered, reset }) => {
                    return Err(RouteFailure::NoExecutor { considered, reset });
                }
            }
        }
    } else {
        let list = whitelist::view(conn, caller.owner_id).await?;
        let quota = super::routing::load_quota_read(conn, caller.owner_id, now).await?;
        let live = if bypass_queue {
            Vec::new()
        } else {
            super::routing::load_live_sessions(conn, caller.owner_id, true, &quota.snapshot).await?
        };
        let exhausted = crate::free_tier::active_in_tx(conn, machine, now).await?;
        // «Запустить сейчас» не смотрит лимиты и занятость, но сбой провайдера по-прежнему
        // уводит к другому кандидату по статусу физического провайдера.
        match super::routing::route_quota(super::routing::QuotaRouteInputs {
            policy: &policy,
            revision,
            whitelist: &list.entries,
            catalogs: &catalogs,
            quota: &quota,
            live: &live,
            force_busy: &[],
            owner_id: caller.owner_id,
            machine_id: machine,
            stale: context.routing_stale,
            now,
            request: &request,
            bypass_limits: bypass_queue,
            exhausted: &exhausted,
            schedule_rules: None,
        }) {
            Ok(decision) => decision,
            Err(super::routing::RouteError::UnknownTask { available }) => {
                return Err(RouteFailure::Tool(ToolError::with_message(
                    ToolErrorCode::TaskTypeUnknown,
                    format!(
                        "Unknown task type {:?}. Available: {}",
                        route.task_type,
                        available.join(", ")
                    ),
                )));
            }
            Err(super::routing::RouteError::NoExecutor { considered, reset }) => {
                return Err(RouteFailure::NoExecutor { considered, reset });
            }
        }
    };
    if let Some(pin) = go_pin.as_mut()
        && any_named
    {
        let Some(index) = selected_candidate_index else {
            return Err(RouteFailure::Tool(ToolError::with_message(
                ToolErrorCode::NoExecutorAvailable,
                "pinned go policy candidate identity is missing",
            )));
        };
        let Some(candidate) = task.candidates.get(index).cloned() else {
            return Err(RouteFailure::Tool(ToolError::with_message(
                ToolErrorCode::NoExecutorAvailable,
                "pinned go policy candidate is no longer present",
            )));
        };
        if candidate.harness != decision.harness || candidate.model != decision.model {
            return Err(RouteFailure::Tool(ToolError::with_message(
                ToolErrorCode::NoExecutorAvailable,
                "selected go candidate does not match route decision",
            )));
        }
        pin.route = Some(go_accounts::PinnedRoute {
            task_type: route.task_type.clone(),
            level: route.level.clone(),
            candidate,
        });
        pin.stale_ms = Some(context.routing_stale.as_millis() as u64);
        pin.candidates = preview_candidates;
    }
    if let Some(pin) = go_pin.as_mut() {
        pin.stamp_permission_in_tx(conn, caller.owner_id).await?;
    }
    let first_model = catalogs
        .get(&decision.harness)
        .and_then(|catalog| catalog.first_model())
        .unwrap_or_default()
        .to_owned();
    let ChildMode {
        mode,
        wider_than_parent,
    } = resolve_mode(
        &parent.harness,
        parent_mode(&parent.permission_mode, parent.pending_mode.as_deref()),
        &decision.harness,
        args.permission_mode.as_deref(),
        remote,
    )?;
    if !catalogs
        .get(&decision.harness)
        .is_some_and(|catalog| catalog.has_mode(&mode))
    {
        return Err(RouteFailure::Tool(invalid()));
    }
    let preset = match args.preset.as_deref() {
        Some(_) => resolve_preset(conn, caller.owner_id, args.preset.as_deref()).await?,
        None => {
            let resolved = super::routing::resolve_policy_preset(
                conn,
                caller.owner_id,
                decision.preset.as_deref(),
            )
            .await?;
            decision.preset = Some(resolved.clone());
            resolved
        }
    };
    let isolated = args.isolated.or(task.isolated).unwrap_or(false);
    let (workdir, parent_branch) = resolve_workdir(args.workdir.as_deref(), isolated, &place)?;
    if isolated {
        check_isolation(context.registry, machine, &place)?;
    }
    let base = isolated.then(|| args.base.or(parent_branch)).flatten();
    let nudge_arg = args.nudge.unwrap_or(decision.nudge.clone());
    let brief = nudge::brief_with_marker(&args.brief, &nudge_arg);
    let watchdog_minutes = args.watchdog_minutes.or(decision.watchdog_minutes);
    decision.nudge = nudge_arg.clone();
    decision.watchdog_minutes = watchdog_minutes;
    let routing_value =
        serde_json::to_value(&decision).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    Ok((
        SpawnSpec {
            harness: decision.harness.clone(),
            model: decision.model.clone(),
            effort: decision.effort.clone(),
            title: args.title,
            workdir,
            isolated,
            base,
            preset,
            permission_mode: mode,
            brief,
            subscribe: args.subscribe,
            attachment_ids: args.attachment_ids,
            nudge: nudge_arg,
            routing: Some(routing_value),
            watchdog_minutes,
            chain_depth,
            wider_than_parent,
            plan_task_id: args.plan_task_id,
            machine_id: remote.then_some(machine),
            admission_generation: remote.then_some(args.admission_generation).flatten(),
            go: go_pin,
            caller_go_intent,
            caller_go_intent_recorded: true,
        },
        first_model,
    ))
}

/// Параметры проверки закреплённой пары из очереди или перед стартом.
pub(crate) struct PinnedCheck<'a> {
    pub(crate) context: &'a SpawnContext<'a>,
    pub(crate) caller: &'a Caller,
    pub(crate) parent: &'a access::Session,
    pub(crate) args: SpawnArgs,
    pub(crate) route: Option<RouteArg>,
    pub(crate) chain_depth: i32,
    pub(crate) now: DateTime<Utc>,
    pub(crate) bypass_queue: bool,
}

/// Повторная проверка закреплённой пары из очереди без нового выбора аккаунта.
/// Мягкий порог снимается только для явного «Запустить сейчас»; права, цена,
/// объявление и известные блокировки проверяются заново.
pub(crate) async fn validate_pinned_go(
    conn: &mut PgConnection,
    check: PinnedCheck<'_>,
    pin: &PinnedGo,
) -> Result<(SpawnSpec, String), RouteFailure> {
    let PinnedCheck {
        context,
        caller,
        parent,
        args,
        route,
        chain_depth,
        now,
        bypass_queue,
    } = check;
    if !args.attachment_ids.is_empty() {
        return Err(RouteFailure::Tool(ToolError::new(
            ToolErrorCode::AttachmentNotAvailable,
        )));
    }
    let caller_go_intent = args.go_intent.clone();
    let machine = args.machine_id.unwrap_or(caller.machine_id);
    if pin.choice.machine_id != machine {
        return Err(RouteFailure::Tool(ToolError::with_message(
            ToolErrorCode::InvalidArguments,
            "pinned go machine mismatch",
        )));
    }
    if !pin
        .permission_epoch_valid_in_tx(&mut *conn, caller.owner_id)
        .await
        .map_err(|error| RouteFailure::Tool(ToolError::from(error)))?
    {
        return Err(RouteFailure::Tool(ToolError::with_message(
            ToolErrorCode::NoExecutorAvailable,
            "go permission was revoked",
        )));
    }
    let remote = machine != caller.machine_id;
    let catalogs = super::routing::load_catalogs(conn, machine).await?;
    let place = place_for(
        conn,
        parent.id,
        caller.machine_id,
        machine,
        args.workdir.as_deref(),
    )
    .await?;
    let workdir = args
        .workdir
        .clone()
        .unwrap_or_else(|| place.workdir.clone());
    let parent_mode_value =
        parent_mode(&parent.permission_mode, parent.pending_mode.as_deref()).to_owned();
    let task = match route.as_ref() {
        Some(route) => {
            let (policy, _) = super::routing::load_policy(conn, caller.owner_id).await?;
            Some((
                policy
                    .task_types
                    .get(&route.task_type)
                    .cloned()
                    .ok_or_else(|| {
                        let mut types: Vec<&str> =
                            policy.task_types.keys().map(String::as_str).collect();
                        types.sort_unstable();
                        RouteFailure::Tool(ToolError::with_message(
                            ToolErrorCode::TaskTypeUnknown,
                            format!(
                                "Unknown task type {:?}. Available: {}",
                                route.task_type,
                                types.join(", ")
                            ),
                        ))
                    })?,
                route.clone(),
            ))
        }
        None => None,
    };
    if let Some(route_arg) = route.as_ref() {
        let Some(saved) = pin.route.as_ref() else {
            return Err(RouteFailure::Tool(ToolError::with_message(
                ToolErrorCode::NoExecutorAvailable,
                "pinned go policy candidate is missing",
            )));
        };
        let Some((saved_task, _)) = task.as_ref() else {
            return Err(RouteFailure::Tool(ToolError::with_message(
                ToolErrorCode::NoExecutorAvailable,
                "pinned go policy task is missing",
            )));
        };
        if saved.task_type != route_arg.task_type
            || !saved_task
                .candidates
                .iter()
                .any(|candidate| candidate == &saved.candidate)
        {
            return Err(RouteFailure::Tool(ToolError::with_message(
                ToolErrorCode::NoExecutorAvailable,
                "pinned go policy candidate is no longer present",
            )));
        }
    } else if pin.route.is_some() {
        return Err(RouteFailure::Tool(ToolError::with_message(
            ToolErrorCode::InvalidArguments,
            "direct pinned go carries a policy candidate",
        )));
    }
    let level = route.as_ref().and_then(|route| route.level.clone());
    let request = super::routing::RouteRequest {
        task_type: task
            .as_ref()
            .zip(route.as_ref())
            .map(|(_, route)| route.task_type.clone())
            .unwrap_or_else(|| "__direct".to_owned()),
        level,
        parent_harness: parent.harness.clone(),
        parent_mode: parent_mode_value,
        explicit_mode: args.permission_mode.clone(),
        workdir,
        remote,
    };
    if context.registry.session_info(machine).is_some()
        && !named_capability_present(context.registry, machine)
    {
        return Err(RouteFailure::Tool(ToolError::new(
            ToolErrorCode::CapabilityMissing,
        )));
    }
    let named_context =
        named_context_for_machine(conn, context.registry, machine, context.limits.stale_after)
            .await?;
    let query = go_accounts::GoRouteQuery {
        owner_id: caller.owner_id,
        machine_id: machine,
        request,
        intents: Vec::new(),
        actor: Actor::Delegate {
            can_request_approval: false,
        },
        now,
        stale: context.routing_stale,
        force_busy: Vec::new(),
        schedule_rules: None,
    };
    let mut validated_pin = pin.clone();
    let preview = go_accounts::assess_pinned_go_in_tx(
        conn,
        go_accounts::PinnedAssessment {
            query: &query,
            choice: &pin.choice,
            intent: &pin.account_intent(),
            effort: &pin.effort,
            approval: pin.approval_use().as_ref(),
            bypass_soft_threshold: bypass_queue,
            context: &named_context,
        },
    )
    .await
    .map_err(|error| RouteFailure::Tool(map_go_account_error(error)))?;
    validated_pin.turn_cost = preview.turn_cost;
    validated_pin.bypass_soft_threshold = bypass_queue;
    validated_pin.stale_ms = Some(context.routing_stale.as_millis() as u64);
    validated_pin.candidates = preview.candidates;
    let mut decision = match preview.decision {
        Ok(decision) => decision,
        Err(super::routing::RouteError::UnknownTask { available }) => {
            return Err(RouteFailure::Tool(ToolError::with_message(
                ToolErrorCode::TaskTypeUnknown,
                format!("Unknown task type for pinned go: {available:?}"),
            )));
        }
        Err(super::routing::RouteError::NoExecutor { considered, reset }) => {
            return Err(RouteFailure::NoExecutor { considered, reset });
        }
    };
    if let Some((task, route)) = &task {
        decision.task_type = route.task_type.clone();
        decision.level = route.level.clone();
        let Some(saved) = pin.route.as_ref() else {
            return Err(RouteFailure::Tool(ToolError::with_message(
                ToolErrorCode::NoExecutorAvailable,
                "pinned go policy candidate is missing",
            )));
        };
        let candidate = &saved.candidate;
        if candidate.harness != decision.harness || candidate.model != decision.model {
            return Err(RouteFailure::Tool(ToolError::with_message(
                ToolErrorCode::NoExecutorAvailable,
                "pinned go policy candidate does not match decision",
            )));
        }
        decision.preset = candidate.preset.clone().or_else(|| task.preset.clone());
        decision.nudge = candidate.nudge.clone().unwrap_or(Value::Bool(false));
        decision.watchdog_minutes = candidate.watchdog_minutes;
        decision.expected_minutes = task.expected_minutes;
    }
    let first_model = catalogs
        .get(&decision.harness)
        .and_then(|catalog| catalog.first_model())
        .unwrap_or_default()
        .to_owned();
    let ChildMode {
        mode,
        wider_than_parent,
    } = resolve_mode(
        &parent.harness,
        parent_mode(&parent.permission_mode, parent.pending_mode.as_deref()),
        &decision.harness,
        args.permission_mode.as_deref(),
        remote,
    )?;
    if !catalogs
        .get(&decision.harness)
        .is_some_and(|catalog| catalog.has_mode(&mode))
    {
        return Err(RouteFailure::Tool(invalid()));
    }
    let preset = if route.is_some() {
        match args.preset.as_deref() {
            Some(_) => resolve_preset(conn, caller.owner_id, args.preset.as_deref()).await?,
            None => {
                let resolved = super::routing::resolve_policy_preset(
                    conn,
                    caller.owner_id,
                    decision.preset.as_deref(),
                )
                .await?;
                decision.preset = Some(resolved.clone());
                resolved
            }
        }
    } else {
        resolve_preset(conn, caller.owner_id, args.preset.as_deref()).await?
    };
    let isolated = args
        .isolated
        .or_else(|| task.as_ref().map(|(task, _)| task.isolated).unwrap_or(None))
        .unwrap_or(false);
    let (workdir, parent_branch) = resolve_workdir(args.workdir.as_deref(), isolated, &place)?;
    if isolated {
        check_isolation(context.registry, machine, &place)?;
    }
    let base = isolated.then(|| args.base.or(parent_branch)).flatten();
    let nudge_arg = args.nudge.unwrap_or_else(|| decision.nudge.clone());
    let brief = nudge::brief_with_marker(&args.brief, &nudge_arg);
    let watchdog_minutes = args.watchdog_minutes.or(decision.watchdog_minutes);
    decision.nudge = nudge_arg.clone();
    decision.watchdog_minutes = watchdog_minutes;
    let routing_value = if route.is_some() {
        Some(
            serde_json::to_value(&decision)
                .map_err(|_| RouteFailure::Tool(ToolError::new(ToolErrorCode::Internal)))?,
        )
    } else {
        None
    };
    Ok((
        SpawnSpec {
            harness: decision.harness.clone(),
            model: decision.model.clone(),
            effort: pin.effort.clone(),
            title: args.title,
            workdir,
            isolated,
            base,
            preset,
            permission_mode: mode,
            brief,
            subscribe: args.subscribe,
            attachment_ids: args.attachment_ids,
            nudge: nudge_arg,
            routing: routing_value,
            watchdog_minutes,
            chain_depth,
            wider_than_parent,
            plan_task_id: args.plan_task_id,
            machine_id: remote.then_some(machine),
            admission_generation: remote.then_some(args.admission_generation).flatten(),
            go: Some(validated_pin),
            caller_go_intent,
            caller_go_intent_recorded: true,
        },
        first_model,
    ))
}

pub(crate) struct Started {
    pub(crate) session_id: Uuid,
    pub(crate) title: String,
    pub(crate) worktree: Option<Value>,
    /// Исход связи с задачей плана, если запуск её называл.
    pub(crate) plan: Option<super::plan::LinkOutcome>,
    /// Назначенная публичная пара Go; пусто у прежнего пути.
    pub(crate) go_account: Option<String>,
    /// Воркер уже подтвердил старт именованной пары.
    pub(crate) go_confirmed: bool,
}

/// Всё для создания сессии: и у инструмента, и у задания после решения владельца.
pub(crate) struct Launch<'a> {
    pub(crate) registry: &'a Registry,
    pub(crate) owner: Uuid,
    pub(crate) machine: Uuid,
    pub(crate) parent: &'a access::Session,
    pub(crate) spec: &'a SpawnSpec,
    pub(crate) key: String,
    pub(crate) correlation_id: Uuid,
    pub(crate) limits: LimitsConfig,
}

/// Родитель без домена памяти не видит собственных потомков (разговор без домена не равен
/// даже другому такому же), поэтому делегатов он не запускает: ни сессии, ни подписки.
pub(crate) fn check_parent_domain(parent: &access::Session) -> Result<(), ToolError> {
    if parent.memory_domain.is_none() {
        return Err(ToolError::with_message(
            ToolErrorCode::DomainMismatch,
            "сессия без домена памяти не может запускать делегатов",
        ));
    }
    Ok(())
}

pub(crate) enum StartChildError {
    Busy,
    Tool(ToolError),
}

impl From<ToolError> for StartChildError {
    fn from(error: ToolError) -> Self {
        Self::Tool(error)
    }
}

impl From<sqlx::Error> for StartChildError {
    fn from(error: sqlx::Error) -> Self {
        Self::Tool(ToolError::from(error))
    }
}

/// Захватить строки целевых пар запуска в отсортированном порядке до очереди
/// родителя. Новые строки пар создаются здесь; под очередью только повторная
/// неблокирующая проверка уже взятой строки.
pub(crate) async fn prelock_launch_pairs_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    targets: &[(Uuid, String, String)],
) -> Result<BTreeSet<(String, String)>, sqlx::Error> {
    let mut pairs = BTreeSet::new();
    if targets.is_empty() {
        return Ok(pairs);
    }
    let snapshot = crate::quota_snapshot::load_snapshot_in_tx(&mut *conn, owner).await?;
    for (machine, harness, model) in targets {
        let delivery = crate::limits_exemption::resolve_command_from_snapshot(
            &snapshot, owner, *machine, harness, model, true,
        );
        match &delivery.identity {
            crate::quota_identity::QuotaIdentity::Subscription { pair, .. } => {
                pairs.insert((pair.subscription.clone(), pair.account.clone()));
            }
            crate::quota_identity::QuotaIdentity::LegacyUnknown { .. } => {
                if let Some(provider) = canterlot_proto::harness::provider_of(harness) {
                    pairs.insert((provider.to_owned(), delivery.account.clone()));
                }
            }
            _ => {}
        }
    }
    for (provider, account) in &pairs {
        crate::limits::share_provider(conn, provider, account).await?;
    }
    Ok(pairs)
}

pub(crate) async fn start_child(
    conn: &mut PgConnection,
    launch: Launch<'_>,
    publish_attributes: bool,
    prelocked: &BTreeSet<(String, String)>,
) -> Result<Started, StartChildError> {
    check_parent_domain(launch.parent)?;
    let Launch {
        registry,
        owner,
        machine,
        parent,
        spec,
        key,
        correlation_id,
        limits,
    } = launch;
    // Единственная точка допуска удалённого запуска: после коммита запуска выключатель уже
    // не отзовёт стартовую команду, а до него — отказывает. Владелец заблокирован раньше.
    if spec.machine_id.is_some() {
        admit_remote_in_tx(
            conn,
            owner,
            machine,
            Some(spec.admission_generation.unwrap_or(0)),
        )
        .await?;
    }
    let brief = vec![ContentBlock::Text {
        text: spec.brief.clone(),
    }];
    // Делегат наследует «кранч» родителя на момент создания, а не постановки в очередь:
    // правка родителя, пока запуск ждал, должна дойти до ребёнка.
    let (crunch_enabled, crunch_resume_text): (bool, Option<String>) =
        sqlx::query_as("select crunch_enabled,crunch_resume_text from conversations where id=$1")
            .bind(parent.id)
            .fetch_one(&mut *conn)
            .await?;
    let from = parent.sender();
    let template = NewConversation {
        owner_id: owner,
        machine_id: machine,
        harness: spec.harness.clone(),
        workdir: spec.workdir.clone(),
        model: spec.model.clone(),
        effort: spec.effort.clone(),
        permission_mode: Some(spec.permission_mode.clone()),
        instruction_profile: Some(spec.preset.clone()),
        title: spec.title.clone(),
        color: None,
        group_ids: Vec::new(),
        crunch: CrunchSetting {
            enabled: crunch_enabled,
            resume_text: crunch_resume_text,
        },
        start: true,
        resume_native_id: None,
        parent: Some(ParentLink {
            id: parent.id,
            spawn_depth: parent.spawn_depth + 1,
        }),
        worktree_source: spec.isolated.then(|| WorktreeSource {
            base: spec.base.clone().unwrap_or_else(|| DEFAULT_BASE.to_owned()),
        }),
        branch_from: None,
        canonical_workdir: false,
    };
    let (created, go_account, go_confirmed) = if let Some(go) = spec.go.as_ref() {
        if !named_capability_present(registry, machine) {
            return Err(StartChildError::Tool(ToolError::new(
                ToolErrorCode::CapabilityMissing,
            )));
        }
        if !go
            .permission_epoch_valid_in_tx(&mut *conn, owner)
            .await
            .map_err(|error| StartChildError::Tool(ToolError::from(error)))?
        {
            return Err(StartChildError::Tool(ToolError::with_message(
                ToolErrorCode::NoExecutorAvailable,
                "go permission was revoked",
            )));
        }
        let named_context = named_context_for_machine(conn, registry, machine, limits.stale_after)
            .await
            .map_err(StartChildError::Tool)?;
        let initial = go_accounts::InitialGoInput {
            idempotency_key: key.clone(),
            content: vec![ContentBlock::Text {
                text: origin::spawn_text(&from, None, &spec.brief),
            }],
            received_at: Utc::now(),
            origin: Some(origin::spawn_origin(&from, spec.chain_depth + 1)),
        };
        let placed = go_accounts::place_pinned_chat_for_route_in_tx(
            conn,
            go_accounts::PlacePinnedGoChatRequest {
                owner_id: owner,
                machine_id: machine,
                choice: go.choice.clone(),
                intent: go.account_intent(),
                basis: go.basis.clone(),
                effort: go.effort.clone(),
                actor: Actor::Delegate {
                    can_request_approval: true,
                },
                origin: crate::go_policy::NamedPolicyOrigin::NewChat,
                approval: go.approval_use(),
                template,
                initial,
                limits: limits.clone(),
                registry,
                correlation_id,
                context: &named_context,
                turn_cost: go.turn_cost,
                candidates: go.candidates.clone(),
            },
            go.route.as_ref(),
            go.bypass_soft_threshold,
            go.stale_ms.map(std::time::Duration::from_millis),
        )
        .await
        .map_err(|error| match error {
            go_accounts::GoAccountError::Db(error) => StartChildError::Tool(error.into()),
            other => StartChildError::Tool(map_go_account_error(other)),
        })?;
        (placed.created, Some(go.choice.account.clone()), false)
    } else {
        let created = match conversations::create_prelocked_in_tx(
            conn,
            template,
            limits.clone(),
            correlation_id,
            registry,
            None,
            prelocked,
        )
        .await
        {
            Ok(created) => created,
            Err(CreateError::Db(sqlx::Error::Protocol(message)))
                if message.as_str() == conversations::LAUNCH_PAIR_BUSY =>
            {
                return Err(StartChildError::Busy);
            }
            Err(error) => return Err(StartChildError::Tool(create_error(error))),
        };
        let child = created.conversation_id;
        let worktree_value: Option<Value> =
            sqlx::query_scalar("select worktree from conversations where id=$1")
                .bind(child)
                .fetch_one(&mut *conn)
                .await?;
        let branch = worktree_value
            .as_ref()
            .and_then(|worktree| worktree["branch"].as_str());
        let request = SubmitInput {
            owner_id: owner,
            conversation_id: child,
            idempotency_key: key,
            content: vec![ContentBlock::Text {
                text: origin::spawn_text(&from, branch, &spec.brief),
            }],
            received_at: Utc::now(),
            correlation_id,
            origin: Some(origin::spawn_origin(&from, spec.chain_depth + 1)),
        };
        if spec.attachment_ids.is_empty() {
            submit_input_in_tx(conn, &request).await
        } else {
            submit_forwarded_message_input_in_tx(
                conn,
                &request,
                &spec.attachment_ids,
                None,
                parent.id,
            )
            .await
        }
        .map_err(send::submit_error)?;
        (created, None, false)
    };
    let child = created.conversation_id;
    if spec.caller_go_intent_recorded {
        let caller_intent = serde_json::to_value(&spec.caller_go_intent)
            .map_err(|_| StartChildError::Tool(ToolError::new(ToolErrorCode::Internal)))?;
        sqlx::query("update conversations set spawn_caller_go_intent=$2 where id=$1")
            .bind(child)
            .bind(caller_intent)
            .execute(&mut *conn)
            .await?;
    }
    if conversations::auto_title_in_tx(conn, owner, child, &brief).await? && publish_attributes {
        conversations::emit_attributes(conn, owner, child, correlation_id).await?;
    }
    let (title, worktree): (String, Option<Value>) =
        sqlx::query_as("select title,worktree from conversations where id=$1")
            .bind(child)
            .fetch_one(&mut *conn)
            .await?;
    if spec.subscribe {
        subs::subscribe_in_tx(conn, owner, parent.id, child, spec.chain_depth).await?;
    }
    crate::session_tools::nudge::set_for_child_in_tx(
        conn,
        owner,
        parent,
        child,
        &spec.nudge,
        Utc::now(),
    )
    .await?;
    if let Some(routing) = &spec.routing {
        sqlx::query("update conversations set routing=$2 where id=$1")
            .bind(child)
            .bind(routing)
            .execute(&mut *conn)
            .await?;
    }
    if let Some(minutes) = spec.watchdog_minutes {
        super::alarms::arm_watchdog_in_tx(
            conn,
            owner,
            parent.id,
            child,
            minutes,
            spec.chain_depth,
            correlation_id,
            Utc::now(),
        )
        .await?;
    }
    // Последний оператор: строки плана берутся после всех остальных блокировок.
    let plan = match spec.plan_task_id {
        Some(task) => {
            Some(super::plan::link_child_in_tx(conn, parent.id, child, task, correlation_id).await?)
        }
        None => None,
    };
    Ok(Started {
        session_id: child,
        title,
        worktree,
        plan,
        go_account,
        go_confirmed,
    })
}

fn started_answer(
    id: Uuid,
    model: &str,
    mode: &str,
    worktree: Option<&Value>,
    subscribed: bool,
    machine_name: Option<&str>,
    go: Option<(&str, bool)>,
) -> Value {
    let mut answer = json!({
        "status": "started",
        "session_id": id,
        "model": model,
        "permission_mode": mode,
        "subscribed": subscribed,
        "hint": if subscribed { HINT_STARTED } else { HINT_NOT_SUBSCRIBED },
    });
    if let Some(worktree) = worktree {
        answer["worktree"] = json!({"branch": worktree["branch"], "path": worktree["path"]});
    }
    // Имя машины — только у запуска на другой: ответ о своей остаётся прежним.
    if let Some(name) = machine_name {
        answer["machine_name"] = json!(name);
    }
    if let Some((account, confirmed)) = go {
        answer["go_account"] = json!(account);
        answer["go_confirmed"] = json!(confirmed);
    }
    answer
}

async fn machine_name(conn: &mut PgConnection, machine: Uuid) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("select name from machines where id=$1")
        .bind(machine)
        .fetch_one(conn)
        .await
}

fn pending_answer(request_id: Uuid, model: &str, go_account: Option<&str>) -> Value {
    let mut answer = json!({
        "status": "pending_approval",
        "request_id": request_id,
        "model": model,
        "hint": HINT_PENDING,
    });
    if let Some(account) = go_account {
        answer["go_account"] = json!(account);
        answer["go_confirmed"] = json!(false);
    }
    answer
}

fn input_key(caller: &Caller) -> String {
    format!("agent:{}", caller.call_id)
}

fn native_request_id(caller: &Caller) -> String {
    format!("spawn:{}", caller.call_id)
}

/// Ребёнок уже прошедшего вызова: из него берётся и машина, где он живёт.
#[derive(sqlx::FromRow)]
struct ReplayedChild {
    id: Uuid,
    model: String,
    permission_mode: String,
    worktree: Option<Value>,
    subscribed: bool,
    machine_id: Uuid,
    machine_name: String,
    go_account: Option<String>,
    go_intent: Option<String>,
    caller_go_intent: Option<Value>,
}

#[derive(sqlx::FromRow)]
struct PendingReplayRow {
    id: Uuid,
    model: Option<String>,
    account: Option<String>,
    kind: Option<String>,
    caller_recorded: bool,
    caller_kind: Option<String>,
    caller_account: Option<String>,
}

fn replay_conflict() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::InvalidArguments,
        "spawn retry has a different go_intent; use a new call to change account selection",
    )
}

fn recorded_intent_from_columns(
    recorded: bool,
    kind: Option<&str>,
    account: Option<&str>,
) -> Result<Option<Option<GoIntentInput>>, ToolError> {
    if !recorded {
        return Ok(None);
    }
    match kind {
        None => Ok(Some(None)),
        Some("explicit") => {
            let account = account.ok_or_else(replay_conflict)?;
            let intent = GoIntentInput {
                kind: GoIntentKind::Explicit,
                account: Some(account.to_owned()),
            };
            intent.validate_shape().map_err(|_| replay_conflict())?;
            Ok(Some(Some(intent)))
        }
        Some("auto") => {
            if account.is_some() {
                return Err(replay_conflict());
            }
            Ok(Some(Some(GoIntentInput::auto())))
        }
        Some(_) => Err(replay_conflict()),
    }
}

fn recorded_intent_from_value(
    value: Option<Value>,
) -> Result<Option<Option<GoIntentInput>>, ToolError> {
    match value {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => {
            let intent: GoIntentInput =
                serde_json::from_value(value).map_err(|_| replay_conflict())?;
            intent.validate_shape().map_err(|_| replay_conflict())?;
            Ok(Some(Some(intent)))
        }
    }
}

fn resolved_intent_conflict(
    requested: &GoIntentInput,
    resolved_kind: Option<&str>,
    resolved_account: Option<&str>,
) -> bool {
    match requested.kind {
        GoIntentKind::Explicit => {
            resolved_kind != Some("explicit") || requested.account.as_deref() != resolved_account
        }
        GoIntentKind::Auto => resolved_kind != Some("auto"),
    }
}

fn replay_intent_conflict(
    requested: &Option<GoIntentInput>,
    recorded_caller: Option<Option<GoIntentInput>>,
    resolved_kind: Option<&str>,
    resolved_account: Option<&str>,
) -> bool {
    match recorded_caller {
        Some(stored) => stored != *requested,
        None => match requested {
            // У старых записей исходное поле не сохранялось: отсутствие в повторе
            // не меняет уже выбранную цель, но явное другое намерение отклоняется.
            None => false,
            Some(requested) => resolved_intent_conflict(requested, resolved_kind, resolved_account),
        },
    }
}

/// Этот вызов уже прошёл: повтор транспорта получает тот же ответ, вторая сессия не создаётся.
async fn replayed(
    conn: &mut PgConnection,
    caller: &Caller,
    guards: &crate::config::GuardsConfig,
    requested: &Option<GoIntentInput>,
    attachments_present: bool,
) -> Result<Option<Value>, ToolError> {
    // Машина ребёнка читается из него самого: ответ повтора не зависит от аргументов.
    let child: Option<ReplayedChild> = sqlx::query_as(
        "select c.id,c.model,c.permission_mode,c.worktree,exists(
               select 1 from session_subscriptions s
               where s.subscriber_id=$3 and s.target_id=c.id and s.closed_at is null) subscribed,
               c.machine_id,m.name machine_name,
               (select b.account from go_chat_bindings b where b.conversation_id=c.id) go_account,
               (select p.intent
                  from go_command_policies p
                  join go_command_bindings cb on cb.command_id=p.command_id
                 where cb.conversation_id=c.id and cb.kind='go_start'
                 order by p.created_at limit 1) go_intent,
               c.spawn_caller_go_intent as caller_go_intent
             from inputs i join conversations c on c.id=i.conversation_id
             join machines m on m.id=c.machine_id
             where i.owner_id=$1 and i.idempotency_key=$2 and c.parent_conversation_id=$3",
    )
    .bind(caller.owner_id)
    .bind(input_key(caller))
    .bind(caller.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(child) = child {
        if attachments_present && child.go_account.is_some() {
            return Err(ToolError::new(ToolErrorCode::AttachmentNotAvailable));
        }
        let recorded = recorded_intent_from_value(child.caller_go_intent.clone())?;
        if replay_intent_conflict(
            requested,
            recorded,
            child.go_intent.as_deref(),
            child.go_account.as_deref(),
        ) {
            return Err(replay_conflict());
        }
        let remote_name =
            (child.machine_id != caller.machine_id).then_some(child.machine_name.as_str());
        let go_confirmed = sqlx::query_scalar(
            "select exists(
               select 1 from go_execution_bindings eb
                 join executions e on e.id=eb.execution_id and e.conversation_id=eb.conversation_id
                 join commands cmd on cmd.conversation_id=eb.conversation_id
                   and cmd.execution_id=e.id and cmd.execution_generation=e.generation
                   and cmd.kind='go_start' and cmd.delivery_state='completed'
                   and cmd.result->>'started'='true'
                 join go_chat_bindings b on b.conversation_id=eb.conversation_id
                where eb.conversation_id=$1 and eb.execution_generation=e.generation
                  and eb.machine_id=b.machine_id and eb.harness=b.harness
                  and eb.account=b.account and eb.profile_id=b.profile_id
                  and eb.binding_revision=b.current_binding_revision
                  and e.state in ('running','stopping'))",
        )
        .bind(child.id)
        .fetch_one(&mut *conn)
        .await?;
        let mut answer = started_answer(
            child.id,
            &child.model,
            &child.permission_mode,
            child.worktree.as_ref(),
            child.subscribed,
            remote_name,
            child
                .go_account
                .as_deref()
                .map(|account| (account, go_confirmed)),
        );
        let verdict = guard::check_in_tx(
            conn,
            caller.owner_id,
            child.machine_id,
            Some(caller.conversation_id),
            guards,
            Utc::now(),
        )
        .await?;
        if verdict.stale {
            answer["machine_metrics"] = serde_json::json!("stale");
        }
        return Ok(Some(answer));
    }
    let request: Option<PendingReplayRow> = sqlx::query_as(
        "select id, request_payload->>'model' model,
                request_payload #>> '{go,choice,account}' account,
                request_payload #>> '{go,intent,kind}' kind,
                coalesce((request_payload->>'caller_go_intent_recorded')::bool, false)
                  caller_recorded,
                request_payload #>> '{caller_go_intent,kind}' caller_kind,
                request_payload #>> '{caller_go_intent,account}' caller_account
           from requests
         where conversation_id=$1 and native_request_id=$2",
    )
    .bind(caller.conversation_id)
    .bind(native_request_id(caller))
    .fetch_optional(conn)
    .await?;
    if let Some(row) = request {
        if attachments_present && row.account.is_some() {
            return Err(ToolError::new(ToolErrorCode::AttachmentNotAvailable));
        }
        let recorded = recorded_intent_from_columns(
            row.caller_recorded,
            row.caller_kind.as_deref(),
            row.caller_account.as_deref(),
        )?;
        if replay_intent_conflict(
            requested,
            recorded,
            row.kind.as_deref(),
            row.account.as_deref(),
        ) {
            return Err(replay_conflict());
        }
        return Ok(Some(pending_answer(
            row.id,
            row.model.as_deref().unwrap_or_default(),
            row.account.as_deref(),
        )));
    }
    Ok(None)
}

/// Как `request_opened` из журнала, но без удержания очереди: ход родителя идёт дальше (D14).
async fn open_card(
    conn: &mut PgConnection,
    caller: &Caller,
    mut spec: SpawnSpec,
) -> Result<Uuid, ToolError> {
    send::lock_queue(conn, caller.conversation_id).await?;
    // Под очередью: закрытие запросов закончившегося исполнения этот запрос не пропустит.
    let generation: Option<i64> = sqlx::query_scalar(
        "select generation from executions
         where id=$1 and conversation_id=$2 and state not in ('stopped','failed','owner_lost')",
    )
    .bind(caller.execution_id)
    .bind(caller.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let generation = generation.ok_or_else(|| ToolError::new(ToolErrorCode::ConversationClosed))?;
    let id = Uuid::now_v7();
    if let Some(go) = spec.go.as_mut()
        && go.needs_explicit_approval
        && go.explicit_approval.is_none()
    {
        let operation_key = format!("spawn:{id}");
        let request = go_policy::ExplicitApprovalRequest {
            requester_conversation_id: caller.conversation_id,
            operation_key: operation_key.clone(),
            target_conversation_id: None,
        };
        let approval = go_policy::request_explicit_approval_in_tx(
            conn,
            caller.owner_id,
            &request,
            &go.choice,
            Utc::now(),
        )
        .await
        .map_err(go_policy_tool_error)?;
        go.explicit_approval = Some(PinnedGoApproval {
            approval_id: approval.approval_id,
            requester_conversation_id: caller.conversation_id,
            operation_key,
        });
    }
    let payload =
        serde_json::to_value(&spec).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    requests::create_request_in_tx(
        conn,
        &requests::NewRequest {
            id,
            conversation_id: caller.conversation_id,
            execution_id: caller.execution_id,
            generation,
            kind: RequestKind::SpawnApproval,
            native_request_id: native_request_id(caller),
            request_payload: payload.clone(),
            expires_at: None,
        },
    )
    .await?;
    let event = events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: caller.conversation_id,
            },
            kind: "request_opened",
            conversation_id: Some(caller.conversation_id),
            execution_id: Some(caller.execution_id),
            payload: json!({
                "request_id": id,
                "kind": RequestKind::SpawnApproval.as_str(),
                "payload": payload,
            }),
            correlation_id: caller.call_id,
        },
    )
    .await?;
    sqlx::query("update requests set created_seq=$2 where id=$1")
        .bind(id)
        .bind(event.scope_seq)
        .execute(&mut *conn)
        .await?;
    crate::notify::on_request_opened_in_tx(conn, caller.conversation_id, id).await?;
    Ok(id)
}

async fn prelock_direct_spawn_if_starting(
    conn: &mut PgConnection,
    context: &ToolContext,
    caller: &Caller,
    args: &SpawnArgs,
) -> Result<BTreeSet<(String, String)>, sqlx::Error> {
    if spawn_queue::find_by_call(conn, caller.owner_id, caller.call_id)
        .await?
        .is_some()
        || spawn_queue::parent_stopped_in_tx(conn, caller.conversation_id).await?
    {
        return Ok(BTreeSet::new());
    }
    let Ok(parent) = access::caller_in_tx(conn, caller.owner_id, caller.conversation_id).await
    else {
        return Ok(BTreeSet::new());
    };
    if check_parent_domain(&parent).is_err()
        || parent.spawn_depth >= context.config.max_spawn_depth as i32
    {
        return Ok(BTreeSet::new());
    }
    let mut prepared = args.clone();
    let Ok(machine) = resolve_machine(conn, caller, prepared.machine.as_deref()).await else {
        return Ok(BTreeSet::new());
    };
    if machine.is_some() && refuse_runner(conn, machine).await.is_err() {
        return Ok(BTreeSet::new());
    }
    prepared.machine_id = machine;
    let target_machine = prepared.machine_id.unwrap_or(caller.machine_id);
    let mut named_potential = prepared.go_intent.is_some();
    if !named_potential
        && let Some(route) = prepared.route.as_ref()
        && let Ok((policy, _)) = super::routing::load_policy(conn, caller.owner_id).await
    {
        named_potential = super::routing::task_uses_named_intent(
            &policy,
            &route.task_type,
            prepared.go_intent.as_ref(),
        );
    }
    if named_potential {
        go_accounts::prelock_machine_accounts_in_tx(conn, caller.owner_id, target_machine, &[])
            .await?;
    }
    let Ok(depth) = access::current_depth(conn, parent.id).await else {
        return Ok(BTreeSet::new());
    };
    if access::check_depth(&context.config, depth + 1).is_err() {
        return Ok(BTreeSet::new());
    }
    let now = Utc::now();
    let spawn_context = SpawnContext::of(context);
    let candidate = match prepared.route.clone() {
        Some(route) => {
            match validate_routed(
                conn,
                &spawn_context,
                caller,
                &parent,
                prepared.clone(),
                route,
                depth,
                now,
                false,
            )
            .await
            {
                Ok((spec, first_model)) => Some((spec, first_model)),
                Err(_) => None,
            }
        }
        None => match validate(conn, &spawn_context, caller, &parent, prepared, depth).await {
            Ok((spec, catalog)) => {
                Some((spec, catalog.first_model().unwrap_or_default().to_owned()))
            }
            Err(_) => None,
        },
    };
    let Some((spec, first_model)) = candidate else {
        return Ok(BTreeSet::new());
    };
    let list = whitelist::view(conn, caller.owner_id).await?;
    let needs_card = spec.wider_than_parent
        || !whitelist::allows(&list.entries, &spec.harness, &spec.model, &first_model)
        || spec
            .go
            .as_ref()
            .is_some_and(|go| go.needs_explicit_approval);
    if needs_card {
        return Ok(BTreeSet::new());
    }
    if spec.go.is_some() {
        return Ok(BTreeSet::new());
    }
    let rate = access::rate_state(conn, &context.config, parent.id, now).await?;
    if rate.blocked {
        return Ok(BTreeSet::new());
    }
    let target = spec.launch_machine(caller.machine_id);
    if spawn_queue::remote_block(&context.registry, target, spec.machine_id).is_some() {
        return Ok(BTreeSet::new());
    }
    let guard = guard::check_in_tx(
        conn,
        caller.owner_id,
        target,
        Some(caller.conversation_id),
        &context.guards,
        now,
    )
    .await?;
    if guard.blocked() {
        return Ok(BTreeSet::new());
    }
    let retry_at = now
        + chrono::TimeDelta::from_std(context.spawn_queue.retry_delay)
            .unwrap_or_else(|_| chrono::TimeDelta::seconds(60));
    if spawn_queue::child_block(conn, &context.config, parent.id, now, retry_at)
        .await?
        .is_some()
    {
        return Ok(BTreeSet::new());
    }
    prelock_launch_pairs_in_tx(
        conn,
        caller.owner_id,
        &[(target, spec.harness.clone(), spec.model.clone())],
    )
    .await
}

pub async fn spawn(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    spawn_impl(context, caller, arguments, None).await
}

pub(crate) async fn authenticated_spawn(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
    runtime: native::Runtime,
) -> Result<Value, ToolError> {
    let context = context.clone();
    let caller = *caller;
    // Отмена RPC не отбирает билет у транзакции, которая уже фиксируется.
    tokio::spawn(async move { spawn_impl(&context, &caller, arguments, Some(runtime)).await })
        .await
        .map_err(|_| ToolError::new(ToolErrorCode::Internal))?
}

async fn spawn_impl(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
    native: Option<native::Runtime>,
) -> Result<Value, ToolError> {
    let mut arguments = normalise_route(arguments)?;
    let auto = native::take_auto(&mut arguments)?;
    if auto && !native.is_some_and(|runtime| runtime.release.go_native_execution()) {
        return Err(ToolError::new(ToolErrorCode::CapabilityMissing));
    }
    let mut template: SpawnArgs = parse_arguments("session_spawn", arguments)?;
    template.native_auto = auto;
    check_arguments(&template)?;
    let attachments_present = !template.attachment_ids.is_empty();
    'attempt: loop {
        let mut args = template.clone();
        let mut tx = crate::db::begin(&context.pool).await?;
        send::lock_sender(&mut tx, caller.conversation_id).await?;
        if let Some(runtime) = native
            && let Some(answer) =
                native::replay(&mut tx, &context.registry, caller, &template, runtime).await?
        {
            // Повтор может окончательно удержать задание, потерявшее исходную связь.
            tx.commit().await?;
            return Ok(answer);
        }
        if let Some(answer) = replayed(
            &mut tx,
            caller,
            &context.guards,
            &args.go_intent,
            attachments_present,
        )
        .await?
        {
            if auto {
                return Err(replay_conflict());
            }
            return Ok(answer);
        }
        // Владелец раньше строки разговора: тот же порядок у удаления и создания.
        conversations::lock_owner(&mut tx, caller.owner_id).await?;
        if let Some(runtime) = native
            && let Some(launch) =
                Box::pin(native::prepare(&mut tx, context, caller, &args, runtime)).await?
        {
            return launch.commit(tx, context, runtime).await;
        }
        if auto {
            return Err(replay_conflict());
        }
        // Строка пары запуска раньше очереди родителя: встречный путь SJ держит
        // пару и идёт в ту же очередь, поэтому ждать её под очередью нельзя.
        let prelocked = prelock_direct_spawn_if_starting(&mut tx, context, caller, &args).await?;
        // Очередь родителя: остановка и постановка идут через одну блокировку.
        send::lock_queue(&mut tx, caller.conversation_id).await?;
        // Повтор вызова, который уже встал в очередь, отвечает тем же элементом.
        if let Some(row) =
            spawn_queue::find_by_call(&mut tx, caller.owner_id, caller.call_id).await?
        {
            let queued = serde_json::from_value::<spawn_queue::QueuedSpawn>(row.spec.clone()).ok();
            if attachments_present
                && queued
                    .as_ref()
                    .is_some_and(|queued| queued.resolved_go.is_some())
            {
                return Err(ToolError::new(ToolErrorCode::AttachmentNotAvailable));
            }
            let stored_intent = queued.and_then(|queued| queued.args.go_intent);
            if stored_intent != args.go_intent {
                return Err(ToolError::with_message(
                    ToolErrorCode::InvalidArguments,
                    "spawn retry has a different go_intent; use a new call to change account selection",
                ));
            }
            let answer = spawn_queue::answer_replay(&mut tx, &row).await?;
            tx.commit().await?;
            return Ok(answer);
        }
        if spawn_queue::parent_stopped_in_tx(&mut tx, caller.conversation_id).await? {
            return Err(ToolError::new(ToolErrorCode::ConversationClosed));
        }
        let parent = access::caller_in_tx(&mut tx, caller.owner_id, caller.conversation_id).await?;
        check_parent_domain(&parent)?;
        // Имя или id → машина; дальше очередь, карточка и повтор помнят только её id.
        let requested_machine = args.machine.take();
        args.machine_id = resolve_machine(&mut tx, caller, requested_machine.as_deref()).await?;
        refuse_runner(&mut tx, args.machine_id).await?;
        // Поколение допуска записывается при заявке; присланное моделью значение не доверяется.
        args.admission_generation = None;
        if let Some(target) = args.machine_id {
            args.admission_generation =
                Some(admit_remote_in_tx(&mut tx, caller.owner_id, target, None).await?);
        }
        if parent.spawn_depth >= context.config.max_spawn_depth as i32 {
            return Err(ToolError::new(ToolErrorCode::SpawnDepthExceeded));
        }
        let depth = access::current_depth(&mut tx, parent.id).await?;
        access::check_depth(&context.config, depth + 1)?;
        // Номер задачи плана → её ID один раз: отложенный запуск свяжет именно эту задачу.
        if let Some(number) = args.plan_task {
            args.plan_task_id = Some(
                super::plan::resolve_for_spawn_in_tx(&mut tx, caller.owner_id, parent.id, number)
                    .await?,
            );
        }
        let plan_later = args
            .plan_task
            .map(|number| format!(" Plan task #{number} is linked when the session starts."));
        let now = Utc::now();
        let spawn_context = SpawnContext::of(context);
        let runtime = spawn_queue::Runtime {
            registry: Some(&context.registry),
            session_tools: &context.config,
            spawn_queue: &context.spawn_queue,
            guards: &context.guards,
            routing_enabled: context.routing_enabled,
            routing_stale: context.routing_stale,
            routing_queue_horizon: context.routing_queue_horizon,
            limits: Some((*context.limits).clone()),
        };
        // Маршрут мог упереться только в занятость или лимит: это очередь, а не отказ.
        let mut queued_by_route: Option<(&'static str, String)> = None;
        let resolved = match args.route.clone() {
            Some(route) => match validate_routed(
                &mut tx,
                &spawn_context,
                caller,
                &parent,
                args.clone(),
                route,
                depth,
                now,
                false,
            )
            .await
            {
                Ok((spec, first_model)) => Some((spec, first_model)),
                Err(RouteFailure::Tool(error)) => return Err(error),
                Err(RouteFailure::NoExecutor { considered, reset }) => {
                    let detail = routing::no_executor_message(&considered, reset);
                    match routing::queue_reason(
                        &considered,
                        reset,
                        now,
                        context.routing_queue_horizon,
                    ) {
                        Some(reason) => {
                            queued_by_route = Some((reason, detail));
                            None
                        }
                        // Прошедший сброс и неизвестные лимиты при политике skip тоже
                        // лечатся ожиданием: первый заход должен вести себя как повтор.
                        None if routing::retry_blocked_by_unknown_limits(&considered) => {
                            queued_by_route = Some(("limits", detail));
                            None
                        }
                        None => {
                            return Err(ToolError::with_message(
                                ToolErrorCode::NoExecutorAvailable,
                                detail,
                            ));
                        }
                    }
                }
            },
            None => match validate(
                &mut tx,
                &spawn_context,
                caller,
                &parent,
                args.clone(),
                depth,
            )
            .await
            {
                Ok((spec, catalog)) => {
                    Some((spec, catalog.first_model().unwrap_or_default().to_owned()))
                }
                Err(error) => return Err(error),
            },
        };
        let Some((spec, first_model)) = resolved else {
            // Маршрут не выбрал исполнителя из-за занятости или лимита: элемент повторяет
            // выбор на момент запуска, поэтому спецификация сейчас не нужна.
            let (reason, detail) =
                queued_by_route.unwrap_or((super::spawn_queue::REASON_RESOURCES, String::new()));
            if !args.queue {
                return Err(ToolError::with_message(
                    ToolErrorCode::NoExecutorAvailable,
                    detail,
                ));
            }
            let answer = spawn_queue::enqueue_in_tx(
                &mut tx,
                &runtime,
                spawn_queue::Enqueue {
                    owner_id: caller.owner_id,
                    parent_id: parent.id,
                    call_id: caller.call_id,
                    args,
                    chain_depth: depth,
                    reason,
                    detail: serde_json::json!({"detail": detail}),
                    not_before: now
                        + chrono::TimeDelta::from_std(context.spawn_queue.retry_delay)
                            .unwrap_or_else(|_| chrono::TimeDelta::seconds(60)),
                    resolved: None,
                    resolved_go: None,
                },
                now,
                caller.call_id,
            )
            .await?;
            tx.commit().await?;
            if let Some(dispatcher) = &context.dispatcher {
                dispatcher.trigger(parent.id);
            }
            return Ok(with_plan_hint(answer, plan_later.as_deref()));
        };
        let list = whitelist::view(&mut tx, caller.owner_id).await?;
        let needs_card = spec.wider_than_parent
            || !whitelist::allows(&list.entries, &spec.harness, &spec.model, &first_model)
            || spec
                .go
                .as_ref()
                .is_some_and(|go| go.needs_explicit_approval);
        // Карточки считаются в часовом окне: зацикленный родитель не растит их без предела.
        let rate = access::rate_state(&mut tx, &context.config, parent.id, now).await?;
        if needs_card && rate.blocked {
            return Err(ToolError::new(ToolErrorCode::RateLimited));
        }
        if needs_card {
            let request = open_card(&mut tx, caller, spec.clone()).await?;
            let go_account = spec.go.as_ref().map(|go| go.choice.account.as_str());
            tx.commit().await?;
            return Ok(with_plan_hint(
                pending_answer(request, &spec.model, go_account),
                plan_later.as_deref(),
            ));
        }
        // Единственные препятствия дальше — частота, страж машины или (у маршрута)
        // занятость и лимит: они ставят запуск в очередь.
        let queue_reason = if rate.blocked {
            Some(super::spawn_queue::REASON_RATE)
        } else {
            None
        };
        // Страж и связь — целевой машины. Недоступная цель ставит запуск в очередь.
        let target = spec.launch_machine(caller.machine_id);
        let remote_block = spawn_queue::remote_block(&context.registry, target, spec.machine_id);
        let guard = guard::check_in_tx(
            &mut tx,
            caller.owner_id,
            target,
            Some(caller.conversation_id),
            &context.guards,
            now,
        )
        .await?;
        let queue_reason = queue_reason
            .or_else(|| remote_block.as_ref().map(|block| block.reason))
            .or_else(|| {
                guard
                    .blocked()
                    .then_some(super::spawn_queue::REASON_RESOURCES)
            });
        let child = if queue_reason.is_none() {
            spawn_queue::child_block(
                &mut tx,
                &context.config,
                parent.id,
                now,
                now + chrono::TimeDelta::from_std(context.spawn_queue.retry_delay)
                    .unwrap_or_else(|_| chrono::TimeDelta::seconds(60)),
            )
            .await?
        } else {
            None
        };
        let queue_reason = queue_reason.or_else(|| child.as_ref().map(|block| block.reason));
        if let Some(reason) = queue_reason {
            if !args.queue {
                return Err(match reason {
                    super::spawn_queue::REASON_RATE => ToolError::new(ToolErrorCode::RateLimited),
                    // Частота уже названа выше; иначе причина — недоступная цель.
                    _ if remote_block.is_some() => remote_block.as_ref().map_or_else(
                        || ToolError::new(ToolErrorCode::Internal),
                        spawn_queue::RemoteBlock::error,
                    ),
                    super::spawn_queue::REASON_CHILDREN | super::spawn_queue::REASON_STAGGER => {
                        ToolError::with_message(
                            ToolErrorCode::MachineBusy,
                            child
                                .as_ref()
                                .map(|block| block.detail.clone())
                                .unwrap_or_default(),
                        )
                    }
                    _ => ToolError::with_message(
                        ToolErrorCode::MachineBusy,
                        guard.detail.clone().unwrap_or_default(),
                    ),
                });
            }
            let (detail, not_before) = match reason {
                super::spawn_queue::REASON_CHILDREN | super::spawn_queue::REASON_STAGGER => {
                    let block = child.as_ref().expect("reason came from a child block");
                    (
                        serde_json::json!({"detail": block.detail.clone()}),
                        block.at,
                    )
                }
                super::spawn_queue::REASON_RATE => {
                    let at = rate
                        .retry_at
                        .unwrap_or_else(|| now + chrono::TimeDelta::hours(1));
                    (
                        serde_json::json!({
                            "detail": format!(
                                "{} spawns in the last hour; the next slot opens at {}",
                                rate.count,
                                at.format("%H:%M UTC")
                            ),
                            "count": rate.count,
                            "limit": rate.limit,
                        }),
                        at,
                    )
                }
                _ if remote_block.is_some() => (
                    serde_json::json!({
                        "detail": remote_block
                            .as_ref()
                            .map(|block| block.detail.clone())
                            .unwrap_or_default(),
                    }),
                    now + chrono::TimeDelta::from_std(context.spawn_queue.retry_delay)
                        .unwrap_or_else(|_| chrono::TimeDelta::seconds(60)),
                ),
                _ => (
                    serde_json::json!({
                        "detail": guard.detail.clone().unwrap_or_default(),
                        "guard": guard.to_value(),
                    }),
                    now + chrono::TimeDelta::from_std(context.spawn_queue.retry_delay)
                        .unwrap_or_else(|_| chrono::TimeDelta::seconds(60)),
                ),
            };
            let answer = spawn_queue::enqueue_in_tx(
                &mut tx,
                &runtime,
                spawn_queue::Enqueue {
                    owner_id: caller.owner_id,
                    parent_id: parent.id,
                    call_id: caller.call_id,
                    args,
                    chain_depth: depth,
                    reason,
                    detail,
                    not_before,
                    resolved: Some((spec.harness.clone(), spec.model.clone())),
                    resolved_go: spec.go.clone(),
                },
                now,
                caller.call_id,
            )
            .await?;
            tx.commit().await?;
            if let Some(dispatcher) = &context.dispatcher {
                dispatcher.trigger(parent.id);
            }
            return Ok(with_plan_hint(answer, plan_later.as_deref()));
        }
        let started = match start_child(
            &mut tx,
            Launch {
                registry: &context.registry,
                owner: caller.owner_id,
                machine: target,
                parent: &parent,
                spec: &spec,
                key: input_key(caller),
                correlation_id: caller.call_id,
                limits: (*context.limits).clone(),
            },
            true,
            &prelocked,
        )
        .await
        {
            Ok(started) => started,
            Err(StartChildError::Busy) => {
                tx.rollback().await?;
                continue 'attempt;
            }
            Err(StartChildError::Tool(error)) => return Err(error),
        };
        let provider_status = provider_warning(&mut tx, &spec.harness, now).await?;
        let remote_name = match spec.machine_id {
            Some(machine) => Some(machine_name(&mut tx, machine).await?),
            None => None,
        };
        tx.commit().await?;
        if let Some(dispatcher) = &context.dispatcher {
            dispatcher.trigger(started.session_id);
        }
        let mut answer = started_answer(
            started.session_id,
            &spec.model,
            &spec.permission_mode,
            started.worktree.as_ref(),
            spec.subscribe,
            remote_name.as_deref(),
            started
                .go_account
                .as_deref()
                .or_else(|| spec.go.as_ref().map(|go| go.choice.account.as_str()))
                .map(|account| (account, started.go_confirmed)),
        );
        if guard.stale {
            answer["machine_metrics"] = serde_json::json!("stale");
        }
        if let Some(warning) = provider_status {
            answer["provider_status"] = warning;
        }
        if let Some(routing) = spec.routing.as_ref()
            && let Ok(decision) =
                serde_json::from_value::<super::routing::Decision>(routing.clone())
        {
            answer["routing"] = serde_json::json!({
                "task_type": decision.task_type,
                "harness": decision.harness,
                "model": decision.model,
                "effort": decision.effort,
                "policy_revision": decision.policy_revision,
            });
            let mut hint = format!(
                "Routed {} to {}/{} ({});",
                decision.task_type, decision.harness, decision.model, decision.effort,
            );
            if let Some(skipped) = decision
                .considered
                .iter()
                .find(|entry| entry.verdict != "chosen")
            {
                hint.push_str(&format!(
                    " skipped {}: {}.",
                    skipped.harness, skipped.reason
                ));
            }
            if let Some(chosen) = decision
                .considered
                .iter()
                .find(|entry| entry.verdict == "chosen" && !entry.reason.is_empty())
            {
                hint.push_str(&format!(" note {}: {}.", chosen.harness, chosen.reason));
            }
            answer["hint"] = serde_json::json!(hint);
        }
        if let Some(plan) = &started.plan {
            answer["plan_task"] = plan.to_value();
            let note = format!(" {}", plan.note());
            answer = with_plan_hint(answer, Some(&note));
        }
        return Ok(answer);
    }
}

/// Предупреждение ответа о статусе провайдера харнесса: запуск не отклоняется,
/// но модель знает, почему делегат может споткнуться.
async fn provider_warning(
    conn: &mut PgConnection,
    harness: &str,
    now: DateTime<Utc>,
) -> Result<Option<Value>, sqlx::Error> {
    let Some(provider) = canterlot_proto::harness::provider_of(harness) else {
        return Ok(None);
    };
    Ok(crate::provider_status::load(conn, provider, now)
        .await?
        .filter(|status| status.level.is_notable())
        .map(|status| {
            json!({
                "provider": provider,
                "level": status.level,
                "summary": status.summary(),
                "description": status.description,
                "incidents": status.incidents,
                "url": status.url,
            })
        }))
}

/// Строка о задаче плана в конце подсказки ответа.
fn with_plan_hint(mut answer: Value, note: Option<&str>) -> Value {
    if let Some(note) = note {
        let hint = answer["hint"].as_str().unwrap_or_default().to_owned();
        answer["hint"] = json!(format!("{hint}{note}").trim().to_owned());
    }
    answer
}

/// Вместо команды машине: решение выполнит задание хаба.
pub(crate) async fn queue_decision_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
) -> Result<Uuid, sqlx::Error> {
    subs::insert_job(
        conn,
        owner,
        parent,
        Utc::now(),
        &json!({"action": "spawn", "request_id": request}),
    )
    .await
}

pub(super) fn note_job(text: String, origin: Value, event: origin::HubEvent) -> Value {
    json!({"action": "note", "text": text, "origin": origin::with_event(origin, event)})
}

/// Вызывается под очередью родителя; сообщение дойдёт отдельным заданием.
pub(crate) async fn queue_lapsed_note_in_tx(
    conn: &mut PgConnection,
    parent: Uuid,
    request: Uuid,
    payload: &Value,
) -> Result<(), sqlx::Error> {
    let owner: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(parent)
        .fetch_one(&mut *conn)
        .await?;
    revoke_request_go_approval_in_tx(conn, owner, request, Utc::now()).await?;
    let depth = payload["chain_depth"].as_i64().unwrap_or(0) as i32;
    let text = format!(
        "[canterlot] Your session_spawn request {request} lapsed: your execution ended before the owner decided. Nothing was started. Call session_spawn again if you still need it."
    );
    subs::insert_job(
        conn,
        owner,
        parent,
        Utc::now(),
        &note_job(
            text,
            origin::note_origin(depth),
            origin::HubEvent::approval("lapsed", request, None, None),
        ),
    )
    .await?;
    Ok(())
}

#[derive(Deserialize)]
struct SpawnJob {
    request_id: Uuid,
}

/// Исход решения: закрытие запроса и сообщение родителю идут своими заданиями.
struct Resolution {
    state: RequestState,
    reason: String,
    text: String,
    origin: Value,
    event: origin::HubEvent,
}

fn denied(request: Uuid, depth: i32, message: Option<&str>) -> Resolution {
    let remark = message
        .filter(|text| !text.trim().is_empty())
        .map_or(String::new(), |text| format!(" The owner said: {text}"));
    Resolution {
        state: RequestState::DecisionApplied,
        reason: REASON_APPLIED.to_owned(),
        text: format!(
            "[canterlot] The owner denied your session_spawn request {request}. Nothing was started. Do not retry it with different arguments.{remark}"
        ),
        origin: origin::note_origin(depth),
        event: origin::HubEvent::approval("denied", request, None, None),
    }
}

const APPROVAL_FAILURE_DETAIL_MAX_CHARS: usize = 256;

fn failed(request: Uuid, depth: i32, code: &str, detail: Option<&str>) -> Resolution {
    let detail = detail
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
        .map(|detail| {
            let bounded: String = detail
                .chars()
                .take(APPROVAL_FAILURE_DETAIL_MAX_CHARS)
                .collect();
            format!(" ({bounded})")
        })
        .unwrap_or_default();
    Resolution {
        state: RequestState::DecisionNotApplied,
        reason: code.to_owned(),
        text: format!(
            "[canterlot] The owner allowed your session_spawn request {request}, but the session could not start: {code}{detail}."
        ),
        origin: origin::note_origin(depth),
        event: origin::HubEvent::approval("failed", request, None, Some(code)),
    }
}

fn started(request: Uuid, spec: &SpawnSpec, child: &Started) -> Resolution {
    let sender = origin::Sender {
        id: child.session_id,
        title: child.title.clone(),
        harness: spec.harness.clone(),
        model: spec.model.clone(),
    };
    let follow_up = if spec.subscribe {
        "You are subscribed to its completion; the summary arrives in your queue. Do not poll."
    } else {
        "You are not subscribed to it."
    };
    Resolution {
        state: RequestState::DecisionApplied,
        reason: REASON_APPLIED.to_owned(),
        text: format!(
            "[canterlot] The owner allowed your session_spawn request {request}. Session {} started ({}, model {}, permission mode {}). {follow_up}{}{}",
            child.session_id,
            spec.harness,
            spec.model,
            spec.permission_mode,
            child.go_account.as_ref().map_or_else(String::new, |account| {
                format!(
                    " Go account {account} is assigned; the worker has not confirmed the start yet."
                )
            }),
            child
                .plan
                .as_ref()
                .map(|plan| format!(" {}", plan.note()))
                .unwrap_or_default(),
        ),
        origin: origin::started_note_origin(&sender, spec.chain_depth),
        event: origin::HubEvent::approval("allowed", request, Some(child.session_id), None),
    }
}

/// Разрешение проходит те же правила, кроме списка: за время ожидания родитель мог сузиться,
/// а каталог измениться. Отказ откатывает только эту попытку: закрыть запрос ещё нужно.
async fn allow(
    conn: &mut PgConnection,
    launch: Launch<'_>,
    now: DateTime<Utc>,
    routing_stale: std::time::Duration,
) -> Result<Started, StartChildError> {
    let Launch {
        registry,
        owner,
        machine,
        parent,
        spec,
        key,
        correlation_id,
        limits,
    } = launch;
    let mode = resolve_mode(
        &parent.harness,
        parent_mode(&parent.permission_mode, parent.pending_mode.as_deref()),
        &spec.harness,
        Some(&spec.permission_mode),
        spec.machine_id.is_some(),
    )?;
    // Владелец одобрял карточку без пометки: стать сильнее родителя запуск не может.
    if mode.wider_than_parent && !spec.wider_than_parent {
        return Err(ToolError::new(ToolErrorCode::PermissionModeTooWide).into());
    }
    let named = spec.go.is_some();
    // Маршрутизированная карточка одобряет конкретного исполнителя: точную цель
    // перепроверяем без выбора запасного кандидата. Именованная пара проверяется
    // точно в place_pinned_chat_in_tx и не подменяется.
    let routed_recheck = if !named && spec.routing.is_some() {
        let (policy, _) = super::routing::load_policy(conn, owner).await?;
        let expected_minutes = spec
            .routing
            .as_ref()
            .and_then(|value| {
                serde_json::from_value::<super::routing::Decision>(value.clone()).ok()
            })
            .map(|decision| decision.expected_minutes)
            .unwrap_or(super::routing::DEFAULT_EXPECTED_MINUTES);
        let remote = spec.machine_id.is_some();
        Some((policy, expected_minutes, remote))
    } else {
        None
    };
    if let Some((policy, expected_minutes, remote)) = &routed_recheck
        && let Err(reason) = super::routing::recheck_exact_target(
            conn,
            owner,
            machine,
            &spec.harness,
            &spec.model,
            policy,
            *expected_minutes,
            routing_stale,
            now,
            *remote,
        )
        .await
    {
        return Err(ToolError::with_message(ToolErrorCode::NoExecutorAvailable, reason).into());
    }
    // Строка пары одобренного запуска берётся до любых записей и не под очередью.
    let prelocked = if let Some(go) = spec.go.as_ref() {
        go_accounts::prelock_machine_accounts_in_tx(
            conn,
            owner,
            machine,
            std::slice::from_ref(&go.choice.account),
        )
        .await?;
        BTreeSet::new()
    } else {
        prelock_launch_pairs_in_tx(
            conn,
            owner,
            &[(machine, spec.harness.clone(), spec.model.clone())],
        )
        .await?
    };
    if let Some((policy, expected_minutes, remote)) = &routed_recheck
        && let Err(reason) = super::routing::recheck_exact_target(
            conn,
            owner,
            machine,
            &spec.harness,
            &spec.model,
            policy,
            *expected_minutes,
            routing_stale,
            now,
            *remote,
        )
        .await
    {
        return Err(ToolError::with_message(ToolErrorCode::NoExecutorAvailable, reason).into());
    }
    // Вложенная точка сохранения на уже открытой транзакции, не новое соединение.
    let mut attempt = conn.begin().await?; // db::begin: savepoint
    if let Some(approval) = spec
        .go
        .as_ref()
        .and_then(|go| go.explicit_approval.as_ref())
    {
        go_policy::decide_explicit_approval_in_tx(
            &mut attempt,
            owner,
            approval.approval_id,
            true,
            now,
        )
        .await
        .map_err(|error| StartChildError::Tool(go_policy_tool_error(error)))?;
    }
    match start_child(
        &mut attempt,
        Launch {
            registry,
            owner,
            machine,
            parent,
            spec,
            key,
            correlation_id,
            limits,
        },
        true,
        &prelocked,
    )
    .await
    {
        Ok(child) => {
            attempt.commit().await?;
            Ok(child)
        }
        Err(error) => {
            attempt.rollback().await?;
            Err(error)
        }
    }
}

/// Отозвать ожидающее/выданное разовое согласие Go, привязанное к карточке запроса.
pub(crate) async fn revoke_request_go_approval_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    request_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let payload: Option<Value> = sqlx::query_scalar(
        "select request_payload from requests where id=$1 and conversation_id in
           (select id from conversations where owner_id=$2)",
    )
    .bind(request_id)
    .bind(owner)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(payload) = payload else {
        return Ok(());
    };
    let Some(spec) = serde_json::from_value::<SpawnSpec>(payload).ok() else {
        return Ok(());
    };
    let Some(approval_id) = spec
        .go
        .and_then(|go| go.explicit_approval.map(|approval| approval.approval_id))
    else {
        return Ok(());
    };
    match go_policy::revoke_explicit_approval_in_tx(&mut *conn, owner, approval_id, now).await {
        Ok(_) | Err(go_policy::GoPolicyError::ApprovalNotFound) => Ok(()),
        Err(go_policy::GoPolicyError::Db(error)) => Err(error),
        Err(_) => Ok(()),
    }
}

/// Что нужно заданию запуска, кроме соединения и заявки.
pub(crate) struct RunJobParams<'a> {
    pub(crate) registry: Option<&'a Registry>,
    pub(crate) now: DateTime<Utc>,
    pub(crate) routing_stale: std::time::Duration,
    pub(crate) limits: &'a LimitsConfig,
    pub(crate) correlation_id: Uuid,
}

/// Создаёт сессию, держа только её очередь. Родитель закрывается следующим заданием.
pub(crate) async fn run_job(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    parent_id: Uuid,
    params: RunJobParams<'_>,
) -> Result<JobOutcome, SubmitError> {
    let RunJobParams {
        registry,
        now,
        routing_stale,
        limits,
        correlation_id,
    } = params;
    let Ok(SpawnJob { request_id }) = serde_json::from_value(job.payload.clone()) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    conversations::lock_owner(conn, job.owner_id).await?;
    let row: Option<(RequestState, Value, Option<Value>)> = sqlx::query_as(
        "select state,request_payload,decision_payload from requests
         where id=$1 and conversation_id=$2 and kind='spawn_approval'",
    )
    .bind(request_id)
    .bind(parent_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((RequestState::DecisionSaved, payload, decision)) = row else {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    };
    let Some(parent) = access::session_any_in_tx(conn, job.owner_id, parent_id).await? else {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    };
    let machine: Uuid = sqlx::query_scalar("select machine_id from conversations where id=$1")
        .bind(parent_id)
        .fetch_one(&mut *conn)
        .await?;
    let decision = decision.and_then(|value| serde_json::from_value(value).ok());
    let spec = serde_json::from_value::<SpawnSpec>(payload).ok();
    let depth = spec.as_ref().map_or(0, |spec| spec.chain_depth);
    let resolution = match (decision, spec) {
        (
            Some(DecisionPayload::Permission {
                behavior: PermissionBehavior::Allow,
                ..
            }),
            Some(spec),
        ) => {
            let outcome = match registry {
                Some(registry) => {
                    allow(
                        conn,
                        Launch {
                            registry,
                            owner: job.owner_id,
                            // Карточка помнит машину запуска; машина родителя — только у карточек без неё.
                            machine: spec.launch_machine(machine),
                            parent: &parent,
                            spec: &spec,
                            key: format!("spawn:{request_id}"),
                            correlation_id,
                            limits: limits.clone(),
                        },
                        now,
                        routing_stale,
                    )
                    .await
                }
                None => Err(ToolError::new(ToolErrorCode::MachineUnavailable).into()),
            };
            match outcome {
                Ok(child) => started(request_id, &spec, &child),
                Err(StartChildError::Busy) => {
                    return Ok(JobOutcome::Retry {
                        at: now,
                        poll: false,
                    });
                }
                Err(StartChildError::Tool(error)) => {
                    revoke_request_go_approval_in_tx(conn, job.owner_id, request_id, now).await?;
                    let quota_reason = (error.code == ToolErrorCode::NoExecutorAvailable)
                        .then_some(error.message.as_str());
                    failed(request_id, depth, error.code.as_str(), quota_reason)
                }
            }
        }
        (
            Some(DecisionPayload::Permission {
                behavior: PermissionBehavior::Deny,
                message,
            }),
            _,
        ) => {
            revoke_request_go_approval_in_tx(conn, job.owner_id, request_id, now).await?;
            denied(request_id, depth, message.as_deref())
        }
        _ => failed(request_id, depth, "invalid_payload", None),
    };
    let close = json!({
        "action": "spawn_close",
        "request_id": request_id,
        "state": resolution.state.as_str(),
        "reason": resolution.reason,
    });
    subs::insert_job(conn, job.owner_id, parent_id, now, &close).await?;
    let note = note_job(resolution.text, resolution.origin, resolution.event);
    subs::insert_job(conn, job.owner_id, parent_id, now, &note).await?;
    Ok(JobOutcome::Done(json!({"request_id": request_id})))
}

#[derive(Deserialize)]
struct CloseJob {
    request_id: Uuid,
    state: String,
    reason: String,
}

/// Закрывает запрос в порядке хаба: очередь родителя, строка запроса, события.
pub(crate) async fn close_job(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    parent_id: Uuid,
    correlation_id: Uuid,
) -> Result<JobOutcome, SubmitError> {
    let Ok(close) = serde_json::from_value::<CloseJob>(job.payload.clone()) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    let closed = close_request_in_tx(
        conn,
        parent_id,
        close.request_id,
        &close.state,
        &close.reason,
        correlation_id,
    )
    .await?;
    Ok(JobOutcome::Done(if closed {
        json!({"request_id": close.request_id})
    } else {
        json!({"skipped": true})
    }))
}

/// Только сохранённое решение закрывается: открытый запрос и закрытый другим путём не трогаются.
async fn close_request_in_tx(
    conn: &mut PgConnection,
    parent_id: Uuid,
    request_id: Uuid,
    state: &str,
    reason: &str,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    send::lock_queue(conn, parent_id).await?;
    let row: Option<(RequestState, Uuid)> = sqlx::query_as(
        "select state,execution_id from requests
         where id=$1 and conversation_id=$2 for update",
    )
    .bind(request_id)
    .bind(parent_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((RequestState::DecisionSaved, execution_id)) = row else {
        return Ok(false);
    };
    sqlx::query("update requests set state=$2,updated_at=clock_timestamp() where id=$1")
        .bind(request_id)
        .bind(state)
        .execute(&mut *conn)
        .await?;
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation { id: parent_id },
            kind: "request_closed",
            conversation_id: Some(parent_id),
            execution_id: Some(execution_id),
            payload: json!({"request_id": request_id, "reason": reason}),
            correlation_id,
        },
    )
    .await?;
    Ok(true)
}

const REASON_JOB_FAILED: &str = "job_failed";

/// Задание запуска исчерпало попытки: решение владельца не выполнено, и запрос не должен
/// висеть в `decision_saved`. Закрывается он здесь же, родитель получает сообщение.
pub(crate) async fn abandon_spawn_in_tx(
    conn: &mut PgConnection,
    parent_id: Uuid,
    payload: &Value,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let Ok(SpawnJob { request_id }) = serde_json::from_value(payload.clone()) else {
        return Ok(());
    };
    let closed = close_request_in_tx(
        conn,
        parent_id,
        request_id,
        RequestState::DecisionNotApplied.as_str(),
        REASON_JOB_FAILED,
        correlation_id,
    )
    .await?;
    if !closed {
        return Ok(());
    }
    let owner: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(parent_id)
        .fetch_one(&mut *conn)
        .await?;
    revoke_request_go_approval_in_tx(conn, owner, request_id, now).await?;
    let depth: Option<i32> = sqlx::query_scalar(
        "select (request_payload->>'chain_depth')::int from requests where id=$1",
    )
    .bind(request_id)
    .fetch_one(&mut *conn)
    .await?;
    let resolution = failed(request_id, depth.unwrap_or(0), REASON_JOB_FAILED, None);
    subs::insert_job(
        conn,
        owner,
        parent_id,
        now,
        &note_job(resolution.text, resolution.origin, resolution.event),
    )
    .await?;
    Ok(())
}

/// Закрывающее задание исчерпало попытки: итог уже выбран заданием запуска, закрытие тот же.
pub(crate) async fn abandon_close_in_tx(
    conn: &mut PgConnection,
    parent_id: Uuid,
    payload: &Value,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let Ok(close) = serde_json::from_value::<CloseJob>(payload.clone()) else {
        return Ok(());
    };
    close_request_in_tx(
        conn,
        parent_id,
        close.request_id,
        &close.state,
        &close.reason,
        correlation_id,
    )
    .await?;
    Ok(())
}
