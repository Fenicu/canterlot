//! Живой запрос каталога исполнения у текущего app-server Codex.
//! Только просмотр: один `skills/list` с точным подтверждённым каталогом,
//! ответ — проекция `skills` в непрозрачные ключи. Файловую проверку проекции
//! делает фоновая задача, насос событий её не ждёт и не блокируется ею.
//! Никакой выбор здесь не исполняется, путь и описания наружу не идут.

use super::skills::{SkillsProjection, clean_absolute, project_skills_list};
use canterlot_proto::worker::v1::{
    RequestSessionCatalog, SessionCatalogEntry, SessionCatalogEntryKind, SessionCatalogReply,
    SessionCatalogStatus,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokio::sync::oneshot;
use tokio::time::Instant;
use uuid::Uuid;

/// Единственная подтверждённая версия живого процесса для каталога.
pub const CATALOG_VERSION: &str = "0.177.4";

/// Привязка запроса к моменту отправки: процесс, эпоха событий, тред,
/// подтверждённый каталог и оба доказательства версии. Любое расхождение
/// к моменту ответа делает его чужим, даже при возврате к прежним значениям.
#[derive(Clone, PartialEq, Eq)]
pub struct CatalogToken {
    pub process_seq: u64,
    pub epoch: u64,
    pub thread_id: String,
    pub cwd: PathBuf,
    pub probe_version: String,
    pub thread_version: String,
}

/// Запрос ушёл (или стоит отдельным исходящим сообщением) и ждёт ответ.
pub struct PendingCatalog {
    pub rpc_id: i64,
    pub request: RequestSessionCatalog,
    pub token: CatalogToken,
    pub deadline: Instant,
    pub sender: oneshot::Sender<SessionCatalogReply>,
    pub(crate) guard: std::sync::Arc<crate::adapter::SessionCatalogGuard>,
}

/// Ответ сервера получен, фоновая проекция ещё проверяет файлы.
/// `sender` забирается один раз при завершении ручки; сама задача после
/// этого остаётся отслеженной до конца, а не отцепляется в никуда.
pub struct InflightCatalog {
    pub request: RequestSessionCatalog,
    pub token: CatalogToken,
    pub deadline: Instant,
    pub sender: Option<oneshot::Sender<SessionCatalogReply>>,
    pub(crate) guard: std::sync::Arc<crate::adapter::SessionCatalogGuard>,
    pub task: tokio::task::JoinHandle<Option<SkillsProjection>>,
}

/// Канонический непустой UUID ровно в той форме, что печатает `Uuid`.
pub fn canonical_uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|parsed| parsed != Uuid::nil() && parsed.to_string() == text)
}

/// Канонический доверенный рабочий каталог из запуска. Канонизируется
/// только он — путь из ответа сервера файловыми вызовами не трогается:
/// совпадение проверяется строкой сырого ответа с этим доверенным видом.
pub fn canonical_trusted(workdir: &Path) -> Option<PathBuf> {
    let canonical = workdir.canonicalize().ok()?;
    let text = canonical.to_str()?;
    (clean_absolute(text) && canonical.is_dir()).then_some(canonical)
}

/// Фоновая проекция одного ответа; ошибки сервера сюда не доходят (`None`).
pub fn project_blocking(cwd: PathBuf, value: Option<Value>) -> Option<SkillsProjection> {
    value.map(|reply| project_skills_list(&cwd, &reply))
}

/// Готовый ответ из проекции: снимок и ключи выбора свежие и случайные,
/// пустой каталог — всё равно `Ready` с номером снимка.
pub fn reply_from_projection(
    request: RequestSessionCatalog,
    projection: &SkillsProjection,
) -> SessionCatalogReply {
    match projection {
        SkillsProjection::Unavailable => {
            crate::adapter::session_catalog_refusal(request, SessionCatalogStatus::Unavailable)
        }
        SkillsProjection::Empty => SessionCatalogReply {
            request: Some(request),
            status: SessionCatalogStatus::Ready as i32,
            snapshot_id: Uuid::now_v7().to_string(),
            entries: Vec::new(),
        },
        SkillsProjection::Names(names) => SessionCatalogReply {
            request: Some(request),
            status: SessionCatalogStatus::Ready as i32,
            snapshot_id: Uuid::now_v7().to_string(),
            entries: names
                .iter()
                .map(|name| SessionCatalogEntry {
                    selection_id: Uuid::now_v7().to_string(),
                    kind: SessionCatalogEntryKind::CodexProjectSkill as i32,
                    name: name.clone(),
                })
                .collect(),
        },
    }
}
