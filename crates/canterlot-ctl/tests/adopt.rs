//! `canterlot adopt` на FakeRunner: нативный хост во временном корне, подделанный мир
//! кластеров и стека compose. Ни Docker, ни PostgreSQL, ни systemd не трогаются.
//!
//! Тесты проверяют подготовку (копии секретов и TLS, отдельные ссылки, посев чанков) и
//! окно: порядок ограждения, дампа, восстановления, проверок и точку решения до admit.
//! Повтор после сбоя продолжает записанную фазу и не снимает второй дамп и не
//! восстанавливает дважды.

// Ошибки утилиты несут запись операции, как и в самой библиотеке.
#![allow(clippy::result_large_err)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use canterlot_ctl::{
    adopt::{AdoptReport, adopt},
    cli::{AdoptArgs, AdoptPhase, Version},
    error::CtlError,
    install::Host,
    layout::Layout,
    ops::{self, OpKind, OpRecord, OpResult, Traffic},
    release::ReleaseSource,
    render::{HUB_CLOUD_KEY, HUB_INIT_CONFIG, HUB_MODEL_BENCHMARKS_KEY, HUB_NOTIFY_TOKEN},
    runner::{Cmd, FakeRunner, Output, Runner},
    state::{DbRoleCredential, InstallState, StagedSecretIntent},
    web,
};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};

const VERSION: &str = "1.80.0";
const INSTALLATION: &str = "00000000-0000-7000-8000-000000000001";
const GENERATION: &str = "00000000-0000-7000-8000-000000000002";
const OWNER: &str = "00000000-0000-7000-8000-000000000004";
const SYSID: &str = "7300000000000000001";
const COMPOSE_SYSID: &str = "7300000000000000002";
const NATIVE_OID: u32 = 16384;
const COMPOSE_OID: u32 = 30000;
/// Учётная запись нативного хаба и её группа: отличаются от uid/gid контейнера,
/// иначе проверка доступа контейнера к данным ничего бы не проверяла.
const NATIVE_UID: u32 = 1000;
const NATIVE_GID: u32 = 1000;

/// Таблицы нативной базы и число строк в них; порядок — алфавитный, как у `pg_restore`,
/// который создаёт все таблицы сразу, а данные льёт по одной.
const TABLES: &[(&str, u64)] = &[
    ("_sqlx_migrations", 2),
    ("installation", 1),
    ("machines", 3),
    ("owners", 1),
    ("sessions", 7),
];

fn host() -> Host {
    Host {
        sudo_user: None,
        hostname: "workstation".into(),
        is_root: true,
        interactive: false,
        self_exe: None,
        retries: 2,
        retry_delay: Duration::ZERO,
    }
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn stdin(cmd: &Cmd) -> String {
    String::from_utf8_lossy(cmd.stdin.as_deref().unwrap_or_default()).into_owned()
}

fn arg_after(cmd: &Cmd, flag: &str) -> Option<String> {
    cmd.args
        .iter()
        .position(|a| a == flag)
        .and_then(|i| cmd.args.get(i + 1).cloned())
}

fn has(cmd: &Cmd, needle: &[&str]) -> bool {
    cmd.args
        .windows(needle.len())
        .any(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
}

/// Текст одной службы compose: до следующей строки верхнего уровня. Подстроки всего
/// файла не годятся: ключ может быть в чужой службе.
fn compose_service<'a>(compose: &'a str, name: &str) -> &'a str {
    let marker = format!("  {name}:\n");
    let start = compose
        .find(&marker)
        .unwrap_or_else(|| panic!("no {name} service"))
        + marker.len();
    let rest = &compose[start..];
    let end = rest
        .match_indices("\n  ")
        .find(|(offset, _)| {
            rest.as_bytes()
                .get(offset + 3)
                .is_some_and(|byte| !byte.is_ascii_whitespace())
        })
        .map_or(compose.len(), |(offset, _)| start + offset);
    &compose[start..end]
}

/// Имя, под которым временный файл `.<name>.<uuid>.tmp` окажется после публикации.
/// Фикстура записывает владельца и на него: настоящий `rename` сохраняет inode.
fn staged_final_path(temp: &Path) -> Option<PathBuf> {
    let name = temp.file_name()?.to_str()?;
    let rest = name.strip_prefix('.')?.strip_suffix(".tmp")?;
    let (final_name, _) = rest.rsplit_once('.')?;
    Some(temp.with_file_name(final_name))
}

fn ok(text: impl Into<String>) -> Option<Output> {
    Some(Output::ok(text.into()))
}

fn failed() -> Option<Output> {
    Some(Output::failed(1, "simulated failure"))
}

fn identity_line(
    sysid: &str,
    oid: u32,
    installation: &str,
    generation: &str,
    owner: &str,
) -> String {
    format!("{sysid}|{oid}|{installation}|{generation}|{owner}\n")
}

fn quoted(sql: &str) -> Vec<String> {
    sql.split('"')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, s)| s.to_owned())
        .collect()
}

fn probe_json(ready: bool, version: &str) -> String {
    format!("{{\"ready\":{ready},\"version\":\"{version}\",\"status\":{{}}}}\n")
}

/// Мир подделанного нативного хоста и стека compose.
struct World {
    layout: Layout,
    native_hub: bool,
    /// Юнит `canterlot-hub` включён: перезагрузка хоста поднимает только включённый.
    hub_enabled: bool,
    /// Служба `postgresql` нативной установки: после её выключения нативная база
    /// недоступна, и любой запрос к ней падает.
    pg_running: bool,
    /// Хаб запускается снова посреди следующего дампа (один раз): после снимка в
    /// нативную базу успевает попасть запись.
    restart_during_dump: bool,
    /// `ActiveEnterTimestamp` нативного хаба: юнит остаётся включённым, и перезагрузка
    /// поднимает его сама — время запуска меняется.
    active_since: String,
    /// Версия хаба, поднятого в compose; `None` — стек не поднят.
    compose_hub: Option<String>,
    caddy_up: bool,
    /// Базы compose с oid; у неустановленной `canterlot` записи нет.
    dbs: BTreeMap<String, u32>,
    /// Живые таблицы нативной базы и число строк: пока хаб работает, они растут, и
    /// счётчик, снятый заранее, к моменту дампа устаревает.
    native_rows: BTreeMap<String, u64>,
    /// Содержимое последнего дампа: восстановление льёт именно его, а не нативную базу.
    dump_rows: BTreeMap<String, u64>,
    /// Файл внутри каталога данных с другим владельцем: `find ! -user` называет его.
    foreign_file: Option<PathBuf>,
    /// Объекты, которые кто-то создал в базе вне таблиц дампа (например, в другой схеме).
    extra_objects: BTreeMap<String, u64>,
    /// Владелец файлов после `chown`: файлы без записи принадлежат `0:0`, как созданные
    /// установщиком от root.
    owners: BTreeMap<PathBuf, (u32, u32)>,
    /// Файлы и каталоги, созданные живым нативным хабом после подготовки: у них
    /// собственный владелец и права (`0600` у блобов, `0700` у каталогов шардов).
    native_created: BTreeSet<PathBuf>,
    /// Строки таблиц по базам: база без строки `installation` не читается как установка.
    rows: BTreeMap<String, BTreeMap<String, u64>>,
    dump_count: usize,
    restore_count: usize,
    events: Vec<String>,
    fail: BTreeSet<&'static str>,
    /// Тождество, которое вернёт перенесённая база (для проверки отказа).
    compose_owner: String,
    /// system_identifier, который вернёт соединение по нативному `db.url` без пароля:
    /// так проверяется, что источник — тот же кластер, что читает `native_psql`.
    source_sysid: String,
    /// oid базы, который вернёт то же соединение.
    source_oid: u32,
    /// Хосты (`-h`) всех проверок источника: сокет не должен подменяться TCP.
    source_hosts: Vec<String>,
    /// Пароль роли, который нёс последний `CREATE ROLE`/`ALTER ROLE` в compose.
    role_password: Option<String>,
    /// Владелец нативных файлов: перенос меняет группу только у файлов службы.
    stat_owner: String,
    /// Чужие базы нативного кластера: `postgresql` нельзя выключать, если они есть.
    other_databases: Vec<String>,
    /// Оглавление миграций целевого бинаря; `None` — совместимое с нативной базой.
    migrations_manifest: Option<String>,
    /// Сколько таблиц успело залиться, если `pg_restore` убивают посреди работы.
    restore_stop_after: Option<usize>,
    /// Новые байты ключа, которые подменяют источник при следующем `chmod manifest`
    /// (конец подготовки): так проверяется поворот между prepare и fence в одной команде.
    rotate_cloud_key_on_chmod: Option<Vec<u8>>,
    /// То же для ключа Gotify: подмена между подготовкой и ограждением.
    rotate_notify_token_on_chmod: Option<Vec<u8>>,
    /// То же для ключа справочных данных: путь источника и новые байты.
    rotate_model_benchmarks_on_chmod: Option<(PathBuf, Vec<u8>)>,
    /// Группа из `SupplementaryGroups=` нативного юнита, если тест её моделирует.
    unit_supplementary_groups: String,
    /// Явная `Group=` нативного юнита, если тест её моделирует.
    unit_group: String,
    /// Другая каноническая строка, подменяющая `hub/db.url` при `chown` — между ранней
    /// проверкой и подтверждением после смены группы.
    replace_db_url_on_chown: Option<String>,
    /// Группа, которую тестовый runner действительно назначает staged `hub/db.url`.
    /// `None` — все файлы остаются виртуальными (парольный путь и прочие сценарии).
    physical_db_url_gid: Option<u32>,
}

impl World {
    fn new(layout: Layout) -> Self {
        Self {
            layout,
            native_hub: true,
            hub_enabled: true,
            pg_running: true,
            restart_during_dump: false,
            active_since: "native-hub-boot-1".into(),
            compose_hub: None,
            caddy_up: false,
            dbs: BTreeMap::new(),
            native_rows: TABLES
                .iter()
                .map(|(name, count)| ((*name).into(), *count))
                .collect(),
            dump_rows: BTreeMap::new(),
            foreign_file: None,
            extra_objects: BTreeMap::new(),
            owners: BTreeMap::new(),
            native_created: BTreeSet::new(),
            rows: BTreeMap::new(),
            dump_count: 0,
            restore_count: 0,
            events: Vec::new(),
            fail: BTreeSet::new(),
            compose_owner: OWNER.into(),
            source_sysid: SYSID.into(),
            source_oid: NATIVE_OID,
            source_hosts: Vec::new(),
            role_password: None,
            stat_owner: "canterlot".into(),
            other_databases: Vec::new(),
            migrations_manifest: None,
            restore_stop_after: None,
            rotate_cloud_key_on_chmod: None,
            rotate_notify_token_on_chmod: None,
            rotate_model_benchmarks_on_chmod: None,
            unit_supplementary_groups: String::new(),
            unit_group: String::new(),
            replace_db_url_on_chown: None,
            physical_db_url_gid: None,
        }
    }

    fn maint(&self) -> bool {
        web::maintenance_flag(&self.layout).exists()
    }

    fn native_identity(&self) -> String {
        identity_line(SYSID, NATIVE_OID, INSTALLATION, GENERATION, OWNER)
    }

    fn rows_of(&self, db: &str) -> Option<&BTreeMap<String, u64>> {
        self.rows.get(db)
    }

    fn compose_identity(&self, db: &str) -> Option<String> {
        let oid = self.dbs.get(db)?;
        let rows = self.rows_of(db)?;
        // Пустая таблица `installation` не даёт строки тождества.
        if rows.get("installation").copied().unwrap_or(0) == 0 {
            return None;
        }
        Some(identity_line(
            COMPOSE_SYSID,
            *oid,
            INSTALLATION,
            GENERATION,
            &self.compose_owner,
        ))
    }

    /// Полная заливка базы: все таблицы и строки из дампа.
    fn load_all(&mut self, db: &str) {
        self.rows.insert(db.to_owned(), self.dump_rows.clone());
    }

    /// Килл посреди `pg_restore`: схема создана целиком, данные залиты только в первые
    /// таблицы, остальные остаются с нулём строк.
    fn load_partial(&mut self, db: &str, tables: usize) {
        let rows = self
            .dump_rows
            .iter()
            .enumerate()
            .map(|(i, (name, count))| (name.clone(), if i < tables { *count } else { 0 }))
            .collect();
        self.rows.insert(db.to_owned(), rows);
    }

    /// Запись в нативную базу, пока хаб жив.
    fn native_write(&mut self, table: &str, rows: u64) {
        *self.native_rows.entry(table.to_owned()).or_default() += rows;
        self.events.push(format!("native write {table}"));
    }

    /// Перезагрузка хоста: поднимается только включённый юнит хаба, если его не
    /// блокирует drop-in ограждения; контейнеры с `restart: "no"` (хаб в ограждении)
    /// остаются лежать. Время запуска юнита systemd после перезагрузки не помнит.
    fn reboot(&mut self) {
        self.events.push("reboot".into());
        self.active_since.clear();
        self.compose_hub = None;
        if self.hub_enabled && !self.native_hub && !self.dropin_exists() {
            self.restart_native_hub();
        }
    }

    /// Нативное время запуска меняется, когда юнит поднимается снова.
    fn restart_native_hub(&mut self) {
        self.native_hub = true;
        self.active_since = format!("{}-again", self.active_since);
        self.events.push("native hub restarted".into());
    }

    fn dropin_exists(&self) -> bool {
        canterlot_ctl::adopt::fence_dropin_path(&self.layout).is_file()
    }

    /// Кто-то снял drop-in и запустил нативный хаб: ни ограждение, ни перезагрузка этого
    /// не допускают, поэтому состояние создаётся только руками.
    fn lift_fence_and_start_native_hub(&mut self) {
        let _ = fs::remove_file(canterlot_ctl::adopt::fence_dropin_path(&self.layout));
        self.restart_native_hub();
    }

    /// Файл (или каталог шарда), созданный живым нативным хабом после подготовки:
    /// владелец и права свои, а не установщика.
    fn native_hub_file(&mut self, rel: &str, mode: u32) -> PathBuf {
        let path = self.layout.root.join("etc/canterlot/attachments").join(rel);
        for parent in path.ancestors().skip(1) {
            if parent == self.layout.root.join("etc/canterlot/attachments") {
                break;
            }
            fs::create_dir_all(parent).unwrap();
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
            self.native_created.insert(parent.to_path_buf());
            self.owners
                .insert(parent.to_path_buf(), (NATIVE_UID, NATIVE_GID));
        }
        write(&path, b"blob");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        self.native_created.insert(path.clone());
        self.owners.insert(path.clone(), (NATIVE_UID, NATIVE_GID));
        path
    }

    fn table_rows_output(&self, db: &str) -> String {
        let mut out = String::new();
        for (name, count) in self.rows_of(db).into_iter().flatten() {
            let _ = writeln!(out, "{name} {count}");
        }
        out
    }

    fn handle(&mut self, cmd: &Cmd) -> Option<Output> {
        if self.rotate_cloud_key_on_chmod.is_some() && cmd.program == "chmod" && has(cmd, &["0640"])
        {
            let bytes = self.rotate_cloud_key_on_chmod.take().unwrap();
            fs::write(self.layout.root.join("etc/canterlot/cloud.key"), &bytes).unwrap();
            self.events.push("cloud key rotated".into());
        }
        if self.rotate_notify_token_on_chmod.is_some()
            && cmd.program == "chmod"
            && cmd
                .args
                .iter()
                .any(|arg| arg.ends_with("manifest/installation.toml"))
        {
            let bytes = self.rotate_notify_token_on_chmod.take().unwrap();
            fs::write(self.layout.root.join("etc/canterlot/gotify.token"), &bytes).unwrap();
            self.events.push("notify token rotated".into());
        }
        if cmd.program == "chmod"
            && cmd
                .args
                .iter()
                .any(|arg| arg.ends_with("manifest/installation.toml"))
            && let Some((path, bytes)) = self.rotate_model_benchmarks_on_chmod.take()
        {
            fs::write(&path, &bytes).unwrap();
            self.events.push("model benchmarks key rotated".into());
        }
        if let Some(text) = self.replace_db_url_on_chown.clone()
            && cmd.program == "chown"
            && cmd
                .args
                .iter()
                .any(|arg| arg.ends_with("etc/canterlot/hub/db.url"))
        {
            self.replace_db_url_on_chown = None;
            let path = self.layout.hub_etc().join("db.url");
            fs::write(&path, &text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            self.events.push("db.url replaced".into());
        }
        match cmd.program.as_str() {
            "df" => ok("Avail\n999999999999\n"),
            "chown" => {
                let out = self.must_exist(cmd);
                if out.as_ref().is_some_and(|o| o.status == 0)
                    && let Err(err) = self.record_owner(cmd)
                {
                    self.events.push(format!("physical chown failed: {err}"));
                    return failed();
                }
                out
            }
            "chgrp" | "chmod" => {
                let out = self.must_exist(cmd);
                if out.as_ref().is_some_and(|o| o.status == 0) {
                    self.apply_tree_change(cmd);
                }
                out
            }
            "stat" => self.stat(cmd),
            "find" => {
                if self.fail.contains("find") {
                    self.events.push("find failed".into());
                    return failed();
                }
                let found = self
                    .foreign_file
                    .as_ref()
                    .filter(|file| cmd.args.iter().any(|a| file.starts_with(a)));
                ok(found
                    .map(|f| format!("{}\n", f.display()))
                    .unwrap_or_default())
            }
            "systemctl" => self.systemctl(cmd),
            "id" => self.id(cmd),
            "getent" => self.getent(cmd),
            "runuser" => self.runuser(cmd),
            "sh" => self.redirect(cmd),
            "docker" => self.docker(cmd),
            // Нативный бинарь --version.
            _ if cmd.args == ["--version"] => ok(format!("canterlot-hub {VERSION}\n")),
            _ => None,
        }
    }

    /// Подделанный мир не угадывает: chown/chgrp/chmod по отсутствующему пути падают,
    /// как пали бы на настоящем хосте.
    fn must_exist(&mut self, cmd: &Cmd) -> Option<Output> {
        let Some(start) = cmd.args.iter().position(|a| a == "--") else {
            return failed();
        };
        let mut rest = &cmd.args[start + 1..];
        // `chgrp -- <group> <path>…`: группа идёт первой и путём не является.
        if cmd.program == "chgrp" && !cmd.args.iter().any(|a| a == "-R") {
            rest = &rest[1..];
        }
        for path in rest {
            if !Path::new(path).exists() {
                self.events.push(format!("{} missing {path}", cmd.program));
                return failed();
            }
        }
        ok("")
    }

    /// Рекурсивные `chgrp -R <gid> -- <путь>…` и `chmod -R g+rwX -- <путь>…` действуют
    /// как настоящие: группа записывается в учёт владельцев, права меняются на диске.
    /// Нерекурсивный `chgrp` меняет только названные пути.
    fn apply_tree_change(&mut self, cmd: &Cmd) {
        let Some(start) = cmd.args.iter().position(|a| a == "--") else {
            return;
        };
        let recursive = cmd.args.iter().any(|a| a == "-R");
        let mut rest = &cmd.args[start + 1..];
        let mut gid = None;
        if cmd.program == "chgrp" {
            // `chgrp -R <gid> -- пути` или `chgrp -- <gid> пути`.
            if recursive {
                gid = cmd.args.get(1).and_then(|g| g.parse::<u32>().ok());
            } else {
                gid = rest.first().and_then(|g| g.parse::<u32>().ok());
                rest = &rest[1..];
            }
        }
        for path in rest {
            let mut all = Vec::new();
            if recursive {
                walk(Path::new(path), &mut all);
            } else {
                all.push(PathBuf::from(path));
            }
            for entry in all {
                if let Some(gid) = gid {
                    self.owners
                        .entry(entry.clone())
                        .or_insert((NATIVE_UID, 0))
                        .1 = gid;
                }
                if cmd.program == "chmod" && recursive && has(cmd, &["g+rwX"]) {
                    let Ok(meta) = fs::symlink_metadata(&entry) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    let mode = meta.permissions().mode();
                    let mut mode = mode | 0o060;
                    if meta.is_dir() || mode & 0o111 != 0 {
                        mode |= 0o010;
                    }
                    fs::set_permissions(&entry, fs::Permissions::from_mode(mode)).unwrap();
                }
            }
        }
    }

    /// `chown -h <uid>:<gid> -- <path>…`; пустая часть оставляет прежнее значение.
    /// Группа почти всех путей только записывается в учёт владельцев. Настоящая смена
    /// группы — только для staged `hub/db.url` и только если fixture сам выбрал группу,
    /// которую тестовый процесс вправе назначить.
    fn record_owner(&mut self, cmd: &Cmd) -> Result<(), String> {
        let Some(start) = cmd.args.iter().position(|a| a == "--") else {
            return Ok(());
        };
        let Some(spec) = cmd.args.get(start.saturating_sub(1)) else {
            return Ok(());
        };
        let (user, group) = spec.split_once(':').unwrap_or((spec, ""));
        for path in &cmd.args[start + 1..] {
            let key = PathBuf::from(path);
            let entry = self.owners.entry(key.clone()).or_insert((NATIVE_UID, 0));
            if user == self.stat_owner {
                entry.0 = NATIVE_UID;
            } else if let Ok(uid) = user.parse() {
                entry.0 = uid;
            }
            if let Ok(gid) = group.parse() {
                entry.1 = gid;
            }
            let owner = *self.owners.get(&key).unwrap();
            if let Ok(gid) = group.parse()
                && self.physical_db_url_gid == Some(gid)
            {
                self.chown_staged_db_url(path, gid)?;
            }
            if let Some(final_path) = staged_final_path(Path::new(path)) {
                self.owners.insert(final_path, owner);
            }
        }
        Ok(())
    }

    /// Настоящая смена группы ровно у `<root>/etc/canterlot/hub/db.url`: путь сверяется
    /// с раскладкой, родители не символические, файл открыт без ссылок, обычный и с
    /// одной жёсткой ссылкой; `fchown` идёт по дескриптору. Остальные пути не трогаются.
    fn chown_staged_db_url(&self, path: &str, gid: u32) -> Result<(), String> {
        let expected = self.layout.hub_etc().join("db.url");
        if Path::new(path) != expected {
            return Ok(());
        }
        let parent = expected
            .parent()
            .ok_or_else(|| "db.url has no parent".to_string())?;
        let rel = parent
            .strip_prefix(&self.layout.root)
            .map_err(|_| "db.url parent is outside the fixture root".to_string())?;
        let mut current = self.layout.root.clone();
        for part in rel.components() {
            current.push(part);
            let meta = fs::symlink_metadata(&current)
                .map_err(|err| format!("db.url parent {}: {err}", current.display()))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "db.url parent {} is not a plain directory",
                    current.display()
                ));
            }
        }
        let fd = rustix::fs::openat2(
            rustix::fs::CWD,
            &expected,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
            rustix::fs::ResolveFlags::NO_SYMLINKS | rustix::fs::ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|err| format!("cannot open db.url without symlinks: {err}"))?;
        let file = std::fs::File::from(fd);
        let meta = file
            .metadata()
            .map_err(|err| format!("cannot stat opened db.url: {err}"))?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != rustix::process::geteuid().as_raw()
        {
            return Err("db.url is not a private one-link fixture file".into());
        }
        rustix::fs::fchown(&file, None, Some(rustix::process::Gid::from_raw(gid)))
            .map_err(|err| format!("cannot assign the fixture group to db.url: {err}"))
    }

    /// Доступ на чтение для процесса с данным uid и gid по правам файла на диске и
    /// владельцу, записанному `chown` и `chgrp`.
    fn readable_by(&self, path: &Path, uid: u32, gid: u32) -> bool {
        self.can(path, uid, gid, 0o4)
    }

    /// Нужные биты доступа (`4` чтение, `2` запись, `1` обход) для данного uid и gid.
    fn can(&self, path: &Path, uid: u32, gid: u32, need: u32) -> bool {
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        let mode = meta.permissions().mode();
        let (owner, group) = self.owners.get(path).copied().unwrap_or((0, 0));
        let shift = if uid == owner {
            6
        } else if gid == group {
            3
        } else {
            0
        };
        (mode >> shift) & need == need
    }

    /// Может ли служба с uid/gid нативной учётной записи обойти родителей и прочитать
    /// файл. Владелец файла берётся из виртуальной карты фикстуры, родители — из
    /// настоящих прав временного каталога.
    fn service_can(&self, path: &Path) -> bool {
        for parent in path.ancestors().skip(1) {
            if parent == Path::new("/") {
                break;
            }
            let Ok(meta) = fs::metadata(parent) else {
                return false;
            };
            let mode = meta.permissions().mode();
            let shift = if NATIVE_UID == meta.uid() {
                6
            } else if NATIVE_GID == meta.gid() {
                3
            } else {
                0
            };
            if (mode >> shift) & 1 == 0 {
                return false;
            }
        }
        self.can(path, NATIVE_UID, NATIVE_GID, 0o4)
    }

    fn stat(&mut self, cmd: &Cmd) -> Option<Output> {
        let format = cmd.args.get(1)?;
        let owner_of = |world: &World, path: &Path| {
            world
                .owners
                .get(path)
                .copied()
                .map(|(uid, _)| match uid {
                    0 => "root".to_owned(),
                    uid if uid == NATIVE_UID => world.stat_owner.clone(),
                    uid => format!("uid{uid}"),
                })
                .unwrap_or_else(|| world.stat_owner.clone())
        };
        if format == "%U" {
            // Владелец пути, записанный `chown` или заранее заданный синтетикой; без
            // записи — учётная запись службы, как у обычных нативных файлов.
            let path = PathBuf::from(cmd.args.last()?);
            return ok(format!("{}\n", owner_of(self, &path)));
        }
        if format == "%U:%g:%a" {
            let path = PathBuf::from(cmd.args.last()?);
            let owner = owner_of(self, &path);
            let gid = self.owners.get(&path).map(|(_, gid)| *gid).unwrap_or(0);
            let mode = fs::metadata(&path).ok()?.permissions().mode() & 0o777;
            return ok(format!("{owner}:{gid}:{mode:o}\n"));
        }
        if format == "%u:%g:%a" {
            let path = PathBuf::from(cmd.args.last()?);
            let meta = fs::metadata(&path).ok()?;
            let (uid, gid) = self
                .owners
                .get(&path)
                .copied()
                .unwrap_or((NATIVE_UID, NATIVE_GID));
            let mode = meta.permissions().mode() & 0o777;
            return ok(format!("{uid}:{gid}:{mode:o}\n"));
        }
        ok("socket|660|980|0\n")
    }

    fn systemctl(&mut self, cmd: &Cmd) -> Option<Output> {
        if has(cmd, &["show", "-p", "User"]) {
            return ok("canterlot\n");
        }
        if has(cmd, &["show", "-p", "Group"]) {
            return ok(format!("{}\n", self.unit_group));
        }
        if has(cmd, &["show", "-p", "SupplementaryGroups"]) {
            return ok(format!("{}\n", self.unit_supplementary_groups));
        }
        if has(cmd, &["show", "-p", "ActiveEnterTimestamp"]) {
            return ok(format!("{}\n", self.active_since));
        }
        if has(cmd, &["is-enabled", "canterlot-hub"]) {
            return if self.hub_enabled {
                ok("enabled\n")
            } else {
                Some(Output::failed(1, "disabled"))
            };
        }
        if has(cmd, &["is-enabled"]) {
            return ok("enabled\n");
        }
        if has(cmd, &["enable", "canterlot-hub"]) {
            self.events.push("enable canterlot-hub".into());
            self.hub_enabled = true;
            return ok("");
        }
        if has(cmd, &["disable", "canterlot-hub"]) {
            self.events.push("unit canterlot-hub disabled".into());
            self.hub_enabled = false;
            return ok("");
        }
        if has(cmd, &["is-active", "canterlot-hub"]) {
            return if self.native_hub {
                ok("active\n")
            } else {
                Some(Output::failed(3, "inactive"))
            };
        }
        if has(cmd, &["is-active", "postgresql"]) {
            return if self.pg_running {
                ok("active\n")
            } else {
                Some(Output::failed(3, "inactive"))
            };
        }
        if has(cmd, &["daemon-reload"]) {
            self.events.push(format!(
                "daemon-reload dropin={}",
                if self.dropin_exists() {
                    "present"
                } else {
                    "absent"
                }
            ));
            return ok("");
        }
        if has(cmd, &["stop", "canterlot-hub"]) {
            self.events
                .push(format!("stop native hub maintenance={}", self.maint()));
            self.native_hub = false;
            if !self.hub_enabled {
                // Выключенный, остановленный юнит, на который никто не ссылается,
                // systemd выгружает вместе с его состоянием.
                self.active_since.clear();
            }
            return ok("");
        }
        if has(cmd, &["start", "canterlot-hub"]) {
            if self.dropin_exists() {
                // Условие drop-in'а не выполнено: `start` успешен, юнит неактивен.
                self.events
                    .push("start native hub skipped by the fence".into());
                return ok("");
            }
            self.events
                .push(format!("start native hub maintenance={}", self.maint()));
            self.native_hub = true;
            self.active_since = format!("{}-start", self.active_since);
            return ok("");
        }
        if has(cmd, &["start", "postgresql"]) {
            self.events.push("start native postgresql".into());
            self.pg_running = true;
            return ok("");
        }
        if has(cmd, &["disable", "--now", "canterlot-hub"]) {
            if self.fail.remove("disable") {
                self.events.push("disable canterlot-hub failed".into());
                return Some(Output::failed(1, "simulated failure"));
            }
            self.events.push("disable canterlot-hub".into());
            self.hub_enabled = false;
            self.native_hub = false;
            return ok("");
        }
        if has(cmd, &["disable", "--now", "postgresql"]) {
            self.events.push("disable postgresql".into());
            self.pg_running = false;
            if self.fail.remove("disable_pg_after") {
                // Служба остановлена, но команда вернула ошибку (например, на ссылках).
                return Some(Output::failed(1, "simulated failure"));
            }
            return ok("");
        }
        failed()
    }

    fn id(&mut self, cmd: &Cmd) -> Option<Output> {
        match cmd.args.first().map(String::as_str) {
            Some("-u") => ok(format!("{NATIVE_UID}\n")),
            Some("-g") => ok(format!("{NATIVE_GID}\n")),
            Some("-G") => ok(format!("{NATIVE_GID}\n")),
            _ => failed(),
        }
    }

    fn getent(&mut self, cmd: &Cmd) -> Option<Output> {
        match (
            cmd.args.first().map(String::as_str),
            cmd.args.get(1).map(String::as_str),
        ) {
            (Some("group"), Some("canterlot")) => ok(format!("canterlot:x:{NATIVE_GID}:\n")),
            _ => failed(),
        }
    }

    fn runuser(&mut self, cmd: &Cmd) -> Option<Output> {
        if has(cmd, &["test"]) {
            let path = cmd.args.last()?;
            if self.fail.contains("unreadable") {
                self.events.push(format!("native unreadable {path}"));
                return failed();
            }
            return if self.can(Path::new(path), NATIVE_UID, NATIVE_GID, 0o4) {
                ok("")
            } else {
                self.events.push(format!("native cannot read {path}"));
                failed()
            };
        }
        if has(cmd, &["timeout", "10", "sh", "-c"]) {
            let path = Path::new(cmd.args.last()?);
            if self.fail.contains("service_unreadable") || !self.service_can(path) {
                self.events
                    .push(format!("native cannot read {}", path.display()));
                return failed();
            }
            let meta = fs::metadata(path).ok()?;
            let bytes = fs::read(path).ok()?;
            return ok(format!(
                "{}:{}:{}:{}:{}:{}:{:o}\n{}  -\n",
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.nlink(),
                meta.uid(),
                meta.gid(),
                meta.permissions().mode() & 0o777,
                hex(&Sha256::digest(&bytes))
            ));
        }
        self.native_psql(cmd)
    }

    fn native_psql(&mut self, cmd: &Cmd) -> Option<Output> {
        let sql = stdin(cmd);
        if !self.pg_running {
            self.events.push("native psql while stopped".into());
            return failed();
        }
        if sql.contains("pg_control_system") && !sql.contains("from installation") {
            self.events.push("native source check".into());
            if let Some(index) = cmd.args.iter().position(|arg| arg == "-h")
                && let Some(host) = cmd.args.get(index + 1)
            {
                self.source_hosts.push(host.clone());
            }
            return ok(format!("{}|{}\n", self.source_sysid, self.source_oid));
        }
        if sql.contains("pg_database_size") {
            return ok("1024\n");
        }
        if sql.contains("pg_stat_activity") {
            // Работающий хаб держит соединения; после остановки они закрываются.
            return ok(if self.native_hub { "2\n" } else { "0\n" });
        }
        if sql.contains("datname not in (") {
            let mut out = String::new();
            for name in &self.other_databases {
                let _ = writeln!(out, "{name}");
            }
            return ok(out);
        }
        if sql.contains("query_to_xml") {
            let mut out = String::new();
            for (name, count) in &self.native_rows {
                let _ = writeln!(out, "{name} {count}");
            }
            return ok(out);
        }
        if sql.contains("_sqlx_migrations") {
            return ok("1 aa 1\n2 bb 1\n");
        }
        if sql.contains("pg_tables") {
            return ok(format!("{}\n", self.native_rows.len()));
        }
        if sql.contains("from installation") && sql.contains("pg_control_system") {
            if !self.native_hub {
                self.events.push("native identity".into());
            }
            return ok(self.native_identity());
        }
        ok("")
    }

    /// `sh -c … <file>`: дамп в файл и `pg_restore`, который читает файл с диска.
    fn redirect(&mut self, cmd: &Cmd) -> Option<Output> {
        let file = PathBuf::from(cmd.args.get(3)?.clone());
        let program = cmd.args.get(4)?.clone();
        let inner = &cmd.args[5..];
        let joined = inner.join(" ");
        if program == "runuser" {
            if joined.contains("pg_dump") {
                if self.fail.contains("dump") {
                    fs::write(&file, "PGDMP partial").unwrap();
                    self.events.push("dump failed".into());
                    return failed();
                }
                self.dump_count += 1;
                self.dump_rows = self.native_rows.clone();
                self.events.push("dump".into());
                fs::write(&file, "PGDMP fake").unwrap();
                if std::mem::take(&mut self.restart_during_dump) {
                    // Хаб поднялся, пока шёл дамп, и записал в базу уже после снимка.
                    self.lift_fence_and_start_native_hub();
                    self.native_write("sessions", 1);
                }
                return ok("");
            }
            assert!(file.is_file(), "native pg_restore reads {file:?}");
            if joined.contains("--list") {
                return ok("; TABLE public _sqlx_migrations postgres\n");
            }
            if joined.contains("/dev/null") {
                return ok("");
            }
            return failed();
        }
        assert!(file.is_file(), "compose pg_restore reads {file:?}");
        if joined.contains("--exit-on-error") {
            let db = inner
                .iter()
                .position(|a| a == "-d")
                .map(|i| inner[i + 1].clone())?;
            if !self.dbs.contains_key(&db) {
                return failed();
            }
            if self.fail.contains("restore") {
                self.events.push("restore failed".into());
                return failed();
            }
            let tables = self.restore_stop_after.take().unwrap_or(TABLES.len());
            if tables < TABLES.len() {
                self.load_partial(&db, tables);
                self.events.push(format!("restore {db} interrupted"));
                return Some(Output::failed(137, "killed"));
            }
            self.restore_count += 1;
            self.load_all(&db);
            self.events.push(format!("restore {db}"));
            return ok("");
        }
        failed()
    }

    fn docker(&mut self, cmd: &Cmd) -> Option<Output> {
        let fenced = cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"));
        if has(cmd, &["compose", "version"]) {
            return ok("");
        }
        if has(cmd, &["config"]) {
            if self.fail.contains("config") {
                self.events.push("compose config failed".into());
                return failed();
            }
            return Some(self.check_compose_files(cmd));
        }
        if has(cmd, &["up"]) {
            if self.check_compose_files(cmd).status != 0 {
                return failed();
            }
            let up = |world: &mut World, name: &str| match name {
                "postgres" => {
                    // Проверка кластера в подготовке идёт при работающем нативном хабе.
                    world.events.push(
                        if world.native_hub {
                            "prepare check up postgres"
                        } else {
                            "compose up postgres"
                        }
                        .into(),
                    );
                    ok("")
                }
                "hub" => {
                    let version = world.compose_version();
                    world.events.push(format!(
                        "compose up hub {version} {} maintenance={}",
                        if fenced { "fenced" } else { "public" },
                        world.maint()
                    ));
                    if world.fail.contains("candidate") {
                        world.compose_hub = None;
                        return ok("");
                    }
                    world.compose_hub = Some(version);
                    ok("")
                }
                "caddy" => {
                    world.events.push("compose up caddy".into());
                    world.caddy_up = true;
                    ok("")
                }
                _ => failed(),
            };
            let mut handled = false;
            for name in ["postgres", "hub", "caddy"] {
                if cmd.args.iter().any(|a| a == name) {
                    handled = true;
                    if up(self, name).is_none() {
                        return failed();
                    }
                }
            }
            return if handled { ok("") } else { failed() };
        }
        if has(cmd, &["pull"]) {
            self.events.push("compose pull".into());
            return if self.fail.contains("pull") {
                failed()
            } else {
                ok("")
            };
        }
        if has(cmd, &["stop", "postgres"]) {
            self.events.push("prepare check stopped postgres".into());
            return ok("");
        }
        if has(cmd, &["stop"]) {
            if self.fail.remove("stop") {
                self.events.push("compose stop failed".into());
                return failed();
            }
            self.events.push("compose stop".into());
            self.compose_hub = None;
            self.caddy_up = false;
            return ok("");
        }
        if has(cmd, &["ps", "--status", "running"]) {
            let mut out = String::new();
            if self.compose_hub.is_some() {
                out.push_str("hubcontainer\n");
            }
            if self.caddy_up {
                out.push_str("caddycontainer\n");
            }
            return ok(out);
        }
        if has(cmd, &["down"]) {
            if self.fail.remove("down") {
                self.events.push("compose down failed".into());
                return failed();
            }
            self.events.push("compose down".into());
            self.compose_hub = None;
            self.caddy_up = false;
            return ok("");
        }
        if has(cmd, &["run"]) && has(cmd, &["migrations", "manifest"]) {
            return ok(self.migrations_manifest.clone().unwrap_or_else(|| {
                "{\"migrations\":[{\"version\":1,\"description\":\"m\",\"checksum\":\"aa\"},{\"version\":2,\"description\":\"m\",\"checksum\":\"bb\"}]}\n".into()
            }));
        }
        if has(cmd, &["exec", "-T", "postgres", "pg_isready"]) {
            return ok("");
        }
        if has(cmd, &["exec", "-T", "postgres", "psql"]) {
            let db = arg_after(cmd, "-d").unwrap_or_default();
            return self.compose_sql(&db, &stdin(cmd));
        }
        if has(cmd, &["exec", "-T", "hub"]) && has(cmd, &["probe"]) {
            let version = self.compose_hub.clone().unwrap_or_else(|| VERSION.into());
            if self.fail.contains("candidate") {
                self.events.push(format!("probe not ready {version}"));
                return ok(probe_json(false, &version));
            }
            self.events.push(format!("probe ok {version}"));
            return ok(probe_json(true, &version));
        }
        if has(cmd, &["ps", "--all", "--format", "{{.State}}"]) {
            return ok(if self.fail.contains("candidate") {
                "exited\n"
            } else if self.compose_hub.is_some() {
                "running\n"
            } else {
                ""
            });
        }
        if has(cmd, &["logs"]) {
            return ok("hub log\n");
        }
        failed()
    }

    /// Файлы compose и все их bind-монтирования должны существовать: Docker создал бы
    /// каталоги молча, а секрет-файл — нет; подделанный мир падает на любом.
    fn check_compose_files(&mut self, cmd: &Cmd) -> Output {
        let files: Vec<&String> = cmd
            .args
            .windows(2)
            .filter(|w| w[0] == "-f")
            .map(|w| &w[1])
            .collect();
        if files.is_empty() {
            return Output::failed(1, "no compose file");
        }
        for file in files {
            let Ok(text) = fs::read_to_string(file) else {
                self.events.push(format!("compose file missing {file}"));
                return Output::failed(1, "compose file missing");
            };
            for line in text.lines() {
                let Some(rest) = line.trim().strip_prefix("- ") else {
                    continue;
                };
                // Как разбирает YAML compose: закавыченный скаляр обязан кончаться на
                // закрывающей кавычке, иначе `- "a:b":ro` не разбирается вовсе.
                let Some(rest) = yaml_scalar(rest) else {
                    self.events.push(format!("invalid yaml scalar {line}"));
                    return Output::failed(1, "yaml: did not find expected key");
                };
                if !rest.starts_with('/') {
                    continue;
                }
                let host = rest.split(':').next().unwrap_or(&rest);
                if !self.mount_exists(host) {
                    self.events.push(format!("mount missing {host}"));
                    return Output::failed(1, "mount missing");
                }
            }
        }
        Output::ok("")
    }

    /// Пути в compose абсолютные (`/etc/canterlot/…`), а тесты живут во временном корне:
    /// тот же путь разрешается и от корня установки.
    fn mount_exists(&self, path: &str) -> bool {
        if Path::new(path).exists() {
            return true;
        }
        path.strip_prefix('/')
            .is_some_and(|rel| self.layout.root.join(rel).exists())
    }

    fn compose_version(&self) -> String {
        let text = fs::read_to_string(self.layout.compose_dir().join("compose.yaml")).unwrap();
        let start = text.find("/opt/canterlot/hub/releases/").unwrap() + 28;
        text[start..].split(':').next().unwrap().to_owned()
    }

    /// Хаб в compose держит соединения с живой базой: `DROP` и `RENAME` базы с активными
    /// клиентами сервер отвергает.
    fn has_clients(&self, db: &str) -> bool {
        db == "canterlot" && self.compose_hub.is_some()
    }

    fn can_drop(&mut self, db: &str) -> bool {
        if self.fail.contains("drop") {
            self.events.push(format!("drop {db} failed"));
            return false;
        }
        if self.has_clients(db) {
            self.events
                .push(format!("drop {db} refused: active clients"));
            return false;
        }
        true
    }

    fn compose_sql(&mut self, db: &str, sql: &str) -> Option<Output> {
        let lower = sql.to_lowercase();
        // role_sql передаёт пароль только hex-ом в stdin: подделанный мир сохраняет его,
        // чтобы тест сравнил роль с staged `hub/db.url`, но никуда не печатает.
        if lower.contains("create role canterlot")
            && let Some(hex) = sql
                .split("decode('")
                .nth(1)
                .and_then(|rest| rest.split('\'').next())
        {
            let mut bytes = Vec::with_capacity(hex.len() / 2);
            for i in (0..hex.len()).step_by(2) {
                let Ok(byte) = u8::from_str_radix(hex.get(i..i + 2)?, 16) else {
                    return failed();
                };
                bytes.push(byte);
            }
            self.role_password = String::from_utf8(bytes).ok();
            self.events.push("compose role".into());
        }
        if lower.contains("pg_database_size") {
            return ok("1024\n");
        }
        if lower.contains("from installation") {
            self.events.push(format!("compose identity {db}"));
            return match self.compose_identity(db) {
                Some(line) => ok(line),
                None => failed(),
            };
        }
        if lower.contains("query_to_xml") {
            return if self.rows_of(db).is_some() {
                ok(self.table_rows_output(db))
            } else {
                failed()
            };
        }
        if lower.contains("_sqlx_migrations") {
            return if self
                .rows_of(db)
                .is_some_and(|rows| rows.contains_key("_sqlx_migrations"))
            {
                ok("1 aa 1\n2 bb 1\n")
            } else {
                failed()
            };
        }
        if lower.starts_with("select system_identifier from pg_control_system") {
            return ok(format!("{COMPOSE_SYSID}\n"));
        }
        if lower.contains("pg_tables") {
            return match self.rows_of(db) {
                Some(rows) => ok(format!("{}\n", rows.len())),
                // Таблиц ещё нет: пустая база compose.
                None => ok("0\n"),
            };
        }
        if lower.contains("from pg_database where datname in") {
            let mut out = String::new();
            for (name, oid) in &self.dbs {
                if sql.contains(&format!("'{name}'")) {
                    let _ = writeln!(out, "{name}|{oid}");
                }
            }
            return ok(out);
        }
        if lower.contains("from pg_database where datname ~") {
            let mut out = String::new();
            for name in self.dbs.keys() {
                if name.starts_with("canterlot_restore_") || name.starts_with("canterlot_failed_") {
                    let _ = writeln!(out, "{name}");
                }
            }
            return ok(out);
        }
        if lower.contains("drop database %i") {
            // `select format(...) from pg_database where datname = '<имя>' and oid = <oid>`:
            // `DROP` выполняется, только если база с таким именем имеет такой oid.
            let name = sql
                .split("datname = '")
                .nth(1)
                .and_then(|t| t.split('\'').next());
            let oid = sql
                .split("oid = ")
                .nth(1)
                .and_then(|t| t.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|t| t.parse::<u32>().ok());
            let (Some(name), Some(oid)) = (name, oid) else {
                return failed();
            };
            if self.dbs.get(name) == Some(&oid) {
                if !self.can_drop(name) {
                    return failed();
                }
                self.dbs.remove(name);
                self.rows.remove(name);
                self.events.push(format!("drop compose database {name}"));
            }
            return ok("");
        }
        if lower.contains("as user_objects") {
            return match self.rows_of(db) {
                Some(rows) => ok(format!(
                    "{}\n",
                    rows.len() as u64 + self.extra_objects.get(db).copied().unwrap_or(0)
                )),
                None if self.dbs.contains_key(db) => ok(format!(
                    "{}\n",
                    self.extra_objects.get(db).copied().unwrap_or(0)
                )),
                None => failed(),
            };
        }
        if lower.starts_with("drop database if exists") {
            let Some(name) = quoted(sql).into_iter().next() else {
                return failed();
            };
            if !self.can_drop(&name) {
                return failed();
            }
            self.dbs.remove(&name);
            self.rows.remove(&name);
            self.events.push(format!("drop compose database {name}"));
            return ok("");
        }
        if lower.contains("create database") {
            let name = quoted(sql)
                .into_iter()
                .next()
                .unwrap_or_else(|| "canterlot".into());
            if !self.dbs.contains_key(&name) {
                self.dbs
                    .insert(name.clone(), COMPOSE_OID + self.dbs.len() as u32 + 1);
                self.events.push(format!("create compose database {name}"));
            }
            return ok("");
        }
        if lower.starts_with("begin;") {
            let names = quoted(sql);
            let [from1, to1, from2, to2] = names.as_slice() else {
                return failed();
            };
            let mut dbs = self.dbs.clone();
            for (from, to) in [(from1, to1), (from2, to2)] {
                if self.has_clients(from) {
                    self.events
                        .push(format!("rename {from} refused: active clients"));
                    return failed();
                }
                let Some(oid) = dbs.remove(from) else {
                    return failed();
                };
                if dbs.contains_key(to) {
                    return failed();
                }
                dbs.insert(to.clone(), oid);
            }
            self.dbs = dbs;
            let mut rows = BTreeMap::new();
            for name in std::mem::take(&mut self.rows) {
                if &name.0 == from1 {
                    rows.insert(to1.clone(), name.1);
                } else if &name.0 == from2 {
                    rows.insert(to2.clone(), name.1);
                } else {
                    rows.insert(name.0, name.1);
                }
            }
            self.rows = rows;
            self.events
                .push(format!("swap {from1}->{to1} {from2}->{to2}"));
            return ok("");
        }
        failed()
    }
}

/// Путь и всё, что под ним лежит.
fn walk(path: &Path, out: &mut Vec<PathBuf>) {
    out.push(path.to_path_buf());
    if path.is_dir()
        && let Ok(entries) = fs::read_dir(path)
    {
        for entry in entries.filter_map(Result::ok) {
            walk(&entry.path(), out);
        }
    }
}

/// Значение элемента списка YAML: целиком закавыченный скаляр или простой текст. После
/// закрывающей кавычки допустим только комментарий.
fn yaml_scalar(text: &str) -> Option<String> {
    let text = text.trim();
    let Some(quote) = text.chars().next().filter(|c| *c == '"' || *c == '\'') else {
        return Some(text.to_owned());
    };
    let mut out = String::new();
    let mut chars = text[1..].char_indices();
    while let Some((i, c)) = chars.next() {
        if c == '\\' && quote == '"' {
            out.push(chars.next()?.1);
        } else if c == quote {
            let rest = text[1 + i + 1..].trim();
            return (rest.is_empty() || rest.starts_with('#')).then_some(out);
        } else {
            out.push(c);
        }
    }
    None
}

fn world_runner(world: Arc<Mutex<World>>) -> FakeRunner {
    let runner = FakeRunner::new();
    let inner = world.clone();
    runner.respond(move |cmd| inner.lock().unwrap().handle(cmd));
    runner
}

fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, name, *data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Пароль роли из staged `hub/db.url` установщика.
fn staged_role_password(fx: &Fixture) -> String {
    canterlot_ctl::adopt::credential::parse(
        &fs::read_to_string(fx.layout.hub_etc().join("db.url")).unwrap(),
    )
    .unwrap()
}

fn bundle_dir(root: &Path, name: &str, hub: &[u8], web: &[(&str, &[u8])]) -> PathBuf {
    bundle_dir_version(root, name, VERSION, hub, web)
}

fn bundle_dir_version(
    root: &Path,
    name: &str,
    version: &str,
    hub: &[u8],
    web: &[(&str, &[u8])],
) -> PathBuf {
    bundle_dir_archives(
        root,
        name,
        version,
        &tar_gz(&[("canterlot-hub", hub)]),
        &tar_gz(web),
    )
}

fn bundle_dir_archives(
    root: &Path,
    name: &str,
    version: &str,
    hub_archive: &[u8],
    web_archive: &[u8],
) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            format!("canterlot-hub-{version}-x86_64-linux-gnu.tar.gz"),
            hub_archive.to_vec(),
        ),
        (
            format!("canterlot-web-{version}.tar.gz"),
            web_archive.to_vec(),
        ),
        (
            format!("canterlot-csp-{version}.txt"),
            b"default-src 'self'; connect-src 'self' wss://chat.example.com\n".to_vec(),
        ),
    ];
    let mut sums = String::new();
    for (name, body) in &files {
        let _ = writeln!(sums, "{}  {name}", hex(&Sha256::digest(body)));
        fs::write(dir.join(name), body).unwrap();
    }
    fs::write(dir.join("SHA256SUMS"), sums).unwrap();
    fs::write(dir.join("RELEASE"), format!("version={version}\n")).unwrap();
    dir
}

fn tar_gz_symlink(name: &str, target: &str) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_link_name(target).unwrap();
    header.set_cksum();
    builder
        .append_data(&mut header, name, std::io::empty())
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

fn web_files() -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("200.html", b"new" as &[u8]),
        ("_app/version.json", b"{\"version\":\"a\"}\n"),
        ("_app/immutable/new.js", b"new js"),
        ("_app/immutable/new.js.br", b"new js br"),
    ]
}

fn release_dir(root: &Path) -> PathBuf {
    bundle_dir(root, "dist", b"hub", &web_files())
}

/// Нативная установка: конфигурация, секреты, TLS, манифест и данные.
fn native(root: &Path) -> PathBuf {
    let dir = root.join("etc/canterlot");
    let socket = root.join("run/canterlot-speech/speech.sock");
    let hub_toml = format!(
        r#"database_url_file = "db.url"
grpc_listen = "192.0.2.10:7443"
tls_cert = "tls/hub.crt"
tls_key = "tls/hub.key"
tls_ca = "tls/ca.crt"
manifest = "manifest/installation.toml"

[http]
listen = "192.0.2.10:8080"
trusted_proxies = ["192.0.2.20/32"]
owner_login = "owner"
allowed_origins = ["https://chat.example.com"]
proxy_secret_file = "proxy.secret"

[auth]
rp_id = "chat.example.com"

[auth.geoip]
path = "geoip/dbip-city-lite.mmdb"

[attachments]
blob_dir = "attachments"

[notify.gotify]
url = "https://gotify.example.com"
token_file = "gotify.token"

[dictation]
enabled = true
socket = "{}"

[enroll]
grpc_endpoint = "hub.example.internal:7443"

[limits]
weekly_reserve_pct = 95
"#,
        socket.display()
    );
    write(&dir.join("hub.toml"), &hub_toml);
    write(
        &dir.join("db.url"),
        "postgres://canterlot:s3cr%40t@127.0.0.1:5432/canterlot\n",
    );
    write(&dir.join("proxy.secret"), "proxy-secret-bytes");
    let ca = canterlot_ctl::tls::new_ca().unwrap();
    canterlot_ctl::tls::save_ca(&Layout::new(root.to_path_buf(), None), &ca).unwrap();
    let (cert, key) = canterlot_ctl::tls::issue_hub_cert(
        &ca,
        &canterlot_ctl::tls::hub_names(&["hub.example.internal".into()]),
    )
    .unwrap();
    write(&dir.join("tls/hub.crt"), &cert);
    write(&dir.join("tls/hub.key"), &key);
    write(&dir.join("tls/ca.crt"), &ca.cert_pem);
    write(
        &dir.join("manifest/installation.toml"),
        format!(
            "installation_id = \"{INSTALLATION}\"\nrestore_generation = \"{GENERATION}\"\nrestore_in_progress = false\n"
        ),
    );
    fs::create_dir_all(dir.join("attachments")).unwrap();
    write(&dir.join("attachments/file.bin"), b"attachment");
    write(&dir.join("geoip/dbip-city-lite.mmdb"), b"geo");
    write(&dir.join("gotify.token"), b"token");
    fs::create_dir_all(socket.parent().unwrap()).unwrap();

    // Нативная ссылка current и её бинарь: их перенос трогать не должен.
    let native_release = root.join("opt/canterlot/releases/0123456789ab");
    write(&native_release.join("bin/canterlot-hub"), b"native");
    fs::create_dir_all(root.join("opt/canterlot")).unwrap();
    symlink("releases/0123456789ab", root.join("opt/canterlot/current")).unwrap();
    dir.join("hub.toml")
}

/// Прежние сборки PWA с веб-хоста: неизменяемый чанк, который ещё грузит открытая вкладка.
fn previous_web(root: &Path) -> PathBuf {
    let dir = root.join("previous-web/1.6.0");
    write(&dir.join("_app/immutable/old.js"), b"old js");
    dir
}

struct Fixture {
    dir: tempfile::TempDir,
    layout: Layout,
    runner: FakeRunner,
    world: Arc<Mutex<World>>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let layout = Layout::new(root.clone(), None);
        assert!(native(&root).is_file());
        // Раскладка нативной установки: /etc и /etc/canterlot — обычные 0755, как на
        // хосте; временный корень создаёт их с umask группы.
        for path in [root.join("etc"), root.join("etc/canterlot")] {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let world = Arc::new(Mutex::new(World::new(layout.clone())));
        let runner = world_runner(world.clone());
        Self {
            dir,
            layout,
            runner,
            world,
        }
    }

    /// Нативная база без пароля: состояние установки получает владельца и группу,
    /// которые тестовый процесс действительно может назначить файлу. Так проверка
    /// конечной группы после `chown` не подменяется ослаблением настоящих правил.
    fn passwordless() -> Self {
        Self::new().with_passwordless_url("postgresql:///canterlot?user=canterlot")
    }

    fn with_passwordless_url(self, url: &str) -> Self {
        fs::write(
            self.layout.root.join("etc/canterlot/db.url"),
            format!("{url}\n"),
        )
        .unwrap();
        let euid = rustix::process::geteuid().as_raw();
        let gid = self.writable_group();
        self.world.lock().unwrap().physical_db_url_gid = Some(gid);
        write(
            &self.layout.install_toml(),
            format!(
                "format = {}\nhub_uid = {euid}\nhub_gid = {gid}\n\n[components]\npostgres = true\nhub = true\nweb = true\ncaddy = true\n",
                canterlot_ctl::state::FORMAT
            ),
        );
        self
    }

    /// Ключ Gotify как на настоящей установке: обычный файл `root:<служба>` `0640`,
    /// который нативная учётная запись читает по группе, а группа хаба другая.
    fn root_owned_notify_token(&self, bytes: &[u8]) -> PathBuf {
        let path = self.layout.root.join("etc/canterlot/gotify.token");
        write(&path, bytes);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        self.world().owners.insert(path.clone(), (0, NATIVE_GID));
        path
    }

    /// Ключ справочных данных Artificial Analysis как в нативной установке: обычный
    /// файл `root:<служба>` `0640`, вне уже смонтированных каталогов.
    fn root_owned_model_benchmarks_key(&self, bytes: &[u8]) -> PathBuf {
        let path = self.layout.root.join("srv/native/model-benchmarks.key");
        write(&path, bytes);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        self.world().owners.insert(path.clone(), (0, NATIVE_GID));
        path
    }

    /// Добавляет необязательную таблицу в нативный `hub.toml`; остальные настройки
    /// остаются прежними, как у установки, которая уже включила справочные данные.
    fn configure_model_benchmarks(&self, source: &Path, refresh_hours: u64, url: &str) {
        let config = self.layout.root.join("etc/canterlot/hub.toml");
        let text = fs::read_to_string(&config).unwrap()
            + &format!(
                "\n[model_benchmarks]\nkey_file = {:?}\nrefresh_hours = {refresh_hours}\nurl = {url:?}\n",
                source.display().to_string()
            );
        fs::write(config, text).unwrap();
    }

    /// Путь копии ключа справочных данных внутри каталога конфигурации хаба.
    fn model_benchmarks_copy(&self) -> PathBuf {
        self.layout.model_benchmarks_key()
    }

    fn writable_group(&self) -> u32 {
        let egid = rustix::process::getegid().as_raw();
        for group in rustix::process::getgroups().unwrap_or_default() {
            let gid = group.as_raw();
            if gid == egid {
                continue;
            }
            let probe = self.layout.root.join(".adopt-group-probe");
            if fs::write(&probe, b"probe").is_ok()
                && std::os::unix::fs::chown(&probe, None, Some(gid)).is_ok()
            {
                let _ = fs::remove_file(&probe);
                return gid;
            }
            let _ = fs::remove_file(&probe);
        }
        egid
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    fn events(&self) -> Vec<String> {
        self.world().events.clone()
    }

    fn args(&self, phase: AdoptPhase) -> AdoptArgs {
        self.args_from(phase, release_dir(self.dir.path()))
    }

    fn args_from(&self, phase: AdoptPhase, from_dir: PathBuf) -> AdoptArgs {
        AdoptArgs {
            phase,
            version: None,
            from_dir: Some(from_dir),
            previous_web: Some(previous_web(self.dir.path())),
            grpc_endpoint: None,
        }
    }

    async fn run_args(&self, args: AdoptArgs) -> Result<AdoptReport, CtlError> {
        adopt(&args, &self.layout, &self.runner, &src(), &host()).await
    }

    async fn run_err(&self, phase: AdoptPhase) -> CtlError {
        self.run_args(self.args(phase)).await.unwrap_err()
    }

    async fn run_from(&self, phase: AdoptPhase, from_dir: PathBuf) -> AdoptReport {
        self.run_args(self.args_from(phase, from_dir))
            .await
            .unwrap()
    }

    async fn run_from_err(&self, phase: AdoptPhase, from_dir: PathBuf) -> CtlError {
        self.run_args(self.args_from(phase, from_dir))
            .await
            .unwrap_err()
    }

    async fn run(&self, phase: AdoptPhase) -> AdoptReport {
        self.run_args(self.args(phase)).await.unwrap()
    }
}

fn src() -> ReleaseSource {
    ReleaseSource {
        api_base: "http://127.0.0.1:9/".parse().unwrap(),
        download_base: "http://127.0.0.1:9/".parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    }
}

/// Позиция события, совпавшего целиком (имя базы без продолжения).
fn pos_eq(events: &[String], exact: &str) -> usize {
    events
        .iter()
        .position(|e| e == exact)
        .unwrap_or_else(|| panic!("missing event {exact:?} in {events:#?}"))
}

fn pos(events: &[String], prefix: &str) -> usize {
    events
        .iter()
        .position(|e| e.starts_with(prefix))
        .unwrap_or_else(|| panic!("missing event {prefix:?} in {events:#?}"))
}

// ---- подготовка ----------------------------------------------------------------------

/// Команды docker, которые подготовка вправе выполнять: проверки, подтягивание образов и
/// кластер postgres на время проверки; хаб и Caddy она не поднимает.
fn prepare_may_run(cmd: &Cmd) -> bool {
    cmd.args == ["compose", "version"]
        || has(cmd, &["config", "--quiet"])
        || has(cmd, &["pull"])
        || (has(cmd, &["run"]) && has(cmd, &["migrations", "manifest"]))
        || (cmd.args.iter().any(|a| a == "postgres")
            && !cmd.args.iter().any(|a| a == "hub" || a == "caddy"))
}

#[tokio::test]
async fn prepare_copies_secrets_and_tls_unchanged() {
    let fx = Fixture::new();
    let report = fx.run(AdoptPhase::Prepare).await;
    assert_eq!(report.record.kind, OpKind::Adopt);
    assert_eq!(report.record.phase, "fence");
    assert!(report.succeeded());

    let native = fx.layout.root.join("etc/canterlot");
    let hub = fx.layout.hub_etc();
    for (src, dst) in [
        ("proxy.secret", "proxy.secret"),
        ("tls/hub.crt", "tls/hub.crt"),
        ("tls/hub.key", "tls/hub.key"),
        ("tls/ca.crt", "tls/ca.crt"),
    ] {
        assert_eq!(
            fs::read(native.join(src)).unwrap(),
            fs::read(hub.join(dst)).unwrap(),
            "{src} must be byte-identical"
        );
    }
    // УЦ остаётся тем же: отпечаток доверия воркеров не меняется.
    assert_eq!(
        fs::read(native.join("tls/ca.crt")).unwrap(),
        fs::read(fx.layout.ca_dir().join("ca.crt")).unwrap()
    );

    // db.url — та же база и пароль, но адрес службы compose.
    let db = fs::read_to_string(hub.join("db.url")).unwrap();
    assert!(
        db.starts_with("postgres://canterlot:s3cr%40t@postgres:5432/canterlot"),
        "{db}"
    );
    assert!(!db.contains("127.0.0.1"), "{db}");

    // Манифест переносится байт-в-байт: installation_id и restore_generation те же.
    assert_eq!(
        fs::read(native.join("manifest/installation.toml")).unwrap(),
        fs::read(fx.layout.manifest_dir().join("installation.toml")).unwrap()
    );

    // Пароль суперпользователя compose postgres создаётся подготовкой: без него
    // контейнер не стартует, а compose монтирует именно файл.
    let secret = fx.layout.compose_dir().join("postgres.secret");
    assert!(secret.is_file());
    assert_eq!(fs::read_to_string(secret).unwrap().len(), 64);

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(state.origin.as_deref(), Some("https://chat.example.com"));
    assert_eq!(
        state.grpc_endpoint.as_deref(),
        Some("hub.example.internal:7443")
    );
    assert_eq!(state.front_ip, Some("192.0.2.20".parse().unwrap()));
    assert!(
        state
            .adopted_paths
            .contains(&fx.layout.root.join("opt/canterlot"))
    );
    assert!(state.adopted_paths.contains(&native.join("attachments")));
    assert_eq!(
        state.manifest_dir.as_deref(),
        Some(fx.layout.manifest_dir().as_path())
    );
    // Нативный каталог данных остаётся смонтированным по своему пути.
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(
        compose.contains(&format!(
            "      - \"{}:{}\"\n",
            native.join("attachments").display(),
            native.join("attachments").display()
        )),
        "{compose}"
    );
    // Порт публикуется на адресе, который слушал нативный хаб, а не на всех.
    assert!(
        compose.contains("      - \"192.0.2.10:8080:80\"\n"),
        "{compose}"
    );
    assert!(
        compose.contains("      - \"192.0.2.10:7443:7443\"\n"),
        "{compose}"
    );
}

#[tokio::test]
async fn prepare_carries_a_root_owned_notify_token_into_the_hub_only() {
    const TOKEN: &str = "synthetic-gotify-token-bytes";
    let fx = Fixture::new();
    let source = fx.root_owned_notify_token(TOKEN.as_bytes());
    let owner = fx.world().owners.get(&source).copied();
    let mode = fs::metadata(&source).unwrap().permissions().mode() & 0o777;

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");

    // Нативный файл остаётся ровно тем же: его читает и нативный хаб после abort.
    assert_eq!(fs::read(&source).unwrap(), TOKEN.as_bytes());
    assert_eq!(
        fs::metadata(&source).unwrap().permissions().mode() & 0o777,
        mode
    );
    assert_eq!(fx.world().owners.get(&source).copied(), owner);

    // Копия — только в каталоге конфигурации хаба, с правами root:группа хаба.
    let staged = fx.layout.notify_token();
    assert_eq!(fs::read(&staged).unwrap(), TOKEN.as_bytes());
    assert_eq!(
        fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        fx.world().owners.get(&staged),
        Some(&(0, 980)),
        "the copy belongs to root and the hub group"
    );
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.notify_token_receipt.is_some());
    assert_eq!(state.notify_token_file, None);

    // Контейнер читает копию по пути внутри уже смонтированного `/etc/canterlot/hub`.
    let hub_text = fs::read_to_string(fx.layout.hub_etc().join("hub.toml")).unwrap();
    let hub_doc: toml::Table = toml::from_str(&hub_text).unwrap();
    assert_eq!(
        hub_doc["notify"]["gotify"]["token_file"].as_str(),
        Some(HUB_NOTIFY_TOKEN)
    );
    assert_eq!(
        hub_doc["notify"]["gotify"]["url"].as_str(),
        Some("https://gotify.example.com")
    );
    assert!(!hub_text.contains(TOKEN));

    // Ни Caddy, ни postgres, ни веб не видят ни нативный путь, ни копию.
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(
        !compose.contains(&source.display().to_string()),
        "{compose}"
    );
    assert!(
        !compose.contains(&staged.display().to_string()),
        "{compose}"
    );
    assert!(!compose.contains(TOKEN), "{compose}");

    // Содержимое не попадает ни в запись, ни в отчёт, ни в команды смены владельца.
    let record = serde_json::to_string(&report.record).unwrap();
    assert!(!record.contains(TOKEN), "{record}");
    assert!(!report.to_string().contains(TOKEN), "{report}");
    for cmd in fx.runner.calls() {
        assert!(
            !cmd.args.iter().any(|arg| arg.contains(TOKEN)),
            "token bytes in argv: {cmd:?}"
        );
        assert!(
            !(cmd.program == "chgrp" || cmd.program == "chmod")
                || !cmd
                    .args
                    .iter()
                    .any(|arg| arg == &source.display().to_string()),
            "the native token must not be chgrp/chmod: {cmd:?}"
        );
    }
}

#[tokio::test]
async fn a_model_key_beside_the_dictation_socket_is_refused_before_writes() {
    let fx = Fixture::new();
    let socket_dir = fx.layout.root.join("run/canterlot-speech");
    let source = socket_dir.join("model-benchmarks.key");
    write(&source, b"synthetic-key-beside-socket");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("mounted"), "{text}");
    assert!(!fx.model_benchmarks_copy().exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_model_key_beside_a_symlinked_speech_mount_is_refused() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-alias-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    let alias = fx.layout.root.join("run/canterlot-speech-alias");
    symlink(source.parent().unwrap(), &alias).unwrap();
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let original = fx
        .layout
        .root
        .join("run/canterlot-speech/speech.sock")
        .display()
        .to_string();
    let text = fs::read_to_string(&config).unwrap().replace(
        &format!("\"{original}\""),
        &format!("\"{}\"", alias.join("speech.sock").display()),
    );
    fs::write(&config, text).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("mounted"), "{text}");
    assert!(!fx.model_benchmarks_copy().exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_model_key_that_is_also_the_proxy_secret_is_refused_before_writes() {
    let fx = Fixture::new();
    let source = fx.layout.root.join("etc/canterlot/proxy.secret");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("also"), "{text}");
    assert!(!fx.model_benchmarks_copy().exists());
    assert_eq!(
        fs::read(&source).unwrap(),
        b"proxy-secret-bytes",
        "the source secret was not changed"
    );
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn an_explicit_primary_group_is_accepted() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-primary-group-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.world().unit_group = "1000".into();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert!(fx.model_benchmarks_copy().is_file());
}

#[tokio::test]
async fn a_named_explicit_primary_group_is_accepted() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-named-group-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.world().unit_group = "canterlot".into();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert!(fx.model_benchmarks_copy().is_file());
}

#[tokio::test]
async fn a_different_explicit_group_is_refused() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-other-group-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.world().unit_group = "2000".into();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("Group=2000"), "{text}");
    assert!(!fx.model_benchmarks_copy().exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_model_key_only_in_a_unit_group_is_refused() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-unit-group-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.world().unit_supplementary_groups = "docker".into();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("SupplementaryGroups"), "{text}");
    assert!(!fx.model_benchmarks_copy().exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn an_acl_denied_model_key_is_refused() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-acl-denied-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    let status = std::process::Command::new("setfacl")
        .args(["-m", "u::---", "--"])
        .arg(&source)
        .status();
    if !status.is_ok_and(|status| status.success()) {
        return; // Платформа без setfacl: проверка ACL не может быть честно выполнена.
    }

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string().contains("native_model_benchmarks_key"),
        "{err}"
    );
    assert!(!fx.model_benchmarks_copy().exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_model_key_unreadable_as_the_service_identity_is_refused() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-service-denied-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.world().fail.insert("service_unreadable");

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string()
            .contains("native_model_benchmarks_key_unreadable"),
        "{err}"
    );
    assert!(!fx.model_benchmarks_copy().exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_truncated_rendered_hub_config_is_refused_before_commit() {
    let fx = Fixture::new();
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    fs::write(fx.layout.hub_etc().join("hub.toml"), "").unwrap();
    let before = fx.world().compose_hub.clone();

    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(
        err.to_string().contains("rendered_config_unverified"),
        "{err}"
    );
    assert_eq!(fx.world().compose_hub, before);
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(!rec.details.adopt.committed);
    assert!(!fx.events().iter().any(|event| event.contains("public")));
    assert_abort_still_works(&fx).await;
}

/// Прежний compose установщика, не совпадающий с рендером переноса, не переписывается
/// и не удаляется: подготовка отказывает до первой записи, нативный хаб работает.
#[tokio::test]
async fn a_foreign_compose_in_a_previous_install_refuses_prepare() {
    let fx = Fixture::new();
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = "name: canterlot\nservices:\n  hub:\n    environment:\n      SSL_CERT_FILE: \"/srv/private/roots.pem\"\n";
    write(&compose, text);

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let message = err.to_string();
    assert!(message.contains("compose_trust_unverified"), "{message}");
    assert!(
        !message.contains("/srv/private"),
        "the edit leaked: {message}"
    );
    assert_eq!(fs::read_to_string(&compose).unwrap(), text);
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert!(
        !fx.events()
            .iter()
            .any(|event| event.contains("stop native hub"))
    );
}

/// Правка подготовленного compose не входит в окно: отказ до обслуживания, без
/// возврата через `to_native`, который переписал бы или удалил файл оператора.
#[tokio::test]
async fn an_edited_compose_after_prepare_stops_before_the_window() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = format!("{text}# operator edit\n");
    fs::write(&compose, &edited).unwrap();

    let err = fx.run_err(AdoptPhase::Switch).await;
    assert!(
        err.to_string().contains("compose_trust_unverified"),
        "{err}"
    );
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
    assert!(!fx.world().maint());
    assert!(fx.world().native_hub);
    assert!(!dropin(&fx).exists(), "the fence must not start");
    assert!(
        !fx.events()
            .iter()
            .any(|event| event.contains("stop native hub"))
    );
}

/// Продолжение прерванного окна с изменённым compose — ручная неоднозначность: ни
/// обслуживание, ни drop-in, ни файл не меняются, нативный хаб не перезапускается.
#[tokio::test]
async fn an_edited_compose_during_a_resumed_fence_is_ambiguous() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "systemctl" && has(cmd, &["stop", "canterlot-hub"])
            }),
        )
        .await;
    assert!(
        crashed,
        "the first run must crash before the native hub stops"
    );
    assert!(fx.world().maint());
    assert!(dropin(&fx).exists());
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = format!("{text}# operator edit\n");
    fs::write(&compose, &edited).unwrap();

    let err = fx.run_err(AdoptPhase::Switch).await;
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert_eq!(rec.phase, "fence");
    assert!(rec.result.is_none());
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
    assert!(fx.world().maint());
    assert!(dropin(&fx).exists());
    assert!(fx.world().native_hub);
    assert!(
        !fx.events()
            .iter()
            .any(|event| event.contains("stop native hub"))
    );
}

/// Запись без незавершённой конверсии Gotify не перерисовывает compose: изменённый
/// файл нельзя молча пометить сконвертированным и пустить в окно.
/// Без базы чужой файл ограждения — не «чистая» пара: подготовка его не перезаписывает.
#[tokio::test]
async fn a_foreign_fenced_file_without_base_refuses_prepare() {
    let fx = Fixture::new();
    let fenced = fx.layout.compose_dir().join("compose.fenced.yaml");
    let text = "name: canterlot\nservices:\n  hub:\n    image: foreign\n";
    write(&fenced, text);

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string().contains("compose_fenced_unverified"),
        "{err}"
    );
    assert_eq!(fs::read_to_string(&fenced).unwrap(), text);
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn an_unmarked_no_notify_record_with_edited_compose_is_refused_before_the_window() {
    let fx = Fixture::new();
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap().replace(
        "\n[notify.gotify]\nurl = \"https://gotify.example.com\"\ntoken_file = \"gotify.token\"\n",
        "",
    );
    fs::write(&config, text).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    make_unmarked_no_notify(&fx);
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = format!("{text}# operator edit\n");
    fs::write(&compose, &edited).unwrap();

    let err = fx.run_err(AdoptPhase::Switch).await;
    assert!(
        err.to_string().contains("compose_trust_unverified"),
        "{err}"
    );
    assert!(!fx.world().maint());
    assert!(fx.world().native_hub);
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
}

/// Продолжение окна на фазе запуска ограждённого хаба с изменённым compose —
/// ручная неоднозначность до любой команды compose.
#[tokio::test]
async fn an_edit_after_the_fence_stops_a_resumed_adopt_before_compose_runs() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.iter().any(|a| a == "hub")
                    && cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"))
            }),
        )
        .await;
    assert!(crashed, "the run must stop before the fenced hub starts");
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = format!("{text}# operator edit\n");
    fs::write(&compose, &edited).unwrap();
    let events = fx.events().len();

    let err = fx.run_err(AdoptPhase::Switch).await;
    let text = err.to_string();
    assert!(text.contains("compose_trust_unverified"), "{text}");
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "probe");
    assert!(rec.result.is_none());
    assert_eq!(fx.events().len(), events, "no compose command on resume");
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
    assert_abort_still_works(&fx).await;
}

#[tokio::test]
async fn an_altered_rendered_compose_mount_is_refused_before_fence() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let compose_path = fx.layout.compose_dir().join("compose.yaml");
    let compose = fs::read_to_string(&compose_path).unwrap();
    let anchor = "      - /etc/canterlot/hub:/etc/canterlot/hub:ro\n";
    assert!(compose.contains(anchor), "{compose}");
    fs::write(
        &compose_path,
        compose.replace(
            anchor,
            &format!("{anchor}      - \"/srv/arbitrary-suffix:/run/arbitrary:ro\"\n"),
        ),
    )
    .unwrap();

    // Правка compose видна побайтной сверке и отказывает ещё до `verify_precommit_state`.
    let err = fx.run_err(AdoptPhase::Switch).await;
    assert!(
        err.to_string().contains("compose_trust_unverified"),
        "{err}"
    );
    assert!(!fx.world().maint());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn an_intermediate_model_key_residue_is_refused_before_fence() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    write(
        &fx.layout.hub_etc().join("model-benchmarks.key"),
        b"old intermediate secret",
    );

    let err = fx.run_err(AdoptPhase::Switch).await;
    assert!(
        err.to_string()
            .contains("intermediate_model_benchmarks_layout"),
        "{err}"
    );
    assert!(!fx.world().maint());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_missing_required_staged_file_is_refused_before_fence() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    fs::remove_file(fx.layout.hub_etc().join("proxy.secret")).unwrap();

    let err = fx.run_err(AdoptPhase::Switch).await;
    let text = err.to_string();
    assert!(text.contains("prepared_config_unreadable"), "{text}");
    assert!(text.contains("proxy.secret"), "{text}");
    assert!(!fx.world().maint());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn an_interrupted_probe_revalidates_fenced_compose_before_resume() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.iter().any(|a| a == "hub")
                    && cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"))
            }),
        )
        .await;
    assert!(crashed, "the run must stop before the fenced hub starts");
    let fenced = fx.layout.compose_dir().join("compose.fenced.yaml");
    let text = fs::read_to_string(&fenced).unwrap();
    assert!(text.contains("ports: !reset []"), "{text}");
    fs::write(&fenced, text.replace("    ports: !reset []\n", "")).unwrap();

    // Сверка фазы видит изменённый файл ограждения раньше `verify_precommit_state`.
    let err = fx.run_err(AdoptPhase::Switch).await;
    assert!(
        err.to_string().contains("compose_trust_unverified"),
        "{err}"
    );
    assert!(fx.world().compose_hub.is_none(), "compose must not start");
    assert_abort_still_works(&fx).await;
}

#[tokio::test]
async fn a_speech_directory_retargeted_after_prepare_is_refused_before_downtime() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-retargeted-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let speech = fx.layout.root.join("run/canterlot-speech");
    fs::remove_dir(&speech).unwrap();
    symlink(source.parent().unwrap(), &speech).unwrap();

    let err = fx.run_err(AdoptPhase::Switch).await;
    let text = err.to_string();
    assert!(text.contains("mounted"), "{text}");
    assert!(!fx.world().maint());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_persisted_speech_mount_differing_from_native_state_is_refused() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-persisted-mount-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.speech_socket = Some(source.parent().unwrap().join("speech.sock"));
    state.save(&fx.layout).unwrap();
    fs::write(
        fx.layout.compose_dir().join("compose.yaml"),
        canterlot_ctl::render::render_compose(&state, &version()),
    )
    .unwrap();

    let err = fx.run_err(AdoptPhase::Switch).await;
    let text = err.to_string();
    assert!(text.contains("persisted_mount"), "{text}");
    assert!(!fx.world().maint());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_hard_linked_hub_init_toml_is_refused_without_chown() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-hardlink-init-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    fx.run(AdoptPhase::Abort).await;
    let dest = fx.layout.hub_etc().join("hub-init.toml");
    let backup = fx.layout.hub_etc().join("owner-backup.toml");
    fs::hard_link(&dest, &backup).unwrap();
    let before = fx.runner.calls().len();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("hub_init"), "{text}");
    assert_eq!(
        fs::metadata(&dest).unwrap().ino(),
        fs::metadata(&backup).unwrap().ino()
    );
    assert_eq!(fs::read(&dest).unwrap(), fs::read(&backup).unwrap());
    let touched = fx.runner.calls()[before..].iter().any(|cmd| {
        cmd.program == "chown"
            && cmd.args.iter().any(|arg| {
                arg == &dest.display().to_string() || arg == &backup.display().to_string()
            })
    });
    assert!(!touched, "an existing hard-linked file must not be chowned");
}

#[tokio::test]
async fn an_unsafe_mode_hub_init_toml_is_refused_without_chmod() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-unsafe-mode-init-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    fx.run(AdoptPhase::Abort).await;
    let dest = fx.layout.hub_etc().join("hub-init.toml");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("hub_init"), "{err}");
    assert_eq!(
        fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[tokio::test]
async fn a_fresh_prepare_after_abort_reuses_its_hub_init_toml() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-abort-retry-init-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let dest = fx.layout.hub_etc().join("hub-init.toml");
    let expected = fs::read(&dest).unwrap();
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(fs::read(&dest).unwrap(), expected);

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(fs::read(&dest).unwrap(), expected);
}

#[tokio::test]
async fn an_existing_unrelated_hub_init_toml_is_not_replaced() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-existing-init-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    let dest = fx.layout.hub_etc().join("hub-init.toml");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::set_permissions(dest.parent().unwrap(), fs::Permissions::from_mode(0o750)).unwrap();
    write(&dest, b"owner data");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o640)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("hub_init"), "{err}");
    assert_eq!(fs::read(&dest).unwrap(), b"owner data");
}

#[tokio::test]
async fn a_native_manifest_at_the_hub_init_destination_is_not_overwritten() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-manifest-alias-key");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    let dest = fx.layout.hub_etc().join("hub-init.toml");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::set_permissions(dest.parent().unwrap(), fs::Permissions::from_mode(0o750)).unwrap();
    let manifest = format!(
        "installation_id = \"{INSTALLATION}\"\nrestore_generation = \"{GENERATION}\"\nrestore_in_progress = false\n"
    );
    write(&dest, manifest.as_bytes());
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap().replace(
        "manifest = \"manifest/installation.toml\"",
        &format!("manifest = \"{}\"", dest.display()),
    );
    fs::write(&config, text).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(
        text.contains("manifest") || text.contains("hub_init"),
        "{text}"
    );
    assert_eq!(fs::read(&dest).unwrap(), manifest.as_bytes());
}

#[tokio::test]
async fn a_manifest_aliased_to_the_model_key_does_not_leak_the_key() {
    const KEY: &str = "synthetic-aa-secret-value";
    let fx = Fixture::new();
    let manifest = fx.layout.manifest_dir().join("installation.toml");
    fs::write(&manifest, format!("{KEY} = \n")).unwrap();
    fx.configure_model_benchmarks(&manifest, 3, "https://bench.example.com/api");

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let display = err.to_string();
    let debug = format!("{err:?}");
    assert!(!display.contains(KEY), "{display}");
    assert!(!debug.contains(KEY), "{debug}");
}

#[tokio::test]
async fn a_restrictive_hub_config_directory_is_refused_before_the_window() {
    let fx = Fixture::new();
    let hub = fx.layout.hub_etc();
    fs::create_dir_all(&hub).unwrap();
    fs::set_permissions(&hub, fs::Permissions::from_mode(0o700)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("prepared_config_unreadable"), "{text}");
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert!(!fx.world().maint());
    assert!(fx.world().native_hub);
    assert!(
        !fx.events()
            .iter()
            .any(|event| event.contains("systemctl stop"))
    );
}

#[tokio::test]
async fn a_restrictive_tls_directory_is_refused_before_the_window() {
    let fx = Fixture::new();
    let hub = fx.layout.hub_etc();
    fs::create_dir_all(hub.join("tls")).unwrap();
    fs::set_permissions(&hub, fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(hub.join("tls"), fs::Permissions::from_mode(0o700)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("prepared_config_unreadable"), "{text}");
    assert!(!fx.world().maint());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn prepare_carries_a_root_owned_model_benchmarks_key_into_the_hub_only() {
    const KEY: &str = "synthetic-model-benchmarks-key";
    const URL: &str = "https://bench.example.com/api";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY.as_bytes());
    fx.configure_model_benchmarks(&source, 7, URL);
    let owner = fx.world().owners.get(&source).copied();
    let mode = fs::metadata(&source).unwrap().permissions().mode() & 0o777;
    let inode = fs::metadata(&source).unwrap().ino();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");

    // Нативный файл остаётся тем же: содержимое, права, владелец и inode.
    assert_eq!(fs::read(&source).unwrap(), KEY.as_bytes());
    assert_eq!(
        fs::metadata(&source).unwrap().permissions().mode() & 0o777,
        mode
    );
    assert_eq!(fx.world().owners.get(&source).copied(), owner);
    assert_eq!(fs::metadata(&source).unwrap().ino(), inode);

    // Копия — в отдельном каталоге установщика, 0400 владельца-хаба, ровно те байты.
    let staged = fx.model_benchmarks_copy();
    assert_eq!(fs::read(&staged).unwrap(), KEY.as_bytes());
    assert_eq!(
        fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
        0o400
    );
    assert_eq!(fx.world().owners.get(&staged), Some(&(980, 980)));
    assert!(fx.world().readable_by(&staged, 980, 980));
    assert_eq!(
        fs::metadata(staged.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(
        fs::read_to_string(fx.layout.install_toml())
            .unwrap()
            .contains("model_benchmarks_key_receipt"),
        "the created copy is recorded in install.toml"
    );

    // Таблица переносится, но путь указывает на копию, а не на нативный файл.
    let hub_text = fs::read_to_string(fx.layout.hub_etc().join("hub.toml")).unwrap();
    let hub_doc: toml::Table = toml::from_str(&hub_text).unwrap();
    assert_eq!(
        hub_doc["model_benchmarks"]["key_file"].as_str(),
        Some(HUB_MODEL_BENCHMARKS_KEY)
    );
    assert_eq!(
        hub_doc["model_benchmarks"]["refresh_hours"].as_integer(),
        Some(7)
    );
    assert_eq!(hub_doc["model_benchmarks"]["url"].as_str(), Some(URL));
    assert!(!hub_text.contains(KEY), "{hub_text}");
    assert!(
        !hub_text.contains(&source.display().to_string()),
        "{hub_text}"
    );

    // Монтируется только сам файл и только службе hub; hub-init получает конфигурацию
    // без ключа, иначе init не нашёл бы файл и утёк бы секрет в ту же службу.
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    let hub = compose_service(&compose, "hub");
    let init = compose_service(&compose, "hub-init");
    let mount = format!("- \"{}:{}:ro\"", staged.display(), HUB_MODEL_BENCHMARKS_KEY);
    assert!(hub.contains(&mount), "{hub}");
    assert!(!init.contains(&mount), "{init}");
    assert!(
        !compose.contains(&format!(
            "\"{}:{}",
            staged.parent().unwrap().display(),
            staged.parent().unwrap().display()
        )),
        "the key directory is mounted as a directory: {compose}"
    );
    assert!(init.contains(HUB_INIT_CONFIG), "{init}");
    let init_text = fs::read_to_string(fx.layout.hub_etc().join("hub-init.toml")).unwrap();
    assert!(!init_text.contains("key_file"), "{init_text}");
    assert!(!init_text.contains(KEY), "{init_text}");
    assert!(
        !compose.contains(&source.display().to_string()),
        "{compose}"
    );
    assert!(!compose.contains(KEY), "{compose}");

    // Значение не попадает ни в запись, ни в отчёт, ни в аргументы команд.
    let record = serde_json::to_string(&report.record).unwrap();
    assert!(!record.contains(KEY), "{record}");
    assert!(!report.to_string().contains(KEY), "{report}");
    for cmd in fx.runner.calls() {
        assert!(
            !cmd.args.iter().any(|arg| arg.contains(KEY)),
            "key bytes in argv: {cmd:?}"
        );
        assert!(
            !(cmd.program == "chgrp" || cmd.program == "chmod")
                || !cmd
                    .args
                    .iter()
                    .any(|arg| arg == &source.display().to_string()),
            "the native key must not be chgrp/chmod: {cmd:?}"
        );
    }
}

#[tokio::test]
async fn abort_removes_only_the_recorded_model_benchmarks_key_copy() {
    const KEY: &[u8] = b"synthetic-model-benchmarks-abort";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.model_benchmarks_copy();
    assert!(staged.is_file());

    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded(), "{report}");
    assert!(!staged.exists(), "abort removes the recorded copy");
    assert_eq!(fs::read(&source).unwrap(), KEY);
}

#[tokio::test]
async fn a_rotated_model_benchmarks_key_stops_the_window_before_downtime() {
    const OLD: &[u8] = b"synthetic-model-benchmarks-old";
    const NEW: &[u8] = b"synthetic-model-benchmarks-new";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(OLD);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.world().rotate_model_benchmarks_on_chmod = Some((source.clone(), NEW.to_vec()));

    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(
        matches!(err, CtlError::NativeConfigChanged(_)),
        "expected a fence-time refusal, got {err:?}"
    );
    assert!(
        fx.events()
            .iter()
            .any(|e| e == "model benchmarks key rotated")
    );
    assert!(!fx.world().maint(), "maintenance must not be set");
    assert!(
        !fx.events().iter().any(|e| e.contains("systemctl stop")),
        "{:?}",
        fx.events()
    );
    assert_eq!(fs::read(fx.model_benchmarks_copy()).unwrap(), OLD);
}

#[tokio::test]
async fn an_unrecorded_model_benchmarks_key_copy_is_refused_and_left_alone() {
    const FOREIGN: &[u8] = b"synthetic-foreign-model-benchmarks-copy";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-model-benchmarks-native");
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    let dst = fx.model_benchmarks_copy();
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    fs::set_permissions(dst.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    write(&dst, FOREIGN);
    fs::set_permissions(&dst, fs::Permissions::from_mode(0o640)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string()
            .contains("model_benchmarks_key_destination_unsafe"),
        "{err}"
    );
    assert_eq!(fs::read(&dst).unwrap(), FOREIGN);
    assert!(fx.world().native_hub, "nothing native was touched");
}

#[tokio::test]
async fn purge_preserves_unrecorded_files_in_the_hub_config_directory_after_removing_the_key() {
    const KEY: &[u8] = b"synthetic-purge-hub-sibling-model";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.model_benchmarks_copy();
    let foreign = fx.layout.hub_etc().join("owner-note.txt");
    write(&foreign, b"not created by the installer");

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (_, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!staged.exists(), "the recorded key copy is removed");
    assert!(foreign.is_file(), "an unrecorded sibling must be preserved");
    assert_eq!(fs::read(&foreign).unwrap(), b"not created by the installer");
    assert!(
        manual
            .iter()
            .any(|item| item.path == foreign || item.path == fx.layout.hub_etc()),
        "{manual:?}"
    );
}

#[tokio::test]
async fn purge_cleans_only_a_recorded_child_of_a_shared_directory() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let unrelated = fx.layout.ca_dir().join("owner.key");
    write(&unrelated, b"owner CA key");
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.created_paths = vec![fx.layout.compose_dir()];
    state.save(&fx.layout).unwrap();

    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!removed.contains(&unrelated), "{removed:?}");
    assert_eq!(fs::read(&unrelated).unwrap(), b"owner CA key");
    assert!(
        manual
            .iter()
            .any(|item| item.path == unrelated || item.path == fx.layout.compose_dir()),
        "{manual:?}"
    );
}

#[tokio::test]
async fn purge_does_not_follow_a_symlinked_tls_directory() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let tls = fx.layout.hub_etc().join("tls");
    let real = fx.layout.hub_etc().join("tls-real");
    fs::rename(&tls, &real).unwrap();
    let target = fx.layout.root.join("outside-tls");
    write(&target.join("hub.key"), b"owner target key");
    symlink(&target, &tls).unwrap();

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!removed.contains(&target.join("hub.key")), "{removed:?}");
    assert_eq!(
        fs::read(target.join("hub.key")).unwrap(),
        b"owner target key"
    );
    assert!(
        manual
            .iter()
            .any(|item| item.path == tls || item.path == target.join("hub.key")),
        "{manual:?}"
    );
}

#[tokio::test]
async fn purge_keeps_a_root_owned_directory_that_replaced_db_url() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let db = fx.layout.hub_etc().join("db.url");
    fs::remove_file(&db).unwrap();
    fs::create_dir(&db).unwrap();
    write(&db.join("owner-backup"), b"owner data");

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!removed.contains(&db), "{removed:?}");
    assert!(db.join("owner-backup").is_file(), "owner data was deleted");
    assert!(
        manual
            .iter()
            .any(|item| item.path == db || item.path == db.join("owner-backup")),
        "{manual:?}"
    );
}

#[tokio::test]
async fn purge_keeps_an_uncreated_hub_init_toml() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let file = fx.layout.hub_etc().join("hub-init.toml");
    write(&file, b"owner file");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!removed.contains(&file), "{removed:?}");
    assert_eq!(fs::read(&file).unwrap(), b"owner file");
    assert!(manual.iter().any(|item| item.path == file), "{manual:?}");
}

#[tokio::test]
async fn purge_keeps_a_nested_unrecorded_file_under_compose() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let nested = fx.layout.compose_dir().join("owner/data.txt");
    write(&nested, b"owner nested data");

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!removed.contains(&nested), "{removed:?}");
    assert_eq!(fs::read(&nested).unwrap(), b"owner nested data");
    assert!(
        manual
            .iter()
            .any(|item| item.path == nested || item.path == fx.layout.compose_dir()),
        "{manual:?}"
    );
}

#[tokio::test]
async fn purge_keeps_a_receipted_model_key_marked_adopted() {
    const KEY: &[u8] = b"synthetic-adopted-model-key";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.model_benchmarks_copy();
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.adopted_paths.push(staged.clone());
    state.save(&fx.layout).unwrap();

    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!removed.contains(&staged), "{removed:?}");
    assert_eq!(fs::read(&staged).unwrap(), KEY);
    assert!(manual.iter().any(|item| item.path == staged), "{manual:?}");
}

#[tokio::test]
async fn purge_preserves_unrecorded_files_next_to_the_model_key() {
    const KEY: &[u8] = b"synthetic-purge-model-dir-sibling";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.model_benchmarks_copy();
    let foreign = staged.parent().unwrap().join("owner-note.txt");
    write(&foreign, b"not created by the installer");

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (_, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!staged.exists(), "the recorded key copy is removed");
    assert!(foreign.is_file(), "an unrecorded sibling must be preserved");
    assert!(
        manual
            .iter()
            .any(|item| item.path == foreign || item.path == staged.parent().unwrap()),
        "{manual:?}"
    );
}

/// Оставляет операцию такой, какой её застал бы сбой после публикации имени, но до
/// записи подтверждения: файл и намерение есть, receipt ещё нет.
fn simulate_crash_before_receipt(fx: &Fixture) {
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    for (code, path) in [
        ("notify_token_destination", fx.layout.notify_token()),
        (
            "model_benchmarks_key_destination",
            fx.model_benchmarks_copy(),
        ),
    ] {
        let meta = fs::metadata(&path).unwrap();
        let (uid, gid, mode) = if code == "notify_token_destination" {
            (0, 980, 0o640)
        } else {
            (980, 980, 0o400)
        };
        let intent = StagedSecretIntent {
            path: path.clone(),
            temp: path.with_extension("pending-temp"),
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            sha256: hex(&Sha256::digest(fs::read(&path).unwrap())),
            uid,
            gid,
            mode,
        };
        rec.details
            .adopt
            .pending_hub_copies
            .insert(code.into(), intent);
        if code == "notify_token_destination" {
            rec.details.adopt.notify_token_receipt = None;
        } else {
            rec.details.adopt.model_benchmarks_key_receipt = None;
        }
    }
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.notify_token_receipt = None;
    state.model_benchmarks_key_receipt = None;
    state.save(&fx.layout).unwrap();
}

#[tokio::test]
async fn a_new_pending_copy_wins_over_a_stale_receipt_on_retry() {
    const KEY: &[u8] = b"synthetic-model-new-pending-over-old-receipt";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let final_path = fx.model_benchmarks_copy();
    let replacement = final_path.with_extension("replacement");
    write(&replacement, KEY);
    fs::rename(&replacement, &final_path).unwrap();
    fs::set_permissions(&final_path, fs::Permissions::from_mode(0o400)).unwrap();
    fx.world().owners.insert(final_path.clone(), (980, 980));
    let meta = fs::metadata(&final_path).unwrap();
    let intent = StagedSecretIntent {
        path: final_path.clone(),
        temp: final_path.with_file_name(".key.replaced.tmp"),
        device: meta.dev(),
        inode: meta.ino(),
        size: meta.len(),
        sha256: hex(&Sha256::digest(KEY)),
        uid: 980,
        gid: 980,
        mode: 0o400,
    };
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.details.adopt.model_benchmarks_key_receipt.is_some());
    rec.details
        .adopt
        .pending_hub_copies
        .insert("model_benchmarks_key_destination".into(), intent);
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    let old_receipt_inode = rec
        .details
        .adopt
        .model_benchmarks_key_receipt
        .as_ref()
        .unwrap()
        .inode;

    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    let receipt = report
        .record
        .details
        .adopt
        .model_benchmarks_key_receipt
        .as_ref()
        .unwrap();
    assert_ne!(receipt.inode, old_receipt_inode);
    assert_eq!(receipt.inode, meta.ino());
    assert!(
        !report
            .record
            .details
            .adopt
            .pending_hub_copies
            .contains_key("model_benchmarks_key_destination")
    );
    assert_eq!(fs::read(&final_path).unwrap(), KEY);
}

#[tokio::test]
async fn a_new_pending_notify_token_wins_over_a_stale_receipt_on_retry() {
    const TOKEN: &[u8] = b"synthetic-notify-new-pending-over-old-receipt";
    let fx = Fixture::new();
    fx.root_owned_notify_token(TOKEN);
    fx.run(AdoptPhase::Prepare).await;
    let final_path = fx.layout.notify_token();
    let replacement = final_path.with_extension("replacement");
    write(&replacement, TOKEN);
    fs::rename(&replacement, &final_path).unwrap();
    fs::set_permissions(&final_path, fs::Permissions::from_mode(0o640)).unwrap();
    fx.world().owners.insert(final_path.clone(), (0, 980));
    let meta = fs::metadata(&final_path).unwrap();
    let intent = StagedSecretIntent {
        path: final_path.clone(),
        temp: final_path.with_file_name(".gotify.replaced.tmp"),
        device: meta.dev(),
        inode: meta.ino(),
        size: meta.len(),
        sha256: hex(&Sha256::digest(TOKEN)),
        uid: 0,
        gid: 980,
        mode: 0o640,
    };
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    let old_inode = rec
        .details
        .adopt
        .notify_token_receipt
        .as_ref()
        .unwrap()
        .inode;
    rec.details
        .adopt
        .pending_hub_copies
        .insert("notify_token_destination".into(), intent);
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();

    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    let receipt = report
        .record
        .details
        .adopt
        .notify_token_receipt
        .as_ref()
        .unwrap();
    assert_ne!(receipt.inode, old_inode);
    assert_eq!(receipt.inode, meta.ino());
    assert_eq!(fs::read(&final_path).unwrap(), TOKEN);
}

#[tokio::test]
async fn a_same_content_foreign_inode_survives_abort_with_a_stale_receipt() {
    const KEY: &[u8] = b"synthetic-model-same-content-foreign";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let final_path = fx.model_benchmarks_copy();
    let old_meta = fs::metadata(&final_path).unwrap();
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    rec.details.adopt.pending_hub_copies.insert(
        "model_benchmarks_key_destination".into(),
        StagedSecretIntent {
            path: final_path.clone(),
            temp: final_path.with_file_name(".key.old.tmp"),
            device: old_meta.dev(),
            inode: old_meta.ino(),
            size: old_meta.len(),
            sha256: hex(&Sha256::digest(KEY)),
            uid: 980,
            gid: 980,
            mode: 0o400,
        },
    );
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    let old_inode = old_meta.ino();
    let replacement = final_path.with_extension("replacement");
    write(&replacement, KEY);
    fs::rename(&replacement, &final_path).unwrap();
    let new_inode = fs::metadata(&final_path).unwrap().ino();
    assert_ne!(old_inode, new_inode);

    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(fs::read(&final_path).unwrap(), KEY);
    assert_eq!(fs::metadata(&final_path).unwrap().ino(), new_inode);
}

#[tokio::test]
async fn a_staged_key_survives_a_crash_before_its_receipt() {
    const KEY: &[u8] = b"synthetic-model-pending-retry";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    simulate_crash_before_receipt(&fx);

    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert!(
        !report
            .record
            .details
            .adopt
            .pending_hub_copies
            .contains_key("model_benchmarks_key_destination")
    );
    assert!(
        !report
            .record
            .details
            .adopt
            .pending_hub_copies
            .contains_key("notify_token_destination")
    );
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.model_benchmarks_key_receipt.is_some());
    assert!(state.notify_token_receipt.is_some());
    assert_eq!(fs::read(fx.model_benchmarks_copy()).unwrap(), KEY);
}

#[tokio::test]
async fn a_staged_key_survives_a_crash_before_publication() {
    const KEY: &[u8] = b"synthetic-model-pending-before-rename";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let final_path = fx.model_benchmarks_copy();
    let temp = final_path.with_file_name(".key.pending.tmp");
    fs::rename(&final_path, &temp).unwrap();
    let meta = fs::metadata(&temp).unwrap();
    let intent = StagedSecretIntent {
        path: final_path.clone(),
        temp: temp.clone(),
        device: meta.dev(),
        inode: meta.ino(),
        size: meta.len(),
        sha256: hex(&Sha256::digest(fs::read(&temp).unwrap())),
        uid: 980,
        gid: 980,
        mode: 0o400,
    };
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    rec.details.adopt.model_benchmarks_key_receipt = None;
    rec.details
        .adopt
        .pending_hub_copies
        .insert("model_benchmarks_key_destination".into(), intent);
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.model_benchmarks_key_receipt = None;
    state.save(&fx.layout).unwrap();

    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert!(!temp.exists(), "the stale temporary file is removed");
    assert_eq!(fs::read(&final_path).unwrap(), KEY);
}

#[tokio::test]
async fn abort_removes_a_staged_key_recorded_only_by_pending_intent() {
    const KEY: &[u8] = b"synthetic-model-pending-abort";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    simulate_crash_before_receipt(&fx);
    let model = fx.model_benchmarks_copy();
    let notify = fx.layout.notify_token();
    assert!(model.is_file() && notify.is_file());

    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded(), "{report}");
    assert!(!model.exists(), "abort removes the recorded key copy");
    assert!(!notify.exists(), "abort removes the recorded Gotify copy");
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.model_benchmarks_key_receipt.is_none());
    assert!(state.notify_token_receipt.is_none());
}

#[tokio::test]
async fn an_unreadable_model_benchmarks_key_stops_before_writes() {
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(b"synthetic-unreadable-model-key");
    fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).unwrap();
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("native_model_benchmarks_key"), "{text}");
    assert!(!fx.model_benchmarks_copy().exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn abort_removes_only_the_recorded_notify_token_copy() {
    const TOKEN: &str = "synthetic-abort-gotify-token";
    let fx = Fixture::new();
    let source = fx.root_owned_notify_token(TOKEN.as_bytes());
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.layout.notify_token();
    assert!(staged.is_file());

    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded(), "{report}");
    assert!(!staged.exists(), "abort removes the recorded copy");
    assert_eq!(fs::read(&source).unwrap(), TOKEN.as_bytes());
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.notify_token_receipt.is_none());
}

#[tokio::test]
async fn a_rotated_notify_token_stops_the_window_before_downtime() {
    const OLD: &[u8] = b"synthetic-gotify-old";
    const NEW: &[u8] = b"synthetic-gotify-new";
    let fx = Fixture::new();
    fx.root_owned_notify_token(OLD);
    // Подмена в конце подготовки: одна команда `adopt` уже прошла prepare и идёт к fence.
    fx.world().rotate_notify_token_on_chmod = Some(NEW.to_vec());

    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(
        matches!(err, CtlError::NativeConfigChanged(_)),
        "expected a fence-time refusal, got {err:?}"
    );
    assert!(fx.events().iter().any(|e| e == "notify token rotated"));
    assert!(!fx.world().maint(), "maintenance must not be set");
    assert!(
        !fx.events().iter().any(|e| e.contains("systemctl stop")),
        "{:?}",
        fx.events()
    );
    // В контейнер пошла бы ровно проверенная копия, но окно не началось: старая.
    assert_eq!(fs::read(fx.layout.notify_token()).unwrap(), OLD);
}

#[tokio::test]
async fn a_notify_token_symlink_is_refused_without_reading_its_target() {
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let target = fx.layout.root.join("synthetic-notify-target");
    write(&target, b"synthetic-target-token");
    fs::remove_file(native.join("gotify.token")).unwrap();
    symlink(&target, native.join("gotify.token")).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("symbolic link"), "{text}");
    assert!(!text.contains("synthetic-target-token"), "{text}");
    assert!(!fx.layout.notify_token().exists());
}

#[tokio::test]
async fn a_notify_token_inside_a_recursively_shared_tree_is_refused() {
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("attachments/gotify.token");
    write(&source, b"synthetic-token-in-data");
    let config = native.join("hub.toml");
    let text = fs::read_to_string(&config).unwrap().replace(
        "token_file = \"gotify.token\"",
        "token_file = \"attachments/gotify.token\"",
    );
    fs::write(&config, text).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("installer-managed"), "{text}");
    assert_eq!(fs::read(&source).unwrap(), b"synthetic-token-in-data");
    assert!(!fx.layout.notify_token().exists());
}

#[tokio::test]
async fn an_unrecorded_notify_token_copy_is_refused_and_left_alone() {
    const FOREIGN: &[u8] = b"synthetic-foreign-token-copy";
    let fx = Fixture::new();
    fx.root_owned_notify_token(b"synthetic-native-token");
    let dst = fx.layout.notify_token();
    write(&dst, FOREIGN);
    fs::set_permissions(&dst, fs::Permissions::from_mode(0o640)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string().contains("notify_token_destination_unsafe"),
        "{err}"
    );
    assert_eq!(fs::read(&dst).unwrap(), FOREIGN);
    assert!(fx.world().native_hub, "nothing native was touched");
}

#[tokio::test]
async fn an_untrusted_notify_token_parent_is_refused_before_writes() {
    let fx = Fixture::new();
    fx.root_owned_notify_token(b"synthetic-token-untrusted-parent");
    let parent = fx.layout.hub_etc();
    fs::create_dir_all(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o777)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string().contains("notify_token_destination_unsafe"),
        "{err}"
    );
    assert!(!fx.layout.notify_token().exists());
    assert!(!parent.join("hub.toml").exists());
    assert!(!fx.layout.compose_dir().join("compose.yaml").exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_service_owned_config_parent_is_refused_before_writes() {
    let fx = Fixture::new();
    fx.root_owned_notify_token(b"synthetic-token-service-parent");
    let config_parent = fx.layout.root.join("etc/canterlot");
    fs::set_permissions(&config_parent, fs::Permissions::from_mode(0o777)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string().contains("notify_token_destination_unsafe"),
        "{err}"
    );
    assert!(!fx.layout.hub_etc().exists(), "no hub dir was created");
    assert!(!fx.layout.compose_dir().exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn normal_absence_does_not_require_a_trusted_config_parent() {
    let fx = Fixture::new();
    let config_parent = fx.layout.root.join("etc/canterlot");
    fs::set_permissions(&config_parent, fs::Permissions::from_mode(0o777)).unwrap();
    let config = config_parent.join("hub.toml");
    let text = fs::read_to_string(&config).unwrap().replace(
        "\n[notify.gotify]\nurl = \"https://gotify.example.com\"\ntoken_file = \"gotify.token\"\n",
        "",
    );
    fs::write(&config, text).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert!(!fx.layout.notify_token().exists());
}

#[tokio::test]
async fn a_native_token_under_a_foreign_parent_is_read_without_changing_it() {
    const TOKEN: &[u8] = b"synthetic-token-foreign-parent";
    let fx = Fixture::new();
    let dir = fx.layout.root.join("srv/native");
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("gotify.token");
    write(&source, TOKEN);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
    fx.world().owners.insert(source.clone(), (0, NATIVE_GID));
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap().replace(
        "token_file = \"gotify.token\"",
        &format!("token_file = \"{}\"", source.display()),
    );
    fs::write(&config, text).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(fs::read(&source).unwrap(), TOKEN);
    assert_eq!(
        fs::metadata(&source).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o777
    );
    assert_eq!(fx.world().owners.get(&source), Some(&(0, NATIVE_GID)));
    assert_eq!(fs::read(fx.layout.notify_token()).unwrap(), TOKEN);
}

#[tokio::test]
async fn a_same_notify_token_retry_keeps_the_persisted_receipt() {
    const TOKEN: &str = "synthetic-token-retry";
    let fx = Fixture::new();
    fx.root_owned_notify_token(TOKEN.as_bytes());
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.layout.notify_token();
    let inode = fs::metadata(&staged).unwrap().ino();

    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    ops::finish(
        &fx.layout.ops_dir(),
        &mut rec,
        OpResult::FailedBeforeChange {
            reason: "synthetic stop before the window".into(),
        },
    )
    .unwrap();
    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(
        state
            .notify_token_receipt
            .as_ref()
            .map(|receipt| receipt.inode),
        Some(inode),
        "the unchanged copy keeps its persisted receipt"
    );
    assert_eq!(fs::metadata(&staged).unwrap().ino(), inode);
    assert_eq!(fs::read(&staged).unwrap(), TOKEN.as_bytes());
}

#[tokio::test]
async fn a_missing_notify_token_copy_is_restaged_before_the_window() {
    const TOKEN: &[u8] = b"synthetic-token-restage";
    let fx = Fixture::new();
    fx.root_owned_notify_token(TOKEN);
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.layout.notify_token();
    fs::remove_file(&staged).unwrap();

    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert_eq!(fs::read(&staged).unwrap(), TOKEN);
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(
        state
            .notify_token_receipt
            .as_ref()
            .map(|receipt| receipt.inode),
        Some(fs::metadata(&staged).unwrap().ino())
    );
}

#[tokio::test]
async fn an_old_failed_prepare_without_a_copy_is_completed_by_the_next_prepare() {
    const TOKEN: &[u8] = b"synthetic-token-from-old-attempt";
    let fx = Fixture::new();
    let source = fx.root_owned_notify_token(TOKEN);
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.layout.notify_token();
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    ops::finish(
        &fx.layout.ops_dir(),
        &mut rec,
        OpResult::FailedBeforeChange {
            reason: "synthetic old stop before the window".into(),
        },
    )
    .unwrap();
    // Так выглядела запись прежней версии: копии нет, поле указывало на нативный путь.
    fs::remove_file(&staged).unwrap();
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.notify_token_file = Some(source.clone());
    state.notify_token_receipt = None;
    state.save(&fx.layout).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(fs::read(&staged).unwrap(), TOKEN);
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.notify_token_receipt.is_some());
    assert_eq!(state.notify_token_file, None);
}

/// Превращает уже подготовленную, но незавершённую операцию в запись прежней версии:
/// прямой нативный путь в состоянии и файлах, флаг конверсии снят. Идентификатор
/// операции не меняется.
fn make_legacy_fence(fx: &Fixture, source: &Path) {
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.result.is_none(), "{rec:#?}");
    rec.details.adopt.notify_token_layout_migrated = false;
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.notify_token_file = Some(source.to_path_buf());
    state.save(&fx.layout).unwrap();
    let hub_toml = fx.layout.hub_etc().join("hub.toml");
    let text = fs::read_to_string(&hub_toml)
        .unwrap()
        .replace(HUB_NOTIFY_TOKEN, &source.display().to_string());
    fs::write(&hub_toml, text).unwrap();
    let compose_path = fx.layout.compose_dir().join("compose.yaml");
    let compose = fs::read_to_string(&compose_path).unwrap();
    let anchor = "      - /etc/canterlot/hub:/etc/canterlot/hub:ro\n";
    let mount = format!("      - \"{}:{}:ro\"\n", source.display(), source.display());
    assert!(compose.contains(anchor), "{compose}");
    fs::write(
        &compose_path,
        compose.replace(anchor, &format!("{anchor}{mount}")),
    )
    .unwrap();
}

#[tokio::test]
async fn an_old_fence_record_is_upgraded_in_the_same_operation_before_the_window() {
    const TOKEN: &[u8] = b"synthetic-token-old-fence";
    let fx = Fixture::new();
    let source = fx.root_owned_notify_token(TOKEN);
    fx.run(AdoptPhase::Prepare).await;
    let id = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap().id;
    make_legacy_fence(&fx, &source);

    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(
        report.record.id, id,
        "the unfinished operation is continued"
    );
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert!(report.record.details.adopt.notify_token_layout_migrated);
    let hub_toml = fx.layout.hub_etc().join("hub.toml");
    let hub_text = fs::read_to_string(&hub_toml).unwrap();
    assert!(hub_text.contains(HUB_NOTIFY_TOKEN), "{hub_text}");
    assert!(
        !hub_text.contains(&source.display().to_string()),
        "{hub_text}"
    );
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(
        !compose.contains(&source.display().to_string()),
        "{compose}"
    );
    // После атомарной замены конфиг принадлежит root и читается группой хаба.
    assert_eq!(fx.world().owners.get(&hub_toml), Some(&(0, 980)));
    assert!(fx.world().readable_by(&hub_toml, 980, 980));
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(state.notify_token_file, None);
    assert!(state.notify_token_receipt.is_some());
    assert_eq!(fs::read(fx.layout.notify_token()).unwrap(), TOKEN);
}

#[tokio::test]
async fn an_old_uncommitted_layout_cannot_publish_even_without_native_config() {
    for unavailable in [false, true] {
        let fx = Fixture::new();
        let source = fx.root_owned_notify_token(b"synthetic-token-old-admit");
        fx.run(AdoptPhase::Run).await;
        let id = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap().id;
        make_legacy_fence(&fx, &source);
        if unavailable {
            // Нативный конфиг исчез: `admit` не должен полагаться на его разбор.
            fs::remove_file(fx.layout.root.join("etc/canterlot/hub.toml")).unwrap();
        }
        let hub_before = fx.world().compose_hub.clone();

        let err = fx.run_err(AdoptPhase::Admit).await;
        let text = err.to_string();
        assert!(text.contains("notify_token_layout_legacy"), "{text}");
        let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
        assert_eq!(rec.id, id);
        assert!(!rec.details.adopt.committed);
        assert_eq!(fx.world().compose_hub, hub_before);
        assert!(!fx.events().iter().any(|e| e.contains("public")));
    }
}

#[tokio::test]
async fn an_old_uncommitted_layout_is_detected_when_native_gotify_is_gone() {
    let fx = Fixture::new();
    let source = fx.root_owned_notify_token(b"synthetic-token-old-admit-no-gotify");
    fx.run(AdoptPhase::Run).await;
    make_legacy_fence(&fx, &source);
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap().replace(
        "\n[notify.gotify]\nurl = \"https://gotify.example.com\"\ntoken_file = \"gotify.token\"\n",
        "",
    );
    fs::write(&config, text).unwrap();

    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(
        err.to_string().contains("notify_token_layout_legacy"),
        "{err}"
    );
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(!rec.details.adopt.committed);
    assert!(!fx.events().iter().any(|e| e.contains("public")));
}

#[tokio::test]
async fn an_old_committed_admit_completes_without_legacy_abort_or_rerender() {
    let fx = Fixture::new();
    let source = fx.root_owned_notify_token(b"synthetic-token-old-committed");
    fx.run(AdoptPhase::Run).await;
    make_legacy_fence(&fx, &source);
    let hub_toml = fx.layout.hub_etc().join("hub.toml");
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let hub_inode = fs::metadata(&hub_toml).unwrap().ino();
    let compose_inode = fs::metadata(&compose).unwrap().ino();
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    rec.phase = "admit".into();
    rec.details.adopt.committed = true;
    rec.details.adopt.admit_published = true;
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    // После точки фиксации нативный конфиг уже не нужен и может быть недоступен.
    fs::remove_file(fx.layout.root.join("etc/canterlot/hub.toml")).unwrap();

    let report = fx.run(AdoptPhase::Admit).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(report.record.result, Some(OpResult::Done));
    assert_eq!(fs::metadata(&hub_toml).unwrap().ino(), hub_inode);
    assert_eq!(fs::metadata(&compose).unwrap().ino(), compose_inode);
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(state.notify_token_file, Some(source));
}

#[tokio::test]
async fn repeats_at_awaiting_admit_do_not_compare_an_unpopulated_fingerprint() {
    let fx = Fixture::new();
    fx.root_owned_notify_token(b"synthetic-token-awaiting-repeat");
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    let id = report.record.id;
    let events = fx.events().len();
    let dumps = fx.world().dump_count;
    let restores = fx.world().restore_count;

    // Отдельные вызовы CLI после окна: native config не читается, но отпечаток уже
    // не должен сравниваться с пустым снимком ключа.
    for phase in [AdoptPhase::Switch, AdoptPhase::Prepare, AdoptPhase::Run] {
        let repeat = fx.run(phase).await;
        assert_eq!(repeat.record.id, id);
        assert_eq!(repeat.record.phase, "awaiting_admit", "{repeat}");
    }
    assert_eq!(fx.events().len(), events, "no extra mutations");
    assert_eq!(fx.world().dump_count, dumps);
    assert_eq!(fx.world().restore_count, restores);
    assert!(fx.world().compose_hub.is_some());
}

fn make_unmarked_no_notify(fx: &Fixture) {
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.result.is_none(), "{rec:#?}");
    rec.details.adopt.notify_token_layout_migrated = false;
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(state.notify_token_file, None);
    assert_eq!(state.notify_token_receipt, None);
}

async fn no_notify_at_awaiting() -> Fixture {
    let fx = Fixture::new();
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap().replace(
        "\n[notify.gotify]\nurl = \"https://gotify.example.com\"\ntoken_file = \"gotify.token\"\n",
        "",
    );
    fs::write(&config, text).unwrap();
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    make_unmarked_no_notify(&fx);
    fx
}

#[derive(Clone, Debug)]
struct PrecommitState {
    id: String,
    phase: String,
    traffic: Traffic,
    maintenance: bool,
    compose_hub: Option<String>,
    caddy_up: bool,
    events: Vec<String>,
}

fn precommit_state(fx: &Fixture) -> PrecommitState {
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "awaiting_admit", "{rec:#?}");
    assert_eq!(rec.traffic, Traffic::Fenced);
    assert!(!rec.details.adopt.committed, "{rec:#?}");
    let world = fx.world();
    assert!(world.maint(), "awaiting_admit is already under maintenance");
    PrecommitState {
        id: rec.id.to_string(),
        phase: rec.phase,
        traffic: rec.traffic,
        maintenance: world.maint(),
        compose_hub: world.compose_hub.clone(),
        caddy_up: world.caddy_up,
        events: world.events.clone(),
    }
}

fn assert_refused_before_commit(fx: &Fixture, before: &PrecommitState, err: &CtlError) {
    let text = err.to_string();
    assert!(text.contains("notify_token_layout_indeterminate"), "{text}");
    assert!(!text.contains("LEAKED_CONFIG_VALUE"), "{text}");
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(
        rec.id.to_string(),
        before.id,
        "the same operation continues"
    );
    assert_eq!(rec.phase, before.phase);
    assert_eq!(rec.traffic, before.traffic);
    assert!(!rec.details.adopt.committed);
    assert_eq!(fx.world().maint(), before.maintenance);
    assert_eq!(fx.world().compose_hub, before.compose_hub);
    assert_eq!(fx.world().caddy_up, before.caddy_up);
    assert_eq!(fx.events(), before.events, "no mutations on refusal");
    assert!(!fx.events().iter().any(|e| e.contains("public")));
}

async fn assert_abort_still_works(fx: &Fixture) {
    let back = fx.run(AdoptPhase::Abort).await;
    // Повреждённый fixture compose может оставить ручную уборку базы, но native
    // установка обязана вернуться и обслуживание сняться: abort остаётся доступен.
    assert!(
        matches!(
            back.record.result,
            Some(OpResult::Aborted { .. } | OpResult::NeedsOwner { .. })
        ),
        "{back}"
    );
    assert!(fx.world().native_hub);
    assert!(!fx.world().maint());
}

#[tokio::test]
async fn a_no_notify_legacy_layout_without_hub_config_is_refused_before_commit() {
    let fx = no_notify_at_awaiting().await;
    fs::remove_file(fx.layout.hub_etc().join("hub.toml")).unwrap();
    let before = precommit_state(&fx);
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert_refused_before_commit(&fx, &before, &err);
    assert_abort_still_works(&fx).await;
}

#[tokio::test]
async fn a_no_notify_legacy_layout_without_compose_is_refused_before_commit() {
    let fx = no_notify_at_awaiting().await;
    fs::remove_file(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    let before = precommit_state(&fx);
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert_refused_before_commit(&fx, &before, &err);
    assert_abort_still_works(&fx).await;
}

#[tokio::test]
async fn a_malformed_legacy_hub_config_does_not_leak_its_source() {
    let fx = no_notify_at_awaiting().await;
    fs::write(
        fx.layout.hub_etc().join("hub.toml"),
        "[notify.gotify]\nLEAKED_CONFIG_VALUE = \n",
    )
    .unwrap();
    let before = precommit_state(&fx);
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert_refused_before_commit(&fx, &before, &err);
    assert_abort_still_works(&fx).await;
}

#[tokio::test]
async fn an_unexpected_legacy_compose_mount_is_refused_before_commit() {
    let fx = no_notify_at_awaiting().await;
    let compose_path = fx.layout.compose_dir().join("compose.yaml");
    let compose = fs::read_to_string(&compose_path).unwrap();
    let anchor = "      - /etc/canterlot/hub:/etc/canterlot/hub:ro\n";
    assert!(compose.contains(anchor), "{compose}");
    fs::write(
        &compose_path,
        compose.replace(
            anchor,
            &format!("{anchor}      - \"/srv/arbitrary-suffix:/run/arbitrary:ro\"\n"),
        ),
    )
    .unwrap();
    let before = precommit_state(&fx);
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert_refused_before_commit(&fx, &before, &err);
    assert_abort_still_works(&fx).await;
}

#[tokio::test]
async fn a_genuine_no_notify_legacy_layout_still_admits() {
    let fx = no_notify_at_awaiting().await;
    let report = fx.run(AdoptPhase::Admit).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(report.record.result, Some(OpResult::Done));
    assert_eq!(fx.world().compose_hub.as_deref(), Some(VERSION));
    assert!(!fx.layout.notify_token().exists());
}

#[tokio::test]
async fn a_new_prepare_does_not_rewrite_the_hub_config_on_switch() {
    let fx = Fixture::new();
    fx.root_owned_notify_token(b"synthetic-token-new-layout");
    fx.run(AdoptPhase::Prepare).await;
    let hub_toml = fx.layout.hub_etc().join("hub.toml");
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let hub_inode = fs::metadata(&hub_toml).unwrap().ino();
    let compose_inode = fs::metadata(&compose).unwrap().ino();
    assert_eq!(fx.world().owners.get(&hub_toml), Some(&(0, 980)));

    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert_eq!(fs::metadata(&hub_toml).unwrap().ino(), hub_inode);
    assert_eq!(fs::metadata(&compose).unwrap().ino(), compose_inode);
    assert_eq!(fx.world().owners.get(&hub_toml), Some(&(0, 980)));
    assert!(fx.world().readable_by(&hub_toml, 980, 980));
}

#[tokio::test]
async fn a_legacy_fence_validation_failure_keeps_the_marker_and_retries() {
    let fx = Fixture::new();
    let source = fx.root_owned_notify_token(b"synthetic-token-legacy-validation");
    fx.run(AdoptPhase::Prepare).await;
    let id = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap().id;
    make_legacy_fence(&fx, &source);
    fx.world().fail.insert("config");

    let err = fx.run_err(AdoptPhase::Switch).await;
    assert!(err.to_string().contains("compose_config_invalid"), "{err}");
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.id, id);
    assert!(!rec.details.adopt.notify_token_layout_migrated);
    assert!(fx.world().native_hub, "nothing native was stopped");
    assert!(!fx.world().maint());
    assert!(!fx.events().iter().any(|e| e.starts_with("stop native hub")));

    fx.world().fail.remove("config");
    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(report.record.id, id);
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert!(report.record.details.adopt.notify_token_layout_migrated);
}

#[tokio::test]
async fn an_interrupted_legacy_conversion_retries_the_same_operation() {
    let fx = Fixture::new();
    let source = fx.root_owned_notify_token(b"synthetic-token-interrupted");
    fx.run(AdoptPhase::Prepare).await;
    let id = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap().id;
    make_legacy_fence(&fx, &source);
    let crashed = fx
        .crash(
            AdoptPhase::Switch,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker" && has(cmd, &["config", "--quiet"])
            }),
        )
        .await;
    assert!(crashed, "the crash must happen during the conversion");
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.id, id);
    assert!(!rec.details.adopt.notify_token_layout_migrated);

    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(report.record.id, id);
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert!(report.record.details.adopt.notify_token_layout_migrated);
    let hub_toml = fx.layout.hub_etc().join("hub.toml");
    assert_eq!(fx.world().owners.get(&hub_toml), Some(&(0, 980)));
    assert!(fx.world().readable_by(&hub_toml, 980, 980));
}

#[tokio::test]
async fn prepare_without_notify_settings_removes_a_recorded_copy() {
    const TOKEN: &[u8] = b"synthetic-token-without-setting";
    let fx = Fixture::new();
    fx.root_owned_notify_token(TOKEN);
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.layout.notify_token();
    assert!(staged.is_file());
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    ops::finish(
        &fx.layout.ops_dir(),
        &mut rec,
        OpResult::FailedBeforeChange {
            reason: "synthetic stop before the window".into(),
        },
    )
    .unwrap();
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap().replace(
        "\n[notify.gotify]\nurl = \"https://gotify.example.com\"\ntoken_file = \"gotify.token\"\n",
        "",
    );
    fs::write(&config, text).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert!(!staged.exists(), "a recorded copy is removed");
    assert_eq!(
        InstallState::load(&fx.layout)
            .unwrap()
            .unwrap()
            .notify_token_receipt,
        None
    );
}

#[tokio::test]
async fn a_notify_table_without_a_token_file_is_not_an_error() {
    let fx = Fixture::new();
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap().replace(
        "url = \"https://gotify.example.com\"\ntoken_file = \"gotify.token\"\n",
        "url = \"https://gotify.example.com\"\n",
    );
    fs::write(&config, text).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert!(!fx.layout.notify_token().exists());
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.notify_token_receipt.is_none());
    let hub_text = fs::read_to_string(fx.layout.hub_etc().join("hub.toml")).unwrap();
    assert!(!hub_text.contains("token_file"), "{hub_text}");
}

#[tokio::test]
async fn a_configured_missing_notify_token_is_refused() {
    let fx = Fixture::new();
    fs::remove_file(fx.layout.root.join("etc/canterlot/gotify.token")).unwrap();
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string().contains("native_notify_token_missing"),
        "{err}"
    );
    assert!(!fx.layout.notify_token().exists());
}

#[tokio::test]
async fn purge_keeps_a_notify_token_copy_that_does_not_match_its_receipt() {
    const TOKEN: &[u8] = b"synthetic-purge-token";
    let fx = Fixture::new();
    fx.root_owned_notify_token(TOKEN);
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.layout.notify_token();
    let replacement = staged.with_extension("replacement");
    write(&replacement, b"synthetic-replacement-token");
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o640)).unwrap();
    fs::rename(&replacement, &staged).unwrap();

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!removed.contains(&staged), "{removed:?}");
    assert_eq!(fs::read(&staged).unwrap(), b"synthetic-replacement-token");
    assert!(manual.iter().any(|item| item.path == staged), "{manual:?}");
}

#[tokio::test]
async fn purge_keeps_a_model_benchmarks_key_copy_that_does_not_match_its_receipt() {
    const KEY: &[u8] = b"synthetic-purge-model-benchmarks";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.model_benchmarks_copy();
    let replacement = staged.with_extension("replacement");
    write(&replacement, b"synthetic-replacement-model-benchmarks");
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o640)).unwrap();
    fs::rename(&replacement, &staged).unwrap();

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!removed.contains(&staged), "{removed:?}");
    assert_eq!(
        fs::read(&staged).unwrap(),
        b"synthetic-replacement-model-benchmarks"
    );
    assert!(manual.iter().any(|item| item.path == staged), "{manual:?}");
    assert_eq!(fs::read(&source).unwrap(), KEY);
}

#[tokio::test]
async fn purge_removes_the_recorded_model_benchmarks_key_copy_and_keeps_the_source() {
    const KEY: &[u8] = b"synthetic-purge-model-benchmarks-owned";
    let fx = Fixture::new();
    let source = fx.root_owned_model_benchmarks_key(KEY);
    fx.configure_model_benchmarks(&source, 3, "https://bench.example.com/api");
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.model_benchmarks_copy();
    assert!(staged.is_file());

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (_, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!staged.exists(), "purge must remove the installer copy");
    assert!(source.is_file(), "the native key is not removed");
    assert!(!manual.iter().any(|item| item.path == staged), "{manual:?}");
}

#[tokio::test]
async fn passwordless_native_source_gets_one_generated_destination_role_password() {
    let fx = Fixture::passwordless();
    let source = fx.layout.root.join("etc/canterlot/db.url");

    let report = fx.run(AdoptPhase::Run).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(report.record.phase, "awaiting_admit");

    let role = staged_role_password(&fx);
    assert_eq!(role.len(), 64, "a strong random destination password");
    assert!(
        role.chars().all(|c| c.is_ascii_hexdigit()),
        "the destination role password is not hex"
    );
    // Пароль роли назначения — не секрет суперпользователя compose.
    let superuser = fs::read_to_string(fx.layout.compose_dir().join("postgres.secret")).unwrap();
    assert_ne!(role, superuser);
    // Роль в новом кластере создана с тем же паролем, что записан в staged URL.
    assert_eq!(fx.world().role_password.as_deref(), Some(role.as_str()));
    // Подтверждение записано после настоящей смены группы тестового файла.
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(
        fs::metadata(fx.layout.hub_etc().join("db.url"))
            .unwrap()
            .gid(),
        state.hub_gid
    );
    // Нативный источник не менялся: байты db.url те же.
    assert_eq!(
        fs::read_to_string(&source).unwrap(),
        "postgresql:///canterlot?user=canterlot\n"
    );

    let ev = fx.events();
    assert!(ev.iter().any(|e| e == "native source check"), "{ev:#?}");
    let role_created = pos(&ev, "compose role");
    let restore = pos(&ev, "restore");
    assert!(role_created < restore, "{ev:#?}");

    // Возврат до admit поднимает нативную установку и не трогает её базу.
    let back = fx.run(AdoptPhase::Abort).await;
    assert!(back.succeeded(), "{back}");
    assert!(fx.world().native_hub);
    assert_eq!(
        fs::read_to_string(&source).unwrap(),
        "postgresql:///canterlot?user=canterlot\n"
    );
}

#[tokio::test]
async fn a_passwordless_prepare_reuses_its_generated_role_password_on_retry() {
    let fx = Fixture::new().with_passwordless_url("postgres://canterlot@localhost:5432/canterlot");
    // Подготовка доходит до записи hub/db.url и падает на вытягивании образов.
    fx.world().fail.insert("pull");
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("image_pull_failed"), "{err}");
    let first = staged_role_password(&fx);

    fx.world().fail.remove("pull");
    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(
        staged_role_password(&fx),
        first,
        "a new process continues with the same persisted role password"
    );
}

#[tokio::test]
async fn an_aborted_attempt_keeps_its_confirmed_role_password_for_the_next_adopt() {
    let fx = Fixture::passwordless();
    fx.run(AdoptPhase::Prepare).await;
    let first = staged_role_password(&fx);
    let back = fx.run(AdoptPhase::Abort).await;
    assert!(back.succeeded(), "{back}");
    assert!(fx.world().native_hub);

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(
        staged_role_password(&fx),
        first,
        "the confirmed credential survives an aborted attempt"
    );
}

#[tokio::test]
async fn a_pending_role_credential_recovers_only_from_the_recorded_bytes() {
    let fx = Fixture::passwordless();
    fx.run(AdoptPhase::Prepare).await;
    let first = staged_role_password(&fx);
    fx.run(AdoptPhase::Abort).await;
    let path = fx.layout.hub_etc().join("db.url");

    // Сбой между записью намерения и файлом: байтов нет, пароль создаётся заново.
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.db_role_credential = Some(DbRoleCredential::Pending {
        sha256: "00".repeat(32),
    });
    state.save(&fx.layout).unwrap();
    fs::remove_file(&path).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    let fresh = staged_role_password(&fx);
    assert_ne!(fresh, first);

    // Сбой после файла, до подтверждения: тот же хеш принимается и не перезаписывается.
    fx.run(AdoptPhase::Abort).await;
    let bytes = fs::read(&path).unwrap();
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.db_role_credential = Some(DbRoleCredential::Pending {
        sha256: hex(&Sha256::digest(&bytes)),
    });
    state.save(&fx.layout).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(staged_role_password(&fx), fresh);
}

#[tokio::test]
async fn a_retry_after_a_crash_keeps_staged_password_cloud_key_and_notify_token() {
    const KEY: &str = "{\"synthetic\":\"combined-staged-key\"}";
    const TOKEN: &[u8] = b"synthetic-combined-token";
    let fx = Fixture::passwordless();
    let native = fx.layout.root.join("etc/canterlot");
    let key = native.join("cloud.key");
    write(&key, KEY);
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(key.clone(), (NATIVE_UID, NATIVE_GID));
    let source_token = fx.root_owned_notify_token(TOKEN);
    let config = native.join("hub.toml");
    let text = fs::read_to_string(&config).unwrap()
        + "\n[runners.cloud]\nprovider = \"yandex\"\nkey_file = \"cloud.key\"\nfolder_id = \"synthetic-folder\"\n";
    fs::write(&config, text).unwrap();

    let crashed = fx
        .crash(
            AdoptPhase::Prepare,
            Arc::new(|_: &mut World, cmd: &Cmd| cmd.program == "docker" && has(cmd, &["pull"])),
        )
        .await;
    assert!(crashed, "the crash must happen after staging, before pull");
    let password = staged_role_password(&fx);
    let staged_key = fx.layout.cloud_key();
    let staged_token = fx.layout.notify_token();
    let key_inode = fs::metadata(&staged_key).unwrap().ino();
    let token_inode = fs::metadata(&staged_token).unwrap().ino();
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.details.adopt.notify_token_layout_migrated);

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(staged_role_password(&fx), password);
    assert_eq!(fs::read(&staged_key).unwrap(), KEY.as_bytes());
    assert_eq!(fs::metadata(&staged_key).unwrap().ino(), key_inode);
    assert_eq!(fs::read(&staged_token).unwrap(), TOKEN);
    assert_eq!(fs::metadata(&staged_token).unwrap().ino(), token_inode);
    assert_eq!(fs::read(&source_token).unwrap(), TOKEN);
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.cloud_key_receipt.is_some());
    assert!(state.notify_token_receipt.is_some());
}

#[tokio::test]
async fn a_passwordless_source_that_is_another_cluster_is_refused_before_the_window() {
    let fx = Fixture::passwordless();
    fx.world().source_sysid = "7300000000000000099".into();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("another cluster or database"), "{text}");
    assert!(fx.world().native_hub, "nothing native was touched");
    assert!(!web::maintenance_flag(&fx.layout).exists());
    // Проверка идёт до создания файлов установщика и до chown нативных данных.
    assert!(!fx.layout.hub_etc().exists());
    assert!(!fx.events().iter().any(|e| e.starts_with("chown")));
}

#[tokio::test]
async fn the_documented_socket_override_probes_that_socket() {
    let fx = Fixture::new().with_passwordless_url(
        "postgres://canterlot@localhost:5432/canterlot?host=/var/run/postgresql",
    );

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    // Проверка источника идёт в каталог сокета, а не по TCP на localhost.
    assert_eq!(
        fx.world().source_hosts,
        vec!["/var/run/postgresql".to_owned()]
    );
    let ev = fx.events();
    assert!(ev.iter().any(|e| e == "native source check"), "{ev:#?}");
}

#[tokio::test]
async fn a_documented_socket_override_with_another_identity_is_refused_before_writing() {
    for (sysid, oid) in [
        (SYSID.to_owned(), NATIVE_OID + 1),
        ("7300000000000000099".to_owned(), NATIVE_OID),
    ] {
        let fx = Fixture::new().with_passwordless_url(
            "postgres://canterlot@localhost/canterlot?host=/var/run/postgresql",
        );
        {
            let mut world = fx.world();
            world.source_sysid = sysid;
            world.source_oid = oid;
        }

        let err = fx.run_err(AdoptPhase::Prepare).await;
        let text = err.to_string();
        assert!(text.contains("another cluster or database"), "{text}");
        assert_eq!(
            fx.world().source_hosts,
            vec!["/var/run/postgresql".to_owned()]
        );
        assert!(fx.world().native_hub, "nothing native was touched");
        assert!(!web::maintenance_flag(&fx.layout).exists());
        // Проверка идёт до создания файлов установщика и до chown нативных данных.
        assert!(!fx.layout.hub_etc().exists());
        assert!(!fx.events().iter().any(|e| e.starts_with("chown")));
    }
}

#[tokio::test]
async fn an_unsafe_staged_hub_url_is_refused_for_a_passwordless_source() {
    let fx = Fixture::passwordless();
    let target = fx.layout.root.join("synthetic-outside/db.url");
    write(
        &target,
        "postgres://canterlot:planted@postgres:5432/canterlot\n",
    );
    fs::create_dir_all(fx.layout.hub_etc()).unwrap();
    fs::set_permissions(fx.layout.hub_etc(), fs::Permissions::from_mode(0o750)).unwrap();
    symlink(&target, fx.layout.hub_etc().join("db.url")).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("db_role_credential_unsafe"), "{text}");
    assert!(
        !text.contains("planted"),
        "no contents in the error: {text}"
    );
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "postgres://canterlot:planted@postgres:5432/canterlot\n"
    );
    assert!(fx.world().native_hub, "nothing native was touched");
}

#[tokio::test]
async fn a_different_file_between_stage_and_confirmation_is_refused() {
    for retry in [false, true] {
        let fx = Fixture::passwordless();
        if retry {
            // Второй проход идёт по уже подтверждённой записи, а не по Pending.
            fx.run(AdoptPhase::Prepare).await;
            fx.run(AdoptPhase::Abort).await;
        }
        let replacement = format!(
            "postgres://canterlot:{}@postgres:5432/canterlot",
            "aa".repeat(32)
        );
        fx.world().replace_db_url_on_chown = Some(replacement.clone());

        let err = fx.run_err(AdoptPhase::Prepare).await;
        assert!(
            err.to_string().contains("db_role_credential_changed"),
            "retry={retry}: {err}"
        );
        assert_eq!(
            fs::read_to_string(fx.layout.hub_etc().join("db.url")).unwrap(),
            replacement,
            "the replacement is reported, not silently adopted"
        );
    }
}

#[tokio::test]
async fn a_foreign_or_old_hub_url_is_refused_without_being_replaced() {
    for planted in [
        // Каноническая сильная строка: форма верная, происхождения нет.
        format!(
            "postgres://canterlot:{}@postgres:5432/canterlot",
            "ab".repeat(32)
        ),
        // Остаток прежнего переноса с паролем источника: не наша сильная форма.
        "postgres://canterlot:s3cr%40t@postgres:5432/canterlot".into(),
    ] {
        let fx = Fixture::passwordless();
        let path = fx.layout.hub_etc().join("db.url");
        write(&path, &planted);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        fs::set_permissions(fx.layout.hub_etc(), fs::Permissions::from_mode(0o750)).unwrap();

        let err = fx.run_err(AdoptPhase::Prepare).await;
        assert!(
            err.to_string().contains("db_role_credential_"),
            "{planted}: {err}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), planted);
        assert!(fx.world().native_hub, "nothing native was touched");
    }
}

#[tokio::test]
async fn a_replaced_or_missing_hub_url_stops_the_window_before_downtime() {
    for remove in [false, true] {
        let fx = Fixture::passwordless();
        fx.run(AdoptPhase::Prepare).await;
        let path = fx.layout.hub_etc().join("db.url");
        if remove {
            fs::remove_file(&path).unwrap();
        } else {
            write(
                &path,
                format!(
                    "postgres://canterlot:{}@postgres:5432/canterlot",
                    "cd".repeat(32)
                ),
            );
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }

        let err = fx.run_err(AdoptPhase::Switch).await;
        let text = err.to_string();
        assert!(
            text.contains(if remove {
                "db_role_credential_missing"
            } else {
                "db_role_credential_changed"
            }),
            "{text}"
        );
        assert!(fx.world().native_hub, "the native hub was not stopped");
        assert!(!web::maintenance_flag(&fx.layout).exists());
        assert_eq!(fx.world().dump_count, 0);
        assert!(!fx.events().iter().any(|e| e.starts_with("stop native hub")));
    }
}

#[tokio::test]
async fn an_unsafe_hub_url_mode_stops_the_window_before_downtime() {
    let fx = Fixture::passwordless();
    fx.run(AdoptPhase::Prepare).await;
    let path = fx.layout.hub_etc().join("db.url");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    let err = fx.run_err(AdoptPhase::Switch).await;
    assert!(
        err.to_string().contains("db_role_credential_changed"),
        "{err}"
    );
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

#[tokio::test]
async fn a_replaced_or_missing_hub_url_after_the_shell_refuses_and_abort_returns() {
    for remove in [false, true] {
        let fx = Fixture::passwordless();
        let crashed = fx
            .crash(
                AdoptPhase::Run,
                Arc::new(|_: &mut World, cmd: &Cmd| {
                    cmd.program == "sh" && cmd.args.iter().any(|a| a == "--exit-on-error")
                }),
            )
            .await;
        assert!(crashed, "the crash must happen after the shell is created");
        let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
        assert_eq!(rec.phase, "restore");
        assert!(rec.details.adopt.shell_oid.is_some());
        let path = fx.layout.hub_etc().join("db.url");
        if remove {
            fs::remove_file(&path).unwrap();
        } else {
            write(
                &path,
                format!(
                    "postgres://canterlot:{}@postgres:5432/canterlot",
                    "ef".repeat(32)
                ),
            );
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }

        let err = fx.run_err(AdoptPhase::Run).await;
        let text = err.to_string();
        assert!(
            text.contains(if remove {
                "db_role_credential_missing"
            } else {
                "db_role_credential_changed"
            }),
            "{text}"
        );
        assert_eq!(fx.world().restore_count, 0, "no mutation after the refusal");
        assert!(!fx.events().iter().any(|e| e.starts_with("probe")));

        let back = fx.run(AdoptPhase::Abort).await;
        assert!(back.succeeded(), "{back}");
        assert!(fx.world().native_hub);
        assert!(!web::maintenance_flag(&fx.layout).exists());
    }
}

#[tokio::test]
async fn a_replaced_hub_url_cannot_reach_admit() {
    let fx = Fixture::passwordless();
    fx.run(AdoptPhase::Run).await;
    let path = fx.layout.hub_etc().join("db.url");
    write(
        &path,
        format!(
            "postgres://canterlot:{}@postgres:5432/canterlot",
            "9a".repeat(32)
        ),
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(
        err.to_string().contains("db_role_credential_changed"),
        "{err}"
    );
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(
        !rec.details.adopt.committed,
        "the commit point was not passed"
    );
    assert!(!rec.details.adopt.admit_published);
    assert!(fx.events().iter().all(|e| !e.contains("public")));

    let back = fx.run(AdoptPhase::Abort).await;
    assert!(back.succeeded(), "{back}");
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn prepare_stages_the_cloud_key_privately_for_the_hub_only() {
    const KEY: &str = "{\"synthetic\":\"cloud-key-bytes\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text = fs::read_to_string(&config).unwrap()
        + "\n[runners.cloud]\nprovider = \"yandex\"\nkey_file = \"cloud.key\"\nfolder_id = \"synthetic-folder\"\n";
    fs::write(&config, text).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded());

    // Копия в личном каталоге установщика: байт-в-байт, только чтение группе хаба.
    let staged = fx.layout.cloud_key();
    assert_eq!(fs::read(&staged).unwrap(), KEY.as_bytes());
    let mode = fs::metadata(&staged).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o400, "{:o}", mode);
    // Права и владелец нативного файла не меняются.
    assert_eq!(
        fs::metadata(&source).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(state.cloud_key_file.as_deref(), Some(staged.as_path()));
    assert_eq!(
        fx.world().owners.get(&staged),
        Some(&(980, 980)),
        "only the hub account and its group own the copy"
    );

    // Нативная конфигурация сохранена, путь заменён на контейнерный.
    let hub_text = fs::read_to_string(fx.layout.hub_etc().join("hub.toml")).unwrap();
    let hub_doc: toml::Table = toml::from_str(&hub_text).unwrap();
    assert_eq!(
        hub_doc["runners"]["cloud"]["key_file"].as_str(),
        Some(HUB_CLOUD_KEY)
    );
    assert_eq!(
        hub_doc["runners"]["cloud"]["folder_id"].as_str(),
        Some("synthetic-folder")
    );
    assert!(!hub_text.contains(KEY), "{hub_text}");
    assert!(
        !hub_text.contains(&source.display().to_string()),
        "{hub_text}"
    );

    // Монтирование ровно одно и только у службы hub: hub-init, Caddy и postgres
    // ключа не видят.
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    let mount = format!("      - \"{}:{}:ro\"\n", staged.display(), HUB_CLOUD_KEY);
    assert_eq!(compose.matches(&mount).count(), 1, "{compose}");
    let hub_start = compose.find("  hub:\n").unwrap();
    let init_start = compose.find("  hub-init:\n").unwrap();
    assert!(compose[hub_start..init_start].contains(&mount), "{compose}");
    assert!(
        !compose[init_start..].contains(&mount),
        "hub-init must not receive the key:\n{compose}"
    );
    assert!(
        !compose.contains(&source.display().to_string()),
        "{compose}"
    );
    assert!(!compose.contains(KEY), "{compose}");

    // Содержимое не попадает ни в запись операции, ни в отчёт.
    let record = serde_json::to_string(&report.record).unwrap();
    assert!(!record.contains(KEY), "{record}");
    assert!(!report.to_string().contains(KEY), "{report}");

    // Пропавшая между подготовкой и окном копия перезаписывается из сверенного
    // источника до остановки нативного хаба.
    fs::remove_file(&staged).unwrap();
    let report = fx.run(AdoptPhase::Switch).await;
    assert_eq!(report.record.phase, "awaiting_admit");
    assert_eq!(fs::read(&staged).unwrap(), KEY.as_bytes());
    assert_eq!(
        fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
        0o400
    );
    assert_eq!(fx.world().owners.get(&staged), Some(&(980, 980)));
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let receipt = state.cloud_key_receipt.expect("a receipt after fencing");
    assert_eq!(
        receipt.inode,
        fs::metadata(&staged).unwrap().ino(),
        "the receipt must name the copy that is actually mounted"
    );
}

#[tokio::test]
async fn a_changed_cloud_key_stops_the_window_before_native_downtime() {
    const KEY: &str = "{\"synthetic\":\"cloud-key-one\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();
    fx.run(AdoptPhase::Prepare).await;

    write(&source, "{\"synthetic\":\"cloud-key-two\"}");
    let err = fx.run_err(AdoptPhase::Switch).await;
    assert!(
        matches!(err, CtlError::NativeConfigChanged(_)),
        "expected a fingerprint refusal, got {err:?}"
    );
    // Окно не началось: нативный хаб не остановлен, обслуживание не включено.
    assert!(!fx.world().maint(), "maintenance must not be set");
    assert!(
        !fx.events().iter().any(|e| e.contains("systemctl stop")),
        "{:?}",
        fx.events()
    );
    // Копия установщика осталась прежней: подменять её исподтишка нельзя.
    assert_eq!(fs::read(fx.layout.cloud_key()).unwrap(), KEY.as_bytes());
}

#[tokio::test]
async fn a_failed_native_readability_check_changes_no_installer_files() {
    const KEY: &str = "{\"synthetic\":\"unreadable-by-native\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    // Владелец не записан: `runuser test -r` от нативной учётной записи должен отказать.
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string().contains("runuser test -r cloud key"),
        "expected the native-readability refusal, got {err:?}"
    );
    assert!(!fx.layout.cloud_key().exists());
    assert!(!fx.layout.hub_etc().join("hub.toml").exists());
    assert!(!fx.world().maint());
}

#[tokio::test]
async fn an_unsafe_cloud_key_destination_is_refused_without_touching_it() {
    const KEY: &str = "{\"synthetic\":\"destination-guard\"}";
    for (with_file, want) in [
        (false, "cloud_key_dir_unsafe"),
        (true, "cloud_key_destination_unsafe"),
    ] {
        let fx = Fixture::new();
        let native = fx.layout.root.join("etc/canterlot");
        let source = native.join("cloud.key");
        write(&source, KEY);
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
        fx.world()
            .owners
            .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
        let config = native.join("hub.toml");
        let text =
            fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
        fs::write(&config, text).unwrap();

        let dir = fx.layout.cloud_key_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(
            &dir,
            fs::Permissions::from_mode(if with_file { 0o700 } else { 0o755 }),
        )
        .unwrap();
        if with_file {
            let foreign = dir.join("key.json");
            write(&foreign, "{\"synthetic\":\"foreign-file\"}");
            fs::set_permissions(&foreign, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let before_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;

        let err = fx.run_err(AdoptPhase::Prepare).await;
        assert!(err.to_string().contains(want), "want {want}, got {err:?}");
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            before_mode,
            "preexisting directory permissions must not change"
        );
        if with_file {
            let foreign = dir.join("key.json");
            assert_eq!(
                fs::read_to_string(&foreign).unwrap(),
                "{\"synthetic\":\"foreign-file\"}"
            );
            assert_eq!(
                fs::metadata(&foreign).unwrap().permissions().mode() & 0o777,
                0o644
            );
        } else {
            assert!(!dir.join("key.json").exists());
        }
    }
}

#[tokio::test]
async fn key_rotation_during_a_combined_run_refuses_before_maintenance() {
    const KEY: &str = "{\"synthetic\":\"combined-old\"}";
    const ROTATED: &str = "{\"synthetic\":\"combined-new\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();
    // Подмена в конце подготовки: одна команда `adopt` уже прошла prepare и идёт к fence.
    fx.world().rotate_cloud_key_on_chmod = Some(ROTATED.as_bytes().to_vec());

    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(
        matches!(err, CtlError::NativeConfigChanged(_)),
        "expected a fence-time refusal, got {err:?}"
    );
    assert!(fx.events().iter().any(|e| e == "cloud key rotated"));
    assert!(!fx.world().maint(), "maintenance must not be set");
    assert!(
        !fx.events().iter().any(|e| e.contains("systemctl stop")),
        "{:?}",
        fx.events()
    );
    // В контейнер пошла бы ровно проверенная копия, но окно не началось: старая.
    assert_eq!(fs::read(fx.layout.cloud_key()).unwrap(), KEY.as_bytes());
}

#[tokio::test]
async fn abort_removes_only_a_copy_that_still_matches_its_receipt() {
    const KEY: &str = "{\"synthetic\":\"abort-copy\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.layout.cloud_key();
    assert!(staged.is_file());

    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded());
    assert!(!staged.exists(), "abort must remove the recorded copy");

    // Подменённая после записи копия уже не совпадает с подтверждением: возврат её не
    // удаляет, а называет ручной шаг.
    let replacement = b"{\"synthetic\":\"replacement\"}";
    fx.run(AdoptPhase::Prepare).await;
    assert!(staged.is_file());
    let replacement_path = staged.with_extension("replacement");
    write(&replacement_path, replacement);
    fs::set_permissions(&replacement_path, fs::Permissions::from_mode(0o400)).unwrap();
    fs::rename(&replacement_path, &staged).unwrap();
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded());
    assert_eq!(fs::read(&staged).unwrap(), replacement);
    assert!(
        report.record.details.warnings.iter().any(|w| {
            w.contains("differs from the recorded creation")
                && w.contains(&staged.display().to_string())
        }),
        "{:?}",
        report.record.details.warnings
    );
}

#[tokio::test]
async fn an_unrecorded_destination_survives_prepare_failure_byte_for_byte() {
    const PREEXISTING: &[u8] = b"{\"synthetic\":\"unrecorded-but-looks-own\"}";
    const KEY: &str = "{\"synthetic\":\"native-key\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();

    // Файл с «правильными» правами, владельцем и каталогом, но без записи о создании.
    let dir = fx.layout.cloud_key_dir();
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let staged = fx.layout.cloud_key();
    write(&staged, PREEXISTING);
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o400)).unwrap();
    let inode = fs::metadata(&staged).unwrap().ino();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(
        err.to_string().contains("no record of creating it"),
        "expected provenance refusal, got {err:?}"
    );
    assert_eq!(fs::read(&staged).unwrap(), PREEXISTING);
    assert_eq!(
        fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
        0o400
    );
    assert_eq!(fs::metadata(&staged).unwrap().ino(), inode);
}

#[tokio::test]
async fn a_recorded_no_key_copy_is_removed_by_the_next_prepare() {
    const KEY: &str = "{\"synthetic\":\"recorded-no-key\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.layout.cloud_key();
    assert!(staged.is_file());

    // Завершаем операцию без abort: файл и подтверждение в install.toml остаются.
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    ops::finish(
        &fx.layout.ops_dir(),
        &mut rec,
        OpResult::FailedBeforeChange {
            reason: "synthetic stop before the window".into(),
        },
    )
    .unwrap();
    let config_text = fs::read_to_string(&config)
        .unwrap()
        .replace("\n[runners.cloud]\nkey_file = \"cloud.key\"\n", "");
    fs::write(&config, config_text).unwrap();
    fs::remove_file(&source).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded());
    assert!(
        !staged.exists(),
        "a still-matching recorded copy is removed"
    );
}

#[tokio::test]
async fn key_storage_does_not_depend_on_the_native_data_tree() {
    const KEY: &str = "{\"synthetic\":\"outside-data-tree\"}";
    let fx = Fixture::new();
    // Нативный каталог данных принадлежит службе и закрыт 0700; в синтетике он хотя бы
    // недоверенный по правам. Новая копия не должна ни читать его, ни чинить.
    let data = fx.layout.root.join("var/lib/canterlot");
    fs::create_dir_all(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o777)).unwrap();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    let staged = fx.layout.cloud_key();
    assert!(staged.starts_with(fx.layout.root.join("etc/canterlot")));
    assert_eq!(fs::read(&staged).unwrap(), KEY.as_bytes());
    assert_eq!(
        fs::metadata(&data).unwrap().permissions().mode() & 0o777,
        0o777,
        "the native data parent must not be changed"
    );
}

#[tokio::test]
async fn a_no_key_prepare_neither_creates_the_key_directory_nor_inspects_the_data_parent() {
    let fx = Fixture::new();
    let data = fx.layout.root.join("var/lib/canterlot");
    fs::create_dir_all(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o777)).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert!(
        !fx.layout.cloud_key_dir().exists(),
        "no-key adoption must not create private key storage"
    );
    assert_eq!(
        fs::metadata(&data).unwrap().permissions().mode() & 0o777,
        0o777
    );
}

#[tokio::test]
async fn a_root_owned_config_parent_at_0750_is_accepted() {
    const KEY: &str = "{\"synthetic\":\"trusted-parent\"}";
    let fx = Fixture::new();
    let config_parent = fx.layout.root.join("etc/canterlot");
    fs::set_permissions(&config_parent, fs::Permissions::from_mode(0o750)).unwrap();
    let source = config_parent.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = config_parent.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();

    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(
        fs::metadata(&config_parent).unwrap().permissions().mode() & 0o777,
        0o750,
        "the config parent must not be changed"
    );
    assert!(fx.layout.cloud_key().is_file());
}

#[tokio::test]
async fn a_preexisting_empty_key_directory_is_left_by_purge() {
    let fx = Fixture::new();
    let dir = fx.layout.cloud_key_dir();
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    // Подготовка без ключа не должна присвоить существующий каталог.
    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    assert!(!fx.layout.cloud_key().exists());
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(!state.cloud_key_dir_created);
    let (_, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(dir.is_dir(), "an unrecorded preexisting directory stays");
    assert!(
        manual
            .iter()
            .any(|item| item.path == dir && item.reason.contains("not created by this installer")),
        "{manual:?}"
    );
}

#[tokio::test]
async fn a_same_file_retry_carries_the_persisted_receipt() {
    const KEY: &str = "{\"synthetic\":\"same-file-retry\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    let inode = fs::metadata(fx.layout.cloud_key()).unwrap().ino();

    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    ops::finish(
        &fx.layout.ops_dir(),
        &mut rec,
        OpResult::FailedBeforeChange {
            reason: "synthetic stop before the window".into(),
        },
    )
    .unwrap();
    let report = fx.run(AdoptPhase::Prepare).await;
    assert!(report.succeeded(), "{report}");
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(
        state
            .cloud_key_receipt
            .as_ref()
            .map(|receipt| receipt.inode),
        Some(inode),
        "the unchanged copy keeps its persisted receipt"
    );
    assert_eq!(fs::metadata(fx.layout.cloud_key()).unwrap().ino(), inode);
}

#[tokio::test]
async fn unknown_native_setting_is_refused_by_name_and_writes_no_record() {
    let fx = Fixture::new();
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap()
        + "\n[telemetry]\nendpoint = \"https://collector.example.com\"\n";
    fs::write(&config, text).unwrap();
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("[telemetry]"), "{err}");
    assert!(ops::unfinished(&fx.layout.ops_dir()).unwrap().is_none());
}

#[tokio::test]
async fn prepare_never_touches_native_links_units_or_database() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    assert_eq!(
        fs::read_link(fx.layout.root.join("opt/canterlot/current")).unwrap(),
        Path::new("releases/0123456789ab")
    );
    assert!(
        fx.layout
            .root
            .join("opt/canterlot/releases/0123456789ab/bin/canterlot-hub")
            .is_file()
    );
    assert_eq!(
        fs::read_link(fx.layout.hub_current()).unwrap(),
        Path::new("releases").join(VERSION)
    );
    assert_eq!(
        fs::read_link(fx.layout.web_parent().join("build")).unwrap(),
        Path::new("releases").join(VERSION)
    );
    for cmd in fx.runner.calls() {
        if cmd.program == "systemctl" {
            assert!(
                has(&cmd, &["is-enabled"]) || has(&cmd, &["show"]),
                "prepare must not start or stop units: {cmd:?}"
            );
        }
        if cmd.program == "docker" {
            assert!(
                prepare_may_run(&cmd),
                "prepare must not run the stack: {cmd:?}"
            );
        }
        assert_ne!(
            cmd.program, "sh",
            "prepare must not dump or restore: {cmd:?}"
        );
    }
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.dump.is_none());
    assert!(rec.details.adopt.source_identity.is_some());
}

#[tokio::test]
async fn prepare_validates_both_compose_files_before_anything_native_is_touched() {
    let fx = Fixture::new();
    // Речь даёт монтирование `:ro`; ключ Gotify лежит в уже смонтированном каталоге
    // конфигурации хаба. Оба пути проверяет и подделка compose.
    let report = fx.run(AdoptPhase::Prepare).await;
    assert_eq!(report.record.phase, "fence", "{report}");
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(compose.contains("canterlot-speech"), "{compose}");
    assert!(fx.layout.notify_token().is_file());
    let configs: Vec<Cmd> = fx
        .runner
        .calls()
        .into_iter()
        .filter(|c| c.program == "docker" && has(c, &["config"]))
        .collect();
    assert_eq!(configs.len(), 2, "{configs:#?}");
    assert!(
        configs
            .iter()
            .any(|c| c.args.iter().any(|a| a.ends_with("compose.fenced.yaml")))
    );
    assert!(
        configs
            .iter()
            .any(|c| !c.args.iter().any(|a| a.ends_with("compose.fenced.yaml")))
    );
    assert!(fx.world().native_hub);
    assert!(!fx.events().iter().any(|e| e.starts_with("stop native hub")));
}

#[tokio::test]
async fn prepare_refuses_a_compose_file_that_does_not_validate() {
    let fx = Fixture::new();
    fx.world().fail.insert("config");
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("compose_config_invalid"), "{err}");
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
    assert!(fx.world().native_hub, "no native unit was stopped");
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

#[tokio::test]
async fn the_container_hub_can_read_everything_it_loads_at_startup() {
    use canterlot_ctl::render::{HUB_GID, HUB_UID};
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let hub = fx.layout.hub_etc();
    let world = fx.world();
    for file in [
        "hub.toml",
        "db.url",
        "proxy.secret",
        "tls/hub.crt",
        "tls/hub.key",
        "tls/ca.crt",
    ] {
        assert!(
            world.readable_by(&hub.join(file), HUB_UID, HUB_GID),
            "{file} must be readable as {HUB_UID}:{HUB_GID}"
        );
    }
}

#[tokio::test]
async fn prepare_seeds_previous_web_chunks() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let web = fx.layout.web_release(&VERSION.parse().unwrap());
    assert_eq!(fs::read_to_string(web.join("200.html")).unwrap(), "new");
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/new.js")).unwrap(),
        "new js"
    );
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/old.js")).unwrap(),
        "old js"
    );
}

/// Подготовка, которая успела распаковать выпуск и затем отказала на проверке
/// compose: каталоги каталога выпуска остаются на месте, запись закрывается.
async fn partial_prepare(fx: &Fixture) {
    fx.world().fail.insert("config");
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("compose_config_invalid"), "{err}");
    fx.world().fail.remove("config");
}

fn version() -> Version {
    VERSION.parse().unwrap()
}

#[tokio::test]
async fn prepare_refuses_a_web_entrypoint_left_by_another_bundle_of_the_same_version() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let web = fx.layout.web_release(&version());
    assert_eq!(fs::read_to_string(web.join("200.html")).unwrap(), "new");

    let other = bundle_dir(
        fx.dir.path(),
        "dist-other",
        b"hub",
        &[
            ("200.html", b"other"),
            ("_app/version.json", b"{\"version\":\"a\"}\n"),
            ("_app/immutable/new.js", b"new js"),
            ("_app/immutable/new.js.br", b"new js br"),
        ],
    );
    let err = fx.run_from_err(AdoptPhase::Prepare, other).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("200.html"), "{text}");
    assert_eq!(
        fs::read_to_string(web.join("200.html")).unwrap(),
        "new",
        "the existing release directory is not rewritten"
    );
    assert!(!web::maintenance_flag(&fx.layout).exists());
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
}

#[tokio::test]
async fn prepare_refuses_another_pwa_version_file_of_the_same_version() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let web = fx.layout.web_release(&version());
    assert_eq!(
        fs::read_to_string(web.join("_app/version.json")).unwrap(),
        "{\"version\":\"a\"}\n"
    );

    let other = bundle_dir(
        fx.dir.path(),
        "dist-other",
        b"hub",
        &[
            ("200.html", b"new"),
            ("_app/version.json", b"{\"version\":\"b\"}\n"),
            ("_app/immutable/new.js", b"new js"),
            ("_app/immutable/new.js.br", b"new js br"),
        ],
    );
    let err = fx.run_from_err(AdoptPhase::Prepare, other).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("_app/version.json"), "{text}");
    assert_eq!(
        fs::read_to_string(web.join("_app/version.json")).unwrap(),
        "{\"version\":\"a\"}\n"
    );
}

#[tokio::test]
async fn prepare_refuses_a_compressed_variant_left_by_another_bundle_of_the_same_version() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let web = fx.layout.web_release(&version());
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/new.js.br")).unwrap(),
        "new js br"
    );

    let other = bundle_dir(
        fx.dir.path(),
        "dist-other",
        b"hub",
        &[
            ("200.html", b"new"),
            ("_app/version.json", b"{\"version\":\"a\"}\n"),
            ("_app/immutable/new.js", b"new js"),
            ("_app/immutable/new.js.br", b"other br"),
        ],
    );
    let err = fx.run_from_err(AdoptPhase::Prepare, other).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("new.js.br"), "{text}");
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/new.js.br")).unwrap(),
        "new js br"
    );
}

#[tokio::test]
async fn prepare_refuses_a_hub_binary_left_by_another_bundle_of_the_same_version() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let bin = fx.layout.hub_release(&version()).join("bin");
    assert_eq!(
        fs::read_to_string(bin.join("canterlot-hub")).unwrap(),
        "hub"
    );

    let other = bundle_dir(fx.dir.path(), "dist-other", b"other hub", &web_files());
    let err = fx.run_from_err(AdoptPhase::Prepare, other).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("canterlot-hub"), "{text}");
    assert_eq!(
        fs::read_to_string(bin.join("canterlot-hub")).unwrap(),
        "hub",
        "the existing hub binary is not replaced"
    );
}

#[tokio::test]
async fn run_does_not_enter_the_window_when_the_release_conflicts() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;

    let other = bundle_dir(
        fx.dir.path(),
        "dist-other",
        b"hub",
        &[
            ("200.html", b"other"),
            ("_app/version.json", b"{\"version\":\"a\"}\n"),
            ("_app/immutable/new.js", b"new js"),
            ("_app/immutable/new.js.br", b"new js br"),
        ],
    );
    let err = fx.run_from_err(AdoptPhase::Run, other).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(
        !web::maintenance_flag(&fx.layout).exists(),
        "the window must not start"
    );
    assert!(fx.world().native_hub, "the native hub is still running");
    assert!(
        !fx.events()
            .iter()
            .any(|event| event == "disable canterlot-hub"),
        "{:?}",
        fx.events()
    );
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
}

#[tokio::test]
async fn prepare_refuses_a_release_directory_missing_a_file_instead_of_repairing_it() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let web = fx.layout.web_release(&version());
    fs::remove_file(web.join("_app/immutable/new.js")).unwrap();

    let same = bundle_dir(fx.dir.path(), "dist-same", b"hub", &web_files());
    let err = fx.run_from_err(AdoptPhase::Prepare, same).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("new.js"), "{text}");
    assert!(
        !web.join("_app/immutable/new.js").exists(),
        "the missing file is not repaired in place"
    );
}

#[tokio::test]
async fn prepare_refuses_an_existing_csp_before_creating_a_release_target() {
    let fx = Fixture::new();
    let root = fx.layout.hub_release(&version());
    write(&root.join("csp.txt"), b"synthetic-other-csp\n");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("CSP"), "{text}");
    assert_eq!(
        fs::read(root.join("csp.txt")).unwrap(),
        b"synthetic-other-csp\n",
        "an existing CSP is never replaced"
    );
    assert!(!root.join("bin").exists(), "no hub target was created");
    assert!(
        !fx.layout.web_release(&version()).exists(),
        "no web target was created"
    );
}

#[tokio::test]
async fn prepare_refuses_a_csp_with_the_wrong_mode_before_creating_a_target() {
    let fx = Fixture::new();
    let root = fx.layout.hub_release(&version());
    let bundle = release_dir(fx.dir.path());
    let csp = fs::read(bundle.join(format!("canterlot-csp-{VERSION}.txt"))).unwrap();
    write(&root.join("csp.txt"), &csp);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(root.join("csp.txt"), fs::Permissions::from_mode(0o600)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("mode 0600"), "{text}");
    assert_eq!(fs::read(root.join("csp.txt")).unwrap(), csp);
    assert!(!root.join("bin").exists());
    assert!(!fx.layout.web_release(&version()).exists());
}

#[tokio::test]
async fn prepare_refuses_a_stale_hub_before_creating_or_checking_the_web_target() {
    let fx = Fixture::new();
    let root = fx.layout.hub_release(&version());
    write(&root.join("bin/canterlot-hub"), b"synthetic-stale-hub");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(root.join("bin"), fs::Permissions::from_mode(0o755)).unwrap();

    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("hub bin"), "{text}");
    assert_eq!(
        fs::read(root.join("bin/canterlot-hub")).unwrap(),
        b"synthetic-stale-hub",
        "the stale hub is preserved"
    );
    assert!(!root.join("csp.txt").exists());
    assert!(!fx.layout.web_release(&version()).exists());
}

#[tokio::test]
async fn prepare_refuses_a_symlinked_previous_web_before_touching_a_release_target() {
    let fx = Fixture::new();
    let previous = fx.dir.path().join("previous-web-symlink");
    let outside = fx.dir.path().join("outside-immutable");
    fs::create_dir_all(previous.join("_app")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, previous.join("_app/immutable")).unwrap();

    let mut args = fx.args(AdoptPhase::Prepare);
    args.previous_web = Some(previous);
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("plain directory") || text.contains("previous_web"),
        "{text}"
    );
    assert!(!fx.layout.hub_release(&version()).exists());
    assert!(!fx.layout.web_release(&version()).exists());
}

#[tokio::test]
async fn prepare_refuses_unproven_extra_web_files_without_repairing_them() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let web = fx.layout.web_release(&version());
    let extra = web.join("_app/immutable/unproven.js");
    write(&extra, b"synthetic-unproven-chunk");

    let mut args = fx.args(AdoptPhase::Prepare);
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("no provenance"), "{text}");
    assert_eq!(fs::read(&extra).unwrap(), b"synthetic-unproven-chunk");
    assert_eq!(fs::read_to_string(web.join("200.html")).unwrap(), "new");
}

#[tokio::test]
async fn prepare_refuses_an_encoded_variant_of_a_current_asset_before_merging_it() {
    let fx = Fixture::new();
    let web = tar_gz(&[
        ("200.html", b"new" as &[u8]),
        ("_app/version.json", b"{\"version\":\"a\"}\n"),
        ("_app/immutable/new.js", b"new js"),
    ]);
    let bundle = bundle_dir_archives(
        fx.dir.path(),
        "dist-no-br",
        VERSION,
        &tar_gz(&[("canterlot-hub", b"hub")]),
        &web,
    );
    let previous = fx.dir.path().join("previous-web-encoded");
    write(
        &previous.join("_app/immutable/new.js.br"),
        b"synthetic-stale-encoding",
    );

    let mut args = fx.args_from(AdoptPhase::Prepare, bundle);
    args.previous_web = Some(previous);
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("derived from the current asset"), "{text}");
    assert!(!fx.layout.web_release(&version()).exists());
}

#[tokio::test]
async fn prepare_refuses_a_link_entry_in_an_adopt_archive_before_extracting() {
    let fx = Fixture::new();
    let bundle = bundle_dir_archives(
        fx.dir.path(),
        "dist-link",
        VERSION,
        &tar_gz_symlink("link", "../../outside"),
        &tar_gz(&[("200.html", b"new")]),
    );

    let err = fx.run_from_err(AdoptPhase::Prepare, bundle).await;
    let text = err.to_string();
    assert!(text.contains("not a regular file or directory"), "{text}");
    assert!(!fx.layout.hub_release(&version()).exists());
    assert!(!fx.layout.web_release(&version()).exists());
}

#[tokio::test]
async fn prepare_refuses_an_empty_file_in_an_adopt_archive_before_extracting() {
    let fx = Fixture::new();
    let bundle = bundle_dir_archives(
        fx.dir.path(),
        "dist-empty",
        VERSION,
        &tar_gz(&[("canterlot-hub", b"")]),
        &tar_gz(&[("200.html", b"new")]),
    );

    let err = fx.run_from_err(AdoptPhase::Prepare, bundle).await;
    let text = err.to_string();
    assert!(text.contains("is empty"), "{text}");
    assert!(!fx.layout.hub_release(&version()).exists());
}

#[tokio::test]
async fn run_refuses_payload_drift_before_the_window_without_archives() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let web = fx.layout.web_release(&version());
    fs::write(web.join("200.html"), b"synthetic-drift").unwrap();

    let mut args = fx.args(AdoptPhase::Run);
    args.from_dir = None;
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("drifted"), "{text}");
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert!(fx.world().native_hub);
    assert!(
        !fx.events()
            .iter()
            .any(|event| event == "disable canterlot-hub"),
        "{:?}",
        fx.events()
    );
    assert_eq!(fs::read(web.join("200.html")).unwrap(), b"synthetic-drift");

    let back = fx.run(AdoptPhase::Abort).await;
    assert!(back.succeeded(), "{back}");
}

#[tokio::test]
async fn run_refuses_when_the_web_build_selector_points_elsewhere() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let build = fx.layout.web_parent().join("build");
    fs::remove_file(&build).unwrap();
    symlink("releases/other", &build).unwrap();

    let mut args = fx.args(AdoptPhase::Run);
    args.from_dir = None;
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("web build"), "{text}");
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn run_refuses_when_the_hub_current_selector_points_elsewhere() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let current = fx.layout.hub_current();
    fs::remove_file(&current).unwrap();
    symlink("releases/other", &current).unwrap();

    let mut args = fx.args(AdoptPhase::Run);
    args.from_dir = None;
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("hub current"), "{text}");
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn run_refuses_when_the_enclosing_release_root_mode_drifts() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let releases = fx
        .layout
        .hub_release(&version())
        .parent()
        .unwrap()
        .to_path_buf();
    fs::set_permissions(&releases, fs::Permissions::from_mode(0o700)).unwrap();

    let mut args = fx.args(AdoptPhase::Run);
    args.from_dir = None;
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("hub releases root"), "{text}");
    assert!(text.contains("mode"), "{text}");
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

#[tokio::test]
async fn repeated_prepare_refuses_a_conflicting_version_or_bundle() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;

    let mut args = fx.args(AdoptPhase::Prepare);
    args.from_dir = None;
    args.version = Some("1.80.1".parse().unwrap());
    let err = fx.run_args(args).await.unwrap_err();
    assert!(err.to_string().contains("adopt_argument_conflict"), "{err}");

    let other = bundle_dir(fx.dir.path(), "dist-other-hub", b"other hub", &web_files());
    let err = fx.run_from_err(AdoptPhase::Prepare, other).await;
    let text = err.to_string();
    assert!(text.contains("adopt_argument_conflict"), "{text}");
    assert!(text.contains("different verified bundle"), "{text}");
}

#[tokio::test]
async fn switch_without_archives_accepts_valid_evidence_and_rejects_a_conflicting_bundle() {
    let fx = Fixture::new();
    let prepared = fx.run(AdoptPhase::Prepare).await;
    let id = prepared.record.id;

    let other = bundle_dir(
        fx.dir.path(),
        "dist-other-switch",
        b"other hub",
        &web_files(),
    );
    let err = fx.run_from_err(AdoptPhase::Switch, other).await;
    assert!(err.to_string().contains("adopt_argument_conflict"), "{err}");
    assert!(!web::maintenance_flag(&fx.layout).exists());

    let mut args = fx.args(AdoptPhase::Switch);
    args.from_dir = None;
    args.previous_web = None;
    let report = fx.run_args(args).await.unwrap();
    assert_eq!(report.record.id, id);
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert!(report.record.details.adopt.release_evidence.is_some());
}

#[tokio::test]
async fn an_unmarked_fence_verifies_existing_payload_when_a_bundle_is_supplied() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let prior = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    let mut rec = ops::begin(
        &fx.layout.ops_dir(),
        OpRecord::new(OpKind::Adopt, Some(version())),
    )
    .unwrap();
    rec.details.adopt.source_identity = prior.details.adopt.source_identity.clone();
    rec.details.adopt.fingerprint = prior.details.adopt.fingerprint.clone();
    rec.details.adopt.passwordless_source = prior.details.adopt.passwordless_source;
    rec.details.adopt.notify_token_layout_migrated = true;
    rec.details.migrations = prior.details.migrations.clone();
    rec.details.tables = prior.details.tables;
    ops::advance(&fx.layout.ops_dir(), &mut rec, "fence").unwrap();

    let bundle = bundle_dir(fx.dir.path(), "dist-verify-legacy", b"hub", &web_files());
    let report = fx.run_from(AdoptPhase::Run, bundle).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert!(report.record.details.adopt.release_evidence.is_some());
}

#[tokio::test]
async fn legacy_promotion_checks_the_served_release_selectors() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let prior = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    let mut rec = ops::begin(
        &fx.layout.ops_dir(),
        OpRecord::new(OpKind::Adopt, Some(version())),
    )
    .unwrap();
    rec.details.adopt.source_identity = prior.details.adopt.source_identity.clone();
    rec.details.adopt.fingerprint = prior.details.adopt.fingerprint.clone();
    rec.details.adopt.passwordless_source = prior.details.adopt.passwordless_source;
    rec.details.adopt.notify_token_layout_migrated = true;
    rec.details.migrations = prior.details.migrations.clone();
    rec.details.tables = prior.details.tables;
    ops::advance(&fx.layout.ops_dir(), &mut rec, "fence").unwrap();
    let build = fx.layout.web_parent().join("build");
    fs::remove_file(&build).unwrap();
    symlink("releases/other", &build).unwrap();

    let bundle = bundle_dir(fx.dir.path(), "dist-legacy-selector", b"hub", &web_files());
    let err = fx.run_from_err(AdoptPhase::Run, bundle).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("web build"), "{text}");
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn an_interrupted_legacy_fence_fails_closed_without_claiming_nothing_stopped() {
    let fx = Fixture::new();
    fs::create_dir_all(fx.layout.web_parent()).unwrap();
    web::set_maintenance(&fx.layout).unwrap();
    let mut rec = ops::begin(
        &fx.layout.ops_dir(),
        OpRecord::new(OpKind::Adopt, Some(version())),
    )
    .unwrap();
    rec.details.adopt.fence_dropin = true;
    rec.traffic = Traffic::Fenced;
    rec.details.adopt.notify_token_layout_migrated = true;
    ops::advance(&fx.layout.ops_dir(), &mut rec, "fence").unwrap();

    let mut args = fx.args(AdoptPhase::Run);
    args.from_dir = None;
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("release_payload_unverified"), "{text}");
    assert!(text.contains("window state"), "{text}");
    assert!(!text.contains("nothing native was stopped"), "{text}");
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_eq!(
        ops::latest(&fx.layout.ops_dir()).unwrap().unwrap().phase,
        "fence"
    );

    let back = fx.run(AdoptPhase::Abort).await;
    assert!(
        matches!(
            back.record.result,
            Some(OpResult::Aborted { .. } | OpResult::NeedsOwner { .. })
        ),
        "{back}"
    );
}

#[tokio::test]
async fn a_legacy_record_past_fence_fails_closed_and_keeps_maintenance() {
    let fx = Fixture::new();
    fs::create_dir_all(fx.layout.web_parent()).unwrap();
    web::set_maintenance(&fx.layout).unwrap();
    let mut rec = ops::begin(
        &fx.layout.ops_dir(),
        OpRecord::new(OpKind::Adopt, Some(version())),
    )
    .unwrap();
    rec.details.adopt.notify_token_layout_migrated = true;
    ops::advance(&fx.layout.ops_dir(), &mut rec, "dump").unwrap();

    let mut args = fx.args(AdoptPhase::Run);
    args.from_dir = None;
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("release_payload_unverified"), "{text}");
    assert!(text.contains("window state"), "{text}");
    assert!(web::maintenance_flag(&fx.layout).exists());
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "dump");

    let back = fx.run(AdoptPhase::Abort).await;
    assert!(
        matches!(
            back.record.result,
            Some(OpResult::Aborted { .. } | OpResult::NeedsOwner { .. })
        ),
        "{back}"
    );
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

#[tokio::test]
async fn a_legacy_awaiting_admit_cannot_publish_without_evidence() {
    let fx = Fixture::new();
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    rec.details.adopt.release_evidence = None;
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    let hub_before = fx.world().compose_hub.clone();

    let mut args = fx.args(AdoptPhase::Admit);
    args.from_dir = None;
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("release_payload_unverified"), "{text}");
    assert!(text.contains("window state"), "{text}");
    assert!(fx.world().maint());
    assert_eq!(fx.world().compose_hub, hub_before);
    assert!(!fx.events().iter().any(|event| event.contains("public")));

    let back = fx.run(AdoptPhase::Abort).await;
    assert!(
        matches!(
            back.record.result,
            Some(OpResult::Aborted { .. } | OpResult::NeedsOwner { .. })
        ),
        "{back}"
    );
    assert!(fx.world().native_hub);
    assert!(!fx.world().maint());
}

#[tokio::test]
async fn prepare_refuses_a_release_file_with_the_wrong_mode() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let hub = fx.layout.hub_release(&version()).join("bin/canterlot-hub");
    fs::set_permissions(&hub, fs::Permissions::from_mode(0o600)).unwrap();

    let same = bundle_dir(fx.dir.path(), "dist-same-mode", b"hub", &web_files());
    let err = fx.run_from_err(AdoptPhase::Prepare, same).await;
    let text = err.to_string();
    assert!(text.contains("release_payload_conflict"), "{text}");
    assert!(text.contains("mode"), "{text}");
    assert_eq!(
        fs::metadata(&hub).unwrap().permissions().mode() & 0o777,
        0o600,
        "the wrong mode is not repaired in place"
    );
}

#[tokio::test]
async fn prepare_keeps_archive_sidecars_over_previous_web_copies() {
    let fx = Fixture::new();
    let previous = fx.dir.path().join("previous-web-shared-sidecar");
    write(&previous.join("_app/immutable/new.js"), b"old base");
    write(
        &previous.join("_app/immutable/new.js.br"),
        b"old compressed sidecar",
    );

    let mut args = fx.args(AdoptPhase::Prepare);
    args.previous_web = Some(previous);
    let report = fx.run_args(args).await.unwrap();
    assert_eq!(report.record.phase, "fence", "{report}");
    let web = fx.layout.web_release(&version());
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/new.js")).unwrap(),
        "new js",
        "the selected archive wins over the previous base"
    );
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/new.js.br")).unwrap(),
        "new js br",
        "the selected archive wins over the previous sidecar"
    );
}

#[tokio::test]
async fn a_matching_prepare_repeat_keeps_old_immutable_chunks() {
    let fx = Fixture::new();
    partial_prepare(&fx).await;
    let web = fx.layout.web_release(&version());
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/old.js")).unwrap(),
        "old js"
    );
    let csp = fx.layout.hub_release(&version()).join("csp.txt");
    let csp_inode = fs::metadata(&csp).unwrap().ino();

    let same = bundle_dir(fx.dir.path(), "dist-same", b"hub", &web_files());
    let report = fx.run_from(AdoptPhase::Prepare, same).await;
    assert_eq!(report.record.phase, "fence");
    let recorded = serde_json::to_value(&report.record).unwrap();
    assert_eq!(
        recorded["details"]["adopt"]["release_evidence"]["version"], VERSION,
        "prepare records durable evidence that the release was verified"
    );
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/old.js")).unwrap(),
        "old js",
        "an extra chunk from the previous web tree is normal"
    );
    assert_eq!(
        fs::metadata(&csp).unwrap().ino(),
        csp_inode,
        "a matching CSP is not replaced"
    );
    assert_eq!(fs::read_to_string(web.join("200.html")).unwrap(), "new");
}

#[tokio::test]
async fn an_unmarked_prepared_record_is_refused_before_maintenance_and_can_abort() {
    let fx = Fixture::new();
    let hub = fx.layout.hub_release(&version()).join("bin");
    write(&hub.join("canterlot-hub"), b"old hub");
    let web = fx.layout.web_release(&version());
    write(&web.join("200.html"), b"old web");
    let mut rec = ops::begin(
        &fx.layout.ops_dir(),
        OpRecord::new(OpKind::Adopt, Some(version())),
    )
    .unwrap();
    ops::advance(&fx.layout.ops_dir(), &mut rec, "fence").unwrap();

    let mut args = fx.args(AdoptPhase::Run);
    args.from_dir = None;
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("release_payload_unverified"), "{text}");
    assert!(
        !web::maintenance_flag(&fx.layout).exists(),
        "the window must not start"
    );
    assert!(fx.world().native_hub, "the native hub is still running");
    assert!(
        !fx.events()
            .iter()
            .any(|event| event == "disable canterlot-hub"),
        "{:?}",
        fx.events()
    );
    assert_eq!(
        fs::read(web.join("200.html")).unwrap(),
        b"old web",
        "the release directory is left as it is"
    );

    let status = fx.run(AdoptPhase::Status).await;
    assert!(
        status
            .next
            .iter()
            .any(|line| line.contains("no durable release evidence")),
        "{status}"
    );
    assert!(
        !status
            .next
            .iter()
            .any(|line| line.contains("To continue the window")),
        "{status}"
    );

    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded(), "{report}");
    assert!(
        matches!(report.record.result, Some(OpResult::Aborted { .. })),
        "{:?}",
        report.record.result
    );
    assert!(fx.world().native_hub, "abort returns to the native hub");
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fs::read(web.join("200.html")).unwrap(), b"old web");
}

#[tokio::test]
async fn abort_then_a_distinct_version_recovers_without_removing_the_old_release() {
    let fx = Fixture::new();
    let old = fx.layout.web_release(&version());
    write(&old.join("200.html"), b"old web");
    let mut rec = ops::begin(
        &fx.layout.ops_dir(),
        OpRecord::new(OpKind::Adopt, Some(version())),
    )
    .unwrap();
    ops::advance(&fx.layout.ops_dir(), &mut rec, "fence").unwrap();
    let mut args = fx.args(AdoptPhase::Run);
    args.from_dir = None;
    args.previous_web = None;
    let err = fx.run_args(args).await.unwrap_err();
    assert!(
        err.to_string().contains("release_payload_unverified"),
        "{err}"
    );

    let aborted = fx.run(AdoptPhase::Abort).await;
    assert!(aborted.succeeded(), "{aborted}");

    let next = "1.80.1";
    let bundle = bundle_dir_version(
        fx.dir.path(),
        "dist-next",
        next,
        b"next hub",
        &[
            ("200.html", b"next"),
            ("_app/version.json", b"{\"version\":\"next\"}\n"),
            ("_app/immutable/new.js", b"next js"),
            ("_app/immutable/new.js.br", b"next br"),
        ],
    );
    let report = fx.run_from(AdoptPhase::Prepare, bundle).await;
    assert_eq!(report.record.phase, "fence");
    let next: Version = next.parse().unwrap();
    assert_eq!(
        fs::read_to_string(fx.layout.web_release(&next).join("200.html")).unwrap(),
        "next"
    );
    assert_eq!(
        fs::read(old.join("200.html")).unwrap(),
        b"old web",
        "the old release directory is left for manual cleanup"
    );
}

#[tokio::test]
async fn prepare_is_idempotent_and_resumes_from_the_record() {
    let fx = Fixture::new();
    let first = fx.run(AdoptPhase::Prepare).await;
    let second = fx.run(AdoptPhase::Prepare).await;
    assert_eq!(
        first.record.id, second.record.id,
        "the same operation is resumed"
    );
    assert_eq!(second.record.phase, "fence");
    assert_eq!(
        fs::read_to_string(fx.layout.hub_etc().join("proxy.secret")).unwrap(),
        "proxy-secret-bytes"
    );
}

// ---- окно ----------------------------------------------------------------------------

#[tokio::test]
async fn switch_moves_the_database_and_stops_before_admit() {
    let fx = Fixture::new();
    let report = fx.run(AdoptPhase::Run).await;
    let rec = &report.record;
    assert!(report.succeeded(), "{report}");
    assert_eq!(rec.phase, "awaiting_admit", "{rec:#?}");
    assert!(rec.result.is_none());
    assert_eq!(rec.dump.as_ref().unwrap().extension().unwrap(), "dump");
    assert!(rec.dump.as_ref().unwrap().is_file());
    assert!(rec.details.adopt.moved_identity.is_some());
    assert_eq!(
        rec.details.adopt.compose_system_identifier.as_deref(),
        Some(COMPOSE_SYSID)
    );

    let ev = fx.events();
    let stop = pos(&ev, "stop native hub");
    let dump = pos(&ev, "dump");
    let up_pg = pos(&ev, "compose up postgres");
    let restore = pos(&ev, "restore");
    let fenced = pos(&ev, "compose up hub");
    let recreate = fenced;
    let probe = pos(&ev, "probe ok");
    assert!(stop < dump, "{ev:#?}");
    assert!(dump < up_pg, "{ev:#?}");
    assert!(up_pg < restore, "{ev:#?}");
    assert!(restore < recreate, "{ev:#?}");
    assert!(recreate < probe, "{ev:#?}");
    // Нативный хаб остановлен до дампа, публичного compose-хаба ещё нет.
    assert!(!fx.world().native_hub);
    assert!(!ev.iter().any(|e| e.contains("public")), "{ev:#?}");
    // Хаб поднят в ограждении: обслуживание включено к моменту остановки и пробы.
    assert!(ev[pos(&ev, "stop native hub")].contains("maintenance=true"));
    assert!(ev[fenced].contains("maintenance=true"), "{ev:#?}");
    // Caddy поднимается в ограждении: обслуживание и фронт готовы к admit.
    assert!(ev.iter().any(|e| e == "compose up caddy"), "{ev:#?}");
    assert!(fx.world().caddy_up);
    // Флаг обслуживания остаётся до admit.
    assert!(web::maintenance_flag(&fx.layout).exists());
    // Дамп и восстановление — по одному разу.
    assert_eq!(fx.world().dump_count, 1);
    assert_eq!(fx.world().restore_count, 1);
    // Пересоздание postgres не тащит за собой анонимные тома: данные живут на хосте.
    assert!(
        fx.runner
            .calls()
            .iter()
            .any(|c| c.program == "docker" && has(c, &["--renew-anon-volumes"])),
        "recreate must renew anonymous volumes"
    );
    // Нативные юниты целы: включены и база не тронута.
    let native_checks = ev.iter().filter(|e| *e == "native identity").count();
    assert!(native_checks >= 2, "{ev:#?}");
    let back = report.next.join("\n");
    assert!(back.contains("canterlot adopt admit"), "{back}");
    assert!(back.contains("canterlot adopt abort"), "{back}");
    assert!(
        back.contains("reverse_proxy hub.example.internal:8080"),
        "{back}"
    );
}

#[tokio::test]
async fn identity_mismatch_stops_before_the_hub_starts() {
    let fx = Fixture::new();
    fx.world().compose_owner = "00000000-0000-7000-8000-0000000000ff".into();
    let report = fx.run(AdoptPhase::Run).await;
    assert!(!report.succeeded(), "{report}");
    let rec = report.record;
    assert!(
        matches!(rec.result, Some(OpResult::FailedBeforeChange { .. })),
        "{rec:#?}"
    );
    let ev = fx.events();
    assert!(!ev.iter().any(|e| e.contains("probe")), "{ev:#?}");
    // Нативный хаб снова запущен, обслуживание снято.
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

#[tokio::test]
async fn candidate_failure_returns_to_the_native_install() {
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    let report = fx.run(AdoptPhase::Run).await;
    assert!(!report.succeeded(), "{report}");
    let rendered = report.to_string();
    assert!(rendered.contains("fenced hub"), "{rendered}");
    let ev = fx.events();
    assert!(pos(&ev, "compose down") > pos(&ev, "compose up hub"));
    assert!(
        ev.last().unwrap().starts_with("start native hub"),
        "{ev:#?}"
    );
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
    // Автоматический возврат убирает копию так же, как abort: хаб остановлен до `DROP`.
    let stop = pos(&ev, "compose stop");
    let drop = pos_eq(&ev, "drop compose database canterlot");
    assert!(stop < drop, "{ev:#?}");
    assert!(fx.world().dbs.keys().all(|n| !n.starts_with("canterlot")));
}

// ---- продолжение после сбоя ----------------------------------------------------------

type CrashPred = Arc<dyn Fn(&mut World, &Cmd) -> bool + Send + Sync>;

/// Команда, на которой «процесс» умирает до запуска, как SIGKILL. Предикат может
/// оставить мир в состоянии, которое команда успела бы создать до смерти.
struct Crash {
    inner: FakeRunner,
    world: Arc<Mutex<World>>,
    pred: CrashPred,
}

#[async_trait]
impl Runner for Crash {
    async fn run(&self, cmd: Cmd) -> Result<Output, CtlError> {
        if (self.pred)(&mut self.world.lock().unwrap(), &cmd) {
            panic!("simulated crash before {cmd:?}");
        }
        self.inner.run(cmd).await
    }
}

impl Fixture {
    async fn crash(&self, phase: AdoptPhase, pred: CrashPred) -> bool {
        let runner = Crash {
            inner: self.runner.clone(),
            world: self.world.clone(),
            pred,
        };
        let args = self.args(phase);
        let layout = self.layout.clone();
        let src = src();
        let task = tokio::spawn(async move {
            adopt(&args, &layout, &runner, &src, &host())
                .await
                .map(|_| ())
        });
        match task.await {
            Err(err) => err.is_panic(),
            Ok(_) => false,
        }
    }
}

#[tokio::test]
async fn resume_after_a_crash_at_the_dump_dumps_once() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "sh" && cmd.args.iter().any(|a| a == "pg_dump")
            }),
        )
        .await;
    assert!(crashed, "the crash must happen at the dump");
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "dump");
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit");
    assert_eq!(fx.world().dump_count, 1, "the dump must not repeat");
    assert_eq!(fx.world().restore_count, 1);
}

#[tokio::test]
async fn a_passwordless_resume_creates_the_role_with_the_persisted_password() {
    let fx = Fixture::passwordless();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["exec", "-T", "postgres", "psql"])
                    && stdin(cmd).contains("CREATE ROLE canterlot")
            }),
        )
        .await;
    assert!(crashed, "the crash must happen before the role is created");
    let staged = staged_role_password(&fx);
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "restore");
    assert!(rec.details.adopt.shell_intent);
    assert!(rec.details.adopt.shell_oid.is_none());

    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert_eq!(staged_role_password(&fx), staged);
    assert_eq!(fx.world().role_password.as_deref(), Some(staged.as_str()));
    assert_eq!(fx.world().restore_count, 1);
}

#[tokio::test]
async fn a_reboot_during_the_dump_does_not_start_the_fenced_native_hub() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "sh" && cmd.args.iter().any(|a| a == "pg_dump")
            }),
        )
        .await;
    assert!(crashed);
    // Юнит выключен ограждением: перезагрузка его не поднимает.
    fx.world().reboot();
    assert!(!fx.world().native_hub);
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert_eq!(fx.world().dump_count, 1);
    assert!(!fx.events().iter().any(|e| e == "native hub restarted"));
}

#[tokio::test]
async fn a_native_hub_that_runs_during_the_dump_makes_the_dump_stale_and_it_is_taken_again() {
    let fx = Fixture::new();
    fx.world().restart_during_dump = true;
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert_eq!(fx.world().dump_count, 2, "the stale dump is refused");
    // Первый дамп убран с диска: остался один файл, и он последний.
    let dumps: Vec<_> = fs::read_dir(fx.layout.backups())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "dump"))
        .collect();
    assert_eq!(dumps.len(), 1);
    assert_eq!(report.record.dump.as_ref(), Some(&dumps[0].path()));
    // Запись, сделанная хабом после первого снимка, есть в копии: счётчики новые.
    let rows = fx.world().rows_of("canterlot").cloned().unwrap();
    assert_eq!(rows["sessions"], 8);
    assert!(!fx.world().native_hub);
}

#[tokio::test]
async fn an_insert_before_the_fence_does_not_fail_a_healthy_restore() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    // Воркеры писали в живую базу после подготовки и до остановки хаба.
    fx.world().native_write("sessions", 1);
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert_eq!(fx.world().rows_of("canterlot").unwrap()["sessions"], 8);
}

#[tokio::test]
async fn the_fence_disables_the_native_unit_and_every_way_back_enables_it() {
    let fx = Fixture::new();
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.details.adopt.hub_was_enabled, Some(true));
    assert!(!fx.world().hub_enabled, "a reboot must not start the hub");
    // Окно ещё открыто: перезагрузка не поднимает нативный хаб.
    fx.world().reboot();
    assert!(!fx.world().native_hub);
    fx.run(AdoptPhase::Abort).await;
    assert!(fx.world().hub_enabled, "abort enables the unit again");
    assert!(fx.world().native_hub);

    // Отказ окна возвращает юнит так же.
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    fx.run(AdoptPhase::Run).await;
    assert!(fx.world().hub_enabled && fx.world().native_hub);
}

#[tokio::test]
async fn resume_after_a_crash_during_the_restore_swaps_once() {
    let fx = Fixture::new();
    // Сбой после завершённого pg_restore в служебную базу, до проверки и обмена имён.
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["exec", "-T", "postgres", "psql"])
                    && stdin(cmd).contains("from installation")
            }),
        )
        .await;
    assert!(crashed, "the crash must happen after the restore");
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "restore");
    assert!(!rec.details.adopt.restore_marker.as_ref().unwrap().is_file());
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit");
    assert_eq!(fx.world().dump_count, 1);
    assert_eq!(fx.world().restore_count, 1, "the restore must not repeat");
}

// ---- admit и abort --------------------------------------------------------------------

#[tokio::test]
async fn admit_publishes_grpc_and_disables_native_units() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    assert!(fx.world().compose_hub.is_some());
    let report = fx.run(AdoptPhase::Admit).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(report.record.result, Some(OpResult::Done));
    assert_eq!(report.record.traffic, Traffic::Admitted);
    let ev = fx.events();
    let public = pos(&ev, &format!("compose up hub {VERSION} public"));
    let disable_hub = pos(&ev, "disable canterlot-hub");
    let disable_pg = pos(&ev, "disable postgresql");
    assert!(public < disable_hub && disable_hub < disable_pg, "{ev:#?}");
    // Обслуживание снято, публичный хаб проверен.
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert!(ev.iter().filter(|e| e.starts_with("probe ok")).count() >= 2);
    assert!(!fx.world().native_hub);
}

#[tokio::test]
async fn admit_that_cannot_disable_is_forward_only_and_retries() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().fail.insert("disable");
    let publishes = |fx: &Fixture| {
        fx.runner
            .calls()
            .iter()
            .filter(|c| {
                c.program == "docker"
                    && has(c, &["up"])
                    && c.args.iter().any(|a| a == "hub")
                    && !c.args.iter().any(|a| a.ends_with("compose.fenced.yaml"))
            })
            .count()
    };
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(err.to_string().contains("admitted"), "{err}");
    assert_eq!(publishes(&fx), 1);
    // Трафик уже допущен: откат после admit запрещён.
    let err = fx.run_err(AdoptPhase::Abort).await;
    assert!(matches!(err, CtlError::ForwardOnly), "{err}");
    // Повтор доводит выключение нативных юнитов и не публикует второй раз.
    let report = fx.run(AdoptPhase::Admit).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(report.record.result, Some(OpResult::Done));
    assert!(!fx.world().native_hub);
    assert_eq!(publishes(&fx), 1, "the retry must not publish again");
}

#[tokio::test]
async fn a_reboot_between_the_commit_and_the_public_up_does_not_start_the_native_hub() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    let crashed = fx
        .crash(
            AdoptPhase::Admit,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.iter().any(|a| a == "hub")
                    && !cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"))
            }),
        )
        .await;
    assert!(crashed);
    fx.world().reboot();
    assert!(
        !fx.world().native_hub,
        "the fenced unit stays down across the reboot"
    );
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    assert!(!fx.events().iter().any(|e| e == "native hub restarted"));
}

#[tokio::test]
async fn a_retried_admit_rechecks_the_native_hub() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    let crashed = fx
        .crash(
            AdoptPhase::Admit,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.iter().any(|a| a == "hub")
                    && !cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"))
            }),
        )
        .await;
    assert!(crashed);
    // Кто-то снял drop-in и запустил нативный хаб, пока admit стоял на точке фиксации.
    fx.world().lift_fence_and_start_native_hub();
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(err.to_string().contains("native_hub_active"), "{err}");
    assert!(
        !fx.events().iter().any(|e| e.contains("public")),
        "nothing is published beside a running native hub"
    );
    fx.world().native_hub = false;
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    assert!(
        report
            .record
            .details
            .warnings
            .iter()
            .any(|w| w.starts_with("native_hub_ran_after_the_dump")),
        "{:?}",
        report.record.details.warnings
    );
}

#[tokio::test]
async fn a_crash_after_admitted_is_finished_without_publishing_again() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.run(AdoptPhase::Admit).await;
    let publishes = |fx: &Fixture| fx.events().iter().filter(|e| e.contains("public")).count();
    assert_eq!(publishes(&fx), 1);
    // Процесс умер между записью `admitted` и закрытием операции.
    let mut rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.history.iter().any(|(_, phase)| phase == "admitted"));
    rec.phase = "admitted".into();
    rec.result = None;
    rec.db_identity = None;
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    assert!(report.record.db_identity.is_some());
    assert_eq!(publishes(&fx), 1, "no second publication");
}

#[tokio::test]
async fn a_retry_after_the_native_postgres_stopped_does_not_query_it() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().fail.insert("disable_pg_after");
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(err.to_string().contains("admitted"), "{err}");
    assert!(!fx.world().pg_running);
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    assert!(
        !fx.events().iter().any(|e| e == "native psql while stopped"),
        "{:#?}",
        fx.events()
    );
}

#[tokio::test]
async fn abort_before_admit_restores_the_native_units() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded(), "{report}");
    assert!(matches!(
        report.record.result,
        Some(OpResult::Aborted { .. })
    ));
    assert_eq!(report.record.traffic, Traffic::Admitted);
    // Тождество в запись не пишется: установка вернулась к нативной,
    // и `canterlot update` не должен сверяться с базой compose.
    assert!(report.record.db_identity.is_none());
    let ev = fx.events();
    let down = pos(&ev, "compose down");
    let start = pos(&ev, "start native hub");
    assert!(down < start, "{ev:#?}");
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

/// Предикат сбоя: `psql` кластера compose с запросом, содержащим `needle`.
fn crash_on_compose_psql(needle: &'static str) -> CrashPred {
    Arc::new(move |_: &mut World, cmd: &Cmd| {
        cmd.program == "docker"
            && has(cmd, &["exec", "-T", "postgres", "psql"])
            && stdin(cmd).contains(needle)
    })
}

#[tokio::test]
async fn abort_after_a_crash_before_the_shell_check_keeps_a_preexisting_database() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    // После подготовки в кластере compose появились база `canterlot` и служебная база
    // чужой операции (подготовка нашла бы их сама: здесь они возникают позже).
    let foreign = "canterlot_restore_00000000000000000000000000000001";
    {
        let mut world = fx.world();
        world.dbs.insert("canterlot".into(), 31000);
        world
            .rows
            .insert("canterlot".into(), BTreeMap::from([("legacy".into(), 5)]));
        world.dbs.insert(foreign.into(), 31001);
    }
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            crash_on_compose_psql("from pg_database where datname in"),
        )
        .await;
    assert!(crashed, "the crash must come right after the cluster id");
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "restore");
    assert!(rec.details.adopt.compose_system_identifier.is_some());
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(matches!(
        report.record.result,
        Some(OpResult::Aborted { .. })
    ));
    let world = fx.world();
    assert_eq!(
        world.dbs.get("canterlot"),
        Some(&31000),
        "{:#?}",
        world.events
    );
    assert_eq!(world.rows["canterlot"]["legacy"], 5);
    assert_eq!(world.dbs.get(foreign), Some(&31001));
    assert!(world.native_hub);
}

#[tokio::test]
async fn a_preexisting_compose_database_is_refused_in_prepare_before_the_fence() {
    let fx = Fixture::new();
    fx.world().dbs.insert("canterlot".into(), 31000);
    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(
        err.to_string().contains("compose_database_present"),
        "{err}"
    );
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(
        matches!(rec.result, Some(OpResult::FailedBeforeChange { .. })),
        "{rec:#?}"
    );
    let world = fx.world();
    assert_eq!(world.dbs.get("canterlot"), Some(&31000));
    assert!(
        !world
            .events
            .iter()
            .any(|e| e.starts_with("stop native hub")),
        "the native hub was never stopped: {:#?}",
        world.events
    );
    assert!(world.native_hub && !world.dropin_exists());
    assert_eq!(world.dump_count, 0);
}

#[tokio::test]
async fn a_database_created_between_prepare_and_restore_is_refused_and_left_alone() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    fx.world().dbs.insert("canterlot".into(), 31000);
    let report = fx.run(AdoptPhase::Run).await;
    assert!(
        matches!(
            report.record.result,
            Some(OpResult::FailedBeforeChange { .. })
        ),
        "{report}"
    );
    assert!(report.to_string().contains("did not create"), "{report}");
    let world = fx.world();
    assert_eq!(world.dbs.get("canterlot"), Some(&31000));
    assert!(!world.events.iter().any(|e| e.starts_with("swap ")));
    assert!(world.native_hub);
}

#[tokio::test]
async fn a_shell_that_gained_objects_during_the_restore_is_neither_swapped_nor_dropped() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|world: &mut World, cmd: &Cmd| {
                // Пока идёт долгое восстановление, кто-то создал объект в другой схеме.
                if cmd.program == "sh" && has(cmd, &["--exit-on-error"]) {
                    world.extra_objects.insert("canterlot".into(), 1);
                }
                false
            }),
        )
        .await;
    assert!(!crashed);
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    let Some(OpResult::NeedsOwner { steps }) = &rec.result else {
        panic!("{rec:#?}");
    };
    assert!(steps.iter().any(|s| s.contains("not empty")), "{steps:#?}");
    let world = fx.world();
    assert!(!world.events.iter().any(|e| e.starts_with("swap ")));
    assert!(world.dbs.contains_key("canterlot"), "the shell is kept");
    assert!(
        !world
            .dbs
            .keys()
            .any(|n| n.starts_with("canterlot_restore_")),
        "the copy is dropped"
    );
    assert!(world.native_hub, "the native install is back");
}

#[tokio::test]
async fn a_replaced_shell_is_not_swapped_and_not_dropped() {
    let fx = Fixture::new();
    fx.crash(
        AdoptPhase::Run,
        Arc::new(|world: &mut World, cmd: &Cmd| {
            if cmd.program == "sh" && has(cmd, &["--exit-on-error"]) {
                // Оболочку заменили чужой базой с тем же именем.
                world.dbs.insert("canterlot".into(), 99999);
            }
            false
        }),
    )
    .await;
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(
        matches!(rec.result, Some(OpResult::FailedBeforeChange { .. })),
        "{rec:#?}"
    );
    let world = fx.world();
    assert!(!world.events.iter().any(|e| e.starts_with("swap ")));
    assert_eq!(world.dbs.get("canterlot"), Some(&99999));
    assert!(world.native_hub);
}

#[tokio::test]
async fn a_completed_restore_is_not_swapped_over_a_shell_that_gained_objects() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(AdoptPhase::Run, crash_on_compose_psql("from installation"))
        .await;
    assert!(crashed, "the crash comes after pg_restore finished");
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.details.adopt.restore_finished);
    fx.world().extra_objects.insert("canterlot".into(), 1);
    let report = fx.run(AdoptPhase::Run).await;
    assert!(
        matches!(report.record.result, Some(OpResult::NeedsOwner { .. })),
        "{report}"
    );
    assert!(!fx.events().iter().any(|e| e.starts_with("swap ")));
}

#[tokio::test]
async fn abort_stops_the_compose_hub_before_it_drops_the_copy() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    assert!(
        fx.world().compose_hub.is_some(),
        "the fenced hub is connected"
    );
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(
        matches!(report.record.result, Some(OpResult::Aborted { .. })),
        "{report}"
    );
    let ev = fx.events();
    let stop = pos(&ev, "compose stop");
    let drop = pos_eq(&ev, "drop compose database canterlot");
    let start = pos(&ev, "start native hub");
    assert!(stop < drop && drop < start, "{ev:#?}");
    assert!(
        !ev.iter().any(|e| e.contains("refused")),
        "no drop met an active client: {ev:#?}"
    );
    let world = fx.world();
    assert!(
        !world.dbs.contains_key("canterlot"),
        "the copy is gone: {:?}",
        world.dbs
    );
    assert!(world.dbs.keys().all(|n| !n.starts_with("canterlot_")));
}

#[tokio::test]
async fn abort_never_starts_the_native_hub_while_the_compose_hub_may_still_run() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().fail.insert("stop");
    let err = fx.run_err(AdoptPhase::Abort).await;
    assert!(err.to_string().contains("NOT started"), "{err}");
    {
        let world = fx.world();
        assert!(!world.native_hub, "two hubs must never share the database");
        assert!(world.dbs.contains_key("canterlot"), "nothing was dropped");
        assert!(
            !world
                .events
                .iter()
                .any(|e| e == "drop compose database canterlot"),
            "{:#?}",
            world.events
        );
    }
    // Повтор после того, как владелец устранил причину, доводит возврат.
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(matches!(
        report.record.result,
        Some(OpResult::Aborted { .. })
    ));
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn abort_that_cannot_drop_the_copy_is_not_reported_as_aborted() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().fail.insert("drop");
    let report = fx.run(AdoptPhase::Abort).await;
    let Some(OpResult::NeedsOwner { steps }) = &report.record.result else {
        panic!("{report}");
    };
    assert!(
        steps
            .iter()
            .any(|s| s.contains("drop the database `canterlot`")),
        "{steps:#?}"
    );
    assert!(!report.succeeded());
    assert!(fx.world().native_hub, "the native install is running");
}

#[tokio::test]
async fn abort_after_admit_refuses_as_forward_only() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.run(AdoptPhase::Admit).await;
    let err = fx.run_err(AdoptPhase::Abort).await;
    assert!(matches!(err, CtlError::ForwardOnly), "{err}");
    // Повторный перенос после admit запрещён: установка уже в compose.
    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(matches!(err, CtlError::AlreadyAdopted), "{err}");
}

#[tokio::test]
async fn resume_after_a_crash_at_any_phase_does_not_repeat_the_move() {
    // Фаза, на которой «умирает» процесс, и признак команды этой фазы.
    type CrashFn = Arc<dyn Fn(&mut World, &Cmd) -> bool + Send + Sync>;
    let cases: [(&str, CrashFn); 4] = [
        (
            "postgres",
            Arc::new(|world: &mut World, cmd: &Cmd| {
                !world.native_hub
                    && cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.last().map(String::as_str) == Some("postgres")
            }),
        ),
        (
            "identity",
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["exec", "-T", "postgres", "psql"])
                    && arg_after(cmd, "-d").as_deref() == Some("canterlot")
                    && stdin(cmd).contains("from installation")
            }),
        ),
        (
            "probe",
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.iter().any(|a| a == "hub")
                    && cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"))
            }),
        ),
        (
            "switchback",
            Arc::new(|world: &mut World, cmd: &Cmd| {
                cmd.program == "systemctl"
                    && has(cmd, &["is-enabled"])
                    && world.events.iter().any(|e| e.starts_with("probe ok"))
            }),
        ),
    ];
    for (phase, pred) in cases {
        let fx = Fixture::new();
        let crashed = fx.crash(AdoptPhase::Run, pred).await;
        assert!(crashed, "{phase}: the crash must happen");
        let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
        assert_eq!(rec.phase, phase);
        let report = fx.run(AdoptPhase::Run).await;
        assert_eq!(report.record.phase, "awaiting_admit", "{phase}: {report}");
        assert_eq!(fx.world().dump_count, 1, "{phase}: dump must not repeat");
        assert_eq!(
            fx.world().restore_count,
            1,
            "{phase}: restore must not repeat"
        );
    }
}

#[tokio::test]
async fn purge_never_removes_paths_adopted_from_the_native_install() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    let opt = fx.layout.root.join("opt/canterlot");
    assert!(!removed.iter().any(|p| p.starts_with(&opt)), "{removed:?}");
    assert!(
        manual
            .iter()
            .any(|item| item.path.starts_with(&opt) && item.reason.contains("adopted")),
        "{manual:?}"
    );
    // Нативное дерево и данные целы.
    assert!(
        opt.join("releases/0123456789ab/bin/canterlot-hub")
            .is_file()
    );
    assert!(
        fx.layout
            .root
            .join("etc/canterlot/attachments/file.bin")
            .is_file()
    );
}

#[tokio::test]
async fn purge_removes_only_the_installers_cloud_key_copy() {
    const KEY: &str = "{\"synthetic\":\"purge-copy\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    let staged = fx.layout.cloud_key();
    assert!(staged.is_file());

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (_, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(!staged.exists(), "purge must remove the installer copy");
    assert!(source.is_file(), "the native key is not removed");
    assert!(!manual.iter().any(|item| item.path == staged), "{manual:?}");
}

#[tokio::test]
async fn purge_keeps_foreign_files_next_to_the_cloud_key() {
    const KEY: &str = "{\"synthetic\":\"purge-foreign\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    let dir = fx.layout.cloud_key_dir();
    let foreign = dir.join("foreign.txt");
    write(&foreign, "not the installer's");

    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (_, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(foreign.is_file(), "a foreign file must not be removed");
    assert!(
        dir.is_dir(),
        "the directory is retained with foreign content"
    );
    assert!(
        manual
            .iter()
            .any(|item| item.path == dir && item.reason.contains("not proven to belong")),
        "{manual:?}"
    );
    assert!(!fx.layout.cloud_key().exists());
}

#[tokio::test]
async fn purge_never_recurses_into_the_cloud_key_directory_or_its_descendants() {
    const KEY: &str = "{\"synthetic\":\"purge-descendant\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    let dir = fx.layout.cloud_key_dir();
    let descendant = dir.join("unrecorded");
    fs::create_dir(&descendant).unwrap();
    write(&descendant.join("keep.txt"), "keep");

    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.created_paths.push(descendant.clone());
    state.save(&fx.layout).unwrap();
    let (_, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    assert!(descendant.join("keep.txt").is_file());
    assert!(manual.iter().any(|item| item.path == dir), "{manual:?}");
}

#[tokio::test]
async fn purge_blocks_parents_when_removing_the_empty_key_directory_fails() {
    const KEY: &str = "{\"synthetic\":\"purge-rmdir-error\"}";
    let fx = Fixture::new();
    let native = fx.layout.root.join("etc/canterlot");
    let source = native.join("cloud.key");
    write(&source, KEY);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    fx.world()
        .owners
        .insert(source.clone(), (NATIVE_UID, NATIVE_GID));
    let config = native.join("hub.toml");
    let text =
        fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
    fs::write(&config, text).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    let dir = fx.layout.cloud_key_dir();
    let parent = native.clone();
    let mut state = InstallState::load(&fx.layout).unwrap().unwrap();
    state.created_paths.push(parent.clone());
    state.save(&fx.layout).unwrap();
    // Удаление пустого каталога требует записи в родителя; без неё rmdir падает, а
    // очистка обязана оставить родителя и назвать ручной шаг.
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let (_, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(dir.is_dir());
    assert!(parent.is_dir(), "a parent with uncertain residue stays");
    assert!(manual.iter().any(|item| item.path == dir), "{manual:?}");
}

#[tokio::test]
async fn a_kill_inside_pg_restore_never_swaps_the_partial_copy() {
    // `pg_restore` может умереть после любой таблицы: созданы все, данные — только
    // первые. Ни одна такая копия не должна попасть в обмен имён.
    for tables in 1..TABLES.len() {
        let fx = Fixture::new();
        let crashed = fx
            .crash(
                AdoptPhase::Run,
                Arc::new(move |world: &mut World, cmd: &Cmd| {
                    if cmd.program == "sh" && has(cmd, &["--exit-on-error"]) {
                        if let Some(db) = arg_after(cmd, "-d") {
                            world.load_partial(&db, tables);
                        }
                        return true;
                    }
                    false
                }),
            )
            .await;
        assert!(crashed, "{tables}: the crash must happen inside pg_restore");
        let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
        assert_eq!(rec.phase, "restore");
        assert!(
            !rec.details.adopt.restore_finished,
            "{tables}: pg_restore did not return success"
        );
        let report = fx.run(AdoptPhase::Run).await;
        assert_eq!(report.record.phase, "awaiting_admit", "{tables}: {report}");
        assert_eq!(fx.world().dump_count, 1, "{tables}");
        assert_eq!(
            fx.world().restore_count,
            1,
            "{tables}: the interrupted copy is dropped and restored once"
        );
        let ev = fx.events();
        assert!(
            ev.iter()
                .any(|e| e.starts_with("drop compose database canterlot_restore_")),
            "{tables}: {ev:#?}"
        );
        assert!(
            ev.iter().any(|e| e.starts_with("swap ")),
            "{tables}: {ev:#?}"
        );
        let rows = fx.world().rows_of("canterlot").cloned().unwrap();
        assert_eq!(
            rows.len(),
            TABLES.len(),
            "{tables}: the live copy is complete"
        );
    }
}

#[tokio::test]
async fn a_recorded_restore_with_empty_tables_is_refused() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|world: &mut World, cmd: &Cmd| {
                if cmd.program == "sh" && has(cmd, &["--exit-on-error"]) {
                    if let Some(db) = arg_after(cmd, "-d") {
                        world.load_partial(&db, 2);
                    }
                    return true;
                }
                false
            }),
        )
        .await;
    assert!(crashed);
    // Запись утверждает, что восстановление дошло до конца: копию спасают только
    // построчные счётчики таблиц.
    let mut rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    rec.details.adopt.restore_finished = true;
    ops::checkpoint(&fx.layout.ops_dir(), &rec).unwrap();
    let report = fx.run(AdoptPhase::Run).await;
    let rendered = report.to_string();
    assert!(rendered.contains("incomplete"), "{rendered}");
    assert!(
        !fx.events().iter().any(|e| e.starts_with("swap ")),
        "a partial copy must never be swapped in"
    );
    assert!(fx.world().native_hub, "the native install is back");
}

#[tokio::test]
async fn a_native_restart_after_the_dump_stops_every_later_phase() {
    type CrashFn = Arc<dyn Fn(&mut World, &Cmd) -> bool + Send + Sync>;
    let cases: [(&str, CrashFn); 6] = [
        (
            "postgres",
            Arc::new(|world: &mut World, cmd: &Cmd| {
                !world.native_hub
                    && cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.iter().any(|a| a == "postgres")
            }),
        ),
        (
            "restore",
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["exec", "-T", "postgres", "psql"])
                    && arg_after(cmd, "-d").is_some_and(|db| db.starts_with("canterlot_restore_"))
                    && stdin(cmd).contains("from installation")
            }),
        ),
        (
            "identity",
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["exec", "-T", "postgres", "psql"])
                    && arg_after(cmd, "-d").as_deref() == Some("canterlot")
                    && stdin(cmd).contains("from installation")
            }),
        ),
        (
            "recreate",
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker" && has(cmd, &["--renew-anon-volumes"])
            }),
        ),
        (
            "probe",
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.iter().any(|a| a == "hub")
                    && cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"))
            }),
        ),
        (
            "switchback",
            Arc::new(|world: &mut World, cmd: &Cmd| {
                cmd.program == "systemctl"
                    && has(cmd, &["is-enabled"])
                    && world.events.iter().any(|e| e.starts_with("probe ok"))
            }),
        ),
    ];
    for (phase, pred) in cases {
        let fx = Fixture::new();
        let crashed = fx.crash(AdoptPhase::Run, pred).await;
        assert!(crashed, "{phase}: the crash must happen");
        assert_eq!(
            ops::unfinished(&fx.layout.ops_dir())
                .unwrap()
                .unwrap()
                .phase,
            phase
        );
        // Кто-то снял drop-in и запустил нативный хаб уже после дампа: перезагрузка
        // этого не сделала бы, а ручной `start` при drop-in'е тоже.
        fx.world().lift_fence_and_start_native_hub();
        let err = fx.run_err(AdoptPhase::Run).await;
        assert!(
            err.to_string().contains("native_hub_restarted"),
            "{phase}: {err}"
        );
        assert_eq!(fx.world().dump_count, 1, "{phase}: no second dump");
    }
}

#[tokio::test]
async fn a_native_restart_after_the_dump_was_taken_discards_it_and_dumps_again() {
    let fx = Fixture::new();
    // Процесс умирает сразу после готового дампа, до его принятия: запись остаётся на
    // фазе `dump` с файлом на диске.
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|world: &mut World, cmd: &Cmd| {
                cmd.program == "systemctl"
                    && has(cmd, &["is-active", "canterlot-hub"])
                    && world.dump_count == 1
            }),
        )
        .await;
    assert!(crashed, "the crash must come after the first dump");
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "dump");
    assert!(!rec.details.adopt.dump_accepted);
    // Пока `adopt` не работал, хаб запустили вручную, дав ему записать в базу, и
    // остановили: следа в systemd не осталось, но drop-in снят.
    {
        let mut world = fx.world();
        world.lift_fence_and_start_native_hub();
        world.native_write("sessions", 1);
        world.native_hub = false;
        world.active_since.clear();
    }
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert_eq!(fx.world().dump_count, 2, "the stale dump is taken again");
    assert_eq!(fx.world().rows_of("canterlot").unwrap()["sessions"], 8);
    assert!(fx.world().dropin_exists(), "the fence is put back");
}

#[tokio::test]
async fn admit_refuses_when_the_native_hub_restarted_after_the_dump() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().lift_fence_and_start_native_hub();
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(err.to_string().contains("native_hub_restarted"), "{err}");
    // До точки фиксации возврат ещё возможен.
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(matches!(
        report.record.result,
        Some(OpResult::Aborted { .. })
    ));
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_later_update_record_does_not_reopen_adopt() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.run(AdoptPhase::Admit).await;
    let mut rec = ops::begin(
        &fx.layout.ops_dir(),
        ops::OpRecord::new(OpKind::Update, Some("1.8.0".parse().unwrap())),
    )
    .unwrap();
    ops::finish(&fx.layout.ops_dir(), &mut rec, OpResult::Done).unwrap();
    // Последняя запись — обновление, но перенос всё равно виден.
    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(matches!(err, CtlError::AlreadyAdopted), "{err}");
    let err = fx.run_err(AdoptPhase::Abort).await;
    assert!(matches!(err, CtlError::ForwardOnly), "{err}");
}

#[tokio::test]
async fn abort_after_prepare_only_brings_the_native_install_back() {
    let fx = Fixture::new();
    let prepared = fx.run(AdoptPhase::Prepare).await;
    assert_eq!(prepared.record.phase, "fence");
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(matches!(
        report.record.result,
        Some(OpResult::Aborted { .. })
    ));
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
    // Стек compose в этой операции не поднимался: возврату нечего в нём останавливать,
    // а postgres проверки подготовки уже остановлен ею самой.
    assert!(
        fx.runner
            .calls()
            .iter()
            .filter(|c| c.program == "docker")
            .all(prepare_may_run),
        "{:#?}",
        fx.runner.calls()
    );
    let ev = fx.events();
    assert!(
        ev.iter().any(|e| e == "prepare check stopped postgres"),
        "{ev:#?}"
    );
}

#[tokio::test]
async fn a_crash_in_admit_is_forward_only() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    let crashed = fx
        .crash(
            AdoptPhase::Admit,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.iter().any(|a| a == "hub")
                    && !cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"))
            }),
        )
        .await;
    assert!(crashed, "the crash must happen at the public up");
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(
        rec.details.adopt.committed,
        "the commit point is recorded before the public up"
    );
    let err = fx.run_err(AdoptPhase::Abort).await;
    assert!(matches!(err, CtlError::ForwardOnly), "{err}");
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
}

#[tokio::test]
async fn a_failed_public_probe_is_forward_only_and_retryable() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().fail.insert("candidate");
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(err.to_string().contains("forward-only"), "{err}");
    let err = fx.run_err(AdoptPhase::Abort).await;
    assert!(matches!(err, CtlError::ForwardOnly), "{err}");
    assert!(
        web::maintenance_flag(&fx.layout).exists(),
        "traffic was never cleared"
    );
    fx.world().fail.remove("candidate");
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

#[tokio::test]
async fn adopt_after_an_aborted_attempt_moves_the_database_again() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.run(AdoptPhase::Abort).await;
    // Abort убрал копию базы: второе окно начинается с пустой базы compose.
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    let moved = report.record.details.adopt.moved_identity.clone().unwrap();
    assert_eq!(report.record.db_identity.as_ref(), Some(&moved));
    // `canterlot update` после aborted и успешного adopt видит тождество перенесённой базы.
    assert_eq!(
        ops::last_identity(&fx.layout.ops_dir()).unwrap(),
        Some(moved)
    );
    assert_eq!(fx.world().dump_count, 2);
}

#[tokio::test]
async fn prepare_refuses_native_data_owned_by_another_account() {
    let fx = Fixture::new();
    fx.world().stat_owner = "root".into();
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("owned by root"), "{err}");
}

#[tokio::test]
async fn prepare_refuses_a_native_cluster_with_other_databases() {
    let fx = Fixture::new();
    fx.world().other_databases = vec!["other_app".into()];
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("other_app"), "{err}");
}

#[tokio::test]
async fn prepare_refuses_a_target_hub_incompatible_with_the_native_migrations() {
    let fx = Fixture::new();
    fx.world().migrations_manifest = Some(
        "{\"migrations\":[{\"version\":1,\"description\":\"m\",\"checksum\":\"ff\"}]}\n".into(),
    );
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("migrations_incompatible"), "{err}");
}

#[tokio::test]
async fn a_native_config_without_dictation_renders_it_disabled() {
    let fx = Fixture::new();
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap();
    let cut = text.find("[dictation]").unwrap();
    let end = text.find("[enroll]").unwrap();
    fs::write(&config, format!("{}{}", &text[..cut], &text[end..])).unwrap();
    fs::remove_dir_all(fx.layout.root.join("run/canterlot-speech")).unwrap();
    fx.run(AdoptPhase::Prepare).await;
    let hub = fs::read_to_string(fx.layout.hub_etc().join("hub.toml")).unwrap();
    let doc: toml::Table = toml::from_str(&hub).unwrap();
    // Без таблицы хаб включил бы диктовку по умолчанию.
    assert_eq!(doc["dictation"]["enabled"].as_bool(), Some(false), "{hub}");
    assert!(doc["dictation"].get("socket").is_none(), "{hub}");
}

#[tokio::test]
async fn a_missing_speech_directory_disables_dictation_with_a_warning() {
    let fx = Fixture::new();
    fs::remove_dir_all(fx.layout.root.join("run/canterlot-speech")).unwrap();
    let report = fx.run(AdoptPhase::Prepare).await;
    let hub = fs::read_to_string(fx.layout.hub_etc().join("hub.toml")).unwrap();
    assert!(
        hub.contains("enabled = false") && !hub.contains("speech.sock"),
        "{hub}"
    );
    assert!(
        report
            .record
            .details
            .warnings
            .iter()
            .any(|w| w.contains("dictation")),
        "{:?}",
        report.record.details.warnings
    );
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(!compose.contains("canterlot-speech"), "{compose}");
}

#[tokio::test]
async fn a_failed_window_that_cannot_return_asks_for_manual_steps() {
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    fx.world().fail.insert("down");
    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(err.to_string().contains("stop it by hand"), "{err}");
    // «Нативный хаб работает» не печатается, если это не проверено: запись остаётся
    // незавершённой с ручными шагами.
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.details.manual.iter().any(|s| s.contains("compose")));
}

#[tokio::test]
async fn a_native_account_that_cannot_read_its_files_stops_before_admit() {
    let fx = Fixture::new();
    fx.world().fail.insert("unreadable");
    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(
        err.to_string().contains("runuser test -r notify token"),
        "{err}"
    );
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(
        matches!(rec.result, Some(OpResult::FailedBeforeChange { .. })),
        "{rec:#?}"
    );
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert_eq!(rec.phase, "done");
}

#[tokio::test]
async fn a_speech_socket_that_disappears_between_attempts_is_unmounted() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Prepare,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "chgrp" && cmd.args.iter().any(|a| a == "-R")
            }),
        )
        .await;
    assert!(crashed, "the crash must happen inside prepare");
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.speech_socket.is_some());
    // Служба речи с прошлой попытки исчезла: монтирование не должно остаться.
    fs::remove_dir_all(fx.layout.root.join("run/canterlot-speech")).unwrap();
    let report = fx.run(AdoptPhase::Prepare).await;
    assert_eq!(report.record.phase, "fence");
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(!compose.contains("canterlot-speech"), "{compose}");
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.speech_socket.is_none());
}

// ---- ограждение юнита drop-in'ом ------------------------------------------------------

fn dropin(fx: &Fixture) -> PathBuf {
    canterlot_ctl::adopt::fence_dropin_path(&fx.layout)
}

#[tokio::test]
async fn the_fence_writes_a_dropin_before_it_stops_the_hub_and_records_it() {
    let fx = Fixture::new();
    let report = fx.run(AdoptPhase::Run).await;
    assert!(report.record.details.adopt.fence_dropin);
    let text = fs::read_to_string(dropin(&fx)).unwrap();
    assert!(
        text.contains("[Unit]\nConditionPathExists=/"),
        "an unmet condition keeps the unit down: {text}"
    );
    assert_eq!(
        fs::metadata(dropin(&fx)).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let ev = fx.events();
    let reload = pos_eq(&ev, "daemon-reload dropin=present");
    let disable = pos_eq(&ev, "unit canterlot-hub disabled");
    let stop = pos(&ev, "stop native hub");
    assert!(reload < disable && disable < stop, "{ev:#?}");
}

#[tokio::test]
async fn a_manual_start_during_the_window_does_not_start_the_native_hub_and_admit_completes() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    // Ручной `start` (или `systemctl restart` из привычки) при drop-in'е успешен,
    // но юнит остаётся неактивным.
    let out = fx
        .runner
        .run(Cmd {
            program: "systemctl".into(),
            args: vec!["start".into(), "canterlot-hub".into()],
            stdin: None,
            as_user: None,
            env: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(out.status, 0);
    assert!(!fx.world().native_hub, "the fence must hold");
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    assert!(
        report.record.details.warnings.is_empty(),
        "{:?}",
        report.record.details.warnings
    );
}

#[tokio::test]
async fn a_reboot_with_an_empty_timestamp_does_not_stop_the_admit() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    // systemd после перезагрузки не помнит время запуска выключенного юнита.
    fx.world().reboot();
    assert!(fx.world().active_since.is_empty());
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    assert!(
        report.record.details.warnings.is_empty(),
        "no false warning after the commit: {:?}",
        report.record.details.warnings
    );
    assert!(!fx.events().iter().any(|e| e == "native hub restarted"));
}

#[tokio::test]
async fn a_reboot_inside_the_window_does_not_refuse_the_next_phases() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker" && has(cmd, &["--renew-anon-volumes"])
            }),
        )
        .await;
    assert!(crashed);
    fx.world().reboot();
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert_eq!(fx.world().dump_count, 1);
}

#[tokio::test]
async fn the_dropin_stays_after_a_successful_admit() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    assert!(
        dropin(&fx).is_file(),
        "the native hub must never start again"
    );
    fx.world().reboot();
    assert!(!fx.world().native_hub);
}

#[tokio::test]
async fn abort_removes_the_dropin_and_reloads_before_the_native_start() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    assert!(dropin(&fx).is_file());
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(
        matches!(report.record.result, Some(OpResult::Aborted { .. })),
        "{report}"
    );
    assert!(!dropin(&fx).exists());
    assert!(!report.record.details.adopt.fence_dropin);
    let ev = fx.events();
    let reload = pos_eq(&ev, "daemon-reload dropin=absent");
    let enable = pos_eq(&ev, "enable canterlot-hub");
    let start = pos(&ev, "start native hub");
    assert!(reload < enable && enable < start, "{ev:#?}");
    assert!(
        !ev.iter().any(|e| e.contains("skipped by the fence")),
        "{ev:#?}"
    );
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn the_automatic_return_removes_the_dropin_before_it_starts_the_native_hub() {
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    let report = fx.run(AdoptPhase::Run).await;
    assert!(!report.succeeded(), "{report}");
    assert!(!dropin(&fx).exists());
    let ev = fx.events();
    assert!(
        pos_eq(&ev, "daemon-reload dropin=absent") < pos(&ev, "start native hub"),
        "{ev:#?}"
    );
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_fence_that_fails_after_the_dropin_still_returns_with_the_dropin_removed() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    // Проверка владельцев после остановки хаба падает: возврат из ограждения.
    fx.world().fail.insert("find");
    let report = fx.run(AdoptPhase::Run).await;
    assert!(
        matches!(
            report.record.result,
            Some(OpResult::FailedBeforeChange { .. })
        ),
        "{report}"
    );
    assert!(!dropin(&fx).exists());
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn a_disabled_native_unit_is_refused_at_the_fence_before_anything_is_stopped() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    fx.world().hub_enabled = false;
    let report = fx.run(AdoptPhase::Run).await;
    let rendered = report.to_string();
    assert!(rendered.contains("native_unit_not_enabled"), "{rendered}");
    let ev = fx.events();
    assert!(
        !ev.iter().any(|e| e.starts_with("stop native hub")),
        "{ev:#?}"
    );
    assert!(!dropin(&fx).exists());
    assert_eq!(fx.world().dump_count, 0);
    assert!(fx.world().native_hub);
}

#[tokio::test]
async fn the_compose_stop_that_fails_lists_the_last_resort_for_a_dead_docker() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().fail.insert("stop");
    let err = fx.run_err(AdoptPhase::Abort).await;
    let text = err.to_string();
    assert!(text.contains("last resort"), "{text}");
    assert!(text.contains("adopt-fence.conf"), "{text}");
    assert!(text.contains("systemctl daemon-reload"), "{text}");
    assert!(
        text.contains("systemctl enable --now canterlot-hub"),
        "{text}"
    );
    assert!(text.contains("maintenance"), "{text}");
    // Запись хранит те же шаги, их печатает и `adopt status`.
    let status = fx.run(AdoptPhase::Status).await;
    assert!(status.to_string().contains("last resort"), "{}", status);
    assert!(
        dropin(&fx).exists(),
        "the fence stays until the hub is down"
    );
}

#[tokio::test]
async fn the_compose_stop_check_lists_restarting_and_paused_containers() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.run(AdoptPhase::Abort).await;
    let ps = fx
        .runner
        .calls()
        .into_iter()
        .find(|c| c.program == "docker" && has(c, &["ps", "--status", "running"]))
        .expect("abort checks that the compose hub stopped");
    assert!(has(&ps, &["--status", "restarting"]), "{ps:?}");
    assert!(has(&ps, &["--status", "paused"]), "{ps:?}");
}

// ---- права на данные после остановки хаба ---------------------------------------------

#[tokio::test]
async fn an_attachment_written_by_the_native_hub_after_prepare_is_usable_by_the_container() {
    use canterlot_ctl::render::{HUB_GID, HUB_UID};
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    // Между подготовкой и ограждением живой хаб принял загрузку: блоб `0600` в новом
    // каталоге шарда `0700`, оба под своей учётной записью.
    let (blob, shard) = {
        let mut world = fx.world();
        let blob = world.native_hub_file("ab/cd/blob.bin", 0o600);
        (blob.clone(), blob.parent().unwrap().to_path_buf())
    };
    assert!(
        !fx.world().readable_by(&blob, HUB_UID, HUB_GID),
        "before the fence the container cannot read the blob"
    );
    fx.run(AdoptPhase::Run).await;
    let report = fx.run(AdoptPhase::Admit).await;
    assert_eq!(report.record.result, Some(OpResult::Done), "{report}");
    let world = fx.world();
    assert!(world.readable_by(&blob, HUB_UID, HUB_GID), "{blob:?}");
    assert!(
        world.can(&blob, HUB_UID, HUB_GID, 0o6),
        "the container may replace the blob"
    );
    assert!(
        world.can(&shard, HUB_UID, HUB_GID, 0o7),
        "the container may upload into the shard directory"
    );
    // Прежний вложенный файл подготовки остаётся доступен.
    assert!(world.readable_by(
        &fx.layout.root.join("etc/canterlot/attachments/file.bin"),
        HUB_UID,
        HUB_GID
    ));
}

#[tokio::test]
async fn the_fence_names_a_file_of_another_owner_created_after_prepare_and_returns() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let foreign = fx
        .layout
        .root
        .join("etc/canterlot/attachments/ab/foreign.bin");
    fx.world().foreign_file = Some(foreign);
    let report = fx.run(AdoptPhase::Run).await;
    let rendered = report.to_string();
    assert!(rendered.contains("foreign.bin"), "{rendered}");
    assert!(
        matches!(
            report.record.result,
            Some(OpResult::FailedBeforeChange { .. })
        ),
        "{report}"
    );
    assert!(fx.world().native_hub, "back on the native hub");
    assert!(!dropin(&fx).exists());
    assert_eq!(fx.world().dump_count, 0);
}

#[tokio::test]
async fn the_owner_check_names_what_failed_and_tolerates_a_vanishing_file() {
    let fx = Fixture::new();
    fx.world().fail.insert("find");
    let err = fx.run_err(AdoptPhase::Prepare).await;
    let text = err.to_string();
    assert!(text.contains("owner_check_failed"), "{text}");
    assert!(text.contains("attachments"), "{text}");
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let find = fx
        .runner
        .calls()
        .into_iter()
        .find(|c| c.program == "find")
        .unwrap();
    assert!(has(&find, &["-ignore_readdir_race"]), "{find:?}");
}

// ---- подготовка тянет образы и проверяет кластер --------------------------------------

#[tokio::test]
async fn prepare_pulls_the_images_before_the_window() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    let ev = fx.events();
    assert!(
        pos_eq(&ev, "compose pull") < pos(&ev, "stop native hub"),
        "{ev:#?}"
    );
    let pull = fx
        .runner
        .calls()
        .into_iter()
        .find(|c| c.program == "docker" && has(c, &["pull"]))
        .unwrap();
    assert!(has(&pull, &["postgres", "caddy"]), "{pull:?}");
}

#[tokio::test]
async fn an_image_that_cannot_be_pulled_stops_before_anything_native_is_touched() {
    let fx = Fixture::new();
    fx.world().fail.insert("pull");
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("image_pull_failed"), "{err}");
    assert!(fx.world().native_hub);
}

// ---- что делать после обрыва ----------------------------------------------------------

#[tokio::test]
async fn status_after_an_interrupted_restore_prints_switch_and_abort() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "sh" && has(cmd, &["--exit-on-error"])
            }),
        )
        .await;
    assert!(crashed);
    let report = fx.run(AdoptPhase::Status).await;
    assert_eq!(report.record.phase, "restore");
    let text = report.to_string();
    assert!(text.contains("sudo canterlot adopt switch"), "{text}");
    assert!(text.contains("sudo canterlot adopt abort"), "{text}");
    assert!(!text.contains("adopt admit"), "{text}");
}

#[tokio::test]
async fn status_after_the_commit_point_prints_admit_only() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().fail.insert("candidate");
    fx.run_err(AdoptPhase::Admit).await;
    let report = fx.run(AdoptPhase::Status).await;
    let text = report.next.join("\n");
    assert!(text.contains("sudo canterlot adopt admit"), "{text}");
    assert!(!text.contains("adopt abort"), "{text}");
    // Команда окна на такой фазе называет `admit`, а не перезаписывает запись.
    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(err.to_string().contains("adopt admit"), "{err}");
}

#[tokio::test]
async fn the_window_command_at_an_abort_phase_names_abort_and_keeps_the_manual_steps() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().fail.insert("stop");
    fx.run_err(AdoptPhase::Abort).await;
    let before = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(before.phase, "abort");
    assert!(!before.details.manual.is_empty());
    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(err.to_string().contains("adopt abort"), "{err}");
    let after = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(after.details.manual, before.details.manual);
}

#[tokio::test]
async fn a_restore_without_its_dump_goes_back_to_native_and_is_saved() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["exec", "-T", "postgres", "psql"])
                    && arg_after(cmd, "-d").is_some_and(|db| db.starts_with("canterlot_restore_"))
            }),
        )
        .await;
    assert!(crashed, "the crash must come in the restore phase");
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    fs::remove_file(rec.dump.unwrap()).unwrap();
    let report = fx.run(AdoptPhase::Run).await;
    assert!(
        matches!(
            report.record.result,
            Some(OpResult::FailedBeforeChange { .. })
        ),
        "{report}"
    );
    assert!(report.to_string().contains("no verified dump"), "{report}");
    assert!(fx.world().native_hub);
    assert!(!dropin(&fx).exists());
}

#[tokio::test]
async fn status_reports_the_pending_operation() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let report = fx.run(AdoptPhase::Status).await;
    assert_eq!(report.record.kind, OpKind::Adopt);
    assert_eq!(report.record.phase, "fence");
    let next = report.next.join("\n");
    assert!(next.contains("canterlot adopt switch"), "{next}");
    assert!(next.contains("canterlot adopt abort"), "{next}");
}

#[tokio::test]
async fn prepare_refuses_a_descendant_with_another_owner_before_the_recursive_change() {
    let fx = Fixture::new();
    let foreign = fx
        .layout
        .root
        .join("etc/canterlot/attachments/sub/foreign.bin");
    fx.world().foreign_file = Some(foreign.clone());
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("foreign.bin"), "{err}");
    assert!(
        !fx.runner
            .calls()
            .iter()
            .any(|c| (c.program == "chgrp" || c.program == "chmod") && has(c, &["-R"])),
        "no recursive change may run"
    );
}

#[tokio::test]
async fn a_fresh_attempt_rebuilds_everything_derived_from_the_native_install() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let aborted = fx.run(AdoptPhase::Abort).await;
    assert!(matches!(
        aborted.record.result,
        Some(OpResult::Aborted { .. })
    ));
    let before = fs::read_to_string(fx.layout.hub_etc().join("hub.toml")).unwrap();
    assert!(before.contains(HUB_NOTIFY_TOKEN), "{before}");
    // Владелец переехал на другие вложения и убрал Gotify между попытками.
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap();
    let text = text
        .replace(
            "[notify.gotify]\nurl = \"https://gotify.example.com\"\ntoken_file = \"gotify.token\"\n",
            "",
        )
        .replace("blob_dir = \"attachments\"", "blob_dir = \"blobs\"");
    assert!(!text.contains("gotify"), "{text}");
    fs::write(&config, text).unwrap();
    fs::create_dir_all(fx.layout.root.join("etc/canterlot/blobs")).unwrap();
    let report = fx.run(AdoptPhase::Prepare).await;
    assert_eq!(report.record.phase, "fence", "{report}");
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    let blobs = fx.layout.root.join("etc/canterlot/blobs");
    assert!(!compose.contains("gotify.token"), "{compose}");
    assert!(
        compose.contains(&format!("{}:{}", blobs.display(), blobs.display())),
        "{compose}"
    );
    assert!(!compose.contains("etc/canterlot/attachments:"), "{compose}");
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert!(state.notify_token_file.is_none());
    assert!(state.notify_token_receipt.is_none());
    assert!(!fx.layout.notify_token().exists());
    assert_eq!(state.attachments_dir.as_deref(), Some(blobs.as_path()));
}
