//! Захват доказательства устоявшейся границы OpenCode: отдельный путь поверх полного
//! стабильного чтения истории. Реальный путь чата здесь не меняется и лишних чтений
//! не делает: вызывающий подаёт точное тело передачи и доказательства числом, а
//! наружу выходит только типизированное отредактированное доказательство без текста.
//!
//! Вызывающий обязан сериализовать захват против передачи: между передачей и
//! чтением не должно быть смены модели, поколения или живого процесса. Свидетельства
//! эпоха/простаивание — снимок на момент вызова; статический снимок живость после
//! `await` не доказывает, поэтому вызывающий повторно подтверждает их вокруг чтения
//! и не полагается на это доказательство как на проверку живости задним числом.

use super::super::http::Http;
use super::full_history::{FullHistoryError, read_stable_full_history};
use super::prefix::{
    FullHistory, HistoryBudgets, IdleOutcome, PrefixError, RecordKind, TrustedCut,
    id_bound_digest_of, resolve_settled_cut, user_text_digest,
};
use crate::adapter::Transmission;
use crate::adapter::cli_version::{CliVersion, Triple};
use crate::adapter::opencode::input::{message_id, prompt_body};
use crate::adapter::opencode::version::parse_version;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;
use tokio::time::Instant;
use uuid::Uuid;

/// Единственная версия с положительной личностью для захвата.
pub const CAPTURE_VERSION: Triple = (2, 4, 6);

/// Доверенное свидетельство живого сервера-владельца в один момент: вызывающий
/// привязывает его к тому же процессу, поколению и версии, что и передача.
#[derive(Clone, PartialEq, Eq)]
pub struct LiveServer {
    pub session_id: String,
    pub cli_version: CliVersion,
    pub server_epoch: String,
    pub generation: u64,
}

// Отладочный вид не показывает ни сессию, ни эпоху процесса: это идентификаторы
// чужой живой инфраструктуры, а не содержимое доказательства.
impl fmt::Debug for LiveServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveServer")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Доверенное свидетельство вызывающего, что сервер-владелец в момент захвата
/// простаивает: вид чужого сервера доказательством не считается.
#[derive(Clone, PartialEq, Eq)]
pub struct OwnerIdleProof {
    pub session_id: String,
    pub server_epoch: String,
    pub generation: u64,
    pub idle: bool,
}

impl fmt::Debug for OwnerIdleProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnerIdleProof")
            .field("generation", &self.generation)
            .field("idle", &self.idle)
            .finish_non_exhaustive()
    }
}

/// Исход передачи с точки зрения доказательства: принимается только обычный
/// одиночный приём, всё остальное границу не доказывает.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransmissionOutcome {
    Accepted,
    Steered,
    Replayed,
    Retried,
    Adopted,
    Uncertain,
    Interrupted,
    Pending,
}

/// Авторитетный префикс до хода: либо доказанно пустая свежая сессия, либо
/// устоявшийся префикс с порядком и отпечатком, снятыми до передачи. Отпечаток
/// `Settled` обязан быть связан с идентификаторами источника (`id_bound_digest_of`):
/// отпечаток без идентификаторов подмена записи с тем же содержимым не замечает.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PreTurnPrefix {
    FreshEmpty,
    Settled { digest: [u8; 32], count: usize },
}

impl fmt::Debug for PreTurnPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FreshEmpty => f.write_str("PreTurnPrefix::FreshEmpty"),
            Self::Settled { count, .. } => f
                .debug_struct("PreTurnPrefix::Settled")
                .field("count", count)
                .finish_non_exhaustive(),
        }
    }
}

/// Вход захвата: точное тело, ушедшее на сервер, доверенная сессия и привязки
/// принимающего исполнения. Ничего из этого не читается из истории задним числом:
/// исполнение, каталог и хранилище называет запускающая сторона, а процесс —
/// живой сервер-владелец; история их подтвердить не может.
pub struct SettledCaptureRequest<'a> {
    pub http: &'a Http,
    pub session_id: &'a str,
    pub transmission: &'a Transmission,
    /// Точное сериализованное тело передачи из `input::prompt_body`.
    pub body: &'a Value,
    pub outcome: TransmissionOutcome,
    /// Поколение принимающего исполнения.
    pub generation: u64,
    /// Исполнение, чей ход завершается: снимок запуска, а не вывод из истории.
    pub execution_id: Uuid,
    /// Отпечаток рабочего каталога запуска и корня хранилища данных: пути
    /// доказательству не нужны, замена каталога или базы обязана не сойтись.
    pub cwd_digest: [u8; 32],
    pub store_digest: [u8; 32],
    /// Живой процесс сервера-владельца: PID и тики старта из `ServerProcess`.
    pub server_pid: u32,
    pub server_start_ticks: u64,
    pub at_transmit: LiveServer,
    pub now: LiveServer,
    pub idle_proof: OwnerIdleProof,
    pub pre_turn: PreTurnPrefix,
    /// Смена модели после передачи границу обесценивает.
    pub model_changed: bool,
    pub deadline: Instant,
    pub budgets: HistoryBudgets,
    pub page_size: usize,
}

/// Отредактированное доказательство для будущего манифеста: только отпечатки,
/// счётчики и якорь, ни текста, ни путей, ни сырого идентификатора процесса.
/// Границы `before`/`through` связаны с идентификаторами источника целиком.
#[derive(Clone, PartialEq, Eq)]
pub struct SettledEvidence {
    pub session_id: String,
    pub execution_id: Uuid,
    pub command_id: Uuid,
    pub attempt: u32,
    pub generation: u64,
    pub version: Triple,
    /// Процесс сервера-владельца, отдавший ход: статическая эпоха из захвата
    /// будущий запуск не доказывает, поэтому PID и тики идут рядом с отпечатком.
    pub server_pid: u32,
    pub server_start_ticks: u64,
    pub cwd_digest: [u8; 32],
    pub store_digest: [u8; 32],
    pub server_epoch_digest: [u8; 32],
    pub anchor_message_id: String,
    pub user_text_digest: [u8; 32],
    pub body_digest: [u8; 32],
    pub fresh_empty: bool,
    pub before_digest: [u8; 32],
    pub before_count: usize,
    pub through_digest: [u8; 32],
    pub through_count: usize,
    pub suffix_count: usize,
}

impl fmt::Debug for SettledEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettledEvidence")
            .field("version", &self.version)
            .field("attempt", &self.attempt)
            .field("generation", &self.generation)
            .field("fresh_empty", &self.fresh_empty)
            .field("before_count", &self.before_count)
            .field("through_count", &self.through_count)
            .field("suffix_count", &self.suffix_count)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    InvalidSession,
    InvalidIdentity,
    UnsupportedVersion,
    StaleEpoch,
    GenerationMismatch,
    IdleProofMismatch,
    NotAccepted,
    ModelSwitch,
    NotPlainText,
    BodyBuildFailed,
    BodyMismatch,
    History(FullHistoryError),
    Prefix(PrefixError),
    PrefixMismatch,
    PrefixNotSettled,
    LaterUser,
    FailedSuffix,
    PartialSuffix,
}

impl CaptureError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidSession => "invalid_session",
            Self::InvalidIdentity => "invalid_identity",
            Self::UnsupportedVersion => "unsupported_version",
            Self::StaleEpoch => "stale_epoch",
            Self::GenerationMismatch => "generation_mismatch",
            Self::IdleProofMismatch => "idle_proof_mismatch",
            Self::NotAccepted => "not_accepted",
            Self::ModelSwitch => "model_switch",
            Self::NotPlainText => "not_plain_text",
            Self::BodyBuildFailed => "body_build_failed",
            Self::BodyMismatch => "body_mismatch",
            Self::History(error) => match error {
                FullHistoryError::InvalidSession => "invalid_session",
                FullHistoryError::DeadlineExceeded => "deadline_exceeded",
                FullHistoryError::BudgetExceeded => "budget_exceeded",
                FullHistoryError::Http(_) => "history_http",
                FullHistoryError::Prefix(inner) => inner.code(),
            },
            Self::Prefix(error) => error.code(),
            Self::PrefixMismatch => "prefix_mismatch",
            Self::PrefixNotSettled => "prefix_not_settled",
            Self::LaterUser => "later_user",
            Self::FailedSuffix => "failed_suffix",
            Self::PartialSuffix => "partial_suffix",
        }
    }
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for CaptureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::History(error) => Some(error),
            Self::Prefix(error) => Some(error),
            _ => None,
        }
    }
}

impl From<FullHistoryError> for CaptureError {
    fn from(error: FullHistoryError) -> Self {
        Self::History(error)
    }
}

impl From<PrefixError> for CaptureError {
    fn from(error: PrefixError) -> Self {
        Self::Prefix(error)
    }
}

fn is_captured_version(version: &CliVersion) -> bool {
    matches!(version, CliVersion::Verified(_))
        && parse_version(version.label()).is_ok_and(|triple| triple == CAPTURE_VERSION)
}

fn check_live_pair(request: &SettledCaptureRequest<'_>) -> Result<(), CaptureError> {
    if !super::super::valid_session_id(request.session_id) {
        return Err(CaptureError::InvalidSession);
    }
    for live in [&request.at_transmit, &request.now] {
        if live.session_id != request.session_id {
            return Err(CaptureError::InvalidSession);
        }
        if !is_captured_version(&live.cli_version) {
            return Err(CaptureError::UnsupportedVersion);
        }
    }
    if request.at_transmit.cli_version != request.now.cli_version {
        return Err(CaptureError::UnsupportedVersion);
    }
    // Один и тот же живой процесс и поколение на передачу и на захват: эпоха
    // чужого или уже заменённого сервера границу не доказывает.
    if request.at_transmit.server_epoch.is_empty()
        || request.at_transmit.server_epoch != request.now.server_epoch
    {
        return Err(CaptureError::StaleEpoch);
    }
    if request.at_transmit.generation != request.now.generation
        || request.now.generation != request.generation
    {
        return Err(CaptureError::GenerationMismatch);
    }
    let idle = &request.idle_proof;
    if !idle.idle
        || idle.session_id != request.session_id
        || idle.server_epoch != request.now.server_epoch
        || idle.generation != request.now.generation
    {
        return Err(CaptureError::IdleProofMismatch);
    }
    Ok(())
}

/// Захват доказательства: сначала все привязки вызывающего, потом одно стабильное
/// полное чтение; частичная или неустойчивая история доказательством не становится.
pub async fn capture_settled_evidence(
    request: &SettledCaptureRequest<'_>,
) -> Result<SettledEvidence, CaptureError> {
    check_live_pair(request)?;
    // Положительные границы идентичностей манифеста проверяются до любого чтения:
    // ниль-команда, попытка вне i32 и поколение вне i64 границу не образуют.
    let transmission = request.transmission;
    if transmission.command_id.is_nil()
        || request.execution_id.is_nil()
        || request.server_pid == 0
        || request.server_start_ticks == 0
        || request.cwd_digest == [0; 32]
        || request.store_digest == [0; 32]
        || transmission.attempt == 0
        || transmission.attempt > i32::MAX as u32
        || !(1..=i64::MAX as u64).contains(&request.generation)
    {
        return Err(CaptureError::InvalidIdentity);
    }
    // Устоявшийся пустой префикс не подменяет доказанно свежую пустую сессию.
    if let PreTurnPrefix::Settled { count, .. } = request.pre_turn
        && count == 0
    {
        return Err(CaptureError::PrefixMismatch);
    }
    if request.outcome != TransmissionOutcome::Accepted {
        return Err(CaptureError::NotAccepted);
    }
    if request.model_changed {
        return Err(CaptureError::ModelSwitch);
    }
    // Обычный текст в очередь: без файлов, без смены настроек и не пустой. Тело
    // пересобирается настоящим построителем и обязано совпасть с ушедшим точно:
    // приписанная записка, преобразование или steer-вариант здесь отпадают.
    if !transmission.files.is_empty()
        || transmission.settings.is_some()
        || transmission.text.trim().is_empty()
    {
        return Err(CaptureError::NotPlainText);
    }
    let expected = prompt_body(transmission, false).map_err(|_| CaptureError::BodyBuildFailed)?;
    if *request.body != expected {
        return Err(CaptureError::BodyMismatch);
    }
    let text = expected["text"]
        .as_str()
        .ok_or(CaptureError::BodyMismatch)?;
    let anchor_id = message_id(transmission.command_id);
    let trusted = TrustedCut {
        session_id: request.session_id.to_owned(),
        command_id: transmission.command_id.to_string(),
        message_id: anchor_id.clone(),
        user_text_digest: user_text_digest(text),
    };

    let history: FullHistory = read_stable_full_history(
        request.http,
        request.session_id,
        request.deadline,
        request.budgets,
        request.page_size,
    )
    .await?;
    // Резолвер проверяет метаданные и отпечаток текста единственного якоря и то,
    // что история в целом устоялась; разновидности finish/rawFinish и неполные
    // записи уже отрезаны разбором страниц.
    let cut = resolve_settled_cut(&history, &trusted)?;
    let records = history.records();
    let prefix = &records[..cut.prefix_len()];
    // Префикс обязан быть именно тем, что вызывающий снял до передачи, либо
    // доказанно пустым; закончившийся неудачей префикс устоявшимся не считается.
    let fresh_empty = match request.pre_turn {
        PreTurnPrefix::FreshEmpty => {
            if cut.prefix_len() != 0 {
                return Err(CaptureError::PrefixMismatch);
            }
            true
        }
        PreTurnPrefix::Settled { digest, count } => {
            // Граница источника связана с идентификаторами целиком: замена записи
            // с иным native id при том же содержимом здесь обязана не сойтись.
            if count != cut.prefix_len() || digest != id_bound_digest_of(prefix) {
                return Err(CaptureError::PrefixMismatch);
            }
            if !prefix.is_empty()
                && !matches!(
                    prefix.last(),
                    Some(record)
                        if record.kind == RecordKind::Idle
                            && record.idle_outcome == Some(IdleOutcome::Succeeded)
                )
            {
                return Err(CaptureError::PrefixNotSettled);
            }
            false
        }
    };
    if cut.cut_id() != anchor_id.as_str() {
        return Err(CaptureError::PrefixMismatch);
    }
    // Суффикс — только завершённая успешная работа этого хода: ни позднего
    // пользователя, ни неудачного idle, ни оборванного ассистента.
    let suffix = &records[cut.prefix_len() + 1..];
    if suffix.iter().any(|record| record.kind == RecordKind::User) {
        return Err(CaptureError::LaterUser);
    }
    if suffix
        .iter()
        .any(|record| record.kind == RecordKind::Assistant && !record.completed)
    {
        return Err(CaptureError::PartialSuffix);
    }
    if suffix.iter().any(|record| {
        record.kind == RecordKind::Idle && record.idle_outcome != Some(IdleOutcome::Succeeded)
    }) {
        return Err(CaptureError::FailedSuffix);
    }
    if !matches!(
        suffix.last().map(|record| record.kind),
        Some(RecordKind::Idle)
    ) {
        return Err(CaptureError::PartialSuffix);
    }

    let body_bytes = serde_json::to_vec(&expected).map_err(|_| CaptureError::BodyBuildFailed)?;
    let evidence = SettledEvidence {
        session_id: request.session_id.to_owned(),
        execution_id: request.execution_id,
        command_id: transmission.command_id,
        attempt: transmission.attempt,
        generation: request.generation,
        version: CAPTURE_VERSION,
        server_pid: request.server_pid,
        server_start_ticks: request.server_start_ticks,
        cwd_digest: request.cwd_digest,
        store_digest: request.store_digest,
        server_epoch_digest: Sha256::digest(request.now.server_epoch.as_bytes()).into(),
        anchor_message_id: anchor_id,
        user_text_digest: trusted.user_text_digest,
        body_digest: Sha256::digest(&body_bytes).into(),
        fresh_empty,
        before_digest: id_bound_digest_of(prefix),
        before_count: cut.prefix_len(),
        through_digest: id_bound_digest_of(records),
        through_count: records.len(),
        suffix_count: suffix.len(),
    };
    // Срок абсолютный и для CPU-работы после чтения: хэши и сравнения не продлевают
    // доказательство за его границу.
    if Instant::now() >= request.deadline {
        return Err(CaptureError::History(FullHistoryError::DeadlineExceeded));
    }
    Ok(evidence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::SettingsChange;
    use crate::adapter::opencode::http::Http;
    use crate::adapter::opencode::input::{message_id, prompt_body, prompt_body_steer};
    use crate::adapter::opencode::reconcile::prefix::{HistoryAccumulator, PageInput, PageOrder};
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const SESSION: &str = "ses_parent";
    const SECRET_TEXT: &str = "capture-secret-text-4815";

    #[derive(Clone)]
    enum Script {
        Reply(String),
    }

    struct Mock {
        base: String,
        requests: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Mock {
        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
        fn stop(self) {
            self.task.abort();
        }
    }

    async fn start_mock(scripts: Vec<Script>) -> Mock {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let queue = Arc::new(Mutex::new(VecDeque::from(scripts)));
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                loop {
                    match stream.read(&mut byte).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            head.push(byte[0]);
                            if head.ends_with(b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let head_text = String::from_utf8_lossy(&head);
                let first_line = head_text.lines().next().unwrap_or_default().to_owned();
                recorded.lock().unwrap().push(first_line);
                let script = queue.lock().unwrap().pop_front();
                let body = match script {
                    Some(Script::Reply(body)) => body,
                    _ => r#"{"_tag":"UnknownError","message":"no script"}"#.to_owned(),
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        Mock {
            base,
            requests,
            task,
        }
    }

    fn user(session: &str, id: &str, text: &str, command: &str, created: u64) -> Value {
        json!({
            "id": id, "type": "user", "text": text, "sessionID": session,
            "time": {"created": created},
            "metadata": {"canterlot_command": command},
        })
    }

    fn assistant(session: &str, id: &str, text: &str, created: u64) -> Value {
        json!({
            "id": id, "type": "assistant", "agent": "synthetic-agent",
            "content": [{"type": "text", "text": text}], "cost": 0.001, "finish": "stop",
            "rawFinish": "stop",
            "model": {"id": "synthetic-model", "providerID": "synthetic-provider", "variant": "default"},
            "time": {"created": created, "completed": created + 2},
            "tokens": {"input": 11, "output": 7, "reasoning": 0, "cache": {"read": 0, "write": 0}},
            "sessionID": session,
        })
    }

    fn idle_rec(session: &str, id: &str, outcome: &str, created: u64) -> Value {
        let mut value = json!({
            "id": id, "type": "idle", "outcome": outcome,
            "time": {"created": created}, "sessionID": session,
        });
        if outcome == "failed" {
            value["error"] = json!({"kind": "synthetic"});
        }
        value
    }

    fn turn(session: &str, ids: &str, text: &str, command: &str, start: u64) -> Vec<Value> {
        vec![
            user(session, &format!("{ids}-user"), text, command, start),
            assistant(
                session,
                &format!("{ids}-assistant"),
                &format!("answer:{text}"),
                start + 1,
            ),
            idle_rec(session, &format!("{ids}-idle"), "succeeded", start + 3),
        ]
    }

    fn page_body(data: &[Value], next: Option<&str>) -> String {
        if data.is_empty() {
            json!({"data": [], "cursor": {"previous": null, "next": null}}).to_string()
        } else {
            let next = next.expect("nonempty page must carry next");
            json!({"data": data, "cursor": {"previous": "opaque-previous", "next": next}})
                .to_string()
        }
    }

    /// Страницы сверху вниз: настоящее чтение всегда завершается пустой страницей.
    fn scripts_for(records: &[Value], size: usize, repeats: usize) -> Vec<Script> {
        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        let mut chunks: Vec<Vec<Value>> = wire.chunks(size).map(<[Value]>::to_vec).collect();
        chunks.push(Vec::new());
        let mut out = Vec::new();
        for _ in 0..repeats {
            for (index, chunk) in chunks.iter().enumerate() {
                let next = (index + 1 < chunks.len()).then(|| format!("cursor-{index}"));
                out.push(Script::Reply(page_body(chunk, next.as_deref())));
            }
        }
        out
    }

    /// Отпечаток и длина записей как снимка до передачи.
    fn snapshot_digest(records: &[Value], session: &str) -> ([u8; 32], usize) {
        let mut accumulator =
            HistoryAccumulator::new(session, HistoryBudgets::default(), PageOrder::Ascending);
        let first: Value = serde_json::from_str(&page_body(records, Some("c0"))).unwrap();
        accumulator
            .push_page(PageInput {
                reply: &first,
                bytes: first.to_string().len(),
                requested: 100,
                using_cursor: None,
                order: PageOrder::Ascending,
            })
            .unwrap();
        let terminal: Value = serde_json::from_str(&page_body(&[], None)).unwrap();
        accumulator
            .push_page(PageInput {
                reply: &terminal,
                bytes: terminal.to_string().len(),
                requested: 100,
                using_cursor: Some("c0"),
                order: PageOrder::Ascending,
            })
            .unwrap();
        let history = accumulator.finish().unwrap();
        (
            id_bound_digest_of(history.records()),
            history.records().len(),
        )
    }

    fn cmd(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn tx(command: Uuid, text: &str) -> Transmission {
        Transmission {
            command_id: command,
            attempt: 1,
            text: text.to_owned(),
            files: Vec::new(),
            settings: None,
        }
    }

    fn live(epoch: &str, generation: u64) -> LiveServer {
        LiveServer {
            session_id: SESSION.into(),
            cli_version: CliVersion::Verified("2.4.6".into()),
            server_epoch: epoch.into(),
            generation,
        }
    }

    fn idle_proof(epoch: &str, generation: u64) -> OwnerIdleProof {
        OwnerIdleProof {
            session_id: SESSION.into(),
            server_epoch: epoch.into(),
            generation,
            idle: true,
        }
    }

    fn request<'a>(
        http: &'a Http,
        transmission: &'a Transmission,
        body: &'a Value,
        pre_turn: PreTurnPrefix,
    ) -> SettledCaptureRequest<'a> {
        SettledCaptureRequest {
            http,
            session_id: SESSION,
            transmission,
            body,
            outcome: TransmissionOutcome::Accepted,
            generation: 7,
            execution_id: Uuid::from_u128(0x5eed_0000_0000_0000_0000_0000_0000_0001),
            cwd_digest: [7; 32],
            store_digest: [9; 32],
            server_pid: 4242,
            server_start_ticks: 12345,
            at_transmit: live("epoch-1", 7),
            now: live("epoch-1", 7),
            idle_proof: idle_proof("epoch-1", 7),
            pre_turn,
            model_changed: false,
            deadline: super::super::full_history::deadline_from_now(Duration::from_secs(30)),
            budgets: HistoryBudgets::default(),
            page_size: 2,
        }
    }

    /// История: один завершённый ход до передачи и завершённый ход якоря после неё.
    fn two_turns(anchor_command: Uuid) -> (Vec<Value>, Vec<Value>) {
        let prefix = turn(SESSION, "m1", "earlier text", &cmd(1).to_string(), 10);
        let anchor_id = message_id(anchor_command);
        let mut anchor = vec![
            user(
                SESSION,
                &anchor_id,
                SECRET_TEXT,
                &anchor_command.to_string(),
                20,
            ),
            assistant(SESSION, "m2-assistant", "answer:capture", 21),
            idle_rec(SESSION, "m2-idle", "succeeded", 23),
        ];
        let mut full = prefix.clone();
        full.append(&mut anchor);
        (prefix, full)
    }

    #[tokio::test]
    async fn loopback_pagination_captures_settled_evidence_without_leaking_text() {
        let anchor_cmd = cmd(2);
        let (prefix, full) = two_turns(anchor_cmd);
        let (digest, count) = snapshot_digest(&prefix, SESSION);
        let transmission = tx(anchor_cmd, SECRET_TEXT);
        let body = prompt_body(&transmission, false).unwrap();
        let mock = start_mock(scripts_for(&full, 2, 2)).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        let evidence = capture_settled_evidence(&req).await.unwrap();
        let requests = mock.requests();
        mock.stop();
        assert_eq!(requests.len(), 8);
        assert_eq!(evidence.session_id, SESSION);
        assert_eq!(
            evidence.execution_id,
            Uuid::from_u128(0x5eed_0000_0000_0000_0000_0000_0000_0001)
        );
        assert_eq!(evidence.command_id, anchor_cmd);
        assert_eq!(evidence.attempt, 1);
        assert_eq!(evidence.generation, 7);
        assert_eq!(evidence.version, (2, 4, 6));
        assert_eq!(evidence.server_pid, 4242);
        assert_eq!(evidence.server_start_ticks, 12345);
        assert_eq!(evidence.cwd_digest, [7; 32]);
        assert_eq!(evidence.store_digest, [9; 32]);
        assert_eq!(evidence.anchor_message_id, message_id(anchor_cmd));
        assert_eq!(evidence.before_count, 3);
        assert_eq!(evidence.before_digest, digest);
        assert_eq!(evidence.through_count, 6);
        assert_eq!(evidence.suffix_count, 2);
        assert!(!evidence.fresh_empty);
        let debug = format!("{evidence:?}");
        assert!(!debug.contains(SECRET_TEXT), "{debug}");
        assert!(!debug.contains("epoch-1"), "{debug}");
        assert!(!debug.contains(SESSION), "{debug}");
        assert!(!debug.contains(&evidence.anchor_message_id), "{debug}");
    }

    #[tokio::test]
    async fn fresh_empty_capture_succeeds() {
        // Свежая пустая сессия: якорь — первая запись истории.
        let anchor_cmd = cmd(3);
        let anchor_id = message_id(anchor_cmd);
        let full = vec![
            user(
                SESSION,
                &anchor_id,
                SECRET_TEXT,
                &anchor_cmd.to_string(),
                10,
            ),
            assistant(SESSION, "f-assistant", "answer:fresh", 11),
            idle_rec(SESSION, "f-idle", "succeeded", 13),
        ];
        let transmission = tx(anchor_cmd, SECRET_TEXT);
        let body = prompt_body(&transmission, false).unwrap();
        let mock = start_mock(scripts_for(&full, 2, 2)).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let req = request(&http, &transmission, &body, PreTurnPrefix::FreshEmpty);
        let evidence = capture_settled_evidence(&req).await.unwrap();
        mock.stop();
        assert!(evidence.fresh_empty);
        assert_eq!(evidence.before_count, 0);
        assert_eq!(evidence.through_count, 3);
    }

    /// Точный повтор страниц санитизированного снимка 2.4.6 через путь захвата:
    /// якорь — третий ход, последний пользователь снимка; более ранние ходы —
    /// префикс. Префиксный отпечаток для входа выводится отдельным чтением того же
    /// снимка — это построение входа, а не сам захват; страницы в захват идут дословно.
    #[tokio::test]
    async fn real_fixture_pages_replayed_through_capture_path() {
        let raw = include_str!("fixtures/opencode-2.4.6/parent.json");
        let document: Value = serde_json::from_str(raw).unwrap();
        let fixture_session = document["session_id"].as_str().unwrap().to_owned();
        let scan = &document["scans"]["limit3_desc"];
        let pages: Vec<String> = scan["pages"]
            .as_array()
            .unwrap()
            .iter()
            .map(Value::to_string)
            .collect();
        let scripts: Vec<Script> = pages.iter().cloned().map(Script::Reply).collect();
        let mock = start_mock(scripts.clone()).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let snapshot = super::super::full_history::read_full_history(
            &http,
            &fixture_session,
            super::super::full_history::deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            3,
        )
        .await
        .unwrap();
        mock.stop();
        let (digest, count) = (id_bound_digest_of(&snapshot.records()[..6]), 6);

        let fixture_cmd = Uuid::parse_str("01900000-2210-7000-8000-000000000003").unwrap();
        let transmission = tx(fixture_cmd, "msg-THIRD");
        let body = prompt_body(&transmission, false).unwrap();
        let mut scripts = scripts.clone();
        scripts.extend(scripts.clone());
        let mock = start_mock(scripts).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.session_id = &fixture_session;
        req.page_size = 3;
        req.at_transmit.session_id = fixture_session.clone();
        req.now.session_id = fixture_session.clone();
        req.idle_proof.session_id = fixture_session.clone();
        let evidence = capture_settled_evidence(&req).await.unwrap();
        mock.stop();
        assert_eq!(evidence.before_count, 6);
        assert_eq!(evidence.before_digest, digest);
        assert_eq!(evidence.through_count, 9);
        assert_eq!(evidence.suffix_count, 2);
        assert_eq!(
            evidence.anchor_message_id,
            "msg_01900000221070008000000000000003"
        );
    }

    #[tokio::test]
    async fn pre_http_checks_reject_bad_bindings_without_any_read() {
        let anchor_cmd = cmd(2);
        let (prefix, full) = two_turns(anchor_cmd);
        let (digest, count) = snapshot_digest(&prefix, SESSION);
        let transmission = tx(anchor_cmd, SECRET_TEXT);
        let body = prompt_body(&transmission, false).unwrap();
        let mock = start_mock(scripts_for(&full, 2, 2)).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        // Версия обязана быть положительной 2.4.6 в обоих свидетельствах.
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.now.cli_version = CliVersion::Verified("2.4.1".into());
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "unsupported_version"
        );
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.at_transmit.cli_version = CliVersion::UntestedNewer("2.4.6".into());
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "unsupported_version"
        );

        // A/B/A: передача ушла B, захват смотрит глазами устаревшего A.
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.at_transmit = live("epoch-b", 7);
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "stale_epoch"
        );
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.now = live("epoch-1", 8);
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "generation_mismatch"
        );
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.idle_proof.idle = false;
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "idle_proof_mismatch"
        );
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.idle_proof.server_epoch = "epoch-other".into();
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "idle_proof_mismatch"
        );

        for outcome in [
            TransmissionOutcome::Steered,
            TransmissionOutcome::Replayed,
            TransmissionOutcome::Retried,
            TransmissionOutcome::Adopted,
            TransmissionOutcome::Uncertain,
            TransmissionOutcome::Interrupted,
            TransmissionOutcome::Pending,
        ] {
            let mut req = request(
                &http,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            );
            req.outcome = outcome;
            assert_eq!(
                capture_settled_evidence(&req).await.unwrap_err().code(),
                "not_accepted",
                "{outcome:?}"
            );
        }

        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.model_changed = true;
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "model_switch"
        );

        // Тело обязано совпасть с настоящим prompt_body побайтно по значению:
        // приписанная записка и steer-вариант не принимаются.
        let mut noted = body.clone();
        noted["text"] = json!(format!("<note/>\n\n{SECRET_TEXT}"));
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.body = &noted;
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "body_mismatch"
        );
        let steered = prompt_body_steer(&transmission, false).unwrap();
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.body = &steered;
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "body_mismatch"
        );

        // Идентичности вне положительных границ манифеста чтения не начинают.
        let nil_tx = tx(Uuid::nil(), SECRET_TEXT);
        let nil_body = prompt_body(&nil_tx, false).unwrap();
        let req = request(
            &http,
            &nil_tx,
            &nil_body,
            PreTurnPrefix::Settled { digest, count },
        );
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "invalid_identity"
        );
        let mut big_attempt = tx(anchor_cmd, SECRET_TEXT);
        big_attempt.attempt = u32::MAX;
        let req = request(
            &http,
            &big_attempt,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "invalid_identity"
        );
        for generation in [0, i64::MAX as u64 + 1] {
            let mut req = request(
                &http,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            );
            req.generation = generation;
            req.at_transmit.generation = generation;
            req.now.generation = generation;
            req.idle_proof.generation = generation;
            assert_eq!(
                capture_settled_evidence(&req).await.unwrap_err().code(),
                "invalid_identity",
                "generation {generation}"
            );
        }
        let blank = tx(anchor_cmd, "   ");
        let blank_body = prompt_body(&blank, false).unwrap();
        let req = request(
            &http,
            &blank,
            &blank_body,
            PreTurnPrefix::Settled { digest, count },
        );
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "not_plain_text"
        );
        // Устоявшийся с нулём не обходит доказанно свежую пустоту, а истёкший
        // абсолютный срок чтения не начинает.
        let req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled {
                digest: [0; 32],
                count: 0,
            },
        );
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "prefix_mismatch"
        );
        let mut req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        req.deadline = super::super::full_history::deadline_from_now(Duration::ZERO);
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "deadline_exceeded"
        );
        // Привязки запуска обязаны быть положительными все: ниль-исполнение,
        // нулевой процесс и пустой отпечаток границу не образуют.
        for spoil in [
            |req: &mut SettledCaptureRequest<'_>| req.execution_id = Uuid::nil(),
            |req: &mut SettledCaptureRequest<'_>| req.server_pid = 0,
            |req: &mut SettledCaptureRequest<'_>| req.server_start_ticks = 0,
            |req: &mut SettledCaptureRequest<'_>| req.cwd_digest = [0; 32],
            |req: &mut SettledCaptureRequest<'_>| req.store_digest = [0; 32],
        ] {
            let mut req = request(
                &http,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            );
            spoil(&mut req);
            assert_eq!(
                capture_settled_evidence(&req).await.unwrap_err().code(),
                "invalid_identity"
            );
        }

        assert!(mock.requests().is_empty());
        mock.stop();
    }

    #[tokio::test]
    async fn files_settings_and_empty_text_are_not_plain_queue() {
        let anchor_cmd = cmd(2);
        let (prefix, full) = two_turns(anchor_cmd);
        let (digest, count) = snapshot_digest(&prefix, SESSION);
        let mock = start_mock(scripts_for(&full, 2, 2)).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();

        let mut with_file = tx(anchor_cmd, SECRET_TEXT);
        with_file.files = vec![crate::adapter::LocalFile {
            path: std::path::PathBuf::from("/data/file.bin"),
            name: "file.bin".into(),
            mime: "application/octet-stream".into(),
            size: 1,
            image: false,
        }];
        let body = prompt_body(&with_file, false).unwrap();
        let req = request(
            &http,
            &with_file,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "not_plain_text"
        );

        let mut with_settings = tx(anchor_cmd, SECRET_TEXT);
        with_settings.settings = Some(SettingsChange {
            model: Some("provider/model".into()),
            ..SettingsChange::default()
        });
        let body = prompt_body(&with_settings, false).unwrap();
        let req = request(
            &http,
            &with_settings,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "not_plain_text"
        );

        let empty = tx(anchor_cmd, "");
        let body = prompt_body(&empty, false).unwrap();
        let req = request(
            &http,
            &empty,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "not_plain_text"
        );
        assert!(mock.requests().is_empty());
        mock.stop();
    }

    #[tokio::test]
    async fn malformed_and_stale_histories_fail_closed() {
        let anchor_cmd = cmd(2);
        let (prefix, full) = two_turns(anchor_cmd);
        let (digest, count) = snapshot_digest(&prefix, SESSION);
        let transmission = tx(anchor_cmd, SECRET_TEXT);
        let body = prompt_body(&transmission, false).unwrap();

        async fn attempt(
            records: &[Value],
            transmission: &Transmission,
            body: &Value,
            pre_turn: PreTurnPrefix,
        ) -> CaptureError {
            let mock = start_mock(scripts_for(records, 2, 2)).await;
            let http = Http::new(mock.base.clone(), "password".into())
                .await
                .unwrap();
            let req = request(&http, transmission, body, pre_turn);
            let error = capture_settled_evidence(&req).await.unwrap_err();
            mock.stop();
            error
        }

        // Префикс вызывающего не равен истории: счётчик и отпечаток оба проверяются.
        assert_eq!(
            attempt(
                &full,
                &transmission,
                &body,
                PreTurnPrefix::Settled {
                    digest: [0; 32],
                    count,
                },
            )
            .await
            .code(),
            "prefix_mismatch"
        );
        assert_eq!(
            attempt(
                &full,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count: 6 },
            )
            .await
            .code(),
            "prefix_mismatch"
        );
        assert_eq!(
            attempt(&full, &transmission, &body, PreTurnPrefix::FreshEmpty)
                .await
                .code(),
            "prefix_mismatch"
        );

        // Подменённый текст якоря и повтор команды с другим id.
        let mut tampered = full.clone();
        tampered[3]["text"] = json!("forged text");
        assert_eq!(
            attempt(
                &tampered,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            )
            .await
            .code(),
            "tampered_binding"
        );
        // Только идентификатор более ранней записи заменён, содержимое то же, оба
        // чтения равны между собой: идентификаторная граница обязана не сойтись.
        let mut renamed = full.clone();
        renamed[0]["id"] = json!("m1-user-renamed");
        assert_eq!(
            attempt(
                &renamed,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            )
            .await
            .code(),
            "prefix_mismatch"
        );
        let mut replayed = full.clone();
        replayed.push(user(
            SESSION,
            "msg_replay",
            SECRET_TEXT,
            &anchor_cmd.to_string(),
            30,
        ));
        replayed.push(assistant(SESSION, "r-assistant", "answer:replay", 31));
        replayed.push(idle_rec(SESSION, "r-idle", "succeeded", 33));
        assert_eq!(
            attempt(
                &replayed,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            )
            .await
            .code(),
            "ambiguous_provenance"
        );

        // Поздний пользователь после хода якоря и неудачный idle суффикса.
        let mut later = full.clone();
        later.push(user(SESSION, "late-user", "later", &cmd(9).to_string(), 40));
        later.push(assistant(SESSION, "late-assistant", "answer:later", 41));
        later.push(idle_rec(SESSION, "late-idle", "succeeded", 43));
        assert_eq!(
            attempt(
                &later,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            )
            .await
            .code(),
            "later_user"
        );
        let mut failed = full.clone();
        failed[5] = idle_rec(SESSION, "m2-idle", "failed", 23);
        assert_eq!(
            attempt(
                &failed,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            )
            .await
            .code(),
            "failed_suffix"
        );

        // Висячий ход якоря без завершения и чужой rawFinish.
        let dangling = full[..4].to_vec();
        assert_eq!(
            attempt(
                &dangling,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            )
            .await
            .code(),
            "partial_record"
        );
        let mut bad_finish = full.clone();
        bad_finish[4]["rawFinish"] = json!("length");
        assert_eq!(
            attempt(
                &bad_finish,
                &transmission,
                &body,
                PreTurnPrefix::Settled { digest, count },
            )
            .await
            .code(),
            "unsupported_record"
        );
    }

    #[tokio::test]
    async fn repeated_capture_revalidates_current_history_a_b_a() {
        let anchor_cmd = cmd(2);
        let (prefix, full) = two_turns(anchor_cmd);
        let (digest, count) = snapshot_digest(&prefix, SESSION);
        let transmission = tx(anchor_cmd, SECRET_TEXT);
        let body = prompt_body(&transmission, false).unwrap();

        // A → B: якорь присутствует, захват успешен.
        let mock = start_mock(scripts_for(&full, 2, 2)).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        capture_settled_evidence(&req).await.unwrap();
        mock.stop();

        // B → A: тот же запрос, история без якоря; кэш прошлого успеха не воскрешается.
        let mock = start_mock(scripts_for(&prefix, 2, 2)).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled { digest, count },
        );
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "cut_not_found"
        );
        mock.stop();

        // Префикс с неудачным idle до передачи устоявшимся не считается.
        let mut failed_prefix = turn(SESSION, "m1", "earlier text", &cmd(1).to_string(), 10);
        failed_prefix[2] = idle_rec(SESSION, "m1-idle", "failed", 13);
        let (bad_digest, bad_count) = snapshot_digest(&failed_prefix, SESSION);
        let mut with_anchor = failed_prefix.clone();
        with_anchor.extend(full[3..].iter().cloned());
        let mock = start_mock(scripts_for(&with_anchor, 2, 2)).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let req = request(
            &http,
            &transmission,
            &body,
            PreTurnPrefix::Settled {
                digest: bad_digest,
                count: bad_count,
            },
        );
        assert_eq!(
            capture_settled_evidence(&req).await.unwrap_err().code(),
            "prefix_not_settled"
        );
        mock.stop();
    }
}
