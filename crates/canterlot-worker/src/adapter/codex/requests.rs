//! Запросы сервера Codex: разрешения на команды и правки, структурированные
//! вопросы, elicitation MCP и остальные методы. Согласие строится только из явного
//! решения владельца: авто-allow нет, запрос без карточки получает отказ.
use super::super::frame_names::object_field_names;
use super::super::{AdapterEvent, Phase, valid_decision};
use super::rpc::{RpcClient, RpcId};
use canterlot_proto::requests::{AnswerValue, DecisionPayload, PermissionBehavior};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;

/// Сколько разных неподдержанных методов получает диагностику за исполнение.
const MAX_UNSUPPORTED_METHODS: usize = 64;
/// Сколько диагностик коллизий id за исполнение: спам кадрами очередь не растит.
const MAX_COLLISION_DIAGNOSTICS: usize = 64;
/// Больше держать живых бронирований id нельзя: дальше только отказ, без вытеснения.
const MAX_RESERVATIONS: usize = 1024;
/// Предел компактных диапазонов/строк и точных отпечатков для уже завершённых
/// динамических RPC id. Диапазоны схлопывают последовательные числовые id;
/// исчерпание не трогает живые нативные запросы и переводит новые динамические
/// вызовы в фиксированный отказ.
const MAX_RETIRED_NUMERIC_RANGES: usize = 4096;
const MAX_RETIRED_STRING_IDS: usize = 4096;
const MAX_RETIRED_FINGERPRINTS: usize = 1024;

pub struct RouteCtx<'a> {
    pub agent: &'a str,
    pub item: Option<&'a Value>,
}

impl fmt::Debug for RouteCtx<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouteCtx")
            .field("agent", &self.agent)
            .field("has_item", &self.item.is_some())
            .finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PermKind {
    Command,
    FileChange,
    Permissions,
    Elicitation,
    McpToolApproval,
}

struct Pending {
    rpc_id: RpcId,
    kind: String,
    perm: Option<PermKind>,
    payload: Value,
    item_id: String,
    available_decisions: Option<Value>,
    question_map: Vec<(String, String)>,
    requested: Value,
    answered: bool,
    // Поколение процесса и отпечаток кадра: занятый id прежнего процесса уже не
    // блокирует новый, а повтор того же кадра отличим от чужого запроса с тем же id.
    generation: u64,
    fingerprint: [u8; 32],
    // На этом типизированном id наблюдён конфликт: ответ сюда больше не доказуем.
    ambiguous: bool,
    dynamic: Option<DynamicQuestion>,
}

/// Ожидающий ответ динамический инструмент Codex: отдельная область карточек
/// `dyn-<uuid>` поверх обычного вопроса. Аргументы и выбранные id не попадают
/// в `Debug` и диагностику.
struct DynamicQuestion {
    question: super::multiple_choice::MultipleChoiceQuestion,
    call_id: String,
    thread_id: String,
    turn_id: String,
    command_id: uuid::Uuid,
    arguments: Value,
    selected: Option<Vec<String>>,
}

impl fmt::Debug for DynamicQuestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynamicQuestion")
            .field("call_id_len", &self.call_id.len())
            .field("turn_id_len", &self.turn_id.len())
            .field("command_id", &self.command_id)
            .field("answered", &self.selected.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct DynamicExpectation {
    pub call_id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub command_id: uuid::Uuid,
    pub arguments: Value,
    pub selected: Option<Vec<String>>,
}

// Бронирование типизированного id. Надгробие после отказа или немедленного
// ответа ссылается на поколение и отпечаток, а не только на ключ карточки:
// ключ после отказа может переиспользовать запрос с другим типизированным id.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OccupantKind {
    Native,
    NativeImmediate,
    Dynamic,
}

impl OccupantKind {
    fn is_dynamic(self) -> bool {
        matches!(self, Self::Dynamic)
    }
}

/// Завершённые динамические RPC id: отдельная от живых бронирований память
/// поколения процесса. Числовые id хранятся сжатыми диапазонами, строковые —
/// отдельным множеством; недавние отпечатки позволяют отличить точный повтор
/// от конфликтующего переиспользования, а при вытеснении старый id всё равно
/// остаётся запрещённым (как конфликт) до смены процесса.
#[derive(Default)]
struct RetiredRpc {
    numeric: Vec<(i64, i64)>,
    strings: HashSet<String>,
    recent: HashMap<RpcId, [u8; 32]>,
    order: VecDeque<RpcId>,
    overflow: bool,
}

impl RetiredRpc {
    fn clear(&mut self) {
        self.numeric.clear();
        self.strings.clear();
        self.recent.clear();
        self.order.clear();
        self.overflow = false;
    }

    fn contains(&self, id: &RpcId) -> bool {
        match id {
            RpcId::Int(number) => {
                let index = self.numeric.partition_point(|&(start, _)| start <= *number);
                index > 0 && *number <= self.numeric[index - 1].1
            }
            RpcId::Str(text) => self.strings.contains(text),
        }
    }

    fn numeric_needs_new_range(&self, number: i64) -> bool {
        let index = self.numeric.partition_point(|&(start, _)| start <= number);
        if index > 0 {
            let (_, end) = self.numeric[index - 1];
            if number <= end || (end < i64::MAX && number == end + 1) {
                return false;
            }
        }
        if let Some(&(start, _)) = self.numeric.get(index)
            && start > i64::MIN
            && number == start - 1
        {
            return false;
        }
        true
    }

    fn would_fit(&self, id: &RpcId) -> bool {
        if self.overflow {
            return false;
        }
        if self.contains(id) {
            return true;
        }
        match id {
            RpcId::Int(number) => {
                !self.numeric_needs_new_range(*number)
                    || self.numeric.len() < MAX_RETIRED_NUMERIC_RANGES
            }
            RpcId::Str(_) => self.strings.len() < MAX_RETIRED_STRING_IDS,
        }
    }

    fn record_numeric(&mut self, number: i64) -> bool {
        let index = self.numeric.partition_point(|&(start, _)| start <= number);
        let mut start = number;
        let mut end = number;
        let mut replace_start = index;
        let mut replace_end = index;
        if index > 0 {
            let (previous_start, previous_end) = self.numeric[index - 1];
            if number <= previous_end {
                return true;
            }
            if previous_end < i64::MAX && number == previous_end + 1 {
                start = previous_start;
                replace_start = index - 1;
            }
        }
        if let Some(&(next_start, next_end)) = self.numeric.get(index)
            && next_start > i64::MIN
            && number == next_start - 1
        {
            end = next_end;
            replace_end = index + 1;
        }
        if replace_start == index && replace_end == index {
            if self.numeric.len() >= MAX_RETIRED_NUMERIC_RANGES {
                return false;
            }
            self.numeric.insert(index, (start, end));
        } else {
            let _ = self
                .numeric
                .splice(replace_start..replace_end, std::iter::once((start, end)));
        }
        true
    }

    fn record(&mut self, id: &RpcId, fingerprint: [u8; 32]) -> bool {
        if self.overflow {
            return false;
        }
        let stored = match id {
            RpcId::Int(number) => self.record_numeric(*number),
            RpcId::Str(text) => {
                if self.strings.contains(text) {
                    true
                } else if self.strings.len() >= MAX_RETIRED_STRING_IDS {
                    false
                } else {
                    self.strings.insert(text.clone());
                    true
                }
            }
        };
        if !stored {
            self.overflow = true;
            return false;
        }
        if let Some(saved) = self.recent.get_mut(id) {
            *saved = fingerprint;
        } else {
            if self.recent.len() >= MAX_RETIRED_FINGERPRINTS
                && let Some(oldest) = self.order.pop_front()
            {
                self.recent.remove(&oldest);
            }
            self.order.push_back(id.clone());
            self.recent.insert(id.clone(), fingerprint);
        }
        true
    }

    fn collision(&self, id: &RpcId, fingerprint: [u8; 32]) -> Option<Collision> {
        if !self.contains(id) {
            return None;
        }
        Some(
            if self
                .recent
                .get(id)
                .is_some_and(|saved| *saved == fingerprint)
            {
                Collision::Duplicate
            } else {
                Collision::RetiredConflict
            },
        )
    }
}

#[derive(Clone)]
struct Occupant {
    request_id: String,
    generation: u64,
    fingerprint: [u8; 32],
    ambiguous: bool,
    kind: OccupantKind,
}

impl fmt::Debug for Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pending")
            .field("rpc_id", &self.rpc_id)
            .field("kind", &self.kind)
            .field("item_id", &self.item_id)
            .field("answered", &self.answered)
            .finish_non_exhaustive()
    }
}

pub enum Intake {
    Open(AdapterEvent),
    Reply(Value),
    // RPC id уже занят ожидающим запросом: ни карточки, ни ответа на этот id.
    // `close` — карточку в хабе закрыть по коллизии; `conflict` отличает чужой
    // запрос от точного повтора (очередь ответов на этот id тогда чистится).
    Dropped {
        close: Option<String>,
        conflict: bool,
    },
}

impl fmt::Debug for Intake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Intake::Open(event) => f.debug_tuple("Open").field(event).finish(),
            // Ответ может нести текст решений: не показываем.
            Intake::Reply(_) => f.write_str("Reply"),
            Intake::Dropped { .. } => f.write_str("Dropped"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Ours { request_id: String },
    Cleared { request_id: String },
    // На id наблюдён конфликт: resolved не доказывает, чьё решение доехало.
    Ambiguous { request_id: String },
}

pub struct Requests {
    generation: u64,
    pending: HashMap<String, Pending>,
    rpc_index: HashMap<RpcId, Occupant>,
    diagnostics: Vec<AdapterEvent>,
    seen_unsupported: HashSet<String>,
    collision_diagnostics: usize,
    retired: RetiredRpc,
    // Исчерпание живых бронирований: новые id не принимаем до следующего поколения,
    // даже если слот освободился, — отклонённый кадр ответом не воскрешаем.
    capacity_latched: bool,
}

impl fmt::Debug for Requests {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Requests")
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

// Проверка решения по контракту 1.3c (для `deliver_decision` задачи 7).
pub fn check_decision(kind: &str, payload: &Value, decision: &DecisionPayload) -> bool {
    valid_decision(kind, payload, decision)
}

// «Разрешено правилами CLI»: пункт без запроса при политике не `never`
// и песочнице не `dangerFullAccess`. Вызывает задача 7 для завершившихся
// commandExecution/fileChange с `approved_by_cli`.
pub fn cli_policy_mark(approval_policy: &Value, sandbox: &Value) -> Option<&'static str> {
    match approval_policy.as_str() {
        Some("never") | None => None,
        Some(_) => {
            if is_danger_full_access(sandbox) {
                None
            } else {
                Some("cli_policy")
            }
        }
    }
}

fn is_danger_full_access(sandbox: &Value) -> bool {
    match sandbox {
        Value::String(mode) => normalize_policy(mode) == "dangerfullaccess",
        Value::Object(map) => map
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|mode| normalize_policy(mode) == "dangerfullaccess"),
        _ => false,
    }
}

fn normalize_policy(mode: &str) -> String {
    mode.to_lowercase()
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .collect()
}

fn rpc_id_string(id: &RpcId) -> String {
    match id {
        RpcId::Int(n) => n.to_string(),
        RpcId::Str(s) => s.clone(),
    }
}

fn request_id(item_id: &str, id: &RpcId) -> String {
    format!("{item_id}/{}", rpc_id_string(id))
}

// Отпечаток кадра для различения повтора и конфликта: дайджест SHA-256
// однозначной кодировки, сами аргументы никуда не пишутся. Кодировка: у
// каждого значения есть метка, длина и терминатор, у массивов и объектов —
// счётчик элементов и закрывающий маркер, поэтому разные деревья не дают
// одну последовательность байтов. Ключи объектов сортируются.
fn request_fingerprint(id: &RpcId, method: &str, params: &Value) -> [u8; 32] {
    fn feed_text(out: &mut Vec<u8>, text: &str) {
        out.extend_from_slice(&(text.len() as u64).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
        out.push(b';');
    }
    fn feed_value(out: &mut Vec<u8>, value: &Value) {
        match value {
            Value::Null => out.extend_from_slice(b"n;"),
            Value::Bool(flag) => out.extend_from_slice(if *flag { b"t;" } else { b"f;" }),
            Value::Number(number) => {
                out.push(b'#');
                feed_text(out, &number.to_string());
            }
            Value::String(text) => {
                out.push(b's');
                feed_text(out, text);
            }
            Value::Array(items) => {
                out.push(b'[');
                out.extend_from_slice(&(items.len() as u64).to_le_bytes());
                for item in items {
                    feed_value(out, item);
                }
                out.extend_from_slice(b"];");
            }
            Value::Object(map) => {
                out.push(b'{');
                out.extend_from_slice(&(map.len() as u64).to_le_bytes());
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for key in keys {
                    feed_text(out, key);
                    feed_value(out, &map[key]);
                }
                out.extend_from_slice(b"};");
            }
        }
    }
    let mut encoded = Vec::new();
    feed_text(&mut encoded, method);
    match id {
        RpcId::Int(number) => {
            encoded.push(b'i');
            encoded.extend_from_slice(&number.to_le_bytes());
        }
        RpcId::Str(text) => {
            encoded.push(b'S');
            feed_text(&mut encoded, text);
        }
    }
    feed_value(&mut encoded, params);
    Sha256::digest(&encoded).into()
}

enum Collision {
    // Тот же кадр повторно: молча игнорируем.
    Duplicate,
    // Тот же id (или ключ карточки), но другой запрос: занятый запрос не трогаем.
    Conflict,
    // id уже завершённого динамического RPC в этом процессе: ответа не даём.
    RetiredConflict,
    // Новому id места нет (или защёлка исчерпания уже стоит): дальше только отказ.
    Capacity,
}

impl Requests {
    /// Новый app-server: его id серверных запросов снова с нуля, заказы прежнего
    /// процесса id больше не занимают (сами карточки отзываются не здесь).
    pub fn next_generation(&mut self) {
        self.generation += 1;
        self.rpc_index.clear();
        self.retired.clear();
        self.capacity_latched = false;
    }

    pub fn new() -> Self {
        Self {
            generation: 0,
            pending: HashMap::new(),
            rpc_index: HashMap::new(),
            diagnostics: Vec::new(),
            seen_unsupported: HashSet::new(),
            collision_diagnostics: 0,
            retired: RetiredRpc::default(),
            capacity_latched: false,
        }
    }

    pub fn is_pending(&self, request_id: &str) -> bool {
        self.pending.contains_key(request_id)
    }

    // Вид, груз и элемент для `deliver_decision` задачи 7.
    pub fn pending_info(&self, request_id: &str) -> Option<(String, Value, String)> {
        let pending = self.pending.get(request_id)?;
        Some((
            pending.kind.clone(),
            pending.payload.clone(),
            pending.item_id.clone(),
        ))
    }

    // Ключ карточки, который построила бы ветка ниже; у немедленных ответов его нет.
    fn candidate_request_id(&self, id: &RpcId, method: &str, params: &Value) -> Option<String> {
        let item = params.get("itemId").and_then(Value::as_str);
        match method {
            "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/tool/requestUserInput" => Some(request_id(item.unwrap_or(""), id)),
            "item/permissions/requestApproval" => Some(request_id(item.unwrap_or(method), id)),
            "mcpServer/elicitation/request" if elicitation_acceptable(params) => {
                let synthetic;
                let item = match params.get("itemId").and_then(Value::as_str) {
                    Some(item) => item,
                    None => {
                        synthetic = format!("{method}@{}", self.generation);
                        synthetic.as_str()
                    }
                };
                Some(request_id(item, id))
            }
            _ => None,
        }
    }

    fn collision(
        &self,
        id: &RpcId,
        fingerprint: [u8; 32],
        method: &str,
        params: &Value,
    ) -> Option<Collision> {
        if let Some(collision) = self.retired.collision(id, fingerprint) {
            return Some(collision);
        }
        if let Some(occupant) = self.rpc_index.get(id) {
            if occupant.ambiguous {
                return Some(Collision::Conflict);
            }
            if occupant.fingerprint != fingerprint {
                return Some(Collision::Conflict);
            }
            // Тот же отпечаток: живой ли это ещё запрос с этим же типизированным
            // id, или надгробие после отказа/немедленного ответа — в обоих
            // случаях кадр повторный.
            return Some(match self.pending.get(&occupant.request_id) {
                Some(pending)
                    if pending.rpc_id == *id
                        && pending.generation == occupant.generation
                        && pending.fingerprint == fingerprint =>
                {
                    Collision::Duplicate
                }
                None => Collision::Duplicate,
                Some(_) => Collision::Conflict,
            });
        }
        let candidate = self.candidate_request_id(id, method, params);
        if let Some(candidate) = &candidate
            && let Some(pending) = self.pending.get(candidate)
        {
            // Ключ занят в любом поколении: переиспользование ключа старым
            // процессом сделало бы ответ по строке неоднозначным.
            return Some(
                if pending.generation == self.generation
                    && pending.fingerprint == fingerprint
                    && pending.rpc_id == *id
                {
                    Collision::Duplicate
                } else {
                    Collision::Conflict
                },
            );
        }
        // Надгробие с этим рендер-ключом, но другим типизированным id.
        if candidate.is_some_and(|candidate| {
            self.rpc_index
                .values()
                .any(|occupant| occupant.request_id == candidate)
        }) {
            return Some(Collision::Conflict);
        }
        if self.capacity_latched || self.rpc_index.len() >= MAX_RESERVATIONS {
            return Some(Collision::Capacity);
        }
        None
    }

    /// Занял ли уже этот id (или ключ карточки) ожидающий запрос. Адаптер спрашивает
    /// до общей обработки элемента, чтобы чужой запрос её не трогал.
    pub fn collides(&self, id: &RpcId, method: &str, params: &Value) -> bool {
        let fingerprint = request_fingerprint(id, method, params);
        self.collision(id, fingerprint, method, params).is_some()
    }

    fn track(&mut self, request_id: String, pending: Pending) {
        let rpc_id = pending.rpc_id.clone();
        let generation = pending.generation;
        let fingerprint = pending.fingerprint;
        let kind = if pending.dynamic.is_some() {
            OccupantKind::Dynamic
        } else {
            OccupantKind::Native
        };
        self.pending.insert(request_id.clone(), pending);
        self.rpc_index.insert(
            rpc_id,
            Occupant {
                request_id,
                generation,
                fingerprint,
                ambiguous: false,
                kind,
            },
        );
    }

    // Немедленный ответ (ошибка, отказ elicitation) тоже бронирует id до resolved:
    // до него сервер второй запрос на тот же id законно прислать не может.
    fn reserve_immediate(&mut self, id: &RpcId, fingerprint: [u8; 32]) {
        self.reserve_immediate_as(
            id,
            fingerprint,
            String::new(),
            OccupantKind::NativeImmediate,
        );
    }

    fn reserve_immediate_as(
        &mut self,
        id: &RpcId,
        fingerprint: [u8; 32],
        request_id: String,
        kind: OccupantKind,
    ) {
        self.rpc_index.insert(
            id.clone(),
            Occupant {
                request_id,
                generation: self.generation,
                fingerprint,
                ambiguous: false,
                kind,
            },
        );
    }

    fn reject_collision(
        &mut self,
        id: RpcId,
        fingerprint: [u8; 32],
        method: &str,
        params: &Value,
        collision: Collision,
    ) -> Intake {
        if matches!(collision, Collision::Duplicate) {
            return Intake::Dropped {
                close: None,
                conflict: false,
            };
        }
        if matches!(collision, Collision::RetiredConflict) {
            self.record_collision_diagnostic("conflicting_reuse");
            return Intake::Dropped {
                close: None,
                conflict: true,
            };
        }
        if matches!(collision, Collision::Capacity) {
            self.capacity_latched = true;
        }
        let mut close = None;
        // Чужой запрос на занятом типизированном id: получатель любого
        // будущего ответа на этот id больше не доказуем. Живого владельца
        // без ответа помечаем и просим адаптер закрыть его карточку;
        // уже отвеченный не трогаем снаружи — исход честно неопределён.
        if let Some(occupant) = self.rpc_index.get_mut(&id) {
            occupant.ambiguous = true;
            let request_id = occupant.request_id.clone();
            if let Some(pending) = self.pending.get_mut(&request_id)
                && pending.rpc_id == id
                && pending.generation == occupant.generation
            {
                if !pending.answered && !pending.ambiguous {
                    close = Some(request_id);
                }
                pending.ambiguous = true;
            }
        } else if matches!(collision, Collision::Conflict) {
            // Бронирования на этом типизированном id нет: кадр отклонён по
            // рендер-ключу (или ключу прежнего поколения). Бронируем сам id
            // независимо — иначе следующий кадр на нём получил бы ответ
            // не тому запросу. Первый владелец ключа при этом не страдает.
            let candidate = self.candidate_request_id(&id, method, params);
            let mut faulted = false;
            if let Some(candidate) = &candidate
                && let Some(pending) = self.pending.get_mut(candidate)
                && pending.rpc_id == id
                && pending.generation == self.generation
            {
                if !pending.answered && !pending.ambiguous {
                    close = Some(candidate.clone());
                }
                pending.ambiguous = true;
                faulted = true;
            }
            if self.rpc_index.len() < MAX_RESERVATIONS {
                let kind = candidate
                    .as_ref()
                    .and_then(|candidate| self.pending.get(candidate))
                    .map_or(OccupantKind::Native, |pending| {
                        if pending.dynamic.is_some() {
                            OccupantKind::Dynamic
                        } else {
                            OccupantKind::Native
                        }
                    });
                self.rpc_index.insert(
                    id.clone(),
                    Occupant {
                        request_id: candidate.unwrap_or_default(),
                        generation: self.generation,
                        fingerprint,
                        ambiguous: faulted,
                        kind,
                    },
                );
            } else {
                self.capacity_latched = true;
            }
        }
        self.record_collision_diagnostic(if matches!(collision, Collision::Capacity) {
            "capacity_exhausted"
        } else {
            "conflicting_reuse"
        });
        Intake::Dropped {
            close,
            conflict: true,
        }
    }

    fn record_collision_diagnostic(&mut self, event_type: &str) {
        if self.collision_diagnostics < MAX_COLLISION_DIAGNOSTICS {
            self.collision_diagnostics += 1;
            self.diagnostics.push(AdapterEvent::Diagnostic {
                kind: "rpc_id_collision",
                event_type: event_type.to_owned(),
                required: false,
                field_names: Vec::new(),
            });
        }
    }

    fn retire_rpc_of_pending(&mut self, pending: &Pending, request_id: &str) {
        if pending.dynamic.is_none() {
            return;
        }
        let occupant_matches = self.rpc_index.get(&pending.rpc_id).is_some_and(|occupant| {
            occupant.request_id == request_id
                && occupant.generation == pending.generation
                && occupant.kind.is_dynamic()
        });
        if occupant_matches {
            self.rpc_index.remove(&pending.rpc_id);
        }
        if pending.generation == self.generation
            && !self.retired.record(&pending.rpc_id, pending.fingerprint)
        {
            self.record_collision_diagnostic("capacity_exhausted");
        }
    }

    fn dynamic_refusal_line(&self, id: &RpcId) -> Value {
        RpcClient::result(
            id,
            serde_json::json!({
                "success": false,
                "errorMessage": "Multiple-choice questions are not available in this session.",
            }),
        )
    }

    pub fn on_server_request(
        &mut self,
        id: RpcId,
        method: &str,
        params: &Value,
        ctx: &RouteCtx,
    ) -> Intake {
        let fingerprint = request_fingerprint(&id, method, params);
        // Проверка до любых веток, включая немедленные ответы: ответ на занятый
        // id ушёл бы ожидающему запросу, а не этому.
        if let Some(collision) = self.collision(&id, fingerprint, method, params) {
            return self.reject_collision(id, fingerprint, method, params, collision);
        }
        match method {
            "item/commandExecution/requestApproval" => {
                let item_id = params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let request_id = request_id(item_id, &id);
                let payload = command_payload(params, item_id, ctx.agent);
                self.track(
                    request_id.clone(),
                    Pending {
                        rpc_id: id,
                        kind: "permission".into(),
                        payload: payload.clone(),
                        perm: Some(PermKind::Command),
                        item_id: item_id.to_owned(),
                        available_decisions: params.get("availableDecisions").cloned(),
                        question_map: Vec::new(),
                        requested: Value::Null,
                        answered: false,
                        generation: self.generation,
                        fingerprint,
                        ambiguous: false,
                        dynamic: None,
                    },
                );
                Intake::Open(AdapterEvent::RequestOpened {
                    request_id,
                    kind: "permission".into(),
                    payload: payload.clone(),
                })
            }
            "item/fileChange/requestApproval" => {
                let item_id = params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let request_id = request_id(item_id, &id);
                let payload = file_change_payload(params, item_id, ctx);
                self.track(
                    request_id.clone(),
                    Pending {
                        rpc_id: id,
                        kind: "permission".into(),
                        payload: payload.clone(),
                        perm: Some(PermKind::FileChange),
                        item_id: item_id.to_owned(),
                        available_decisions: None,
                        question_map: Vec::new(),
                        requested: Value::Null,
                        answered: false,
                        generation: self.generation,
                        fingerprint,
                        ambiguous: false,
                        dynamic: None,
                    },
                );
                Intake::Open(AdapterEvent::RequestOpened {
                    request_id,
                    kind: "permission".into(),
                    payload: payload.clone(),
                })
            }
            "item/permissions/requestApproval" => {
                let item_id = params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or(method);
                let request_id = request_id(item_id, &id);
                let payload = permissions_payload(params, item_id, ctx.agent);
                self.track(
                    request_id.clone(),
                    Pending {
                        rpc_id: id,
                        kind: "permission".into(),
                        payload: payload.clone(),
                        perm: Some(PermKind::Permissions),
                        item_id: item_id.to_owned(),
                        available_decisions: None,
                        question_map: Vec::new(),
                        requested: params.get("permissions").cloned().unwrap_or(Value::Null),
                        answered: false,
                        generation: self.generation,
                        fingerprint,
                        ambiguous: false,
                        dynamic: None,
                    },
                );
                Intake::Open(AdapterEvent::RequestOpened {
                    request_id,
                    kind: "permission".into(),
                    payload: payload.clone(),
                })
            }
            "item/tool/requestUserInput" => {
                let item_id = params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let request_id = request_id(item_id, &id);
                let (payload, map) = question_payload(params, item_id, ctx.agent);
                self.track(
                    request_id.clone(),
                    Pending {
                        rpc_id: id,
                        kind: "question".into(),
                        payload: payload.clone(),
                        perm: None,
                        item_id: item_id.to_owned(),
                        available_decisions: None,
                        question_map: map,
                        requested: Value::Null,
                        answered: false,
                        generation: self.generation,
                        fingerprint,
                        ambiguous: false,
                        dynamic: None,
                    },
                );
                Intake::Open(AdapterEvent::RequestOpened {
                    request_id,
                    kind: "question".into(),
                    payload,
                })
            }
            "mcpServer/elicitation/request" if !elicitation_acceptable(params) => {
                self.diagnostics.push(AdapterEvent::Diagnostic {
                    kind: "unsupported_elicitation",
                    event_type: elicitation_mode(params).to_owned(),
                    required: false,
                    field_names: Vec::new(),
                });
                self.reserve_immediate(&id, fingerprint);
                Intake::Reply(RpcClient::result(&id, elicitation_decline()))
            }
            "mcpServer/elicitation/request" => {
                // Без itemId (схема McpServerElicitationRequestParams) id запроса
                // различает процессы поколением: id JSON-RPC повторяются.
                let item_id = params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{method}@{}", self.generation));
                let item_id = item_id.as_str();
                let request_id = request_id(item_id, &id);
                let payload = elicitation_payload(params, item_id, ctx.agent);
                let perm = if mcp_tool_approval(params) {
                    PermKind::McpToolApproval
                } else {
                    PermKind::Elicitation
                };
                self.track(
                    request_id.clone(),
                    Pending {
                        rpc_id: id,
                        kind: "permission".into(),
                        payload: payload.clone(),
                        perm: Some(perm),
                        item_id: item_id.to_owned(),
                        available_decisions: None,
                        question_map: Vec::new(),
                        requested: Value::Null,
                        answered: false,
                        generation: self.generation,
                        fingerprint,
                        ambiguous: false,
                        dynamic: None,
                    },
                );
                Intake::Open(AdapterEvent::RequestOpened {
                    request_id,
                    kind: "permission".into(),
                    payload: payload.clone(),
                })
            }
            _ => {
                if self.seen_unsupported.len() < MAX_UNSUPPORTED_METHODS
                    && self.seen_unsupported.insert(method.to_owned())
                {
                    self.diagnostics.push(AdapterEvent::Diagnostic {
                        kind: "unsupported_server_request",
                        event_type: method.to_owned(),
                        required: false,
                        field_names: object_field_names(params),
                    });
                }
                self.reserve_immediate(&id, fingerprint);
                Intake::Reply(RpcClient::error(&id, -32601, "unsupported server request"))
            }
        }
    }

    /// Открыть карточку динамического вопроса: отдельный типизированный id
    /// `dyn-<uuid>` и обычный JSON-RPC id в общей области бронирований.
    #[allow(clippy::too_many_arguments)]
    pub fn open_dynamic(
        &mut self,
        id: RpcId,
        method: &str,
        params: &Value,
        card_id: String,
        question: super::multiple_choice::MultipleChoiceQuestion,
        call_id: String,
        thread_id: String,
        turn_id: String,
        command_id: uuid::Uuid,
        arguments: Value,
    ) -> Intake {
        let Some(uuid) = card_id
            .strip_prefix("dyn-")
            .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
        else {
            return Intake::Dropped {
                close: None,
                conflict: false,
            };
        };
        if format!("dyn-{uuid}") != card_id || self.pending.contains_key(&card_id) {
            return Intake::Dropped {
                close: None,
                conflict: false,
            };
        }
        let fingerprint = request_fingerprint(&id, method, params);
        if let Some(collision) = self.collision(&id, fingerprint, method, params) {
            if matches!(collision, Collision::Capacity) {
                self.capacity_latched = true;
                self.record_collision_diagnostic("capacity_exhausted");
                let _ = self.retired.record(&id, fingerprint);
                return Intake::Reply(self.dynamic_refusal_line(&id));
            }
            return self.reject_collision(id, fingerprint, method, params, collision);
        }
        if self.retired.overflow || !self.retired.would_fit(&id) {
            self.retired.overflow = true;
            self.record_collision_diagnostic("capacity_exhausted");
            return Intake::Reply(self.dynamic_refusal_line(&id));
        }
        let payload = question.card_payload();
        self.track(
            card_id.clone(),
            Pending {
                rpc_id: id,
                kind: "question".into(),
                payload: payload.clone(),
                perm: None,
                item_id: call_id.clone(),
                available_decisions: None,
                question_map: Vec::new(),
                requested: Value::Null,
                answered: false,
                generation: self.generation,
                fingerprint,
                ambiguous: false,
                dynamic: Some(DynamicQuestion {
                    question,
                    call_id,
                    thread_id,
                    turn_id,
                    command_id,
                    arguments,
                    selected: None,
                }),
            },
        );
        Intake::Open(AdapterEvent::RequestOpened {
            request_id: card_id,
            kind: "question".into(),
            payload,
        })
    }

    /// Запрещённый динамический вызов получает фиксированный отказ, но его RPC id
    /// всё равно бронируется до конца поколения (или разрешённого конфликта).
    pub fn refuse_dynamic_call(&mut self, id: RpcId, method: &str, params: &Value) -> Intake {
        let fingerprint = request_fingerprint(&id, method, params);
        if let Some(collision) = self.collision(&id, fingerprint, method, params) {
            if matches!(collision, Collision::Capacity) {
                self.capacity_latched = true;
                self.record_collision_diagnostic("capacity_exhausted");
                let _ = self.retired.record(&id, fingerprint);
                return Intake::Reply(self.dynamic_refusal_line(&id));
            }
            return self.reject_collision(id, fingerprint, method, params, collision);
        }
        let result = self.dynamic_refusal_line(&id);
        // Немедленный отказ тоже оставляет process-level надгробие вне живого
        // лимита нативных бронирований: точный повтор не получит второго ответа.
        if !self.retired.record(&id, fingerprint) {
            self.record_collision_diagnostic("capacity_exhausted");
        }
        Intake::Reply(result)
    }

    pub fn dynamic_expectation(&self, request_id: &str) -> Option<DynamicExpectation> {
        let dynamic = self.pending.get(request_id)?.dynamic.as_ref()?;
        Some(DynamicExpectation {
            call_id: dynamic.call_id.clone(),
            thread_id: dynamic.thread_id.clone(),
            turn_id: dynamic.turn_id.clone(),
            command_id: dynamic.command_id,
            arguments: dynamic.arguments.clone(),
            selected: dynamic.selected.clone(),
        })
    }

    /// Безопасно отказать только открытым однозначным динамическим RPC при
    /// вынужденном закрытии хода: отвеченные и неоднозначные id не трогаем.
    pub fn refuse_open_dynamic_requests(&mut self) -> Vec<Value> {
        let open: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| {
                pending.dynamic.is_some()
                    && pending.generation == self.generation
                    && !pending.answered
                    && !pending.ambiguous
            })
            .map(|(request_id, _)| request_id.clone())
            .collect();
        open.iter()
            .filter_map(|request_id| self.refuse(request_id))
            .collect()
    }

    pub fn has_dynamic_pending(&self) -> bool {
        self.pending
            .values()
            .any(|pending| pending.dynamic.is_some())
    }

    /// Реальное оставшееся ожидание владельца среди обычных запросов.
    /// Динамический вопрос учитывается отдельно его карточкой.
    pub fn native_wait_phase(&self) -> Option<Phase> {
        let mut permission = false;
        let mut question = false;
        for pending in self.pending.values() {
            if pending.dynamic.is_some()
                || pending.generation != self.generation
                || pending.ambiguous
                || pending.answered
            {
                continue;
            }
            if pending.perm.is_some() {
                permission = true;
            } else if pending.kind == "question" {
                question = true;
            }
        }
        if permission {
            Some(Phase::AwaitingPermission)
        } else if question {
            Some(Phase::AwaitingAnswer)
        } else {
            None
        }
    }

    pub fn dynamic_request_id_for_item(
        &self,
        thread_id: &str,
        turn_id: &str,
        call_id: &str,
    ) -> Option<String> {
        self.pending.iter().find_map(|(request_id, pending)| {
            pending
                .dynamic
                .as_ref()
                .is_some_and(|dynamic| {
                    dynamic.call_id == call_id
                        && dynamic.thread_id == thread_id
                        && dynamic.turn_id == turn_id
                })
                .then(|| request_id.clone())
        })
    }

    /// Убрать динамическую карточку из ожидания, сохранив надгробие RPC id:
    /// повтор кадра не откроет вторую карточку, ответа больше не будет.
    pub fn retire_dynamic(&mut self, request_id: &str) -> bool {
        let Some(pending) = self.pending.get(request_id) else {
            return false;
        };
        if pending.dynamic.is_none() {
            return false;
        }
        let pending = self.pending.remove(request_id).unwrap();
        self.retire_rpc_of_pending(&pending, request_id);
        true
    }

    /// Середина хода сменилась: открытые динамические ожидания прошлого хода
    /// снимаются и переносятся в отдельную process-level защиту RPC id; нативные
    /// ожидания и их живые бронирования не затрагиваются.
    pub fn end_dynamic_turn(&mut self) {
        let dynamic: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.dynamic.is_some())
            .map(|(request_id, _)| request_id.clone())
            .collect();
        for request_id in dynamic {
            self.retire_dynamic(&request_id);
        }
    }

    /// Типизированный id этого запроса стал неоднозначным из-за конфликта.
    pub fn is_ambiguous(&self, request_id: &str) -> bool {
        self.pending
            .get(request_id)
            .is_some_and(|pending| pending.ambiguous)
    }

    // Строка ответа для записи в app-server; ожидание `resolved` — в задаче 7.
    pub fn answer(
        &mut self,
        request_id: &str,
        decision: &DecisionPayload,
    ) -> Result<Value, &'static str> {
        // Неоднозначный id: ответ не доказуемо принадлежит этому запросу.
        // Запрос прежнего процесса адресовать некому: его id у нового процесса
        // может означать уже другой запрос.
        let pending = self
            .pending
            .get_mut(request_id)
            .ok_or("request_not_pending")?;
        if pending.ambiguous {
            return Err("rpc_id_collision");
        }
        if pending.answered || pending.generation != self.generation {
            return Err("request_not_pending");
        }
        if let Some(dynamic) = pending.dynamic.as_mut() {
            let selected = dynamic
                .question
                .map_decision(decision)
                .map_err(|_| "decision_mismatch")?;
            let result = serde_json::json!({
                "success": true,
                "structuredContent": { "selected": selected.clone() },
            });
            dynamic.selected = Some(selected);
            pending.answered = true;
            return Ok(RpcClient::result(&pending.rpc_id, result));
        }
        let result = match (pending.perm, decision) {
            (Some(perm), DecisionPayload::Permission { behavior, .. }) => {
                permission_answer(perm, pending, behavior.clone())
            }
            (None, DecisionPayload::Question { answers }) => question_answer(pending, answers),
            _ => return Err("decision_mismatch"),
        };
        pending.answered = true;
        Ok(RpcClient::result(&pending.rpc_id, result))
    }

    pub fn on_resolved(&mut self, rpc_id: &RpcId) -> Option<Resolved> {
        if self.retired.contains(rpc_id) {
            // Завершённый или отказанный динамический id уже не живой запрос:
            // чужой resolved не снимает его защиту и ничего не доказывает.
            return None;
        }
        if let Some(occupant) = self.rpc_index.get(rpc_id)
            && occupant.kind.is_dynamic()
        {
            // У динамического вызова нет serverRequest/resolved; чужой resolved
            // не закрывает ожидание, не снимает надгробие и не доказывает завершение.
            return None;
        }
        let occupant = self.rpc_index.remove(rpc_id)?;
        if occupant.generation != self.generation {
            return None;
        }
        match self.pending.remove(&occupant.request_id) {
            // Под ключом, на который ссылается надгробие, может жить другой
            // запрос (другой типизированный id): его не трогаем и чужой
            // resolved доказательством не называем.
            Some(pending)
                if pending.rpc_id == *rpc_id && pending.generation == occupant.generation =>
            {
                if pending.ambiguous || occupant.ambiguous {
                    Some(Resolved::Ambiguous {
                        request_id: occupant.request_id,
                    })
                } else if pending.answered {
                    Some(Resolved::Ours {
                        request_id: occupant.request_id,
                    })
                } else {
                    Some(Resolved::Cleared {
                        request_id: occupant.request_id,
                    })
                }
            }
            Some(pending) => {
                self.pending.insert(occupant.request_id.clone(), pending);
                None
            }
            None => None,
        }
    }

    // Карточки нет и не будет: сервер получает отказ, запрос забывается.
    pub fn refuse(&mut self, request_id: &str) -> Option<Value> {
        let pending = self.pending.remove(request_id)?;
        if pending.dynamic.is_some() {
            self.retire_rpc_of_pending(&pending, request_id);
        }
        // Запись в индексе остаётся надгробием до `resolved` (или смены поколения):
        // повторное использование id и поздний resolved не должны встретить чужой запрос.
        if pending.answered || pending.ambiguous || pending.generation != self.generation {
            return None;
        }
        if pending.dynamic.is_some() {
            let result = serde_json::json!({
                "success": false,
                "errorMessage": "Multiple-choice question was closed.",
            });
            return Some(RpcClient::result(&pending.rpc_id, result));
        }
        let result = match pending.perm {
            Some(perm) => permission_answer(perm, &pending, PermissionBehavior::Deny),
            None => serde_json::json!({"answers": {}}),
        };
        Some(RpcClient::result(&pending.rpc_id, result))
    }

    // Запросы субагентов к концу главного хода: их карточки закрыты, а ход
    // ребёнка сервер сам не завершает, и без ответа он ждёт вечно.
    pub fn refuse_subagents(&mut self) -> Vec<Value> {
        let open: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.payload["agent"] == "subagent")
            .map(|(request_id, _)| request_id.clone())
            .collect();
        open.iter()
            .filter_map(|request_id| self.refuse(request_id))
            .collect()
    }

    // Прерывание с неизвестным исходом: карточки закрыты, а сервер запросы мог и не
    // снять. Отказ получают все, иначе живой ход ждал бы ответа вечно.
    pub fn refuse_all(&mut self) -> Vec<Value> {
        let open: Vec<String> = self.pending.keys().cloned().collect();
        open.iter()
            .filter_map(|request_id| self.refuse(request_id))
            .collect()
    }

    // Прерывание: хозяин уже закрыл запросы, главные сервер снимает сам.
    // Бронирования id остаются до реальной замены процесса: тот же процесс может
    // прислать поздний ответ/повтор на прежде занятый номер.
    pub fn drop_all(&mut self) {
        let dynamic: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.dynamic.is_some())
            .map(|(request_id, _)| request_id.clone())
            .collect();
        for request_id in dynamic {
            self.retire_dynamic(&request_id);
        }
        self.pending.clear();
    }

    pub fn drain_diagnostics(&mut self) -> Vec<AdapterEvent> {
        std::mem::take(&mut self.diagnostics)
    }
}

impl Default for Requests {
    fn default() -> Self {
        Self::new()
    }
}

// Отказ без предложенного `decline` прерывает и ход: помечаем карточку.
fn decline_offered(available: &Option<Value>) -> bool {
    match available {
        None => true,
        Some(Value::Array(decisions)) => decisions.iter().any(|decision| decision == "decline"),
        Some(_) => true,
    }
}

fn input_without_ids(params: &Value) -> Value {
    match params.as_object() {
        Some(map) => map
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "threadId" | "turnId" | "itemId"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<serde_json::Map<String, Value>>()
            .into(),
        None => Value::Null,
    }
}

fn command_payload(params: &Value, item_id: &str, agent: &str) -> Value {
    let available = params.get("availableDecisions").cloned();
    serde_json::json!({
        "tool_name": "shell",
        "command": params.get("command").cloned().unwrap_or(Value::Null),
        "cwd": params.get("cwd").cloned().unwrap_or(Value::Null),
        "reason": params.get("reason").cloned().unwrap_or(Value::Null),
        "command_actions": params.get("commandActions").cloned().unwrap_or(Value::Null),
        "available_decisions": available.clone().unwrap_or(Value::Null),
        "network": params.get("networkApprovalContext").cloned().unwrap_or(Value::Null),
        "input": input_without_ids(params),
        "tool_use_id": item_id,
        "agent": agent,
        "deny_also_interrupts": !decline_offered(&available),
    })
}

fn file_change_payload(params: &Value, item_id: &str, ctx: &RouteCtx) -> Value {
    serde_json::json!({
        "tool_name": "apply_patch",
        "changes": ctx.item.and_then(|item| item.get("changes").cloned()).unwrap_or(Value::Null),
        "reason": params.get("reason").cloned().unwrap_or(Value::Null),
        "grant_root": params.get("grantRoot").cloned().unwrap_or(Value::Null),
        "tool_use_id": item_id,
        "agent": ctx.agent,
        "deny_also_interrupts": false,
    })
}

fn permissions_payload(params: &Value, item_id: &str, agent: &str) -> Value {
    serde_json::json!({
        "tool_name": "permissions",
        "permissions": params.get("permissions").cloned().unwrap_or(Value::Null),
        "reason": params.get("reason").cloned().unwrap_or(Value::Null),
        "cwd": params.get("cwd").cloned().unwrap_or(Value::Null),
        "tool_use_id": item_id,
        "agent": agent,
        "deny_also_interrupts": false,
    })
}

fn elicitation_payload(params: &Value, item_id: &str, agent: &str) -> Value {
    serde_json::json!({
        "tool_name": "mcp_elicitation",
        "server": params.get("server").or_else(|| params.get("serverName")).cloned().unwrap_or(Value::Null),
        "message": params.get("message").cloned().unwrap_or(Value::Null),
        "mode": params.get("mode").cloned().unwrap_or(Value::Null),
        "url": params.get("url").cloned().unwrap_or(Value::Null),
        "command": tool_arguments(params),
        "schema": params
            .get("requestedSchema")
            .or_else(|| params.get("schema"))
            .cloned()
            .unwrap_or(Value::Null),
        "tool_use_id": item_id,
        "agent": agent,
    })
}

// Аргументы вызова инструмента MCP для карточки: владелец видит, что разрешает.
fn tool_arguments(params: &Value) -> Value {
    let meta = &params["_meta"];
    match meta
        .get("tool_params")
        .or_else(|| meta.get("tool_params_display"))
    {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(text)) => text.as_str().into(),
        Some(other) => serde_json::to_string_pretty(other)
            .map(Value::from)
            .unwrap_or(Value::Null),
    }
}

fn question_payload(params: &Value, item_id: &str, agent: &str) -> (Value, Vec<(String, String)>) {
    let mut map = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let questions: Vec<Value> = params
        .get("questions")
        .and_then(Value::as_array)
        .map(|questions| {
            questions
                .iter()
                .enumerate()
                .map(|(index, question)| {
                    let codex_id = question.get("id").and_then(Value::as_str).unwrap_or_default();
                    let canterlot_id = if !codex_id.is_empty() && seen.insert(codex_id.to_owned()) {
                        codex_id.to_owned()
                    } else {
                        format!("q{index}")
                    };
                    map.push((canterlot_id.clone(), codex_id.to_owned()));
                    let options = match question.get("options") {
                        Some(Value::Array(options)) => Value::Array(
                            options
                                .iter()
                                .map(|option| {
                                    serde_json::json!({
                                        "label": option.get("label").cloned().unwrap_or(Value::Null),
                                        "description": option.get("description").cloned().unwrap_or(Value::Null),
                                    })
                                })
                                .collect(),
                        ),
                        _ => Value::Null,
                    };
                    let has_options = question
                        .get("options")
                        .and_then(Value::as_array)
                        .is_some();
                    serde_json::json!({
                        "id": canterlot_id,
                        "text": question.get("question").cloned().unwrap_or(Value::Null),
                        "header": question.get("header").cloned().unwrap_or(Value::Null),
                        "options": options,
                        "multi_select": false,
                        "allow_custom": question.get("isOther").and_then(Value::as_bool).unwrap_or(false)
                            || !has_options,
                        "is_secret": question.get("isSecret").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (
        serde_json::json!({
            "questions": questions,
            "tool_use_id": item_id,
            "agent": agent,
        }),
        map,
    )
}

fn permission_answer(perm: PermKind, pending: &Pending, behavior: PermissionBehavior) -> Value {
    match (perm, behavior) {
        (PermKind::Command, PermissionBehavior::Allow) => {
            serde_json::json!({"decision": "accept"})
        }
        (PermKind::FileChange, PermissionBehavior::Allow) => {
            serde_json::json!({"decision": "accept"})
        }
        (PermKind::Command, PermissionBehavior::Deny) => {
            if decline_offered(&pending.available_decisions) {
                serde_json::json!({"decision": "decline"})
            } else {
                serde_json::json!({"decision": "cancel"})
            }
        }
        (PermKind::FileChange, PermissionBehavior::Deny) => {
            serde_json::json!({"decision": "decline"})
        }
        (PermKind::Permissions, PermissionBehavior::Allow) => {
            serde_json::json!({"permissions": pending.requested, "scope": "turn"})
        }
        (PermKind::Permissions, PermissionBehavior::Deny) => {
            serde_json::json!({"permissions": {}, "scope": "turn"})
        }
        (PermKind::Elicitation, PermissionBehavior::Allow) => {
            serde_json::json!({"action": "accept", "content": null, "_meta": null})
        }
        (PermKind::McpToolApproval, PermissionBehavior::Allow) => {
            serde_json::json!({"action": "accept", "content": {}, "_meta": null})
        }
        (PermKind::Elicitation | PermKind::McpToolApproval, PermissionBehavior::Deny) => {
            elicitation_decline()
        }
    }
}

fn elicitation_decline() -> Value {
    serde_json::json!({"action": "decline", "content": null, "_meta": null})
}

const ELICITATION_MODES: [&str; 5] = [
    "form",
    "openai/form",
    "openaiForm",
    "url",
    "openai/userVerification",
];

fn elicitation_mode(params: &Value) -> &str {
    params
        .get("mode")
        .and_then(Value::as_str)
        .filter(|mode| ELICITATION_MODES.contains(mode))
        .unwrap_or("unknown")
}

// Подтверждение вызова инструмента MCP самим Codex: форма без полей с меткой
// `_meta.codex_approval_kind` (имена из строк бинарника 0.164, живого кадра нет).
fn mcp_tool_approval(params: &Value) -> bool {
    let form = matches!(
        params.get("mode").and_then(Value::as_str),
        Some("form" | "openai/form" | "openaiForm")
    );
    let approval_kind = params["_meta"]["codex_approval_kind"]
        .as_str()
        .is_some_and(|kind| !kind.is_empty());
    let no_fields = params["requestedSchema"]["properties"]
        .as_object()
        .is_some_and(|fields| fields.is_empty());
    form && approval_kind && no_fields
}

// Карточкой идут url и подтверждения инструментов MCP: их ответ не несёт полей,
// а решение принимает владелец по тексту и аргументам вызова. Настоящие формы и
// openai/userVerification требуют полей или доказательства, которых PWA не
// собирает, поэтому отклоняются сразу.
fn elicitation_acceptable(params: &Value) -> bool {
    params.get("mode").and_then(Value::as_str) == Some("url") || mcp_tool_approval(params)
}

fn question_answer(pending: &Pending, answers: &BTreeMap<String, AnswerValue>) -> Value {
    let mut out = serde_json::Map::new();
    for (canterlot_id, codex_id) in &pending.question_map {
        let values: Vec<String> = match answers.get(canterlot_id) {
            Some(AnswerValue::Single(value)) => vec![value.clone()],
            Some(AnswerValue::Multiple(values)) => values.clone(),
            None => continue,
        };
        out.insert(codex_id.clone(), serde_json::json!({"answers": values}));
    }
    serde_json::json!({"answers": out})
}
