//! Одноразовое типизированное доказательство устоявшейся границы Pi 1.10.0:
//! компактный свидетель гейта плюс сверка с закреплённым файлом по правилам
//! захвата (`sessions::capture`). Модуль ничего не публикует и не вызывает Pi;
//! доказательства здесь только собираются и отдаются ровно один раз
//! вызывающему адаптеру для будущей публикации манифеста. Сырое содержимое,
//! пути, nonce и идентификаторы в отладку и журналы не попадают.

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::fmt;
use std::path::PathBuf;
use uuid::Uuid;

use super::sessions::capture::SettledFileEvidence;
use super::sessions::checkpoint::{MAX_CHECKPOINT_BYTES, UserInputFingerprint};
use crate::adapter::StartSpec;

/// Корень доверия допустим только у свежего создания в корневом каталоге
/// этого запуска. Продолжение и форк отклоняются без проверки файла:
/// авторитетного прежнего корня создателя в данных запуска нет, а путь из
/// ответа Pi или заголовка файла им не является — даже если файл выглядит
/// полностью валидным. Обычный запуск доказательства не касается.
pub(crate) fn settled_creator_root(
    spec: &StartSpec,
    canonical_root: Option<PathBuf>,
) -> Option<PathBuf> {
    if spec.native_conversation_id.is_some() || spec.fork.is_some() {
        return None;
    }
    canonical_root
}

/// Статус-ключ свидетеля в кадрах `extension_ui_request`.
pub const SETTLED_STATUS_KEY: &str = "canterlot-settled";
/// Единственная точная версия Pi, для которой свидетель доказан.
pub const SETTLED_VERSION: (u32, u32, u32) = (1, 10, 0);

const MAX_WITNESS_CHARS: usize = 4096;
const MAX_ID_CHARS: usize = 512;
const MAX_PATH_CHARS: usize = 2048;
const MAX_CWD_CHARS: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WitnessKind {
    Start,
    Settled,
    Confirm,
}

/// Разобранный свидетель гейта: только итоги и привязки, без содержимого
/// записей. Непрозрачна для отладки: nonce, пути и идентификаторы наружу
/// не выходят.
pub struct Witness {
    pub kind: WitnessKind,
    pub seq: u64,
    nonce: String,
    pid: u32,
    session_id: String,
    session_file: String,
    cwd: String,
    leaf: Option<String>,
    idle: bool,
    pending: bool,
    count: Option<u64>,
    count_api: Option<u64>,
    has_count_api: bool,
    digest: Option<[u8; 32]>,
    canonical_bytes: Option<u64>,
    refused: Option<String>,
    req: Option<String>,
    bound_mismatch: bool,
}

impl fmt::Debug for Witness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Witness")
            .field("kind", &self.kind)
            .field("seq", &self.seq)
            .field("count", &self.count)
            .field("refused", &self.refused.is_some())
            .finish_non_exhaustive()
    }
}

fn valid_token(text: &str, max_chars: usize) -> bool {
    !text.is_empty() && text.len() <= max_chars && text.chars().all(|ch| !ch.is_control())
}

fn hex32(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn hex_digest(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = text.as_bytes();
    for (index, slot) in out.iter_mut().enumerate() {
        let hi = (bytes[2 * index] as char).to_digit(16)? as u8;
        let lo = (bytes[2 * index + 1] as char).to_digit(16)? as u8;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn json_string<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn json_count(object: &serde_json::Map<String, Value>, key: &str) -> Option<Option<u64>> {
    match object.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(value) => value.as_u64().map(Some),
    }
}

/// Строгий разбор свидетеля: размеры, типы и формы проверяются до любого
/// использования; лишнее или искажённое — отказ разбора, а не догадка.
pub fn parse_witness(text: &str) -> Option<Witness> {
    if text.is_empty() || text.len() > MAX_WITNESS_CHARS {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    if object.get("v").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let kind = match json_string(object, "kind")? {
        "start" => WitnessKind::Start,
        "settled" => WitnessKind::Settled,
        "confirm" => WitnessKind::Confirm,
        _ => return None,
    };
    let seq = object.get("seq").and_then(Value::as_u64)?;
    if seq == 0 {
        return None;
    }
    let nonce = json_string(object, "nonce")?;
    if !hex32(nonce) {
        return None;
    }
    let pid_raw = object.get("pid").and_then(Value::as_u64)?;
    let pid = u32::try_from(pid_raw).ok()?;
    if pid == 0 {
        return None;
    }
    let session_id = json_string(object, "sessionId")?;
    let session_file = json_string(object, "sessionFile")?;
    let cwd = json_string(object, "cwd")?;
    if !valid_token(session_id, MAX_ID_CHARS)
        || !valid_token(session_file, MAX_PATH_CHARS)
        || !valid_token(cwd, MAX_CWD_CHARS)
    {
        return None;
    }
    let leaf = match object.get("leaf") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if valid_token(text, MAX_ID_CHARS) => Some(text.clone()),
        _ => return None,
    };
    let idle = object.get("idle").and_then(Value::as_bool)?;
    let pending = object.get("pending").and_then(Value::as_bool)?;
    let has_count_api = object.get("hasCountApi").and_then(Value::as_bool)?;
    let count = json_count(object, "count")?;
    let count_api = json_count(object, "countApi")?;
    let canonical_bytes = json_count(object, "canonicalBytes")?;
    let digest = match object.get("digest") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(hex_digest(text)?),
        _ => return None,
    };
    let refused = match object.get("refused") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if valid_token(text, 64) => Some(text.clone()),
        _ => return None,
    };
    let req = match object.get("req") {
        None | Some(Value::Null) => None,
        Some(Value::String(text))
            if !text.is_empty()
                && text.len() <= 64
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-') =>
        {
            Some(text.clone())
        }
        _ => return None,
    };
    let bound_mismatch = match object.get("boundMismatch") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        _ => return None,
    };
    // У принятого свидетеля итоги полны и в пределах тех же крышек, что у
    // захвата: свидетель не может обещать больше, чем файловая проверка примет.
    if refused.is_none()
        && (count.is_none_or(|count| count > 4096)
            || canonical_bytes.is_none_or(|bytes| bytes > MAX_CHECKPOINT_BYTES as u64)
            || digest.is_none()
            || leaf.is_none())
    {
        return None;
    }
    Some(Witness {
        kind,
        seq,
        nonce: nonce.to_owned(),
        pid,
        session_id: session_id.to_owned(),
        session_file: session_file.to_owned(),
        cwd: cwd.to_owned(),
        leaf,
        idle,
        pending,
        count,
        count_api,
        has_count_api,
        digest,
        canonical_bytes,
        refused,
        req,
        bound_mismatch,
    })
}

impl Witness {
    /// Пригодность для устоявшейся границы: не отказ, покой без ожидания,
    /// счёт по API совпал со списком, привязка сессии не менялась.
    pub fn usable_settled(&self) -> bool {
        self.refused.is_none()
            && !self.bound_mismatch
            && self.idle
            && !self.pending
            && self.has_count_api
            && self.count.is_some()
            && self.count == self.count_api
            && self.digest.is_some()
            && self.canonical_bytes.is_some()
            && self.leaf.is_some()
    }

    /// Ядро свидетеля неизменно между устоявшимся и подтверждающим кадрами:
    /// nonce, процесс, сессия, каталог, лист, счёт, байты и дайджест.
    pub fn core_matches(&self, other: &Witness) -> bool {
        self.nonce == other.nonce
            && self.pid == other.pid
            && self.session_id == other.session_id
            && self.session_file == other.session_file
            && self.cwd == other.cwd
            && self.leaf == other.leaf
            && self.count == other.count
            && self.canonical_bytes == other.canonical_bytes
            && self.digest == other.digest
    }

    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn session_file(&self) -> &str {
        &self.session_file
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn req(&self) -> Option<&str> {
        self.req.as_deref()
    }

    pub fn count(&self) -> Option<u64> {
        self.count
    }

    pub fn is_refused(&self) -> bool {
        self.refused.is_some()
    }

    pub fn bound_mismatch(&self) -> bool {
        self.bound_mismatch
    }

    /// Счёт по API присутствует и совпал со списком: список при этом уже
    /// ограничен потолком числа до клонирования.
    pub fn counts_agree(&self) -> bool {
        self.has_count_api && self.count.is_some() && self.count == self.count_api
    }
}

/// Привязка процесса, которую адаптер знает из собственного запуска:
/// исполнение и поколение, эпоха процесса, nonce и pid запуска, точная
/// версия, закреплённый файл, нативный id и фактический каталог.
pub struct SettledBinding {
    execution_id: Uuid,
    generation: u64,
    process_epoch: Uuid,
    nonce: String,
    pid: u32,
    start_ticks: u64,
    version: (u32, u32, u32),
    session_root: PathBuf,
    pinned_path: PathBuf,
    session_id: String,
    cwd: String,
}

impl SettledBinding {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        execution_id: Uuid,
        generation: u64,
        process_epoch: Uuid,
        nonce: String,
        pid: u32,
        start_ticks: u64,
        version: (u32, u32, u32),
        session_root: PathBuf,
        pinned_path: PathBuf,
        session_id: String,
        cwd: String,
    ) -> Self {
        Self {
            execution_id,
            generation,
            process_epoch,
            nonce,
            pid,
            start_ticks,
            version,
            session_root,
            pinned_path,
            session_id,
            cwd,
        }
    }

    pub fn session_root(&self) -> &std::path::Path {
        &self.session_root
    }

    pub fn pinned_path(&self) -> &std::path::Path {
        &self.pinned_path
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn execution_id(&self) -> Uuid {
        self.execution_id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn process_epoch(&self) -> Uuid {
        self.process_epoch
    }

    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn start_ticks(&self) -> u64 {
        self.start_ticks
    }
}

impl fmt::Debug for SettledBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Пути, nonce и идентификаторы в отладку не попадают.
        f.debug_struct("SettledBinding")
            .field("generation", &self.generation)
            .field("version", &self.version)
            .field("start_ticks", &self.start_ticks)
            .finish_non_exhaustive()
    }
}

/// Собранное доказательство одного принятого обычного текстового хода:
/// привязка запуска и команды, отпечаток переданного текста, удержанный
/// снимок файла и упорядоченные границы «до» и «сквозь». Отдаётся ровно
/// один раз владельцу-адаптеру; в отладку и журналы не выходит.
pub struct SettledSourceEvidence {
    binding: SettledBinding,
    command_id: Uuid,
    attempt: u32,
    fingerprint: UserInputFingerprint,
    witness_digest: [u8; 32],
    witness_bytes: u64,
    witness_count: u64,
    witness_leaf: String,
    snapshot: SettledFileEvidence,
}

impl SettledSourceEvidence {
    pub fn execution_id(&self) -> Uuid {
        self.binding.execution_id
    }

    pub fn generation(&self) -> u64 {
        self.binding.generation
    }

    pub fn process_epoch(&self) -> Uuid {
        self.binding.process_epoch
    }

    pub fn command_id(&self) -> Uuid {
        self.command_id
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn fingerprint(&self) -> UserInputFingerprint {
        self.fingerprint
    }

    pub fn session_id(&self) -> &str {
        &self.binding.session_id
    }

    pub fn cwd(&self) -> &str {
        &self.binding.cwd
    }

    pub fn version(&self) -> (u32, u32, u32) {
        self.binding.version
    }

    pub fn pid(&self) -> u32 {
        self.binding.pid
    }

    pub fn start_ticks(&self) -> u64 {
        self.binding.start_ticks
    }

    pub fn nonce(&self) -> &str {
        &self.binding.nonce
    }

    /// Граница «до» из среза якоря: лист, счёт и дайджест префикса.
    pub fn before_leaf(&self) -> Option<&str> {
        self.snapshot.prefix_cut().prefix_leaf_id.as_deref()
    }

    pub fn before_entry_count(&self) -> usize {
        self.snapshot.prefix_cut().prefix_entry_count
    }

    pub fn before_byte_len(&self) -> usize {
        self.snapshot.prefix_cut().prefix_byte_len
    }

    pub fn before_sha256(&self) -> [u8; 32] {
        self.snapshot.prefix_cut().prefix_sha256
    }

    /// Граница «сквозь» из снимка: лист, счёт, байты и дайджест всего файла.
    pub fn through_leaf(&self) -> &str {
        &self.snapshot.settled().leaf_id
    }

    pub fn through_entry_count(&self) -> usize {
        self.snapshot.settled().entry_count
    }

    pub fn through_byte_len(&self) -> usize {
        self.snapshot.settled().byte_len
    }

    pub fn through_sha256(&self) -> [u8; 32] {
        self.snapshot.settled().sha256
    }

    pub fn anchor_entry_id(&self) -> &str {
        &self.snapshot.prefix_cut().anchor_entry_id
    }

    pub fn anchor_parent_id(&self) -> Option<&str> {
        self.snapshot.prefix_cut().anchor_parent_id.as_deref()
    }

    pub fn witness_digest(&self) -> [u8; 32] {
        self.witness_digest
    }

    pub fn witness_bytes(&self) -> u64 {
        self.witness_bytes
    }

    pub fn witness_count(&self) -> u64 {
        self.witness_count
    }

    pub fn witness_leaf(&self) -> &str {
        &self.witness_leaf
    }

    /// Удержанный снимок: байты, снимок и срез префикса одним объектом.
    pub fn snapshot(&self) -> &SettledFileEvidence {
        &self.snapshot
    }

    /// Канонический корень хранилища свежего создания из привязки запуска:
    /// только для отпечатка хранилища в публикации, путь наружу не уходит.
    pub fn session_root(&self) -> &std::path::Path {
        &self.binding.session_root
    }

    /// Закреплённый файл сессии из привязки запуска: именно его строка —
    /// нативная идентичность провода у Pi (`Started.native_conversation_id`
    /// и сверка хаба), а не UUID заголовка JSONL.
    pub fn pinned_session_path(&self) -> &std::path::Path {
        &self.binding.pinned_path
    }
}

impl fmt::Debug for SettledSourceEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Байты, пути, nonce и идентификаторы в отладку не попадают.
        f.debug_struct("SettledSourceEvidence")
            .field("attempt", &self.attempt)
            .field("entry_count", &self.through_entry_count())
            .field("byte_len", &self.through_byte_len())
            .finish_non_exhaustive()
    }
}

/// Единое разовое доказательство для публикации поздней точки разреза.
/// Единицы здесь не взаимозаменяемы: переданный отпечаток — SHA-256 байтов
/// именно текста (`UserInputFingerprint` у Pi и есть он), граница «сквозь»/
/// «до» — дайджесты префиксов сырого файла снимка, а не дайджест канонического
/// тела свидетеля без заголовка; хранилище и каталог — отпечатки путей
/// привязки запуска, а не строк из кадра. Нативная идентичность провода у Pi
/// — строка закреплённого файла из привязки запуска (та же, что адаптер сам
/// назвал в `Started` и хаб сверяет побайтно), а UUID заголовка сессии —
/// только внутренняя валидация корня и файла здесь, в провод и манифест он
/// не входит. Свежесть истинна по построению: доказательство собирается
/// только для свежего создания.
pub(crate) fn late_evidence_of(
    evidence: &SettledSourceEvidence,
) -> crate::adapter::LateSettledEvidence {
    use std::os::unix::ffi::OsStrExt as _;
    let path_digest =
        |path: &std::path::Path| -> [u8; 32] { Sha256::digest(path.as_os_str().as_bytes()).into() };
    crate::adapter::LateSettledEvidence {
        harness: crate::native_checkpoint::NativeCheckpointHarness::Pi,
        execution_id: evidence.execution_id(),
        generation: evidence.generation(),
        command_id: evidence.command_id(),
        attempt: evidence.attempt(),
        native_session_id: evidence
            .pinned_session_path()
            .to_string_lossy()
            .into_owned(),
        pid: evidence.pid(),
        start_ticks: evidence.start_ticks(),
        store_sha256: path_digest(evidence.session_root()),
        cwd_sha256: Sha256::digest(evidence.cwd().as_bytes()).into(),
        transmitted_sha256: evidence.fingerprint().0,
        anchor_sha256: Sha256::digest(evidence.anchor_entry_id().as_bytes()).into(),
        before_sha256: evidence.before_sha256(),
        before_count: evidence.before_entry_count() as u64,
        through_sha256: evidence.through_sha256(),
        through_count: evidence.through_entry_count() as u64,
        fresh: true,
    }
}

/// Собрать доказательство только при полном совпадении: оба свидетеля годны
/// и равны ядром, привязка запуска та же, а тело файла без заголовка даёт тот
/// же дайджест, байты, счёт и лист, что обещал свидетель. Любое расхождение —
/// `None`: ход при этом завершается обычным путём без доказательства.
pub fn complete(
    binding: SettledBinding,
    command_id: Uuid,
    attempt: u32,
    fingerprint: UserInputFingerprint,
    settled: &Witness,
    confirm: &Witness,
    file: SettledFileEvidence,
) -> Option<SettledSourceEvidence> {
    if binding.version != SETTLED_VERSION
        || attempt == 0
        || attempt > i32::MAX as u32
        || command_id == Uuid::nil()
        || fingerprint.0 == [0u8; 32]
        || settled.kind != WitnessKind::Settled
        || confirm.kind != WitnessKind::Confirm
        || !settled.usable_settled()
        || !confirm.usable_settled()
        || !settled.core_matches(confirm)
    {
        return None;
    }
    let pinned_text = binding.pinned_path.to_str()?;
    if settled.nonce != binding.nonce
        || settled.pid != binding.pid
        || settled.session_id != binding.session_id
        || settled.session_file != pinned_text
        || settled.cwd != binding.cwd
    {
        return None;
    }
    let bytes = file.bytes();
    let header_end = bytes.iter().position(|byte| *byte == b'\n')? + 1;
    let body = &bytes[header_end..];
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&Sha256::digest(body));
    let line_count = body.iter().filter(|byte| **byte == b'\n').count() as u64;
    let settled_snapshot = file.settled();
    if digest != settled.digest?
        || body.len() as u64 != settled.canonical_bytes?
        || line_count != settled.count?
        || settled_snapshot.entry_count as u64 != settled.count?
        || settled_snapshot.session_id != binding.session_id
        || settled_snapshot.cwd != binding.cwd
        || Some(settled_snapshot.leaf_id.as_str()) != settled.leaf.as_deref()
    {
        return None;
    }
    let cut = file.prefix_cut();
    if cut.session_id != binding.session_id || cut.cwd != binding.cwd {
        return None;
    }
    Some(SettledSourceEvidence {
        witness_leaf: settled.leaf.clone()?,
        witness_digest: settled.digest?,
        witness_bytes: settled.canonical_bytes?,
        witness_count: settled.count?,
        binding,
        command_id,
        attempt,
        fingerprint,
        snapshot: file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::pi::sessions::capture::{
        PinnedSessionExpectation, capture_pre_turn_cursor, verify_settled_after_turn,
    };
    use crate::adapter::pi::sessions::checkpoint::user_input_fingerprint;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    const SID: &str = "00000000-0000-0000-0000-000000000001";
    const NAME: &str = "2026-12-02T05-47-05-674Z_00000000-0000-0000-0000-000000000001.jsonl";
    const CWD: &str = "/srv/pi-test/project";
    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn header() -> String {
        json!({"type": "session", "version": 3, "id": SID,
               "timestamp": "2026-12-02T05:47:05.674Z", "cwd": CWD})
        .to_string()
    }

    fn line(value: Value) -> String {
        value.to_string()
    }

    fn preamble_and_first_pair() -> Vec<String> {
        vec![
            header(),
            line(json!({"type": "model_change", "id": "m1", "parentId": null,
                        "timestamp": "2026-12-02T05:47:05.674Z",
                        "provider": "fake-provider", "modelId": "fake-model"})),
            line(
                json!({"type": "thinking_level_change", "id": "t1", "parentId": "m1",
                        "timestamp": "2026-12-02T05:47:05.674Z", "thinkingLevel": "off"}),
            ),
            line(json!({"type": "message", "id": "s1", "parentId": "t1",
                        "timestamp": "2026-12-02T05:47:05.674Z",
                        "message": {"role": "system", "content": "",
                                    "sections": {"preamble": "boot", "cwd": "work"},
                                    "timestamp": 1760000000000i64}})),
            line(json!({"type": "message", "id": "u1", "parentId": "s1",
                        "timestamp": "2026-12-02T05:47:05.674Z",
                        "message": {"role": "user",
                                    "content": [{"type": "text", "text": "alpha"}],
                                    "timestamp": 1760000000000i64}})),
            line(json!({"type": "message", "id": "a1", "parentId": "u1",
                        "timestamp": "2026-12-02T05:47:06.674Z",
                        "message": {"role": "assistant",
                                    "content": [{"type": "text", "text": "answer one",
                                                 "textSignature": "{\"v\":1,\"id\":\"msg1\"}"}],
                                    "api": "openai-responses", "provider": "fake-provider",
                                    "model": "fake-model", "stopReason": "stop",
                                    "timestamp": 1760000001000i64}})),
        ]
    }

    fn second_pair() -> Vec<String> {
        vec![
            line(json!({"type": "message", "id": "u2", "parentId": "a1",
                        "timestamp": "2026-12-02T05:47:07.674Z",
                        "message": {"role": "user",
                                    "content": [{"type": "text", "text": "beta"}],
                                    "timestamp": 1760000002000i64}})),
            line(json!({"type": "message", "id": "a2", "parentId": "u2",
                        "timestamp": "2026-12-02T05:47:08.674Z",
                        "message": {"role": "assistant",
                                    "content": [{"type": "text", "text": "answer two",
                                                 "textSignature": "{\"v\":1,\"id\":\"msg2\"}"}],
                                    "api": "openai-responses", "provider": "fake-provider",
                                    "model": "fake-model", "stopReason": "stop",
                                    "timestamp": 1760000003000i64}})),
        ]
    }

    fn bytes_of(lines: &[String]) -> Vec<u8> {
        let mut text = lines.join("\n");
        text.push('\n');
        text.into_bytes()
    }

    struct Fx {
        _dir: TempDir,
        root: PathBuf,
        pinned: PathBuf,
    }

    fn expectation<'a>(fx: &'a Fx) -> PinnedSessionExpectation<'a> {
        PinnedSessionExpectation {
            session_root: &fx.root,
            pinned_session_path: &fx.pinned,
            session_id: SID,
            cwd: CWD,
        }
    }

    /// Курсору перед вторым ходом отвечает файл с первой парой; затем файл
    /// дописывается второй парой, и доказательство берётся из снимка.
    fn settled_file(text: &str) -> (Fx, SettledFileEvidence, Vec<u8>) {
        let dir = TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let pinned = root.join(NAME);
        let fx = Fx {
            _dir: dir,
            root,
            pinned,
        };
        let mut lines = preamble_and_first_pair();
        fs::write(&fx.pinned, bytes_of(&lines)).unwrap();
        let cursor = capture_pre_turn_cursor(&expectation(&fx), None).unwrap();
        lines.extend(second_pair());
        let all = bytes_of(&lines);
        fs::write(&fx.pinned, &all).unwrap();
        let file =
            verify_settled_after_turn(&cursor, &expectation(&fx), user_input_fingerprint(text))
                .unwrap();
        (fx, file, all)
    }

    fn body_of(all: &[u8]) -> &[u8] {
        let end = all.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        &all[end..]
    }

    fn witness_json(kind: &str, seq: u64, all: &[u8], leaf: &str, count: u64) -> String {
        let body = body_of(all);
        json!({
            "v": 1, "kind": kind, "seq": seq, "nonce": NONCE, "pid": 4242,
            "sessionId": SID, "sessionFile": "PINNED", "cwd": CWD,
            "leaf": leaf, "idle": true, "pending": false,
            "hasCountApi": true, "countApi": count, "count": count,
            "digest": hex(&Sha256::digest(body)), "canonicalBytes": body.len(),
        })
        .to_string()
    }

    fn binding_for(fx: &Fx) -> SettledBinding {
        SettledBinding::new(
            Uuid::parse_str("00000000-0000-0000-0000-0000000000e1").unwrap(),
            3,
            Uuid::parse_str("00000000-0000-0000-0000-0000000000e2").unwrap(),
            NONCE.to_owned(),
            4242,
            777,
            SETTLED_VERSION,
            fx.root.clone(),
            fx.pinned.clone(),
            SID.to_owned(),
            CWD.to_owned(),
        )
    }

    fn witnessed(text: &str) -> (Fx, Witness, Witness, SettledFileEvidence) {
        let (fx, file, all) = settled_file(text);
        let pinned_text = fx.pinned.to_string_lossy().to_string();
        let settled_text =
            witness_json("settled", 5, &all, "a2", 7).replace("PINNED", &pinned_text);
        let confirm_text =
            witness_json("confirm", 6, &all, "a2", 7).replace("PINNED", &pinned_text);
        (
            fx,
            parse_witness(&settled_text).unwrap(),
            parse_witness(&confirm_text).unwrap(),
            file,
        )
    }

    #[test]
    fn complete_binds_second_turn_and_repeated_text_by_cursor() {
        let (fx, settled, confirm, file) = witnessed("beta");
        let command = Uuid::parse_str("00000000-0000-0000-0000-0000000000aa").unwrap();
        let evidence = complete(
            binding_for(&fx),
            command,
            2,
            user_input_fingerprint("beta"),
            &settled,
            &confirm,
            file,
        )
        .expect("matching witnesses and file complete the evidence");
        assert_eq!(evidence.command_id(), command);
        assert_eq!(evidence.attempt(), 2);
        assert_eq!(evidence.generation(), 3);
        assert_eq!(evidence.anchor_entry_id(), "u2");
        assert_eq!(evidence.before_leaf(), Some("a1"));
        assert_eq!(evidence.through_leaf(), "a2");
        assert_eq!(evidence.through_entry_count(), 7);
        assert_eq!(evidence.before_entry_count(), 5);
        let debug = format!("{evidence:?}");
        assert!(!debug.contains(NONCE), "{debug}");
        assert!(!debug.contains(SID), "{debug}");
        assert!(!debug.contains(CWD), "{debug}");
        assert!(!debug.contains("beta"), "{debug}");
        assert!(!debug.contains("answer"), "{debug}");
    }

    #[test]
    fn late_evidence_uses_text_and_file_prefix_units_not_witness_body() {
        let (fx, settled, confirm, file) = witnessed("beta");
        let command = Uuid::parse_str("00000000-0000-0000-0000-0000000000aa").unwrap();
        let evidence = complete(
            binding_for(&fx),
            command,
            2,
            user_input_fingerprint("beta"),
            &settled,
            &confirm,
            file,
        )
        .expect("matching witnesses and file complete the evidence");
        let late = late_evidence_of(&evidence);
        // Идентичность провода Pi — закреплённый файл из привязки запуска,
        // тот самый, что адаптер назвал в `Started`; UUID заголовка — нет.
        assert_eq!(late.native_session_id, fx.pinned.to_string_lossy());
        assert_ne!(late.native_session_id, SID);
        assert_eq!(late.harness.code(), "pi");
        assert_eq!(late.command_id, command);
        assert_eq!(late.attempt, 2);
        assert_eq!(late.generation, 3);
        assert!(late.fresh, "Pi evidence exists only for fresh creation");
        // Переданное представление — байты именно обычного текста.
        let beta_digest: [u8; 32] = Sha256::digest(b"beta").into();
        assert_eq!(late.transmitted_sha256, beta_digest);
        assert_eq!(late.transmitted_sha256, evidence.fingerprint().0);
        // Границы — префиксы сырого файла, не тело свидетеля без заголовка.
        assert_eq!(late.before_sha256, evidence.before_sha256());
        assert_eq!(late.before_count, 5);
        assert_eq!(late.through_sha256, evidence.through_sha256());
        assert_eq!(late.through_count, 7);
        assert_ne!(late.through_sha256, evidence.witness_digest());
        // Якорь, хранилище и каталог представлены только отпечатками.
        let anchor_digest: [u8; 32] = Sha256::digest(evidence.anchor_entry_id().as_bytes()).into();
        assert_eq!(late.anchor_sha256, anchor_digest);
        let debug = format!("{late:?}");
        assert!(!debug.contains(SID), "{debug}");
        assert!(!debug.contains(CWD), "{debug}");
        assert!(!debug.contains("beta"), "{debug}");
    }

    #[test]
    fn mismatched_witness_or_binding_is_refused() {
        let command = Uuid::now_v7();
        // Чужой pid в привязке.
        let (fx, settled, confirm, file) = witnessed("beta");
        let mut bad = binding_for(&fx);
        bad.pid = 4243;
        assert!(
            complete(
                bad,
                command,
                1,
                user_input_fingerprint("beta"),
                &settled,
                &confirm,
                file,
            )
            .is_none()
        );
        // Подтверждение с другим ядром (лист уже сдвинулся).
        let (fx2, file2, all2) = settled_file("beta");
        let pinned_text = fx2.pinned.to_string_lossy().to_string();
        let settled2 = parse_witness(
            &witness_json("settled", 5, &all2, "a2", 7).replace("PINNED", &pinned_text),
        )
        .unwrap();
        let confirm2 = parse_witness(
            &witness_json("confirm", 6, &all2, "a1", 7).replace("PINNED", &pinned_text),
        )
        .unwrap();
        assert!(
            complete(
                binding_for(&fx2),
                command,
                1,
                user_input_fingerprint("beta"),
                &settled2,
                &confirm2,
                file2,
            )
            .is_none()
        );
        // Отказавший свидетель не годится даже при верном файле.
        let (fx3, _file3, _all3) = settled_file("beta");
        let pinned3 = fx3.pinned.to_string_lossy().to_string();
        let mut refused_text =
            witness_json("settled", 5, &_all3, "a2", 7).replace("PINNED", &pinned3);
        refused_text = refused_text.replace("\"digest\"", "\"refused\":\"size\",\"digest\"");
        let refused = parse_witness(&refused_text).unwrap();
        // Файл третьего фикстура не нужен: отказ виден уже по свидетелю.
        let (fx4, file4, _all4) = settled_file("beta");
        assert!(
            complete(
                binding_for(&fx4),
                command,
                1,
                user_input_fingerprint("beta"),
                &refused,
                &confirm2,
                file4,
            )
            .is_none()
        );
    }

    fn spec_with(
        native: Option<String>,
        fork: Option<crate::adapter::ForkSpec>,
    ) -> crate::adapter::StartSpec {
        crate::adapter::StartSpec {
            execution_id: Uuid::parse_str("00000000-0000-0000-0000-0000000000e1").unwrap(),
            generation: 1,
            workdir: std::path::PathBuf::from("/srv/pi-test/project"),
            native_conversation_id: native,
            profile: "pi".into(),
            model: "mock/m".into(),
            effort: "low".into(),
            permission_mode: "owner".into(),
            instructions: crate::adapter::InstructionSpec {
                mode: crate::adapter::InstructionMode::Clean,
                text: String::new(),
                preset_id: None,
                revision: 0,
                title: String::new(),
            },
            isolate_mcp: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            disable_claude_auto_memory: false,
            fork,
        }
    }

    #[test]
    fn creator_root_is_fresh_creation_only() {
        let dir = TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let creator = root.join("creator");
        fs::create_dir_all(&creator).unwrap();
        let canonical_creator = fs::canonicalize(&creator).unwrap();
        // Валидно выглядящий внешний файл сессии в каноническом каталоге
        // всё равно не даёт корня создателя: авторитетного прежнего запуска
        // в данных нет, и решение об этом принимает сама функция выбора.
        let external = root.join(format!("outside_{SID}.jsonl"));
        fs::write(
            &external,
            format!("{}\n", json!({"type": "session", "version": 3, "id": SID, "timestamp": "2026-12-02T05:47:05.674Z", "cwd": "/srv/pi-test/project"})),
        )
        .unwrap();
        let external_text = external.to_string_lossy().to_string();
        assert_eq!(
            settled_creator_root(
                &spec_with(Some(external_text.clone()), None),
                Some(canonical_creator.clone()),
            ),
            None,
            "external resumed session is declined even when canonical and valid-looking"
        );
        // Запасной форк после неудачного продолжения — тоже не свежее создание.
        assert_eq!(
            settled_creator_root(
                &spec_with(
                    Some(external_text.clone()),
                    Some(crate::adapter::ForkSpec {
                        parent_native_id: external_text,
                        side_mcp: false,
                        cut: None,
                    }),
                ),
                Some(canonical_creator.clone()),
            ),
            None,
            "fork fallback after failed resume is declined"
        );
        // Чистый форк без продолжения — также отказ.
        assert_eq!(
            settled_creator_root(
                &spec_with(
                    None,
                    Some(crate::adapter::ForkSpec {
                        parent_native_id: "/srv/parent.jsonl".into(),
                        side_mcp: true,
                        cut: None,
                    }),
                ),
                Some(canonical_creator.clone()),
            ),
            None,
            "plain fork is declined"
        );
        // Свежее создание в каноническом корне запуска — единственный путь.
        assert_eq!(
            settled_creator_root(&spec_with(None, None), Some(canonical_creator.clone())),
            Some(canonical_creator),
        );
        assert_eq!(settled_creator_root(&spec_with(None, None), None), None);
    }

    #[test]
    fn witness_parsing_is_strict_and_bounded() {
        let (_fx, _file, all) = settled_file("beta");
        let pinned = "/srv/pi-test/project/s.jsonl";
        let good = witness_json("settled", 5, &all, "a2", 7).replace("PINNED", pinned);
        let parsed = parse_witness(&good).expect("well-formed witness parses");
        assert!(parsed.usable_settled());
        assert_eq!(parsed.pid(), 4242);
        assert!(!format!("{parsed:?}").contains(NONCE));
        assert!(!format!("{parsed:?}").contains(SID));

        assert!(parse_witness("").is_none());
        assert!(parse_witness(&"x".repeat(MAX_WITNESS_CHARS + 1)).is_none());
        let bad_nonce = good.replace(NONCE, "abc");
        assert!(
            parse_witness(&bad_nonce).is_none(),
            "short nonce: {bad_nonce}"
        );
        let zero_seq = good.replace("\"seq\":5", "\"seq\":0");
        assert!(parse_witness(&zero_seq).is_none());
        // Отказавший свидетель разбирается, но непригоден.
        let refused_text = good.replace("\"digest\"", "\"refused\":\"size\",\"digest\"");
        let refused = parse_witness(&refused_text).expect("refused witness parses");
        assert!(!refused.usable_settled());
    }
}
