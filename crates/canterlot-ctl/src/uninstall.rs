//! `canterlot uninstall`. Воркер: юнит и `~/.local/opt/canterlot` уходят, тождество машины
//! и данные воркера остаются, пока их не снимет `--purge`. Хост хаба — ниже.

use std::{
    fmt,
    os::unix::fs::MetadataExt as _,
    path::{Component, Path, PathBuf},
};

use uuid::Uuid;

use crate::{
    cli::UninstallArgs,
    error::CtlError,
    fsx,
    install::Host,
    layout::Layout,
    ops::{self, OpKind, OpRecord, OpResult},
    render::HUB_CONFIG,
    runner::Runner,
    stack::{cmd, compose, hub_hint, psql, run_ok, stdout},
    state::InstallState,
    worker::{self, WorkerHost},
};

#[derive(Debug, Default)]
pub struct UninstallReport {
    pub removed: Vec<PathBuf>,
    pub kept: Vec<PathBuf>,
    pub machine_id: Option<Uuid>,
    /// Готовая команда отзыва на хосте хаба: на хосте нет `canterlot-hub` в PATH.
    pub revoke_hint: Option<String>,
    pub notes: Vec<String>,
}

impl fmt::Display for UninstallReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "canterlot worker is removed.")?;
        for path in &self.removed {
            writeln!(f, "removed: {}", path.display())?;
        }
        for path in &self.kept {
            writeln!(f, "kept:    {}", path.display())?;
        }
        if let Some(hint) = &self.revoke_hint {
            writeln!(
                f,
                "Revoke the machine only if retiring it: use PWA «Машины» → «Отозвать доступ» if available, or on the hub host `{hint}`."
            )?;
        }
        for note in &self.notes {
            writeln!(f, "Note: {note}")?;
        }
        Ok(())
    }
}

/// Итог `canterlot uninstall`: половина хаба или воркер этой учётной записи.
#[derive(Debug)]
pub enum Uninstalled {
    Hub(HubUninstallReport),
    Worker(UninstallReport),
}

impl fmt::Display for Uninstalled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hub(report) => report.fmt(f),
            Self::Worker(report) => report.fmt(f),
        }
    }
}

impl Uninstalled {
    pub fn succeeded(&self) -> bool {
        match self {
            Self::Hub(report) => report.succeeded(),
            Self::Worker(_) => true,
        }
    }
}

/// Хост хаба (`install.toml` есть, и это не вызов от имени воркера) — половина хаба: она
/// сама повышает права и затем удаляет воркер этого хоста; иначе — воркер этой учётной записи.
pub async fn uninstall(
    args: &UninstallArgs,
    layout: &Layout,
    runner: &dyn Runner,
    host: &WorkerHost,
) -> Result<Uninstalled, CtlError> {
    match crate::hub_update::host_route(layout, layout, host.is_root) {
        crate::hub_update::HostRoute::Hub => {
            let hub_host = Host {
                sudo_user: None,
                hostname: host.hostname.clone(),
                is_root: host.is_root,
                interactive: host.interactive,
                self_exe: host.self_exe.clone(),
                retries: 90,
                retry_delay: std::time::Duration::from_secs(2),
            };
            let mut ask = |question: &str| host.ask(question, "the typed host name");
            uninstall_hub(args, layout, runner, &hub_host, &mut ask)
                .await
                .map(Uninstalled::Hub)
        }
        crate::hub_update::HostRoute::NeedsRoot => Err(CtlError::RootRequired("uninstall".into())),
        crate::hub_update::HostRoute::Worker => uninstall_worker(args, layout, runner, host)
            .await
            .map(Uninstalled::Worker),
    }
}

/// Удаляет путь, не проходя по ссылкам: ссылка снимается сама, каталог — вместе с
/// содержимым (`remove_dir_all` ссылки внутри не разыменовывает).
fn remove_tree(path: &Path) -> Result<bool, CtlError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            std::fs::remove_dir_all(path)?;
            Ok(true)
        }
        Ok(_) => {
            std::fs::remove_file(path)?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Сколько исполнений живо: по сокету работающего воркера, а у остановленного — по
/// каталогам исполнений (сопровождения переживают воркер).
async fn live_sessions(runner: &dyn Runner, layout: &Layout) -> Result<usize, CtlError> {
    if let Ok(status) = worker::worker_status(runner, layout).await {
        return Ok(status.executions.len());
    }
    match std::fs::read_dir(layout.worker_data_dir().join("executions")) {
        Ok(entries) => Ok(entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .count()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

fn machine_id(layout: &Layout) -> Option<Uuid> {
    let text = std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).ok()?;
    let table: toml::Table = toml::from_str(&text).ok()?;
    table.get("machine_id")?.as_str()?.parse().ok()
}

pub async fn uninstall_worker(
    args: &UninstallArgs,
    layout: &Layout,
    runner: &dyn Runner,
    host: &WorkerHost,
) -> Result<UninstallReport, CtlError> {
    worker::home_of(layout)?;
    let live = live_sessions(runner, layout).await?;
    if live > 0 && !args.force {
        return Err(CtlError::SessionsAlive(live));
    }
    // Подтверждение до первого изменения: отказ ничего не трогает.
    if args.purge && !args.purge_confirmed {
        let typed = host.ask(
            &format!(
                "This deletes the worker identity and data. Type the host name ({}) to confirm",
                host.hostname
            ),
            "the typed host name",
        )?;
        if typed != host.hostname {
            return Err(CtlError::ConfirmationMismatch(host.hostname.clone()));
        }
    }
    let ops_dir = layout.worker_ops_dir();
    let _guard = ops::lock_operation(&ops_dir)?;
    let mut rec = ops::begin(&ops_dir, OpRecord::new(OpKind::Uninstall, None))?;
    let id = machine_id(layout);
    // При удалении всего хоста хаба отзывать машину некому: хаб только что снят.
    let revoke_hint = if args.hub_host {
        None
    } else {
        id.map(|id| {
            hub_hint(
                layout,
                &[
                    "machine",
                    "revoke",
                    "--config",
                    HUB_CONFIG,
                    "--machine-id",
                    &id.to_string(),
                ],
            )
        })
    };
    let mut report = UninstallReport {
        machine_id: id,
        revoke_hint,
        ..UninstallReport::default()
    };

    ops::advance(&ops_dir, &mut rec, "unit")?;
    let stopped = runner
        .run(worker::systemctl_user(&[
            "disable",
            "--now",
            "canterlot-worker",
        ]))
        .await?;
    if stopped.status != 0 {
        report.notes.push(format!(
            "systemctl --user disable exited with {}",
            stopped.status
        ));
    }
    let unit = layout.worker_unit();
    if remove_tree(&unit)? {
        report.removed.push(unit);
    }
    let _ = runner.run(worker::systemctl_user(&["daemon-reload"])).await;

    ops::advance(&ops_dir, &mut rec, "files")?;
    let opt = layout.worker_opt();
    // Ссылку снимаем только со своих двух целей: удаляемый каталог воркера или общая
    // утилита хоста хаба, которую удалил root. Чужая ссылка и обычный файл не трогаются;
    // `read_link` видит и висящую ссылку.
    let link = layout.worker_ctl_link();
    if std::fs::read_link(&link)
        .is_ok_and(|target| target.starts_with(&opt) || target == layout.ctl_link())
    {
        std::fs::remove_file(&link)?;
        report.removed.push(link);
    }
    if remove_tree(&opt)? {
        report.removed.push(opt);
    }
    for dir in [layout.worker_config_dir(), layout.worker_data_dir()] {
        if args.purge {
            if remove_tree(&dir)? {
                report.removed.push(dir);
            }
        } else if std::fs::symlink_metadata(&dir).is_ok() {
            report.kept.push(dir);
        }
    }
    ops::finish(&ops_dir, &mut rec, OpResult::Done)?;
    if args.purge {
        // Запись операции уже дописана: иначе она создала бы каталог заново.
        let state = layout.worker_ctl_state_dir();
        if remove_tree(&state)? {
            report.removed.push(state);
        }
    }
    Ok(report)
}

// ---- Хост хаба ---------------------------------------------------------------------
//
// Стек compose, служба host-agent и `/opt/canterlot` уходят; `/etc/canterlot` и
// `/var/lib/canterlot` остаются (повторный `install` возьмёт их). `--purge` после ввода
// имени хоста удаляет только пути, записанные установщиком как созданные им, под
// ожидаемыми корнями, без перехода по ссылкам; принятые каталоги перечисляются.

/// uid пользователя postgres в официальном образе (как в install.rs).
const POSTGRES_UID: u32 = 999;
const HOST_AGENT_UNIT: &str = "canterlot-host-agent.service";

/// Путь, который `--purge` не удалил, с причиной для владельца.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotRemoved {
    pub path: PathBuf,
    pub reason: String,
}

impl fmt::Display for NotRemoved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.path.display(), self.reason)
    }
}

#[derive(Debug, Default)]
pub struct HubUninstallReport {
    pub removed: Vec<PathBuf>,
    pub kept: Vec<PathBuf>,
    /// Пути, которые утилита отказалась удалять: удалить вручную после проверки.
    pub manual: Vec<NotRemoved>,
    /// Вывод удаления воркера этого хоста (от имени его учётной записи).
    pub worker: Option<String>,
    /// Был ли запрошен `--purge`: при запросе остатки означают неуспех.
    pub purge: bool,
    /// Удаление воркера прошло успешно.
    pub ok: bool,
}

impl HubUninstallReport {
    pub fn succeeded(&self) -> bool {
        self.ok && (!self.purge || self.manual.is_empty())
    }
}

impl fmt::Display for HubUninstallReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "The canterlot hub stack is removed from this host.")?;
        for path in &self.removed {
            writeln!(f, "Removed: {}", path.display())?;
        }
        for path in &self.kept {
            writeln!(f, "Kept: {}", path.display())?;
        }
        if !self.kept.is_empty() {
            writeln!(
                f,
                "`canterlot install` reuses the kept data; `canterlot uninstall --purge` deletes it."
            )?;
        }
        for path in &self.manual {
            writeln!(f, "Not removed: {path}")?;
        }
        if let Some(worker) = &self.worker {
            write!(f, "{worker}")?;
        }
        Ok(())
    }
}

/// Вопрос владельцу (в работе — через `/dev/tty`), ответ — введённая строка.
pub type Ask<'a> = &'a mut (dyn FnMut(&str) -> Result<String, CtlError> + Send);

async fn live_executions(runner: &dyn Runner, layout: &Layout) -> Result<u64, CtlError> {
    let out = run_ok(
        runner,
        "psql live sessions",
        psql(
            layout,
            "canterlot",
            "select count(*) from executions where state in ('created', 'starting', 'running', 'stopping');\n",
        ),
    )
    .await?;
    stdout(&out)
        .parse()
        .map_err(|_| CtlError::BadOutput("live session count".into()))
}

pub async fn uninstall_hub(
    args: &UninstallArgs,
    layout: &Layout,
    runner: &dyn Runner,
    host: &Host,
    ask: Ask<'_>,
) -> Result<HubUninstallReport, CtlError> {
    crate::hub_update::elevate(host)?;
    let mut state = InstallState::load(layout)?.ok_or(CtlError::HubNotInstalled)?;
    if args.purge {
        let typed = ask(&format!(
            "This deletes the database, secrets and the CA of canterlot. Type the host name ({}) to confirm",
            host.hostname
        ))?;
        if typed.trim() != host.hostname {
            return Err(CtlError::Cancelled);
        }
    }
    let ops_dir = layout.ops_dir();
    fsx::ensure_dir(&layout.root, &ops_dir, 0o700)?;
    let _lock = ops::lock(&ops_dir)?;
    let compose_file = layout.compose_dir().join("compose.yaml");
    let stack = state.components.hub && compose_file.is_file();
    if stack && !args.force {
        // Остановка хаба обрывает связь всех воркеров с их живыми сессиями.
        let live = live_executions(runner, layout).await?;
        if live > 0 {
            return Err(CtlError::LiveSessions(live));
        }
    }
    let mut rec = ops::begin(&ops_dir, OpRecord::new(OpKind::Uninstall, None))?;
    ops::advance(&ops_dir, &mut rec, "stop")?;
    if stack {
        run_ok(runner, "compose down", compose(layout, &["down"])).await?;
    }
    if state.components.host_agent {
        run_ok(
            runner,
            "systemctl disable host-agent",
            cmd("systemctl", &["disable", "--now", HOST_AGENT_UNIT]),
        )
        .await?;
        let unit = layout.root.join("etc/systemd/system").join(HOST_AGENT_UNIT);
        crate::remove::remove_tree(&layout.root, &unit)?;
    }

    let mut report = HubUninstallReport {
        purge: args.purge,
        ok: true,
        ..HubUninstallReport::default()
    };
    // Воркер удаляется этой же утилитой, пока она ещё установлена: после удаления
    // /opt/canterlot путь /usr/local/bin/canterlot уже не существует.
    if state.components.worker
        && let Some(user) = state.worker_user.clone()
    {
        ops::advance(&ops_dir, &mut rec, "worker")?;
        // Живые сессии уже проверены по базе хаба (она видит и этот воркер), отсюда --force.
        let mut child = vec!["uninstall", "--force", "--hub-host"];
        if args.purge {
            child.extend(["--purge", "--purge-confirmed"]);
        }
        let failed = match crate::hub_update::run_as_worker(runner, layout, &state, &user, &child)
            .await
        {
            Ok(out) if out.status == 0 => {
                let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                if !out.stderr.is_empty() {
                    text.push_str(&String::from_utf8_lossy(&out.stderr));
                }
                report.worker = Some(text);
                state.components.worker = false;
                None
            }
            Ok(out) => {
                report.worker = Some(format!(
                    "Worker uninstall as {user} exited with {}.\n{}Run `canterlot uninstall` as {user} to finish.\n",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                ));
                Some(format!(
                    "worker uninstall as {user} exited with {}",
                    out.status
                ))
            }
            Err(err) => {
                report.worker = Some(format!(
                    "Worker uninstall as {user} failed: {err}; run `canterlot uninstall` as {user} to finish.\n"
                ));
                Some(format!("worker uninstall as {user} failed: {err}"))
            }
        };
        if let Some(reason) = failed {
            report.ok = false;
            ops::finish(
                &ops_dir,
                &mut rec,
                OpResult::NeedsOwner {
                    steps: vec![
                        reason,
                        format!(
                            "Run `canterlot uninstall` as {user}, then repeat the hub uninstall."
                        ),
                    ],
                },
            )?;
            return Ok(report);
        }
    }

    ops::advance(&ops_dir, &mut rec, "remove")?;
    // Стабильная ссылка на утилиту ведёт в /opt/canterlot/ctl: без него она мертва.
    let link = layout.ctl_link();
    if let Ok(target) = std::fs::read_link(&link)
        && target.starts_with(layout.root.join("opt/canterlot"))
        && crate::remove::remove_tree(&layout.root, &link)?
    {
        report.removed.push(link);
    }
    let opt = layout.root.join("opt/canterlot");
    if state.adopted_paths.iter().any(|a| related(a, &opt)) {
        report.manual.push(NotRemoved {
            path: opt,
            reason: "adopted from a native install".into(),
        });
    } else if crate::remove::remove_tree(&layout.root, &opt)? {
        report.removed.push(opt);
    }
    state.components.postgres = false;
    state.components.hub = false;
    state.components.web = false;
    state.components.caddy = false;
    state.components.host_agent = false;
    state.save(layout)?;
    // Запись операции лежит внутри удаляемого `/var/lib/canterlot/ops`: завершаем её
    // до purge, иначе запись создаст каталог заново.
    ops::finish(&ops_dir, &mut rec, OpResult::Done)?;

    if args.purge {
        let (removed, manual) = purge(layout, &state);
        report.removed.extend(removed);
        report.manual.extend(manual);
        // При `--purge` оставшиеся корни — не «сохранённые данные», а непройденные пути.
        for path in [
            layout.root.join("etc/canterlot"),
            layout.root.join("var/lib/canterlot"),
        ] {
            if path.exists()
                && !report
                    .manual
                    .iter()
                    .any(|item| item.path.starts_with(&path) || path.starts_with(&item.path))
            {
                report.manual.push(NotRemoved {
                    path,
                    reason: "not recorded as created by this installer".into(),
                });
            }
        }
    } else {
        for kept in [
            layout.root.join("etc/canterlot"),
            layout.root.join("var/lib/canterlot"),
        ] {
            if kept.exists() {
                report.kept.push(kept);
            }
        }
    }
    Ok(report)
}

/// Один путь содержит другой или равен ему.
fn related(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn normal(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

/// Компоненты пути ниже `base` (кроме последнего) — настоящие каталоги, не ссылки.
fn parents_are_dirs(base: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(base) else {
        return false;
    };
    let mut current = base.to_path_buf();
    let parts: Vec<_> = rel.components().collect();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_dir() => {}
            // Родителя нет — нечего и удалять; ссылка или файл — отказ.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    true
}

/// Корни, которые установка создаёт сама и может удалить `--purge`.
pub fn install_roots(layout: &Layout) -> Vec<PathBuf> {
    vec![
        layout.root.join("etc/canterlot"),
        layout.root.join("opt/canterlot"),
        layout.root.join("var/lib/canterlot"),
        layout.root.join("run/canterlot-host"),
        layout.ctl_link(),
    ]
}

/// Удаляет каталог ключа облачных раннеров без рекурсии: только файл, совпадающий с
/// подтверждением создания, и пустой каталог. Если рядом есть чужое содержимое или
/// подтверждения нет, всё остаётся, а вызывающий не трогает и родителей.
fn purge_cloud_key(layout: &Layout, state: &InstallState) -> (Vec<PathBuf>, Vec<NotRemoved>, bool) {
    let dir = layout.cloud_key_dir();
    let file = layout.cloud_key();
    let manual = |path: &Path, reason: &str| NotRemoved {
        path: path.to_path_buf(),
        reason: reason.into(),
    };
    // Нет каталога — нет и хранилища: чужие родители не должны мешать обычной очистке.
    // Если каталог есть, сначала проверяются его родители, и только потом он сам.
    let dir_meta = match std::fs::symlink_metadata(&dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (Vec::new(), Vec::new(), false);
        }
        Err(err) => return (Vec::new(), vec![manual(&dir, &err.to_string())], true),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return (
                Vec::new(),
                vec![manual(
                    &dir,
                    "the cloud key directory is not a plain directory",
                )],
                true,
            );
        }
        Ok(meta) => meta,
    };
    match crate::cloud_key::verify_ancestors(layout) {
        Ok(false) => return (Vec::new(), Vec::new(), false),
        Ok(true) => {}
        Err(err) => {
            return (Vec::new(), vec![manual(&dir, &err.to_string())], true);
        }
    }
    if dir_meta.uid() != rustix::process::geteuid().as_raw() || (dir_meta.mode() & 0o777) != 0o700 {
        return (
            Vec::new(),
            vec![manual(
                &dir,
                "the cloud key directory is not an installer-owned 0700 directory",
            )],
            true,
        );
    }
    let mut removed = Vec::new();
    let file_exists = match std::fs::symlink_metadata(&file) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return (removed, vec![manual(&file, &err.to_string())], true),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return (
                removed,
                vec![manual(&file, "the cloud key copy is not a plain file")],
                true,
            );
        }
        Ok(_) => true,
    };
    if file_exists {
        let Some(receipt) = &state.cloud_key_receipt else {
            return (
                removed,
                vec![manual(
                    &file,
                    "there is no recorded creation for the cloud key copy",
                )],
                true,
            );
        };
        match crate::cloud_key::read_verified(&file, receipt, "cloud key copy") {
            Ok(Some(_)) => match std::fs::remove_file(&file) {
                Ok(()) => removed.push(file.clone()),
                Err(err) => return (removed, vec![manual(&file, &err.to_string())], true),
            },
            Ok(None) => {}
            Err(err) => return (removed, vec![manual(&file, &err.to_string())], true),
        }
    }
    if !state.cloud_key_dir_created {
        return (
            removed,
            vec![manual(
                &dir,
                "the directory was not created by this installer; it is left in place",
            )],
            true,
        );
    }
    let nonempty = std::fs::read_dir(&dir)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(true);
    if nonempty {
        return (
            removed,
            vec![manual(
                &dir,
                "it still contains files that are not proven to belong to the installer",
            )],
            true,
        );
    }
    match std::fs::remove_dir(&dir) {
        Ok(()) => removed.push(dir),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return (removed, vec![manual(&dir, &err.to_string())], true),
    }
    (removed, Vec::new(), false)
}

/// Удаляет копию ключа Gotify только при совпадении с подтверждением создания. Каталог
/// конфигурации хаба не удаляется здесь: им распоряжается общий список созданных путей.
fn purge_notify_token(
    layout: &Layout,
    state: &InstallState,
) -> (Vec<PathBuf>, Vec<NotRemoved>, bool) {
    let file = layout.notify_token();
    let manual = |path: &Path, reason: &str| NotRemoved {
        path: path.to_path_buf(),
        reason: reason.into(),
    };
    match std::fs::symlink_metadata(&file) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (Vec::new(), Vec::new(), false);
        }
        Err(err) => return (Vec::new(), vec![manual(&file, &err.to_string())], true),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return (
                Vec::new(),
                vec![manual(&file, "the notify token copy is not a plain file")],
                true,
            );
        }
        Ok(_) => {}
    }
    match crate::cloud_key::verify_component_chain(
        layout,
        &layout.hub_etc(),
        "notify_token_destination",
    ) {
        Ok(true) => {}
        Ok(false) => return (Vec::new(), Vec::new(), false),
        Err(err) => {
            return (Vec::new(), vec![manual(&file, &err.to_string())], true);
        }
    }
    let Some(receipt) = &state.notify_token_receipt else {
        return (
            Vec::new(),
            vec![manual(
                &file,
                "there is no recorded creation for the notify token copy",
            )],
            true,
        );
    };
    match crate::cloud_key::read_verified(&file, receipt, "notify token copy") {
        Ok(Some(_)) => match std::fs::remove_file(&file) {
            Ok(()) => (vec![file], Vec::new(), false),
            Err(err) => (Vec::new(), vec![manual(&file, &err.to_string())], true),
        },
        Ok(None) => (Vec::new(), Vec::new(), false),
        Err(err) => (Vec::new(), vec![manual(&file, &err.to_string())], true),
    }
}

/// Удаляет копию ключа справочных данных только при совпадении с подтверждением
/// создания. Каталог конфигурации хаба не удаляется здесь.
fn purge_model_benchmarks_key(
    layout: &Layout,
    state: &InstallState,
) -> (Vec<PathBuf>, Vec<NotRemoved>, bool) {
    let dir = layout.model_benchmarks_key_dir();
    let file = layout.model_benchmarks_key();
    let manual = |path: &Path, reason: &str| NotRemoved {
        path: path.to_path_buf(),
        reason: reason.into(),
    };
    if is_adopted(state, &file) || is_adopted(state, &dir) {
        let path = if file.exists() { &file } else { &dir };
        return (
            Vec::new(),
            vec![manual(path, "adopted from a native install")],
            true,
        );
    }
    let dir_exists = match std::fs::symlink_metadata(&dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (Vec::new(), Vec::new(), false);
        }
        Err(err) => return (Vec::new(), vec![manual(&dir, &err.to_string())], true),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return (
                Vec::new(),
                vec![manual(
                    &dir,
                    "the model benchmarks key directory is not a plain directory",
                )],
                true,
            );
        }
        Ok(_) => true,
    };
    match crate::cloud_key::verify_storage_at(layout, &dir, "model_benchmarks_key_dir") {
        Ok(true) => {}
        Ok(false) if dir_exists => {
            return (
                Vec::new(),
                vec![manual(
                    &dir,
                    "the model benchmarks key directory is not installer-owned 0700",
                )],
                true,
            );
        }
        Ok(false) => return (Vec::new(), Vec::new(), false),
        Err(err) => return (Vec::new(), vec![manual(&dir, &err.to_string())], true),
    }
    let mut removed = Vec::new();
    let file_exists = match std::fs::symlink_metadata(&file) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return (removed, vec![manual(&file, &err.to_string())], true),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return (
                removed,
                vec![manual(
                    &file,
                    "the model benchmarks key copy is not a plain file",
                )],
                true,
            );
        }
        Ok(_) => true,
    };
    if file_exists {
        let Some(receipt) = &state.model_benchmarks_key_receipt else {
            return (
                removed,
                vec![manual(
                    &file,
                    "there is no recorded creation for the model benchmarks key copy",
                )],
                true,
            );
        };
        match crate::cloud_key::read_verified(&file, receipt, "model benchmarks key copy") {
            Ok(Some(_)) => match std::fs::remove_file(&file) {
                Ok(()) => removed.push(file.clone()),
                Err(err) => return (removed, vec![manual(&file, &err.to_string())], true),
            },
            Ok(None) => {}
            Err(err) => return (removed, vec![manual(&file, &err.to_string())], true),
        }
    }
    if !state.model_benchmarks_key_dir_created {
        return (
            removed,
            vec![manual(
                &dir,
                "the directory was not created by this installer; it is left in place",
            )],
            true,
        );
    }
    let nonempty = std::fs::read_dir(&dir)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(true);
    if nonempty {
        let mut manual = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                report_preserved(&entry.path(), &mut manual);
            }
        }
        manual.push(NotRemoved {
            path: dir,
            reason: "it still contains files that are not proven to belong to the installer".into(),
        });
        return (removed, manual, true);
    }
    match std::fs::remove_dir(&dir) {
        Ok(()) => removed.push(dir),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return (removed, vec![manual(&dir, &err.to_string())], true),
    }
    (removed, Vec::new(), false)
}

fn is_adopted(state: &InstallState, path: &Path) -> bool {
    state
        .adopted_paths
        .iter()
        .any(|adopted| related(adopted, path))
}

/// Удаляет только обычный файл с доказанным владельцем. Ссылки, каталоги и чужие
/// владельцы не трогаются: знакомое имя само по себе доказательством не считается.
fn remove_proven_file(
    layout: &Layout,
    state: &InstallState,
    owners: &[u32],
    path: &Path,
    removed: &mut Vec<PathBuf>,
    manual: &mut Vec<NotRemoved>,
) -> bool {
    if !parents_are_dirs(&layout.root, path) {
        manual.push(NotRemoved {
            path: path.to_path_buf(),
            reason: "a parent is a link or missing".into(),
        });
        return false;
    }
    if is_adopted(state, path) {
        manual.push(NotRemoved {
            path: path.to_path_buf(),
            reason: "adopted from a native install".into(),
        });
        return false;
    }
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            manual.push(NotRemoved {
                path: path.to_path_buf(),
                reason: err.to_string(),
            });
            false
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            manual.push(NotRemoved {
                path: path.to_path_buf(),
                reason: "not a plain regular file; not removed".into(),
            });
            false
        }
        Ok(meta) if !owners.contains(&meta.uid()) => {
            manual.push(NotRemoved {
                path: path.to_path_buf(),
                reason: format!("owned by uid {}, not by this installer", meta.uid()),
            });
            false
        }
        Ok(_) => match std::fs::remove_file(path) {
            Ok(()) => {
                removed.push(path.to_path_buf());
                true
            }
            Err(err) => {
                manual.push(NotRemoved {
                    path: path.to_path_buf(),
                    reason: err.to_string(),
                });
                false
            }
        },
    }
}

fn report_preserved(path: &Path, manual: &mut Vec<NotRemoved>) {
    let meta = std::fs::symlink_metadata(path).ok();
    manual.push(NotRemoved {
        path: path.to_path_buf(),
        reason: "an unrecorded entry in a shared directory is preserved".into(),
    });
    if meta.is_some_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
        && let Ok(entries) = std::fs::read_dir(path)
    {
        for entry in entries.flatten() {
            report_preserved(&entry.path(), manual);
        }
    }
}

/// Удаляет каталог только пустым и только с доказанным владельцем. Незнакомые записи
/// перечисляются в отчёте и остаются на месте.
fn remove_known_dir(
    layout: &Layout,
    state: &InstallState,
    owners: &[u32],
    path: &Path,
    removed: &mut Vec<PathBuf>,
    manual: &mut Vec<NotRemoved>,
) -> bool {
    if !parents_are_dirs(&layout.root, path) {
        manual.push(NotRemoved {
            path: path.to_path_buf(),
            reason: "a parent is a link or missing".into(),
        });
        return false;
    }
    if is_adopted(state, path) {
        manual.push(NotRemoved {
            path: path.to_path_buf(),
            reason: "adopted from a native install".into(),
        });
        return false;
    }
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
        Err(err) => {
            manual.push(NotRemoved {
                path: path.to_path_buf(),
                reason: err.to_string(),
            });
            return false;
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            manual.push(NotRemoved {
                path: path.to_path_buf(),
                reason: "not a plain directory; not removed".into(),
            });
            return false;
        }
        Ok(meta) if !owners.contains(&meta.uid()) => {
            manual.push(NotRemoved {
                path: path.to_path_buf(),
                reason: format!("owned by uid {}, not by this installer", meta.uid()),
            });
            return false;
        }
        Ok(_) => {}
    }
    let mut entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) => {
            manual.push(NotRemoved {
                path: path.to_path_buf(),
                reason: err.to_string(),
            });
            return false;
        }
    };
    if let Some(entry) = entries.next() {
        if let Ok(entry) = entry {
            report_preserved(&entry.path(), manual);
        } else {
            manual.push(NotRemoved {
                path: path.to_path_buf(),
                reason: "an unreadable entry in a shared directory is preserved".into(),
            });
        }
        for entry in entries.flatten() {
            report_preserved(&entry.path(), manual);
        }
        return false;
    }
    match std::fs::remove_dir(path) {
        Ok(()) => {
            removed.push(path.to_path_buf());
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            manual.push(NotRemoved {
                path: path.to_path_buf(),
                reason: err.to_string(),
            });
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn purge_known_files(
    layout: &Layout,
    state: &InstallState,
    owners: &[u32],
    dir: &Path,
    names: &[&str],
    blocked: &dyn Fn(&str) -> bool,
    removed: &mut Vec<PathBuf>,
    manual: &mut Vec<NotRemoved>,
) {
    for name in names {
        if blocked(name) {
            continue;
        }
        remove_proven_file(layout, state, owners, &dir.join(name), removed, manual);
    }
}

fn purge_hub_config_dir(
    state: &InstallState,
    owners: &[u32],
    blocked: &dyn Fn(&str) -> bool,
    removed: &mut Vec<PathBuf>,
    manual: &mut Vec<NotRemoved>,
    layout: &Layout,
) {
    let hub = layout.hub_etc();
    let tls = hub.join("tls");
    purge_known_files(
        layout,
        state,
        owners,
        &tls,
        &["hub.crt", "hub.key", "ca.crt"],
        blocked,
        removed,
        manual,
    );
    remove_known_dir(layout, state, owners, &tls, removed, manual);
    // `hub-init.toml` не удаляется по одному признаку включённого AA: без точного
    // подтверждения созданной копии он остаётся и удерживает каталог от удаления.
    let hub_files = vec!["hub.toml", "db.url", "proxy.secret", "gotify.token"];
    purge_known_files(
        layout, state, owners, &hub, &hub_files, blocked, removed, manual,
    );
    remove_known_dir(layout, state, owners, &hub, removed, manual);
}

fn purge_etc_canterlot(
    state: &InstallState,
    owners: &[u32],
    blocked: &dyn Fn(&str) -> bool,
    removed: &mut Vec<PathBuf>,
    manual: &mut Vec<NotRemoved>,
    layout: &Layout,
) {
    let etc = layout.root.join("etc/canterlot");
    remove_proven_file(
        layout,
        state,
        owners,
        &layout.install_toml(),
        removed,
        manual,
    );
    purge_hub_config_dir(state, owners, blocked, removed, manual, layout);

    let ca = layout.ca_dir();
    purge_known_files(
        layout,
        state,
        owners,
        &ca,
        &["ca.crt", "ca.key"],
        blocked,
        removed,
        manual,
    );
    remove_known_dir(layout, state, owners, &ca, removed, manual);

    let manifest = layout.manifest_dir();
    purge_known_files(
        layout,
        state,
        owners,
        &manifest,
        &["installation.toml"],
        blocked,
        removed,
        manual,
    );
    remove_known_dir(layout, state, owners, &manifest, removed, manual);

    let compose = layout.compose_dir();
    let caddy = layout.caddy_dir();
    purge_known_files(
        layout,
        state,
        owners,
        &caddy,
        &["Caddyfile"],
        blocked,
        removed,
        manual,
    );
    remove_known_dir(layout, state, owners, &caddy, removed, manual);
    purge_known_files(
        layout,
        state,
        owners,
        &compose,
        &["compose.yaml", "compose.fenced.yaml", "postgres.secret"],
        blocked,
        removed,
        manual,
    );
    remove_known_dir(layout, state, owners, &compose, removed, manual);
    remove_known_dir(layout, state, owners, &etc, removed, manual);
}

/// Удаляет записанные как созданные пути. Сначала проверяются все, затем удаляются
/// прошедшие: удаление одного пути не меняет решения о другом. Каждый отказ объяснён.
pub fn purge(layout: &Layout, state: &InstallState) -> (Vec<PathBuf>, Vec<NotRemoved>) {
    let roots = install_roots(layout);
    let owners = [
        0,
        state.hub_uid,
        POSTGRES_UID,
        rustix::process::geteuid().as_raw(),
    ];
    let cloud_dir = layout.cloud_key_dir();
    let (mut removed, mut manual, cloud_blocked) = purge_cloud_key(layout, state);
    let token = layout.notify_token();
    let (token_removed, token_manual, token_blocked) = purge_notify_token(layout, state);
    let benchmarks_key = layout.model_benchmarks_key();
    let (benchmarks_removed, benchmarks_manual, benchmarks_blocked) =
        purge_model_benchmarks_key(layout, state);
    removed.extend(token_removed);
    removed.extend(benchmarks_removed);
    manual.extend(token_manual);
    manual.extend(benchmarks_manual);
    // Общие каталоги и их предки не удаляются рекурсивно: в них могли появиться файлы,
    // которых установщик не создавал. Пустой каталог убирается ниже, непустой остаётся
    // с ручным шагом.
    let protected = [layout.hub_etc(), layout.root.join("etc/canterlot")];
    let recorded_root = |shared: &Path| state.created_paths.iter().any(|path| path == shared);
    let mut deferred: Vec<PathBuf> = protected
        .iter()
        .filter(|shared| shared.exists() && recorded_root(shared))
        .cloned()
        .collect();
    let mut accepted = Vec::new();
    for path in &state.created_paths {
        // Сам каталог ключа и его потомки никогда не попадают в рекурсивное удаление:
        // ими занимается только purge_cloud_key.
        if path.starts_with(&cloud_dir) {
            continue;
        }
        // Общий каталог и его предки не удаляются рекурсивно даже при успешной очистке
        // ключа: рядом мог появиться чужой файл. Его потомки обрабатывает дерево корня.
        if protected
            .iter()
            .any(|shared| path == shared || shared.starts_with(path))
        {
            deferred.push(path.clone());
            continue;
        }
        if protected.iter().any(|shared| path.starts_with(shared)) {
            // Запись только о ребёнке общего каталога не доказывает владение его
            // братьями и сёстрами: дерево не чистится, остаток называется вручную.
            manual.push(NotRemoved {
                path: path.clone(),
                reason: "a recorded child of a shared directory is not cleaned without its recorded root"
                    .into(),
            });
            continue;
        }
        // Родителя с оставленным или неопределённым хранилищем не удаляем рекурсивно.
        if cloud_blocked && cloud_dir.starts_with(path) {
            manual.push(NotRemoved {
                path: path.clone(),
                reason: "contains the retained cloud key storage".into(),
            });
            continue;
        }
        // Непроверенная копия ключа Gotify тоже удерживает своего родителя.
        if token_blocked && token.starts_with(path) {
            manual.push(NotRemoved {
                path: path.clone(),
                reason: "contains the retained notify token copy".into(),
            });
            continue;
        }
        // Копия ключа справочных данных удерживает родителя, если её происхождение
        // не доказано или удалить её не удалось.
        if benchmarks_blocked && benchmarks_key.starts_with(path) {
            manual.push(NotRemoved {
                path: path.clone(),
                reason: "contains the retained model benchmarks key copy".into(),
            });
            continue;
        }
        let under_root = roots.iter().any(|r| path.starts_with(r));
        let adopted = state.adopted_paths.iter().any(|a| related(a, path));
        let reason = if !normal(path) {
            Some("not an absolute path under the installer roots")
        } else if !under_root {
            Some("outside the installer paths")
        } else if adopted {
            Some("adopted from a native install")
        } else if !parents_are_dirs(&layout.root, path) {
            Some("a parent is a link or missing")
        } else {
            None
        };
        if let Some(reason) = reason {
            manual.push(NotRemoved {
                path: path.clone(),
                reason: reason.into(),
            });
            continue;
        }
        match std::fs::symlink_metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Ok(meta) if owners.contains(&meta.uid()) => accepted.push(path.clone()),
            Ok(meta) => manual.push(NotRemoved {
                path: path.clone(),
                reason: format!("owned by uid {}, not by this installer", meta.uid()),
            }),
            Err(err) => manual.push(NotRemoved {
                path: path.clone(),
                reason: err.to_string(),
            }),
        }
    }
    for path in accepted {
        match crate::remove::remove_tree(&layout.root, &path) {
            Ok(true) => removed.push(path),
            Ok(false) => {}
            Err(err) => manual.push(NotRemoved {
                path,
                reason: err.to_string(),
            }),
        }
    }
    // Сначала дочерние общие каталоги, затем их предки. Известные файлы установки
    // убираются по одному; чужое имя остаётся и не даёт удалить каталог.
    deferred.sort();
    deferred.dedup();
    deferred.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    let blocked = |name: &str| name == "gotify.token" && token_blocked;
    for path in deferred {
        match std::fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                if path == layout.hub_etc() {
                    purge_hub_config_dir(
                        state,
                        &owners,
                        &blocked,
                        &mut removed,
                        &mut manual,
                        layout,
                    );
                } else if path == layout.root.join("etc/canterlot") {
                    purge_etc_canterlot(
                        state,
                        &owners,
                        &blocked,
                        &mut removed,
                        &mut manual,
                        layout,
                    );
                }
                remove_known_dir(layout, state, &owners, &path, &mut removed, &mut manual);
            }
            Ok(_) => manual.push(NotRemoved {
                path,
                reason: "the shared path is not a plain directory".into(),
            }),
            Err(err) => manual.push(NotRemoved {
                path,
                reason: err.to_string(),
            }),
        }
    }
    (removed, manual)
}
