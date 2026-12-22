//! Признак потерянного входа OpenCode и задержанный список моделей провайдеров.
//!
//! `GET /api/integration/opencode` отдаёт подключения; `status.status == "needs_auth"`
//! значит, что Console больше не принимает вход. Ссылка в `status.url` — вход через SSO:
//! код устройства его не заменит. Сам ответ несёт только подписи и адрес SSO, токенов в
//! нём нет, и целиком он никуда не сохраняется.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    adapter::opencode::{catalog::ModelEntry, process::DataLayout},
    config::OpenCodeConfig,
    jobs::state::{read_json, write_json},
};

/// Последний хороший список моделей провайдеров с потерянным входом. Лежит рядом с
/// `.opencode-catalog.json`: по нему список переживает перезапуск воркера.
pub const AUTH_FILE: &str = ".opencode-auth.json";
/// Просьба о повторной пробе каталога после отказа хода. Меняется по содержимому, чтобы
/// проба увидела смену и не зависела от часов.
pub const REPROBE_FILE: &str = ".opencode-reprobe";
/// Ссылка `status.url` в подключении: вход через SSO, а не по коду устройства.
pub const SSO_REQUIRED: &str = "sso_required";
/// Провайдеры, чьи модели живут на учётной записи интеграции `opencode`: сам Zen и
/// подписка Go. Вход в Console общий, поэтому потеря входа гасит оба.
const ACCOUNT_PROVIDERS: [&str; 2] = ["opencode", "opencode-go"];

/// Потерянный вход провайдера каталога.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMark {
    pub provider: String,
    /// Пусто — вход потерян, помогает вход по коду устройства; `sso_required` — SSO.
    #[serde(default)]
    pub reason: String,
}

fn connections(reply: &Value) -> Option<&Vec<Value>> {
    reply
        .pointer("/data/connections")
        .and_then(Value::as_array)
        .or_else(|| reply.get("connections").and_then(Value::as_array))
}

/// Для нативного доказательства допустим ровно один конверт подключений:
/// вложенный `data.connections` либо верхнеуровневый `connections`. Если оба
/// присутствуют одновременно, ответ неоднозначен независимо от их порядка.
fn native_connections(reply: &Value) -> Option<&Vec<Value>> {
    let nested = reply.pointer("/data/connections");
    let top_level = reply.get("connections");
    match (nested, top_level) {
        (Some(_), Some(_)) | (None, None) => None,
        (Some(value), None) | (None, Some(value)) => value.as_array(),
    }
}

fn status_of(connection: &Value) -> Option<&Value> {
    connection.get("status")
}

/// Подключение потеряло вход. Отсутствие подключений — намеренный выход: это не потеря.
pub fn needs_auth(reply: &Value) -> bool {
    connections(reply).into_iter().flatten().any(|connection| {
        status_of(connection)
            .and_then(|status| status.get("status"))
            .and_then(Value::as_str)
            == Some("needs_auth")
    })
}

/// Положительное свидетельство подключения OpenCode для нативного каталога:
/// непустой список подключений без `needs_auth` и без спорных записей.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionEvidence {
    Positive,
    Empty,
    NeedsAuth,
    Ambiguous,
}

/// Разбор `GET /api/integration/opencode` для готовности нативного профиля.
/// Принимается только одно недвусмысленное положительное подключение в одной
/// из двух известных форм: статус-less credential с типом, непустыми id и
/// label и поддерживаемым способом входа либо подключение с явным
/// `status.status == "connected"` (метка либо полные метаданные credential).
/// Пустой список — намеренный выход; потеря входа — отдельное состояние.
/// Малейшая неоднозначность, противоречие или неизвестная форма закрывают пробу.
fn connection_known_fields_valid(object: &serde_json::Map<String, Value>) -> bool {
    if let Some(kind) = object.get("type")
        && kind.as_str() != Some("credential")
    {
        return false;
    }
    if let Some(method) = object.get("method")
        && !matches!(method.as_str(), Some("oauth" | "key"))
    {
        return false;
    }
    for key in [
        "type", "id", "label", "method", "name", "provider", "account",
    ] {
        match object.get(key) {
            None => {}
            Some(Value::String(value)) if !value.trim().is_empty() => {}
            Some(_) => return false,
        }
    }
    true
}

fn nonblank_field(object: &serde_json::Map<String, Value>, key: &str) -> bool {
    object
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
}

fn explicit_connected_positive(object: &serde_json::Map<String, Value>) -> bool {
    if !connection_known_fields_valid(object) {
        return false;
    }
    let complete_credential = object.get("type").and_then(Value::as_str) == Some("credential")
        && nonblank_field(object, "id")
        && matches!(
            object.get("method").and_then(Value::as_str),
            Some("oauth" | "key")
        );
    nonblank_field(object, "label") || complete_credential
}

fn statusless_credential_positive(object: &serde_json::Map<String, Value>) -> bool {
    if !connection_known_fields_valid(object) {
        return false;
    }
    object.get("type").and_then(Value::as_str) == Some("credential")
        && nonblank_field(object, "id")
        && nonblank_field(object, "label")
        && matches!(
            object.get("method").and_then(Value::as_str),
            Some("oauth" | "key")
        )
}

fn normalized_connection_witness(connection: &Value) -> Option<Value> {
    let object = connection.as_object()?;
    let mut map = serde_json::Map::new();
    for key in [
        "type", "id", "label", "method", "name", "provider", "account",
    ] {
        if let Some(value) = object.get(key).filter(|value| !value.is_null()) {
            map.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(status) = object.get("status").and_then(Value::as_object)
        && let Some(kind) = status.get("status")
    {
        map.insert("status".to_owned(), kind.clone());
    }
    Some(Value::Object(map))
}

/// Внутренняя примета положительного свидетельства подключений: позволяет
/// заметить смену подключения при тех же моделях, не выводя метки и поля
/// подключений на провод и не выдавая их за публичный идентификатор профиля.
pub fn connection_witness(reply: &Value) -> Option<String> {
    if connection_evidence(reply) != ConnectionEvidence::Positive {
        return None;
    }
    let list = native_connections(reply)?;
    let mut normalized = Vec::with_capacity(list.len());
    for connection in list {
        normalized.push(normalized_connection_witness(connection)?);
    }
    let bytes = serde_json::to_vec(&normalized).ok()?;
    let digest = Sha256::digest(&bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    Some(text)
}

pub fn connection_evidence(reply: &Value) -> ConnectionEvidence {
    let Some(list) = native_connections(reply) else {
        return ConnectionEvidence::Ambiguous;
    };
    if list.is_empty() {
        return ConnectionEvidence::Empty;
    }
    if list.len() != 1 {
        return ConnectionEvidence::Ambiguous;
    }
    let Some(object) = list[0].as_object() else {
        return ConnectionEvidence::Ambiguous;
    };
    let Some(status) = object.get("status") else {
        return if statusless_credential_positive(object) {
            ConnectionEvidence::Positive
        } else {
            ConnectionEvidence::Ambiguous
        };
    };
    let Some(status_object) = status.as_object() else {
        return ConnectionEvidence::Ambiguous;
    };
    let Some(kind) = status_object.get("status").and_then(Value::as_str) else {
        return ConnectionEvidence::Ambiguous;
    };
    match kind {
        "connected" => {
            if explicit_connected_positive(object) {
                ConnectionEvidence::Positive
            } else {
                ConnectionEvidence::Ambiguous
            }
        }
        "needs_auth" => {
            if connection_known_fields_valid(object) {
                ConnectionEvidence::NeedsAuth
            } else {
                ConnectionEvidence::Ambiguous
            }
        }
        _ => ConnectionEvidence::Ambiguous,
    }
}

/// Пометки провайдеров каталога по ответу интеграции `opencode`.
pub fn marks(reply: &Value) -> Vec<AuthMark> {
    let mut marks: BTreeMap<&str, String> = BTreeMap::new();
    for connection in connections(reply).into_iter().flatten() {
        let Some(status) = status_of(connection) else {
            continue;
        };
        if status.get("status").and_then(Value::as_str) != Some("needs_auth") {
            continue;
        }
        let reason = if status
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| !url.is_empty())
        {
            SSO_REQUIRED
        } else {
            ""
        };
        for provider in ACCOUNT_PROVIDERS {
            marks.insert(provider, reason.to_owned());
        }
    }
    marks
        .into_iter()
        .map(|(provider, reason)| AuthMark {
            provider: provider.to_owned(),
            reason,
        })
        .collect()
}

/// Подпись подключения, к которому привязана машина: последнее подключение ответа, у
/// которого есть подпись. Пусто — OpenCode её не назвал.
pub fn connection_label(reply: &Value) -> String {
    connections(reply)
        .into_iter()
        .flatten()
        .filter_map(|connection| connection.get("label").and_then(Value::as_str))
        .rfind(|label| !label.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// Задержанные списки моделей: провайдер → причина пометки и последний хороший список.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retained {
    #[serde(default)]
    pub providers: BTreeMap<String, RetainedProvider>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedProvider {
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub models: Vec<ModelEntry>,
}

impl Retained {
    pub fn load(data_dir: &Path) -> Self {
        read_json(&data_dir.join(AUTH_FILE)).unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        if self.providers.is_empty() {
            return match std::fs::remove_file(data_dir.join(AUTH_FILE)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        write_json(&data_dir.join(AUTH_FILE), self)
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Список моделей провайдера в порядке прошлой пробы.
    pub fn models(&self, provider: &str) -> Vec<ModelEntry> {
        self.providers
            .get(provider)
            .map(|entry| entry.models.clone())
            .unwrap_or_default()
    }

    /// Запомнить хороший список провайдера; повторная проба того же списка ничего не меняет.
    pub fn remember(&mut self, provider: &str, models: Vec<ModelEntry>) {
        let entry = self.providers.entry(provider.to_owned()).or_default();
        if entry.models != models {
            entry.models = models;
        }
    }

    /// Поставить пометку провайдеру, сохранив его последний хороший список.
    pub fn mark(&mut self, provider: &str, reason: &str) {
        let entry = self.providers.entry(provider.to_owned()).or_default();
        if entry.reason != reason {
            entry.reason = reason.to_owned();
        }
    }

    pub fn clear_marks(&mut self) {
        for entry in self.providers.values_mut() {
            entry.reason.clear();
        }
    }
}

/// Путь журнала просьб о пробе.
pub fn reprobe_path(cfg: &OpenCodeConfig, data_dir: &Path) -> PathBuf {
    DataLayout::for_worker(cfg, data_dir)
        .root()
        .join(REPROBE_FILE)
}

pub fn reprobe_at(root: &Path) -> PathBuf {
    root.join(REPROBE_FILE)
}

/// Попросить повторную пробу каталога из корня данных OpenCode.
pub fn request_reprobe_at(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{}\n", uuid::Uuid::now_v7()))
}

/// Попросить повторную пробу каталога: содержимое всегда новое.
pub fn request_reprobe(cfg: &OpenCodeConfig, data_dir: &Path) -> std::io::Result<()> {
    request_reprobe_at(&reprobe_path(cfg, data_dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn integration(connections: Value) -> Value {
        json!({"data": {"id": "opencode", "connections": connections}})
    }

    #[test]
    fn a_needs_auth_connection_marks_both_account_providers() {
        let reply = integration(json!([
            {"type": "credential", "id": "credential", "label": "OpenCode", "method": "key",
             "status": {"status": "needs_auth", "message": "Reconnect"}}
        ]));
        assert!(needs_auth(&reply));
        assert_eq!(
            marks(&reply),
            [
                AuthMark {
                    provider: "opencode".into(),
                    reason: String::new()
                },
                AuthMark {
                    provider: "opencode-go".into(),
                    reason: String::new()
                },
            ]
        );
    }

    #[test]
    fn an_sso_url_is_a_sso_requirement() {
        let reply = integration(json!([
            {"type": "credential", "id": "credential", "label": "OpenCode", "method": "oauth",
             "status": {"status": "needs_auth", "message": "SSO", "url": "https://console.example/sso"}}
        ]));
        assert_eq!(marks(&reply)[0].reason, SSO_REQUIRED);
    }

    #[test]
    fn native_connection_evidence_requires_positive_nonempty_healthy_connections() {
        let healthy = integration(json!([
            {"type": "credential", "id": "cred", "label": "OpenCode", "method": "oauth",
             "status": {"status": "connected"}}
        ]));
        assert_eq!(connection_evidence(&healthy), ConnectionEvidence::Positive);
        let legacy_healthy = integration(json!([
            {"type": "credential", "id": "cred", "label": "OpenCode", "method": "oauth"}
        ]));
        assert_eq!(
            connection_evidence(&legacy_healthy),
            ConnectionEvidence::Positive
        );
        assert_eq!(
            connection_evidence(&integration(json!([]))),
            ConnectionEvidence::Empty
        );
        assert_eq!(
            connection_evidence(&integration(json!([
                {"label": "OpenCode", "status": {"status": "needs_auth"}}
            ]))),
            ConnectionEvidence::NeedsAuth
        );
        for ambiguous in [
            json!({"data": {"id": "opencode"}}),
            json!({"data": {"connections": "bad"}}),
            integration(json!([{}])),
            integration(json!([{"status": {"status": "connected"}}])),
            integration(json!(["not-an-object"])),
            integration(json!([{"label": "OpenCode", "status": "bad"}])),
            integration(json!([{"label": "OpenCode", "status": {"status": "pending"}}])),
        ] {
            assert_eq!(
                connection_evidence(&ambiguous),
                ConnectionEvidence::Ambiguous,
                "{ambiguous}"
            );
            assert_eq!(connection_witness(&ambiguous), None);
        }
        let other = integration(json!([
            {"type": "credential", "id": "other", "label": "Other", "method": "oauth"}
        ]));
        assert_eq!(connection_evidence(&other), ConnectionEvidence::Positive);
        assert_ne!(
            connection_witness(&healthy),
            connection_witness(&other),
            "changed connection evidence must alter the internal witness"
        );
        assert!(connection_witness(&healthy).is_some());
    }

    #[test]
    fn no_connection_is_a_deliberate_sign_out_not_a_loss() {
        let reply = integration(json!([]));
        assert!(!needs_auth(&reply));
        assert!(marks(&reply).is_empty());
        // Старый сервер без поля: тоже не потеря.
        assert!(marks(&json!({"data": {"id": "opencode"}})).is_empty());
    }

    #[test]
    fn a_healthy_connection_has_no_marks() {
        let reply = integration(json!([
            {"type": "credential", "id": "credential", "label": "OpenCode", "method": "oauth"}
        ]));
        assert!(!needs_auth(&reply));
        assert!(marks(&reply).is_empty());
        assert_eq!(connection_label(&reply), "OpenCode");
    }

    #[test]
    fn the_last_labelled_connection_names_the_account() {
        let reply = integration(json!([
            {"type": "credential", "id": "one", "label": "First", "method": "key"},
            {"type": "credential", "id": "two", "label": "Second", "method": "oauth"},
            {"type": "env", "name": "TOKEN"}
        ]));
        assert_eq!(connection_label(&reply), "Second");
    }

    #[test]
    fn retained_lists_roundtrip_and_marks_keep_the_models() {
        let root = tempfile::TempDir::new().unwrap();
        let entry = ModelEntry {
            id: "opencode-go/model".into(),
            title: "Model".into(),
            efforts: vec!["default".into()],
            images: None,
            context_window: None,
            free: None,
        };
        let mut retained = Retained::default();
        retained.remember("opencode-go", vec![entry.clone()]);
        retained.mark("opencode-go", "sso_required");
        retained.save(root.path()).unwrap();

        let loaded = Retained::load(root.path());
        assert_eq!(loaded.models("opencode-go"), [entry]);
        assert_eq!(loaded.providers["opencode-go"].reason, "sso_required");

        let mut cleared = loaded;
        cleared.clear_marks();
        assert_eq!(cleared.providers["opencode-go"].reason, "");
        cleared.save(root.path()).unwrap();
        // Пустой файл стирается: без пометок и списков его нет.
        cleared.providers.clear();
        cleared.save(root.path()).unwrap();
        assert!(!root.path().join(AUTH_FILE).exists());
    }

    #[test]
    fn a_reprobe_request_has_new_content_every_time() {
        let root = tempfile::TempDir::new().unwrap();
        let cfg = OpenCodeConfig::default();
        request_reprobe(&cfg, root.path()).unwrap();
        let first = std::fs::read_to_string(reprobe_path(&cfg, root.path())).unwrap();
        request_reprobe(&cfg, root.path()).unwrap();
        let second = std::fs::read_to_string(reprobe_path(&cfg, root.path())).unwrap();
        assert_ne!(first, second);
    }
    #[test]
    fn native_connection_evidence_accepts_only_unambiguous_known_positive_shapes() {
        let label_only = integration(json!([
            {"label": "OpenCode", "status": {"status": "connected"}}
        ]));
        assert_eq!(
            connection_evidence(&label_only),
            ConnectionEvidence::Positive
        );
        let complete_connected = integration(json!([
            {"type": "credential", "id": "cred", "label": "OpenCode", "method": "key",
             "status": {"status": "connected"}}
        ]));
        assert_eq!(
            connection_evidence(&complete_connected),
            ConnectionEvidence::Positive
        );
        let legacy = integration(json!([
            {"type": "credential", "id": "cred", "label": "OpenCode", "method": "oauth"}
        ]));
        assert_eq!(connection_evidence(&legacy), ConnectionEvidence::Positive);
        let renamed = integration(json!([
            {"type": "credential", "id": "cred", "label": "Other", "method": "oauth"}
        ]));
        assert_ne!(connection_witness(&legacy), connection_witness(&renamed));

        for rejected in [
            integration(json!([{"type": "unknown"}])),
            integration(json!([{"type": "unknown", "id": "x", "label": "L", "method": "oauth"}])),
            integration(json!([{"type": "env", "name": "TOKEN"}])),
            integration(
                json!([{"label": "L", "status": {"status": "connected"}, "type": "unknown"}]),
            ),
            integration(
                json!([{"type": "credential", "id": "cred", "label": "L", "method": "password"}]),
            ),
            integration(json!([{"type": "credential", "id": "cred", "label": "L"}])),
            integration(json!([{"type": "credential", "id": "", "label": "L", "method": "oauth"}])),
            integration(
                json!([{"type": "credential", "id": "id", "label": " ", "method": "oauth"}]),
            ),
            integration(json!([
                {"label": "A", "status": {"status": "connected"}},
                {"label": "B", "status": {"status": "connected"}}
            ])),
            integration(json!([
                {"label": "A", "status": {"status": "connected"}},
                {"label": "B", "status": {"status": "needs_auth"}}
            ])),
            integration(json!([{"label": "A", "status": {"status": "connected"}, "provider": 7}])),
        ] {
            assert_eq!(
                connection_evidence(&rejected),
                ConnectionEvidence::Ambiguous,
                "{rejected}"
            );
            assert_eq!(connection_witness(&rejected), None);
        }
    }

    #[test]
    fn needs_auth_stays_a_distinct_nonpositive_evidence() {
        let reply = integration(json!([
            {"type": "credential", "id": "cred", "label": "OpenCode", "method": "oauth",
             "status": {"status": "needs_auth"}}
        ]));
        assert_eq!(connection_evidence(&reply), ConnectionEvidence::NeedsAuth);
        assert_eq!(connection_witness(&reply), None);
    }
    #[test]
    fn native_connection_evidence_rejects_two_envelopes_in_either_order() {
        let connected =
            r#"[{"label":"fixture-private-connection","status":{"status":"connected"}}]"#;
        let needs_auth = r#"[{"status":{"status":"needs_auth"}}]"#;
        for raw in [
            format!(r#"{{"data":{{"connections":{connected}}},"connections":{needs_auth}}}"#),
            format!(r#"{{"connections":{connected},"data":{{"connections":{needs_auth}}}}}"#),
            format!(r#"{{"data":{{"connections":{needs_auth}}},"connections":{connected}}}"#),
            format!(r#"{{"connections":{needs_auth},"data":{{"connections":{connected}}}}}"#),
        ] {
            let reply: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                connection_evidence(&reply),
                ConnectionEvidence::Ambiguous,
                "{raw}"
            );
            assert_eq!(connection_witness(&reply), None, "{raw}");
        }
    }

    #[test]
    fn native_connection_evidence_accepts_single_nested_top_level_and_legacy_shapes() {
        let connected =
            r#"[{"label":"fixture-private-connection","status":{"status":"connected"}}]"#;
        for raw in [
            format!(r#"{{"data":{{"connections":{connected}}}}}"#),
            format!(r#"{{"connections":{connected}}}"#),
            r#"{"data":{"connections":[{"type":"credential","id":"fixture-private-credential","label":"fixture-private-connection","method":"oauth"}]}}"#.to_owned(),
        ] {
            let reply: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                connection_evidence(&reply),
                ConnectionEvidence::Positive,
                "{raw}"
            );
            assert!(connection_witness(&reply).is_some(), "{raw}");
        }
    }
}
