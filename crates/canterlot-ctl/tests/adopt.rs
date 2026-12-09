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
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use canterlot_ctl::{
    adopt::{AdoptReport, adopt},
    cli::{AdoptArgs, AdoptPhase},
    error::CtlError,
    install::Host,
    layout::Layout,
    ops::{self, OpKind, OpResult, Traffic},
    release::ReleaseSource,
    runner::{Cmd, FakeRunner, Output, Runner},
    state::InstallState,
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
    /// Строки таблиц по базам: база без строки `installation` не читается как установка.
    rows: BTreeMap<String, BTreeMap<String, u64>>,
    dump_count: usize,
    restore_count: usize,
    events: Vec<String>,
    fail: BTreeSet<&'static str>,
    /// Тождество, которое вернёт перенесённая база (для проверки отказа).
    compose_owner: String,
    /// Владелец нативных файлов: перенос меняет группу только у файлов службы.
    stat_owner: String,
    /// Чужие базы нативного кластера: `postgresql` нельзя выключать, если они есть.
    other_databases: Vec<String>,
    /// Оглавление миграций целевого бинаря; `None` — совместимое с нативной базой.
    migrations_manifest: Option<String>,
    /// Сколько таблиц успело залиться, если `pg_restore` убивают посреди работы.
    restore_stop_after: Option<usize>,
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
            rows: BTreeMap::new(),
            dump_count: 0,
            restore_count: 0,
            events: Vec::new(),
            fail: BTreeSet::new(),
            compose_owner: OWNER.into(),
            stat_owner: "canterlot".into(),
            other_databases: Vec::new(),
            migrations_manifest: None,
            restore_stop_after: None,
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

    /// Перезагрузка хоста: поднимается только включённый юнит хаба.
    fn reboot(&mut self) {
        self.events.push("reboot".into());
        if self.hub_enabled && !self.native_hub {
            self.restart_native_hub();
        }
    }

    /// Нативное время запуска меняется, когда юнит поднимается снова.
    fn restart_native_hub(&mut self) {
        self.native_hub = true;
        self.active_since = format!("{}-again", self.active_since);
        self.events.push("native hub restarted".into());
    }

    fn table_rows_output(&self, db: &str) -> String {
        let mut out = String::new();
        for (name, count) in self.rows_of(db).into_iter().flatten() {
            let _ = writeln!(out, "{name} {count}");
        }
        out
    }

    fn handle(&mut self, cmd: &Cmd) -> Option<Output> {
        match cmd.program.as_str() {
            "df" => ok("Avail\n999999999999\n"),
            "chown" => {
                let out = self.must_exist(cmd);
                if out.as_ref().is_some_and(|o| o.status == 0) {
                    self.record_owner(cmd);
                }
                out
            }
            "chgrp" | "chmod" => self.must_exist(cmd),
            "stat" => self.stat(cmd),
            "find" => {
                let found = self
                    .foreign_file
                    .as_ref()
                    .filter(|file| cmd.args.iter().any(|a| file.starts_with(a)));
                ok(found
                    .map(|f| format!("{}\n", f.display()))
                    .unwrap_or_default())
            }
            "systemctl" => self.systemctl(cmd),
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
        if cmd.program == "chgrp" {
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

    /// `chown -h <uid>:<gid> -- <path>…`; пустая часть оставляет прежнее значение.
    fn record_owner(&mut self, cmd: &Cmd) {
        let Some(start) = cmd.args.iter().position(|a| a == "--") else {
            return;
        };
        let Some(spec) = cmd.args.get(start.saturating_sub(1)) else {
            return;
        };
        let (user, group) = spec.split_once(':').unwrap_or((spec, ""));
        for path in &cmd.args[start + 1..] {
            let entry = self.owners.entry(PathBuf::from(path)).or_insert((0, 0));
            if let Ok(uid) = user.parse() {
                entry.0 = uid;
            }
            if let Ok(gid) = group.parse() {
                entry.1 = gid;
            }
        }
    }

    /// Доступ на чтение для процесса с данным uid и gid по правам файла на диске и
    /// владельцу, записанному `chown`.
    fn readable_by(&self, path: &Path, uid: u32, gid: u32) -> bool {
        use std::os::unix::fs::PermissionsExt as _;
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        let mode = meta.permissions().mode();
        let (owner, group) = self.owners.get(path).copied().unwrap_or((0, 0));
        let bit = if uid == owner {
            0o400
        } else if gid == group {
            0o040
        } else {
            0o004
        };
        mode & bit != 0
    }

    fn stat(&mut self, cmd: &Cmd) -> Option<Output> {
        let format = cmd.args.get(1)?;
        if format == "%U" {
            return ok(format!("{}\n", self.stat_owner));
        }
        ok("socket|660|980|0\n")
    }

    fn systemctl(&mut self, cmd: &Cmd) -> Option<Output> {
        if has(cmd, &["show", "-p", "User"]) {
            return ok("canterlot\n");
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
        if has(cmd, &["stop", "canterlot-hub"]) {
            self.events
                .push(format!("stop native hub maintenance={}", self.maint()));
            self.native_hub = false;
            return ok("");
        }
        if has(cmd, &["start", "canterlot-hub"]) {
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

    fn runuser(&mut self, cmd: &Cmd) -> Option<Output> {
        if has(cmd, &["test"]) {
            let path = cmd.args.last()?;
            if self.fail.contains("unreadable") {
                self.events.push(format!("native unreadable {path}"));
                return failed();
            }
            return if Path::new(path).exists() {
                ok("")
            } else {
                failed()
            };
        }
        self.native_psql(cmd)
    }

    fn native_psql(&mut self, cmd: &Cmd) -> Option<Output> {
        let sql = stdin(cmd);
        if !self.pg_running {
            self.events.push("native psql while stopped".into());
            return failed();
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
                    self.restart_native_hub();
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
                    world.events.push("compose up postgres".into());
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

fn release_dir(root: &Path) -> PathBuf {
    let dir = root.join("dist");
    fs::create_dir_all(&dir).unwrap();
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            format!("canterlot-hub-{VERSION}-x86_64-linux-gnu.tar.gz"),
            tar_gz(&[("canterlot-hub", b"hub")]),
        ),
        (
            format!("canterlot-web-{VERSION}.tar.gz"),
            tar_gz(&[("200.html", b"new"), ("_app/immutable/new.js", b"new js")]),
        ),
        (
            format!("canterlot-csp-{VERSION}.txt"),
            b"default-src 'self'; connect-src 'self' wss://chat.example.com\n".to_vec(),
        ),
    ];
    let mut sums = String::new();
    for (name, body) in &files {
        let _ = writeln!(sums, "{}  {name}", hex(&Sha256::digest(body)));
        fs::write(dir.join(name), body).unwrap();
    }
    fs::write(dir.join("SHA256SUMS"), sums).unwrap();
    fs::write(dir.join("RELEASE"), format!("version={VERSION}\n")).unwrap();
    dir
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
        let world = Arc::new(Mutex::new(World::new(layout.clone())));
        let runner = world_runner(world.clone());
        Self {
            dir,
            layout,
            runner,
            world,
        }
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    fn events(&self) -> Vec<String> {
        self.world().events.clone()
    }

    fn args(&self, phase: AdoptPhase) -> AdoptArgs {
        AdoptArgs {
            phase,
            version: Some(VERSION.parse().unwrap()),
            from_dir: Some(release_dir(self.dir.path())),
            previous_web: Some(previous_web(self.dir.path())),
            grpc_endpoint: None,
        }
    }

    async fn run_err(&self, phase: AdoptPhase) -> CtlError {
        adopt(
            &self.args(phase),
            &self.layout,
            &self.runner,
            &src(),
            &host(),
        )
        .await
        .unwrap_err()
    }

    async fn run(&self, phase: AdoptPhase) -> AdoptReport {
        adopt(
            &self.args(phase),
            &self.layout,
            &self.runner,
            &src(),
            &host(),
        )
        .await
        .unwrap()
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
            let readonly = cmd.args == ["compose", "version"]
                || has(&cmd, &["config", "--quiet"])
                || (has(&cmd, &["run"]) && has(&cmd, &["migrations", "manifest"]));
            assert!(readonly, "prepare must not run the stack: {cmd:?}");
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
    // Речь и Gotify дают монтирования `:ro`: их запись проверяет и подделка.
    let report = fx.run(AdoptPhase::Prepare).await;
    assert_eq!(report.record.phase, "fence", "{report}");
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(compose.contains("canterlot-speech") && compose.contains("gotify.token"));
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
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(err.to_string().contains("admitted"), "{err}");
    // Трафик уже допущен: откат после admit запрещён.
    let err = fx.run_err(AdoptPhase::Abort).await;
    assert!(matches!(err, CtlError::ForwardOnly), "{err}");
    // Повтор доводит выключение нативных юнитов.
    let report = fx.run(AdoptPhase::Admit).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(report.record.result, Some(OpResult::Done));
    assert!(!fx.world().native_hub);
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
    // Кто-то запустил нативный хаб вручную, пока admit стоял на точке фиксации.
    fx.world().restart_native_hub();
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
    // В кластере compose уже есть база `canterlot` и служебная база чужой операции.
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
async fn a_preexisting_compose_database_is_refused_and_left_alone() {
    let fx = Fixture::new();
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
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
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
            Arc::new(|_: &mut World, cmd: &Cmd| {
                cmd.program == "docker"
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
        // Хост перезагрузился: включённый юнит поднял нативный хаб уже после дампа.
        fx.world().restart_native_hub();
        let err = fx.run_err(AdoptPhase::Run).await;
        assert!(
            err.to_string().contains("native_hub_restarted"),
            "{phase}: {err}"
        );
        assert_eq!(fx.world().dump_count, 1, "{phase}: no second dump");
    }
}

#[tokio::test]
async fn a_native_restart_at_the_dump_phase_discards_the_dump_and_dumps_again() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    let mut rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    ops::advance(&fx.layout.ops_dir(), &mut rec, "dump").unwrap();
    fx.world().restart_native_hub();
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit", "{report}");
    assert_eq!(fx.world().dump_count, 2, "the stale dump is taken again");
}

#[tokio::test]
async fn admit_refuses_when_the_native_hub_restarted_after_the_dump() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().restart_native_hub();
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
    // Стек compose в этой операции не поднимался: возврату нечего в нём останавливать.
    assert!(
        !fx.runner.calls().iter().any(|c| c.program == "docker"
            && !has(c, &["config"])
            && !has(c, &["run"])
            && c.args != ["compose", "version"]),
        "{:#?}",
        fx.runner.calls()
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
    let report = fx.run(AdoptPhase::Run).await;
    assert!(
        matches!(
            report.record.result,
            Some(OpResult::FailedBeforeChange { .. })
        ),
        "{report}"
    );
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert_eq!(report.record.phase, "done");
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

#[tokio::test]
async fn status_reports_the_pending_operation() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let report = fx.run(AdoptPhase::Status).await;
    assert_eq!(report.record.kind, OpKind::Adopt);
    assert_eq!(report.record.phase, "fence");
    assert!(report.next.is_empty());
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
    let before = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(before.contains("gotify.token"), "{before}");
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
    assert_eq!(state.attachments_dir.as_deref(), Some(blobs.as_path()));
}
