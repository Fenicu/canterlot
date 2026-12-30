//! Доказательство полного чтения настройки и приватное основание предложения.
//!
//! Токен доказательства — случайная строка, а всё состояние лежит в доверенных
//! таблицах хаба. Частичное чтение не выдаёт доказательство и ставит отметку,
//! которую нельзя обойти потерей курсора, вытеснением или рестартом процесса.

use std::fmt::Write as _;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Caller, ToolError, ToolErrorCode};

const PROOF_TTL: TimeDelta = TimeDelta::hours(24);

/// Разбор аргумента `read_proof`: отсутствие поля — старый клиент, `null` — явное
/// отсутствие доказательства (запрет), строка — предъявленный токен.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ProofArg {
    #[default]
    Missing,
    Null,
    Token(String),
}

pub(crate) fn deserialize_read_proof<'de, D>(deserializer: D) -> Result<ProofArg, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(match value {
        Some(token) => ProofArg::Token(token),
        None => ProofArg::Null,
    })
}

/// Привязка чтения к живому предмету: вид, объект, видимая проекция, ревизия,
/// права и приватное полное основание.
#[derive(Clone, Debug)]
pub(crate) struct EvidenceBinding {
    pub(crate) kind: String,
    pub(crate) resource_id: Option<Uuid>,
    pub(crate) projection_hash: String,
    pub(crate) visible_revision: i64,
    pub(crate) basis: Value,
    pub(crate) access_fingerprint: String,
}

impl EvidenceBinding {
    pub(crate) fn basis_hash(&self) -> String {
        hash_json(&self.basis)
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct StoredReadProof {
    pub(crate) owner_id: Uuid,
    pub(crate) conversation_id: Uuid,
    pub(crate) execution_id: Uuid,
    pub(crate) machine_id: Uuid,
    pub(crate) setting_kind: String,
    pub(crate) resource_id: Option<Uuid>,
    pub(crate) role_fingerprint: String,
    pub(crate) access_fingerprint: String,
    pub(crate) projection_hash: String,
    pub(crate) visible_revision: i64,
    pub(crate) basis_hash: String,
    pub(crate) basis: sqlx::types::Json<Value>,
    pub(crate) expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct StoredProposalBasis {
    pub(crate) setting_kind: String,
    pub(crate) resource_id: Option<Uuid>,
    pub(crate) role_fingerprint: String,
    pub(crate) access_fingerprint: String,
    pub(crate) projection_hash: String,
    pub(crate) visible_revision: i64,
    pub(crate) basis_hash: String,
    pub(crate) basis: sqlx::types::Json<Value>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct StoredOperation {
    pub(crate) intent_hash: String,
    pub(crate) request_id: Uuid,
    pub(crate) setting_kind: String,
    pub(crate) resource_id: Option<Uuid>,
    pub(crate) role_fingerprint: String,
    pub(crate) access_fingerprint: String,
}

pub(crate) fn refresh_error() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::InvalidArguments,
        "refresh_selection: read the setting again",
    )
}

pub(crate) fn random_token() -> String {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).expect("OS random source");
    let mut out = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn canonical_write(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => {
            out.push_str(&serde_json::to_string(text).expect("a string is JSON"));
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical_write(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("a key is JSON"));
                out.push(':');
                canonical_write(&map[key], out);
            }
            out.push('}');
        }
    }
}

pub(crate) fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    canonical_write(value, &mut out);
    out
}

pub(crate) fn hash_text(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn hash_json(value: &Value) -> String {
    hash_text(&canonical_json(value))
}

fn resource_key(resource_id: Option<Uuid>) -> Uuid {
    resource_id.unwrap_or(Uuid::nil())
}

pub(crate) async fn mark_read_incomplete(
    conn: &mut PgConnection,
    caller: &Caller,
    kind: &str,
    resource_id: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into settings_read_states(owner_id,conversation_id,execution_id,setting_kind,
                                           resource_id,complete)
         values($1,$2,$3,$4,$5,false)
         on conflict(owner_id,conversation_id,execution_id,setting_kind,resource_id)
         do update set complete=false,updated_at=clock_timestamp()",
    )
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(caller.execution_id)
    .bind(kind)
    .bind(resource_key(resource_id))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn mark_read_complete(
    conn: &mut PgConnection,
    caller: &Caller,
    kind: &str,
    resource_id: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into settings_read_states(owner_id,conversation_id,execution_id,setting_kind,
                                           resource_id,complete)
         values($1,$2,$3,$4,$5,true)
         on conflict(owner_id,conversation_id,execution_id,setting_kind,resource_id)
         do update set complete=true,updated_at=clock_timestamp()",
    )
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(caller.execution_id)
    .bind(kind)
    .bind(resource_key(resource_id))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn read_is_incomplete(
    conn: &mut PgConnection,
    caller: &Caller,
    kind: &str,
    resource_id: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let complete: Option<bool> = sqlx::query_scalar(
        "select complete from settings_read_states
          where owner_id=$1 and conversation_id=$2 and execution_id=$3
            and setting_kind=$4 and resource_id=$5",
    )
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(caller.execution_id)
    .bind(kind)
    .bind(resource_key(resource_id))
    .fetch_optional(&mut *conn)
    .await?;
    Ok(complete == Some(false))
}

pub(crate) async fn issue_read_proof(
    conn: &mut PgConnection,
    caller: &Caller,
    role_fingerprint: &str,
    binding: &EvidenceBinding,
) -> Result<String, sqlx::Error> {
    let token = random_token();
    let now = Utc::now();
    let expires_at = now + PROOF_TTL;
    sqlx::query("delete from settings_read_proofs where expires_at <= clock_timestamp()")
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "delete from settings_read_states
          where updated_at < clock_timestamp() - interval '30 days'",
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "insert into settings_read_proofs
           (token,owner_id,conversation_id,execution_id,machine_id,setting_kind,resource_id,
            role_fingerprint,access_fingerprint,projection_hash,visible_revision,basis_hash,
            basis,issued_at,expires_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)",
    )
    .bind(&token)
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(caller.execution_id)
    .bind(caller.machine_id)
    .bind(&binding.kind)
    .bind(binding.resource_id)
    .bind(role_fingerprint)
    .bind(&binding.access_fingerprint)
    .bind(&binding.projection_hash)
    .bind(binding.visible_revision)
    .bind(binding.basis_hash())
    .bind(sqlx::types::Json(&binding.basis))
    .bind(now)
    .bind(expires_at)
    .execute(&mut *conn)
    .await?;
    mark_read_complete(conn, caller, &binding.kind, binding.resource_id).await?;
    Ok(token)
}

pub(crate) async fn load_read_proof(
    conn: &mut PgConnection,
    token: &str,
) -> Result<Option<StoredReadProof>, sqlx::Error> {
    sqlx::query_as(
        "select owner_id,conversation_id,execution_id,machine_id,setting_kind,resource_id,
                role_fingerprint,access_fingerprint,projection_hash,visible_revision,basis_hash,
                basis,expires_at
           from settings_read_proofs
          where token=$1 and expires_at > clock_timestamp()",
    )
    .bind(token)
    .fetch_optional(&mut *conn)
    .await
}

pub(crate) async fn load_authorized_read_proof_basis(
    conn: &mut PgConnection,
    caller: &Caller,
    role_fingerprint: &str,
    token: &str,
    kind: &str,
    resource_id: Option<Uuid>,
    access_fingerprint: &str,
) -> Result<Value, ToolError> {
    if token.is_empty() {
        return Err(refresh_error());
    }
    let Some(stored) = load_read_proof(&mut *conn, token).await? else {
        return Err(refresh_error());
    };
    let valid = stored.expires_at > Utc::now()
        && stored.owner_id == caller.owner_id
        && stored.conversation_id == caller.conversation_id
        && stored.execution_id == caller.execution_id
        && stored.machine_id == caller.machine_id
        && stored.setting_kind == kind
        && stored.resource_id == resource_id
        && stored.role_fingerprint == role_fingerprint
        && stored.access_fingerprint == access_fingerprint
        && stored.basis_hash == hash_json(&stored.basis.0);
    if !valid {
        return Err(refresh_error());
    }
    Ok(stored.basis.0)
}

pub(crate) fn verify_read_proof(
    proof: &StoredReadProof,
    caller: &Caller,
    role_fingerprint: &str,
    binding: &EvidenceBinding,
) -> Result<(), ToolError> {
    let valid = proof.expires_at > Utc::now()
        && proof.owner_id == caller.owner_id
        && proof.conversation_id == caller.conversation_id
        && proof.execution_id == caller.execution_id
        && proof.machine_id == caller.machine_id
        && proof.setting_kind == binding.kind
        && proof.resource_id == binding.resource_id
        && proof.role_fingerprint == role_fingerprint
        && proof.access_fingerprint == binding.access_fingerprint
        && proof.projection_hash == binding.projection_hash
        && proof.visible_revision == binding.visible_revision
        && proof.basis_hash == hash_json(&proof.basis.0)
        && proof.basis_hash == binding.basis_hash();
    if valid { Ok(()) } else { Err(refresh_error()) }
}

/// Проверяет доказательство или старый безопасный путь до открытия карточки.
/// Возвращает токен доказательства, если он был предъявлен и принят.
pub(crate) async fn authorize_replacement(
    conn: &mut PgConnection,
    caller: &Caller,
    role_fingerprint: &str,
    proof: &ProofArg,
    binding: &EvidenceBinding,
    legacy_safe: bool,
) -> Result<Option<String>, ToolError> {
    match proof {
        ProofArg::Null => Err(refresh_error()),
        ProofArg::Token(token) => {
            if token.is_empty() {
                return Err(refresh_error());
            }
            let Some(stored) = load_read_proof(&mut *conn, token).await? else {
                return Err(refresh_error());
            };
            verify_read_proof(&stored, caller, role_fingerprint, binding)?;
            Ok(Some(token.clone()))
        }
        ProofArg::Missing => {
            if !legacy_safe {
                return Err(refresh_error());
            }
            if read_is_incomplete(&mut *conn, caller, &binding.kind, binding.resource_id).await? {
                return Err(refresh_error());
            }
            Ok(None)
        }
    }
}

pub(crate) async fn save_proposal_basis(
    conn: &mut PgConnection,
    request_id: Uuid,
    caller: &Caller,
    role_fingerprint: &str,
    binding: &EvidenceBinding,
    proof_token: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into settings_proposal_bases
           (request_id,proof_token,owner_id,conversation_id,execution_id,machine_id,
            setting_kind,resource_id,role_fingerprint,access_fingerprint,projection_hash,
            visible_revision,basis_hash,basis)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
    )
    .bind(request_id)
    .bind(proof_token)
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(caller.execution_id)
    .bind(caller.machine_id)
    .bind(&binding.kind)
    .bind(binding.resource_id)
    .bind(role_fingerprint)
    .bind(&binding.access_fingerprint)
    .bind(&binding.projection_hash)
    .bind(binding.visible_revision)
    .bind(binding.basis_hash())
    .bind(sqlx::types::Json(&binding.basis))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn load_proposal_basis(
    conn: &mut PgConnection,
    request_id: Uuid,
) -> Result<Option<StoredProposalBasis>, sqlx::Error> {
    sqlx::query_as(
        "select setting_kind,resource_id,role_fingerprint,access_fingerprint,projection_hash,
                visible_revision,basis_hash,basis
           from settings_proposal_bases where request_id=$1",
    )
    .bind(request_id)
    .fetch_optional(&mut *conn)
    .await
}

pub(crate) async fn dependency_snapshot(
    conn: &mut PgConnection,
    keys: &[String],
) -> Result<Value, sqlx::Error> {
    let mut map = Map::new();
    for key in keys {
        let generation: Option<i64> = sqlx::query_scalar(
            "select generation from settings_dependency_generations where scope_key=$1",
        )
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?;
        map.insert(key.clone(), json!(generation.unwrap_or(0)));
    }
    Ok(Value::Object(map))
}

pub(crate) async fn attach_dependencies(
    conn: &mut PgConnection,
    basis: &mut Value,
    keys: &[String],
) -> Result<(), sqlx::Error> {
    let dependencies = dependency_snapshot(conn, keys).await?;
    if let Some(object) = basis.as_object_mut() {
        object.insert("dependencies".to_owned(), dependencies);
    }
    Ok(())
}

/// Добавляет к снимку зависимостей новые ключи, не перезаписывая уже связанные
/// чтением поколения. `false` означает, что общий ключ уже устарел.
pub(crate) async fn extend_dependencies(
    conn: &mut PgConnection,
    basis: &mut Value,
    keys: &[String],
) -> Result<bool, sqlx::Error> {
    let mut map = basis
        .get("dependencies")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let snapshot = dependency_snapshot(conn, keys).await?;
    if let Some(added) = snapshot.as_object() {
        for (key, generation) in added {
            if let Some(bound) = map.get(key) {
                if bound != generation {
                    return Ok(false);
                }
            } else {
                map.insert(key.clone(), generation.clone());
            }
        }
    }
    if let Some(object) = basis.as_object_mut() {
        object.insert("dependencies".to_owned(), Value::Object(map));
    }
    Ok(true)
}

pub(crate) fn dependency_keys(basis: &Value) -> Vec<String> {
    basis
        .get("dependencies")
        .and_then(Value::as_object)
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default()
}

pub(crate) fn without_dependencies(basis: &Value) -> Value {
    let mut copy = basis.clone();
    if let Some(object) = copy.as_object_mut() {
        object.remove("dependencies");
    }
    copy
}

pub(crate) async fn dependencies_live_match(
    conn: &mut PgConnection,
    basis: &Value,
) -> Result<bool, sqlx::Error> {
    let Some(stored) = basis.get("dependencies").and_then(Value::as_object) else {
        return Ok(false);
    };
    for (key, stored_generation) in stored {
        let generation: Option<i64> = sqlx::query_scalar(
            "select generation from settings_dependency_generations where scope_key=$1",
        )
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?;
        if json!(generation.unwrap_or(0)) != *stored_generation {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) async fn load_operation(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation: Uuid,
    operation_key: &str,
) -> Result<Option<StoredOperation>, sqlx::Error> {
    sqlx::query_as(
        "select intent_hash,request_id,setting_kind,resource_id,role_fingerprint,access_fingerprint
           from settings_proposal_operations
          where owner_id=$1 and conversation_id=$2 and operation_key=$3",
    )
    .bind(owner)
    .bind(conversation)
    .bind(operation_key)
    .fetch_optional(&mut *conn)
    .await
}

pub(crate) async fn save_operation(
    conn: &mut PgConnection,
    request_id: Uuid,
    caller: &Caller,
    operation_key: &str,
    intent_hash: &str,
    role_fingerprint: &str,
    binding: &EvidenceBinding,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into settings_proposal_operations
           (owner_id,conversation_id,operation_key,intent_hash,request_id,setting_kind,
            resource_id,role_fingerprint,access_fingerprint)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(operation_key)
    .bind(intent_hash)
    .bind(request_id)
    .bind(&binding.kind)
    .bind(binding.resource_id)
    .bind(role_fingerprint)
    .bind(&binding.access_fingerprint)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn record_consent_rejection(
    conn: &mut PgConnection,
    request_id: Uuid,
    reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into settings_consent_rejections(request_id,reason)
         values($1,$2)
         on conflict(request_id) do nothing",
    )
    .bind(request_id)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn consent_rejection(
    conn: &mut PgConnection,
    request_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("select reason from settings_consent_rejections where request_id=$1")
        .bind(request_id)
        .fetch_optional(&mut *conn)
        .await
}

pub(crate) async fn request_state(
    conn: &mut PgConnection,
    request_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("select state from requests where id=$1")
        .bind(request_id)
        .fetch_optional(&mut *conn)
        .await
}

/// Видимая проекция значения и ревизии для привязки чтения.
pub(crate) fn projection_hash(value: &Value, revision: i64) -> String {
    hash_json(&json!({"value": value, "revision": revision}))
}

pub(crate) fn access_hash(value: Value) -> String {
    hash_json(&value)
}
