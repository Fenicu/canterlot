//! `canterlot adopt`: перенос нативной установки хаба (pilot.md §2–§4) в раскладку
//! установщика: compose, `external` TLS и нативная служба речи.
//!
//! Фазы записываются в запись операции до начала работы:
//! `prepare` (ничего нативного не остановлено), `fence` (ограждение, нативный хаб
//! остановлен), `dump` (проверенный дамп нативной базы), `postgres` (служба compose),
//! `restore` (роль, база UTF-8 и восстановление), `identity` (сверка тождества),
//! `recreate` (пересоздание postgres и чтение установки назад), `probe` (хаб в ограждении),
//! `switchback` (нативные юниты и база целы), `awaiting_admit` (точка решения),
//! `admit` или `abort`.
//!
//! Правила: нативный хаб и его база не меняются до `admit`; после `admit` отката нет;
//! повтор после сбоя продолжает записанную фазу и не снимает второй дамп и не
//! восстанавливает дважды.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
};

use canterlot_dbtools::DumpTools;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use uuid::Uuid;

pub mod credential;
pub mod native;

use crate::{
    adopt::native::NativeInstall,
    cli::{AdoptArgs, AdoptPhase, TlsMode, Version},
    db::{self, LIVE_DB},
    dictation,
    error::CtlError,
    fsx,
    hub_update::elevate,
    identity::{self, check_identity, db_identity},
    install::{self, Host, POSTGRES_UID},
    layout::Layout,
    ops::{self, DbIdentity, OpKind, OpRecord, OpResult, Traffic},
    release::{self, PayloadEntry, PayloadKind, ReleaseEvidence, ReleaseSource, Staged},
    render::{self, EXTERNAL_BACKEND_PORT},
    runner::{Cmd, Runner},
    stack::{cmd, compose, psql, run_ok, stdout},
    state::{
        self, CloudKeyReceipt, Components, DbRoleCredential, InstallState, StagedSecretIntent,
    },
    web,
};

const GIB: u64 = 1 << 30;
/// Сколько раз подряд дамп снимается заново, если хаб успел запуститься посреди него.
const DUMP_ATTEMPTS: usize = 3;
/// Нативный юнит хаба и служба PostgreSQL в раскладке пилота.
const NATIVE_HUB_UNIT: &str = "canterlot-hub";
const NATIVE_PG_UNIT: &str = "postgresql";
/// Путь, которого нет и быть не может: условие drop-in'а никогда не выполняется.
const FENCE_NEVER_PATH: &str = "/nonexistent/canterlot-adopt-fence";

/// Drop-in ограждения нативного юнита хаба. Юнит лежит в `/etc/systemd/system`, поэтому
/// `mask` невозможен (он положил бы ссылку на его место); невыполненное условие
/// оставляет `start` успешным, но юнит неактивным.
pub fn fence_dropin_path(layout: &Layout) -> PathBuf {
    layout
        .root
        .join("etc/systemd/system")
        .join(format!("{NATIVE_HUB_UNIT}.service.d"))
        .join("adopt-fence.conf")
}

/// Отчёт `canterlot adopt`.
#[derive(Debug)]
pub struct AdoptReport {
    pub record: OpRecord,
    /// Что делать дальше: блок фронта, команды admit/abort.
    pub next: Vec<String>,
}

impl AdoptReport {
    pub fn succeeded(&self) -> bool {
        matches!(
            self.record.result,
            Some(OpResult::Done | OpResult::Aborted { .. })
        ) || (self.record.result.is_none()
            && matches!(self.record.phase.as_str(), "fence" | "awaiting_admit"))
    }
}

impl fmt::Display for AdoptReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rec = &self.record;
        match &rec.result {
            Some(OpResult::Done) => writeln!(
                f,
                "The native installation is adopted; the hub runs in compose."
            )?,
            Some(OpResult::FailedBeforeChange { reason }) => {
                writeln!(f, "The adopt failed before any change: {reason}")?;
                writeln!(f, "The native hub is running.")?
            }
            Some(OpResult::Aborted { reason }) => {
                writeln!(f, "The adopt was aborted: {reason}")?;
                writeln!(f, "The native hub is running.")?
            }
            Some(OpResult::NeedsOwner { steps }) => {
                writeln!(f, "The adopt stopped and needs manual steps:")?;
                for (n, step) in steps.iter().enumerate() {
                    writeln!(f, "  {}. {step}", n + 1)?;
                }
            }
            Some(other) => writeln!(f, "The adopt finished: {other}")?,
            None => {
                writeln!(
                    f,
                    "The adopt is at phase {} (operation {}).",
                    rec.phase, rec.id
                )?;
                if !rec.details.manual.is_empty() {
                    writeln!(f, "It stopped and needs attention:")?;
                    for (n, step) in rec.details.manual.iter().enumerate() {
                        writeln!(f, "  {}. {step}", n + 1)?;
                    }
                }
            }
        }
        if let Some(dump) = &rec.dump {
            writeln!(f, "Dump of the native database: {}", dump.display())?;
        }
        for warning in &rec.details.warnings {
            writeln!(f, "Warning: {warning}")?;
        }
        if !self.next.is_empty() {
            writeln!(f)?;
            for line in &self.next {
                writeln!(f, "{line}")?;
            }
        }
        Ok(())
    }
}

/// Вход в операцию: права, блокировка хоста, выбор записи.
pub async fn adopt(
    args: &AdoptArgs,
    layout: &Layout,
    runner: &dyn Runner,
    src: &ReleaseSource,
    host: &Host,
) -> Result<AdoptReport, CtlError> {
    if args.phase == AdoptPhase::Status {
        return status(layout);
    }
    elevate(host)?;
    let ops_dir = layout.ops_dir();
    fsx::ensure_dir(&layout.root, &ops_dir, 0o700)?;
    let _lock = ops::lock(&ops_dir)?;

    let unfinished = ops::unfinished(&ops_dir)?;
    if let Some(rec) = &unfinished
        && rec.kind != OpKind::Adopt
    {
        return Err(CtlError::Unfinished(rec.clone()));
    }
    // Запись о переносе не удаляется никогда: успешный перенос виден и после
    // `canterlot update` и `tls add-name`, чьи записи стали последними.
    let adopted = adopted(&ops_dir)?;
    // Отказы, которым не нужна запись, называются до чтения нативной конфигурации.
    if unfinished.is_none() {
        match args.phase {
            AdoptPhase::Admit => {
                return Err(CtlError::Other(
                    "no_adopt: no adopt operation is in progress; nothing to admit".into(),
                ));
            }
            AdoptPhase::Abort if adopted => return Err(CtlError::ForwardOnly),
            AdoptPhase::Abort => {
                return Err(CtlError::Other(
                    "no_adopt: no adopt operation is in progress; nothing to abort".into(),
                ));
            }
            _ => {}
        }
        if adopted {
            return Err(CtlError::AlreadyAdopted);
        }
        if !has_native_install(layout) {
            return Err(CtlError::AdoptNoNative);
        }
    }

    // Нативная конфигурация нужна подготовке, окну и точке решения. Отказ чтения
    // называется своим именем: молча подменять его на «нет установки» нельзя.
    let needs_native = match &unfinished {
        Some(rec) => {
            matches!(
                args.phase,
                AdoptPhase::Prepare | AdoptPhase::Run | AdoptPhase::Switch
            ) && rec.phase != "awaiting_admit"
        }
        None => true,
    };
    let native = if needs_native {
        Some(native::read_with(layout, args.grpc_endpoint.as_deref())?)
    } else {
        native::read_with(layout, args.grpc_endpoint.as_deref()).ok()
    };
    let state = match InstallState::load(layout)? {
        Some(existing) => existing,
        None => match &native {
            Some(native) => state_from_native(layout, native),
            None => return Err(CtlError::AdoptNoNative),
        },
    };
    let mut job = Job {
        layout,
        runner,
        host,
        src,
        args,
        native,
        state,
        ops_dir: ops_dir.clone(),
    };
    match unfinished {
        Some(mut rec) => {
            // Для продолжения отпечаток сверяется уже по проверенным снимкам ключей.
            // Перед фиксацией они нужны и для проверки самих копий, даже если окно уже
            // начато: откат после точки фиксации недоступен.
            if needs_native || (args.phase == AdoptPhase::Admit && !rec.details.adopt.committed) {
                job.load_secrets().await?;
            }
            match args.phase {
                AdoptPhase::Abort => job.abort(&mut rec).await?,
                AdoptPhase::Admit => job.admit_phase(&mut rec).await?,
                AdoptPhase::Prepare | AdoptPhase::Run | AdoptPhase::Switch => {
                    // На `awaiting_admit` окно уже закрыто, повтор ничего не меняет и не
                    // читает нативную конфигурацию: сравнивать отпечаток с пустым
                    // снимком необязательного ключа нельзя.
                    if rec.phase != "awaiting_admit" {
                        job.check_fingerprint(&rec)?;
                    }
                    job.drive(&mut rec, args.phase).await?
                }
                AdoptPhase::Status => unreachable!(),
            }
            Ok(job.report(rec))
        }
        None => {
            let target = job.target_version().await?;
            let rec = OpRecord::new(OpKind::Adopt, Some(target));
            let mut rec = ops::begin(&job.ops_dir, rec)?;
            // Ключи Gotify и справочных данных читаются после проверки доступа нативной
            // учётной записи и до отпечатка. Отказ до первой записи установщика закрывает
            // запись как «сбой до изменений», как и любая другая неудача подготовки.
            if needs_native && let Err(err) = job.load_secrets().await {
                job.finish(
                    &mut rec,
                    OpResult::FailedBeforeChange {
                        reason: err.to_string(),
                    },
                )?;
                return Err(err);
            }
            job.drive(&mut rec, args.phase).await?;
            Ok(job.report(rec))
        }
    }
}

fn adopted(dir: &Path) -> Result<bool, CtlError> {
    Ok(ops::all(dir)?
        .iter()
        .any(|rec| rec.kind == OpKind::Adopt && matches!(rec.result, Some(OpResult::Done))))
}

fn has_native_install(layout: &Layout) -> bool {
    native::config_path(layout).is_file() && native_binary(layout).is_some()
}

fn native_binary(layout: &Layout) -> Option<PathBuf> {
    let path = layout.root.join("opt/canterlot/current/bin/canterlot-hub");
    path.is_file().then_some(path)
}

/// Отчёт `canterlot adopt status` по записи операции.
fn status(layout: &Layout) -> Result<AdoptReport, CtlError> {
    let ops_dir = layout.ops_dir();
    let rec = match ops::unfinished(&ops_dir)? {
        Some(rec) if rec.kind == OpKind::Adopt => rec,
        _ => match ops::latest(&ops_dir)? {
            Some(rec) if rec.kind == OpKind::Adopt => rec,
            _ => {
                return Err(CtlError::Other(
                    "no_adopt: no adopt operation is recorded on this host".into(),
                ));
            }
        },
    };
    Ok(AdoptReport {
        next: next_steps(layout, &rec),
        record: rec,
    })
}

/// Что запустить дальше. Незавершённая запись на фазах окна называет оба пути: после
/// оборванного ssh-сеанса или перезагрузки хаб лежит, а выбор между «продолжить» и
/// «вернуться» принадлежит владельцу.
fn next_steps(layout: &Layout, rec: &OpRecord) -> Vec<String> {
    if rec.result.is_some() {
        return Vec::new();
    }
    if !rec.details.adopt.committed
        && rec.details.adopt.release_evidence.is_none()
        && !matches!(
            rec.phase.as_str(),
            "begin" | "prepare" | "abort" | "aborted"
        )
    {
        let command = if matches!(rec.phase.as_str(), "awaiting_admit" | "admit") {
            "admit"
        } else {
            "run"
        };
        return vec![
            "This operation has no durable release evidence; the window and payload are left as they are.".into(),
            format!("To verify with the prepared release: sudo canterlot adopt {command} --from-dir <release directory>"),
            "To go back instead: sudo canterlot adopt abort".into(),
        ];
    }
    match rec.phase.as_str() {
        "begin" | "prepare" => {
            return vec![
                "To start again:        sudo canterlot adopt prepare".into(),
                "To go back instead:    sudo canterlot adopt abort".into(),
            ];
        }
        "fence" | "dump" | "postgres" | "restore" | "identity" | "recreate" | "probe"
        | "switchback" => {
            return vec![
                "To continue the window: sudo canterlot adopt switch".into(),
                "To go back instead:     sudo canterlot adopt abort".into(),
            ];
        }
        "admit" | "admitted" => {
            return vec![
                "Traffic is committed, there is no way back: sudo canterlot adopt admit".into(),
            ];
        }
        "abort" => {
            return vec!["To finish the return: sudo canterlot adopt abort".into()];
        }
        "awaiting_admit" => {}
        _ => return Vec::new(),
    }
    let host = InstallState::load(layout)
        .ok()
        .flatten()
        .and_then(|s| s.grpc_endpoint)
        .map(|endpoint| render::endpoint_host(&endpoint))
        .unwrap_or_default();
    vec![
        "Switch the site on the front proxy to the compose stack with the canonical scrub rules:"
            .into(),
        String::new(),
        format!("    reverse_proxy {host}:{EXTERNAL_BACKEND_PORT} {{"),
        "        header_up X-Forwarded-For {remote_host}".into(),
        "        header_up -X-Canterlot-Proxy".into(),
        "        header_up -X-Canterlot-Client-Ip".into(),
        "    }".into(),
        String::new(),
        "Then admit traffic: sudo canterlot adopt admit".into(),
        "To go back instead:    sudo canterlot adopt abort".into(),
    ]
}

/// Сокет диктовки и группа, если каталог сокета действительно есть на хосте: путь на
/// отсутствующий каталог дал бы контейнеру монтирование в никуда.
fn speech_state(native: &NativeInstall) -> (Option<PathBuf>, Option<u32>) {
    let socket = native
        .speech_socket
        .clone()
        .filter(|socket| socket.parent().is_some_and(Path::is_dir));
    let gid = socket.as_ref().and_then(|socket| {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(socket)
            .or_else(|_| fs::metadata(socket.parent().unwrap_or(Path::new("/"))))
            .ok()
            .map(|meta| meta.gid())
    });
    (socket, gid)
}

/// Собирает состояние установщика из нативной конфигурации.
fn state_from_native(layout: &Layout, native: &NativeInstall) -> InstallState {
    let (speech_socket, speech_gid) = speech_state(native);
    InstallState {
        format: state::FORMAT,
        components: Components {
            postgres: true,
            hub: true,
            web: true,
            caddy: true,
            worker: false,
            host_agent: false,
        },
        tls: Some(TlsMode::External),
        origin: Some(native.origin.clone()),
        grpc_endpoint: Some(native.grpc.text.clone()),
        grpc_publish_ip: (!native.grpc_listen_ip.is_unspecified()).then_some(native.grpc_listen_ip),
        http_publish_ip: native.http_listen_ip,
        front_ip: Some(native.front_ip),
        owner_login: Some(native.owner_login.clone()),
        hub_names: native.hub_names.clone(),
        worker_user: None,
        worker_home: None,
        speech_socket,
        speech_gid,
        attachments_dir: Some(native.attachments.clone()),
        geoip_dir: native.geoip.parent().map(Path::to_path_buf),
        // Копия ключа Gotify лежит в каталоге конфигурации хаба, который уже смонтирован
        // только службе `hub` и только на чтение: отдельное монтирование не нужно.
        notify_token_file: None,
        notify_token_receipt: None,
        model_benchmarks_key_receipt: None,
        model_benchmarks_key_file: native
            .model_benchmarks_key
            .as_ref()
            .map(|_| layout.model_benchmarks_key()),
        model_benchmarks_key_dir_created: false,
        cloud_key_file: native.cloud_key.as_ref().map(|_| layout.cloud_key()),
        cloud_key_receipt: None,
        cloud_key_dir_created: false,
        db_role_credential: None,
        manifest_dir: Some(layout.manifest_dir()),
        hub_uid: render::HUB_UID,
        hub_gid: render::HUB_GID,
        created_paths: Vec::new(),
        adopted_paths: Vec::new(),
    }
}

/// Состояние для новой подготовки: поля, выведенные из нативной установки, собраны
/// заново, учёт установщика (созданные пути, воркер, uid и gid хаба) сохранён.
fn refreshed_state(
    layout: &Layout,
    existing: &InstallState,
    native: &NativeInstall,
) -> InstallState {
    let mut state = state_from_native(layout, native);
    state.components = existing.components.clone();
    state.worker_user = existing.worker_user.clone();
    state.worker_home = existing.worker_home.clone();
    state.hub_uid = existing.hub_uid;
    state.hub_gid = existing.hub_gid;
    state.created_paths = existing.created_paths.clone();
    state.cloud_key_dir_created = existing.cloud_key_dir_created;
    // Подтверждение копии ключа Gotify переживает неудачную подготовку и проверяется
    // на повторе: иначе существующий файл считался бы чужим.
    state.notify_token_receipt = existing.notify_token_receipt.clone();
    state.model_benchmarks_key_receipt = existing.model_benchmarks_key_receipt.clone();
    state.model_benchmarks_key_dir_created = existing.model_benchmarks_key_dir_created;
    state.db_role_credential = existing.db_role_credential.clone();
    state
}

/// Команда `psql` суперпользователем нативного кластера; SQL идёт только через stdin.
fn native_psql(database: &str, sql: &str) -> Cmd {
    let mut c = cmd(
        "runuser",
        &[
            "-u",
            "postgres",
            "--",
            "psql",
            "-U",
            "postgres",
            "-d",
            database,
            "-v",
            "ON_ERROR_STOP=1",
            "-q",
            "-t",
            "-A",
            "-F",
            "|",
        ],
    );
    c.stdin = Some(sql.as_bytes().to_vec());
    c
}

fn native_tool(program: &str, args: &[&str]) -> Cmd {
    let mut all = vec!["-u", "postgres", "--", program];
    all.extend_from_slice(args);
    cmd("runuser", &all)
}

/// SQL, доказывающий, что подключение по нативному `db.url` идёт в тот же кластер и ту
/// же базу, которые читает и снимает `native_psql` (`postgres` через сокет по умолчанию).
const SOURCE_LOCATION_SQL: &str = "select (select system_identifier from pg_control_system()), \
     (select oid from pg_database where datname = current_database());\n";

/// Соединение от учётной записи нативного хаба по тем же роли, базе, хосту и порту,
/// которые выберет SQLx по `db.url`, без пароля. Окружение очищено: `PG*`, сервис и
/// файл паролей не могут увести проверку в другой кластер. Соединение и запрос
/// ограничены по времени, `-w` запрещает вопрос пароля, `-X` не читает `.psqlrc`.
fn native_source_psql(user: &str, db: &native::DbUrl, sql: &str) -> Cmd {
    let mut args = vec![
        "-u".to_owned(),
        user.to_owned(),
        "--".to_owned(),
        "env".to_owned(),
        "-i".to_owned(),
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
        "PGPASSFILE=/dev/null".to_owned(),
        "PGCONNECT_TIMEOUT=10".to_owned(),
        "PGCLIENTENCODING=UTF8".to_owned(),
        "PGOPTIONS=-c statement_timeout=15000 -c lock_timeout=5000".to_owned(),
        "psql".to_owned(),
        "-w".to_owned(),
        "-X".to_owned(),
    ];
    args.extend(db.source_psql_args());
    args.extend(["-v", "ON_ERROR_STOP=1", "-q", "-t", "-A", "-F", "|"].map(str::to_owned));
    let mut c = cmd("runuser", &[]);
    c.args = args;
    c.stdin = Some(sql.as_bytes().to_vec());
    c
}

fn parse_source_location(text: &str) -> Result<(String, u32), CtlError> {
    let bad = || CtlError::BadOutput("native source location".into());
    let (system, oid) = text.trim().split_once('|').ok_or_else(bad)?;
    let oid = oid.parse().map_err(|_| bad())?;
    if system.is_empty() {
        return Err(bad());
    }
    Ok((system.to_owned(), oid))
}

/// Инструменты дампа нативного кластера: `pg_dump` и `pg_restore` от имени postgres.
struct NativeDump<'a> {
    runner: &'a dyn Runner,
}

#[async_trait::async_trait]
impl DumpTools for NativeDump<'_> {
    type Error = CtlError;

    async fn dump(&self, archive: &Path) -> Result<(), CtlError> {
        run_ok(
            self.runner,
            "native pg_dump",
            db::redirect(
                archive,
                false,
                native_tool("pg_dump", &["-Fc", "-d", LIVE_DB]),
            ),
        )
        .await?;
        Ok(())
    }

    async fn list(&self, archive: &Path) -> Result<Vec<u8>, CtlError> {
        let out = run_ok(
            self.runner,
            "native pg_restore --list",
            db::redirect(archive, true, native_tool("pg_restore", &["--list"])),
        )
        .await?;
        Ok(out.stdout)
    }

    async fn read(&self, archive: &Path) -> Result<(), CtlError> {
        run_ok(
            self.runner,
            "native pg_restore read",
            db::redirect(
                archive,
                true,
                native_tool("pg_restore", &["-f", "/dev/null"]),
            ),
        )
        .await?;
        Ok(())
    }

    fn without_migrations(&self) -> CtlError {
        CtlError::BadOutput("dump table of contents has no _sqlx_migrations".into())
    }
}

/// Проверенный выбранный выпуск до первой записи в его каталоги.
struct SelectedRelease {
    hub_archive: PathBuf,
    web_archive: PathBuf,
    hub_sha256: String,
    web_sha256: String,
    csp_source_sha256: String,
    rendered_csp: String,
    hub: Vec<PayloadEntry>,
    web: Vec<PayloadEntry>,
}

/// План подготовки выпуска: всё проверено, но каталоги ещё не менялись.
struct ReleasePlan {
    selected: SelectedRelease,
    previous_web_root: Option<PathBuf>,
    previous_web: Vec<PathBuf>,
    provenance: BTreeMap<String, BTreeSet<(u64, String)>>,
    hub_ready: bool,
    web_ready: bool,
    csp_exists: bool,
}

struct Job<'a> {
    layout: &'a Layout,
    runner: &'a dyn Runner,
    host: &'a Host,
    src: &'a ReleaseSource,
    args: &'a AdoptArgs,
    native: Option<NativeInstall>,
    state: InstallState,
    ops_dir: PathBuf,
}

impl Job<'_> {
    fn report(&self, rec: OpRecord) -> AdoptReport {
        AdoptReport {
            next: next_steps(self.layout, &rec),
            record: rec,
        }
    }

    fn require_native(&self, _rec: &OpRecord) -> Result<&NativeInstall, CtlError> {
        self.native
            .as_ref()
            .ok_or_else(|| CtlError::Other("native_config_unreadable: no native hub.toml".into()))
    }

    /// Пароль роли compose из проверенного `hub/db.url`. Для источника с паролем
    /// возвращается `None`: его пароль берётся из нативного URL, как и раньше.
    /// Для источника без пароля файл принимается только с подтверждением установки:
    /// чужой, пропавший или подменённый файл — отказ, а не повод сгенерировать новый.
    fn verified_staged_password(&self, rec: &OpRecord) -> Result<Option<String>, CtlError> {
        if !rec.details.adopt.passwordless_source {
            return Ok(None);
        }
        let path = self.layout.hub_etc().join("db.url");
        let Some(state) = InstallState::load(self.layout)? else {
            return Err(CtlError::Other(
                "db_role_credential_missing: the installation has no record of the compose database role; the operation stops, and `abort` returns to the native hub if the window has begun".into(),
            ));
        };
        match state.db_role_credential {
            Some(DbRoleCredential::Ready { receipt }) => {
                let snapshot =
                    credential::read(self.layout, &path, Some(&receipt))?.ok_or_else(|| {
                        CtlError::Other(format!(
                            "db_role_credential_missing: {} disappeared after the role was prepared; the operation stops, and `abort` returns to the native hub if the window has begun",
                            path.display()
                        ))
                    })?;
                Ok(Some(snapshot.password().to_owned()))
            }
            Some(DbRoleCredential::Pending { .. }) => Err(CtlError::Other(format!(
                "db_role_credential_unconfirmed: the creation of {} was never confirmed; inspect it, or run `abort` to return to the native hub if the window has begun",
                path.display()
            ))),
            None => Err(CtlError::Other(format!(
                "db_role_credential_missing: {} exists without a recorded creation by this installation; move it aside after checking it, then run `abort` if the window has begun",
                path.display()
            ))),
        }
    }

    fn verify_staged_credential(&self, rec: &OpRecord) -> Result<(), CtlError> {
        self.verified_staged_password(rec).map(|_| ())
    }

    /// Пароль, с которым создаётся роль в compose: проверенный пароль установщика для
    /// источника без пароля или пароль самого источника, как раньше.
    fn shell_role_password(&self, rec: &OpRecord) -> Result<String, CtlError> {
        if let Some(password) = self.verified_staged_password(rec)? {
            return Ok(password);
        }
        self.require_native(rec)?
            .db
            .source_password()
            .map(str::to_owned)
            .ok_or_else(|| {
                CtlError::Other(
                    "native database URL has neither a password nor a confirmed compose credential"
                        .into(),
                )
            })
    }

    /// Готовит `hub/db.url` для источника без пароля. Подтверждение `Ready` сверяется
    /// с файлом; `Pending` принимает файл только по записанному хешу; без записи
    /// существующий файл — чужой. Новый пароль пишется лишь тогда, когда файла нет.
    fn stage_role_credential(&self, state: &mut InstallState, path: &Path) -> Result<(), CtlError> {
        match state.db_role_credential.clone() {
            Some(DbRoleCredential::Ready { receipt }) => {
                credential::read(self.layout, path, Some(&receipt))?.ok_or_else(|| {
                    CtlError::Other(format!(
                        "db_role_credential_missing: {} disappeared after it was prepared; nothing native was touched",
                        path.display()
                    ))
                })?;
            }
            Some(DbRoleCredential::Pending { sha256 }) => {
                match credential::read(self.layout, path, None)? {
                    Some(snapshot) if snapshot.sha256() == sha256 => {}
                    Some(_) => {
                        return Err(CtlError::Other(format!(
                            "db_role_credential_changed: {} does not match the pending creation; inspect it and start a new adopt",
                            path.display()
                        )));
                    }
                    None => self.create_role_credential(state, path)?,
                }
            }
            None => {
                if credential::read(self.layout, path, None)?.is_some() {
                    return Err(CtlError::Other(format!(
                        "db_role_credential_foreign: {} already exists without a recorded creation by this installation; move it aside after checking it",
                        path.display()
                    )));
                }
                self.create_role_credential(state, path)?;
            }
        }
        Ok(())
    }

    fn create_role_credential(
        &self,
        state: &mut InstallState,
        path: &Path,
    ) -> Result<(), CtlError> {
        let (_, url) = credential::generate()?;
        state.db_role_credential = Some(DbRoleCredential::Pending {
            sha256: credential::digest(&url),
        });
        // Намерение с хешем записывается до файла: сбой между шагами не оставляет
        // необъяснимый файл и не требует угадывать пароль.
        state.save(self.layout)?;
        credential::create(self.layout, path, &url)
    }

    /// Подтверждение после `chown`: файл должен быть тем же, что проверен до смены
    /// группы (хеш `Pending` или прежнее подтверждение без gid), и уже иметь конечные
    /// владельца, группу и права. Иначе запись не обновляется и подготовка отказывает.
    fn confirm_role_credential(
        &self,
        state: &mut InstallState,
        path: &Path,
    ) -> Result<(), CtlError> {
        let expected = state.db_role_credential.clone().ok_or_else(|| {
            CtlError::Other(format!(
                "db_role_credential_missing: {} has no recorded creation to confirm",
                path.display()
            ))
        })?;
        let snapshot = credential::read(self.layout, path, None)?.ok_or_else(|| {
            CtlError::Other(format!(
                "db_role_credential_missing: {} disappeared before it was confirmed",
                path.display()
            ))
        })?;
        let unchanged = match &expected {
            DbRoleCredential::Pending { sha256 } => snapshot.sha256() == sha256,
            DbRoleCredential::Ready { receipt } => {
                receipt.matches_identity_after_chown(snapshot.meta(), snapshot.sha256())
            }
        };
        if !unchanged || snapshot.gid() != state.hub_gid {
            return Err(CtlError::Other(format!(
                "db_role_credential_changed: {} is not the file whose creation this operation recorded; inspect it and start a new adopt",
                path.display()
            )));
        }
        state.db_role_credential = Some(DbRoleCredential::Ready {
            receipt: snapshot.receipt(),
        });
        state.save(self.layout)
    }

    /// Локальный источник без пароля обязан указывать на тот же кластер и ту же базу,
    /// которые читает `native_psql` по сокету по умолчанию: иначе дамп и проверки
    /// описывали бы одну базу, а перенос — другую. Сверяются system_identifier и oid
    /// базы; сам SQL идёт через stdin, ключей в аргументах нет.
    async fn check_source_location(&self, source: &DbIdentity) -> Result<(), CtlError> {
        let native = self.require_native_state_native()?;
        if native.db.source_password().is_some() {
            return Ok(());
        }
        let user = self.native_unit_user().await?;
        let out = run_ok(
            self.runner,
            "native psql source check",
            native_source_psql(&user, &native.db, SOURCE_LOCATION_SQL),
        )
        .await
        .map_err(|err| {
            CtlError::Other(format!(
                "native_source_unreachable: the configured database_url_file cannot be read as the native service account without a password ({err}); nothing native was touched"
            ))
        })?;
        let (system, oid) = parse_source_location(&stdout(&out))?;
        if system != source.system_identifier || oid != source.database_oid {
            return Err(CtlError::NativeConfigUnsupported(
                "database_url_file names another cluster or database than the native installation: adopt dumps the native cluster, so the source must be that same local database; nothing native was touched".into(),
            ));
        }
        Ok(())
    }

    fn advance(&self, rec: &mut OpRecord, phase: &str) -> Result<(), CtlError> {
        ops::advance(&self.ops_dir, rec, phase)
    }

    fn finish(&self, rec: &mut OpRecord, result: OpResult) -> Result<(), CtlError> {
        ops::finish(&self.ops_dir, rec, result)
    }

    fn checkpoint(&self, rec: &OpRecord) -> Result<(), CtlError> {
        ops::checkpoint(&self.ops_dir, rec)
    }

    fn ambiguous(&self, rec: &mut OpRecord, manual: Vec<String>) -> CtlError {
        rec.details.manual = manual;
        let _ = self.checkpoint(rec);
        CtlError::Ambiguous(rec.clone())
    }

    /// Отпечаток нативной конфигурации: запись начата им, продолжение сверяет его.
    fn check_fingerprint(&self, rec: &OpRecord) -> Result<(), CtlError> {
        let Some(recorded) = rec.details.adopt.fingerprint.as_deref() else {
            return Ok(());
        };
        let Some(native) = &self.native else {
            return Err(CtlError::AdoptNoNative);
        };
        let now = native.fingerprint();
        if recorded == now {
            return Ok(());
        }
        Err(CtlError::NativeConfigChanged(format!(
            "{} changed since operation {} began; inspect it and start a new adopt",
            native.config.display(),
            rec.id
        )))
    }

    async fn target_version(&self) -> Result<Version, CtlError> {
        if let Some(dir) = &self.args.from_dir {
            return release::dir_version(dir);
        }
        if let Some(version) = &self.args.version {
            return Ok(version.clone());
        }
        // Нативная версия — из собственного вывода бинаря: каталог релиза назван sha.
        if let Some(version) = self.native_version().await {
            return Ok(version);
        }
        release::resolve(self.src, None).await
    }

    /// Версия нативного бинаря, названная им самим.
    async fn native_version(&self) -> Option<Version> {
        let bin = native_binary(self.layout)?;
        let out = self
            .runner
            .run(cmd(&bin.display().to_string(), &["--version"]))
            .await
            .ok()?;
        if out.status != 0 {
            return None;
        }
        parse_native_version(&stdout(&out))
    }

    fn target(&self, rec: &OpRecord) -> Result<Version, CtlError> {
        rec.target
            .clone()
            .ok_or_else(|| CtlError::Other("adopt record without a target version".into()))
    }

    /// Compose установщика обязан быть точным рендером цели: чужое доверие в нём не
    /// отличить от нашего, поэтому такой файл не переписывается. Состояние берётся с
    /// диска — подготовка сохраняет именно его.
    fn compose_evidence(&self, rec: &OpRecord) -> Result<install::ComposeEvidence, CtlError> {
        let target = self.target(rec)?;
        if !render::installer_public_roots(&target) {
            return Ok(install::ComposeEvidence::Matches);
        }
        let state = InstallState::load(self.layout)?.unwrap_or_else(|| self.state.clone());
        let digest = self.compose_digest(rec, &target)?;
        install::compose_evidence(
            self.layout,
            &state,
            std::slice::from_ref(&target),
            digest.as_deref(),
        )
    }

    /// Чем доказан compose этой операции: отпечаток, записанный ею самой, или последней
    /// переносившей операцией с той же целью. Более старые записи и чужие цели не
    /// принимаются: следующая операция могла переписать файл.
    fn compose_digest(&self, rec: &OpRecord, target: &Version) -> Result<Option<String>, CtlError> {
        if let Some(digest) = &rec.details.compose_digest {
            return Ok(Some(digest.clone()));
        }
        let Some(writer) = install::last_writer(self.layout, rec)? else {
            return Ok(None);
        };
        if writer.kind == OpKind::Adopt && writer.target.as_ref() == Some(target) {
            return Ok(writer.details.compose_digest);
        }
        Ok(None)
    }

    fn compose_ambiguous(&self, rec: &mut OpRecord) -> CtlError {
        let target = self
            .target(rec)
            .map(|target| target.to_string())
            .unwrap_or_else(|_| "?".into());
        self.ambiguous(
            rec,
            vec![
                format!(
                    "compose_trust_unverified: {} is not the installer's render of {target}; the window is not advanced and no compose command was run",
                    self.layout.compose_dir().join("compose.yaml").display()
                ),
                "The maintenance flag, the fence drop-in, the native units and the database are left as they are.".into(),
                "Restore the installer's file (remove the edit), or keep the intended trust and finish by hand; `sudo canterlot adopt status` prints the next steps.".into(),
            ],
        )
    }

    fn window_started(&self, rec: &OpRecord) -> bool {
        rec.details.adopt.fence_dropin
            || rec.traffic == Traffic::Fenced
            || web::maintenance_flag(self.layout).exists()
            || !matches!(
                rec.phase.as_str(),
                "begin" | "prepare" | "fence" | "abort" | "aborted"
            )
    }

    fn evidence_missing_error(&self, rec: &OpRecord) -> CtlError {
        let consequence = if self.window_started(rec) {
            "the window state (maintenance and fencing) is left as it is; nothing further was changed; run `sudo canterlot adopt abort` to return to the native installation, or pass `--from-dir` with the verified release that prepared this operation"
        } else {
            "nothing native was stopped and the window has not started; run `sudo canterlot adopt abort`, then start a new adopt with a genuinely distinct target version and a verified bundle, or pass `--from-dir` with the verified release that prepared this operation"
        };
        CtlError::ReleasePayloadUnverified(format!(
            "operation {} has no durable release evidence; {consequence}",
            rec.id
        ))
    }

    fn payload_drift_error(&self, rec: &OpRecord, detail: &str) -> CtlError {
        let consequence = if self.window_started(rec) {
            "the window state is left as it is and nothing further was changed; run `sudo canterlot adopt abort` to return to the native installation"
        } else {
            "nothing native was stopped; run `sudo canterlot adopt abort` if an operation is in progress and retry with a genuinely distinct target version and a verified bundle"
        };
        CtlError::ReleasePayloadConflict(format!("{detail}; {consequence}"))
    }

    fn argument_conflict(&self, rec: &OpRecord, detail: String) -> CtlError {
        let state = if self.window_started(rec) {
            "the window is already in progress and its state was left as it is"
        } else {
            "the window has not started"
        };
        CtlError::Other(format!(
            "adopt_argument_conflict: {detail}; {state}, and nothing further was changed"
        ))
    }

    /// Сверяет явные аргументы продолжения с записанной целью и доказательством выпуска.
    /// Молча игнорировать другой номер версии, другой проверенный каталог или другой
    /// `--previous-web` нельзя: это могло бы подменить уже подготовленные файлы.
    fn check_explicit_release_args(&self, rec: &OpRecord) -> Result<(), CtlError> {
        let target = self.target(rec)?;
        if let Some(version) = &self.args.version
            && version != &target
        {
            return Err(self.argument_conflict(
                rec,
                format!("--version {version} conflicts with the recorded target {target}"),
            ));
        }
        let evidence = rec.details.adopt.release_evidence.as_ref();
        if let Some(dir) = &self.args.from_dir {
            let assets = release::asset_names(&target);
            let names = [
                assets.hub.as_str(),
                assets.web.as_str(),
                assets.csp.as_str(),
                assets.sums.as_str(),
            ];
            let staged = release::from_dir(dir, &names)?;
            if staged.version != target {
                return Err(self.argument_conflict(
                    rec,
                    format!(
                        "--from-dir holds {}, the operation targets {target}",
                        staged.version
                    ),
                ));
            }
            if let Some(evidence) = evidence {
                let hub = release::sha256_file(staged_file(&staged, &assets.hub)?)?;
                let web = release::sha256_file(staged_file(&staged, &assets.web)?)?;
                let csp = release::sha256_file(staged_file(&staged, &assets.csp)?)?;
                if hub != evidence.hub_archive_sha256
                    || web != evidence.web_archive_sha256
                    || csp != evidence.csp_source_sha256
                {
                    return Err(self.argument_conflict(
                        rec,
                        format!(
                            "--from-dir {} is a different verified bundle of {target} than the one this operation prepared",
                            dir.display()
                        ),
                    ));
                }
            }
        }
        if let Some(previous) = &self.args.previous_web {
            let recorded = rec.details.adopt.previous_web.as_ref();
            let conflict = if evidence.is_some() {
                recorded != Some(previous)
            } else {
                recorded.is_some_and(|recorded| recorded != previous)
            };
            if conflict {
                return Err(self.argument_conflict(
                    rec,
                    format!(
                        "--previous-web {} conflicts with the recorded {}",
                        previous.display(),
                        recorded
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| "none".into())
                    ),
                ));
            }
        }
        Ok(())
    }

    fn selected_release(
        &self,
        staged: &Staged,
        target: &Version,
    ) -> Result<SelectedRelease, CtlError> {
        if &staged.version != target {
            return Err(CtlError::Other(format!(
                "version_mismatch: the release holds {}, the operation targets {target}",
                staged.version
            )));
        }
        let assets = release::asset_names(target);
        let hub_archive = staged_file(staged, &assets.hub)?.to_path_buf();
        let web_archive = staged_file(staged, &assets.web)?.to_path_buf();
        let csp_archive = staged_file(staged, &assets.csp)?.to_path_buf();
        let hub = release::inspect_archive(&hub_archive)?;
        let web = release::inspect_archive(&web_archive)?;
        if !hub.iter().any(|entry| entry.kind == PayloadKind::File) {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "hub archive {} holds no regular files",
                hub_archive.display()
            )));
        }
        if !web.iter().any(|entry| entry.kind == PayloadKind::File) {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "web archive {} holds no regular files",
                web_archive.display()
            )));
        }
        let csp_text = fs::read_to_string(&csp_archive)?;
        let origin = self
            .native
            .as_ref()
            .map(|native| native.origin.as_str())
            .or(self.state.origin.as_deref())
            .unwrap_or_default();
        let rendered_csp = render::csp_for_origin(&csp_text, origin)?;
        let hub_sha256 = release::sha256_file(&hub_archive)?;
        let web_sha256 = release::sha256_file(&web_archive)?;
        let csp_source_sha256 = release::sha256_file(&csp_archive)?;
        Ok(SelectedRelease {
            hub_archive,
            web_archive,
            hub_sha256,
            web_sha256,
            csp_source_sha256,
            rendered_csp,
            hub,
            web,
        })
    }

    fn previous_web_sources(&self, rec: &OpRecord) -> Result<Vec<PathBuf>, CtlError> {
        let dir = self
            .args
            .previous_web
            .as_ref()
            .or(rec.details.adopt.previous_web.as_ref());
        let Some(dir) = dir else {
            return Ok(Vec::new());
        };
        match fs::symlink_metadata(dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(CtlError::ReleasePayloadInvalid(format!(
                    "previous_web_not_directory: {} is not a plain directory",
                    dir.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(CtlError::Other(format!(
                    "previous_web_missing: {}",
                    dir.display()
                )));
            }
            Err(err) => return Err(err.into()),
        }
        let mut sources = Vec::new();
        let mut children = Vec::new();
        if plain_dir(&dir.join("_app/immutable"))? {
            sources.push(dir.clone());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                // Ссылку в каталоге версий не разыменовываем: источником служит
                // только обычный каталог с собственным `_app/immutable`.
                continue;
            }
            if kind.is_dir() {
                let path = entry.path();
                if plain_dir(&path.join("_app/immutable"))? {
                    children.push(path);
                }
            }
        }
        children.sort();
        sources.extend(children);
        Ok(sources)
    }

    fn provenance(
        sources: &[PathBuf],
    ) -> Result<BTreeMap<String, BTreeSet<(u64, String)>>, CtlError> {
        let mut provenance = BTreeMap::new();
        for source in sources {
            let root = source.join("_app/immutable");
            for entry in release::scan_tree(&root)? {
                if entry.kind == PayloadKind::File {
                    let sha256 = entry.sha256.ok_or_else(|| {
                        CtlError::ReleasePayloadInvalid(format!(
                            "previous-web chunk {} has no digest",
                            entry.path
                        ))
                    })?;
                    provenance
                        .entry(format!("_app/immutable/{}", entry.path))
                        .or_insert_with(BTreeSet::new)
                        .insert((entry.size, sha256));
                }
            }
        }
        Ok(provenance)
    }

    fn check_provenance_current_paths(
        &self,
        rec: &OpRecord,
        web: &[PayloadEntry],
        provenance: &BTreeMap<String, BTreeSet<(u64, String)>>,
    ) -> Result<(), CtlError> {
        let current: BTreeSet<&str> = web.iter().map(|entry| entry.path.as_str()).collect();
        for path in provenance.keys() {
            // Если выбранный архив сам содержит этот путь, побеждает он: merge_chunks
            // не копирует поверх существующего файла. Отказ остаётся только для
            // производного файла, которого в текущем выпуске нет.
            if current.contains(path.as_str()) {
                continue;
            }
            if let Some(base) = derived_current_asset(path, &current) {
                return Err(self.payload_drift_error(
                    rec,
                    &format!("previous-web provides {path}, derived from the current asset {base}"),
                ));
            }
        }
        Ok(())
    }

    fn check_release_links(&self, rec: &OpRecord) -> Result<(), CtlError> {
        for (path, label) in [
            (self.layout.hub_current(), "hub current"),
            (self.layout.web_parent().join("build"), "web build"),
        ] {
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => {}
                Ok(_) => {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!(
                            "{label} {} exists and is not a symbolic link",
                            path.display()
                        ),
                    ));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    /// Проверяет то, что реально видят контейнеры: ссылки `hub/current` и `web/build`
    /// должны указывать на записанный выпуск, а охватывающие каталоги релиза, `bin` и
    /// веба — быть обычными `0755`. На первой подготовке ссылок ещё нет, поэтому эта
    /// проверка выполняется только при продолжении и продвижении старой записи.
    fn check_release_layout(&self, rec: &OpRecord, target: &Version) -> Result<(), CtlError> {
        let hub_root = self.layout.hub_release(target);
        let hub_releases = hub_root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| hub_root.clone());
        let web_root = self.layout.web_release(target);
        let web_releases = web_root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| web_root.clone());
        for (path, label) in [
            (&hub_releases, "hub releases root"),
            (&hub_root, "hub release root"),
            (&hub_root.join("bin"), "hub bin"),
            (&web_releases, "web releases root"),
            (&web_root, "web release root"),
        ] {
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    let mode = meta.permissions().mode();
                    if !safe_dir_mode(mode) {
                        return Err(self.payload_drift_error(
                            rec,
                            &format!(
                                "{label} {} has mode {:04o}, expected 0755",
                                path.display(),
                                mode & 0o7777
                            ),
                        ));
                    }
                }
                Ok(_) => {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!("{label} {} is not a plain directory", path.display()),
                    ));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!("{label} {} is missing", path.display()),
                    ));
                }
                Err(err) => return Err(err.into()),
            }
        }
        let expected = Path::new("releases").join(target.as_str());
        for (path, label) in [
            (self.layout.hub_current(), "hub current"),
            (self.layout.web_parent().join("build"), "web build"),
        ] {
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let actual = fs::read_link(&path)?;
                    if actual != expected {
                        return Err(self.payload_drift_error(
                            rec,
                            &format!(
                                "{label} {} points to {}, expected {}",
                                path.display(),
                                actual.display(),
                                expected.display()
                            ),
                        ));
                    }
                }
                Ok(_) => {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!("{label} {} is not a symbolic link", path.display()),
                    ));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!("{label} {} is missing", path.display()),
                    ));
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    fn check_existing_hub(
        &self,
        rec: &OpRecord,
        target: &Version,
        expected: &[PayloadEntry],
        require_existing: bool,
    ) -> Result<bool, CtlError> {
        let root = self.layout.hub_release(target);
        match fs::symlink_metadata(&root) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(self.payload_drift_error(
                    rec,
                    &format!(
                        "hub release root {} is not a plain directory",
                        root.display()
                    ),
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if require_existing {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!("hub release root {} is missing", root.display()),
                    ));
                }
                return Ok(false);
            }
            Err(err) => return Err(err.into()),
        }
        if !safe_dir_mode(fs::metadata(&root)?.permissions().mode()) {
            return Err(self.payload_drift_error(
                rec,
                &format!("hub release root {} has the wrong mode", root.display()),
            ));
        }
        let bin = root.join("bin");
        match fs::symlink_metadata(&bin) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                if !safe_dir_mode(meta.permissions().mode()) {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!("hub bin {} has the wrong mode", bin.display()),
                    ));
                }
            }
            Ok(_) => {
                return Err(self.payload_drift_error(
                    rec,
                    &format!("hub bin {} is not a plain directory", bin.display()),
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if require_existing {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!("hub bin {} is missing", bin.display()),
                    ));
                }
                return Ok(false);
            }
            Err(err) => return Err(err.into()),
        }
        let actual = release::scan_tree(&bin).map_err(|err| {
            self.payload_drift_error(
                rec,
                &format!("hub bin {} cannot be read: {err}", bin.display()),
            )
        })?;
        if actual.is_empty() {
            if require_existing {
                return Err(
                    self.payload_drift_error(rec, &format!("hub bin {} is empty", bin.display()))
                );
            }
            return Ok(false);
        }
        if let Some(diff) = release::manifest_difference(expected, &actual) {
            return Err(self.payload_drift_error(
                rec,
                &format!(
                    "hub bin {} does not match the selected archive: {diff}",
                    bin.display()
                ),
            ));
        }
        Ok(true)
    }

    fn check_existing_csp(
        &self,
        rec: &OpRecord,
        target: &Version,
        rendered: &str,
        require_existing: bool,
    ) -> Result<bool, CtlError> {
        let path = self.layout.hub_release(target).join("csp.txt");
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => Err(self
                .payload_drift_error(
                    rec,
                    &format!("CSP {} is not a regular file", path.display()),
                )),
            Ok(meta) if meta.nlink() != 1 => Err(self.payload_drift_error(
                rec,
                &format!("CSP {} has multiple hard links", path.display()),
            )),
            Ok(meta) if !safe_file_mode(meta.permissions().mode()) => Err(self
                .payload_drift_error(
                    rec,
                    &format!(
                        "CSP {} has mode {:04o}, expected 0644",
                        path.display(),
                        meta.permissions().mode() & 0o7777
                    ),
                )),
            Ok(_) => {
                let bytes = read_regular_no_follow(&path)?;
                if bytes != rendered.as_bytes() {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!(
                            "CSP {} differs from the rendered selected release; it is never replaced",
                            path.display()
                        ),
                    ));
                }
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if require_existing {
                    return Err(self
                        .payload_drift_error(rec, &format!("CSP {} is missing", path.display())));
                }
                Ok(false)
            }
            Err(err) => Err(err.into()),
        }
    }

    fn check_existing_web(
        &self,
        rec: &OpRecord,
        target: &Version,
        expected: &[PayloadEntry],
        provenance: &BTreeMap<String, BTreeSet<(u64, String)>>,
        require_existing: bool,
    ) -> Result<bool, CtlError> {
        let dir = self.layout.web_release(target);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(self.payload_drift_error(
                    rec,
                    &format!(
                        "web release root {} is not a plain directory",
                        dir.display()
                    ),
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if require_existing {
                    return Err(self.payload_drift_error(
                        rec,
                        &format!("web release root {} is missing", dir.display()),
                    ));
                }
                return Ok(false);
            }
            Err(err) => return Err(err.into()),
        }
        if !safe_dir_mode(fs::metadata(&dir)?.permissions().mode()) {
            return Err(self.payload_drift_error(
                rec,
                &format!("web release root {} has the wrong mode", dir.display()),
            ));
        }
        let actual = release::scan_tree(&dir).map_err(|err| {
            self.payload_drift_error(
                rec,
                &format!("web release {} cannot be read: {err}", dir.display()),
            )
        })?;
        if actual.is_empty() {
            if require_existing {
                return Err(self
                    .payload_drift_error(rec, &format!("web release {} is empty", dir.display())));
            }
            return Ok(false);
        }
        if let Some(diff) = web_payload_difference(expected, &actual, provenance) {
            return Err(self.payload_drift_error(
                rec,
                &format!(
                    "web release {} does not match the selected archive: {diff}",
                    dir.display()
                ),
            ));
        }
        Ok(true)
    }

    fn preflight_release(
        &self,
        rec: &OpRecord,
        staged: &Staged,
        target: &Version,
        require_existing: bool,
    ) -> Result<ReleasePlan, CtlError> {
        let selected = self.selected_release(staged, target)?;
        let previous_web_root = self
            .args
            .previous_web
            .clone()
            .or_else(|| rec.details.adopt.previous_web.clone());
        let previous_web = self.previous_web_sources(rec)?;
        let provenance = Self::provenance(&previous_web)?;
        self.check_provenance_current_paths(rec, &selected.web, &provenance)?;
        self.check_release_links(rec)?;
        let hub_ready = self.check_existing_hub(rec, target, &selected.hub, require_existing)?;
        let csp_exists =
            self.check_existing_csp(rec, target, &selected.rendered_csp, require_existing)?;
        let web_ready =
            self.check_existing_web(rec, target, &selected.web, &provenance, require_existing)?;
        Ok(ReleasePlan {
            selected,
            previous_web_root,
            previous_web,
            provenance,
            hub_ready,
            web_ready,
            csp_exists,
        })
    }

    fn evidence_from_actual(
        &self,
        rec: &OpRecord,
        plan: &ReleasePlan,
    ) -> Result<ReleaseEvidence, CtlError> {
        let target = self.target(rec)?;
        let hub_dir = self.layout.hub_release(&target).join("bin");
        let web_dir = self.layout.web_release(&target);
        let csp_path = self.layout.hub_release(&target).join("csp.txt");
        let hub = release::scan_tree(&hub_dir)?;
        let web = release::scan_tree(&web_dir)?;
        if let Some(diff) = release::manifest_difference(&plan.selected.hub, &hub) {
            return Err(self.payload_drift_error(
                rec,
                &format!("hub payload does not match the selected archive: {diff}"),
            ));
        }
        if let Some(diff) = web_payload_difference(&plan.selected.web, &web, &plan.provenance) {
            return Err(self.payload_drift_error(
                rec,
                &format!("web payload does not match the selected archive: {diff}"),
            ));
        }
        let csp = release::inspect_file(&csp_path)?;
        if csp.mode != 0o644
            || csp.sha256.as_deref()
                != Some(&release::sha256_bytes(
                    plan.selected.rendered_csp.as_bytes(),
                ))
        {
            return Err(self.payload_drift_error(
                rec,
                &format!(
                    "CSP {} does not match the rendered selected release",
                    csp_path.display()
                ),
            ));
        }
        Ok(ReleaseEvidence {
            version: target.to_string(),
            hub_archive_sha256: plan.selected.hub_sha256.clone(),
            web_archive_sha256: plan.selected.web_sha256.clone(),
            csp_source_sha256: plan.selected.csp_source_sha256.clone(),
            csp,
            hub,
            web,
        })
    }

    fn recheck_release_payload(
        &self,
        rec: &OpRecord,
        evidence: &ReleaseEvidence,
    ) -> Result<(), CtlError> {
        let target = self.target(rec)?;
        if evidence.version != target.to_string() {
            return Err(self.payload_drift_error(
                rec,
                &format!(
                    "release evidence names {}, the operation targets {target}",
                    evidence.version
                ),
            ));
        }
        self.check_release_layout(rec, &target)?;
        let hub_dir = self.layout.hub_release(&target).join("bin");
        let hub = release::scan_tree(&hub_dir).map_err(|err| {
            self.payload_drift_error(
                rec,
                &format!("hub payload {} cannot be read: {err}", hub_dir.display()),
            )
        })?;
        if let Some(diff) = release::manifest_difference(&evidence.hub, &hub) {
            return Err(self.payload_drift_error(
                rec,
                &format!("hub payload has drifted since prepare: {diff}"),
            ));
        }
        let web_dir = self.layout.web_release(&target);
        let web = release::scan_tree(&web_dir).map_err(|err| {
            self.payload_drift_error(
                rec,
                &format!("web payload {} cannot be read: {err}", web_dir.display()),
            )
        })?;
        if let Some(diff) = release::manifest_difference(&evidence.web, &web) {
            return Err(self.payload_drift_error(
                rec,
                &format!("web payload has drifted since prepare: {diff}"),
            ));
        }
        let csp_path = self.layout.hub_release(&target).join("csp.txt");
        let csp = release::inspect_file(&csp_path).map_err(|err| {
            self.payload_drift_error(
                rec,
                &format!("CSP {} cannot be read: {err}", csp_path.display()),
            )
        })?;
        if csp != evidence.csp {
            return Err(self.payload_drift_error(
                rec,
                &format!("CSP {} has drifted since prepare", csp_path.display()),
            ));
        }
        Ok(())
    }

    /// Проверяет доказательство выпуска перед дальнейшим движением. У записи прежней
    /// версии его нет: явный `--from-dir` позволяет сверить установленное и записать
    /// доказательство, иначе продолжение закрыто. `abort` сюда не заходит.
    fn ensure_release_evidence(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        if rec.details.adopt.committed {
            return Ok(());
        }
        self.check_explicit_release_args(rec)?;
        if let Some(evidence) = rec.details.adopt.release_evidence.clone() {
            return self.recheck_release_payload(rec, &evidence);
        }
        let Some(dir) = &self.args.from_dir else {
            return Err(self.evidence_missing_error(rec));
        };
        let target = self.target(rec)?;
        let assets = release::asset_names(&target);
        let names = [
            assets.hub.as_str(),
            assets.web.as_str(),
            assets.csp.as_str(),
            assets.sums.as_str(),
        ];
        let staged = release::from_dir(dir, &names)?;
        let plan = self.preflight_release(rec, &staged, &target, true)?;
        self.check_release_layout(rec, &target)?;
        let evidence = self.evidence_from_actual(rec, &plan)?;
        rec.details.adopt.release_evidence = Some(evidence);
        self.checkpoint(rec)
    }

    /// Отказ старой незавершённой раскладке до точки фиксации. Сообщение намеренно
    /// не содержит ни путей, ни значений конфигурации, ни строк разбора TOML.
    fn legacy_layout_refusal() -> CtlError {
        CtlError::Other(
            "notify_token_layout_indeterminate: the prepared layout of this old operation cannot be verified; run `sudo canterlot adopt abort` and start a new adopt".into(),
        )
    }

    /// Есть ли у незавершённой записи прежнее прямое монтирование ключа Gotify. Флаг
    /// раскладки — основной признак. Для записи без него известное поле состояния —
    /// однозначное «да»; поддерживаемое отсутствие Gotify подтверждается только целым
    /// набором файлов: корректный `hub.toml` без действующего `token_file` и base compose,
    /// байт-в-байт совпадающий с текущим рендером для этого состояния и цели. Любое
    /// расхождение до точки фиксации — отказ; после неё helper не вызывается.
    fn legacy_notify_token_layout(&self, rec: &OpRecord) -> Result<bool, CtlError> {
        if rec.details.adopt.notify_token_layout_migrated {
            return Ok(false);
        }
        let state = InstallState::load(self.layout)
            .map_err(|_| Self::legacy_layout_refusal())?
            .ok_or_else(Self::legacy_layout_refusal)?;
        if state.notify_token_file.is_some() {
            return Ok(true);
        }
        if state.notify_token_receipt.is_some() {
            return Err(Self::legacy_layout_refusal());
        }
        let hub = self.layout.hub_etc().join("hub.toml");
        let text = std::fs::read_to_string(&hub).map_err(|_| Self::legacy_layout_refusal())?;
        let doc: toml::Table = toml::from_str(&text).map_err(|_| Self::legacy_layout_refusal())?;
        match doc
            .get("notify")
            .and_then(|notify| notify.get("gotify"))
            .and_then(|gotify| gotify.get("token_file"))
            .and_then(toml::Value::as_str)
        {
            None => {}
            Some(render::HUB_NOTIFY_TOKEN) => return Err(Self::legacy_layout_refusal()),
            Some(_) => return Ok(true),
        }
        let compose_path = self.layout.compose_dir().join("compose.yaml");
        let actual =
            std::fs::read_to_string(&compose_path).map_err(|_| Self::legacy_layout_refusal())?;
        let expected = render::render_compose(&state, &self.target(rec)?);
        if actual != expected {
            return Err(Self::legacy_layout_refusal());
        }
        Ok(false)
    }

    async fn drive(&self, rec: &mut OpRecord, phase: AdoptPhase) -> Result<(), CtlError> {
        // Подготовка уже записана: команда только подтверждает это, окно — отдельным
        // шагом. У записи прежней версии доказательства выпуска нет, поэтому до окна
        // такая команда отказывает, а после него повтор не ломается.
        if phase == AdoptPhase::Prepare && !matches!(rec.phase.as_str(), "begin" | "prepare") {
            self.ensure_release_evidence(rec)?;
            return Ok(());
        }
        // Окно уже началось по записи прежней версии с нативным монтированием ключа:
        // перерисовывать конфигурацию после простоя нельзя, поэтому только `abort`.
        if !rec.details.adopt.committed
            && !matches!(rec.phase.as_str(), "begin" | "prepare" | "fence")
            && self.legacy_notify_token_layout(rec)?
        {
            return Err(CtlError::Other(format!(
                "notify_token_layout_legacy: operation {} began before the notify token copy layout and is already past `fence`; run `sudo canterlot adopt abort` and start a new adopt",
                rec.id
            )));
        }
        let mut release_checked = false;
        let mut precommit_checked = false;
        loop {
            // Доказательство выпуска проверяется один раз за команду, перед первым
            // движением вперёд. Без него продолжение не начинается; у записи прежней
            // версии явный --from-dir позволяет сверить установленное и записать его.
            if !release_checked
                && matches!(
                    rec.phase.as_str(),
                    "fence"
                        | "dump"
                        | "postgres"
                        | "restore"
                        | "identity"
                        | "recreate"
                        | "probe"
                        | "switchback"
                        | "awaiting_admit"
                )
            {
                self.ensure_release_evidence(rec)?;
                release_checked = true;
            }
            // Каждый шаг после ограждения, который может запустить или переписать
            // compose, требует точного рендера цели. `abort` не блокируется.
            if !matches!(
                rec.phase.as_str(),
                "begin" | "prepare" | "fence" | "abort" | "aborted" | "admitted" | "done"
            ) && render::installer_public_roots(&self.target(rec)?)
            {
                match self.compose_evidence(rec) {
                    Ok(install::ComposeEvidence::Matches) => {}
                    Ok(install::ComposeEvidence::Missing | install::ComposeEvidence::Altered)
                    | Err(_) => return Err(self.compose_ambiguous(rec)),
                }
            }
            // С фазы postgres окно опирается на снятый дамп: поднявшийся снова нативный
            // хаб мог записать в базу после него, и тогда копия в compose устарела.
            if matches!(
                rec.phase.as_str(),
                "postgres" | "restore" | "identity" | "recreate" | "probe" | "switchback"
            ) {
                self.refuse_if_native_restarted(rec).await?;
            }
            // Строка подключения роли проверяется перед каждой чувствительной фазой:
            // после подготовки файл мог быть заменён или удалён. Отказ до `fence`
            // ничего не меняет, позже оставляет безопасный `abort`.
            if matches!(
                rec.phase.as_str(),
                "fence"
                    | "dump"
                    | "postgres"
                    | "restore"
                    | "identity"
                    | "recreate"
                    | "probe"
                    | "switchback"
            ) {
                self.verify_staged_credential(rec)?;
            }
            // Продолжение уже начатого окна не проходит через `fence`: проверяем
            // смонтированные файлы один раз за команду до первого `compose`.
            if !precommit_checked
                && !rec.details.adopt.committed
                && matches!(
                    rec.phase.as_str(),
                    "dump"
                        | "postgres"
                        | "restore"
                        | "identity"
                        | "recreate"
                        | "probe"
                        | "switchback"
                )
            {
                self.verify_precommit_state(rec).await?;
                precommit_checked = true;
            }
            match rec.phase.as_str() {
                "begin" | "prepare" => {
                    self.prepare(rec).await?;
                    if phase == AdoptPhase::Prepare {
                        return Ok(());
                    }
                }
                "fence" => {
                    self.fence(rec).await?;
                    precommit_checked = true;
                }
                "dump" => self.dump(rec).await?,
                "postgres" => self.compose_postgres(rec).await?,
                "restore" => self.restore(rec).await?,
                "identity" => self.verify_identity(rec).await?,
                "recreate" => self.recreate(rec).await?,
                "probe" => self.probe(rec).await?,
                "switchback" => self.switchback(rec).await?,
                "awaiting_admit" | "done" => return Ok(()),
                "admit" | "admitted" => {
                    return Err(CtlError::Other(format!(
                        "adopt_wrong_command: the operation is at phase {}; run `sudo canterlot adopt admit` to finish it",
                        rec.phase
                    )));
                }
                "abort" | "aborted" => {
                    return Err(CtlError::Other(format!(
                        "adopt_wrong_command: the operation is at phase {}; run `sudo canterlot adopt abort` to finish the return",
                        rec.phase
                    )));
                }
                other => {
                    // Записанные ручные шаги остаются: к ним добавляется строка о фазе.
                    let mut manual = rec.details.manual.clone();
                    manual.push(format!(
                        "unknown phase {other}; inspect {} and the stack and finish by hand",
                        self.ops_dir.join(format!("{}.json", rec.id)).display()
                    ));
                    return Err(self.ambiguous(rec, manual));
                }
            }
        }
    }

    // ---- окно ----------------------------------------------------------------------

    fn source_identity(&self, rec: &mut OpRecord) -> Result<DbIdentity, CtlError> {
        match rec.details.adopt.source_identity.clone() {
            Some(identity) => Ok(identity),
            None => Err(self.refuse(rec, "the record holds no identity of the native database")),
        }
    }

    /// Отказ, который не возвращает установку сам: он записывается в запись операции
    /// (его видит и `adopt status`) и называет `abort`.
    fn refuse(&self, rec: &mut OpRecord, why: &str) -> CtlError {
        self.ambiguous(
            rec,
            vec![
                why.to_owned(),
                "nothing was changed by this refusal; run `sudo canterlot adopt abort` to go back to the native hub".to_owned(),
            ],
        )
    }

    fn ambiguous_err(&self, rec: &OpRecord, why: &str) -> CtlError {
        let mut rec = rec.clone();
        rec.details.manual = vec![why.to_owned()];
        CtlError::Ambiguous(rec)
    }

    async fn stop_native_hub(&self) -> Result<(), CtlError> {
        run_ok(
            self.runner,
            "systemctl stop canterlot-hub",
            cmd("systemctl", &["stop", NATIVE_HUB_UNIT]),
        )
        .await?;
        Ok(())
    }

    async fn native_hub_active(&self) -> Result<bool, CtlError> {
        let out = self
            .runner
            .run(cmd("systemctl", &["is-active", NATIVE_HUB_UNIT]))
            .await?;
        Ok(out.status == 0)
    }

    async fn daemon_reload(&self) -> Result<(), CtlError> {
        run_ok(
            self.runner,
            "systemctl daemon-reload",
            cmd("systemctl", &["daemon-reload"]),
        )
        .await?;
        Ok(())
    }

    /// Drop-in записан и перечитан systemd: юнит не запустится, пока файл на месте.
    /// Флаг в записи ставится до файла, поэтому оборванный запуск не оставит файл,
    /// о котором запись не знает. Повтор ничего не меняет, если файл уже такой.
    async fn ensure_fence_dropin(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        if !rec.details.adopt.fence_dropin {
            rec.details.adopt.fence_dropin = true;
            self.checkpoint(rec)?;
        }
        let path = fence_dropin_path(self.layout);
        let body = format!(
            "# Written by `canterlot adopt`: keeps the native hub down while the window is open\n# and after the move. Remove this file and run `systemctl daemon-reload` to allow it again.\n[Unit]\nConditionPathExists={FENCE_NEVER_PATH}\n"
        );
        if fs::read_to_string(&path).is_ok_and(|have| have == body) {
            return Ok(());
        }
        if let Some(dir) = path.parent() {
            fsx::ensure_dir(&self.layout.root, dir, 0o755)?;
        }
        fsx::write_atomic_mode(&path, body.as_bytes(), 0o644)?;
        self.daemon_reload().await
    }

    /// Снимает drop-in и перечитывает юниты. Вызывается до `enable` и `start`: пока
    /// условие не выполнено, запуск молча ничего не делает.
    async fn remove_fence_dropin(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let path = fence_dropin_path(self.layout);
        if !rec.details.adopt.fence_dropin && !path.exists() {
            return Ok(());
        }
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        self.daemon_reload().await?;
        rec.details.adopt.fence_dropin = false;
        self.checkpoint(rec)
    }

    /// Нативный хаб после ограждения мог запускаться: юнит активен или drop-in пропал.
    /// Время запуска systemd для этого не годится: у выключенного, остановленного и
    /// ни на что не ссылающегося юнита оно пустое, а перезагрузка его обнуляет. Без
    /// записанного ограждения сравнивать не с чем.
    async fn native_state_changed(&self, rec: &OpRecord) -> Result<bool, CtlError> {
        if !rec.details.adopt.fence_dropin {
            return Ok(false);
        }
        Ok(!fence_dropin_path(self.layout).is_file() || self.native_hub_active().await?)
    }

    /// Выключает юнит хаба, чтобы перезагрузка не подняла его посреди окна, и ставит
    /// drop-in. Юнит, выключенный ещё до ограждения, отвергается здесь, до остановки:
    /// возврат не смог бы включить его обратно.
    async fn disable_native_hub(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        if rec.details.adopt.hub_was_enabled.is_none() {
            let enabled = self
                .runner
                .run(cmd("systemctl", &["is-enabled", NATIVE_HUB_UNIT]))
                .await?
                .status
                == 0;
            if !enabled {
                return Err(CtlError::Other(
                    "native_unit_not_enabled: canterlot-hub is not enabled; abort would not bring it back, so nothing was stopped".into(),
                ));
            }
            rec.details.adopt.hub_was_enabled = Some(true);
            self.checkpoint(rec)?;
        }
        // Drop-in раньше `disable` и остановки: на каждом шаге хаб уже не поднимется.
        self.ensure_fence_dropin(rec).await?;
        if rec.details.adopt.hub_was_enabled == Some(true) {
            run_ok(
                self.runner,
                "systemctl disable canterlot-hub",
                cmd("systemctl", &["disable", NATIVE_HUB_UNIT]),
            )
            .await?;
        }
        Ok(())
    }

    /// Снимок нативного ключа Gotify. Доступ проверяется от имени учётной записи
    /// нативного юнита, а чтение связывается с теми же метаданными: подмена файла между
    /// проверкой и открытием отвергается. `Group=`/`SupplementaryGroups=` юнита не
    /// воспроизводятся — проверка идёт с обычными группами учётной записи; этого
    /// достаточно для отказа, но не для расширения доступа.
    async fn read_native_notify_token(&self, path: &Path) -> Result<native::CloudKey, CtlError> {
        let before = match std::fs::symlink_metadata(path) {
            Err(err) => {
                return Err(CtlError::Other(format!(
                    "native_notify_token_unreadable: {}: {err}",
                    path.display()
                )));
            }
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(CtlError::NativeConfigUnsupported(format!(
                    "[notify.gotify].token_file = {} is not a regular file; adopt copies only a regular file",
                    path.display()
                )));
            }
            Ok(meta) => meta,
        };
        let expected = CloudKeyReceipt::of(&before, String::new());
        let user = self.native_unit_user().await?;
        run_ok(
            self.runner,
            "runuser test -r notify token",
            cmd(
                "runuser",
                &["-u", &user, "--", "test", "-r", &path.display().to_string()],
            ),
        )
        .await?;
        native::read_notify_token_expected(path, &expected)
    }

    /// Кладёт проверенный снимок в нативную установку: отпечаток и копия дальше говорят
    /// об одних и тех же байтах.
    async fn load_notify_token(&mut self) -> Result<(), CtlError> {
        let Some(path) = self
            .native
            .as_ref()
            .and_then(|native| native.notify_token.clone())
        else {
            return Ok(());
        };
        let snapshot = self.read_native_notify_token(&path).await?;
        if let Some(native) = self.native.as_mut() {
            native.notify_token_snapshot = Some(snapshot);
        }
        Ok(())
    }

    /// Снимок ключа справочных данных: байты и метаданные одного безопасного открытия,
    /// затем та же точка читается под учётной записью службы. Совпадение inode, размера
    /// и хеша доказывает, что служба прочитала именно проверенный файл.
    async fn read_native_model_benchmarks_key(
        &self,
        path: &Path,
    ) -> Result<native::CloudKey, CtlError> {
        use std::os::unix::fs::MetadataExt as _;
        let (meta, key) = crate::cloud_key::read_native_snapshot(
            path,
            "[model_benchmarks].key_file",
            "native_model_benchmarks_key",
        )?;
        native::validate_model_benchmarks_key(&key)?;
        let user = self.native_unit_user().await?;
        if user == "root" {
            return Ok(key);
        }
        // Явный Group= допустим, только если это основная группа той же учётной
        // записи: тогда runuser воспроизводит её. Имя резолвится в число до запуска.
        let group = run_ok(
            self.runner,
            "systemctl show unit group",
            cmd(
                "systemctl",
                &["show", "-p", "Group", "--value", NATIVE_HUB_UNIT],
            ),
        )
        .await?;
        let group = stdout(&group);
        let group = group.trim();
        if !group.is_empty() {
            let explicit_gid = if let Ok(gid) = group.parse::<u32>() {
                gid
            } else {
                let out = run_ok(
                    self.runner,
                    "getent group",
                    cmd("getent", &["group", group]),
                )
                .await?;
                let line = stdout(&out);
                line.split(':')
                    .nth(2)
                    .and_then(|gid| gid.parse::<u32>().ok())
                    .ok_or_else(|| {
                        CtlError::NativeConfigUnsupported(format!(
                            "the native hub unit Group={group} cannot be resolved to a numeric gid; adopt cannot prove [model_benchmarks].key_file access"
                        ))
                    })?
            };
            let primary =
                run_ok(self.runner, "id primary group", cmd("id", &["-g", &user])).await?;
            let primary: u32 = stdout(&primary)
                .trim()
                .parse()
                .map_err(|_| CtlError::BadOutput("id -g native hub user".into()))?;
            if explicit_gid != primary {
                return Err(CtlError::NativeConfigUnsupported(format!(
                    "the native hub unit Group={group} resolves to gid {explicit_gid}, but {user} has primary gid {primary}; adopt does not widen or replace the unit's group"
                )));
            }
        }
        let supplementary = run_ok(
            self.runner,
            "systemctl show supplementary groups",
            cmd(
                "systemctl",
                &[
                    "show",
                    "-p",
                    "SupplementaryGroups",
                    "--value",
                    NATIVE_HUB_UNIT,
                ],
            ),
        )
        .await?;
        if !stdout(&supplementary).trim().is_empty() {
            return Err(CtlError::NativeConfigUnsupported(
                "the native hub unit sets SupplementaryGroups=; adopt cannot reproduce its file access for [model_benchmarks].key_file"
                    .into(),
            ));
        }
        // Одно открытие под службой: идентичность и хеш берутся с одного fd, а не с
        // двух независимых поисков имени. Секрет в вывод не попадает.
        let script = "exec 3<\"$1\" || exit 1; stat -Lc '%d:%i:%s:%h:%u:%g:%a' /proc/self/fd/3 || exit 1; sha256sum <&3";
        let out = run_ok(
            self.runner,
            "runuser read model benchmarks key",
            cmd(
                "runuser",
                &[
                    "-u",
                    &user,
                    "--",
                    "timeout",
                    "10",
                    "sh",
                    "-c",
                    script,
                    "sh",
                    &path.display().to_string(),
                ],
            ),
        )
        .await
        .map_err(|err| {
            CtlError::Other(format!(
                "native_model_benchmarks_key_unreadable: [model_benchmarks].key_file {} is not readable by the native hub account: {err}",
                path.display()
            ))
        })?;
        let text = stdout(&out);
        let mut lines = text.lines();
        let stat = lines
            .next()
            .ok_or_else(|| CtlError::BadOutput("runuser stat model benchmarks key".into()))?;
        let digest = lines
            .next()
            .and_then(|line| line.split_whitespace().next())
            .ok_or_else(|| CtlError::BadOutput("runuser sha256 model benchmarks key".into()))?;
        if lines.next().is_some() {
            return Err(CtlError::BadOutput(
                "runuser model benchmarks key output".into(),
            ));
        }
        let mut parts = stat.trim().split(':');
        let (
            Some(device),
            Some(inode),
            Some(size),
            Some(links),
            Some(uid),
            Some(gid),
            Some(mode),
            None,
        ) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        )
        else {
            return Err(CtlError::BadOutput(
                "runuser stat model benchmarks key".into(),
            ));
        };
        let parse = |value: &str, what: &str| {
            value
                .parse::<u64>()
                .map_err(|_| CtlError::BadOutput(what.into()))
        };
        let device = parse(device, "runuser stat device")?;
        let inode = parse(inode, "runuser stat inode")?;
        let size = parse(size, "runuser stat size")?;
        let links = parse(links, "runuser stat links")?;
        let uid = parse(uid, "runuser stat uid")? as u32;
        let gid = parse(gid, "runuser stat gid")? as u32;
        let mode = u32::from_str_radix(mode, 8)
            .map_err(|_| CtlError::BadOutput("runuser stat mode".into()))?;
        if digest != key.digest()
            || device != meta.dev()
            || inode != meta.ino()
            || size != meta.len()
            || links != 1
            || uid != meta.uid()
            || gid != meta.gid()
            || mode != meta.mode() & 0o777
        {
            return Err(CtlError::Other(format!(
                "native_model_benchmarks_key_unreadable: [model_benchmarks].key_file {} changed or differs when read as the native hub account",
                path.display()
            )));
        }
        Ok(key)
    }

    async fn load_model_benchmarks_key(&mut self) -> Result<(), CtlError> {
        let Some(path) = self
            .native
            .as_ref()
            .and_then(|native| native.model_benchmarks_key.clone())
        else {
            return Ok(());
        };
        let snapshot = self.read_native_model_benchmarks_key(&path).await?;
        if let Some(native) = self.native.as_mut() {
            native.model_benchmarks_key_snapshot = Some(snapshot);
        }
        Ok(())
    }

    /// Оба необязательных ключа читаются до отпечатка одним безопасным снимком.
    async fn load_secrets(&mut self) -> Result<(), CtlError> {
        self.load_notify_token().await?;
        self.load_model_benchmarks_key().await
    }

    /// Учётная запись нативного юнита: под ней он работает и после abort.
    async fn native_unit_user(&self) -> Result<String, CtlError> {
        let out = run_ok(
            self.runner,
            "systemctl show canterlot-hub user",
            cmd(
                "systemctl",
                &["show", "-p", "User", "--value", NATIVE_HUB_UNIT],
            ),
        )
        .await?;
        let user = stdout(&out);
        Ok(if user.is_empty() { "root".into() } else { user })
    }

    async fn owner_of(&self, path: &Path) -> Result<String, CtlError> {
        let out = run_ok(
            self.runner,
            "stat owner",
            cmd("stat", &["-c", "%U", "--", &path.display().to_string()]),
        )
        .await?;
        Ok(stdout(&out))
    }

    /// Владелец, группа и права файла: по ним проверяется, что после перерисовки
    /// конфигурацию прочитает контейнер с числовыми uid/gid.
    async fn stat_owner_gid_mode(&self, path: &Path) -> Result<(String, u32, u32), CtlError> {
        let out = run_ok(
            self.runner,
            "stat owner gid mode",
            cmd(
                "stat",
                &["-c", "%U:%g:%a", "--", &path.display().to_string()],
            ),
        )
        .await?;
        let text = stdout(&out);
        let mut parts = text.split(':');
        let (Some(owner), Some(gid), Some(mode), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(CtlError::BadOutput("stat owner gid mode".into()));
        };
        let gid = gid
            .parse()
            .map_err(|_| CtlError::BadOutput("stat gid".into()))?;
        let mode =
            u32::from_str_radix(mode, 8).map_err(|_| CtlError::BadOutput("stat mode".into()))?;
        Ok((owner.to_owned(), gid, mode))
    }

    /// Числовые uid, gid и права: по ним проверяется, что контейнер прочитает файл.
    async fn stat_uid_gid_mode(&self, path: &Path) -> Result<(u32, u32, u32), CtlError> {
        let out = run_ok(
            self.runner,
            "stat uid gid mode",
            cmd(
                "stat",
                &["-c", "%u:%g:%a", "--", &path.display().to_string()],
            ),
        )
        .await?;
        let text = stdout(&out);
        let mut parts = text.split(':');
        let (Some(uid), Some(gid), Some(mode), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(CtlError::BadOutput("stat uid gid mode".into()));
        };
        let uid = uid
            .parse()
            .map_err(|_| CtlError::BadOutput("stat uid".into()))?;
        let gid = gid
            .parse()
            .map_err(|_| CtlError::BadOutput("stat gid".into()))?;
        let mode =
            u32::from_str_radix(mode, 8).map_err(|_| CtlError::BadOutput("stat mode".into()))?;
        Ok((uid, gid, mode))
    }

    /// Проверка перед фазами, где остаток окна уже опирается на снятый дамп.
    async fn refuse_if_native_restarted(&self, rec: &OpRecord) -> Result<(), CtlError> {
        if self.native_state_changed(rec).await? {
            return Err(CtlError::Other(format!(
                "native_hub_restarted: canterlot-hub started again after the dump ({}); its database may be newer than the copy in compose, so the window cannot continue — run `canterlot adopt abort` and start over",
                rec.id
            )));
        }
        Ok(())
    }

    /// Ни одного соединения нативной базы, кроме собственного: окно начинается только
    /// когда нативный хаб действительно отпустил базу.
    async fn wait_native_idle(&self) -> Result<(), CtlError> {
        let mut last = String::from("no attempt");
        for attempt in 0..self.host.retries.max(1) {
            if attempt > 0 {
                tokio::time::sleep(self.host.retry_delay).await;
            }
            let out = run_ok(
                self.runner,
                "native psql connections",
                native_psql(
                    "postgres",
                    "select count(*) from pg_stat_activity where datname = 'canterlot' and pid <> pg_backend_pid();\n",
                ),
            )
            .await?;
            let count = stdout(&out);
            if count.trim() == "0" {
                return Ok(());
            }
            last = format!("{count} connection(s) to the native database");
        }
        Err(CtlError::NotReady(last))
    }

    async fn wait_postgres(&self) -> Result<(), CtlError> {
        let mut last = String::from("no attempt");
        for attempt in 0..self.host.retries.max(1) {
            if attempt > 0 {
                tokio::time::sleep(self.host.retry_delay).await;
            }
            let out = self
                .runner
                .run(compose(
                    self.layout,
                    &["exec", "-T", "postgres", "pg_isready", "-U", "postgres"],
                ))
                .await;
            match out {
                Ok(out) if out.status == 0 => return Ok(()),
                Ok(out) => last = format!("pg_isready exited with {}", out.status),
                Err(err) => last = err.to_string(),
            }
        }
        Err(CtlError::NotReady(last))
    }

    fn compose_fenced(&self, args: &[&str]) -> Cmd {
        let dir = self.layout.compose_dir();
        let mut all = vec![
            "compose".to_owned(),
            "-f".into(),
            dir.join("compose.yaml").display().to_string(),
            "-f".into(),
            dir.join("compose.fenced.yaml").display().to_string(),
        ];
        all.extend(args.iter().map(|a| (*a).to_owned()));
        let mut c = cmd("docker", &[]);
        c.args = all;
        c
    }

    /// Возврат к нативной установке: база не тронута, службы поднимаются, обслуживание
    /// снимается. Хаб compose останавливается и проверяется до любого шага, который
    /// мог бы поднять нативный: два хаба на одной базе никогда не работают вместе.
    /// Об успехе сообщается только после проверки: иначе «нативный хаб работает» было бы
    /// догадкой. Возвращает ручные шаги для копии базы, которую удалить не вышло.
    async fn return_to_native(&self, rec: &mut OpRecord) -> Result<Vec<String>, CtlError> {
        let mut problems = Vec::new();
        let mut leftovers = Vec::new();
        let compose_file = self.layout.compose_dir().join("compose.yaml");
        if self.compose_touched(rec) {
            if let Err(err) = self.stop_compose_hub().await {
                rec.details.manual = vec![
                    format!(
                        "the compose hub did not stop ({err}); the native hub was NOT started, so that two hubs never share the database"
                    ),
                    format!(
                        "stop it by hand: docker compose -f {} stop hub caddy; then run `canterlot adopt abort` again",
                        compose_file.display()
                    ),
                    format!(
                        "last resort, only when Docker does not answer at all and the compose hub cannot be running: rm {}; systemctl daemon-reload; systemctl enable --now {NATIVE_HUB_UNIT}; rm -f {}",
                        fence_dropin_path(self.layout).display(),
                        web::maintenance_flag(self.layout).display()
                    ),
                ];
                let _ = self.checkpoint(rec);
                return Err(CtlError::Ambiguous(rec.clone()));
            }
            leftovers = self.cleanup_compose_copy(rec).await;
            if let Err(err) =
                run_ok(self.runner, "compose down", compose(self.layout, &["down"])).await
            {
                problems.push(format!(
                    "the compose stack did not stop ({err}); stop it by hand: docker compose -f {} down",
                    compose_file.display()
                ));
            }
        }
        // Drop-in снимается и перечитывается до `enable` и `start`: пока условие не
        // выполнено, запуск молча ничего не делает.
        if let Err(err) = self.remove_fence_dropin(rec).await {
            problems.push(format!(
                "the fence drop-in was not removed ({err}); run `rm {}; systemctl daemon-reload`",
                fence_dropin_path(self.layout).display()
            ));
        }
        // Ограждение выключило юнит хаба: возврат включает его обратно, иначе
        // перезагрузка оставила бы установку без хаба.
        if rec.details.adopt.hub_was_enabled == Some(true)
            && let Err(err) = run_ok(
                self.runner,
                "systemctl enable canterlot-hub",
                cmd("systemctl", &["enable", NATIVE_HUB_UNIT]),
            )
            .await
        {
            problems.push(format!(
                "canterlot-hub was not enabled again ({err}); run `systemctl enable canterlot-hub`"
            ));
        }
        for (unit, label) in [
            (NATIVE_PG_UNIT, "postgresql"),
            (NATIVE_HUB_UNIT, "canterlot-hub"),
        ] {
            if let Err(err) = run_ok(
                self.runner,
                "systemctl start",
                cmd("systemctl", &["start", unit]),
            )
            .await
            {
                problems.push(format!("{label} did not start: {err}"));
                continue;
            }
            if let Err(err) = run_ok(
                self.runner,
                "systemctl is-active",
                cmd("systemctl", &["is-active", unit]),
            )
            .await
            {
                problems.push(format!("{label} is not active after start: {err}"));
            }
        }
        if let Err(err) = web::clear_maintenance(self.layout) {
            problems.push(format!("the maintenance flag was not cleared: {err}"));
        }
        if problems.is_empty() {
            Ok(leftovers)
        } else {
            problems.extend(leftovers);
            rec.details.manual = problems;
            let _ = self.checkpoint(rec);
            Err(CtlError::Ambiguous(rec.clone()))
        }
    }

    async fn to_native(&self, rec: &mut OpRecord, reason: String) -> Result<(), CtlError> {
        let leftovers = self.return_to_native(rec).await?;
        rec.traffic = Traffic::Admitted;
        if let Err(err) = self.retire_cloud_key(rec) {
            rec.details.warnings.push(format!(
                "cloud key cleanup after returning to native: {err}"
            ));
        }
        if let Err(err) = self.retire_notify_token(rec) {
            rec.details.warnings.push(format!(
                "notify token cleanup after returning to native: {err}"
            ));
        }
        if let Err(err) = self.retire_model_benchmarks_key(rec) {
            rec.details.warnings.push(format!(
                "model benchmarks key cleanup after returning to native: {err}"
            ));
        }
        if leftovers.is_empty() {
            return self.finish(rec, OpResult::FailedBeforeChange { reason });
        }
        let mut steps = vec![format!(
            "The adopt failed ({reason}); the native installation is running again, but a copy of the database was left in the compose cluster:"
        )];
        steps.extend(leftovers);
        self.finish(rec, OpResult::NeedsOwner { steps })
    }

    /// Стек compose мог быть поднят этой операцией: с фазы `postgres` или раньше, чем
    /// записан кластер.
    fn compose_touched(&self, rec: &OpRecord) -> bool {
        rec.details.adopt.compose_system_identifier.is_some()
            || rec.history.iter().any(|(_, phase)| {
                matches!(
                    phase.as_str(),
                    "postgres"
                        | "restore"
                        | "identity"
                        | "recreate"
                        | "probe"
                        | "switchback"
                        | "awaiting_admit"
                        | "admit"
                )
            })
    }

    /// Останавливает хаб и Caddy compose и проверяет, что оба не работают: хаб держит
    /// соединения с базой, а Caddy — порт, который вернётся нативному хабу.
    async fn stop_compose_hub(&self) -> Result<(), CtlError> {
        run_ok(
            self.runner,
            "compose stop",
            compose(self.layout, &["stop", "hub", "caddy"]),
        )
        .await?;
        let running = run_ok(
            self.runner,
            "compose ps",
            compose(
                self.layout,
                &[
                    "ps",
                    "--status",
                    "running",
                    "--status",
                    "restarting",
                    "--status",
                    "paused",
                    "--quiet",
                    "hub",
                    "caddy",
                ],
            ),
        )
        .await?;
        if !stdout(&running).is_empty() {
            return Err(CtlError::NotReady(
                "the compose hub is still running after stop".into(),
            ));
        }
        Ok(())
    }

    /// Уборка копии базы: postgres compose поднимается на время уборки, даже если стек
    /// успел остановиться; кластер сверяется с записанным до любого `DROP`.
    async fn cleanup_compose_copy(&self, rec: &OpRecord) -> Vec<String> {
        let a = &rec.details.adopt;
        let Some(expected) = a.compose_system_identifier.clone() else {
            return Vec::new();
        };
        if a.shell_oid.is_none() && a.copy_oid.is_none() && !a.shell_intent {
            return Vec::new();
        }
        let file = self.layout.compose_dir().join("compose.yaml");
        let cannot = |why: String| {
            vec![format!(
                "the compose postgres could not be reached to remove the copy of the database ({why}); start it (docker compose -f {} up -d postgres) and drop `canterlot` and the `canterlot_restore_*` and `canterlot_failed_*` databases that this adopt created",
                file.display()
            )]
        };
        if let Err(err) = run_ok(
            self.runner,
            "compose up postgres",
            compose(self.layout, &["up", "-d", "postgres"]),
        )
        .await
        {
            return cannot(err.to_string());
        }
        if let Err(err) = self.wait_postgres().await {
            return cannot(err.to_string());
        }
        match db::system_identifier(self.runner, self.layout).await {
            Ok(now) if now == expected => {}
            Ok(_) => {
                return vec![
                    "the compose postgres is not the cluster this adopt created; no database was dropped, check it by hand"
                        .into(),
                ];
            }
            Err(err) => return cannot(err.to_string()),
        }
        self.drop_owned_databases(rec).await
    }

    /// Один раз перерисовывает `hub.toml` и compose для записи, оставленной прежней
    /// версией: там ключ Gotify ещё монтировался с нативного пути. Флаг записи ставится
    /// только после записи, проверки владельца и `docker compose config`; сбой посреди
    /// конверсии повторяется целиком, а новая подготовка сюда не попадает.
    async fn migrate_notify_token_layout(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        if rec.details.adopt.notify_token_layout_migrated {
            return Ok(());
        }
        let target = self.target(rec)?;
        let native = self.require_native(rec)?;
        let mut state = InstallState::load(self.layout)?.unwrap_or_else(|| self.state.clone());
        // Без ключа и без старого поля перерисовывать нечего: запись прежней версии
        // просто помечается новой. С ключом или старым полем нужен доверенный каталог.
        if native.notify_token.is_none() && state.notify_token_file.is_none() {
            state.notify_token_file = None;
            state.save(self.layout)?;
            rec.details.adopt.notify_token_layout_migrated = true;
            return self.checkpoint(rec);
        }
        if !self.verify_notify_token_parent()? {
            return Err(CtlError::Other(format!(
                "notify_token_destination_unsafe: parents of {} are missing; run `sudo canterlot adopt abort` and start a new adopt",
                self.layout.notify_token().display()
            )));
        }
        state.notify_token_file = None;
        let hub = self.layout.hub_etc().join("hub.toml");
        fsx::write_atomic_mode(
            &hub,
            native::render_hub_toml(native, &target).as_bytes(),
            0o640,
        )?;
        install::chown(
            self.runner,
            &format!("0:{}", state.hub_gid),
            std::slice::from_ref(&hub),
        )
        .await?;
        let (owner, gid, mode) = self.stat_owner_gid_mode(&hub).await?;
        if owner != "root" || gid != state.hub_gid || mode & 0o777 != 0o640 {
            return Err(CtlError::Other(format!(
                "notify_token_layout_unsafe: {} is {owner}:{gid} {mode:o}, not root:{} 0640; the hub container could not read its config",
                hub.display(),
                state.hub_gid
            )));
        }
        let compose_text = render::render_compose(&state, &target);
        rec.details.compose_digest = Some(install::render_digest(&compose_text));
        fsx::write_atomic_mode(
            &self.layout.compose_dir().join("compose.yaml"),
            compose_text.as_bytes(),
            0o600,
        )?;
        for (label, command) in [
            ("base", compose(self.layout, &["config", "--quiet"])),
            ("fenced", self.compose_fenced(&["config", "--quiet"])),
        ] {
            if let Err(err) = run_ok(self.runner, "docker compose config", command).await {
                return Err(CtlError::Other(format!(
                    "compose_config_invalid: the migrated {label} compose configuration does not validate ({err}); nothing native was stopped"
                )));
            }
        }
        state.save(self.layout)?;
        // Маркер ставится последним: любой сбой выше оставляет старую запись на повторе.
        rec.details.adopt.notify_token_layout_migrated = true;
        self.checkpoint(rec)
    }

    async fn fence(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        // Файл подготовки сверяется до обслуживания и остановки нативного хаба. После
        // прерванного окна его правка — ручная неоднозначность без переписывания и без
        // `to_native`: возврат через него удалил бы или заменил файл оператора.
        // Запись прежней версии переписывает compose целиком только при переносе ключа
        // Gotify: без нативного ключа и без старого поля конверсия лишь ставит флаг и
        // файл не трогает, поэтому такой файл всё равно нужно доказать.
        let conversion_rewrites = !rec.details.adopt.notify_token_layout_migrated
            && (self
                .native
                .as_ref()
                .is_some_and(|native| native.notify_token.is_some())
                || InstallState::load(self.layout)?
                    .is_some_and(|state| state.notify_token_file.is_some()));
        if !conversion_rewrites && render::installer_public_roots(&self.target(rec)?) {
            let evidence = match self.compose_evidence(rec) {
                Ok(evidence) => evidence,
                Err(_) if self.window_started(rec) => return Err(self.compose_ambiguous(rec)),
                Err(err) => {
                    self.fail_before_change(rec, err.to_string())?;
                    return Err(err);
                }
            };
            if evidence != install::ComposeEvidence::Matches {
                if self.window_started(rec) {
                    return Err(self.compose_ambiguous(rec));
                }
                let err = CtlError::Other(format!(
                    "compose_trust_unverified: {} is not the render of the target {}; the switch does not start and nothing native was touched. Check it and move it aside by hand, then retry",
                    self.layout.compose_dir().join("compose.yaml").display(),
                    self.target(rec)?
                ));
                self.fail_before_change(rec, err.to_string())?;
                return Err(err);
            }
        }
        let source = self.source_identity(rec)?;
        // Источник ключа перечитывается прямо перед окном. Изменение или пропажа —
        // прямой отказ до обслуживания и остановки нативного хаба, без возврата через
        // `to_native`: окно ещё не началось.
        let native = self.require_native(rec)?;
        if let Some(expected) = &native.cloud_key {
            let fresh = expected.reload("[runners.cloud].key_file").map_err(|err| {
                CtlError::NativeConfigChanged(format!(
                    "[runners.cloud].key_file {} could not be re-read before the window ({err}); nothing native was touched",
                    expected.path().display()
                ))
            })?;
            if fresh.digest() != expected.digest() {
                return Err(CtlError::NativeConfigChanged(format!(
                    "[runners.cloud].key_file {} changed after prepare; nothing native was touched",
                    expected.path().display()
                )));
            }
            self.stage_cloud_key(rec, &fresh).await?;
            self.persist_cloud_key_storage(rec)?;
        } else {
            self.retire_cloud_key(rec)?;
        }
        // Ключ Gotify перечитывается тем же безопасным способом прямо перед окном:
        // поворот или пропажа — отказ до обслуживания и остановки нативного хаба.
        if let Some(expected) = native.notify_token_snapshot.as_ref() {
            let fresh = self
                .read_native_notify_token(expected.path())
                .await
                .map_err(|err| {
                    CtlError::NativeConfigChanged(format!(
                        "[notify.gotify].token_file {} could not be re-read before the window ({err}); nothing native was touched",
                        expected.path().display()
                    ))
                })?;
            if fresh.digest() != expected.digest() {
                return Err(CtlError::NativeConfigChanged(format!(
                    "[notify.gotify].token_file {} changed after prepare; nothing native was touched",
                    expected.path().display()
                )));
            }
            self.stage_notify_token(rec, &fresh).await?;
            self.persist_notify_token_receipt(rec)?;
        } else {
            self.retire_notify_token(rec)?;
        }
        // Ключ справочных данных перечитывается тем же безопасным способом прямо перед
        // окном: поворот или пропажа — отказ до обслуживания и остановки нативного хаба.
        if let Some(path) = native.model_benchmarks_key.clone() {
            let fresh = self
                .read_native_model_benchmarks_key(&path)
                .await
                .map_err(|err| {
                    CtlError::NativeConfigChanged(format!(
                        "[model_benchmarks].key_file {} could not be re-read before the window ({err}); nothing native was touched",
                        path.display()
                    ))
                })?;
            let expected = native.model_benchmarks_key_snapshot.as_ref();
            if !expected.is_some_and(|expected| fresh.digest() == expected.digest()) {
                return Err(CtlError::NativeConfigChanged(format!(
                    "[model_benchmarks].key_file {} changed after prepare; nothing native was touched",
                    path.display()
                )));
            }
            self.stage_model_benchmarks_key(rec, &fresh).await?;
            self.persist_model_benchmarks_key_receipt(rec)?;
        } else {
            self.retire_model_benchmarks_key(rec)?;
        }
        // Только старая запись с нативным монтированием ключа Gotify перерисовывает
        // файлы; новая подготовка уже написала их и здесь не трогает.
        self.migrate_notify_token_layout(rec).await?;
        self.verify_precommit_state(rec).await?;
        rec.traffic = Traffic::Fenced;
        self.checkpoint(rec)?;
        let result = async {
            web::set_maintenance(self.layout)?;
            // Drop-in и выключение юнита идут до остановки: ни перезагрузка, ни ручной
            // `start` между ними не поднимут хаб.
            self.disable_native_hub(rec).await?;
            self.stop_native_hub().await?;
            self.wait_native_idle().await?;
            // Живой хаб между подготовкой и остановкой создавал блобы `0600` и каталоги
            // шардов `0700` под своей учётной записью: без этого прохода контейнер их
            // не прочтёт и не запишет в них.
            self.share_native_data(&self.state).await?;
            // После остановки база та же: сверка полного тождества источника.
            let got = identity::db_identity_cmd(
                self.runner,
                "native psql identity",
                native_psql(LIVE_DB, identity::IDENTITY_SQL),
            )
            .await?;
            check_identity(&source, &got)
        }
        .await;
        match result {
            Ok(()) => self.advance(rec, "dump"),
            Err(err) => self.to_native(rec, format!("fence failed: {err}")).await,
        }
    }

    /// Снимок нативной базы. Остановленное состояние хаба записывается до дампа и
    /// сверяется после него: хаб, запустившийся посреди дампа, делает снимок
    /// негодным, и он снимается заново. Принятый дамп действует, пока хаб не
    /// запускался.
    async fn dump(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let target = self.target(rec)?;
        for _ in 0..DUMP_ATTEMPTS {
            match self.dump_attempt(rec, &target).await {
                Ok(true) => return self.advance(rec, "postgres"),
                // Хаб работал во время дампа: файл выброшен, окно повторяет остановку.
                Ok(false) => {}
                Err(err) => {
                    if let Some(path) = rec.dump.clone()
                        && !path.is_file()
                    {
                        rec.dump = None;
                    }
                    return self.to_native(rec, format!("dump failed: {err}")).await;
                }
            }
        }
        self.to_native(
            rec,
            format!("canterlot-hub started again during {DUMP_ATTEMPTS} dump attempts in a row"),
        )
        .await
    }

    /// Выбрасывает дамп и всё, что опиралось на него.
    fn discard_dump(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        if let Some(path) = rec.dump.take() {
            let _ = fs::remove_file(crate::db::partial_path(&path));
            let _ = fs::remove_file(&path);
        }
        rec.details.adopt.dump_accepted = false;
        rec.details.adopt.restore_finished = false;
        self.checkpoint(rec)
    }

    /// `true` — дамп принят; `false` — хаб запускался, дамп выброшен.
    async fn dump_attempt(&self, rec: &mut OpRecord, target: &Version) -> Result<bool, CtlError> {
        if rec.details.adopt.dump_accepted {
            if !self.native_state_changed(rec).await? {
                return Ok(true);
            }
            self.discard_dump(rec)?;
        }
        // Запуск после ограждения обесценивает всё, что с ним связано.
        let fresh = !rec.details.adopt.facts_taken || self.native_state_changed(rec).await?;
        if fresh {
            self.discard_dump(rec)?;
        }
        let source = self.source_identity(rec)?;
        // Ограждение и остановка повторяются: сняли drop-in и запустили хаб вручную.
        self.ensure_fence_dropin(rec).await?;
        self.stop_native_hub().await?;
        self.wait_native_idle().await?;
        let got = identity::db_identity_cmd(
            self.runner,
            "native psql identity",
            native_psql(LIVE_DB, identity::IDENTITY_SQL),
        )
        .await?;
        check_identity(&source, &got)?;
        if fresh {
            // Счётчики берутся уже при остановленном хабе: воркеры могли писать в
            // базу до ограждения.
            self.refresh_native_facts(rec).await?;
            rec.details.adopt.facts_taken = true;
            self.checkpoint(rec)?;
        }
        if rec.dump.is_none() {
            let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
            rec.dump = Some(
                self.layout
                    .backups()
                    .join(format!("adopt-native-{target}-{stamp}-{}.dump", rec.id.0)),
            );
            self.checkpoint(rec)?;
        }
        let path = rec.dump.clone().unwrap_or_default();
        let tools = NativeDump {
            runner: self.runner,
        };
        if path.is_file() {
            // Дамп уже дописан в прошлом запуске, хаб с тех пор не запускался: проверка.
            canterlot_dbtools::verify(&tools, &path).await?;
        } else {
            canterlot_dbtools::dump_verified(&tools, &path).await?;
        }
        if self.native_state_changed(rec).await? {
            rec.details.adopt.facts_taken = false;
            self.discard_dump(rec)?;
            return Ok(false);
        }
        rec.details.adopt.dump_accepted = true;
        self.checkpoint(rec)?;
        Ok(true)
    }

    /// Миграции, число таблиц и построчные счётчики нативной базы. Миграции, ушедшие
    /// от прочитанных при подготовке, значат другой хаб: проверка совместимости с
    /// целевым была сделана не для них.
    async fn refresh_native_facts(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let migrations = self.native_migrations().await?;
        if !rec.details.migrations.is_empty() && migrations != rec.details.migrations {
            return Err(CtlError::Other(
                "native_migrations_changed: the native database migrated after prepare; start a new adopt"
                    .into(),
            ));
        }
        rec.details.migrations = migrations;
        rec.details.tables = Some(self.native_table_count().await?);
        rec.details.adopt.table_rows = Some(self.native_table_rows().await?);
        Ok(())
    }

    async fn compose_postgres(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let result = async {
            run_ok(
                self.runner,
                "compose up postgres",
                compose(self.layout, &["up", "-d", "postgres"]),
            )
            .await?;
            self.wait_postgres().await?;
            db::system_identifier(self.runner, self.layout).await
        }
        .await;
        match result {
            Ok(identifier) => {
                rec.details.adopt.compose_system_identifier = Some(identifier);
                self.checkpoint(rec)?;
                self.advance(rec, "restore")
            }
            Err(err) => {
                self.to_native(rec, format!("compose postgres failed: {err}"))
                    .await
            }
        }
    }

    fn restore_marker(&self, rec: &mut OpRecord) -> PathBuf {
        if let Some(marker) = &rec.details.adopt.restore_marker {
            return marker.clone();
        }
        let marker = self
            .layout
            .backups()
            .join(format!("adopt-{}-restore.ok", rec.id.0));
        rec.details.adopt.restore_marker = Some(marker.clone());
        marker
    }

    async fn restore(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        // Нативная база не менялась, поэтому без дампа или записи кластера безопасно
        // вернуться к нативной установке и начать заново.
        let Some(dump) = rec.dump.clone().filter(|dump| dump.is_file()) else {
            return self
                .to_native(
                    rec,
                    "restore failed: the record names no verified dump".into(),
                )
                .await;
        };
        let Some(compose_id) = rec.details.adopt.compose_system_identifier.clone() else {
            return self
                .to_native(
                    rec,
                    "restore failed: the compose cluster identity is not recorded".into(),
                )
                .await;
        };
        let source = self.source_identity(rec)?;
        let restore = crate::db::ScratchDb::restore(&rec.id)?;
        let failed = crate::db::ScratchDb::failed(&rec.id)?;
        rec.details.restore_db = Some(restore.as_str().to_owned());
        rec.details.failed_db = Some(failed.as_str().to_owned());
        let marker = self.restore_marker(rec);
        self.checkpoint(rec)?;
        let result = async {
            // Кластер compose тот же, что записан: иначе удалять в нём базы нельзя.
            let now = db::system_identifier(self.runner, self.layout).await?;
            if now != compose_id {
                return Err(CtlError::Other(
                    "compose_cluster_changed: the compose postgres is not the cluster this operation created"
                        .into(),
                ));
            }
            if marker.is_file() {
                // Обмен имён уже прошёл: восстановление не повторяется.
                return Ok::<(), CtlError>(());
            }
            let names = [LIVE_DB, restore.as_str(), failed.as_str()];
            let oids = db::oids(self.runner, self.layout, &names).await?;
            if oids.contains_key(failed.as_str()) && !oids.contains_key(restore.as_str()) {
                // Сбой после обмена до маркера: живая база должна быть той копией, а
                // служебная — той оболочкой, что создала эта операция.
                let a = &rec.details.adopt;
                let swapped = a.copy_oid.is_some()
                    && oids.get(LIVE_DB).copied() == a.copy_oid
                    && oids.get(failed.as_str()).copied() == a.shell_oid;
                if !swapped {
                    return Err(self.ambiguous_err(
                        rec,
                        "the compose databases after the swap are not the ones this operation created; inspect them by hand",
                    ));
                }
                return fsx::write_atomic_mode(&marker, b"restored\n", 0o644);
            }
            if let Some(&oid) = oids.get(restore.as_str()) {
                if rec.details.adopt.copy_oid.is_some_and(|copy| copy != oid) {
                    return Err(self.ambiguous_err(
                        rec,
                        &format!(
                            "{} is not the database this operation created; inspect it by hand",
                            restore.as_str()
                        ),
                    ));
                }
                if rec.details.adopt.restore_finished {
                    // Запись утверждает, что `pg_restore` дошёл до конца: копия
                    // принимается только при полном совпадении с нативной базой.
                    self.verify_restored(&restore, &source, rec)
                        .await
                        .map_err(|err| {
                            self.ambiguous_err(
                                rec,
                                &format!(
                                    "the recorded restore of {} finished but does not verify: {err}",
                                    restore.as_str()
                                ),
                            )
                        })?;
                    self.swap_in(rec, &restore, &failed, &marker).await?;
                    return Ok(());
                }
                // Остаток прерванного восстановления: любая недолитая таблица делает
                // его непригодным. Имя несёт идентификатор этой операции, поэтому база
                // своя; она удаляется и восстанавливается заново.
                db::drop_if_oid(self.runner, self.layout, restore.as_str(), oid).await?;
                let left = db::oids(self.runner, self.layout, &[restore.as_str()]).await?;
                if left.contains_key(restore.as_str()) {
                    return Err(self.ambiguous_err(
                        rec,
                        &format!("{} could not be dropped; drop it by hand", restore.as_str()),
                    ));
                }
                rec.details.adopt.copy_oid = None;
                self.checkpoint(rec)?;
            }
            self.ensure_shell(rec).await?;
            db::create_scratch(self.runner, self.layout, &restore).await?;
            let created = db::oids(self.runner, self.layout, &[restore.as_str()]).await?;
            let copy = created.get(restore.as_str()).copied().ok_or_else(|| {
                CtlError::BadOutput("the restore database was not created".into())
            })?;
            rec.details.adopt.copy_oid = Some(copy);
            self.checkpoint(rec)?;
            db::restore_into(self.runner, self.layout, &dump, &restore).await?;
            // Точка «восстановление дошло до конца»: без неё остаток служебной базы
            // с недолитыми таблицами нельзя отличить от полной копии.
            rec.details.adopt.restore_finished = true;
            self.checkpoint(rec)?;
            self.verify_restored(&restore, &source, rec).await?;
            self.swap_in(rec, &restore, &failed, &marker).await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => self.advance(rec, "identity"),
            Err(err) => self.to_native(rec, format!("restore failed: {err}")).await,
        }
    }

    /// Пустая оболочка `canterlot` в кластере compose, созданная этой операцией. Чужая
    /// база с тем же именем не принимается: она не меняется и не удаляется.
    async fn ensure_shell(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        // Проверка идёт и при уже существующей оболочке: подмена или удаление staged
        // строки после создания роли не должна пропускать восстановление и обмен.
        let password = self.shell_role_password(rec)?;
        let live = db::oids(self.runner, self.layout, &[LIVE_DB])
            .await?
            .get(LIVE_DB)
            .copied();
        match (live, rec.details.adopt.shell_oid) {
            (Some(live), Some(shell)) if live == shell => {}
            (Some(live), None) if rec.details.adopt.shell_intent => {
                // Сбой между созданием и записью oid: намерение записано до создания,
                // поэтому пустая база с этим именем создана нами.
                rec.details.adopt.shell_oid = Some(live);
                self.checkpoint(rec)?;
            }
            (Some(_), _) => {
                return Err(self.ambiguous_err(
                    rec,
                    "the compose cluster already holds a database `canterlot` that this operation did not create; adopt does not touch it: move or drop it, then start over",
                ));
            }
            (None, _) => {
                rec.details.adopt.shell_intent = true;
                rec.details.adopt.shell_oid = None;
                self.checkpoint(rec)?;
                run_ok(
                    self.runner,
                    "psql create role",
                    psql(self.layout, "postgres", &install::role_sql(&password)?),
                )
                .await?;
                let created = db::oids(self.runner, self.layout, &[LIVE_DB])
                    .await?
                    .get(LIVE_DB)
                    .copied()
                    .ok_or_else(|| {
                        CtlError::BadOutput("the compose database was not created".into())
                    })?;
                rec.details.adopt.shell_oid = Some(created);
                self.checkpoint(rec)?;
            }
        }
        let objects = db::user_objects(self.runner, self.layout, LIVE_DB).await?;
        if objects != 0 {
            return Err(self.ambiguous_err(
                rec,
                &format!(
                    "the compose database already holds {objects} object(s); refusing to swap it out; stop the stack and inspect it"
                ),
            ));
        }
        Ok(())
    }

    /// Обмен имён. Сразу перед ним проверяется, что живая база — всё ещё пустая
    /// оболочка этой операции, а служебная — её копия.
    async fn swap_in(
        &self,
        rec: &mut OpRecord,
        restore: &crate::db::ScratchDb,
        failed: &crate::db::ScratchDb,
        marker: &Path,
    ) -> Result<(), CtlError> {
        let oids = db::oids(self.runner, self.layout, &[LIVE_DB, restore.as_str()]).await?;
        let a = &rec.details.adopt;
        let shell_ok = a.shell_oid.is_some() && oids.get(LIVE_DB).copied() == a.shell_oid;
        let copy_ok = a.copy_oid.is_some() && oids.get(restore.as_str()).copied() == a.copy_oid;
        if !shell_ok || !copy_ok {
            return Err(self.ambiguous_err(
                rec,
                "the compose databases changed since this operation created them; refusing to swap",
            ));
        }
        let objects = db::user_objects(self.runner, self.layout, LIVE_DB).await?;
        if objects != 0 {
            return Err(self.ambiguous_err(
                rec,
                &format!(
                    "the compose database `canterlot` holds {objects} object(s) now; refusing to swap it out"
                ),
            ));
        }
        db::swap(self.runner, self.layout, restore, failed).await?;
        fsx::write_atomic_mode(marker, b"restored\n", 0o644)?;
        // Пустая оболочка прежней базы больше не нужна: её oid записан.
        if let Some(shell) = rec.details.adopt.shell_oid
            && let Err(err) =
                db::drop_if_oid(self.runner, self.layout, failed.as_str(), shell).await
        {
            rec.details.warnings.push(format!(
                "the empty database {} was left in the compose cluster ({err}); drop it by hand",
                failed.as_str()
            ));
        }
        Ok(())
    }

    /// Удаляет в кластере compose только базы, чьё происхождение от этой операции
    /// доказано её записанными oid. Всё остальное остаётся на месте; возвращаются ручные
    /// шаги для того, что должно было исчезнуть, но осталось.
    async fn drop_owned_databases(&self, rec: &OpRecord) -> Vec<String> {
        let (Ok(restore), Ok(failed)) = (
            crate::db::ScratchDb::restore(&rec.id),
            crate::db::ScratchDb::failed(&rec.id),
        ) else {
            return Vec::new();
        };
        let a = &rec.details.adopt;
        let file = self.layout.compose_dir().join("compose.yaml");
        let hand = |name: &str| {
            format!(
                "drop the database `{name}` of the compose cluster by hand: docker compose -f {} exec postgres psql -U postgres -c 'drop database \"{name}\"'",
                file.display()
            )
        };
        let names = [LIVE_DB, restore.as_str(), failed.as_str()];
        let found = match db::oids(self.runner, self.layout, &names).await {
            Ok(found) => found,
            Err(err) => {
                return vec![format!(
                    "the databases of the compose cluster could not be listed ({err}); check for `canterlot`, {} and {} and drop what this adopt created",
                    restore.as_str(),
                    failed.as_str()
                )];
            }
        };
        let mut left = Vec::new();
        for (name, oid) in found {
            let owned = if name == LIVE_DB {
                // Копия нативной базы после обмена, либо оболочка, в которую никто не писал.
                Some(oid) == a.copy_oid
                    || (Some(oid) == a.shell_oid
                        && db::user_objects(self.runner, self.layout, LIVE_DB)
                            .await
                            .is_ok_and(|objects| objects == 0))
            } else if name == restore.as_str() {
                // Имя несёт идентификатор операции; записанный oid, если он есть, совпадает.
                a.copy_oid.is_none_or(|copy| copy == oid)
            } else {
                a.shell_oid == Some(oid)
            };
            if !owned {
                // Чужая или тронутая база: не удаляется. Тронутая оболочка названа,
                // чужую молча оставляем.
                if Some(oid) == a.shell_oid {
                    left.push(format!(
                        "the compose database `{name}` was created by this adopt but is not empty now; it was kept: {}",
                        hand(&name)
                    ));
                }
                continue;
            }
            if let Err(err) = db::drop_if_oid(self.runner, self.layout, &name, oid).await {
                left.push(format!("`{name}` was not dropped ({err}); {}", hand(&name)));
                continue;
            }
            match db::oids(self.runner, self.layout, &[name.as_str()]).await {
                Ok(after) if !after.contains_key(&name) => {}
                _ => left.push(format!("`{name}` is still there; {}", hand(&name))),
            }
        }
        left
    }

    /// Полнота восстановленной копии: тождество установки, строки миграций и построчные
    /// счётчики таблиц те же, что у нативной базы до переноса.
    async fn verify_restored(
        &self,
        restore: &crate::db::ScratchDb,
        source: &DbIdentity,
        rec: &OpRecord,
    ) -> Result<(), CtlError> {
        let got =
            crate::identity::db_identity_of(self.runner, self.layout, restore.as_str()).await?;
        identity::check_installation(source, &got)?;
        let migrations = db::applied_migrations(self.runner, self.layout, restore.as_str()).await?;
        if !rec.details.migrations.is_empty() && migrations != rec.details.migrations {
            return Err(CtlError::BadOutput(
                "restored _sqlx_migrations differ from the native database".into(),
            ));
        }
        if let Some(rows) = &rec.details.adopt.table_rows {
            let got = db::table_rows(self.runner, self.layout, restore.as_str()).await?;
            if &got != rows {
                let first = rows
                    .iter()
                    .zip(&got)
                    .find(|(want, have)| want != have)
                    .map(|(want, have)| format!("{want} in the native database, {have} restored"))
                    .or_else(|| {
                        (rows.len() != got.len()).then(|| {
                            format!("{} tables native, {} restored", rows.len(), got.len())
                        })
                    })
                    .unwrap_or_default();
                return Err(CtlError::BadOutput(format!(
                    "restored copy is incomplete: {first}"
                )));
            }
        }
        if let Some(tables) = rec.details.tables {
            let got = db::table_count(self.runner, self.layout, restore.as_str()).await?;
            if got != tables {
                return Err(CtlError::BadOutput(format!(
                    "restored copy has {got} tables, {tables} in the native database"
                )));
            }
        }
        Ok(())
    }

    async fn verify_identity(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let source = self.source_identity(rec)?;
        let result = async {
            let got = db_identity(self.runner, self.layout).await?;
            identity::check_installation(&source, &got)?;
            let manifest = self.layout.manifest_dir().join("installation.toml");
            let ids = identity::manifest_ids(&manifest)?;
            if ids.installation_id != got.installation_id
                || ids.restore_generation != got.restore_generation
            {
                return Err(CtlError::IdentityMismatch(
                    "the manifest and the moved database disagree on installation_id or restore_generation"
                        .into(),
                ));
            }
            Ok(got)
        }
        .await;
        match result {
            Ok(got) => {
                rec.details.adopt.moved_identity = Some(got);
                self.checkpoint(rec)?;
                self.advance(rec, "recreate")
            }
            Err(err) => {
                self.to_native(rec, format!("identity check failed: {err}"))
                    .await
            }
        }
    }

    async fn recreate(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let Some(moved) = rec.details.adopt.moved_identity.clone() else {
            return self
                .to_native(
                    rec,
                    "recreate failed: the moved database identity is not recorded".into(),
                )
                .await;
        };
        let result = async {
            run_ok(
                self.runner,
                "compose recreate postgres",
                compose(
                    self.layout,
                    &[
                        "up",
                        "-d",
                        "--force-recreate",
                        "--renew-anon-volumes",
                        "--no-deps",
                        "postgres",
                    ],
                ),
            )
            .await?;
            self.wait_postgres().await?;
            let got = db_identity(self.runner, self.layout).await?;
            // Полное тождество: данные пережили пересоздание контейнера, значит каталог
            // данных действительно смонтирован.
            check_identity(&moved, &got)?;
            Ok::<(), CtlError>(())
        }
        .await;
        match result {
            Ok(()) => self.advance(rec, "probe"),
            Err(err) => {
                self.to_native(rec, format!("postgres data mount check failed: {err}"))
                    .await
            }
        }
    }

    async fn probe(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let target = self.target(rec)?;
        let result = async {
            run_ok(
                self.runner,
                "compose up fenced hub",
                self.compose_fenced(&["up", "-d", "--force-recreate", "--no-deps", "hub", "caddy"]),
            )
            .await?;
            crate::hub_update::probe(self.runner, self.layout, self.host, &target).await
        }
        .await;
        match result {
            Ok(()) => self.advance(rec, "switchback"),
            Err(err) => {
                self.to_native(rec, format!("fenced hub {target} failed: {err}"))
                    .await
            }
        }
    }

    async fn switchback(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let source = self.source_identity(rec)?;
        let result = async {
            // Юнит хаба выключен ограждением и был включён до него: abort включит его
            // обратно и поднимет оба юнита. База остаётся включённой с самого начала.
            run_ok(
                self.runner,
                "systemctl is-enabled",
                cmd("systemctl", &["is-enabled", NATIVE_PG_UNIT]),
            )
            .await?;
            if rec.details.adopt.hub_was_enabled != Some(true) {
                return Err(CtlError::Other(
                    "native_unit_not_enabled: canterlot-hub was not enabled before the fence, abort would not bring it back"
                        .into(),
                ));
            }
            if self.native_hub_active().await? {
                return Err(CtlError::Other(
                    "native_hub_restarted: canterlot-hub is running during the window".into(),
                ));
            }
            // Нативная база не тронута с фаз fence.
            let got = identity::db_identity_cmd(
                self.runner,
                "native psql identity",
                native_psql(LIVE_DB, identity::IDENTITY_SQL),
            )
            .await?;
            check_identity(&source, &got)?;
            // Хаб после abort запустится от своей учётной записи: её доступ к
            // конфигурации и данным проверяется здесь, до точки решения.
            let native = self.require_native(rec)?;
            let user = self.native_unit_user().await?;
            let mut readable = vec![
                native.config.clone(),
                native.manifest.clone(),
                native.attachments.clone(),
            ];
            if let Some(token) = &native.notify_token {
                readable.push(token.clone());
            }
            if let Some(key) = &native.cloud_key {
                readable.push(key.path().to_path_buf());
            }
            if let Some(path) = &native.model_benchmarks_key {
                readable.push(path.clone());
            }
            for path in readable {
                run_ok(
                    self.runner,
                    "runuser test -r",
                    cmd(
                        "runuser",
                        &["-u", &user, "--", "test", "-r", &path.display().to_string()],
                    ),
                )
                .await?;
            }
            Ok::<(), CtlError>(())
        }
        .await;
        match result {
            Ok(()) => {
                rec.traffic = Traffic::Fenced;
                self.advance(rec, "awaiting_admit")
            }
            Err(err) => {
                self.to_native(rec, format!("switch-back check failed: {err}"))
                    .await
            }
        }
    }

    // ---- prepare --------------------------------------------------------------------

    async fn prepare(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        if rec.phase != "prepare" {
            self.advance(rec, "prepare")?;
        }
        match self.prepare_inner(rec).await {
            Ok(()) => self.advance(rec, "fence"),
            Err(err) => {
                self.fail_before_change(rec, err.to_string())?;
                Err(err)
            }
        }
    }

    /// Отказ до окна: убирает только собственные подготовленные копии секретов и
    /// закрывает запись, не возвращаясь через `to_native`.
    fn fail_before_change(&self, rec: &mut OpRecord, reason: String) -> Result<(), CtlError> {
        if let Err(cleanup) = self.retire_cloud_key(rec) {
            rec.details.warnings.push(format!(
                "cloud key cleanup after a failed prepare: {cleanup}"
            ));
        }
        if let Err(cleanup) = self.retire_notify_token(rec) {
            rec.details.warnings.push(format!(
                "notify token cleanup after a failed prepare: {cleanup}"
            ));
        }
        if let Err(cleanup) = self.retire_model_benchmarks_key(rec) {
            rec.details.warnings.push(format!(
                "model benchmarks key cleanup after a failed prepare: {cleanup}"
            ));
        }
        self.finish(rec, OpResult::FailedBeforeChange { reason })
    }

    async fn prepare_inner(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        self.check_explicit_release_args(rec)?;
        // Прежний compose установщика — единственное доказательство его доверия,
        // доступное ctl. Чужой файл не переписывается: проверка идёт до первой записи.
        if render::installer_public_roots(&self.target(rec)?)
            && self.compose_evidence(rec)? == install::ComposeEvidence::Altered
        {
            return Err(CtlError::Other(format!(
                "compose_trust_unverified: {} is not the render of the target {}; it is left untouched and nothing native was changed. Check it and move it aside by hand, then retry",
                self.layout.compose_dir().join("compose.yaml").display(),
                self.target(rec)?
            )));
        }
        let native = self.require_native(rec)?;
        // 1. Отпечаток нативных настроек фиксируется до первой записи.
        let fingerprint = native.fingerprint();
        match &rec.details.adopt.fingerprint {
            None => {
                rec.details.adopt.fingerprint = Some(fingerprint);
                self.checkpoint(rec)?;
            }
            Some(recorded) if recorded != &fingerprint => {
                return Err(CtlError::NativeConfigChanged(format!(
                    "{} changed since operation {} began",
                    native.config.display(),
                    rec.id
                )));
            }
            Some(_) => {}
        }

        // 2. Тождество источника и (для локального URL без пароля) его сверка с
        // кластером дампа — до первой записи установщика и до смены группы нативных
        // файлов: отказ здесь действительно ничего нативного не меняет.
        rec.details.adopt.passwordless_source = native.db.source_password().is_none();
        self.checkpoint(rec)?;
        if rec.details.adopt.source_identity.is_none() {
            let ids = identity::manifest_ids(&native.manifest)?;
            let got = identity::db_identity_cmd(
                self.runner,
                "native psql identity",
                native_psql(LIVE_DB, identity::IDENTITY_SQL),
            )
            .await?;
            if got.installation_id != ids.installation_id
                || got.restore_generation != ids.restore_generation
            {
                return Err(CtlError::IdentityMismatch(
                    "the native manifest and database disagree on installation_id or restore_generation; see docs/deploy/pilot.md §8.2".into(),
                ));
            }
            rec.details.adopt.source_identity = Some(got);
            self.checkpoint(rec)?;
        }
        if native.db.source_password().is_none() {
            let source = self.source_identity(rec)?;
            self.check_source_location(&source).await?;
        }

        // Ключ справочных данных не должен попадать в уже смонтированный каталог или
        // совпадать с другим секретом: проверка идёт до первой записи установщика.
        native::refuse_model_benchmarks_overlap(self.layout, native)?;
        native::refuse_hub_init_alias(self.layout, native)?;

        // Ключ уведомлений не лежит в областях, которые перенос меняет рекурсивно или
        // перезаписывает: иначе смена группы вложений или каталога данных задела бы его.
        if let Some(path) = &native.notify_token {
            native::refuse_installer_alias(
                self.layout,
                path,
                &native.attachments,
                &native.geoip,
                "[notify.gotify].token_file",
                &path.display().to_string(),
            )?;
        }
        // Доверенные родители и чужой файл на месте копии называются до первой записи.
        // Без ключа и без остатка прежней копии проверять нечего: обычное отсутствие
        // Gotify не требует доверенного каталога и работает на service-owned pilot.
        let notify_residue = native.notify_token.is_some()
            || path_exists_no_follow(&self.layout.notify_token())
            || self.notify_token_receipt(rec).is_some()
            || rec
                .details
                .adopt
                .pending_hub_copies
                .contains_key("notify_token_destination");
        if notify_residue {
            self.check_notify_token_destination(rec).await?;
        }
        // Тот же порядок для ключа справочных данных: чужой файл на месте копии и
        // недоверенные родители называются до первой записи установщика.
        let benchmarks_residue = native.model_benchmarks_key.is_some()
            || path_exists_no_follow(&self.layout.model_benchmarks_key())
            || self.model_benchmarks_key_receipt(rec).is_some()
            || rec
                .details
                .adopt
                .pending_hub_copies
                .contains_key("model_benchmarks_key_destination");
        if benchmarks_residue {
            self.check_model_benchmarks_key_destination(rec).await?;
        }
        // Нативный хаб читает ключ под своей учётной записью. Root-доступа мало: после
        // abort юнит должен подняться с тем же доступом, поэтому проверка идёт до записи.
        if let Some(key) = &native.cloud_key {
            let user = self.native_unit_user().await?;
            run_ok(
                self.runner,
                "runuser test -r cloud key",
                cmd(
                    "runuser",
                    &[
                        "-u",
                        &user,
                        "--",
                        "test",
                        "-r",
                        &key.path().display().to_string(),
                    ],
                ),
            )
            .await?;
            // Родители и существующий каталог проверяются до первой записи установщика:
            // чужой /etc/canterlot или негодный каталог не должны привести к частичной
            // подготовке. Создание каталога делает stage уже после этой проверки.
            crate::cloud_key::verify_storage(self.layout)?;
        }
        // Каталог копии ключа справочных данных проверяется до первой записи; создаёт
        // его stage. Чужой или негодный каталог не перелечивается.
        if native.model_benchmarks_key.is_some() {
            crate::cloud_key::verify_storage_at(
                self.layout,
                &self.layout.model_benchmarks_key_dir(),
                "model_benchmarks_key_dir",
            )?;
        }

        // 3. Каталоги установщика; созданное запоминается для --purge, принятое — нет.
        // Всё, что выводится из нативной установки (монтирования, GeoIP, вложения,
        // ключ уведомлений, адреса, сокет диктовки), берётся с хоста заново: прежняя
        // попытка могла видеть другую установку, а `hub.toml` рендерится с нынешней.
        let mut state = refreshed_state(self.layout, &self.state, native);
        state.adopted_paths = adopted_paths(self.layout, native);
        for (dir, mode) in [
            (self.layout.root.join("etc/canterlot"), 0o755),
            (self.layout.compose_dir(), 0o700),
            (self.layout.caddy_dir(), 0o755),
            (self.layout.hub_etc(), 0o750),
            (self.layout.hub_etc().join("tls"), 0o750),
            (self.layout.ca_dir(), 0o700),
            (self.layout.manifest_dir(), 0o750),
            (self.layout.pg_data(), 0o700),
            (self.layout.hub_data(), 0o750),
            (self.layout.hub_data().join("attachments"), 0o750),
            (self.layout.hub_data().join("geoip"), 0o750),
            (self.layout.caddy_data(), 0o700),
            (self.layout.backups(), 0o700),
            (self.layout.root.join("opt/canterlot/hub/releases"), 0o755),
            (self.layout.web_parent().join("releases"), 0o755),
        ] {
            let created = fsx::ensure_dir(&self.layout.root, &dir, mode)?;
            install::remember(self.layout, &mut state, rec, created)?;
        }
        // Без ключа в нативной конфигурации прежняя копия не должна остаться: удаляется
        // только файл, записанный этой установкой, иначе остаётся с ручным шагом.
        if native.cloud_key.is_none() {
            self.retire_cloud_key(rec)?;
        }

        // 4. Секреты и TLS переносятся без изменений; меняется только адрес базы.
        let hub = self.layout.hub_etc();
        // Пароль суперпользователя compose postgres: compose монтирует файл как
        // `POSTGRES_PASSWORD_FILE`, без него контейнер не стартует.
        fsx::write_new(
            &self.layout.compose_dir().join("postgres.secret"),
            fsx::random_hex()?.as_bytes(),
            0o600,
        )?;
        copy_identical(&native.proxy_secret, &hub.join("proxy.secret"), 0o640)?;
        // Ключ облачных раннеров копируется байт-в-байт из одного проверенного снимка в
        // личный каталог установщика: только владелец-хаб, нативный файл не меняется.
        if let Some(key) = &native.cloud_key {
            self.stage_cloud_key(rec, key).await?;
            state.cloud_key_receipt = rec.details.adopt.cloud_key_receipt.clone();
            state.cloud_key_dir_created = rec.details.adopt.cloud_key_dir_created;
        }
        // Копия ключа Gotify: байты проверенного снимка, только чтение группе хаба.
        // Нативный файл, его права и владелец не меняются.
        if let Some(token) = native.notify_token_snapshot.as_ref() {
            self.stage_notify_token(rec, token).await?;
            state.notify_token_receipt = rec.details.adopt.notify_token_receipt.clone();
        } else {
            if path_exists_no_follow(&self.layout.notify_token())
                || self.notify_token_receipt(rec).is_some()
            {
                self.retire_notify_token(rec)?;
            }
            if path_exists_no_follow(&self.layout.notify_token()) {
                return Err(CtlError::Other(format!(
                    "notify_token_destination_unsafe: {} already exists but this installation has no record of creating it; move it aside by hand after checking it",
                    self.layout.notify_token().display()
                )));
            }
            state.notify_token_receipt = None;
        }
        // Копия ключа справочных данных: байты проверенного снимка, только владельцу-
        // хабу (`0400`) в отдельном каталоге. Без таблицы или без `key_file` функция
        // выключается, а прежняя копия удаляется только по подтверждению создания.
        match (
            &native.model_benchmarks_key,
            &native.model_benchmarks_key_snapshot,
        ) {
            (Some(_), Some(key)) => {
                self.stage_model_benchmarks_key(rec, key).await?;
                state.model_benchmarks_key_receipt =
                    rec.details.adopt.model_benchmarks_key_receipt.clone();
                state.model_benchmarks_key_dir_created =
                    rec.details.adopt.model_benchmarks_key_dir_created;
            }
            (Some(path), None) => {
                return Err(CtlError::Other(format!(
                    "[model_benchmarks].key_file {} has no verified snapshot; nothing native was touched",
                    path.display()
                )));
            }
            (None, _) => {
                if path_exists_no_follow(&self.layout.model_benchmarks_key())
                    || self.model_benchmarks_key_receipt(rec).is_some()
                    || rec
                        .details
                        .adopt
                        .pending_hub_copies
                        .contains_key("model_benchmarks_key_destination")
                {
                    self.retire_model_benchmarks_key(rec)?;
                }
                if path_exists_no_follow(&self.layout.model_benchmarks_key()) {
                    return Err(CtlError::Other(format!(
                        "model_benchmarks_key_destination_unsafe: {} already exists but this installation has no record of creating it; move it aside by hand after checking it",
                        self.layout.model_benchmarks_key().display()
                    )));
                }
                state.model_benchmarks_key_receipt = None;
            }
        }
        // Строка подключения роли. Источник с паролем, как и раньше, задаёт её сам;
        // источник без пароля получает сгенерированный пароль и подтверждение создания,
        // записанное в состоянии установки до появления файла.
        let credential_path = hub.join("db.url");
        if let Some(source_password) = native.db.source_password() {
            fsx::write_atomic_mode(
                &credential_path,
                native.db.compose_url(source_password)?.as_bytes(),
                0o640,
            )?;
            if state.db_role_credential.take().is_some() {
                state.save(self.layout)?;
            }
        } else {
            self.stage_role_credential(&mut state, &credential_path)?;
        }
        copy_identical(&native.tls.cert, &hub.join("tls/hub.crt"), 0o640)?;
        copy_identical(&native.tls.key, &hub.join("tls/hub.key"), 0o640)?;
        if let Some(ca) = &native.tls.ca_cert {
            copy_identical(ca, &hub.join("tls/ca.crt"), 0o640)?;
            copy_identical(ca, &self.layout.ca_dir().join("ca.crt"), 0o644)?;
        } else {
            rec.details.warnings.push(
                "the native CA certificate is not on this host; join codes will be unavailable until it is added".into(),
            );
        }
        if let Some(key) = &native.tls.ca_key {
            copy_identical(key, &self.layout.ca_dir().join("ca.key"), 0o600)?;
        } else {
            rec.details.warnings.push(
                "the native CA key is not on this host; `canterlot tls add-name` will not reissue the hub certificate".into(),
            );
        }
        // Манифест переносится байт-в-байт: installation_id и restore_generation те же.
        let manifest = self.layout.manifest_dir().join("installation.toml");
        if native.manifest != manifest {
            copy_identical(&native.manifest, &manifest, 0o640)?;
        }
        state.manifest_dir = Some(self.layout.manifest_dir());
        let target = self.target(rec)?;
        fsx::write_atomic_mode(
            &hub.join("hub.toml"),
            native::render_hub_toml(native, &target).as_bytes(),
            0o640,
        )?;
        if native.model_benchmarks_key.is_some() {
            self.stage_hub_init_toml(native, &target, &hub).await?;
        }
        state.save(self.layout)?;

        // 5. Выпуск: бинари хаба, дерево PWA и CSP.
        let assets = release::asset_names(&target);
        let names = [
            assets.hub.as_str(),
            assets.web.as_str(),
            assets.csp.as_str(),
            assets.sums.as_str(),
        ];
        let (staged, downloaded) = match &self.args.from_dir {
            Some(dir) => (release::from_dir(dir, &names)?, false),
            None => {
                fsx::ensure_dir(&self.layout.root, &self.layout.staging(), 0o700)?;
                (
                    release::fetch(self.src, &target, &names, &self.layout.staging()).await?,
                    true,
                )
            }
        };
        let plan = match self.preflight_release(rec, &staged, &target, false) {
            Ok(plan) => plan,
            Err(err) => {
                if downloaded {
                    let _ = fs::remove_dir_all(&staged.dir);
                }
                return Err(err);
            }
        };
        let staged_result = self.stage(rec, &state, &target, &plan);
        if downloaded {
            let _ = fs::remove_dir_all(&staged.dir);
        }
        let evidence = staged_result?;
        rec.details.adopt.release_evidence = Some(evidence);
        rec.details.adopt.previous_web = plan.previous_web_root;
        // `hub.toml` и compose уже написаны на копию ключа Gotify. Флаг ставится только
        // после успешной записи: `fence` у старой записи один раз перерисует файлы.
        rec.details.adopt.notify_token_layout_migrated = true;
        self.checkpoint(rec)?;

        // 6. Собственная утилита на стабильном пути: по ней пойдёт `canterlot update`.
        let link = install::install_self(self.layout, self.host)?;
        if let Some(link) = &link {
            let ctl_version = Version::parse(env!("CARGO_PKG_VERSION"))?;
            install::remember(
                self.layout,
                &mut state,
                rec,
                vec![self.layout.ctl_release(&ctl_version), link.clone()],
            )?;
        }
        state.save(self.layout)?;
        self.chown_files(&state).await?;
        self.verify_staged_hub_access(&state).await?;
        if native.db.source_password().is_none() {
            self.confirm_role_credential(&mut state, &credential_path)?;
            self.verify_staged_credential(rec)?;
        }

        // 7. Тождество нативной базы уже прочитано до первой записи; здесь только
        // счётчики и версия, которые продолжают жить в записи операции.
        if rec.details.migrations.is_empty() {
            rec.details.migrations = self.native_migrations().await?;
            rec.details.tables = Some(self.native_table_count().await?);
            self.checkpoint(rec)?;
        }
        rec.details.adopt.native_version = self.native_version().await.map(|v| v.to_string());
        rec.details.adopt.previous_web = self.args.previous_web.clone();
        self.checkpoint(rec)?;

        // 8. Кластер нативной установки должен держать только базу хаба: после admit
        // служба postgresql выключается, и чужие базы остались бы без обслуживания.
        let extra = self.native_other_databases().await?;
        if !extra.is_empty() {
            return Err(CtlError::NativeConfigUnsupported(format!(
                "the native cluster holds other databases ({}); adopt stops the native postgresql, so move them first",
                extra.join(", ")
            )));
        }

        // 9. Целевой хаб обязан уметь применить миграции нативной базы: проверка та же,
        // что у обновления, и до окна — иначе окно начнётся впустую.
        let manifest =
            crate::hub_update::migrations_manifest(self.runner, self.layout, &state, &target)
                .await?;
        db::compare_migrations(&manifest, &rec.details.migrations)
            .map_err(CtlError::MigrationsIncompatible)?;

        // 10. Предпроверки: Docker, место, юниты, мягкий сокет диктовки.
        self.preflight(rec, &state).await?;
        Ok(())
    }

    fn stage(
        &self,
        rec: &mut OpRecord,
        state: &InstallState,
        target: &Version,
        plan: &ReleasePlan,
    ) -> Result<ReleaseEvidence, CtlError> {
        let hub_root = self.layout.hub_release(target);
        fsx::ensure_dir(&self.layout.root, &hub_root, 0o755)?;
        let hub_bin = hub_root.join("bin");
        if !plan.hub_ready {
            Self::remove_empty_target(&hub_bin)?;
            extract_new_noclobber(&plan.selected.hub_archive, &hub_bin)?;
        }
        let hub_actual = release::scan_tree(&hub_bin)?;
        for (path, label) in [(&hub_root, "hub release root"), (&hub_bin, "hub bin")] {
            if !safe_dir_mode(fs::metadata(path)?.permissions().mode()) {
                return Err(self.payload_drift_error(
                    rec,
                    &format!("{label} {} has the wrong mode", path.display()),
                ));
            }
        }
        if let Some(diff) = release::manifest_difference(&plan.selected.hub, &hub_actual) {
            return Err(self.payload_drift_error(
                rec,
                &format!("hub payload does not match the selected archive: {diff}"),
            ));
        }

        let csp_path = hub_root.join("csp.txt");
        if !plan.csp_exists
            && !fsx::write_new_atomic_mode(&csp_path, plan.selected.rendered_csp.as_bytes(), 0o644)?
        {
            let bytes = read_regular_no_follow(&csp_path)?;
            if bytes != plan.selected.rendered_csp.as_bytes() {
                return Err(self.payload_drift_error(
                    rec,
                    &format!(
                        "CSP {} appeared after the preflight with different bytes; it is never replaced",
                        csp_path.display()
                    ),
                ));
            }
        }
        let csp = release::inspect_file(&csp_path)?;
        if csp.mode != 0o644
            || csp.sha256.as_deref()
                != Some(&release::sha256_bytes(
                    plan.selected.rendered_csp.as_bytes(),
                ))
        {
            return Err(self.payload_drift_error(
                rec,
                &format!(
                    "CSP {} does not match the rendered selected release",
                    csp_path.display()
                ),
            ));
        }

        let web_dir = self.layout.web_release(target);
        if !plan.web_ready {
            Self::remove_empty_target(&web_dir)?;
            extract_new_noclobber(&plan.selected.web_archive, &web_dir)?;
        }
        if !safe_dir_mode(fs::metadata(&web_dir)?.permissions().mode()) {
            return Err(self.payload_drift_error(
                rec,
                &format!("web release root {} has the wrong mode", web_dir.display()),
            ));
        }
        let web_before_merge = release::scan_tree(&web_dir)?;
        if let Some(diff) =
            web_payload_difference(&plan.selected.web, &web_before_merge, &plan.provenance)
        {
            return Err(self.payload_drift_error(
                rec,
                &format!("web payload does not match the selected archive: {diff}"),
            ));
        }
        web::merge_chunks(&web_dir, &plan.previous_web)?;
        let web_actual = release::scan_tree(&web_dir)?;
        if let Some(diff) =
            web_payload_difference(&plan.selected.web, &web_actual, &plan.provenance)
        {
            return Err(self.payload_drift_error(
                rec,
                &format!("web payload does not match the selected archive: {diff}"),
            ));
        }

        fsx::replace_symlink(
            &Path::new("releases").join(target.as_str()),
            &self.layout.hub_current(),
        )?;
        fsx::write_atomic_mode(
            &self.layout.caddy_dir().join("Caddyfile"),
            render::render_caddyfile(state, &plan.selected.rendered_csp).as_bytes(),
            0o644,
        )?;
        let compose = render::render_compose(state, target);
        rec.details.compose_digest = Some(install::render_digest(&compose));
        fsx::write_atomic_mode(
            &self.layout.compose_dir().join("compose.yaml"),
            compose.as_bytes(),
            0o600,
        )?;
        fsx::write_atomic_mode(
            &self.layout.compose_dir().join("compose.fenced.yaml"),
            render::render_compose_fenced().as_bytes(),
            0o600,
        )?;
        self.checkpoint(rec)?;
        fsx::replace_symlink(
            &Path::new("releases").join(target.as_str()),
            &self.layout.web_parent().join("build"),
        )?;
        Ok(ReleaseEvidence {
            version: target.to_string(),
            hub_archive_sha256: plan.selected.hub_sha256.clone(),
            web_archive_sha256: plan.selected.web_sha256.clone(),
            csp_source_sha256: plan.selected.csp_source_sha256.clone(),
            csp,
            hub: hub_actual,
            web: web_actual,
        })
    }

    fn remove_empty_target(path: &Path) -> Result<(), CtlError> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                if fs::read_dir(path)?.next().is_some() {
                    return Err(CtlError::ReleasePayloadConflict(format!(
                        "release target {} changed after the preflight and is not empty",
                        path.display()
                    )));
                }
                fs::remove_dir(path)?;
                Ok(())
            }
            Ok(_) => Err(CtlError::ReleasePayloadConflict(format!(
                "release target {} changed after the preflight",
                path.display()
            ))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    async fn preflight(&self, rec: &mut OpRecord, state: &InstallState) -> Result<(), CtlError> {
        let docker = self
            .runner
            .run(cmd("docker", &["compose", "version"]))
            .await;
        if !matches!(docker, Ok(ref out) if out.status == 0) {
            return Err(CtlError::DockerMissing);
        }
        // Оба файла compose разбираются до первой остановки нативного: иначе ошибка в
        // монтировании всплыла бы уже при подъёме базы, когда нативный хаб остановлен.
        for (label, command) in [
            ("base", compose(self.layout, &["config", "--quiet"])),
            ("fenced", self.compose_fenced(&["config", "--quiet"])),
        ] {
            if let Err(err) = run_ok(self.runner, "docker compose config", command).await {
                return Err(CtlError::Other(format!(
                    "compose_config_invalid: the {label} compose configuration does not validate ({err}); inspect {}",
                    self.layout.compose_dir().display()
                )));
            }
        }
        // Образы подтягиваются здесь: в окне при остановленном нативном хабе сеть и
        // реестр не должны решать, начнётся ли дамп. Образ хаба тянет проверка миграций.
        run_ok(
            self.runner,
            "docker compose pull",
            compose(self.layout, &["pull", "postgres", "caddy"]),
        )
        .await
        .map_err(|err| {
            CtlError::Other(format!(
                "image_pull_failed: could not pull the postgres and caddy images ({err}); check the network and the registry, nothing native was touched"
            ))
        })?;
        self.check_compose_cluster().await?;
        // Место: дамп и вторая копия базы при восстановлении.
        let size = self.native_database_size().await?;
        let need = 2 * size + GIB;
        fsx::ensure_dir(&self.layout.root, &self.layout.backups(), 0o700)?;
        for path in [self.layout.backups(), self.layout.pg_data()] {
            match db::free_bytes(self.runner, &path).await? {
                Some(free) if free >= need => {}
                Some(free) => {
                    return Err(CtlError::InsufficientSpace(format!(
                        "{}: {free} bytes free, {need} needed (2 x database + 1 GiB)",
                        path.display()
                    )));
                }
                None => {
                    return Err(CtlError::InsufficientSpace(format!(
                        "could not read free space of {}",
                        path.display()
                    )));
                }
            }
        }
        // Нативные юниты обязаны быть включены: иначе возврат после abort не поднимется.
        for unit in [NATIVE_PG_UNIT, NATIVE_HUB_UNIT] {
            let out = run_ok(
                self.runner,
                "systemctl is-enabled",
                cmd("systemctl", &["is-enabled", unit]),
            )
            .await;
            if out.is_err() {
                return Err(CtlError::Other(format!(
                    "native_unit_not_enabled: systemctl is-enabled {unit}"
                )));
            }
        }
        // Мягкая проверка диктовки.
        if let Some(socket) = &self.native.as_ref().and_then(|n| n.speech_socket.as_ref())
            && !socket.parent().is_some_and(Path::is_dir)
        {
            rec.details.warnings.push(format!(
                "dictation socket directory for {} is missing; the hub starts without dictation",
                socket.display()
            ));
        }
        if let Some(socket) = &state.speech_socket {
            let mut groups = vec![state.hub_gid];
            if let Some(gid) = state.speech_gid {
                groups.push(gid);
            }
            for warning in dictation::preflight(self.runner, socket, &groups).await {
                rec.details.warnings.push(warning);
            }
            self.checkpoint(rec)?;
        }
        Ok(())
    }

    /// Кластер compose до окна: `postgres` поднимается на время проверки и
    /// останавливается. База `canterlot`, оставшаяся от прежней попытки, называется
    /// здесь, а не после остановки нативного хаба и дампа: подготовка ничего в
    /// кластере не создавала, поэтому любая такая база чужая.
    async fn check_compose_cluster(&self) -> Result<(), CtlError> {
        let checked = async {
            run_ok(
                self.runner,
                "compose up postgres",
                compose(self.layout, &["up", "-d", "postgres"]),
            )
            .await?;
            self.wait_postgres().await?;
            db::oids(self.runner, self.layout, &[LIVE_DB]).await
        }
        .await;
        let stopped = run_ok(
            self.runner,
            "compose stop postgres",
            compose(self.layout, &["stop", "postgres"]),
        )
        .await;
        let found = checked.map_err(|err| {
            CtlError::Other(format!(
                "compose_cluster_unreachable: the compose postgres could not be checked before the window ({err}); nothing native was touched"
            ))
        })?;
        if found.contains_key(LIVE_DB) {
            return Err(CtlError::Other(format!(
                "compose_database_present: the compose cluster already holds a database `{LIVE_DB}`, left by an earlier attempt; adopt does not touch it: drop or move it (docker compose -f {} exec postgres psql -U postgres), then prepare again",
                self.layout.compose_dir().join("compose.yaml").display()
            )));
        }
        stopped?;
        Ok(())
    }

    async fn native_migrations(&self) -> Result<Vec<String>, CtlError> {
        let out = run_ok(
            self.runner,
            "native psql migrations",
            native_psql(
                LIVE_DB,
                "select version::text || ' ' || encode(checksum, 'hex') || ' ' || success::int::text from _sqlx_migrations order by version;\n",
            ),
        )
        .await?;
        Ok(stdout(&out)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    async fn native_table_count(&self) -> Result<u64, CtlError> {
        let out = run_ok(
            self.runner,
            "native psql table count",
            native_psql(
                LIVE_DB,
                "select count(*) from pg_tables where schemaname = 'public';\n",
            ),
        )
        .await?;
        stdout(&out)
            .parse()
            .map_err(|_| CtlError::BadOutput("native table count".into()))
    }

    async fn native_table_rows(&self) -> Result<Vec<String>, CtlError> {
        let out = run_ok(
            self.runner,
            "native psql table rows",
            native_psql(LIVE_DB, db::TABLE_ROWS_SQL),
        )
        .await?;
        Ok(stdout(&out)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Базы нативного кластера, которые выключение `postgresql` оставило бы без службы.
    async fn native_other_databases(&self) -> Result<Vec<String>, CtlError> {
        let out = run_ok(
            self.runner,
            "native psql other databases",
            native_psql(
                "postgres",
                "select datname from pg_database where datname not in ('postgres', 'template0', 'template1', 'canterlot') order by datname;\n",
            ),
        )
        .await?;
        Ok(stdout(&out)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    async fn native_database_size(&self) -> Result<u64, CtlError> {
        let out = run_ok(
            self.runner,
            "native psql database size",
            native_psql(
                "postgres",
                &format!("select pg_database_size('{LIVE_DB}');\n"),
            ),
        )
        .await?;
        stdout(&out)
            .parse()
            .map_err(|_| CtlError::BadOutput("native database size".into()))
    }

    /// Проверяет, что смонтированный каталог конфигурации и файлы обойдёт и прочитает
    /// служба хаба с её числовыми uid/gid. Владелец проверяется по фактическому stat,
    /// а не по ожидаемому состоянию.
    fn read_render(path: &Path, label: &str) -> Result<String, CtlError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                Err(CtlError::Other(format!(
                    "rendered_config_unverified: {label} {} is not a plain file",
                    path.display()
                )))
            }
            Ok(_) => std::fs::read_to_string(path).map_err(|err| {
                CtlError::Other(format!(
                    "rendered_config_unverified: {label} {} could not be read: {err}",
                    path.display()
                ))
            }),
            Err(err) => Err(CtlError::Other(format!(
                "rendered_config_unverified: {label} {} could not be read: {err}",
                path.display()
            ))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn verify_hub_copy_ready(
        &self,
        rec: &OpRecord,
        path: &Path,
        expected_digest: &str,
        owner_uid: u32,
        owner_gid: u32,
        mode: u32,
        label: &str,
    ) -> Result<(), CtlError> {
        let receipt = if label == "notify token copy" {
            self.notify_token_receipt(rec)
        } else {
            self.model_benchmarks_key_receipt(rec)
        };
        let Some(receipt) = receipt else {
            return Err(CtlError::Other(format!(
                "rendered_config_unverified: there is no receipt for the {label} at {}",
                path.display()
            )));
        };
        let Some((_, actual)) = crate::cloud_key::read_verified(path, receipt, label)? else {
            return Err(CtlError::Other(format!(
                "rendered_config_unverified: the {label} {} is missing",
                path.display()
            )));
        };
        let (uid, gid, mode_now) = self.stat_uid_gid_mode(path).await?;
        if actual.digest() != expected_digest
            || uid != owner_uid
            || gid != owner_gid
            || mode_now & 0o777 != mode
        {
            return Err(CtlError::Other(format!(
                "rendered_config_unverified: the {label} {} differs from the prepared state",
                path.display()
            )));
        }
        Ok(())
    }

    /// Публикует `hub-init.toml` без замены. Существующий файл принимается только как
    /// обычный односвязный файл ровно с ожидаемым содержимым, владельцем root и группой
    /// хаба; он не перелечивается. Новый файл получает владельца и права до публикации.
    async fn stage_hub_init_toml(
        &self,
        native: &NativeInstall,
        target: &Version,
        hub: &Path,
    ) -> Result<(), CtlError> {
        let dest = hub.join("hub-init.toml");
        let expected = native::render_hub_init_toml(native, target);
        match std::fs::symlink_metadata(&dest) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(CtlError::Other(format!(
                    "hub_init_destination_unsafe: {}: {err}",
                    dest.display()
                )));
            }
            Ok(_) => {
                self.validate_hub_init_file(&dest).await?;
                let actual = std::fs::read(&dest).map_err(|err| {
                    CtlError::Other(format!(
                        "hub_init_destination_unsafe: {}: {err}",
                        dest.display()
                    ))
                })?;
                if actual != expected.as_bytes() {
                    return Err(CtlError::Other(format!(
                        "hub_init_destination_unsafe: {} already exists and differs from the prepared configuration; move it aside by hand after checking it",
                        dest.display()
                    )));
                }
                return Ok(());
            }
        }
        let temp = hub.join(format!(".hub-init.toml.{}.tmp", Uuid::now_v7()));
        let write = || -> Result<(), CtlError> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(expected.as_bytes())?;
            file.sync_all()?;
            Ok(())
        };
        if let Err(err) = write() {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
        if let Err(err) = fs::set_permissions(&temp, fs::Permissions::from_mode(0o640)) {
            let _ = fs::remove_file(&temp);
            return Err(err.into());
        }
        if let Err(err) = install::chown(
            self.runner,
            &format!("0:{}", self.state.hub_gid),
            std::slice::from_ref(&temp),
        )
        .await
        {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
        if let Err(err) = self.validate_hub_init_file(&temp).await {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
        match renameat_with(CWD, &temp, CWD, &dest, RenameFlags::NOREPLACE) {
            Ok(()) => {
                fs::File::open(hub)?.sync_all()?;
            }
            Err(rustix::io::Errno::EXIST) => {
                let _ = fs::remove_file(&temp);
                return Err(CtlError::Other(format!(
                    "hub_init_destination_unsafe: {} appeared while adopt was preparing it; it is not replaced",
                    dest.display()
                )));
            }
            Err(err) => {
                let _ = fs::remove_file(&temp);
                return Err(CtlError::Other(format!(
                    "hub_init_destination_unsafe: {}: {err}",
                    dest.display()
                )));
            }
        }
        self.validate_hub_init_file(&dest).await?;
        let actual = std::fs::read(&dest)?;
        if actual != expected.as_bytes() {
            return Err(CtlError::Other(format!(
                "hub_init_destination_unsafe: {} contains unexpected bytes after publication",
                dest.display()
            )));
        }
        Ok(())
    }

    async fn validate_hub_init_file(&self, path: &Path) -> Result<(), CtlError> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(path).map_err(|err| {
            CtlError::Other(format!(
                "hub_init_destination_unsafe: {}: {err}",
                path.display()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 {
            return Err(CtlError::Other(format!(
                "hub_init_destination_unsafe: {} is not a plain single-link file; adopt does not touch it",
                path.display()
            )));
        }
        let (uid, gid, mode) = self.stat_uid_gid_mode(path).await?;
        if uid != 0 || gid != self.state.hub_gid || mode & 0o777 != 0o640 {
            return Err(CtlError::Other(format!(
                "hub_init_destination_unsafe: {} is uid {uid} gid {gid} mode {mode:o}, not root:{} 0640; adopt does not change it",
                path.display(),
                self.state.hub_gid
            )));
        }
        Ok(())
    }

    /// Единая проверка перед окном и на входе в незавершённое окно: эффективные
    /// пересечения монтирований, доступ службы к bind-корням, обе конфигурации, оба
    /// compose-файла и копии секретов. Не вызывается для abort и после commit.
    async fn verify_precommit_state(&self, rec: &OpRecord) -> Result<(), CtlError> {
        if rec.details.adopt.committed {
            return Ok(());
        }
        let Some(native) = self.native.as_ref() else {
            return Err(CtlError::Other(
                "rendered_config_unverified: the native configuration is unavailable; run `sudo canterlot adopt abort` and start a new adopt"
                    .into(),
            ));
        };
        native::refuse_model_benchmarks_overlap(self.layout, native)?;
        native::refuse_hub_init_alias(self.layout, native)?;
        let state = InstallState::load(self.layout)?.unwrap_or_else(|| self.state.clone());
        if native.model_benchmarks_key.is_some() {
            let expected_speech = native
                .speech_socket
                .as_ref()
                .filter(|socket| socket.parent().is_some_and(Path::is_dir))
                .and_then(|socket| socket.parent());
            let persisted_speech = state
                .speech_socket
                .as_ref()
                .and_then(|socket| socket.parent());
            let expected_geoip = native.geoip.parent();
            if persisted_speech != expected_speech
                || state.attachments_dir.as_deref() != Some(native.attachments.as_path())
                || state.geoip_dir.as_deref() != expected_geoip
            {
                return Err(CtlError::Other(
                    "persisted_mount_unverified: persisted speech, attachments or GeoIP mount roots differ from the native-derived state; run `sudo canterlot adopt abort` and start a new adopt"
                        .into(),
                ));
            }
        }
        self.verify_staged_hub_access(&state).await?;
        self.verify_rendered_config(rec).await
    }

    /// До окна и непосредственно перед фиксацией: обе конфигурации, оба compose-файла и
    /// копии секретов должны быть ровно теми, что подготовлены. Запись без AA и старая
    /// раскладка проверяются только на доказанном состоянии; промежуточный каталог
    /// `hub/model-benchmarks.key` не мигрируется, а требует `abort`.
    async fn verify_rendered_config(&self, rec: &OpRecord) -> Result<(), CtlError> {
        if rec.details.adopt.committed {
            return Ok(());
        }
        let state = InstallState::load(self.layout)?.unwrap_or_else(|| self.state.clone());
        let intermediate = self.layout.hub_etc().join("model-benchmarks.key");
        if intermediate.exists()
            || (state.model_benchmarks_key_receipt.is_some()
                && state.model_benchmarks_key_file.is_none())
        {
            return Err(CtlError::Other(format!(
                "intermediate_model_benchmarks_layout: {} or its receipt belongs to an unreleased layout; run `sudo canterlot adopt abort` and start a new adopt",
                intermediate.display()
            )));
        }
        let Some(native) = self.native.as_ref() else {
            return Err(CtlError::Other(
                "rendered_config_unverified: the native configuration is unavailable; run `sudo canterlot adopt abort` and start a new adopt"
                    .into(),
            ));
        };
        let expected_key = self.layout.model_benchmarks_key();
        match (
            native.model_benchmarks_key.is_some(),
            native.model_benchmarks_key_snapshot.is_some(),
            state.model_benchmarks_key_file.as_deref(),
            state.model_benchmarks_key_receipt.is_some(),
        ) {
            (true, true, Some(path), true) if path == expected_key => {}
            (false, false, None, false) => {
                if expected_key.exists() {
                    return Err(CtlError::Other(format!(
                        "rendered_config_unverified: {} exists although the native setting is absent",
                        expected_key.display()
                    )));
                }
            }
            _ => {
                return Err(CtlError::Other(
                    "rendered_config_unverified: the native model benchmarks setting, the staged path and the receipt do not agree"
                        .into(),
                ));
            }
        }
        match (
            native.notify_token_snapshot.is_some(),
            state.notify_token_receipt.is_some(),
        ) {
            (true, true) | (false, false) => {}
            _ => {
                return Err(CtlError::Other(
                    "rendered_config_unverified: the native Gotify token and the staged receipt do not agree"
                        .into(),
                ));
            }
        }
        let target = self.target(rec)?;
        let hub = self.layout.hub_etc().join("hub.toml");
        let expected_hub = native::render_hub_toml(native, &target);
        if Self::read_render(&hub, "hub.toml")? != expected_hub {
            return Err(CtlError::Other(format!(
                "rendered_config_unverified: {} does not match the prepared configuration",
                hub.display()
            )));
        }
        if state.model_benchmarks_key_file.is_some() {
            let init = self.layout.hub_etc().join("hub-init.toml");
            if Self::read_render(&init, "hub-init.toml")?
                != native::render_hub_init_toml(native, &target)
            {
                return Err(CtlError::Other(format!(
                    "rendered_config_unverified: {} does not match the prepared configuration",
                    init.display()
                )));
            }
            self.validate_hub_init_file(&init).await?;
        }
        let compose = self.layout.compose_dir().join("compose.yaml");
        if Self::read_render(&compose, "compose.yaml")? != render::render_compose(&state, &target) {
            return Err(CtlError::Other(format!(
                "rendered_config_unverified: {} does not match the prepared configuration",
                compose.display()
            )));
        }
        let fenced = self.layout.compose_dir().join("compose.fenced.yaml");
        if Self::read_render(&fenced, "compose.fenced.yaml")? != render::render_compose_fenced() {
            return Err(CtlError::Other(format!(
                "rendered_config_unverified: {} does not match the prepared configuration",
                fenced.display()
            )));
        }
        if let Some(token) = native.notify_token_snapshot.as_ref() {
            self.verify_hub_copy_ready(
                rec,
                &self.layout.notify_token(),
                token.digest(),
                0,
                state.hub_gid,
                0o640,
                "notify token copy",
            )
            .await?;
        }
        if let Some(key) = native.model_benchmarks_key_snapshot.as_ref()
            && state.model_benchmarks_key_file.is_some()
        {
            self.verify_hub_copy_ready(
                rec,
                &self.layout.model_benchmarks_key(),
                key.digest(),
                state.hub_uid,
                state.hub_gid,
                0o400,
                "model benchmarks key copy",
            )
            .await?;
        }
        Ok(())
    }

    /// Может ли служба хаба обойти каталог или прочитать файл. Под root проверка идёт
    /// реальным `setpriv` с uid/gid контейнера; в непривилегированной тестовой среде
    /// остаётся фактический stat сгенерированного файла.
    /// Проверяет доступ службы к пути внутри уже смонтированного корня: под root сначала
    /// делается `cd` доверенным установщиком в корень bind-монтирования, затем
    /// сбрасываются uid/gid. Хост-предки выше точки монтирования не проверяются — их
    /// контейнер не обходит. Для одиночного файлового bind остаётся точная проверка
    /// receipt/uid/gid/mode по stat.
    async fn staged_access_ok(
        &self,
        root: &Path,
        relative: &Path,
        state: &InstallState,
        directory: bool,
        single_file_bind: bool,
    ) -> Result<bool, CtlError> {
        if rustix::process::geteuid().as_raw() == 0 && !single_file_bind {
            let uid = state.hub_uid;
            let gid = state.hub_gid;
            let test = if directory { "-x" } else { "-r" };
            let script = format!(
                "cd \"$1\" || exit 1; exec setpriv --reuid {uid} --regid {gid} --clear-groups -- test {test} \"$2\""
            );
            let out = self
                .runner
                .run(cmd(
                    "sh",
                    &[
                        "-c",
                        &script,
                        "sh",
                        &root.display().to_string(),
                        &relative.display().to_string(),
                    ],
                ))
                .await
                .map_err(|err| {
                    CtlError::Other(format!(
                        "prepared_config_unreadable: cannot check {} as the hub service: {err}",
                        root.join(relative).display()
                    ))
                })?;
            return Ok(out.status == 0);
        }
        let path = root.join(relative);
        let (uid, gid, mode) = self.stat_uid_gid_mode(&path).await?;
        let shift = if state.hub_uid == uid {
            6
        } else if state.hub_gid == gid {
            3
        } else {
            0
        };
        let need = if directory { 1 } else { 0o4 };
        Ok((mode >> shift) & need == need)
    }

    async fn verify_staged_hub_access(&self, state: &InstallState) -> Result<(), CtlError> {
        let hub = self.layout.hub_etc();
        let manifest = state
            .manifest_dir
            .clone()
            .unwrap_or_else(|| self.layout.manifest_dir());
        for (root, relative, label) in [
            (hub.clone(), PathBuf::from("."), "hub config directory"),
            (hub.clone(), PathBuf::from("tls"), "hub tls directory"),
            (manifest.clone(), PathBuf::from("."), "manifest directory"),
        ] {
            let path = root.join(&relative);
            if !path.exists() {
                return Err(CtlError::Other(format!(
                    "prepared_config_unreadable: required {label} {} is missing",
                    path.display()
                )));
            }
            if !self
                .staged_access_ok(&root, &relative, state, true, false)
                .await?
            {
                return Err(CtlError::Other(format!(
                    "prepared_config_unreadable: {label} {} is not traversable by the hub service {}:{}",
                    path.display(),
                    state.hub_uid,
                    state.hub_gid
                )));
            }
        }
        let native_ca = self
            .native
            .as_ref()
            .is_some_and(|native| native.tls.ca_cert.is_some());
        let mut files = vec![
            (hub.clone(), PathBuf::from("hub.toml"), true, false),
            (hub.clone(), PathBuf::from("db.url"), true, false),
            (hub.clone(), PathBuf::from("proxy.secret"), true, false),
            (hub.clone(), PathBuf::from("tls/hub.crt"), true, false),
            (hub.clone(), PathBuf::from("tls/hub.key"), true, false),
            (hub.clone(), PathBuf::from("tls/ca.crt"), native_ca, false),
            (manifest, PathBuf::from("installation.toml"), true, false),
        ];
        if state.model_benchmarks_key_file.is_some() {
            files.push((hub.clone(), PathBuf::from("hub-init.toml"), true, false));
        }
        if state.notify_token_receipt.is_some() {
            files.push((hub.clone(), PathBuf::from("gotify.token"), true, false));
        }
        if let Some(key) = &state.model_benchmarks_key_file {
            let parent = key.parent().unwrap_or_else(|| Path::new("/"));
            let name = key
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("key"));
            files.push((parent.to_path_buf(), PathBuf::from(name), true, true));
        }
        for (root, relative, required, single) in files {
            let path = root.join(&relative);
            if !path.exists() {
                if required {
                    return Err(CtlError::Other(format!(
                        "prepared_config_unreadable: required file {} is missing",
                        path.display()
                    )));
                }
                continue;
            }
            if !self
                .staged_access_ok(&root, &relative, state, false, single)
                .await?
            {
                return Err(CtlError::Other(format!(
                    "prepared_config_unreadable: file {} is not readable by the hub service {}:{}",
                    path.display(),
                    state.hub_uid,
                    state.hub_gid
                )));
            }
        }
        Ok(())
    }

    async fn chown_files(&self, state: &InstallState) -> Result<(), CtlError> {
        let native = self.require_native_state_native()?;
        let unit_user = self.native_unit_user().await?;
        // Манифест читает контейнер (uid 980), а пишет нативный хаб. Если он лежит на
        // своём же месте, это файл службы: владельца не меняем, только группу.
        let manifest = self.layout.manifest_dir().join("installation.toml");
        let manifest_same = native.manifest == manifest;
        let mut native_paths = vec![native.attachments.clone()];
        if let Some(dir) = native.geoip.parent() {
            native_paths.push(dir.to_path_buf());
        }
        // Ключ Gotify остаётся нативным файлом службы: перенос не меняет ни его группу,
        // ни права, иначе после `abort` доступ нативного хаба зависел бы от изменений.
        let mut owned = native_paths.clone();
        if manifest_same {
            owned.push(manifest.clone());
        }
        for path in &owned {
            let owner = self.owner_of(path).await?;
            if owner != unit_user {
                return Err(CtlError::NativeConfigUnsupported(format!(
                    "{} is owned by {owner}, but the native hub runs as {unit_user}; adopt changes only the group of the service's own files",
                    path.display()
                )));
            }
        }

        // Дальше группа меняется рекурсивно: файл внутри с другим владельцем потерял бы
        // доступ учётной записи службы, поэтому такой потомок называется до первой записи.
        self.check_foreign_owners(native, &unit_user).await?;

        let hub = self.layout.hub_etc();
        let mut hub_group = vec![
            hub.clone(),
            hub.join("tls"),
            hub.join("db.url"),
            hub.join("proxy.secret"),
            hub.join("hub.toml"),
            hub.join("tls/hub.crt"),
            hub.join("tls/hub.key"),
        ];
        // Хаб читает УЦ при старте: без группы файл `0640` от root ему недоступен.
        if native.tls.ca_cert.is_some() {
            hub_group.push(hub.join("tls/ca.crt"));
        }
        // `hub-init.toml` получает владельца только при создании и не входит в общий
        // chown: чужой или связанный файл нельзя перелечивать.
        // Копия ключа Gotify уже получила владельца и группу в stage: повторный `chown`
        // менял бы ctime и делал записанное подтверждение недействительным.
        install::chown(self.runner, &format!("0:{}", state.hub_gid), &hub_group).await?;
        // Каталог манифеста службы остаётся её: хаб при необходимости создаст в нём файл.
        let manifest_dir_owner = if manifest_same {
            format!("{unit_user}:{}", state.hub_gid)
        } else {
            format!("{}:{}", state.hub_uid, state.hub_gid)
        };
        install::chown(
            self.runner,
            &manifest_dir_owner,
            std::slice::from_ref(&self.layout.manifest_dir()),
        )
        .await?;
        install::chown(
            self.runner,
            &format!("{}:{}", state.hub_uid, state.hub_gid),
            &[
                self.layout.hub_data(),
                self.layout.hub_data().join("attachments"),
                self.layout.hub_data().join("geoip"),
            ],
        )
        .await?;
        install::chown(
            self.runner,
            &format!("{POSTGRES_UID}:{POSTGRES_UID}"),
            &[self.layout.pg_data()],
        )
        .await?;
        let manifest_owner = if manifest_same {
            format!("{unit_user}:{}", state.hub_gid)
        } else {
            format!("0:{}", state.hub_gid)
        };
        install::chown(
            self.runner,
            &manifest_owner,
            std::slice::from_ref(&manifest),
        )
        .await?;
        run_ok(
            self.runner,
            "chmod manifest",
            cmd("chmod", &["0640", "--", &manifest.display().to_string()]),
        )
        .await?;

        // Нативные данные остаются на своих путях: контейнер пишет в них как группа хаба.
        // Группа меняется только у файлов самой службы: если владелец другой (например,
        // root:canterlot 0640), abort поднял бы хаб без доступа к его конфигурации.
        let group_paths = native_paths.clone();
        install::chown(self.runner, &format!(":{}", state.hub_gid), &group_paths).await?;
        self.share_native_trees(native, state.hub_gid).await?;
        Ok(())
    }

    /// Каталоги данных нативного хаба, которые рекурсивно открываются контейнеру.
    fn native_data_trees(native: &NativeInstall) -> Vec<PathBuf> {
        let mut trees = vec![native.attachments.clone()];
        if let Some(dir) = native.geoip.parent() {
            trees.push(dir.to_path_buf());
        }
        trees
    }

    /// Ни у одного потомка каталогов данных нет другого владельца, чем у учётной записи
    /// нативного юнита. Файл, удалённый живым хабом посреди обхода, сбоем не считается.
    async fn check_foreign_owners(
        &self,
        native: &NativeInstall,
        unit_user: &str,
    ) -> Result<(), CtlError> {
        let trees = Self::native_data_trees(native);
        let mut find = cmd("find", &[]);
        find.args = trees.iter().map(|t| t.display().to_string()).collect();
        find.args.extend(
            [
                "-ignore_readdir_race",
                "!",
                "-user",
                unit_user,
                "-print",
                "-quit",
            ]
            .map(str::to_owned),
        );
        let out = self
            .runner
            .run(find)
            .await
            .ok()
            .filter(|out| out.status == 0)
            .ok_or_else(|| {
                CtlError::Other(format!(
                    "owner_check_failed: `find` could not check the owners of the files under {}; fix what it cannot read and run the command again",
                    trees
                        .iter()
                        .map(|t| t.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;
        let foreign = stdout(&out);
        if !foreign.is_empty() {
            return Err(CtlError::NativeConfigUnsupported(format!(
                "{foreign} is not owned by {unit_user}, the account the native hub runs as; adopt changes the group of everything under the data directories, so fix the owner first"
            )));
        }
        Ok(())
    }

    /// Рекурсивно отдаёт группе хаба чтение и запись во вложениях и GeoIP.
    async fn share_native_trees(
        &self,
        native: &NativeInstall,
        hub_gid: u32,
    ) -> Result<(), CtlError> {
        let trees = Self::native_data_trees(native);
        let mut chgrp = vec!["-R".to_owned(), hub_gid.to_string(), "--".to_owned()];
        chgrp.extend(trees.iter().map(|t| t.display().to_string()));
        let mut c = cmd("chgrp", &[]);
        c.args = chgrp;
        run_ok(self.runner, "chgrp native data", c).await?;
        run_ok(
            self.runner,
            "chmod native attachments",
            cmd(
                "chmod",
                &[
                    "-R",
                    "g+rwX",
                    "--",
                    &native.attachments.display().to_string(),
                ],
            ),
        )
        .await?;
        if let Some(dir) = native.geoip.parent() {
            run_ok(
                self.runner,
                "chmod native geoip",
                cmd("chmod", &["-R", "g+rwX", "--", &dir.display().to_string()]),
            )
            .await?;
        }
        Ok(())
    }

    /// Повтор прохода подготовки уже при остановленном нативном хабе: проверка
    /// владельцев потомков и смена группы и прав.
    async fn share_native_data(&self, state: &InstallState) -> Result<(), CtlError> {
        let native = self.require_native_state_native()?;
        let unit_user = self.native_unit_user().await?;
        self.check_foreign_owners(native, &unit_user).await?;
        self.share_native_trees(native, state.hub_gid).await
    }

    fn require_native_state_native(&self) -> Result<&NativeInstall, CtlError> {
        self.native
            .as_ref()
            .ok_or_else(|| CtlError::Other("native_config_unreadable".into()))
    }

    // ---- точка фиксации и отказ ------------------------------------------------------

    /// Точка фиксации. Пока обслуживание включено, откат ещё возможен; с записанной
    /// точки фиксации перед публикацией gRPC — только вперёд. Каждый шаг после неё
    /// записывается, и повтор доводит остаток, не возвращаясь к пройденному.
    async fn admit_phase(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        match rec.phase.as_str() {
            "awaiting_admit" | "admit" | "admitted" => {}
            other => {
                return Err(CtlError::Other(format!(
                    "adopt_not_ready: the operation is at phase {other}; run `canterlot adopt switch` first"
                )));
            }
        }
        if rec.phase == "admitted" {
            // Сбой после записи `admitted`, до закрытия операции: публиковать нечего.
            return self.complete_admit(rec);
        }
        // Прямой `admit` не проходит через `drive`: доказательство выпуска проверяется
        // и здесь, иначе запись прежней версии могла бы опубликовать непроверенное.
        if !rec.details.adopt.committed {
            self.ensure_release_evidence(rec)?;
        }
        // После записанной точки фиксации раскладку не трогаем и не отправляем в abort:
        // остаётся только довести публикацию и уборку уже подготовленного стека.
        if !rec.details.adopt.committed && self.legacy_notify_token_layout(rec)? {
            return Err(CtlError::Other(format!(
                "notify_token_layout_legacy: operation {} uses the old direct notify token mount; run `sudo canterlot adopt abort` and start a new adopt before admitting traffic",
                rec.id
            )));
        }
        // До публикации и точки фиксации строка подключения роли должна быть той же,
        // что подтвердила установка: заменённый или удалённый пароль не допускается к
        // admit. Возврат (`abort`) этой проверкой не блокируется.
        self.verify_staged_credential(rec)?;
        if rec.details.adopt.committed {
            self.recheck_native_fence(rec).await?;
        } else {
            // Нативный хаб, поднявшийся после дампа, мог записать в базу:
            // публиковать устаревшую копию нельзя.
            self.refuse_if_native_restarted(rec).await?;
        }
        if !rec.details.adopt.committed {
            self.verify_precommit_state(rec).await?;
        }
        if rec.phase != "admit" {
            self.advance(rec, "admit")?;
        }
        // Точка фиксации записывается до публикации: после неё откат недопустим, и
        // сбой на публикации не должен возвращать запись к «ещё ограждено».
        rec.details.adopt.committed = true;
        rec.traffic = Traffic::Admitted;
        self.checkpoint(rec)?;
        let target = self.target(rec)?;
        let result = async {
            if rec.details.adopt.admit_published {
                return Ok(());
            }
            // gRPC публикуется до снятия обслуживания: иначе мутации дошли бы до хаба,
            // к которому не могут подключиться воркеры. Порядок — как в обновлении.
            run_ok(
                self.runner,
                "compose up public hub",
                compose(
                    self.layout,
                    &["up", "-d", "--force-recreate", "--no-deps", "hub"],
                ),
            )
            .await?;
            crate::hub_update::probe(self.runner, self.layout, self.host, &target).await?;
            // Caddy поднимается в ограждении; отдельный `up` доводит его, если первый
            // запуск не удался, иначе фронт нашёл бы пустой :8080 после admit.
            run_ok(
                self.runner,
                "compose up caddy",
                compose(self.layout, &["up", "-d", "--no-deps", "caddy"]),
            )
            .await?;
            web::clear_maintenance(self.layout)?;
            rec.details.adopt.admit_published = true;
            self.checkpoint(rec)
        }
        .await;
        if let Err(err) = result {
            rec.details.warnings.push(format!("admit: {err}"));
            // Фаза остаётся `admit`, а точка фиксации записана: повтор доводит
            // публикацию, откат запрещён.
            self.checkpoint(rec)?;
            return Err(CtlError::AdmitFailed(format!(
                "{err}; traffic is committed (forward-only), the database is kept; run `canterlot adopt admit` again to finish"
            )));
        }
        let retry = |what: String| {
            CtlError::AdmitFailed(format!(
                "traffic is admitted, but {what}; run `canterlot adopt admit` again to finish (the database is kept)"
            ))
        };
        // Базы нативного кластера выключаются только если в нём нет чужих: иначе
        // `postgresql` остаётся включённой, и это называется. После выключения службы
        // кластер не опрашивается снова.
        if !rec.details.adopt.others_checked {
            let extra = self
                .native_other_databases()
                .await
                .map_err(|err| retry(format!("the native cluster could not be checked ({err})")))?;
            if !extra.is_empty() {
                return Err(retry(format!(
                    "the native cluster holds other databases ({}); postgresql is left running — move them",
                    extra.join(", ")
                )));
            }
            rec.details.adopt.others_checked = true;
            self.checkpoint(rec)?;
        }
        for unit in [NATIVE_HUB_UNIT, NATIVE_PG_UNIT] {
            let done = if unit == NATIVE_HUB_UNIT {
                rec.details.adopt.native_hub_disabled
            } else {
                rec.details.adopt.native_pg_disabled
            };
            if done {
                continue;
            }
            run_ok(
                self.runner,
                "systemctl disable",
                cmd("systemctl", &["disable", "--now", unit]),
            )
            .await
            .map_err(|err| retry(format!("`systemctl disable --now {unit}` failed: {err}")))?;
            if unit == NATIVE_HUB_UNIT {
                rec.details.adopt.native_hub_disabled = true;
            } else {
                rec.details.adopt.native_pg_disabled = true;
            }
            self.checkpoint(rec)?;
        }
        self.complete_admit(rec)
    }

    /// Последний шаг: тождество перенесённой базы достаётся следующему обновлению, без
    /// него `canterlot update` не смог бы сверить базу и отказал бы.
    fn complete_admit(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        rec.db_identity = rec.details.adopt.moved_identity.clone();
        if rec.phase != "admitted" {
            self.advance(rec, "admitted")?;
        }
        self.finish(rec, OpResult::Done)
    }

    /// Повтор после точки фиксации: нативный хаб не должен работать рядом с хабом
    /// compose. Запуск после снимка не отменяет перенос (отката нет), но называется.
    async fn recheck_native_fence(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        if self.native_hub_active().await? {
            return Err(CtlError::Other(
                "native_hub_active: canterlot-hub is running again after the traffic was committed; stop it (`systemctl stop canterlot-hub`) and run `canterlot adopt admit` again; whatever it wrote since the dump exists only in the native database"
                    .into(),
            ));
        }
        if self.native_state_changed(rec).await?
            && !rec
                .details
                .warnings
                .iter()
                .any(|w| w.starts_with("native_hub_ran_after_the_dump"))
        {
            rec.details.warnings.push(
                "native_hub_ran_after_the_dump: canterlot-hub ran after the dump was taken; whatever it wrote then is not in the compose database".into(),
            );
            self.checkpoint(rec)?;
        }
        Ok(())
    }

    /// Возврат к нативной установке: допустим только до точки фиксации. Нативная база не
    /// менялась с дампа, поэтому восстанавливать нечего.
    async fn abort(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        if rec.details.adopt.committed || rec.phase == "admitted" {
            return Err(CtlError::ForwardOnly);
        }
        if rec.phase != "abort" {
            self.advance(rec, "abort")?;
        }
        // Сбой остановки хаба compose или запуска нативных юнитов оставляет запись на
        // фазе abort с ручными шагами: повтор доводит возврат.
        let leftovers = self.return_to_native(rec).await?;
        rec.traffic = Traffic::Admitted;
        if let Err(err) = self.retire_cloud_key(rec) {
            rec.details
                .warnings
                .push(format!("cloud key cleanup after abort: {err}"));
        }
        if let Err(err) = self.retire_notify_token(rec) {
            rec.details
                .warnings
                .push(format!("notify token cleanup after abort: {err}"));
        }
        if let Err(err) = self.retire_model_benchmarks_key(rec) {
            rec.details
                .warnings
                .push(format!("model benchmarks key cleanup after abort: {err}"));
        }
        // Тождество нативной базы здесь не записывается: `canterlot update` живёт в
        // compose, а сюда установка вернулась, и запись не должна вводить его в заблуждение.
        self.advance(rec, "aborted")?;
        if leftovers.is_empty() {
            return self.finish(
                rec,
                OpResult::Aborted {
                    reason: "the native installation is running again; switch the front proxy back and run the proxy check".into(),
                },
            );
        }
        let mut steps = vec![
            "The native installation is running again; switch the front proxy back and run the proxy check. A copy of the database was left in the compose cluster:".to_owned(),
        ];
        steps.extend(leftovers);
        self.finish(rec, OpResult::NeedsOwner { steps })
    }
}

/// Байт-в-байт копия файла с правами.
fn copy_identical(src: &Path, dst: &Path, mode: u32) -> Result<(), CtlError> {
    let bytes = fs::read(src)?;
    fsx::write_atomic_mode(dst, &bytes, mode)
}

/// Есть ли путь, не переходя по символической ссылке: вызывающий сам решит, отказать
/// или назвать ручной шаг.
fn path_exists_no_follow(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

fn plain_dir(path: &Path) -> Result<bool, CtlError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(CtlError::ReleasePayloadInvalid(format!(
            "{} is not a plain directory",
            path.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn read_regular_no_follow(path: &Path) -> Result<Vec<u8>, CtlError> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} is not a regular file with one link",
            path.display()
        )));
    }
    const MAX: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} is larger than {MAX} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

fn safe_dir_mode(mode: u32) -> bool {
    mode & 0o7000 == 0 && mode & 0o777 == 0o755
}

fn safe_file_mode(mode: u32) -> bool {
    mode & 0o7000 == 0 && mode & 0o777 == 0o644
}

fn derived_current_asset<'a>(path: &str, current: &'a BTreeSet<&str>) -> Option<&'a str> {
    current.iter().copied().find(|base| {
        path.len() > base.len() + 1
            && path.as_bytes().get(base.len()) == Some(&b'.')
            && path.starts_with(base)
    })
}

/// Отличие установленного дерева PWA от выбранного архива. Лишние файлы допустимы
/// только в `_app/immutable` и только с доказанным происхождением из previous-web;
/// закодированный вариант текущего файла не принимается даже оттуда.
fn web_payload_difference(
    expected: &[PayloadEntry],
    actual: &[PayloadEntry],
    provenance: &BTreeMap<String, BTreeSet<(u64, String)>>,
) -> Option<String> {
    let expected: BTreeMap<&str, &PayloadEntry> = expected
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let actual_map: BTreeMap<&str, &PayloadEntry> = actual
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    for entry in expected.values().copied() {
        match actual_map.get(entry.path.as_str()) {
            None => return Some(format!("{} is missing", entry.path)),
            Some(got) if *got != entry => {
                return Some(format!(
                    "{} differs (kind, mode, size or content)",
                    entry.path
                ));
            }
            Some(_) => {}
        }
    }
    let mut proven_extras = BTreeSet::new();
    for entry in actual {
        if expected.contains_key(entry.path.as_str()) {
            continue;
        }
        if entry.kind == PayloadKind::File {
            if !entry.path.starts_with("_app/immutable/") {
                return Some(format!(
                    "{} is outside the immutable chunk tree",
                    entry.path
                ));
            }
            let current: BTreeSet<&str> = expected.keys().copied().collect();
            if let Some(base) = derived_current_asset(&entry.path, &current) {
                return Some(format!(
                    "{} is derived from the current asset {base}",
                    entry.path
                ));
            }
            let proven = provenance.get(&entry.path).is_some_and(|variants| {
                variants.contains(&(entry.size, entry.sha256.clone().unwrap_or_default()))
            });
            if !proven {
                return Some(format!(
                    "{} has no provenance in the declared previous-web tree",
                    entry.path
                ));
            }
            proven_extras.insert(entry.path.as_str());
        }
    }
    for entry in actual {
        if expected.contains_key(entry.path.as_str()) || entry.kind != PayloadKind::Directory {
            continue;
        }
        if entry.mode != 0o755 {
            return Some(format!(
                "{} has mode {:04o}, expected 0755",
                entry.path, entry.mode
            ));
        }
        let prefix = format!("{}/", entry.path);
        let used = expected.keys().any(|path| path.starts_with(&prefix))
            || proven_extras.iter().any(|path| path.starts_with(&prefix));
        if !used {
            return Some(format!("{} is an unexpected directory", entry.path));
        }
    }
    None
}

fn set_directory_modes_0755(root: &Path) -> Result<(), CtlError> {
    let meta = fs::symlink_metadata(root)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} is not a plain directory",
            root.display()
        )));
    }
    fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            set_directory_modes_0755(&entry.path())?;
        } else if kind.is_symlink() {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "{} is a symbolic link",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

fn extract_new_noclobber(archive: &Path, dest: &Path) -> Result<(), CtlError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".extract-{}", Uuid::now_v7()));
    fs::create_dir(&tmp)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    if let Err(err) = release::extract_tar_gz(archive, &tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(err);
    }
    if let Err(err) = set_directory_modes_0755(&tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(err);
    }
    match renameat_with(CWD, &tmp, CWD, dest, RenameFlags::NOREPLACE) {
        Ok(()) => {
            fs::File::open(parent)?.sync_all()?;
            Ok(())
        }
        Err(err) if err == rustix::io::Errno::EXIST => {
            let _ = fs::remove_dir_all(&tmp);
            Err(CtlError::ReleasePayloadConflict(format!(
                "release target {} appeared after the preflight; it is not replaced",
                dest.display()
            )))
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&tmp);
            Err(std::io::Error::from(err).into())
        }
    }
}

impl Job<'_> {
    /// Существующий файл на месте копии секрета принимается только с записью о его
    /// создании или с записанным намерением. Проверка идёт до первой записи установщика.
    async fn check_hub_copy_destination(
        &self,
        dst: &Path,
        parent: &Path,
        code: &str,
        label: &str,
        receipt: Option<&CloudKeyReceipt>,
        pending: Option<&StagedSecretIntent>,
    ) -> Result<(), CtlError> {
        if !crate::cloud_key::verify_component_chain(self.layout, parent, code)? {
            return Ok(());
        }
        match std::fs::symlink_metadata(dst) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(CtlError::Other(format!(
                    "{}_unsafe: {} is not a plain file; adopt does not replace it",
                    code,
                    dst.display()
                )));
            }
            Ok(_) => {}
        }
        if let Some(receipt) = receipt
            && crate::cloud_key::read_verified(dst, receipt, label).is_ok()
        {
            return Ok(());
        }
        if let Some(intent) = pending
            && intent.path == dst
            && self.owned_staged_file(dst, intent, label, code).await?
        {
            return Ok(());
        }
        Err(CtlError::Other(format!(
            "{}_unsafe: {} already exists but this installation has no record of creating it; move it aside by hand after checking it",
            code,
            dst.display()
        )))
    }

    async fn check_notify_token_destination(&self, rec: &OpRecord) -> Result<(), CtlError> {
        self.check_hub_copy_destination(
            &self.layout.notify_token(),
            &self.layout.hub_etc(),
            "notify_token_destination",
            "notify token copy",
            self.notify_token_receipt(rec),
            rec.details
                .adopt
                .pending_hub_copies
                .get("notify_token_destination"),
        )
        .await
    }

    async fn check_model_benchmarks_key_destination(&self, rec: &OpRecord) -> Result<(), CtlError> {
        self.check_hub_copy_destination(
            &self.layout.model_benchmarks_key(),
            &self.layout.model_benchmarks_key_dir(),
            "model_benchmarks_key_destination",
            "model benchmarks key copy",
            self.model_benchmarks_key_receipt(rec),
            rec.details
                .adopt
                .pending_hub_copies
                .get("model_benchmarks_key_destination"),
        )
        .await
    }

    /// Родитель копии ключа Gotify — обычный каталог установщика без записи группе и
    /// миру. Нативной службе не нужно менять эти права: недоверенный родитель (в том
    /// числе service-owned `/etc/canterlot` старого pilot) отвергается до записи.
    fn verify_notify_token_parent(&self) -> Result<bool, CtlError> {
        crate::cloud_key::verify_component_chain(
            self.layout,
            &self.layout.hub_etc(),
            "notify_token_destination",
        )
    }

    fn notify_token_receipt<'a>(&'a self, rec: &'a OpRecord) -> Option<&'a CloudKeyReceipt> {
        rec.details
            .adopt
            .notify_token_receipt
            .as_ref()
            .or(self.state.notify_token_receipt.as_ref())
    }

    fn model_benchmarks_key_receipt<'a>(
        &'a self,
        rec: &'a OpRecord,
    ) -> Option<&'a CloudKeyReceipt> {
        rec.details
            .adopt
            .model_benchmarks_key_receipt
            .as_ref()
            .or(self.state.model_benchmarks_key_receipt.as_ref())
    }

    /// Переносит подтверждение копии ключа Gotify в install.toml: следующая очистка и
    /// повтор подготовки должны видеть тот же файл, а не свежесобранное состояние.
    fn persist_notify_token_receipt(&self, rec: &OpRecord) -> Result<(), CtlError> {
        let Some(mut state) = InstallState::load(self.layout)? else {
            return Ok(());
        };
        let receipt = rec.details.adopt.notify_token_receipt.clone();
        if state.notify_token_receipt == receipt {
            return Ok(());
        }
        state.notify_token_receipt = receipt;
        state.save(self.layout)
    }

    fn clear_notify_token_receipts(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        rec.details.adopt.notify_token_receipt = None;
        rec.details
            .adopt
            .pending_hub_copies
            .remove("notify_token_destination");
        self.checkpoint(rec)?;
        let Some(mut state) = InstallState::load(self.layout)? else {
            return Ok(());
        };
        if state.notify_token_receipt.is_some() || state.notify_token_file.is_some() {
            state.notify_token_receipt = None;
            state.notify_token_file = None;
            state.save(self.layout)?;
        }
        Ok(())
    }

    /// Переносит подтверждение копии ключа справочных данных в install.toml: следующая
    /// очистка и повтор подготовки должны видеть тот же файл.
    fn persist_model_benchmarks_key_receipt(&self, rec: &OpRecord) -> Result<(), CtlError> {
        let Some(mut state) = InstallState::load(self.layout)? else {
            return Ok(());
        };
        let receipt = rec.details.adopt.model_benchmarks_key_receipt.clone();
        let dir_created = rec.details.adopt.model_benchmarks_key_dir_created;
        if state.model_benchmarks_key_receipt == receipt
            && state.model_benchmarks_key_dir_created == dir_created
        {
            return Ok(());
        }
        state.model_benchmarks_key_receipt = receipt;
        state.model_benchmarks_key_dir_created = dir_created;
        state.save(self.layout)
    }

    fn clear_model_benchmarks_key_receipts(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        rec.details.adopt.model_benchmarks_key_receipt = None;
        rec.details
            .adopt
            .pending_hub_copies
            .remove("model_benchmarks_key_destination");
        self.checkpoint(rec)?;
        let Some(mut state) = InstallState::load(self.layout)? else {
            return Ok(());
        };
        if state.model_benchmarks_key_receipt.is_some() || state.model_benchmarks_key_file.is_some()
        {
            state.model_benchmarks_key_receipt = None;
            state.model_benchmarks_key_file = None;
            state.save(self.layout)?;
        }
        Ok(())
    }

    /// Копия секрета: точные байты проверенного снимка. Временный файл получает права,
    /// владельца и проверенные байты до публикации имени; намерение пишется в запись
    /// операции, поэтому сбой между переименованием и receipt не оставляет секрет без
    /// доказательства. Существующий файл заменяется только при совпадении подтверждения
    /// или записанного намерения; иначе он остаётся и перенос отказывает.
    #[allow(clippy::too_many_arguments)]
    async fn stage_hub_copy(
        &self,
        rec: &mut OpRecord,
        key: &str,
        dst: &Path,
        parent: &Path,
        bytes: &[u8],
        digest: &str,
        receipt: Option<CloudKeyReceipt>,
        label: &str,
        code: &str,
        owner_uid: u32,
        owner_gid: u32,
        mode: u32,
    ) -> Result<CloudKeyReceipt, CtlError> {
        if !crate::cloud_key::verify_component_chain(self.layout, parent, code)? {
            return Err(CtlError::Other(format!(
                "{}_unsafe: parents of {} are missing",
                code,
                dst.display()
            )));
        }
        let pending = rec.details.adopt.pending_hub_copies.get(key).cloned();
        let exists = match std::fs::symlink_metadata(dst) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(err.into()),
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(CtlError::Other(format!(
                    "{}_unsafe: {} is not a plain file; adopt does not replace it",
                    code,
                    dst.display()
                )));
            }
            Ok(_) => true,
        };
        if exists {
            let mut receipt_owned = false;
            if let Some(receipt) = &receipt {
                match crate::cloud_key::read_verified(dst, receipt, label) {
                    Ok(Some((_, actual))) if actual.digest() == digest => {
                        rec.details.adopt.pending_hub_copies.remove(key);
                        return Ok(receipt.clone());
                    }
                    Ok(Some(_)) => receipt_owned = true,
                    Ok(None) => {}
                    // Старое подтверждение могло описывать прежний inode, который
                    // заменила публикация из записанного намерения.
                    Err(_) => {}
                }
            }
            if let Some(intent) = pending.as_ref()
                && intent.path == dst
                && self.owned_staged_file(dst, intent, label, code).await?
            {
                let (meta, installed) =
                    crate::cloud_key::read_installed_named(dst, label, None, code)?;
                let receipt = CloudKeyReceipt::of(&meta, installed.digest().to_owned());
                rec.details.adopt.pending_hub_copies.remove(key);
                return Ok(receipt);
            }
            if receipt_owned {
                // Записанная нами старая копия: заменяется только после проверки
                // подтверждения. Родитель доверенный, поэтому подменить имя между
                // проверкой и удалением некому.
                std::fs::remove_file(dst)?;
            } else {
                return Err(CtlError::Other(format!(
                    "{}_unsafe: {} already exists but this installation has no record of creating it; move it aside by hand after checking it",
                    code,
                    dst.display()
                )));
            }
        }
        // Недописанный временный файл прошлой попытки убирается только при совпадении
        // с записанным inode; чужое имя с тем же шаблоном остаётся.
        if let Some(intent) = pending.as_ref()
            && intent.path == dst
        {
            match std::fs::symlink_metadata(&intent.temp) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
                Ok(_) => {
                    let (meta, _) =
                        crate::cloud_key::read_installed_named(&intent.temp, label, None, code)?;
                    if intent.matches_temp(&meta) {
                        std::fs::remove_file(&intent.temp)?;
                    } else {
                        return Err(CtlError::Other(format!(
                            "{}_unsafe: {} is occupied by a different file; adopt does not replace it",
                            code,
                            intent.temp.display()
                        )));
                    }
                }
            }
        }

        let name = dst
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("secret");
        let temp = parent.join(format!(".{name}.{}.tmp", Uuid::now_v7()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        // Намерение записывается до первых байт секрета: пустой или недописанный
        // временный файл уже можно опознать по inode после потери процесса.
        let meta = file.metadata()?;
        let intent = StagedSecretIntent {
            path: dst.to_path_buf(),
            temp: temp.clone(),
            device: {
                use std::os::unix::fs::MetadataExt as _;
                meta.dev()
            },
            inode: {
                use std::os::unix::fs::MetadataExt as _;
                meta.ino()
            },
            size: bytes.len() as u64,
            sha256: digest.to_owned(),
            uid: owner_uid,
            gid: owner_gid,
            mode,
        };
        rec.details
            .adopt
            .pending_hub_copies
            .insert(key.to_owned(), intent.clone());
        self.checkpoint(rec)?;
        let mut write = || -> Result<(), CtlError> {
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        };
        if let Err(err) = write() {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
        drop(file);
        // Владелец, права и содержимое проверяются до публикации имени.
        if let Err(err) = install::chown(
            self.runner,
            &format!("{owner_uid}:{owner_gid}"),
            std::slice::from_ref(&temp),
        )
        .await
        {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
        if let Err(err) = fs::set_permissions(&temp, fs::Permissions::from_mode(mode)) {
            let _ = fs::remove_file(&temp);
            return Err(err.into());
        }
        let (uid, gid, actual_mode) = match self.stat_uid_gid_mode(&temp).await {
            Ok(stat) => stat,
            Err(err) => {
                let _ = fs::remove_file(&temp);
                return Err(err);
            }
        };
        if uid != owner_uid || gid != owner_gid || actual_mode & 0o777 != mode {
            let _ = fs::remove_file(&temp);
            return Err(CtlError::Other(format!(
                "{}_unsafe: {} is uid {uid} gid {gid} mode {actual_mode:o}, not uid {owner_uid} gid {owner_gid} mode {mode:o}; the hub could not read it",
                code,
                temp.display()
            )));
        }
        let (meta, installed) =
            match crate::cloud_key::read_installed_named(&temp, label, None, code) {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    let _ = fs::remove_file(&temp);
                    return Err(err);
                }
            };
        if !intent.matches(&meta, installed.digest()) {
            let _ = fs::remove_file(&temp);
            return Err(CtlError::Other(format!(
                "{}_unsafe: {} changed while it was being prepared; adopt does not publish it",
                code,
                temp.display()
            )));
        }
        match renameat_with(CWD, &temp, CWD, dst, RenameFlags::NOREPLACE) {
            Ok(()) => {
                fs::File::open(parent)?.sync_all()?;
            }
            Err(rustix::io::Errno::EXIST) => {
                let _ = fs::remove_file(&temp);
                rec.details.adopt.pending_hub_copies.remove(key);
                self.checkpoint(rec)?;
                return Err(CtlError::Other(format!(
                    "{}_unsafe: {} appeared while adopt was writing it; adopt does not replace it",
                    code,
                    dst.display()
                )));
            }
            Err(err) => {
                let _ = fs::remove_file(&temp);
                return Err(CtlError::Other(format!(
                    "{}_unsafe: {}: {err}",
                    code,
                    dst.display()
                )));
            }
        }
        let (meta, installed) = crate::cloud_key::read_installed_named(dst, label, None, code)?;
        let (uid, gid, actual_mode) = self.stat_uid_gid_mode(dst).await?;
        if !intent.matches(&meta, installed.digest())
            || uid != owner_uid
            || gid != owner_gid
            || actual_mode & 0o777 != mode
        {
            return Err(CtlError::Other(format!(
                "{}_unsafe: {} has unexpected identity or bytes after publication; it is left for inspection",
                code,
                dst.display()
            )));
        }
        let receipt = CloudKeyReceipt::of(&meta, installed.digest().to_owned());
        rec.details.adopt.pending_hub_copies.remove(key);
        Ok(receipt)
    }

    async fn stage_notify_token(
        &self,
        rec: &mut OpRecord,
        token: &native::CloudKey,
    ) -> Result<(), CtlError> {
        let receipt = self.notify_token_receipt(rec).cloned();
        let receipt = self
            .stage_hub_copy(
                rec,
                "notify_token_destination",
                &self.layout.notify_token(),
                &self.layout.hub_etc(),
                token.bytes(),
                token.digest(),
                receipt,
                "notify token copy",
                "notify_token_destination",
                0,
                self.state.hub_gid,
                0o640,
            )
            .await?;
        rec.details.adopt.notify_token_receipt = Some(receipt);
        self.checkpoint(rec)
    }

    async fn stage_model_benchmarks_key(
        &self,
        rec: &mut OpRecord,
        key: &native::CloudKey,
    ) -> Result<(), CtlError> {
        let created = crate::cloud_key::ensure_storage_at(
            self.layout,
            &self.layout.model_benchmarks_key_dir(),
            "model_benchmarks_key_dir",
        )?;
        if created || self.state.model_benchmarks_key_dir_created {
            rec.details.adopt.model_benchmarks_key_dir_created = true;
        }
        let receipt = self.model_benchmarks_key_receipt(rec).cloned();
        let receipt = self
            .stage_hub_copy(
                rec,
                "model_benchmarks_key_destination",
                &self.layout.model_benchmarks_key(),
                &self.layout.model_benchmarks_key_dir(),
                key.bytes(),
                key.digest(),
                receipt,
                "model benchmarks key copy",
                "model_benchmarks_key_destination",
                self.state.hub_uid,
                self.state.hub_gid,
                0o400,
            )
            .await?;
        rec.details.adopt.model_benchmarks_key_receipt = Some(receipt);
        self.checkpoint(rec)
    }

    /// Проверяет, что на месте уже опубликованного имени лежит именно файл из
    /// записанного намерения и что служба хаба прочитает его под своим uid/gid.
    async fn owned_staged_file(
        &self,
        dst: &Path,
        intent: &StagedSecretIntent,
        label: &str,
        code: &str,
    ) -> Result<bool, CtlError> {
        let (meta, key) = crate::cloud_key::read_installed_named(dst, label, None, code)?;
        if !intent.matches(&meta, key.digest()) {
            return Ok(false);
        }
        let (uid, gid, mode) = self.stat_uid_gid_mode(dst).await?;
        Ok((uid, gid, mode & 0o777) == (intent.uid, intent.gid, intent.mode))
    }

    /// Убирает покинутую копию только при совпадении с подтверждением создания.
    /// Каталог не удаляется рекурсивно; при любом сомнении файл остаётся с ручным
    /// шагом. `true` — подтверждения можно очистить.
    #[allow(clippy::too_many_arguments)]
    /// Убирает недописанный временный файл только при совпадении с намерением.
    fn retire_staged_temp(
        &self,
        intent: &StagedSecretIntent,
        label: &str,
        code: &str,
        warnings: &mut Vec<String>,
    ) -> Result<bool, CtlError> {
        match std::fs::symlink_metadata(&intent.temp) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(err) => {
                warnings.push(format!(
                    "the {label} temporary file {} was left in place: {err}; inspect it by hand",
                    intent.temp.display()
                ));
                return Ok(false);
            }
            Ok(_) => {}
        }
        match crate::cloud_key::read_installed_named(&intent.temp, label, None, code) {
            Ok((meta, _)) if intent.matches_temp(&meta) => {
                match std::fs::remove_file(&intent.temp) {
                    Ok(()) => Ok(true),
                    Err(err) => {
                        warnings.push(format!(
                            "the {label} temporary file {} was left in place: {err}; inspect it by hand",
                            intent.temp.display()
                        ));
                        Ok(false)
                    }
                }
            }
            Ok(_) => {
                warnings.push(format!(
                    "the {label} temporary file {} was left in place: it does not match the recorded intent; inspect it by hand",
                    intent.temp.display()
                ));
                Ok(false)
            }
            Err(err) => {
                warnings.push(format!(
                    "the {label} temporary file {} was left in place: {err}; inspect it by hand",
                    intent.temp.display()
                ));
                Ok(false)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn retire_hub_copy(
        &self,
        dst: &Path,
        parent: &Path,
        code: &str,
        label: &str,
        receipt: Option<&CloudKeyReceipt>,
        pending: Option<&StagedSecretIntent>,
        warnings: &mut Vec<String>,
    ) -> Result<bool, CtlError> {
        match crate::cloud_key::verify_component_chain(self.layout, parent, code) {
            Ok(false) => return Ok(true),
            Ok(true) => {}
            Err(err) => {
                warnings.push(format!(
                    "the {label} was left in place: {err}; inspect it by hand"
                ));
                return Ok(false);
            }
        }
        let mut temp_clean = true;
        if let Some(intent) = pending {
            temp_clean = self.retire_staged_temp(intent, label, code, warnings)?;
        }
        let meta = match std::fs::symlink_metadata(dst) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(temp_clean),
            Err(err) => return Err(err.into()),
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                warnings.push(format!(
                    "the {label} {} was left in place: it is not a plain file; remove it by hand after checking it is not in use",
                    dst.display()
                ));
                return Ok(false);
            }
            Ok(meta) => meta,
        };
        let mut owned = false;
        let mut receipt_error = None;
        if let Some(receipt) = receipt {
            match crate::cloud_key::read_verified(dst, receipt, label) {
                Ok(Some((_, actual))) if receipt.matches(&meta, actual.digest()) => owned = true,
                Ok(Some(_)) => owned = true,
                Ok(None) => {}
                Err(err) => receipt_error = Some(err.to_string()),
            }
        }
        if !owned
            && let Some(intent) = pending
            && intent.path == dst
        {
            match crate::cloud_key::read_installed_named(dst, label, None, code) {
                Ok((actual_meta, actual)) if intent.matches(&actual_meta, actual.digest()) => {
                    owned = true;
                }
                Ok(_) => {}
                Err(err) => receipt_error = Some(err.to_string()),
            }
        }
        if !owned {
            warnings.push(match receipt_error {
                Some(err) => format!(
                    "the {label} {} was left in place: neither the receipt nor the recorded intent matches it ({err}); inspect it by hand",
                    dst.display()
                ),
                None => format!(
                    "the {label} {} was left in place: there is no matching recorded creation for it; remove it by hand after checking it is not in use",
                    dst.display()
                ),
            });
            return Ok(false);
        }
        match std::fs::remove_file(dst) {
            Ok(()) => Ok(temp_clean),
            Err(err) => {
                warnings.push(format!(
                    "the {label} {} was left in place: it could not be removed ({err}); remove it by hand",
                    dst.display()
                ));
                Ok(false)
            }
        }
    }

    /// Убирает покинутую копию ключа Gotify только при совпадении с подтверждением
    /// создания. Каталог не удаляется рекурсивно; при любом сомнении файл остаётся с
    /// ручным шагом.
    fn retire_notify_token(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let receipt = self.notify_token_receipt(rec).cloned();
        let pending = rec
            .details
            .adopt
            .pending_hub_copies
            .get("notify_token_destination")
            .cloned();
        let clear = self.retire_hub_copy(
            &self.layout.notify_token(),
            &self.layout.hub_etc(),
            "notify_token_destination",
            "notify token copy",
            receipt.as_ref(),
            pending.as_ref(),
            &mut rec.details.warnings,
        )?;
        if clear {
            self.clear_notify_token_receipts(rec)?;
        }
        Ok(())
    }

    fn retire_model_benchmarks_key(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let receipt = self.model_benchmarks_key_receipt(rec).cloned();
        let pending = rec
            .details
            .adopt
            .pending_hub_copies
            .get("model_benchmarks_key_destination")
            .cloned();
        let clear = self.retire_hub_copy(
            &self.layout.model_benchmarks_key(),
            &self.layout.model_benchmarks_key_dir(),
            "model_benchmarks_key_destination",
            "model benchmarks key copy",
            receipt.as_ref(),
            pending.as_ref(),
            &mut rec.details.warnings,
        )?;
        if clear {
            self.clear_model_benchmarks_key_receipts(rec)?;
        }
        Ok(())
    }

    fn cloud_key_receipt<'a>(&'a self, rec: &'a OpRecord) -> Option<&'a CloudKeyReceipt> {
        rec.details
            .adopt
            .cloud_key_receipt
            .as_ref()
            .or(self.state.cloud_key_receipt.as_ref())
    }

    /// Переносит подтверждение и факт создания каталога, записанные при перезаписи перед
    /// окном, в install.toml: иначе следующая очистка сравнивала бы файл со старым inode.
    fn persist_cloud_key_storage(&self, rec: &OpRecord) -> Result<(), CtlError> {
        let Some(mut state) = InstallState::load(self.layout)? else {
            return Ok(());
        };
        let receipt = rec.details.adopt.cloud_key_receipt.clone();
        let dir_created = rec.details.adopt.cloud_key_dir_created;
        if state.cloud_key_receipt == receipt && state.cloud_key_dir_created == dir_created {
            return Ok(());
        }
        state.cloud_key_receipt = receipt;
        state.cloud_key_dir_created = dir_created;
        state.save(self.layout)
    }

    /// Подтверждённое отсутствие или успешное удаление: очищает оба persisted-подтверждения
    /// и сообщает ошибку записи, а не выдаёт её за успех.
    fn clear_cloud_key_receipts(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        rec.details.adopt.cloud_key_receipt = None;
        self.checkpoint(rec)?;
        let Some(mut state) = InstallState::load(self.layout)? else {
            return Ok(());
        };
        if state.cloud_key_receipt.is_some() {
            state.cloud_key_receipt = None;
            state.save(self.layout)?;
        }
        Ok(())
    }

    /// Копия ключа облачных раннеров: точные байты проверенного снимка, только
    /// владельцу-хабу (`0400`) и в закрытом каталоге установщика. Существующий файл
    /// перезаписывается только при совпадении с записанным подтверждением создания.
    async fn stage_cloud_key(
        &self,
        rec: &mut OpRecord,
        key: &native::CloudKey,
    ) -> Result<(), CtlError> {
        let created = crate::cloud_key::ensure_storage(self.layout)?;
        if created || self.state.cloud_key_dir_created {
            rec.details.adopt.cloud_key_dir_created = true;
        }
        let dst = self.layout.cloud_key();
        let exists = match std::fs::symlink_metadata(&dst) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(err.into()),
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(CtlError::Other(format!(
                    "cloud_key_destination_unsafe: {} is not a plain file; adopt does not replace it",
                    dst.display()
                )));
            }
            Ok(_) => true,
        };
        if exists {
            let Some(receipt) = self.cloud_key_receipt(rec).cloned() else {
                return Err(CtlError::Other(format!(
                    "cloud_key_destination_unsafe: {} already exists but this installation has no record of creating it; move it aside by hand after checking it",
                    dst.display()
                )));
            };
            match crate::cloud_key::read_verified(&dst, &receipt, "cloud key copy")? {
                Some((_, actual)) if actual.digest() == key.digest() => {
                    // Новый запрос мог не иметь подтверждения в своей записи: переносим
                    // совпавшее persisted-подтверждение до сохранения install.toml.
                    rec.details.adopt.cloud_key_receipt = Some(receipt);
                    self.checkpoint(rec)?;
                    return Ok(());
                }
                Some(_) => {}
                None => {}
            }
        }
        fsx::write_atomic_mode(&dst, key.bytes(), 0o400)?;
        // Числовые uid/gid из состояния установки: имена не используются. Сбой chown
        // оставляет файл без подтверждения; повтор потребует ручной проверки.
        install::chown(
            self.runner,
            &format!("{}:{}", self.state.hub_uid, self.state.hub_gid),
            std::slice::from_ref(&dst),
        )
        .await?;
        let (meta, installed) = crate::cloud_key::read_installed(&dst, "cloud key copy", None)?;
        if installed.digest() != key.digest() {
            return Err(CtlError::Other(format!(
                "cloud_key_destination_unsafe: {} contains unexpected bytes after the write",
                dst.display()
            )));
        }
        rec.details.adopt.cloud_key_receipt =
            Some(CloudKeyReceipt::of(&meta, installed.digest().to_owned()));
        self.checkpoint(rec)
    }

    /// Убирает покинутую копию только при совпадении с записанным подтверждением
    /// создания. Путь, похожие права или свежесобранное состояние доказательством не
    /// считаются; при любом сомнении файл остаётся с ручным шагом.
    fn retire_cloud_key(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let dst = self.layout.cloud_key();
        let leaf = match crate::cloud_key::verify_storage(self.layout) {
            Ok(leaf) => leaf,
            Err(err) => {
                rec.details.warnings.push(format!(
                    "the cloud key copy {} was left in place: {err}; inspect it by hand",
                    dst.display()
                ));
                return Ok(());
            }
        };
        if !leaf {
            return self.clear_cloud_key_receipts(rec);
        }
        let meta = match std::fs::symlink_metadata(&dst) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return self.clear_cloud_key_receipts(rec);
            }
            Err(err) => return Err(err.into()),
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                rec.details.warnings.push(format!(
                    "the cloud key copy {} was left in place: it is not a plain file; remove it by hand after checking it is not in use",
                    dst.display()
                ));
                return Ok(());
            }
            Ok(meta) => meta,
        };
        let Some(receipt) = self.cloud_key_receipt(rec).cloned() else {
            rec.details.warnings.push(format!(
                "the cloud key copy {} was left in place: there is no recorded creation for it; remove it by hand after checking it is not in use",
                dst.display()
            ));
            return Ok(());
        };
        match crate::cloud_key::read_verified(&dst, &receipt, "cloud key copy") {
            Ok(Some((_, actual))) if receipt.matches(&meta, actual.digest()) => {}
            Ok(Some(_)) => {
                rec.details.warnings.push(format!(
                    "the cloud key copy {} was left in place: it changed while being checked; inspect it by hand",
                    dst.display()
                ));
                return Ok(());
            }
            Ok(None) => return self.clear_cloud_key_receipts(rec),
            Err(err) => {
                rec.details.warnings.push(format!(
                    "the cloud key copy {} was left in place: {err}; inspect it by hand",
                    dst.display()
                ));
                return Ok(());
            }
        }
        match std::fs::remove_file(&dst) {
            Ok(()) => self.clear_cloud_key_receipts(rec),
            Err(err) => {
                rec.details.warnings.push(format!(
                    "the cloud key copy {} was left in place: it could not be removed ({err}); remove it by hand",
                    dst.display()
                ));
                self.checkpoint(rec)
            }
        }
    }
}

/// Пути, принятые от нативной установки: `--purge` их никогда не удаляет.
pub fn adopted_paths(layout: &Layout, native: &NativeInstall) -> Vec<PathBuf> {
    let mut paths = vec![
        layout.root.join("opt/canterlot"),
        native.config.clone(),
        native.db_url_file.clone(),
        native.proxy_secret.clone(),
        native.tls.cert.clone(),
        native.tls.key.clone(),
        native.manifest.clone(),
        native.attachments.clone(),
    ];
    if let Some(dir) = native.geoip.parent() {
        paths.push(dir.to_path_buf());
    }
    for optional in [
        native.tls.ca_cert.as_ref(),
        native.tls.ca_key.as_ref(),
        native.notify_token.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        paths.push(optional.clone());
    }
    if let Some(key) = &native.cloud_key {
        paths.push(key.path().to_path_buf());
    }
    if let Some(path) = &native.model_benchmarks_key {
        paths.push(path.clone());
    }
    if let Some(socket) = &native.speech_socket {
        paths.push(socket.clone());
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Версия из вывода `clap --version` («canterlot-hub 1.71.0»).
fn parse_native_version(text: &str) -> Option<Version> {
    text.split_whitespace()
        .last()
        .and_then(|last| Version::parse(last).ok())
}

fn staged_file<'a>(staged: &'a Staged, name: &str) -> Result<&'a Path, CtlError> {
    staged
        .files
        .get(name)
        .map(PathBuf::as_path)
        .ok_or_else(|| CtlError::AssetMissing(name.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_check_is_noninteractive_and_clears_libpq_environment() {
        let db = native::DbUrl {
            database: "canterlot".into(),
            host: Some("/var/run/postgresql".into()),
            password: None,
            port: 5432,
        };
        let c = native_source_psql("canterlot", &db, SOURCE_LOCATION_SQL);
        let has = |needle: &[&str]| {
            c.args
                .windows(needle.len())
                .any(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
        };
        assert!(has(&["-w"]), "{:?}", c.args);
        assert!(has(&["-X"]), "{:?}", c.args);
        assert!(has(&["env", "-i"]), "{:?}", c.args);
        assert!(c.args.iter().any(|a| a == "PGPASSFILE=/dev/null"));
        assert!(c.args.iter().any(|a| a.starts_with("PGCONNECT_TIMEOUT=")));
        assert!(c.args.iter().any(|a| a.starts_with("PGOPTIONS=")));
        assert!(has(&["-h", "/var/run/postgresql"]), "{:?}", c.args);
        // Окружение не может подменить ни пароль, ни сервис, ни файл паролей.
        assert!(!c.args.iter().any(|a| a.starts_with("PGPASSWORD=")));
        assert!(!c.args.iter().any(|a| a.starts_with("PGSERVICE")));
    }

    #[test]
    fn native_version_is_read_from_clap_output() {
        assert_eq!(
            parse_native_version("canterlot-hub 1.71.0\n").map(|v| v.to_string()),
            Some("1.71.0".into())
        );
        assert!(parse_native_version("canterlot-hub").is_none());
    }

    #[test]
    fn adopted_paths_cover_the_native_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let native = native_for_test(root);
        let paths = adopted_paths(&Layout::new(root.to_path_buf(), None), &native);
        assert!(paths.contains(&root.join("opt/canterlot")));
        assert!(paths.contains(&root.join("etc/canterlot/hub.toml")));
        assert!(paths.contains(&root.join("etc/canterlot/attachments")));
    }

    fn native_for_test(root: &Path) -> NativeInstall {
        let dir = root.join("etc/canterlot");
        for sub in ["attachments", "geoip", "tls", "manifest"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        fs::write(
            dir.join("db.url"),
            "postgres://canterlot:pw@127.0.0.1/canterlot",
        )
        .unwrap();
        fs::write(dir.join("proxy.secret"), "s").unwrap();
        fs::write(dir.join("hub.toml"), "").unwrap();
        fs::write(dir.join("geoip/db.mmdb"), "").unwrap();
        let ca = crate::tls::new_ca().unwrap();
        let (cert, key) = crate::tls::issue_hub_cert(
            &ca,
            &crate::tls::hub_names(&["hub.example.internal".into()]),
        )
        .unwrap();
        fs::write(dir.join("tls/hub.crt"), cert).unwrap();
        fs::write(dir.join("tls/hub.key"), key).unwrap();
        fs::write(dir.join("tls/ca.crt"), &ca.cert_pem).unwrap();
        fs::write(
            dir.join("manifest/installation.toml"),
            "installation_id = \"00000000-0000-7000-8000-000000000001\"\nrestore_generation = \"00000000-0000-7000-8000-000000000002\"\nrestore_in_progress = false\n",
        )
        .unwrap();
        NativeInstall {
            config: dir.join("hub.toml"),
            doc: toml::Table::new(),
            db_url_file: dir.join("db.url"),
            db: native::DbUrl {
                database: "canterlot".into(),
                host: None,
                password: Some("pw".into()),
                port: 5432,
            },
            proxy_secret: dir.join("proxy.secret"),
            tls: native::Tls {
                cert: dir.join("tls/hub.crt"),
                key: dir.join("tls/hub.key"),
                ca_cert: Some(dir.join("tls/ca.crt")),
                ca_key: None,
            },
            manifest: dir.join("manifest/installation.toml"),
            attachments: dir.join("attachments"),
            geoip: dir.join("geoip/db.mmdb"),
            notify_token: None,
            notify_token_snapshot: None,
            cloud_key: None,
            model_benchmarks_key: None,
            model_benchmarks_key_snapshot: None,
            speech_socket: None,
            origin: "https://chat.example.com".into(),
            rp_id: None,
            grpc: native::Endpoint {
                text: "hub.example.internal:7443".into(),
                port: 7443,
            },
            grpc_listen_ip: "192.0.2.10".parse().unwrap(),
            grpc_listen_port: 7443,
            http_listen_ip: Some("192.0.2.10".parse().unwrap()),
            front_ip: "192.0.2.20".parse().unwrap(),
            owner_login: "owner".into(),
            hub_names: vec!["hub.example.internal".into()],
        }
    }
    fn psql_at(
        host: &str,
        port: u16,
        user: &str,
        database: &str,
        password: Option<&str>,
        sql: &str,
    ) -> Result<String, String> {
        use std::{
            io::Write as _,
            process::{Command, Stdio},
        };
        let mut command = Command::new("psql");
        command
            .args([
                "-h",
                host,
                "-p",
                &port.to_string(),
                "-U",
                user,
                "-d",
                database,
                "-w",
                "-X",
                "-v",
                "ON_ERROR_STOP=1",
                "-q",
                "-t",
                "-A",
                "-F",
                "|",
            ])
            .env("PGPASSFILE", "/dev/null");
        if let Some(password) = password {
            command.env("PGPASSWORD", password);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| err.to_string())?;
        child
            .stdin
            .take()
            .ok_or_else(|| "psql stdin".to_string())?
            .write_all(sql.as_bytes())
            .map_err(|err| err.to_string())?;
        let out = child.wait_with_output().map_err(|err| err.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// На выделенной тестовой PostgreSQL 18 роль `pg_database_owner` (не
    /// суперпользователь) читает физическое тождество так же, как привилегированное
    /// соединение. Только чтение: транзакция `READ ONLY` и `SET LOCAL ROLE`, без DDL.
    /// Запуск включается лишь выделенным тестовым портом, а не произвольным DATABASE_URL.
    #[test]
    fn source_location_query_works_for_the_database_owner_role() {
        let Ok(port) = std::env::var("CANTERLOT_TEST_PG_PORT") else {
            return;
        };
        let port = port
            .parse::<u16>()
            .expect("CANTERLOT_TEST_PG_PORT must be a port number");
        let database_url = std::env::var("DATABASE_URL")
            .expect("the dedicated test PostgreSQL needs DATABASE_URL");
        let url = url::Url::parse(&database_url).expect("DATABASE_URL must be a URL");
        let host = url
            .host_str()
            .expect("the dedicated test PostgreSQL URL must name a host");
        let base = url.path().trim_start_matches('/');
        assert!(
            url.port() == Some(port)
                && matches!(host, "127.0.0.1" | "localhost" | "::1")
                && base == "canterlot"
                && url.username() == "canterlot",
            "DATABASE_URL must name the dedicated local canterlot fixture"
        );
        assert!(
            std::process::Command::new("psql")
                .arg("--version")
                .output()
                .is_ok(),
            "psql is required by the dedicated PostgreSQL fixture test"
        );
        let password = url.password().map(|password| {
            percent_encoding::percent_decode_str(password)
                .decode_utf8_lossy()
                .into_owned()
        });
        let ordinary = psql_at(
            host,
            port,
            "canterlot",
            base,
            password.as_deref(),
            &format!(
                "begin read only;\nset local role pg_database_owner;\n{SOURCE_LOCATION_SQL}rollback;\n"
            ),
        )
        .expect("the database owner role must read the physical identity");
        let privileged = psql_at(
            host,
            port,
            "canterlot",
            base,
            password.as_deref(),
            SOURCE_LOCATION_SQL,
        )
        .expect("the privileged identity query must work");
        assert_eq!(
            ordinary, privileged,
            "the same physical database is reported"
        );
        let role = psql_at(
            host,
            port,
            "canterlot",
            base,
            password.as_deref(),
            "begin read only;\nset local role pg_database_owner;\nselect current_user, (select rolsuper from pg_roles where rolname = current_user);\nrollback;\n",
        )
        .expect("the database owner role must be readable");
        assert_eq!(role, "pg_database_owner|f");
        let (system, oid) = parse_source_location(&ordinary).unwrap();
        assert!(!system.is_empty());
        assert!(oid > 0);
    }
}
