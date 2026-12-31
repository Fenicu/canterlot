//! Управляемый локальный откат установщика: доказательство сохранности очереди
//! вне заменяемой базы, привязка к внешней записи обслуживания и точная сверка
//! живой базы с восстановленной копией. Только несекретные отпечатки, идентификаторы
//! и счётчики; содержимое строк и полезная нагрузка наружу не выводятся.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    io::Read as _,
    os::unix::fs::MetadataExt as _,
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
    pub external_record_sha256: String,
}

const RECORD_FORMAT: u32 = 1;
const MAX_VOLID_BYTES: usize = 512;
const MAX_NOTES_BYTES: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRecord {
    format: u32,
    installation_id: Uuid,
    #[serde(default)]
    current: Option<StoredCurrent>,
    #[serde(default)]
    last_aborted: Option<StoredBinding>,
    #[serde(default)]
    last_reconciled: Option<StoredReconciled>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCurrent {
    phase: String,
    binding: StoredBinding,
    #[serde(default)]
    attempt_id: Option<Uuid>,
    #[serde(default)]
    attempt_issued_unix: Option<i64>,
    #[serde(default)]
    receipt: Option<StoredReceipt>,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredReceipt {
    attempt_id: Uuid,
    snapshot_record_sha256: String,
    identity: StoredSnapshotIdentity,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSnapshotIdentity {
    volid: String,
    notes: String,
    started_unix: i64,
    verified_unix: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TerminalOutcome {
    Updated,
    RolledBack,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRollbackEvidence {
    record_id: Uuid,
    record_target: String,
    record_previous: String,
    record_result: String,
    record_phase: String,
    database_oid: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredReconciled {
    outcome: TerminalOutcome,
    binding: StoredBinding,
    attempt_id: Uuid,
    issued_unix: i64,
    receipt: StoredReceipt,
    #[serde(default)]
    rollback: Option<StoredRollbackEvidence>,
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn scope_digest_hex(members: &[ManagedMember]) -> String {
    let mut sorted = members.to_vec();
    sorted.sort_by_key(|member| (member.machine_id, member.role.clone()));
    let mut hasher = Sha256::new();
    hasher.update(b"canterlot-maintenance-scope-v1\n");
    for member in sorted {
        hasher.update(member.role.as_bytes());
        hasher.update([0]);
        hasher.update(member.machine_id.as_bytes());
        hasher.update(member.admission_generation.to_be_bytes());
        hasher.update([0]);
    }
    hex_lower(&hasher.finalize())
}

fn valid_binding(binding: &StoredBinding) -> Result<ManagedBinding, &'static str> {
    if binding.installation_id.is_nil()
        || binding.operation_id.is_nil()
        || binding.coordinator_id.is_nil()
        || binding.coordinator_generation.is_nil()
        || binding.carrier_id.is_nil()
        || binding.restore_generation.is_nil()
    {
        return Err("maintenance_record_invalid");
    }
    if binding.round <= 0 {
        return Err("maintenance_record_invalid");
    }
    if !is_hex(&binding.scope_digest, 64) {
        return Err("maintenance_record_invalid");
    }
    if Version::parse(&binding.target.version).is_err()
        || !is_hex(&binding.target.build_identity, 40)
    {
        return Err("maintenance_record_invalid");
    }
    if binding.members.is_empty() {
        return Err("maintenance_record_invalid");
    }
    let mut members = Vec::with_capacity(binding.members.len());
    let mut previous_machine: Option<Uuid> = None;
    let mut carrier_count = 0usize;
    for member in &binding.members {
        if member.machine_id.is_nil()
            || member.admission_generation < 0
            || !matches!(member.role.as_str(), "carrier" | "runner")
        {
            return Err("maintenance_record_invalid");
        }
        if previous_machine == Some(member.machine_id) {
            return Err("maintenance_record_invalid");
        }
        if let Some(previous) = previous_machine
            && member.machine_id < previous
        {
            return Err("maintenance_record_invalid");
        }
        previous_machine = Some(member.machine_id);
        if member.role == "carrier" {
            carrier_count += 1;
            if member.machine_id != binding.carrier_id {
                return Err("maintenance_record_invalid");
            }
        }
        members.push(ManagedMember {
            machine_id: member.machine_id,
            role: member.role.clone(),
            admission_generation: member.admission_generation,
        });
    }
    if carrier_count != 1 {
        return Err("maintenance_record_invalid");
    }
    if scope_digest_hex(&members) != binding.scope_digest {
        return Err("maintenance_record_invalid");
    }
    Ok(ManagedBinding {
        installation_id: binding.installation_id,
        operation_id: binding.operation_id,
        round: binding.round,
        coordinator_id: binding.coordinator_id,
        coordinator_generation: binding.coordinator_generation,
        carrier_id: binding.carrier_id,
        restore_generation: binding.restore_generation,
        members,
        scope_digest: binding.scope_digest.clone(),
        target_version: binding.target.version.clone(),
        target_build_identity: binding.target.build_identity.clone(),
        external_record_sha256: String::new(),
    })
}

fn valid_volid(volid: &str) -> bool {
    !volid.is_empty()
        && volid.len() <= MAX_VOLID_BYTES
        && volid.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'.' | b'_' | b'-')
        })
}

fn valid_notes(notes: &str) -> bool {
    !notes.is_empty()
        && notes.len() <= MAX_NOTES_BYTES
        && notes.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'+')
        })
}

fn check_receipt_for_attempt(
    receipt: &StoredReceipt,
    build_identity: &str,
    attempt_id: Uuid,
    issued_unix: i64,
) -> Result<(), &'static str> {
    if attempt_id.is_nil() || issued_unix <= 0 {
        return Err("maintenance_record_invalid");
    }
    if receipt.attempt_id != attempt_id || receipt.attempt_id.is_nil() {
        return Err("maintenance_record_invalid");
    }
    if !is_hex(&receipt.snapshot_record_sha256, 64) {
        return Err("maintenance_record_invalid");
    }
    let identity = &receipt.identity;
    if !valid_volid(&identity.volid) || !valid_notes(&identity.notes) {
        return Err("maintenance_record_invalid");
    }
    if identity.started_unix <= 0
        || identity.started_unix > 9_999_999_999
        || identity.verified_unix < identity.started_unix
        || identity.verified_unix > 9_999_999_999
    {
        return Err("maintenance_record_invalid");
    }
    let expected_notes = format!("pre-{}-{attempt_id}", &build_identity[..12]);
    if identity.notes != expected_notes || identity.started_unix < issued_unix {
        return Err("maintenance_record_invalid");
    }
    Ok(())
}

fn validate_rollback_evidence(
    rollback: &StoredRollbackEvidence,
    binding: &ManagedBinding,
) -> Result<(), &'static str> {
    if rollback.record_id.is_nil()
        || Version::parse(&rollback.record_target).is_err()
        || Version::parse(&rollback.record_previous).is_err()
        || rollback.record_result != "RolledBack"
        || rollback.record_phase != "done"
        || rollback.database_oid == 0
    {
        return Err("maintenance_record_invalid");
    }
    if rollback.record_target != binding.target_version
        || rollback.record_previous == rollback.record_target
    {
        return Err("maintenance_record_invalid");
    }
    Ok(())
}

fn validate_reconciled(
    record: &StoredReconciled,
    installation_id: Uuid,
) -> Result<(), &'static str> {
    let binding = valid_binding(&record.binding)?;
    if binding.installation_id != installation_id {
        return Err("maintenance_record_invalid");
    }
    if record.attempt_id.is_nil() || record.issued_unix <= 0 || record.issued_unix > 9_999_999_999 {
        return Err("maintenance_record_invalid");
    }
    check_receipt_for_attempt(
        &record.receipt,
        &binding.target_build_identity,
        record.attempt_id,
        record.issued_unix,
    )?;
    match record.outcome {
        TerminalOutcome::Updated => {
            if record.rollback.is_some() {
                return Err("maintenance_record_invalid");
            }
        }
        TerminalOutcome::RolledBack => {
            let Some(rollback) = record.rollback.as_ref() else {
                return Err("maintenance_record_invalid");
            };
            validate_rollback_evidence(rollback, &binding)?;
        }
    }
    Ok(())
}

fn validate_current(current: &StoredCurrent) -> Result<ManagedBinding, &'static str> {
    let binding = valid_binding(&current.binding)?;
    match current.phase.as_str() {
        "bound" => {
            if current.attempt_id.is_some()
                || current.attempt_issued_unix.is_some()
                || current.receipt.is_some()
            {
                return Err("maintenance_record_invalid");
            }
        }
        "pbs_pending" => {
            let Some(attempt_id) = current.attempt_id else {
                return Err("maintenance_record_invalid");
            };
            let Some(issued) = current.attempt_issued_unix else {
                return Err("maintenance_record_invalid");
            };
            if attempt_id.is_nil() || issued <= 0 || current.receipt.is_some() {
                return Err("maintenance_record_invalid");
            }
        }
        "pbs_verified" | "handoff_intent" => {
            let Some(attempt_id) = current.attempt_id else {
                return Err("maintenance_record_invalid");
            };
            let Some(issued) = current.attempt_issued_unix else {
                return Err("maintenance_record_invalid");
            };
            let Some(receipt) = current.receipt.as_ref() else {
                return Err("maintenance_record_invalid");
            };
            check_receipt_for_attempt(receipt, &binding.target_build_identity, attempt_id, issued)?;
        }
        _ => return Err("maintenance_record_invalid"),
    }
    Ok(binding)
}

fn validate_record(
    record: &StoredRecord,
) -> Result<Option<(String, ManagedBinding)>, &'static str> {
    if record.format != RECORD_FORMAT || record.installation_id.is_nil() {
        return Err("maintenance_record_invalid");
    }
    if record.current.is_none() && record.last_aborted.is_none() && record.last_reconciled.is_none()
    {
        return Err("maintenance_record_invalid");
    }
    let current = match record.current.as_ref() {
        Some(current) => {
            let binding = validate_current(current)?;
            if binding.installation_id != record.installation_id {
                return Err("maintenance_record_invalid");
            }
            if let Some(last) = record.last_aborted.as_ref() {
                let last = valid_binding(last)?;
                if last.installation_id != record.installation_id {
                    return Err("maintenance_record_invalid");
                }
                if binding.round <= last.round {
                    return Err("maintenance_record_invalid");
                }
            }
            if let Some(last) = record.last_reconciled.as_ref() {
                validate_reconciled(last, record.installation_id)?;
                if binding.round <= last.binding.round {
                    return Err("maintenance_record_invalid");
                }
            }
            Some((current.phase.clone(), binding))
        }
        None => {
            if let Some(last) = record.last_aborted.as_ref() {
                let last = valid_binding(last)?;
                if last.installation_id != record.installation_id {
                    return Err("maintenance_record_invalid");
                }
            }
            if let Some(last) = record.last_reconciled.as_ref() {
                validate_reconciled(last, record.installation_id)?;
            }
            None
        }
    };
    Ok(current)
}

fn read_external(layout: &Layout) -> Result<Option<ManagedBinding>, &'static str> {
    let dir = layout.hub_data();
    match fs::symlink_metadata(&dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) | Err(_) => return Err("maintenance_record_unsafe"),
    }
    let path = dir.join(EXTERNAL_RECORD_FILE);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("maintenance_record_unreadable"),
    };
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.nlink() != 1
        || meta.len() > MAX_RECORD_BYTES
    {
        return Err("maintenance_record_unsafe");
    }
    let bytes = fs::read(&path).map_err(|_| "maintenance_record_unreadable")?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err("maintenance_record_unsafe");
    }
    let record: StoredRecord =
        serde_json::from_slice(&bytes).map_err(|_| "maintenance_record_invalid")?;
    let validated = validate_record(&record)?;
    let Some((phase, mut binding)) = validated else {
        return Ok(None);
    };
    if phase != "handoff_intent" {
        return Err("maintenance_phase_mismatch");
    }
    binding.external_record_sha256 = hex_lower(&Sha256::digest(&bytes));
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
        || fence.scope_digest != binding.scope_digest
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
        maintenance_carrier_id: binding.carrier_id,
        installation_id: binding.installation_id,
        restore_generation: binding.restore_generation,
        scope_digest: binding.scope_digest.clone(),
        external_record_sha256: binding.external_record_sha256.clone(),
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
        && proof.maintenance_carrier_id == binding.carrier_id
        && proof.installation_id == binding.installation_id
        && proof.restore_generation == binding.restore_generation
        && proof.scope_digest == binding.scope_digest
        && proof.external_record_sha256 == binding.external_record_sha256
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
