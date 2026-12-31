//! Управляемый локальный откат установщика: доказательство сохранности очереди
//! вне заменяемой базы, привязка к внешней записи обслуживания и точная сверка
//! живой базы с восстановленной копией. Только несекретные отпечатки, идентификаторы
//! и счётчики; содержимое строк и полезная нагрузка наружу не выводятся.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    io::Read as _,
    path::Path,
};

use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::{
    cli::Version,
    db,
    error::CtlError,
    layout::Layout,
    ops::{ManagedRollbackProof, QueueBoundary},
    runner::Runner,
};

pub const EXTERNAL_RECORD_FILE: &str = "maintenance-external-operation.json";
const MAX_RECORD_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedMember {
    pub machine_id: Uuid,
    pub role: String,
    pub admission_generation: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedBinding {
    pub installation_id: Uuid,
    pub operation_id: Uuid,
    pub round: i64,
    pub coordinator_id: Uuid,
    pub coordinator_generation: Uuid,
    pub carrier_id: Uuid,
    pub restore_generation: Uuid,
    pub members: Vec<ManagedMember>,
    pub scope_digest: String,
    pub target_version: String,
    pub target_build_identity: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRecord {
    format: u32,
    installation_id: Uuid,
    #[serde(default)]
    current: Option<StoredCurrent>,
    #[serde(default)]
    #[allow(dead_code)]
    last_aborted: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCurrent {
    phase: String,
    binding: StoredBinding,
    #[serde(default)]
    #[allow(dead_code)]
    attempt_id: Option<Uuid>,
    #[serde(default)]
    #[allow(dead_code)]
    attempt_issued_unix: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    receipt: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredBinding {
    installation_id: Uuid,
    operation_id: Uuid,
    round: i64,
    coordinator_id: Uuid,
    coordinator_generation: Uuid,
    carrier_id: Uuid,
    restore_generation: Uuid,
    members: Vec<StoredMember>,
    scope_digest: String,
    target: StoredTarget,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredMember {
    machine_id: Uuid,
    role: String,
    admission_generation: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredTarget {
    version: String,
    build_identity: String,
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_binding(binding: StoredBinding) -> Result<ManagedBinding, &'static str> {
    let StoredBinding {
        installation_id: id,
        operation_id: operation,
        round,
        coordinator_id: coordinator,
        coordinator_generation,
        carrier_id: carrier,
        restore_generation: restore,
        members: raw_members,
        scope_digest,
        target,
    } = binding;
    if id.is_nil()
        || operation.is_nil()
        || coordinator.is_nil()
        || coordinator_generation.is_nil()
        || carrier.is_nil()
        || restore.is_nil()
    {
        return Err("maintenance_record_invalid");
    }
    if round <= 0 {
        return Err("maintenance_record_invalid");
    }
    if !is_hex(&scope_digest, 64) {
        return Err("maintenance_record_invalid");
    }
    if Version::parse(&target.version).is_err() {
        return Err("maintenance_record_invalid");
    }
    if !is_hex(&target.build_identity, 40) {
        return Err("maintenance_record_invalid");
    }
    if raw_members.is_empty() {
        return Err("maintenance_record_invalid");
    }
    let mut members = Vec::with_capacity(raw_members.len());
    let mut seen = BTreeSet::new();
    for member in raw_members {
        if member.machine_id.is_nil()
            || member.admission_generation <= 0
            || !matches!(member.role.as_str(), "carrier" | "runner")
            || !seen.insert(member.machine_id)
        {
            return Err("maintenance_record_invalid");
        }
        members.push(ManagedMember {
            machine_id: member.machine_id,
            role: member.role,
            admission_generation: member.admission_generation,
        });
    }
    members.sort_by(|a, b| (a.machine_id, a.role.as_str()).cmp(&(b.machine_id, b.role.as_str())));
    if !members
        .iter()
        .any(|member| member.machine_id == carrier && member.role == "carrier")
    {
        return Err("maintenance_record_invalid");
    }
    Ok(ManagedBinding {
        installation_id: id,
        operation_id: operation,
        round,
        coordinator_id: coordinator,
        coordinator_generation,
        carrier_id: carrier,
        restore_generation: restore,
        members,
        scope_digest: scope_digest.to_ascii_lowercase(),
        target_version: target.version,
        target_build_identity: target.build_identity.to_ascii_lowercase(),
    })
}

fn read_external(layout: &Layout) -> Result<Option<ManagedBinding>, &'static str> {
    let path = layout.hub_data().join(EXTERNAL_RECORD_FILE);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("maintenance_record_unreadable"),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_RECORD_BYTES {
        return Err("maintenance_record_unsafe");
    }
    let bytes = fs::read(&path).map_err(|_| "maintenance_record_unreadable")?;
    let record: StoredRecord =
        serde_json::from_slice(&bytes).map_err(|_| "maintenance_record_invalid")?;
    if record.format != 1 {
        return Err("maintenance_record_invalid");
    }
    let Some(current) = record.current else {
        return Ok(None);
    };
    if current.phase != "handoff_intent" {
        return Err("maintenance_phase_mismatch");
    }
    let binding = valid_binding(current.binding)?;
    if binding.installation_id != record.installation_id {
        return Err("maintenance_record_invalid");
    }
    Ok(Some(binding))
}

fn binding_matches_hold(
    binding: &ManagedBinding,
    hold: &db::ActiveMaintenance,
) -> Result<(), &'static str> {
    let fence = &hold.fence;
    if fence.state != "held" || fence.handoff != "unknown" {
        return Err("maintenance_hold_state_mismatch");
    }
    if fence.installation_id != binding.installation_id
        || fence.round != binding.round
        || fence.operation_id != binding.operation_id
        || fence.coordinator_id != binding.coordinator_id
        || fence.coordinator_generation != binding.coordinator_generation
        || fence.carrier_id != binding.carrier_id
        || fence.restore_generation != binding.restore_generation
        || fence.scope_digest.to_ascii_lowercase() != binding.scope_digest
    {
        return Err("maintenance_hold_binding_mismatch");
    }
    let expected: Vec<(Uuid, String, i64)> = binding
        .members
        .iter()
        .map(|member| {
            (
                member.machine_id,
                member.role.clone(),
                member.admission_generation,
            )
        })
        .collect();
    let actual: Vec<(Uuid, String, i64)> = hold
        .members
        .iter()
        .map(|member| {
            (
                member.machine_id,
                member.role.clone(),
                member.admission_generation,
            )
        })
        .collect();
    if expected != actual {
        return Err("maintenance_hold_members_mismatch");
    }
    Ok(())
}

/// Проверяет внешнюю запись, активный запрет и цель обновления. `Ok(None)` — это
/// неуправляемая установка без активной операции обслуживания.
pub async fn current_binding(
    runner: &dyn Runner,
    layout: &Layout,
    target: &Version,
    installation: Uuid,
    restore: Uuid,
) -> Result<Option<ManagedBinding>, &'static str> {
    let external = read_external(layout)?;
    let hold = db::active_maintenance(runner, layout)
        .await
        .map_err(|_| "maintenance_state_unreadable")?;
    match (external, hold) {
        (None, None) => Ok(None),
        (Some(_), None) => Err("maintenance_record_without_hold"),
        (None, Some(_)) => Err("maintenance_hold_without_record"),
        (Some(binding), Some(hold)) => {
            if binding.installation_id != installation || binding.restore_generation != restore {
                return Err("maintenance_binding_identity_mismatch");
            }
            if binding.target_version != target.as_str() {
                return Err("maintenance_binding_target_mismatch");
            }
            binding_matches_hold(&binding, &hold)?;
            Ok(Some(binding))
        }
    }
}

pub fn proof_from_binding(
    binding: &ManagedBinding,
    original_database_oid: u32,
) -> ManagedRollbackProof {
    ManagedRollbackProof {
        maintenance_operation_id: binding.operation_id,
        maintenance_round: binding.round,
        maintenance_coordinator_id: binding.coordinator_id,
        maintenance_coordinator_generation: binding.coordinator_generation,
        installation_id: binding.installation_id,
        restore_generation: binding.restore_generation,
        target_version: binding.target_version.clone(),
        target_build_identity: binding.target_build_identity.clone(),
        original_database_oid,
        dump_sha256: None,
        queue_boundary: None,
    }
}

pub fn proof_matches_binding(proof: &ManagedRollbackProof, binding: &ManagedBinding) -> bool {
    proof.maintenance_operation_id == binding.operation_id
        && proof.maintenance_round == binding.round
        && proof.maintenance_coordinator_id == binding.coordinator_id
        && proof.maintenance_coordinator_generation == binding.coordinator_generation
        && proof.installation_id == binding.installation_id
        && proof.restore_generation == binding.restore_generation
        && proof.target_version == binding.target_version
        && proof.target_build_identity == binding.target_build_identity
}

pub fn dump_sha256(path: &Path) -> Result<String, CtlError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CtlError::Other("managed_dump_unsafe".into()));
    }
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let mut out = String::with_capacity(64);
    for byte in hasher.finalize() {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

pub fn boundary_diff_tables(expected: &QueueBoundary, got: &QueueBoundary) -> Vec<String> {
    let expected: BTreeMap<&str, (u64, &str)> = expected
        .tables
        .iter()
        .map(|table| (table.table.as_str(), (table.rows, table.sha256.as_str())))
        .collect();
    let mut differing = Vec::new();
    for table in &got.tables {
        if expected.get(table.table.as_str()).copied() != Some((table.rows, table.sha256.as_str()))
        {
            differing.push(table.table.clone());
        }
    }
    for table in expected.keys() {
        if !got.tables.iter().any(|got| got.table.as_str() == *table) {
            differing.push((*table).to_owned());
        }
    }
    differing.sort();
    differing.dedup();
    differing
}

pub fn boundary_diff_summary(expected: &QueueBoundary, got: &QueueBoundary) -> String {
    let tables = boundary_diff_tables(expected, got);
    if tables.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let expected_map: BTreeMap<&str, u64> = expected
        .tables
        .iter()
        .map(|table| (table.table.as_str(), table.rows))
        .collect();
    let got_map: BTreeMap<&str, u64> = got
        .tables
        .iter()
        .map(|table| (table.table.as_str(), table.rows))
        .collect();
    for table in tables {
        let want = expected_map.get(table.as_str()).copied().unwrap_or(0);
        let have = got_map.get(table.as_str()).copied().unwrap_or(0);
        parts.push(format!("{table} ({want} -> {have} rows)"));
    }
    parts.join(", ")
}

/// Ключи строк, различающихся между двумя базами, только для перечисленных таблиц.
/// Для `idempotency_keys` сами ключи не печатаются: они могут быть пользовательскими.
pub fn differing_keys(
    live: &BTreeMap<String, BTreeMap<String, String>>,
    copy: &BTreeMap<String, BTreeMap<String, String>>,
    tables: &[String],
) -> Vec<String> {
    let mut lines = Vec::new();
    for table in tables {
        let live_rows = live.get(table).cloned().unwrap_or_default();
        let copy_rows = copy.get(table).cloned().unwrap_or_default();
        let keys: BTreeSet<String> = live_rows
            .keys()
            .chain(copy_rows.keys())
            .filter(|key| live_rows.get(*key) != copy_rows.get(*key))
            .cloned()
            .collect();
        if keys.is_empty() {
            continue;
        }
        if table == "idempotency_keys" {
            lines.push(format!(
                "{table}: {} row(s) differ; keys are not printed",
                keys.len()
            ));
        } else {
            let shown: Vec<String> = keys.iter().take(8).cloned().collect();
            let suffix = if keys.len() > shown.len() {
                format!(" (+{} more)", keys.len() - shown.len())
            } else {
                String::new()
            };
            lines.push(format!("{table}: keys {}{suffix}", shown.join(", ")));
        }
    }
    lines
}

pub fn reconcile_hint() -> &'static str {
    "Reconcile by keys without copying payloads: compare public.jobs(id), public.commands(id), public.inputs(id), public.scheduled_jobs(id), public.job_wait_reservations(conversation_id), public.idempotency_keys(owner_id), maintenance_fences(installation_id,round), maintenance_fence_members(installation_id,round,machine_id), maintenance_fence_attempts(installation_id,round,job_id,attempt), maintenance_fence_withdrawals(command_id) between canterlot and the kept copy; do not rerun the update or copy the dump by force until reconciled."
}
