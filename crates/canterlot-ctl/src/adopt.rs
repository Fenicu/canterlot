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
    fmt, fs,
    path::{Path, PathBuf},
};

use canterlot_dbtools::DumpTools;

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
    release::{self, ReleaseSource, Staged},
    render::{self, EXTERNAL_BACKEND_PORT},
    runner::{Cmd, Runner},
    stack::{cmd, compose, psql, run_ok, stdout},
    state::{self, Components, InstallState},
    web,
};

const GIB: u64 = 1 << 30;
/// Нативный юнит хаба и служба PostgreSQL в раскладке пилота.
const NATIVE_HUB_UNIT: &str = "canterlot-hub";
const NATIVE_PG_UNIT: &str = "postgresql";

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
            None => writeln!(
                f,
                "The adopt is at phase {} (operation {}).",
                rec.phase, rec.id
            )?,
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
    // Отказы, которым не нужна запись, называются до чтения нативной конфигурации.
    if unfinished.is_none() {
        match args.phase {
            AdoptPhase::Admit => {
                return Err(CtlError::Other(
                    "no_adopt: no adopt operation is in progress; nothing to admit".into(),
                ));
            }
            AdoptPhase::Abort if last_adopt(&ops_dir)? == Some(OpResult::Done) => {
                return Err(CtlError::ForwardOnly);
            }
            AdoptPhase::Abort => {
                return Err(CtlError::Other(
                    "no_adopt: no adopt operation is in progress; nothing to abort".into(),
                ));
            }
            _ => {}
        }
        if last_adopt(&ops_dir)? == Some(OpResult::Done) {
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
        Some(native::read(layout)?)
    } else {
        native::read(layout).ok()
    };
    let state = match InstallState::load(layout)? {
        Some(existing) => existing,
        None => match &native {
            Some(native) => state_from_native(layout, native),
            None => return Err(CtlError::AdoptNoNative),
        },
    };
    let job = Job {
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
            match args.phase {
                AdoptPhase::Abort => job.abort(&mut rec).await?,
                AdoptPhase::Admit => job.admit_phase(&mut rec).await?,
                AdoptPhase::Prepare | AdoptPhase::Run | AdoptPhase::Switch => {
                    job.check_fingerprint(&rec)?;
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
            job.drive(&mut rec, args.phase).await?;
            Ok(job.report(rec))
        }
    }
}

fn last_adopt(dir: &Path) -> Result<Option<OpResult>, CtlError> {
    Ok(ops::latest(dir)?
        .filter(|rec| rec.kind == OpKind::Adopt)
        .and_then(|rec| rec.result))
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

fn next_steps(layout: &Layout, rec: &OpRecord) -> Vec<String> {
    if rec.phase != "awaiting_admit" {
        return Vec::new();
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

/// Собирает состояние установщика из нативной конфигурации.
fn state_from_native(layout: &Layout, native: &NativeInstall) -> InstallState {
    let speech_socket = native
        .speech_socket
        .clone()
        .filter(|socket| socket.parent().is_some_and(Path::is_dir));
    let speech_gid = speech_socket.as_ref().and_then(|socket| {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(socket)
            .or_else(|_| fs::metadata(socket.parent().unwrap_or(Path::new("/"))))
            .ok()
            .map(|meta| meta.gid())
    });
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
        front_ip: Some(native.front_ip),
        owner_login: Some(native.owner_login.clone()),
        hub_names: native.hub_names.clone(),
        worker_user: None,
        worker_home: None,
        speech_socket,
        speech_gid,
        attachments_dir: Some(native.attachments.clone()),
        geoip_dir: native.geoip.parent().map(Path::to_path_buf),
        notify_token_file: native.notify_token.clone(),
        manifest_dir: Some(layout.manifest_dir()),
        hub_uid: render::HUB_UID,
        hub_gid: render::HUB_GID,
        created_paths: Vec::new(),
        adopted_paths: Vec::new(),
    }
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
        if let Some(bin) = native_binary(self.layout) {
            let out = self
                .runner
                .run(cmd(&bin.display().to_string(), &["--version"]))
                .await;
            if let Ok(out) = out
                && out.status == 0
                && let Some(version) = parse_native_version(&stdout(&out))
            {
                return Ok(version);
            }
        }
        release::resolve(self.src, None).await
    }

    fn target(&self, rec: &OpRecord) -> Result<Version, CtlError> {
        rec.target
            .clone()
            .ok_or_else(|| CtlError::Other("adopt record without a target version".into()))
    }

    async fn drive(&self, rec: &mut OpRecord, phase: AdoptPhase) -> Result<(), CtlError> {
        // Подготовка уже записана: команда только подтверждает это, окно — отдельным шагом.
        if phase == AdoptPhase::Prepare && !matches!(rec.phase.as_str(), "begin" | "prepare") {
            return Ok(());
        }
        loop {
            match rec.phase.as_str() {
                "begin" | "prepare" => {
                    self.prepare(rec).await?;
                    if phase == AdoptPhase::Prepare {
                        return Ok(());
                    }
                }
                "fence" => self.fence(rec).await?,
                "dump" => self.dump(rec).await?,
                "postgres" => self.compose_postgres(rec).await?,
                "restore" => self.restore(rec).await?,
                "identity" => self.verify_identity(rec).await?,
                "recreate" => self.recreate(rec).await?,
                "probe" => self.probe(rec).await?,
                "switchback" => self.switchback(rec).await?,
                "awaiting_admit" | "done" => return Ok(()),
                other => {
                    return Err(self.ambiguous(
                        rec,
                        vec![format!(
                            "unknown phase {other}; inspect {} and the stack and finish by hand",
                            self.ops_dir.join(format!("{}.json", rec.id)).display()
                        )],
                    ));
                }
            }
        }
    }

    // ---- окно ----------------------------------------------------------------------

    fn source_identity(&self, rec: &OpRecord) -> Result<DbIdentity, CtlError> {
        rec.details.adopt.source_identity.clone().ok_or_else(|| {
            self.ambiguous_err(rec, "the record holds no identity of the native database")
        })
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
    /// снимается. Стек compose останавливается, если он успел подняться.
    async fn to_native(&self, rec: &mut OpRecord, reason: String) -> Result<(), CtlError> {
        let _ = run_ok(self.runner, "compose down", compose(self.layout, &["down"])).await;
        let _ = run_ok(
            self.runner,
            "systemctl start postgresql",
            cmd("systemctl", &["start", NATIVE_PG_UNIT]),
        )
        .await;
        let _ = run_ok(
            self.runner,
            "systemctl start canterlot-hub",
            cmd("systemctl", &["start", NATIVE_HUB_UNIT]),
        )
        .await;
        let _ = web::clear_maintenance(self.layout);
        rec.traffic = Traffic::Admitted;
        self.finish(rec, OpResult::FailedBeforeChange { reason })
    }

    async fn fence(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let source = self.source_identity(rec)?;
        rec.traffic = Traffic::Fenced;
        self.checkpoint(rec)?;
        let result = async {
            web::set_maintenance(self.layout)?;
            self.stop_native_hub().await?;
            self.wait_native_idle().await?;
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

    async fn dump(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        let target = self.target(rec)?;
        if rec.dump.is_none() {
            let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
            rec.dump = Some(
                self.layout
                    .backups()
                    .join(format!("adopt-native-{target}-{stamp}.dump")),
            );
            self.checkpoint(rec)?;
        }
        let path = rec.dump.clone().unwrap_or_default();
        let source = self.source_identity(rec)?;
        let result = async {
            // Остановка повторяется: после перезагрузки юнит мог подняться сам.
            self.stop_native_hub().await?;
            self.wait_native_idle().await?;
            let got = identity::db_identity_cmd(
                self.runner,
                "native psql identity",
                native_psql(LIVE_DB, identity::IDENTITY_SQL),
            )
            .await?;
            check_identity(&source, &got)?;
            let tools = NativeDump {
                runner: self.runner,
            };
            if path.is_file() {
                // Дамп уже дописан в прошлом запуске: только проверка.
                canterlot_dbtools::verify(&tools, &path).await
            } else {
                canterlot_dbtools::dump_verified(&tools, &path).await
            }
        }
        .await;
        match result {
            Ok(()) => self.advance(rec, "postgres"),
            Err(err) => {
                if !path.is_file() {
                    rec.dump = None;
                }
                self.to_native(rec, format!("dump failed: {err}")).await
            }
        }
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
        let Some(dump) = rec.dump.clone().filter(|dump| dump.is_file()) else {
            return Err(self.ambiguous_err(rec, "the record names no verified dump"));
        };
        let Some(compose_id) = rec.details.adopt.compose_system_identifier.clone() else {
            return Err(self.ambiguous_err(rec, "the compose cluster identity is not recorded"));
        };
        let source = self.source_identity(rec)?;
        let restore = crate::db::ScratchDb::restore(&rec.id)?;
        let failed = crate::db::ScratchDb::failed(&rec.id)?;
        rec.details.restore_db = Some(restore.as_str().to_owned());
        rec.details.failed_db = Some(failed.as_str().to_owned());
        let marker = self.restore_marker(rec);
        self.checkpoint(rec)?;
        let password = self
            .native
            .as_ref()
            .map(|native| native.db.password.clone())
            .ok_or(CtlError::AdoptNoNative)?;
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
                // Сбой после обмена до маркера: живая база уже перенесённая.
                return fsx::write_atomic_mode(&marker, b"restored\n", 0o644);
            }
            if oids.contains_key(restore.as_str()) {
                // Остаток прерванного восстановления: принимается только полная копия.
                if self.verify_restored(&restore, &source, rec).await.is_ok() {
                    db::swap(self.runner, self.layout, &restore, &failed).await?;
                    fsx::write_atomic_mode(&marker, b"restored\n", 0o644)?;
                    let _ = db::drop_scratch(self.runner, self.layout, &failed).await;
                    return Ok(());
                }
                db::drop_scratch(self.runner, self.layout, &restore).await?;
            }
            // Живая база в кластере compose создана этой операцией и пуста.
            let oids = db::oids(self.runner, self.layout, &[LIVE_DB]).await?;
            if !oids.contains_key(LIVE_DB) {
                run_ok(
                    self.runner,
                    "psql create role",
                    psql(self.layout, "postgres", &install::role_sql(&password)),
                )
                .await?;
            }
            db::create_scratch(self.runner, self.layout, &restore).await?;
            db::restore_into(self.runner, self.layout, &dump, &restore).await?;
            self.verify_restored(&restore, &source, rec).await?;
            db::swap(self.runner, self.layout, &restore, &failed).await?;
            fsx::write_atomic_mode(&marker, b"restored\n", 0o644)?;
            // Пустая оболочка прежней базы больше не нужна; имя проверено типом.
            let _ = db::drop_scratch(self.runner, self.layout, &failed).await;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => self.advance(rec, "identity"),
            Err(err) => self.to_native(rec, format!("restore failed: {err}")).await,
        }
    }

    /// Полнота восстановленной копии: тождество установки, строки миграций и число таблиц
    /// те же, что у нативной базы до переноса.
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
            return Err(self.ambiguous_err(rec, "the moved database identity is not recorded"));
        };
        let result = async {
            run_ok(
                self.runner,
                "compose recreate postgres",
                compose(
                    self.layout,
                    &["up", "-d", "--force-recreate", "--no-deps", "postgres"],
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
                self.compose_fenced(&["up", "-d", "--force-recreate", "--no-deps", "hub"]),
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
            // Нативные юниты включены: abort поднимет ровно их.
            for unit in [NATIVE_PG_UNIT, NATIVE_HUB_UNIT] {
                run_ok(
                    self.runner,
                    "systemctl is-enabled",
                    cmd("systemctl", &["is-enabled", unit]),
                )
                .await?;
            }
            // Нативная база не тронута с фаз fence.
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
                self.finish(
                    rec,
                    OpResult::FailedBeforeChange {
                        reason: err.to_string(),
                    },
                )?;
                Err(err)
            }
        }
    }

    async fn prepare_inner(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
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

        // 2. Каталоги установщика; созданное запоминается для --purge, принятое — нет.
        let mut state = self.state.clone();
        state.adopted_paths = adopted_paths(self.layout, native);
        for (dir, mode) in [
            (self.layout.root.join("etc/canterlot"), 0o755),
            (self.layout.compose_dir(), 0o700),
            (self.layout.caddy_dir(), 0o755),
            (self.layout.hub_etc(), 0o750),
            (self.layout.hub_etc().join("tls"), 0o750),
            (self.layout.manifest_dir(), 0o750),
            (self.layout.pg_data(), 0o700),
            (self.layout.hub_data(), 0o750),
            (self.layout.caddy_data(), 0o700),
            (self.layout.backups(), 0o700),
            (self.layout.root.join("opt/canterlot/hub/releases"), 0o755),
            (self.layout.web_parent().join("releases"), 0o755),
        ] {
            let created = fsx::ensure_dir(&self.layout.root, &dir, mode)?;
            install::remember(self.layout, &mut state, rec, created)?;
        }

        // 3. Секреты и TLS переносятся без изменений; меняется только адрес базы.
        let hub = self.layout.hub_etc();
        copy_identical(&native.proxy_secret, &hub.join("proxy.secret"), 0o640)?;
        fsx::write_atomic_mode(
            &hub.join("db.url"),
            native.db.compose_url()?.as_bytes(),
            0o640,
        )?;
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
        state.save(self.layout)?;

        // 4. Выпуск: бинари хаба, дерево PWA и CSP.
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
        let staged_result = self.stage(rec, &state, &staged, &target);
        if downloaded {
            let _ = fs::remove_dir_all(&staged.dir);
        }
        staged_result?;

        // 5. Собственная утилита на стабильном пути: по ней пойдёт `canterlot update`.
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

        // 6. Тождество нативной базы читается до окна: оно нужно дампу и проверкам.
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
        if rec.details.migrations.is_empty() {
            rec.details.migrations = self.native_migrations().await?;
            rec.details.tables = Some(self.native_table_count().await?);
            self.checkpoint(rec)?;
        }

        // 7. Предпроверки: Docker, место, юниты, мягкий сокет диктовки.
        self.preflight(rec, &state).await?;
        Ok(())
    }

    fn stage(
        &self,
        rec: &OpRecord,
        state: &InstallState,
        staged: &Staged,
        target: &Version,
    ) -> Result<(), CtlError> {
        if &staged.version != target {
            return Err(CtlError::Other(format!(
                "version_mismatch: the release holds {}, the operation targets {target}",
                staged.version
            )));
        }
        let assets = release::asset_names(target);
        let hub = self.layout.hub_release(target);
        web::extract_once(staged_file(staged, &assets.hub)?, &hub.join("bin"))?;
        let csp = fs::read_to_string(staged_file(staged, &assets.csp)?)?;
        let csp = render::csp_for_origin(
            &csp,
            self.native
                .as_ref()
                .map(|n| n.origin.as_str())
                .unwrap_or_default(),
        )?;
        fsx::write_atomic_mode(&hub.join("csp.txt"), csp.as_bytes(), 0o644)?;
        let web_dir = self.layout.web_release(target);
        web::extract_once(staged_file(staged, &assets.web)?, &web_dir)?;

        // Прежние сборки PWA: их неизменяемые чанки открытые вкладки ещё грузят.
        let sources = self.previous_web()?;
        web::merge_chunks(&web_dir, &sources)?;

        fsx::replace_symlink(
            &Path::new("releases").join(target.as_str()),
            &self.layout.hub_current(),
        )?;
        fsx::write_atomic_mode(
            &self.layout.caddy_dir().join("Caddyfile"),
            render::render_caddyfile(state, &csp).as_bytes(),
            0o644,
        )?;
        fsx::write_atomic_mode(
            &self.layout.compose_dir().join("compose.yaml"),
            render::render_compose(state, target).as_bytes(),
            0o600,
        )?;
        fsx::write_atomic_mode(
            &self.layout.compose_dir().join("compose.fenced.yaml"),
            render::render_compose_fenced().as_bytes(),
            0o600,
        )?;
        fsx::replace_symlink(
            &Path::new("releases").join(target.as_str()),
            &self.layout.web_parent().join("build"),
        )?;
        let _ = rec;
        Ok(())
    }

    /// Каталоги старых сборок PWA. Принимается и сам каталог сборки, и каталог версий.
    fn previous_web(&self) -> Result<Vec<PathBuf>, CtlError> {
        let Some(dir) = &self.args.previous_web else {
            return Ok(Vec::new());
        };
        if !dir.is_dir() {
            return Err(CtlError::Other(format!(
                "previous_web_missing: {}",
                dir.display()
            )));
        }
        let mut sources = Vec::new();
        if dir.join("_app/immutable").is_dir() {
            sources.push(dir.clone());
        }
        let mut children: Vec<PathBuf> = fs::read_dir(dir)?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
            .map(|entry| entry.path())
            .filter(|path| path.join("_app/immutable").is_dir())
            .collect();
        children.sort();
        sources.extend(children);
        Ok(sources)
    }

    async fn preflight(&self, rec: &mut OpRecord, state: &InstallState) -> Result<(), CtlError> {
        let docker = self
            .runner
            .run(cmd("docker", &["compose", "version"]))
            .await;
        if !matches!(docker, Ok(ref out) if out.status == 0) {
            return Err(CtlError::DockerMissing);
        }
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

    async fn chown_files(&self, state: &InstallState) -> Result<(), CtlError> {
        let hub = self.layout.hub_etc();
        install::chown(
            self.runner,
            &format!("0:{}", state.hub_gid),
            &[
                hub.clone(),
                hub.join("tls"),
                hub.join("db.url"),
                hub.join("proxy.secret"),
                hub.join("hub.toml"),
                hub.join("tls/hub.crt"),
                hub.join("tls/hub.key"),
            ],
        )
        .await?;
        let mut hub_user = vec![self.layout.manifest_dir(), self.layout.hub_data()];
        hub_user.push(self.layout.hub_data().join("attachments"));
        hub_user.push(self.layout.hub_data().join("geoip"));
        install::chown(
            self.runner,
            &format!("{}:{}", state.hub_uid, state.hub_gid),
            &hub_user,
        )
        .await?;
        install::chown(
            self.runner,
            &format!("{POSTGRES_UID}:{POSTGRES_UID}"),
            &[self.layout.pg_data()],
        )
        .await?;
        // Нативные данные остаются на своих путях: контейнер пишет в них как группа хаба.
        let native = self.require_native_state_native()?;
        let mut group_paths = vec![native.attachments.clone()];
        if let Some(dir) = native.geoip.parent() {
            group_paths.push(dir.to_path_buf());
        }
        if let Some(token) = &native.notify_token {
            group_paths.push(token.clone());
        }
        install::chown(self.runner, &format!(":{}", state.hub_gid), &group_paths).await?;
        let mut chgrp = vec!["-R".to_owned(), state.hub_gid.to_string(), "--".to_owned()];
        chgrp.push(native.attachments.display().to_string());
        if let Some(dir) = native.geoip.parent() {
            chgrp.push(dir.display().to_string());
        }
        let mut c = cmd("chgrp", &[]);
        c.args = chgrp;
        run_ok(self.runner, "chgrp native data", c).await?;
        if let Some(token) = &native.notify_token {
            run_ok(
                self.runner,
                "chgrp notify token",
                cmd(
                    "chgrp",
                    &[
                        "--",
                        &state.hub_gid.to_string(),
                        &token.display().to_string(),
                    ],
                ),
            )
            .await?;
            run_ok(
                self.runner,
                "chmod notify token",
                cmd("chmod", &["g+r", "--", &token.display().to_string()]),
            )
            .await?;
        }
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
                cmd("chmod", &["-R", "g+rX", "--", &dir.display().to_string()]),
            )
            .await?;
        }
        Ok(())
    }

    fn require_native_state_native(&self) -> Result<&NativeInstall, CtlError> {
        self.native
            .as_ref()
            .ok_or_else(|| CtlError::Other("native_config_unreadable".into()))
    }

    // ---- точка фиксации и отказ ------------------------------------------------------

    /// Точка фиксации. Пока обслуживание включено, откат ещё возможен; после публикации
    /// gRPC и снятия обслуживания — только вперёд.
    async fn admit_phase(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        match rec.phase.as_str() {
            "awaiting_admit" | "admit" => {}
            other => {
                return Err(CtlError::Other(format!(
                    "adopt_not_ready: the operation is at phase {other}; run `canterlot adopt switch` first"
                )));
            }
        }
        self.advance(rec, "admit")?;
        let target = self.target(rec)?;
        let result = async {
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
            web::clear_maintenance(self.layout)
        }
        .await;
        match result {
            Ok(()) => {
                // Точка фиксации: с этого места отката нет.
                rec.traffic = Traffic::Admitted;
                self.checkpoint(rec)?;
                for unit in [NATIVE_HUB_UNIT, NATIVE_PG_UNIT] {
                    if let Err(err) = run_ok(
                        self.runner,
                        "systemctl disable",
                        cmd("systemctl", &["disable", "--now", unit]),
                    )
                    .await
                    {
                        return Err(CtlError::AdmitFailed(format!(
                            "traffic is admitted, but `systemctl disable --now {unit}` failed: {err}; run `canterlot adopt admit` again to finish (the database is kept)"
                        )));
                    }
                }
                self.advance(rec, "admitted")?;
                self.finish(rec, OpResult::Done)
            }
            Err(err) => {
                rec.details.warnings.push(format!("admit: {err}"));
                self.advance(rec, "awaiting_admit")?;
                Err(CtlError::Other(format!(
                    "admit_failed: {err}; the stack is still fenced, retry `canterlot adopt admit` or run `canterlot adopt abort`"
                )))
            }
        }
    }

    /// Возврат к нативной установке: допустим, пока трафик не допущен. Нативная база не
    /// менялась с дампа, поэтому восстанавливать нечего.
    async fn abort(&self, rec: &mut OpRecord) -> Result<(), CtlError> {
        if rec.traffic == Traffic::Admitted || rec.phase == "admitted" {
            return Err(CtlError::ForwardOnly);
        }
        self.advance(rec, "abort")?;
        let source = rec.details.adopt.source_identity.clone();
        if let Err(err) = run_ok(self.runner, "compose down", compose(self.layout, &["down"])).await
        {
            rec.details
                .warnings
                .push(format!("compose down: {err}; stop the stack by hand"));
        }
        web::clear_maintenance(self.layout)?;
        run_ok(
            self.runner,
            "systemctl start postgresql",
            cmd("systemctl", &["start", NATIVE_PG_UNIT]),
        )
        .await?;
        run_ok(
            self.runner,
            "systemctl start canterlot-hub",
            cmd("systemctl", &["start", NATIVE_HUB_UNIT]),
        )
        .await?;
        rec.traffic = Traffic::Admitted;
        rec.db_identity = source;
        self.advance(rec, "aborted")?;
        self.finish(
            rec,
            OpResult::Aborted {
                reason: "the native installation is running again; switch the front proxy back and run the proxy check".into(),
            },
        )
    }
}

/// Байт-в-байт копия файла с правами.
fn copy_identical(src: &Path, dst: &Path, mode: u32) -> Result<(), CtlError> {
    let bytes = fs::read(src)?;
    fsx::write_atomic_mode(dst, &bytes, mode)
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
                password: "pw".into(),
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
            speech_socket: None,
            origin: "https://chat.example.com".into(),
            rp_id: None,
            grpc: native::Endpoint {
                text: "hub.example.internal:7443".into(),
                port: 7443,
            },
            grpc_listen_port: 7443,
            front_ip: "192.0.2.20".parse().unwrap(),
            owner_login: "owner".into(),
            hub_names: vec!["hub.example.internal".into()],
        }
    }
}
