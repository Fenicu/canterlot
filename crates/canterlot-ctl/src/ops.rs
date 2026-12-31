use std::{
    fmt, fs, io,
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{cli::Version, error::CtlError};

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct OpId(pub String);

impl OpId {
    pub fn new() -> Self {
        Self(Uuid::now_v7().to_string())
    }
}

impl Default for OpId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for OpId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Traffic {
    Fenced,
    Admitted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OpKind {
    Install,
    Adopt,
    Update,
    Uninstall,
    TlsAddName,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OpResult {
    Done,
    FailedBeforeChange { reason: String },
    RolledBack { reason: String },
    Aborted { reason: String },
    NeedsOwner { steps: Vec<String> },
}

/// Человеческий текст для отчётов: `Debug` здесь печатал бы имена вариантов и `Some(…)`.
impl fmt::Display for OpResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Done => f.write_str("done"),
            Self::FailedBeforeChange { reason } => write!(f, "failed before change: {reason}"),
            Self::RolledBack { reason } => write!(f, "rolled back: {reason}"),
            Self::Aborted { reason } => write!(f, "aborted: {reason}"),
            Self::NeedsOwner { steps } if steps.is_empty() => f.write_str("needs owner"),
            Self::NeedsOwner { steps } => {
                write!(f, "needs owner:")?;
                for (n, step) in steps.iter().enumerate() {
                    write!(f, "\n  {}. {step}", n + 1)?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkerUpdate {
    pub machine_id: Uuid,
    pub version: Option<Version>,
    pub result: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DbIdentity {
    pub system_identifier: String,
    pub database_oid: u32,
    pub installation_id: Uuid,
    pub restore_generation: Uuid,
    pub owner_id: Uuid,
}

/// Что `canterlot adopt` знает о нативной установке и перенесённой базе: с этими
/// фактами продолжение после сбоя не снимает второй дамп и не восстанавливает дважды.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AdoptDetails {
    /// Отпечаток нативных настроек: продолжение сверяет его, чтобы не переносить
    /// изменившуюся установку по старой записи.
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// Подтверждение фактически созданной копии ключа облачных раннеров. Путь или
    /// намерение доказательством не считаются; без совпадения с файлом он не трогается.
    #[serde(default)]
    pub cloud_key_receipt: Option<crate::state::CloudKeyReceipt>,
    /// Подтверждение созданной установщиком копии ключа Gotify: без него существующий
    /// файл не перезаписывается и не удаляется.
    #[serde(default)]
    pub notify_token_receipt: Option<crate::state::CloudKeyReceipt>,
    /// Подтверждение созданной установщиком копии ключа справочных данных Artificial
    /// Analysis: без него существующий файл не перезаписывается и не удаляется.
    #[serde(default)]
    pub model_benchmarks_key_receipt: Option<crate::state::CloudKeyReceipt>,
    /// Каталог копии ключа справочных данных создан этой операцией: только такая
    /// пустая директория может быть удалена очисткой.
    #[serde(default)]
    pub model_benchmarks_key_dir_created: bool,
    /// Опубликованное имя копии, чьё подтверждение ещё не записано: доказательство для
    /// повтора и возврата после сбоя между переименованием и receipt. Ключ — имя
    /// настройки (например, `notify_token_destination`).
    #[serde(default)]
    pub pending_hub_copies: std::collections::BTreeMap<String, crate::state::StagedSecretIntent>,
    /// `hub.toml` и compose уже перерисованы на копию ключа Gotify, а не на нативный
    /// путь. У старой записи флаг снят: перенос один раз перерисовывает файлы в `fence`.
    #[serde(default)]
    pub notify_token_layout_migrated: bool,
    /// Каталог ключа создан этой операцией: только такая пустая директория может быть
    /// удалена очисткой. Намерение не считается созданием.
    #[serde(default)]
    pub cloud_key_dir_created: bool,
    /// Тождество нативной базы до переноса (кластер и база — источника).
    #[serde(default)]
    pub source_identity: Option<DbIdentity>,
    /// Нативный `db.url` не содержал пароля: пароль роли compose создан установщиком
    /// и подтверждается записью установки. Без этого флага проверять нечего.
    #[serde(default)]
    pub passwordless_source: bool,
    /// Тождество базы в compose после восстановления (кластер compose).
    #[serde(default)]
    pub moved_identity: Option<DbIdentity>,
    /// Кластер compose: по нему проверяется, что удаляется именно служебная база.
    #[serde(default)]
    pub compose_system_identifier: Option<String>,
    /// Маркер завершённого обмена имён: повтор не меняет базы второй раз.
    #[serde(default)]
    pub restore_marker: Option<PathBuf>,
    /// `pg_restore` вернул успех, но обмен имён ещё не начат: только тогда остаток
    /// служебной базы можно принять без повторного восстановления.
    #[serde(default)]
    pub restore_finished: bool,
    /// Drop-in с невыполнимым `ConditionPathExists=` записан (или записывается) в каталог
    /// юнита нативного хаба: пока он на месте, юнит не запускается ни вручную, ни после
    /// перезагрузки. Флаг ставится до записи файла; возврат к нативной установке снимает
    /// и файл, и флаг. После `admit` drop-in остаётся.
    #[serde(default)]
    pub fence_dropin: bool,
    /// Счётчики таблиц нативной базы сняты при остановленном хабе под этим ограждением.
    /// Хаб, запустившийся после ограждения (юнит активен или drop-in пропал), мог писать в
    /// базу: тогда флаг сбрасывается и дамп со счётчиками снимается заново.
    #[serde(default)]
    pub facts_taken: bool,
    /// Нативный юнит хаба был включён до ограждения: ограждение его выключает, чтобы
    /// перезагрузка не подняла хаб, а возврат включает обратно. `None` — ограждение ещё
    /// не начиналось.
    #[serde(default)]
    pub hub_was_enabled: Option<bool>,
    /// Дамп снят и проверен, а нативный хаб за это время не запускался: только такой
    /// дамп допускается к восстановлению.
    #[serde(default)]
    pub dump_accepted: bool,
    /// Шаги `admit` после точки фиксации: каждый записывается, когда выполнен, и повтор
    /// после сбоя не возвращается к уже пройденному (в том числе к запросу к нативной
    /// базе, которой после выключения `postgresql` уже нет).
    #[serde(default)]
    pub admit_published: bool,
    #[serde(default)]
    pub others_checked: bool,
    #[serde(default)]
    pub native_hub_disabled: bool,
    #[serde(default)]
    pub native_pg_disabled: bool,
    /// Точка фиксации `admit`: с этого момента отката нет.
    #[serde(default)]
    pub committed: bool,
    /// Число строк каждой таблицы нативной базы: прерванный `pg_restore` оставляет
    /// часть таблиц пустыми, и такая копия не должна пройти проверку.
    #[serde(default)]
    pub table_rows: Option<Vec<String>>,
    /// Намерение создать пустую оболочку `canterlot` в кластере compose записано до
    /// создания: после сбоя посередине такая база признаётся своей, а любая другая нет.
    #[serde(default)]
    pub shell_intent: bool,
    /// oid пустой оболочки `canterlot`, созданной этой операцией (после обмена она
    /// называется `canterlot_failed_<op>`).
    #[serde(default)]
    pub shell_oid: Option<u32>,
    /// oid служебной копии нативной базы (после обмена она называется `canterlot`).
    #[serde(default)]
    pub copy_oid: Option<u32>,
    /// Откуда взяты деревья прежних сборок PWA для слияния чанков.
    #[serde(default)]
    pub previous_web: Option<PathBuf>,
    /// Выбранная версия, архивы и точный манифест установленного выпуска. Продолжение
    /// сверяет с ним каталоги без архивов; запись без доказательства пришла от прежней
    /// версии утилиты и до окна не допускается.
    #[serde(default)]
    pub release_evidence: Option<crate::release::ReleaseEvidence>,
    /// Версия нативного бинаря, названная им самим.
    #[serde(default)]
    pub native_version: Option<String>,
}

/// Граница очереди и связанного с ней состояния до обновления: только счётчики и
/// sha256 строк таблиц, без самих строк и полезной нагрузки. Сравнение точное и
/// детерминированное; по этим отпечаткам нельзя восстановить содержимое.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueueTableBoundary {
    pub table: String,
    pub rows: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueueBoundary {
    pub sha256: String,
    pub tables: Vec<QueueTableBoundary>,
}

impl QueueBoundary {
    pub fn matches(&self, other: &Self) -> bool {
        self.sha256 == other.sha256 && self.tables == other.tables
    }
}

/// Доказательство управляемого локального отката вне заменяемой базы:
/// привязка к точной операции обслуживания, OID исходной базы, дампу и границе
/// очереди. Идентификатор операции ctl сюда не входит и с ним не смешивается.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManagedRollbackProof {
    pub maintenance_operation_id: Uuid,
    pub maintenance_round: i64,
    pub maintenance_coordinator_id: Uuid,
    pub maintenance_coordinator_generation: Uuid,
    pub maintenance_carrier_id: Uuid,
    pub installation_id: Uuid,
    pub restore_generation: Uuid,
    pub scope_digest: String,
    pub external_record_sha256: String,
    pub target_version: String,
    pub target_build_identity: String,
    pub original_database_oid: u32,
    #[serde(default)]
    pub dump_sha256: Option<String>,
    #[serde(default)]
    pub queue_boundary: Option<QueueBoundary>,
}

fn lowercase_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl ManagedRollbackProof {
    pub fn is_complete(&self) -> bool {
        lowercase_hex(&self.scope_digest, 64)
            && lowercase_hex(&self.external_record_sha256, 64)
            && self
                .dump_sha256
                .as_deref()
                .is_some_and(|sha| lowercase_hex(sha, 64))
            && self.queue_boundary.is_some()
    }
}

/// Подробности обновления хаба, нужные продолжению после сбоя: всё, что откат и проверка
/// восстановленной базы должны знать о состоянии до обновления.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OpDetails {
    /// Строки `_sqlx_migrations` до обновления: «версия hex успех».
    #[serde(default)]
    pub migrations: Vec<String>,
    /// Число таблиц схемы `public` до обновления.
    #[serde(default)]
    pub tables: Option<u64>,
    /// Базы, которые создаёт и переименовывает откат этой операции.
    #[serde(default)]
    pub restore_db: Option<String>,
    #[serde(default)]
    pub restore_oid: Option<u32>,
    #[serde(default)]
    pub failed_db: Option<String>,
    /// Причина отката или отказа; печатается в отчёте.
    #[serde(default)]
    pub reason: Option<String>,
    /// Мягкие сбои после точки фиксации и ручная проверка для неоднозначного состояния.
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub manual: Vec<String>,
    /// Имя, которое добавляет `tls add-name`.
    #[serde(default)]
    pub name: Option<String>,
    /// Каталоги, созданные установкой: переживают прерванную попытку, чтобы повтор
    /// знал, что можно удалить `--purge`.
    #[serde(default)]
    pub created_paths: Vec<PathBuf>,
    /// Новые пути в домашнем каталоге воркера, созданные этой операцией установки:
    /// повтор восстанавливает их владельца до запуска воркера, не трогая прежние данные.
    #[serde(default)]
    pub worker_owned_paths: Vec<PathBuf>,
    /// Отпечаток контекста привязки join (адрес хаба и закреплённый УЦ), без кода и токена.
    #[serde(default)]
    pub join_context: Option<String>,
    /// Режим --replace и признак возобновления по сохранённому тождеству для join.
    #[serde(default)]
    pub join_replace: Option<bool>,
    #[serde(default)]
    pub join_resume: Option<bool>,
    /// Каталоги данных, для которых join уже записал собственное намерение:
    /// повтор после смены конфигурации принимает и снимает только эти маркеры.
    #[serde(default)]
    pub join_gate_dirs: Vec<PathBuf>,
    /// Обмен кода join начат, но завершённое тождество не подтверждено записью:
    /// повтор не имеет права отправлять код ещё раз без явной новой привязки.
    #[serde(default)]
    pub join_exchange_uncertain: bool,
    /// Неконфиденциальное подтверждённое тождество завершённого обмена join.
    #[serde(default)]
    pub join_machine_id: Option<Uuid>,
    #[serde(default)]
    pub join_installation_id: Option<Uuid>,
    #[serde(default)]
    pub join_hub_endpoint: Option<String>,
    /// Отпечаток сгенерированного `compose.yaml`: доказательство, что файл написал
    /// установщик, а не оператор после него.
    #[serde(default)]
    pub compose_digest: Option<String>,
    /// Перенос нативной установки: источник, перенесённая база, маркер восстановления.
    #[serde(default)]
    pub adopt: AdoptDetails,
    /// Установка отказала поздно из-за барьера читателя воркера уже после
    /// успешной сверки/инициализации базы: тождество базы известно и годится
    /// для безопасного продолжения вперёд совместимым релизом.
    #[serde(default)]
    pub worker_floor_late_refusal: bool,
    /// Управляемый локальный откат установщика: доказательство границы очереди
    /// для B>=1.83.0 -> C. У старых записей и неуправляемых установок пусто.
    #[serde(default)]
    pub managed_rollback: Option<ManagedRollbackProof>,
    /// Публикация точки фиксации `admit` уже начата: повтор после сбоя остаётся
    /// движением вперёд и не перечитывает внешние свидетельства как условие допуска.
    #[serde(default)]
    pub admit_started: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OpRecord {
    pub id: OpId,
    pub kind: OpKind,
    pub target: Option<Version>,
    pub previous: Option<Version>,
    pub db_identity: Option<DbIdentity>,
    pub dump: Option<PathBuf>,
    pub phase: String,
    pub traffic: Traffic,
    pub history: Vec<(DateTime<Utc>, String)>,
    pub result: Option<OpResult>,
    pub workers: Vec<WorkerUpdate>,
    #[serde(default)]
    pub details: OpDetails,
}

impl OpRecord {
    pub fn new(kind: OpKind, target: Option<Version>) -> Self {
        let now = Utc::now();
        Self {
            id: OpId::new(),
            kind,
            target,
            previous: None,
            db_identity: None,
            dump: None,
            phase: "begin".into(),
            traffic: Traffic::Admitted,
            history: vec![(now, "begin".into())],
            result: None,
            workers: Vec::new(),
            details: OpDetails::default(),
        }
    }
}

/// Хранит эксклюзивный flock на каталоге операций до окончания операции.
#[derive(Debug)]
pub struct HostLock {
    _file: fs::File,
}

impl Drop for HostLock {
    fn drop(&mut self) {
        let _ = flock(&self._file, FlockOperation::Unlock);
    }
}

/// Долговечный замок управляемой операции воркера: держится всё время работы
/// (сеть, скачивание, переключение ссылки и перезапуск) и не зависит от короткой
/// блокировки `.lock` каталога записей. Файл создаёт владелец-пользователь воркера
/// (root в worker-части install создаёт его и сразу передаёт пользователю).
pub const OPERATION_GUARD_FILE: &str = ".operation.lock";

#[derive(Debug)]
pub struct OperationGuard {
    _file: fs::File,
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        let _ = flock(&self._file, FlockOperation::Unlock);
    }
}

pub(crate) fn lock_guard_file(file: fs::File, dir: &Path) -> Result<OperationGuard, CtlError> {
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(OperationGuard { _file: file }),
        Err(err) => {
            let err: io::Error = err.into();
            if err.kind() == io::ErrorKind::WouldBlock {
                Err(CtlError::Busy(unfinished(dir)?))
            } else {
                Err(err.into())
            }
        }
    }
}

/// Замок долговечной операции пользователя воркера. Занятость означает, что уже идёт
/// другая управляемая операция (в том числе из worker-части install хоста).
pub fn lock_operation(dir: &Path) -> Result<OperationGuard, CtlError> {
    fs::create_dir_all(dir)?;
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(OPERATION_GUARD_FILE))?;
    lock_guard_file(file, dir)
}

/// Одна блокировка на хост. Занятость означает, что уже идёт операция: отдаём её запись.
pub fn lock(dir: &Path) -> Result<HostLock, CtlError> {
    fs::create_dir_all(dir)?;
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".lock"))?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(HostLock { _file: file }),
        Err(err) => {
            let err: io::Error = err.into();
            if err.kind() == io::ErrorKind::WouldBlock {
                Err(CtlError::Busy(unfinished(dir)?))
            } else {
                Err(err.into())
            }
        }
    }
}

fn record_path(dir: &Path, id: &OpId) -> PathBuf {
    dir.join(format!("{}.json", id.0))
}

fn save(dir: &Path, rec: &OpRecord) -> Result<(), CtlError> {
    let bytes = serde_json::to_vec_pretty(rec)?;
    write_atomic(&record_path(dir, &rec.id), &bytes)
}

/// Новая операция возможна только когда предыдущая завершена.
pub fn begin(dir: &Path, rec: OpRecord) -> Result<OpRecord, CtlError> {
    if let Some(existing) = unfinished(dir)? {
        return Err(CtlError::Unfinished(existing));
    }
    save(dir, &rec)?;
    Ok(rec)
}

/// Фаза записывается до начала работы и сбрасывается на диск вместе с каталогом.
pub fn advance(dir: &Path, rec: &mut OpRecord, phase: &str) -> Result<(), CtlError> {
    rec.phase = phase.into();
    rec.history.push((Utc::now(), phase.into()));
    save(dir, rec)
}

/// Сохраняет изменённые подробности, не меняя фазу.
pub fn checkpoint(dir: &Path, rec: &OpRecord) -> Result<(), CtlError> {
    save(dir, rec)
}

pub fn finish(dir: &Path, rec: &mut OpRecord, result: OpResult) -> Result<(), CtlError> {
    rec.result = Some(result);
    rec.phase = "done".into();
    rec.history.push((Utc::now(), "done".into()));
    save(dir, rec)
}

fn records(dir: &Path) -> Result<Vec<OpRecord>, CtlError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut found: Vec<OpRecord> = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let text = fs::read_to_string(path)?;
        found.push(serde_json::from_str(&text)?);
    }
    // Идентификатор uuid v7 сортируется по времени создания.
    found.sort_by(|a, b| a.id.0.cmp(&b.id.0));
    Ok(found)
}

pub fn unfinished(dir: &Path) -> Result<Option<OpRecord>, CtlError> {
    Ok(records(dir)?
        .into_iter()
        .rev()
        .find(|rec| rec.result.is_none()))
}

/// Тождество живой базы из последней операции, после которой оно известно точно: с ним
/// сверяются повторная установка поверх сохранённых данных и каждое обновление. Откат
/// записывает тождество восстановленной базы (у неё другой oid), отказ до изменений —
/// прежнее; после `needs_owner` состояние базы решает владелец, такие записи пропускаются.
pub fn last_identity(dir: &Path) -> Result<Option<DbIdentity>, CtlError> {
    Ok(records(dir)?
        .into_iter()
        .rev()
        .filter(|rec| {
            matches!(
                rec.result,
                Some(
                    OpResult::Done
                        | OpResult::RolledBack { .. }
                        | OpResult::Aborted { .. }
                        | OpResult::FailedBeforeChange { .. }
                )
            ) || (matches!(rec.result, Some(OpResult::NeedsOwner { .. }))
                && rec.details.worker_floor_late_refusal)
        })
        .find_map(|rec| rec.db_identity))
}

/// Все записи по возрастанию времени создания: хранение дампов и баз по ним.
pub fn all(dir: &Path) -> Result<Vec<OpRecord>, CtlError> {
    records(dir)
}

pub fn latest(dir: &Path) -> Result<Option<OpRecord>, CtlError> {
    Ok(records(dir)?.pop())
}

/// Атомарная замена файла: temp + fsync + rename + fsync каталога.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), CtlError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("record");
    let tmp = parent.join(format!(".{name}.{}.tmp", Uuid::now_v7()));
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version() -> Version {
        Version::parse("1.2.3").unwrap()
    }

    #[test]
    fn ops_begin_refuses_unfinished_record() {
        let dir = tempfile::tempdir().unwrap();
        let first = begin(dir.path(), OpRecord::new(OpKind::Install, Some(version()))).unwrap();
        let second = begin(dir.path(), OpRecord::new(OpKind::Update, None));
        match second {
            Err(CtlError::Unfinished(existing)) => assert_eq!(existing.id, first.id),
            other => panic!("expected unfinished, got {other:?}"),
        }
    }

    #[test]
    fn adopt_details_from_before_the_model_benchmarks_key_still_load() {
        let details: AdoptDetails = serde_json::from_str(
            r#"{"fingerprint":"00","notify_token_layout_migrated":true,"committed":false}"#,
        )
        .unwrap();
        assert_eq!(details.fingerprint.as_deref(), Some("00"));
        assert!(details.notify_token_layout_migrated);
        assert!(details.model_benchmarks_key_receipt.is_none());
        assert!(!details.model_benchmarks_key_dir_created);
        assert!(details.pending_hub_copies.is_empty());
    }

    #[test]
    fn ops_advance_survives_crash() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = begin(dir.path(), OpRecord::new(OpKind::Update, Some(version()))).unwrap();
        advance(dir.path(), &mut rec, "candidate").unwrap();
        // Запись не завершена: имитируем смерть процесса.
        drop(rec);
        let found = unfinished(dir.path()).unwrap().expect("record");
        assert_eq!(found.id.0.len(), 36);
        assert_eq!(found.phase, "candidate");
        assert!(found.result.is_none());
        assert!(found.history.iter().any(|(_, phase)| phase == "candidate"));
    }

    #[test]
    fn lock_busy_returns_running_record() {
        let dir = tempfile::tempdir().unwrap();
        let rec = begin(dir.path(), OpRecord::new(OpKind::Install, Some(version()))).unwrap();
        let _guard = lock(dir.path()).unwrap();
        match lock(dir.path()) {
            Err(CtlError::Busy(Some(running))) => assert_eq!(running.id, rec.id),
            other => panic!("expected busy with record, got {other:?}"),
        }
    }

    #[test]
    fn finish_marks_record_complete() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = begin(dir.path(), OpRecord::new(OpKind::Install, None)).unwrap();
        finish(dir.path(), &mut rec, OpResult::Done).unwrap();
        assert!(unfinished(dir.path()).unwrap().is_none());
        let got = latest(dir.path()).unwrap().expect("record");
        assert_eq!(got.result, Some(OpResult::Done));
    }
}
