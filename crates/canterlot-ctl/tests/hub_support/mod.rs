//! Общая подделка хоста хаба для тестов обновления, удаления и `tls add-name`.
#![allow(dead_code)]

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
    cli::{TlsMode, UpdateArgs, Version},
    db::ScratchDb,
    error::CtlError,
    hub_update::{UpdateReport, update_hub},
    install::Host,
    layout::Layout,
    ops::{self, DbIdentity, OpKind, OpRecord, OpResult},
    release::ReleaseSource,
    render,
    runner::{Cmd, FakeRunner, Output, Runner},
    state::{Components, InstallState},
    tls, web,
};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};

pub const OLD: &str = "1.2.3";
pub const NEW: &str = "1.3.0";
pub const GIB: u64 = 1 << 30;
pub const LIVE_OID: u32 = 16384;
pub const SYSID: &str = "7300000000000000001";
pub const INSTALLATION: &str = "00000000-0000-7000-8000-000000000001";
pub const GENERATION: &str = "00000000-0000-7000-8000-000000000002";
pub const OWNER: &str = "00000000-0000-7000-8000-000000000004";
pub const MANAGED_OPERATION: &str = "01900000-0000-7000-8000-0000000000f1";
pub const MANAGED_COORDINATOR: &str = "01900000-0000-7000-8000-0000000000f2";
pub const MANAGED_COORDINATOR_GENERATION: &str = "01900000-0000-7000-8000-0000000000f3";
pub const MANAGED_CARRIER: &str = "00000000-0000-7000-8000-0000000000ab";
pub const MANAGED_BUILD: &str = "0123456789ab1111111111111111111111111111";
pub const MANAGED_SCOPE: &str = "f3ee8e525826901376c679a61f03f8ecde36aa8a94faa127858b3baccf94d0a9";
pub const MANAGED_RUNNER: &str = "00000000-0000-7000-8000-0000000000ac";
pub const MANAGED_ATTEMPT: &str = "01900000-0000-7000-8000-0000000000a1";
pub const TERMINAL_ATTEMPT: &str = "01900000-0000-7000-8000-0000000000b1";
pub const QUEUE_TABLES: &[&str] = &[
    "commands",
    "idempotency_keys",
    "inputs",
    "job_wait_reservations",
    "jobs",
    "maintenance_fence_attempts",
    "maintenance_fence_members",
    "maintenance_fence_withdrawals",
    "maintenance_fences",
    "scheduled_jobs",
];

pub type RowData = BTreeMap<String, String>;
pub type TableData = BTreeMap<String, RowData>;
pub type DbData = BTreeMap<String, TableData>;
pub type AllData = BTreeMap<String, DbData>;

pub fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

pub fn host() -> Host {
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

pub fn manifest(rows: &[(i64, &str)]) -> String {
    let list: Vec<String> = rows
        .iter()
        .map(|(v, c)| format!("{{\"version\":{v},\"description\":\"m{v}\",\"checksum\":\"{c}\"}}"))
        .collect();
    format!("{{\"migrations\":[{}]}}", list.join(","))
}

pub fn stdin(cmd: &Cmd) -> String {
    String::from_utf8_lossy(cmd.stdin.as_deref().unwrap_or_default()).into_owned()
}

pub fn has(cmd: &Cmd, needle: &[&str]) -> bool {
    cmd.args
        .windows(needle.len())
        .any(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
}

fn arg_after(cmd: &Cmd, flag: &str) -> Option<String> {
    cmd.args
        .iter()
        .position(|a| a == flag)
        .and_then(|i| cmd.args.get(i + 1).cloned())
}

pub fn pos(events: &[String], prefix: &str) -> usize {
    events
        .iter()
        .position(|e| e.starts_with(prefix))
        .unwrap_or_else(|| panic!("missing event {prefix:?} in {events:#?}"))
}

fn quoted(sql: &str) -> Vec<String> {
    sql.split('"')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, s)| s.to_owned())
        .collect()
}

/// Ни одна команда не удаляет живую базу; любое удаление — только служебной базы отката.
pub fn assert_no_live_drop(calls: &[Cmd]) {
    for call in calls {
        let sql = stdin(call).to_lowercase();
        for statement in sql.split(';') {
            let statement = statement.trim();
            if !statement.contains("drop database") {
                continue;
            }
            assert!(
                !statement.contains("drop database canterlot")
                    || statement.contains("drop database canterlot_"),
                "unquoted drop: {statement}"
            );
            let names = quoted(statement);
            assert_eq!(names.len(), 1, "{statement}");
            assert_ne!(names[0], "canterlot", "{statement}");
            ScratchDb::parse(&names[0]).unwrap_or_else(|_| panic!("drop of {statement}"));
        }
    }
}

fn identity_line(oid: u32) -> String {
    format!("{SYSID}|{oid}|{INSTALLATION}|{GENERATION}|{OWNER}\n")
}

pub fn identity(oid: u32) -> DbIdentity {
    DbIdentity {
        system_identifier: SYSID.into(),
        database_oid: oid,
        installation_id: INSTALLATION.parse().unwrap(),
        restore_generation: GENERATION.parse().unwrap(),
        owner_id: OWNER.parse().unwrap(),
    }
}

type WorldHook = Box<dyn FnOnce(&mut World) + Send>;

/// Состояние подделанного хоста.
pub struct World {
    pub dbs: BTreeMap<String, u32>,
    pub dbs_created: BTreeMap<String, u32>,
    pub migrations: BTreeMap<String, Vec<String>>,
    pub dumped: Vec<String>,
    pub hub: Option<String>,
    pub swapped: bool,
    pub events: Vec<String>,
    pub fail: BTreeSet<&'static str>,
    pub free: u64,
    pub db_size: u64,
    pub manifest: String,
    pub live_sessions: u64,
    /// Ответ команды от имени воркера: по умолчанию успешный, тест подменяет им отказ.
    pub worker_output: Option<Output>,
    pub next_oid: u32,
    pub data: AllData,
    pub dumped_data: Option<DbData>,
    pub maintenance_tables: bool,
    pub active_sessions: u64,
    pub allow_connections: BTreeMap<String, bool>,
    pub stop_hub_hook: Option<WorldHook>,
    pub lock_hook: Option<WorldHook>,
}

impl Default for World {
    fn default() -> Self {
        Self {
            dbs: BTreeMap::from([("canterlot".into(), LIVE_OID), ("postgres".into(), 5)]),
            dbs_created: BTreeMap::new(),
            migrations: BTreeMap::from([(
                "canterlot".into(),
                vec!["1 aa 1".into(), "2 bb 1".into()],
            )]),
            dumped: Vec::new(),
            hub: Some(OLD.into()),
            swapped: false,
            events: Vec::new(),
            fail: BTreeSet::new(),
            free: 100 * GIB,
            db_size: GIB,
            manifest: manifest(&[(1, "aa"), (2, "bb"), (3, "cc")]),
            live_sessions: 0,
            worker_output: None,
            next_oid: 30000,
            data: BTreeMap::new(),
            dumped_data: None,
            maintenance_tables: false,
            active_sessions: 0,
            allow_connections: BTreeMap::new(),
            stop_hub_hook: None,
            lock_hook: None,
        }
    }
}

fn row_digest(row: &RowData) -> String {
    let mut text = String::new();
    for (key, value) in row {
        text.push_str(key);
        text.push('=');
        text.push_str(value);
        text.push('\u{1f}');
    }
    hex(&Sha256::digest(text.as_bytes()))
}

fn boundary_output(data: &DbData) -> String {
    let mut out = String::new();
    for table in QUEUE_TABLES {
        let rows = data.get(*table).cloned().unwrap_or_default();
        let mut pairs: Vec<(String, String)> = rows
            .iter()
            .map(|(key, row)| (key.clone(), row_digest(row)))
            .collect();
        pairs.sort();
        let joined = pairs
            .iter()
            .map(|(key, hash)| format!("{key}:{hash}"))
            .collect::<Vec<_>>()
            .join(",");
        let digest = hex(&Sha256::digest(joined.as_bytes()));
        let _ = writeln!(out, "{table}|{}|{digest}", pairs.len());
    }
    out
}

fn rows_output(data: &DbData) -> String {
    let mut out = String::new();
    for table in QUEUE_TABLES {
        let rows = data.get(*table).cloned().unwrap_or_default();
        let mut lines: Vec<(String, String)> = rows
            .iter()
            .map(|(key, row)| (key.clone(), row_digest(row)))
            .collect();
        lines.sort();
        for (key, hash) in lines {
            let _ = writeln!(out, "{table}|{key}|{hash}");
        }
    }
    out
}

fn maintenance_output(data: &DbData, sql: &str) -> String {
    let mut out = String::new();
    let fences = data.get("maintenance_fences").cloned().unwrap_or_default();
    let members = data
        .get("maintenance_fence_members")
        .cloned()
        .unwrap_or_default();
    let get = |row: &RowData, key: &str| row.get(key).cloned().unwrap_or_default();
    let excludes_reconciled = sql.contains("state <> 'reconciled'");
    for (_, fence) in fences {
        let state = get(&fence, "state");
        let handoff = get(&fence, "handoff");
        if excludes_reconciled {
            if state != "held" && !(handoff == "unknown" && state != "reconciled") {
                continue;
            }
        } else if state != "held" && handoff != "unknown" {
            continue;
        }
        let installation = get(&fence, "installation_id");
        let round = get(&fence, "round");
        let _ = writeln!(
            out,
            "fence|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            installation,
            round,
            get(&fence, "operation_id"),
            get(&fence, "coordinator_id"),
            get(&fence, "coordinator_generation"),
            get(&fence, "carrier_id"),
            get(&fence, "restore_generation"),
            state,
            handoff,
            get(&fence, "scope_digest")
        );
        for member in members.values() {
            if get(member, "installation_id") == installation && get(member, "round") == round {
                let _ = writeln!(
                    out,
                    "member|{}|{}|{}|{}|{}",
                    installation,
                    round,
                    get(member, "machine_id"),
                    get(member, "role"),
                    get(member, "admission_generation")
                );
            }
        }
    }
    out
}

impl World {
    pub fn put_row(&mut self, db: &str, table: &str, key: &str, columns: &[(&str, &str)]) {
        let row: RowData = columns
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        self.data
            .entry(db.to_owned())
            .or_default()
            .entry(table.to_owned())
            .or_default()
            .insert(key.to_owned(), row);
    }

    pub fn update_row(&mut self, db: &str, table: &str, key: &str, columns: &[(&str, &str)]) {
        let row = self
            .data
            .entry(db.to_owned())
            .or_default()
            .entry(table.to_owned())
            .or_default()
            .entry(key.to_owned())
            .or_default();
        for (name, value) in columns {
            row.insert((*name).to_owned(), (*value).to_owned());
        }
    }

    pub fn remove_row(&mut self, db: &str, table: &str, key: &str) {
        if let Some(rows) = self
            .data
            .get_mut(db)
            .and_then(|tables| tables.get_mut(table))
        {
            rows.remove(key);
        }
    }

    pub fn row(&self, db: &str, table: &str, key: &str) -> Option<&RowData> {
        self.data.get(db)?.get(table)?.get(key)
    }

    pub fn row_count(&self, db: &str, table: &str) -> usize {
        self.data
            .get(db)
            .and_then(|tables| tables.get(table))
            .map(|rows| rows.len())
            .unwrap_or(0)
    }
}

/// Отпечаток области по тем же правилам, что и в хабе (`maintenance::scope_digest`).
pub fn scope_digest_hex(members: &serde_json::Value) -> String {
    let mut sorted: Vec<(uuid::Uuid, String, i64)> = members
        .as_array()
        .expect("members array")
        .iter()
        .map(|member| {
            (
                member["machine_id"].as_str().unwrap().parse().unwrap(),
                member["role"].as_str().unwrap().to_owned(),
                member["admission_generation"].as_i64().unwrap(),
            )
        })
        .collect();
    sorted.sort_by_key(|(machine_id, role, _)| (*machine_id, role.clone()));
    let mut hasher = Sha256::new();
    hasher.update(b"canterlot-maintenance-scope-v1\n");
    for (machine_id, role, generation) in sorted {
        hasher.update(role.as_bytes());
        hasher.update([0]);
        hasher.update(machine_id.as_bytes());
        hasher.update(generation.to_be_bytes());
        hasher.update([0]);
    }
    hex(&hasher.finalize())
}

pub fn managed_binding_with_members(
    operation: &str,
    round: i64,
    version: &str,
    build: &str,
    members: serde_json::Value,
) -> serde_json::Value {
    let scope = scope_digest_hex(&members);
    serde_json::json!({
        "installation_id": INSTALLATION,
        "operation_id": operation,
        "round": round,
        "coordinator_id": MANAGED_COORDINATOR,
        "coordinator_generation": MANAGED_COORDINATOR_GENERATION,
        "carrier_id": MANAGED_CARRIER,
        "restore_generation": GENERATION,
        "members": members,
        "scope_digest": scope,
        "target": {"version": version, "build_identity": build}
    })
}

/// Привязка фиктивного внешнего обслуживания для управляемого обновления.
pub fn managed_binding(
    operation: &str,
    round: i64,
    version: &str,
    build: &str,
) -> serde_json::Value {
    managed_binding_with_members(
        operation,
        round,
        version,
        build,
        serde_json::json!([
            {"machine_id": MANAGED_CARRIER, "role": "carrier", "admission_generation": 1}
        ]),
    )
}

pub fn valid_external_document(binding: &serde_json::Value) -> serde_json::Value {
    let installation = binding["installation_id"].as_str().unwrap();
    serde_json::json!({
        "format": 1,
        "installation_id": installation,
        "current": {
            "phase": "handoff_intent",
            "binding": binding,
            "attempt_id": MANAGED_ATTEMPT,
            "attempt_issued_unix": 1760000000,
            "receipt": {
                "attempt_id": MANAGED_ATTEMPT,
                "snapshot_record_sha256": "cd".repeat(32),
                "identity": {
                    "volid": "backup_storage:backup/ct/101/2026-12-31T05:00:00Z",
                    "notes": format!("pre-0123456789ab-{MANAGED_ATTEMPT}"),
                    "started_unix": 1760000000,
                    "verified_unix": 1760000001
                }
            }
        },
        "last_aborted": null
    })
}

pub fn write_external_document(layout: &Layout, document: &serde_json::Value) {
    let path = layout
        .hub_data()
        .join("maintenance-external-operation.json");
    fs::write(path, serde_json::to_vec(document).unwrap()).unwrap();
}

pub fn write_external_record(layout: &Layout, binding: &serde_json::Value) {
    write_external_document(layout, &valid_external_document(binding));
}

pub fn terminal_receipt(binding: &serde_json::Value) -> serde_json::Value {
    let build = binding["target"]["build_identity"].as_str().unwrap();
    serde_json::json!({
        "attempt_id": TERMINAL_ATTEMPT,
        "snapshot_record_sha256": "ef".repeat(32),
        "identity": {
            "volid": "backup_storage:backup/ct/101/2026-12-30T05:00:00Z",
            "notes": format!("pre-{}-{TERMINAL_ATTEMPT}", &build[..12]),
            "started_unix": 1_750_000_000i64,
            "verified_unix": 1_750_000_001i64
        }
    })
}

pub fn rollback_evidence(binding: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "record_id": "01900000-0000-7000-8000-0000000000c1",
        "record_target": binding["target"]["version"],
        "record_previous": OLD,
        "record_result": "RolledBack",
        "record_phase": "done",
        "database_oid": LIVE_OID
    })
}

pub fn reconciled_record(binding: &serde_json::Value, outcome: &str) -> serde_json::Value {
    let mut record = serde_json::json!({
        "outcome": outcome,
        "binding": binding,
        "attempt_id": TERMINAL_ATTEMPT,
        "issued_unix": 1_750_000_000i64,
        "receipt": terminal_receipt(binding)
    });
    if outcome == "rolled_back" {
        record["rollback"] = rollback_evidence(binding);
    }
    record
}

pub fn install_reconciled_row(
    world: &mut World,
    binding: &serde_json::Value,
    outcome: &str,
    handoff: &str,
) {
    world.maintenance_tables = true;
    let installation = binding["installation_id"].as_str().unwrap();
    let round = binding["round"].as_i64().unwrap().to_string();
    let operation = binding["operation_id"].as_str().unwrap();
    let coordinator = binding["coordinator_id"].as_str().unwrap();
    let coordinator_generation = binding["coordinator_generation"].as_str().unwrap();
    let carrier = binding["carrier_id"].as_str().unwrap();
    let restore = binding["restore_generation"].as_str().unwrap();
    let scope = binding["scope_digest"].as_str().unwrap();
    let key = format!("{installation}:{round}");
    world.put_row(
        "canterlot",
        "maintenance_fences",
        &key,
        &[
            ("installation_id", installation),
            ("round", &round),
            ("operation_id", operation),
            ("coordinator_id", coordinator),
            ("coordinator_generation", coordinator_generation),
            ("carrier_id", carrier),
            ("restore_generation", restore),
            ("state", "reconciled"),
            ("handoff", handoff),
            ("scope_digest", scope),
            ("terminal_outcome", outcome),
            ("reconciled_at", "2026-12-30T05:00:00Z"),
            ("reason", "update"),
        ],
    );
    if let Some(members) = binding["members"].as_array() {
        for member in members {
            let machine = member["machine_id"].as_str().unwrap();
            let role = member["role"].as_str().unwrap();
            let generation = member["admission_generation"].as_i64().unwrap().to_string();
            let member_key = format!("{installation}:{round}:{machine}:{role}");
            world.put_row(
                "canterlot",
                "maintenance_fence_members",
                &member_key,
                &[
                    ("installation_id", installation),
                    ("round", &round),
                    ("machine_id", machine),
                    ("role", role),
                    ("admission_generation", &generation),
                ],
            );
        }
    }
}

/// Кладёт в фиктивную БД строку удерживаемого запрета и его состав.
pub fn install_hold_row(world: &mut World, binding: &serde_json::Value) {
    world.maintenance_tables = true;
    let installation = binding["installation_id"].as_str().unwrap();
    let round = binding["round"].as_i64().unwrap().to_string();
    let operation = binding["operation_id"].as_str().unwrap();
    let coordinator = binding["coordinator_id"].as_str().unwrap();
    let coordinator_generation = binding["coordinator_generation"].as_str().unwrap();
    let carrier = binding["carrier_id"].as_str().unwrap();
    let restore = binding["restore_generation"].as_str().unwrap();
    let scope = binding["scope_digest"].as_str().unwrap();
    let key = format!("{installation}:{round}");
    world.put_row(
        "canterlot",
        "maintenance_fences",
        &key,
        &[
            ("installation_id", installation),
            ("round", &round),
            ("operation_id", operation),
            ("coordinator_id", coordinator),
            ("coordinator_generation", coordinator_generation),
            ("carrier_id", carrier),
            ("restore_generation", restore),
            ("state", "held"),
            ("handoff", "unknown"),
            ("scope_digest", scope),
            ("reason", "update"),
        ],
    );
    if let Some(members) = binding["members"].as_array() {
        for member in members {
            let machine = member["machine_id"].as_str().unwrap();
            let role = member["role"].as_str().unwrap();
            let generation = member["admission_generation"].as_i64().unwrap().to_string();
            let member_key = format!("{installation}:{round}:{machine}:{role}");
            world.put_row(
                "canterlot",
                "maintenance_fence_members",
                &member_key,
                &[
                    ("installation_id", installation),
                    ("round", &round),
                    ("machine_id", machine),
                    ("role", role),
                    ("admission_generation", &generation),
                ],
            );
        }
    }
}

fn ok(text: impl Into<String>) -> Option<Output> {
    Some(Output::ok(text.into()))
}

fn failed() -> Option<Output> {
    Some(Output::failed(1, "simulated failure"))
}

fn probe_json(ready: bool, version: &str) -> String {
    format!("{{\"ready\":{ready},\"version\":\"{version}\",\"status\":{{}}}}\n")
}

impl World {
    fn maint(layout: &Layout) -> bool {
        web::maintenance_flag(layout).exists()
    }

    fn compose_version(layout: &Layout) -> String {
        let text = fs::read_to_string(layout.compose_dir().join("compose.yaml")).unwrap();
        let start = text.find("/opt/canterlot/hub/releases/").unwrap() + 28;
        text[start..].split(':').next().unwrap().to_owned()
    }

    fn handle(&mut self, cmd: &Cmd, layout: &Layout) -> Option<Output> {
        match cmd.program.as_str() {
            "df" => ok(format!("Avail\n{}\n", self.free)),
            "chown" => ok(""),
            "id" => ok("1000\n"),
            _ if cmd.as_user.is_some() => {
                self.worker_output.clone().or_else(|| ok("worker done\n"))
            }
            "sh" => self.redirect(cmd),
            "docker" if cmd.args.first().map(String::as_str) == Some("run") => {
                if has(cmd, &["migrations", "manifest", "--json"]) {
                    ok(self.manifest.clone())
                } else {
                    failed()
                }
            }
            "docker" => self.compose(cmd, layout),
            _ => None,
        }
    }

    fn redirect(&mut self, cmd: &Cmd) -> Option<Output> {
        let file = PathBuf::from(&cmd.args[3]);
        let inner = &cmd.args[4..];
        let joined = inner.join(" ");
        if joined.contains("pg_dump") {
            if self.fail.contains("dump") {
                fs::write(&file, "PGDMP partial").unwrap();
                self.events.push("pg_dump failed".into());
                return failed();
            }
            fs::write(&file, "PGDMP fake").unwrap();
            self.dumped = self.migrations["canterlot"].clone();
            self.dumped_data = Some(self.data.get("canterlot").cloned().unwrap_or_default());
            self.events.push("pg_dump ok".into());
            return ok("");
        }
        assert!(file.is_file(), "pg_restore reads a missing file {file:?}");
        if joined.contains("--list") {
            return ok("; TABLE public _sqlx_migrations postgres\n");
        }
        if joined.contains("/dev/null") {
            return ok("");
        }
        if joined.contains("--exit-on-error") {
            let db = inner
                .iter()
                .position(|a| a == "-d")
                .map(|i| inner[i + 1].clone())
                .unwrap();
            assert_ne!(db, "canterlot", "restore into the live database");
            if self.fail.contains("restore") {
                self.events.push(format!("pg_restore failed {db}"));
                return failed();
            }
            assert!(self.dbs.contains_key(&db), "restore into missing {db}");
            self.migrations.insert(db.clone(), self.dumped.clone());
            self.data
                .insert(db.clone(), self.dumped_data.clone().unwrap_or_default());
            self.events.push(format!("pg_restore into {db}"));
            return ok("");
        }
        failed()
    }

    fn compose(&mut self, cmd: &Cmd, layout: &Layout) -> Option<Output> {
        let fenced = cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"));
        if has(cmd, &["config"]) {
            return ok("");
        }
        if has(cmd, &["exec", "-T", "postgres", "psql"]) {
            let db = arg_after(cmd, "-d").unwrap();
            return self.sql(&db, &stdin(cmd));
        }
        if has(cmd, &["stop", "hub"]) {
            if let Some(hook) = self.stop_hub_hook.take() {
                hook(self);
            }
            let traffic = ops::unfinished(&layout.ops_dir())
                .unwrap()
                .map(|r| format!("{:?}", r.traffic))
                .unwrap_or_default();
            self.events.push(format!(
                "stop hub maintenance={} traffic={traffic}",
                Self::maint(layout)
            ));
            self.hub = None;
            return ok("");
        }
        if has(cmd, &["exec", "-T", "hub"]) && has(cmd, &["probe"]) {
            return match self.hub.clone() {
                None => Some(Output::failed(2, "")),
                Some(version) if version != OLD && self.fail.contains("candidate") => {
                    self.events.push(format!("probe not ready {version}"));
                    Some(Output {
                        status: 1,
                        stdout: probe_json(false, &version).into_bytes(),
                        stderr: Vec::new(),
                    })
                }
                Some(version) => {
                    self.events.push(format!("probe ok {version}"));
                    ok(probe_json(true, &version))
                }
            };
        }
        if has(cmd, &["exec", "-T", "caddy"]) {
            self.events
                .push(format!("caddy reload maintenance={}", Self::maint(layout)));
            return ok("");
        }
        if has(cmd, &["down"]) {
            self.events.push("compose down".into());
            self.hub = None;
            return ok("");
        }
        if has(cmd, &["up"]) && cmd.args.last().map(String::as_str) == Some("hub") {
            let version = Self::compose_version(layout);
            self.events.push(format!(
                "up hub {version} {} maintenance={}",
                if fenced { "fenced" } else { "public" },
                Self::maint(layout)
            ));
            if version == NEW {
                let rows = self.migrations.get_mut("canterlot").unwrap();
                if !rows.iter().any(|r| r.starts_with("3 ")) {
                    rows.push("3 cc 1".into());
                }
            }
            self.hub = Some(version);
            return ok("");
        }
        None
    }

    fn sql(&mut self, db: &str, sql: &str) -> Option<Output> {
        let lower = sql.to_lowercase();
        let allowed = self.allow_connections.get(db).copied().unwrap_or(true);
        if db != "postgres" && !allowed && !lower.contains("-- canterlot lock boundary") {
            return failed();
        }
        if lower.contains("-- canterlot maintenance exists") {
            if self.fail.contains("maintenance") {
                return failed();
            }
            return ok(if self.maintenance_tables {
                "t\n"
            } else {
                "f\n"
            });
        }
        if lower.contains("-- canterlot maintenance hold") {
            if !self.maintenance_tables || self.fail.contains("maintenance") {
                return failed();
            }
            let data = self.data.get(db).cloned().unwrap_or_default();
            return ok(maintenance_output(&data, &lower));
        }
        if lower.contains("-- canterlot database access") {
            let mut out = String::new();
            for (name, oid) in &self.dbs {
                if sql.contains(&format!("'{name}'")) {
                    let allow = self.allow_connections.get(name).copied().unwrap_or(true);
                    let _ = writeln!(out, "{name}|{oid}|{}", if allow { "t" } else { "f" });
                }
            }
            return ok(out);
        }
        if lower.contains("-- canterlot active sessions") {
            return ok(format!("{}\n", self.active_sessions));
        }
        if lower.contains("-- canterlot allow connections") {
            let names = quoted(sql);
            let Some(name) = names.first() else {
                return failed();
            };
            let allow = lower.contains("allow_connections true");
            if allow && self.fail.contains("allow") {
                return failed();
            }
            self.allow_connections.insert(name.clone(), allow);
            self.events
                .push(format!("allow connections {name} {allow}"));
            return ok("");
        }
        if lower.contains("-- canterlot lock boundary") {
            if let Some(hook) = self.lock_hook.take() {
                hook(self);
            }
            let expected_oid = sql
                .lines()
                .find(|line| line.contains("-- canterlot lock boundary"))
                .and_then(|line| line.split_whitespace().last())
                .and_then(|value| value.parse::<u32>().ok());
            if expected_oid.is_some_and(|oid| self.dbs.get(db) != Some(&oid)) {
                return failed();
            }
            let per_db_fail = if db == "canterlot" {
                self.fail.contains("lock_live")
            } else {
                self.fail.contains("lock_restore")
            };
            if self.active_sessions > 0 || self.fail.contains("lock") || per_db_fail {
                return failed();
            }
            let direct_alter = sql.lines().any(|line| {
                line.trim_start()
                    .to_ascii_lowercase()
                    .starts_with("alter database")
            });
            if direct_alter {
                self.events.push(format!("lock direct alter rejected {db}"));
                return failed();
            }
            let has_admin = sql.lines().any(|line| line.trim_start().starts_with("\\!"));
            if !has_admin {
                self.events.push(format!("lock admin missing {db}"));
                return failed();
            }
            if self.fail.contains("admin") {
                self.events.push(format!("lock admin failed {db}"));
                return failed();
            }
            if self.fail.contains("admin_still_open") {
                self.events.push(format!("lock admin still open {db}"));
                return failed();
            }
            let Some(data) = self.data.get(db).cloned() else {
                return failed();
            };
            let out = boundary_output(&data);
            self.allow_connections.insert(db.to_owned(), false);
            self.events.push(format!("lock boundary {db}"));
            return ok(out);
        }
        if lower.contains("-- canterlot queue boundary") {
            let Some(data) = self.data.get(db).cloned() else {
                return failed();
            };
            return ok(boundary_output(&data));
        }
        if lower.contains("-- canterlot queue rows") {
            let Some(data) = self.data.get(db).cloned() else {
                return failed();
            };
            return ok(rows_output(&data));
        }
        if lower.contains("pg_database_size") {
            return ok(format!("{}\n", self.db_size));
        }
        if lower.contains("_sqlx_migrations") {
            return match self.migrations.get(db) {
                Some(rows) => ok(rows.join("\n")),
                None => failed(),
            };
        }
        if lower.contains("pg_tables") {
            return ok("42\n");
        }
        if lower.contains("pg_control_system") {
            return match self.dbs.get(db) {
                Some(oid) => ok(identity_line(*oid)),
                None => failed(),
            };
        }
        if lower.contains("from executions") {
            return ok(format!("{}\n", self.live_sessions));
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
        if lower.starts_with("create database") {
            let name = quoted(sql).remove(0);
            if self.dbs.contains_key(&name) {
                return failed();
            }
            self.next_oid += 1;
            self.dbs.insert(name.clone(), self.next_oid);
            self.dbs_created.insert(name.clone(), self.next_oid);
            self.data.entry(name.clone()).or_default();
            self.allow_connections.insert(name.clone(), true);
            self.events.push(format!("create database {name}"));
            return ok("");
        }
        if lower.starts_with("drop database") {
            let name = quoted(sql).remove(0);
            if self.fail.contains("drop") {
                self.events.push(format!("drop failed {name}"));
                return failed();
            }
            self.dbs.remove(&name);
            self.migrations.remove(&name);
            self.data.remove(&name);
            self.allow_connections.remove(&name);
            self.events.push(format!("drop database {name}"));
            return ok("");
        }
        if lower.starts_with("begin;") {
            let names = quoted(sql);
            let [from1, to1, from2, to2] = names.as_slice() else {
                return failed();
            };
            if let Some(line) = sql
                .lines()
                .find(|line| line.contains("-- canterlot swap guard"))
            {
                let numbers: Vec<u32> = line
                    .split_whitespace()
                    .filter_map(|word| word.parse::<u32>().ok())
                    .collect();
                let [orig, restore_oid] = numbers.as_slice() else {
                    return failed();
                };
                if self.dbs.get(from1) != Some(orig)
                    || self.dbs.get(from2) != Some(restore_oid)
                    || self.dbs.contains_key(to1)
                {
                    return failed();
                }
            }
            let mut dbs = self.dbs.clone();
            let mut data = self.data.clone();
            let mut allowed = self.allow_connections.clone();
            for (from, to) in [(from1, to1), (from2, to2)] {
                let Some(oid) = dbs.remove(from) else {
                    return failed();
                };
                if dbs.contains_key(to) {
                    return failed();
                }
                dbs.insert(to.clone(), oid);
                if let Some(rows) = self.migrations.remove(from) {
                    self.migrations.insert(to.clone(), rows);
                }
                let moved_data = data.remove(from).unwrap_or_default();
                data.insert(to.clone(), moved_data);
                let moved_allow = allowed.remove(from).unwrap_or(true);
                allowed.insert(to.clone(), moved_allow);
            }
            self.dbs = dbs;
            self.data = data;
            self.allow_connections = allowed;
            self.swapped = true;
            self.events
                .push(format!("swap {from1}->{to1} {from2}->{to2}"));
            return ok("");
        }
        ok("")
    }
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
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn install_state(root: &Path) -> InstallState {
    InstallState {
        format: 1,
        components: Components {
            postgres: true,
            hub: true,
            web: true,
            caddy: true,
            worker: false,
            host_agent: false,
        },
        tls: Some(TlsMode::SelfSigned),
        origin: Some("https://192.0.2.10".into()),
        grpc_endpoint: Some("192.0.2.10:7443".into()),
        grpc_publish_ip: None,
        http_publish_ip: None,
        front_ip: None,
        owner_login: Some("owner".into()),
        hub_names: vec!["192.0.2.10".into()],
        worker_user: None,
        worker_home: None,
        speech_socket: None,
        speech_gid: None,
        attachments_dir: None,
        geoip_dir: None,
        notify_token_file: None,
        notify_token_receipt: None,
        model_benchmarks_key_receipt: None,
        model_benchmarks_key_file: None,
        model_benchmarks_key_dir_created: false,
        cloud_key_file: None,
        cloud_key_receipt: None,
        cloud_key_dir_created: false,
        db_role_credential: None,
        manifest_dir: None,
        hub_uid: 980,
        hub_gid: 980,
        created_paths: vec![
            root.join("etc/canterlot"),
            root.join("var/lib/canterlot/postgres"),
            root.join("var/lib/canterlot/hub"),
            root.join("var/lib/canterlot/caddy"),
            root.join("var/lib/canterlot/backups"),
            root.join("opt/canterlot"),
        ],
        adopted_paths: Vec::new(),
    }
}

type CrashPred = Arc<dyn Fn(&World, &Cmd) -> bool + Send + Sync>;

/// Если команда подходит под условие, «процесс» умирает до её запуска (как SIGKILL).
struct Crash {
    inner: FakeRunner,
    world: Arc<Mutex<World>>,
    pred: CrashPred,
}

#[async_trait]
impl Runner for Crash {
    async fn run(&self, cmd: Cmd) -> Result<Output, CtlError> {
        let crash = (self.pred)(&self.world.lock().unwrap(), &cmd);
        if crash {
            panic!("simulated crash before {cmd:?}");
        }
        self.inner.run(cmd).await
    }
}

pub struct Fixture {
    pub dir: tempfile::TempDir,
    pub layout: Layout,
    pub runner: FakeRunner,
    pub world: Arc<Mutex<World>>,
}

impl Fixture {
    pub fn new() -> Self {
        Self::with_old(OLD)
    }

    /// Хост, на котором уже стоит заданная версия хаба: границы версий проверяются
    /// на настоящей прежней версии, а не на имени из умолчания.
    pub fn with_old(version: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let layout = Layout::new(root.clone(), None);
        let state = install_state(&root);
        let old = v(version);

        let bin = layout.hub_release(&old).join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("canterlot-hub"), "hub old").unwrap();
        symlink(format!("releases/{version}"), layout.hub_current()).unwrap();
        let web_old = layout.web_release(&old);
        fs::create_dir_all(web_old.join("_app/immutable")).unwrap();
        fs::write(web_old.join("200.html"), "old").unwrap();
        fs::write(web_old.join("_app/immutable/old.js"), "old js").unwrap();
        fs::write(web_old.join("_app/immutable/old.js.br"), "old br").unwrap();
        symlink(
            format!("releases/{version}"),
            layout.web_parent().join("build"),
        )
        .unwrap();

        fs::create_dir_all(layout.caddy_dir()).unwrap();
        fs::write(
            layout.compose_dir().join("compose.yaml"),
            render::render_compose(&state, &old),
        )
        .unwrap();
        fs::write(
            layout.compose_dir().join("compose.fenced.yaml"),
            render::render_compose_fenced(),
        )
        .unwrap();
        fs::write(layout.caddy_dir().join("Caddyfile"), "old caddyfile").unwrap();
        fs::create_dir_all(layout.manifest_dir()).unwrap();
        fs::write(
            layout.manifest_dir().join("installation.toml"),
            format!(
                "installation_id = \"{INSTALLATION}\"\nrestore_generation = \"{GENERATION}\"\nrestore_in_progress = false\n"
            ),
        )
        .unwrap();
        for dir in [
            layout.backups(),
            layout.ops_dir(),
            layout.pg_data(),
            layout.hub_data().join("attachments"),
            layout.caddy_data(),
            layout.hub_etc().join("tls"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        // Рабочая ссылка на утилиту: команда воркеру уходит именно через неё.
        let ctl = layout.ctl_release(&old);
        fs::create_dir_all(&ctl).unwrap();
        fs::write(ctl.join("canterlot"), "ctl").unwrap();
        fs::create_dir_all(layout.ctl_link().parent().unwrap()).unwrap();
        symlink(ctl.join("canterlot"), layout.ctl_link()).unwrap();
        let ca = tls::new_ca().unwrap();
        tls::save_ca(&layout, &ca).unwrap();
        let (cert, key) = tls::issue_hub_cert(&ca, &tls::hub_names(&state.hub_names)).unwrap();
        fs::write(layout.hub_etc().join("tls/hub.crt"), cert).unwrap();
        fs::write(layout.hub_etc().join("tls/hub.key"), key).unwrap();
        fs::write(
            layout.hub_etc().join("hub.toml"),
            render::render_hub_toml(&state, &old),
        )
        .unwrap();
        state.save(&layout).unwrap();

        let mut rec = OpRecord::new(OpKind::Install, Some(old));
        rec.db_identity = Some(identity(LIVE_OID));
        let mut rec = ops::begin(&layout.ops_dir(), rec).unwrap();
        ops::finish(&layout.ops_dir(), &mut rec, OpResult::Done).unwrap();

        let runner = FakeRunner::new();
        let world = Arc::new(Mutex::new(World::default()));
        world.lock().unwrap().hub = Some(version.to_owned());
        {
            let world = world.clone();
            let layout = layout.clone();
            runner.respond(move |cmd| world.lock().unwrap().handle(cmd, &layout));
        }
        Self {
            dir,
            layout,
            runner,
            world,
        }
    }

    pub fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    pub fn events(&self) -> Vec<String> {
        self.world().events.clone()
    }

    pub fn count(&self, prefix: &str) -> usize {
        self.events()
            .iter()
            .filter(|e| e.starts_with(prefix))
            .count()
    }

    pub fn src(&self) -> ReleaseSource {
        // Обновления в тестах берутся из --from-dir; сеть не нужна.
        ReleaseSource {
            api_base: "http://127.0.0.1:9/".parse().unwrap(),
            download_base: "http://127.0.0.1:9/".parse().unwrap(),
            repo: "Fenicu/canterlot".into(),
        }
    }

    /// Каталог выпуска в форме `--from-dir`.
    pub fn release(&self, version: &str) -> PathBuf {
        let dir = self.dir.path().join(format!("release-{version}"));
        if dir.exists() {
            return dir;
        }
        fs::create_dir_all(&dir).unwrap();
        let files: Vec<(String, Vec<u8>)> = vec![
            (
                format!("canterlot-hub-{version}-x86_64-linux-gnu.tar.gz"),
                tar_gz(&[("canterlot-hub", format!("hub {version}").as_bytes())]),
            ),
            (
                format!("canterlot-web-{version}.tar.gz"),
                tar_gz(&[
                    ("200.html", b"new"),
                    ("_app/immutable/new.js", b"new js"),
                ]),
            ),
            (
                format!("canterlot-csp-{version}.txt"),
                b"default-src 'self'; connect-src 'self' wss://chat.example.com https://new.example\n"
                    .to_vec(),
            ),
            (
                format!("canterlot-{version}-x86_64-linux.tar.gz"),
                tar_gz(&[("canterlot", b"ctl")]),
            ),
        ];
        let mut sums = String::new();
        for (name, body) in &files {
            let _ = writeln!(sums, "{}  {name}", hex(&Sha256::digest(body)));
            fs::write(dir.join(name), body).unwrap();
        }
        fs::write(dir.join("SHA256SUMS"), sums).unwrap();
        fs::write(
            dir.join("RELEASE"),
            format!("sha=000000000000\nversion={version}\n"),
        )
        .unwrap();
        dir
    }

    pub fn record_json(&self, id: &ops::OpId) -> serde_json::Value {
        let path = self.layout.ops_dir().join(format!("{}.json", id.0));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    /// Включает синтетический управляемый выпуск: внешняя запись handoff_intent и
    /// удерживаемый запрет в фиктивной БД.
    pub fn managed_hold(&self, binding: &serde_json::Value) {
        write_external_record(&self.layout, binding);
        let mut world = self.world();
        install_hold_row(&mut world, binding);
    }

    pub fn add_job(&self, id: &str, shell: &str, state: &str) {
        let mut world = self.world();
        world.put_row(
            "canterlot",
            "jobs",
            id,
            &[
                ("id", id),
                ("owner_id", OWNER),
                ("conversation_id", ""),
                ("machine_id", MANAGED_CARRIER),
                ("state", state),
                ("shell", shell),
                ("attempt", "1"),
                ("created_at", "2026-12-31T05:00:00Z"),
            ],
        );
    }

    fn args(dir: PathBuf) -> UpdateArgs {
        UpdateArgs {
            version: None,
            from_dir: Some(dir),
            force: false,
            hub_chain: false,
        }
    }

    pub async fn update(&self) -> Result<UpdateReport, CtlError> {
        let dir = self.release(NEW);
        self.update_from(&dir).await
    }

    pub async fn update_from(&self, dir: &Path) -> Result<UpdateReport, CtlError> {
        update_hub(
            &Self::args(dir.to_path_buf()),
            &self.layout,
            &self.runner,
            &self.src(),
            &host(),
        )
        .await
    }

    /// Запускает обновление, которое «падает» на первой подходящей команде. true — упало.
    pub async fn update_crashing(
        &self,
        pred: impl Fn(&World, &Cmd) -> bool + Send + Sync + 'static,
    ) -> bool {
        self.update_crashing_from(self.release(NEW), pred).await
    }

    /// То же обновление до заданного каталога выпуска: цель выше границы версий
    /// проверяется там же, где и обычная.
    pub async fn update_crashing_from(
        &self,
        dir: PathBuf,
        pred: impl Fn(&World, &Cmd) -> bool + Send + Sync + 'static,
    ) -> bool {
        let runner = Crash {
            inner: self.runner.clone(),
            world: self.world.clone(),
            pred: Arc::new(pred),
        };
        let layout = self.layout.clone();
        let args = Self::args(dir);
        let src = self.src();
        let task = tokio::spawn(async move {
            update_hub(&args, &layout, &runner, &src, &host())
                .await
                .map(|_| ())
        });
        match task.await {
            Err(err) => err.is_panic(),
            Ok(_) => false,
        }
    }
}
