//! Полное чтение истории по HTTP для нативного ответвления: отдельный путь поверх `tail_within`.
//!
//! Источник активности здесь не выводится: вызывающий обязан отдельно подтвердить,
//! что читает именно сервер-владелец родителя, и передать это в проверку границы.

use super::super::http::{Http, HttpError};
use super::prefix::{
    FullHistory, HistoryAccumulator, HistoryBudgets, PageInput, PageOrder, PrefixError,
};
use std::{fmt, time::Duration};
use tokio::time::Instant;

#[derive(Clone, PartialEq, Eq)]
pub enum FullHistoryError {
    InvalidSession,
    DeadlineExceeded,
    BudgetExceeded,
    Http(HttpError),
    Prefix(PrefixError),
}

impl FullHistoryError {
    pub fn code(&self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::InvalidSession => "invalid_session".into(),
            Self::DeadlineExceeded => "deadline_exceeded".into(),
            Self::BudgetExceeded => "budget_exceeded".into(),
            Self::Http(HttpError::Lost) => "http_lost".into(),
            Self::Http(HttpError::TooLarge) => "http_too_large".into(),
            Self::Http(HttpError::Decode) => "http_decode".into(),
            Self::Http(HttpError::Status { .. }) => "http_status".into(),
            Self::Prefix(error) => error.code().into(),
        }
    }
}

// В ошибку доказательства не попадает ни тело ответа, ни его тег: только стабильный код.
impl fmt::Debug for FullHistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FullHistoryError({})", self.code())
    }
}

impl fmt::Display for FullHistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.code())
    }
}

impl std::error::Error for FullHistoryError {}

impl From<HttpError> for FullHistoryError {
    fn from(error: HttpError) -> Self {
        match error {
            HttpError::TooLarge => Self::BudgetExceeded,
            other => Self::Http(other),
        }
    }
}

impl From<PrefixError> for FullHistoryError {
    fn from(error: PrefixError) -> Self {
        Self::Prefix(error)
    }
}

/// Абсолютный срок общего сканирования от текущего момента.
pub fn deadline_from_now(timeout: Duration) -> Instant {
    Instant::now() + timeout
}

/// Вызывающий может только ужать бюджеты: жёсткие потолки доказательства не повышаются.
fn clamp_budgets(budgets: HistoryBudgets) -> HistoryBudgets {
    let hard = HistoryBudgets::default();
    HistoryBudgets {
        max_bytes: budgets.max_bytes.min(hard.max_bytes),
        max_items: budgets.max_items.min(hard.max_items),
        max_pages: budgets.max_pages.min(hard.max_pages),
    }
}

fn remaining(deadline: Instant) -> Result<Duration, FullHistoryError> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(FullHistoryError::DeadlineExceeded)
    } else {
        Ok(left)
    }
}

fn check_deadline(deadline: Instant) -> Result<(), FullHistoryError> {
    remaining(deadline).map(|_| ())
}

fn check_args(
    session_id: &str,
    budgets: HistoryBudgets,
    page_size: usize,
) -> Result<(), FullHistoryError> {
    if !super::super::valid_session_id(session_id) {
        return Err(FullHistoryError::InvalidSession);
    }
    if page_size == 0 || budgets.max_bytes == 0 || budgets.max_items == 0 || budgets.max_pages == 0
    {
        return Err(FullHistoryError::BudgetExceeded);
    }
    Ok(())
}

/// Точное percent-кодирование непрозрачного курсора: ни один байт значения не
/// станет разделителем query и не добавит чужой параметр.
fn encode_cursor(raw: &str) -> String {
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn next_cursor(reply: &serde_json::Value) -> Option<String> {
    reply
        .pointer("/cursor/next")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Одно полное чтение истории сверху вниз до исчерпания курсоров.
///
/// Страницы, размер страницы и общий срок не меняются по ходу чтения: отказ
/// любой страницы — отказ всего чтения, частичная история наружу не выходит.
pub async fn read_full_history(
    http: &Http,
    session_id: &str,
    deadline: Instant,
    budgets: HistoryBudgets,
    page_size: usize,
) -> Result<FullHistory, FullHistoryError> {
    let budgets = clamp_budgets(budgets);
    check_args(session_id, budgets, page_size)?;
    let mut accumulator = HistoryAccumulator::new(session_id, budgets, PageOrder::Descending);
    let mut cursor: Option<String> = None;
    let mut spent: usize = 0;
    let mut pages: usize = 0;
    loop {
        // Число страниц проверяется до отправки: лишнего GET доказательство не делает.
        if pages >= budgets.max_pages {
            return Err(FullHistoryError::BudgetExceeded);
        }
        let Some(cap) = budgets.max_bytes.checked_sub(spent).filter(|cap| *cap > 0) else {
            return Err(FullHistoryError::BudgetExceeded);
        };
        let path = match &cursor {
            Some(cursor) => format!(
                "/api/session/{session_id}/message?limit={page_size}&cursor={}",
                encode_cursor(cursor)
            ),
            None => format!("/api/session/{session_id}/message?limit={page_size}&order=desc"),
        };
        // Остаток срока считается последним перед отправкой: подготовка запрос не растягивает.
        let left = remaining(deadline)?;
        let fetched = http.get_bounded(&path, left, cap).await;
        let (reply, bytes) = match fetched {
            Ok(found) => found,
            Err(error) => {
                // Потеря на исходе общего срока — тот же срок, а не новая попытка.
                let expired = deadline.saturating_duration_since(Instant::now()).is_zero();
                let error = if error == HttpError::Lost && expired {
                    FullHistoryError::DeadlineExceeded
                } else {
                    FullHistoryError::from(error)
                };
                return Err(error);
            }
        };
        // Успех, завершившийся после срока (обмен, разбор, счётчик), успехом не выходит.
        check_deadline(deadline)?;
        pages += 1;
        spent = spent
            .checked_add(bytes)
            .ok_or(FullHistoryError::BudgetExceeded)?;
        accumulator.push_page(PageInput {
            reply: &reply,
            bytes,
            requested: page_size,
            using_cursor: cursor.as_deref(),
            order: PageOrder::Descending,
        })?;
        check_deadline(deadline)?;
        if accumulator.is_complete() {
            break;
        }
        // Накопитель уже доказал, что неполная страница обязана нести курсор.
        cursor = Some(next_cursor(&reply).ok_or(PrefixError::MissingCursor)?);
    }
    let history = accumulator.finish()?;
    check_deadline(deadline)?;
    Ok(history)
}

/// Два полных чтения под одним абсолютным сроком; возвращается первое, неизменное.
pub async fn read_stable_full_history(
    http: &Http,
    session_id: &str,
    deadline: Instant,
    budgets: HistoryBudgets,
    page_size: usize,
) -> Result<FullHistory, FullHistoryError> {
    let first = read_full_history(http, session_id, deadline, budgets, page_size).await?;
    let second = read_full_history(http, session_id, deadline, budgets, page_size).await?;
    super::prefix::assert_stable(&first, &second)?;
    check_deadline(deadline)?;
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::opencode::reconcile::prefix::{
        ForkEvidence, PrefixError, TrustedCut, user_text_digest, verify_child_prefix,
    };
    use serde_json::{Value, json};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PARENT: &str = "ses_parent";
    const CHILD: &str = "ses_child";

    #[derive(Clone)]
    enum Script {
        Reply(String),
        Hang,
        Truncated(String),
        Status(u16, Vec<(String, String)>, String),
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
                match script {
                    Some(Script::Hang) => std::future::pending::<()>().await,
                    Some(Script::Truncated(body)) => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                            body.len() + 100
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(body.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                    Some(Script::Status(status, headers, body)) => {
                        let mut reply = format!("HTTP/1.1 {status} Status\r\n");
                        for (name, value) in headers {
                            reply.push_str(&format!("{name}: {value}\r\n"));
                        }
                        reply.push_str(&format!(
                            "content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        ));
                        let _ = stream.write_all(reply.as_bytes()).await;
                    }
                    other => {
                        let body = match other {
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
                }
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
            "model": {"id": "synthetic-model", "providerID": "synthetic-provider", "variant": "default"},
            "time": {"created": created, "completed": created + 2},
            "tokens": {"input": 11, "output": 7, "reasoning": 0, "cache": {"read": 0, "write": 0}},
            "sessionID": session,
        })
    }

    fn idle(session: &str, id: &str, created: u64) -> Value {
        json!({
            "id": id, "type": "idle", "outcome": "succeeded",
            "time": {"created": created}, "sessionID": session,
        })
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
            idle(session, &format!("{ids}-idle"), start + 3),
        ]
    }

    fn three_turns(session: &str) -> Vec<Value> {
        let mut records = turn(session, "m1", "same text", "cmd-0001", 10);
        records.extend(turn(session, "m2", "same text", "cmd-0002", 20));
        records.extend(turn(session, "m3", "third text", "cmd-0003", 30));
        records
    }

    fn page_body(data: &[Value], next: Option<&str>) -> String {
        if data.is_empty() {
            // Терминатор по протоколу 2.4.6: пустая страница и оба значения null.
            json!({"data": [], "cursor": {"previous": null, "next": null}}).to_string()
        } else {
            let next = next.expect("nonempty page must carry next");
            json!({"data": data, "cursor": {"previous": "opaque-previous", "next": next}})
                .to_string()
        }
    }

    /// Страницы сверху вниз и обязательная завершающая пустая страница.
    fn desc_scripts(records: &[Value], size: usize, cursors: &[&str]) -> Vec<Script> {
        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        let mut chunks: Vec<Vec<Value>> = wire.chunks(size).map(<[Value]>::to_vec).collect();
        chunks.push(Vec::new());
        assert_eq!(chunks.len(), cursors.len() + 1);
        chunks
            .iter()
            .enumerate()
            .map(|(index, chunk)| {
                let next = (index < cursors.len()).then(|| cursors[index]);
                Script::Reply(page_body(chunk, next))
            })
            .collect()
    }

    fn percent_decode(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    fn query_params(target: &str) -> Vec<(String, String)> {
        let query = target.split('?').nth(1).unwrap_or_default();
        query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (key.to_owned(), value.to_owned())
            })
            .collect()
    }

    #[tokio::test]
    async fn desc_pages_beyond_second_idle_with_escaped_cursors_resolve_exact_cut_and_child() {
        let records = three_turns(PARENT);
        let cursors = [
            "cu rsor+0/=&?#%one",
            "cursor-1:~",
            "cursor-2",
            "cursor-3",
            "cursor-4",
        ];
        let mock = start_mock(desc_scripts(&records, 2, &cursors)).await;
        // Детская копия пишется вторым сервером ниже; здесь только родитель.
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let history = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            2,
        )
        .await
        .unwrap();
        assert!(history.settled());
        assert_eq!(history.records().len(), 9);
        assert_eq!(history.records()[0].id, "m1-user");
        assert_eq!(history.records()[8].id, "m3-idle");

        let requests = mock.requests();
        mock.stop();
        assert_eq!(requests.len(), 6);
        for request in &requests {
            assert!(
                request.starts_with("GET /api/session/ses_parent/message?"),
                "{request}"
            );
        }
        assert_eq!(
            requests[0],
            "GET /api/session/ses_parent/message?limit=2&order=desc HTTP/1.1"
        );
        assert!(
            requests[1].contains("cursor=cu%20rsor%2B0%2F%3D%26%3F%23%25one"),
            "{}",
            requests[1]
        );
        let second_target = requests[1].split(' ').nth(1).unwrap();
        let params = query_params(second_target);
        assert_eq!(params.len(), 2, "{second_target}");
        assert_eq!(percent_decode(&params[1].1), cursors[0]);
        assert!(
            requests[2].contains("cursor=cursor-1%3A~"),
            "{}",
            requests[2]
        );

        // Точная привязка: сохранённый session id + команда + отпечаток текста.
        let trusted = TrustedCut {
            session_id: PARENT.into(),
            command_id: "cmd-0003".into(),
            message_id: "m3-user".into(),
            user_text_digest: user_text_digest("third text"),
        };
        let cut = super::super::prefix::resolve_settled_cut(&history, &trusted).unwrap();
        assert_eq!(cut.prefix_len(), 6);

        // Ребёнок: те же записи префикса с переименованными id, свой session id.
        let mut child_records = records[..6].to_vec();
        for (index, record) in child_records.iter_mut().enumerate() {
            record["id"] = json!(format!("child-{index}"));
            record["sessionID"] = json!(CHILD);
        }
        let child_mock = start_mock(desc_scripts(&child_records, 100, &["c0"])).await;
        let child_http = Http::new(child_mock.base.clone(), "password".into())
            .await
            .unwrap();
        let child = read_full_history(
            &child_http,
            CHILD,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            100,
        )
        .await
        .unwrap();
        child_mock.stop();
        let evidence = ForkEvidence {
            source_session_id: PARENT.into(),
            child_session_id: CHILD.into(),
            before_id: "m3-user".into(),
        };
        let verified = verify_child_prefix(&history, &cut, &child, &evidence).unwrap();
        assert_eq!(verified.mapping.len(), 6);
        assert_eq!(verified.mapping[0], ("m1-user".into(), "child-0".into()));
    }

    #[tokio::test]
    async fn stable_read_succeeds_on_identical_scans_and_rejects_changed_second_scan() {
        let records = three_turns(PARENT);
        let mut scripts = desc_scripts(&records, 2, &["c0", "c1", "c2", "c3", "c4"]);
        scripts.extend(desc_scripts(&records, 2, &["c0", "c1", "c2", "c3", "c4"]));
        let mock = start_mock(scripts).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let history = read_stable_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            2,
        )
        .await
        .unwrap();
        assert_eq!(history.records().len(), 9);
        assert_eq!(mock.requests().len(), 12);
        mock.stop();

        let mut changed = records.clone();
        changed[1]["content"][0]["text"] = json!("changed answer");
        let mut scripts = desc_scripts(&records, 100, &["c0"]);
        scripts.extend(desc_scripts(&changed, 100, &["c0"]));
        let mock = start_mock(scripts).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let error = read_stable_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            100,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            FullHistoryError::Prefix(PrefixError::UnstableHistory)
        );
        mock.stop();
    }

    #[tokio::test]
    async fn duplicate_page_and_full_terminal_page_without_cursor_fail_closed() {
        let records = three_turns(PARENT);
        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        let first = page_body(&wire[..2], Some("c0"));
        let duplicate = page_body(&wire[..2], Some("c1"));
        let mock = start_mock(vec![Script::Reply(first), Script::Reply(duplicate)]).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            2,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::Prefix(PrefixError::DuplicateId));
        assert_eq!(mock.requests().len(), 2);
        mock.stop();

        // Полная страница без next: конец не доказан, частичная история не принимается.
        let terminal = json!({
            "data": wire[..2].to_vec(),
            "cursor": {"previous": "opaque-previous"},
        })
        .to_string();
        let mock = start_mock(vec![Script::Reply(terminal)]).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            2,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::Prefix(PrefixError::MissingCursor));
        assert_eq!(mock.requests().len(), 1);
        mock.stop();
    }

    #[tokio::test]
    async fn invalid_session_and_zero_page_size_make_no_request() {
        let mock = start_mock(vec![]).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        for bad in ["ses_bad/id?x=1", "not-nested", "ses_"] {
            let error = read_full_history(
                &http,
                bad,
                deadline_from_now(Duration::from_secs(30)),
                HistoryBudgets::default(),
                2,
            )
            .await
            .unwrap_err();
            assert_eq!(error, FullHistoryError::InvalidSession, "{bad}");
        }
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            0,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::BudgetExceeded);
        assert!(mock.requests().is_empty());
        mock.stop();
    }

    #[tokio::test]
    async fn expired_deadline_makes_no_request_and_hanging_page_times_out() {
        let records = three_turns(PARENT);
        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        let mock = start_mock(vec![]).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let error = read_stable_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::ZERO),
            HistoryBudgets::default(),
            2,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::DeadlineExceeded);
        assert!(mock.requests().is_empty());
        mock.stop();

        let first = page_body(&wire[..2], Some("c0"));
        let mock = start_mock(vec![Script::Reply(first), Script::Hang]).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_millis(300)),
            HistoryBudgets::default(),
            2,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::DeadlineExceeded);
        // Срок общий: вторая страница не получила свежего бюджета и попыток не было.
        assert_eq!(mock.requests().len(), 2);
        mock.stop();
    }

    #[tokio::test]
    async fn oversized_and_truncated_bodies_fail_without_partial_history() {
        let records = three_turns(PARENT);
        let scripts = desc_scripts(&records, 2, &["c0", "c1", "c2", "c3", "c4"]);
        let mock = start_mock(scripts).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let tight = HistoryBudgets {
            max_bytes: 32,
            ..HistoryBudgets::default()
        };
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            tight,
            2,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::BudgetExceeded);
        assert_eq!(mock.requests().len(), 1);
        mock.stop();

        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        let mock = start_mock(vec![Script::Truncated(page_body(&wire[..2], Some("c0")))]).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            2,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::Http(HttpError::Lost));
        assert_eq!(mock.requests().len(), 1);
        mock.stop();
    }

    #[tokio::test]
    async fn max_pages_one_never_dispatches_second_page() {
        let records = three_turns(PARENT);
        let scripts = desc_scripts(&records, 2, &["c0", "c1", "c2", "c3", "c4"]);
        let mock = start_mock(scripts).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let budgets = HistoryBudgets {
            max_pages: 1,
            ..HistoryBudgets::default()
        };
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            budgets,
            2,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::BudgetExceeded);
        assert_eq!(mock.requests().len(), 1);
        mock.stop();
    }

    #[tokio::test]
    async fn second_body_is_bounded_by_shrinking_remaining_bytes() {
        let records = three_turns(PARENT);
        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        let first = page_body(&wire[..2], Some("c0"));
        let second = page_body(&wire[2..4], Some("c1"));
        let budgets = HistoryBudgets {
            max_bytes: first.len() + second.len() - 1,
            ..HistoryBudgets::default()
        };
        let mock = start_mock(vec![Script::Reply(first), Script::Reply(second)]).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            budgets,
            2,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::BudgetExceeded);
        assert_eq!(mock.requests().len(), 2);
        mock.stop();
    }

    #[tokio::test]
    async fn raised_budgets_are_clamped_to_hard_ceilings() {
        let mut records = Vec::new();
        for index in 0..70u64 {
            records.extend(turn(
                PARENT,
                &format!("m{index}"),
                "text",
                &format!("cmd-{index:04}"),
                10 + index * 10,
            ));
        }
        let owned: Vec<String> = (0..210).map(|index| format!("c{index}")).collect();
        let cursors: Vec<&str> = owned.iter().map(String::as_str).collect();
        let mock = start_mock(desc_scripts(&records, 1, &cursors)).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let budgets = HistoryBudgets {
            max_bytes: usize::MAX,
            max_items: usize::MAX,
            max_pages: usize::MAX,
        };
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            budgets,
            1,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::BudgetExceeded);
        // Потолок в 64 страницы действует до отправки 65-й, несмотря на запрос вызывающего.
        assert_eq!(mock.requests().len(), 64);
        mock.stop();
    }

    #[tokio::test]
    async fn strict_json_rejects_unpaired_surrogate_but_tail_decode_repairs_it() {
        let valid = page_body(&three_turns(PARENT), Some("c0"));
        let broken = valid.replacen("\"same text\"", "\"bad \\ud83d text\"", 1);
        assert_ne!(broken, valid);
        // Обычный путь хвоста по-прежнему ремонтирует суррогат; доказательство — нет.
        let repaired = crate::adapter::opencode::http::decode_json(broken.as_bytes()).unwrap();
        assert!(repaired.to_string().contains('\u{fffd}'));

        let mock = start_mock(vec![Script::Reply(broken)]).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            100,
        )
        .await
        .unwrap_err();
        assert_eq!(error, FullHistoryError::Http(HttpError::Decode));
        assert_eq!(mock.requests().len(), 1);
        mock.stop();
    }

    #[tokio::test]
    async fn redirect_partial_and_content_range_never_prove_history() {
        let valid = page_body(&three_turns(PARENT), Some("c0"));
        let cases: Vec<(Script, u16)> = vec![
            (
                Script::Status(
                    302,
                    vec![(
                        "location".to_owned(),
                        "/api/session/ses_parent/message?limit=100".to_owned(),
                    )],
                    String::new(),
                ),
                302,
            ),
            (
                Script::Status(
                    206,
                    vec![("content-range".to_owned(), "bytes 0-10/100".to_owned())],
                    valid.clone(),
                ),
                206,
            ),
            (
                Script::Status(
                    200,
                    vec![("content-range".to_owned(), "bytes 0-10/100".to_owned())],
                    valid,
                ),
                200,
            ),
        ];
        for (script, status) in cases {
            let mock = start_mock(vec![script]).await;
            let http = Http::new(mock.base.clone(), "password".into())
                .await
                .unwrap();
            let error = read_full_history(
                &http,
                PARENT,
                deadline_from_now(Duration::from_secs(30)),
                HistoryBudgets::default(),
                100,
            )
            .await
            .unwrap_err();
            assert_eq!(
                error,
                FullHistoryError::Http(HttpError::Status {
                    status,
                    tag: "UnknownError".to_owned(),
                    locked: false,
                }),
                "status {status}"
            );
            assert_eq!(mock.requests().len(), 1, "status {status}");
            mock.stop();
        }
    }

    /// Снимки `fixtures/opencode-2.4.6`: настоящая проволочная форма 2.4.6.
    const PARENT_CAPTURE: &str = include_str!("fixtures/opencode-2.4.6/parent.json");
    const CHILD_CAPTURE: &str = include_str!("fixtures/opencode-2.4.6/child.json");

    struct Scan {
        name: String,
        limit: usize,
        pages: Vec<String>,
    }

    fn capture_scans(raw: &str) -> (String, Vec<Scan>) {
        let document: Value = serde_json::from_str(raw).unwrap();
        let session = document["session_id"].as_str().unwrap().to_owned();
        let mut scans: Vec<Scan> = document["scans"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, scan)| {
                assert_eq!(
                    scan.get("order").and_then(Value::as_str),
                    Some("desc"),
                    "{name}"
                );
                let pages = scan
                    .get("pages")
                    .and_then(Value::as_array)
                    .unwrap()
                    .iter()
                    .map(Value::to_string)
                    .collect();
                Scan {
                    name: name.clone(),
                    limit: scan.get("limit").and_then(Value::as_u64).unwrap() as usize,
                    pages,
                }
            })
            .collect();
        scans.sort_by_key(|scan| scan.limit);
        (session, scans)
    }

    fn capture_record_count(scan: &Scan) -> usize {
        scan.pages
            .iter()
            .map(|page| {
                let page: Value = serde_json::from_str(page).unwrap();
                page["data"].as_array().unwrap().len()
            })
            .sum()
    }

    /// Запросы обязаны идти ровно по выданным `next`: размер страницы не меняется,
    /// курсор передаётся непрозрачно и без лишнего кодирования.
    fn assert_capture_requests(requests: &[String], session: &str, scan: &Scan) {
        assert_eq!(requests.len(), scan.pages.len(), "{}", scan.name);
        assert_eq!(
            requests[0],
            format!(
                "GET /api/session/{session}/message?limit={}&order=desc HTTP/1.1",
                scan.limit
            ),
            "{}",
            scan.name
        );
        for (index, page) in scan.pages.iter().enumerate().skip(1) {
            let earlier: Value = serde_json::from_str(&scan.pages[index - 1]).unwrap();
            let cursor = earlier["cursor"]["next"].as_str().unwrap();
            assert!(!cursor.is_empty(), "{} page {index}", scan.name);
            assert_eq!(
                requests[index],
                format!(
                    "GET /api/session/{session}/message?limit={}&cursor={cursor} HTTP/1.1",
                    scan.limit
                ),
                "{} page {index}",
                scan.name
            );
            assert!(page.contains("\"data\""), "{} page {index}", scan.name);
        }
    }

    #[tokio::test]
    async fn real_v246_capture_reads_same_history_at_every_page_size() {
        for (label, raw) in [("parent", PARENT_CAPTURE), ("child", CHILD_CAPTURE)] {
            let (session, scans) = capture_scans(raw);
            assert_eq!(scans.len(), if label == "parent" { 5 } else { 4 });
            let mut digests = Vec::new();
            for scan in &scans {
                let scripts: Vec<Script> = scan.pages.iter().cloned().map(Script::Reply).collect();
                let mock = start_mock(scripts).await;
                let http = Http::new(mock.base.clone(), "password".into())
                    .await
                    .unwrap();
                let history = read_full_history(
                    &http,
                    &session,
                    deadline_from_now(Duration::from_secs(30)),
                    HistoryBudgets::default(),
                    scan.limit,
                )
                .await
                .unwrap_or_else(|error| panic!("{label} {}: {error}", scan.name));
                let requests = mock.requests();
                mock.stop();
                assert_capture_requests(&requests, &session, scan);
                assert!(history.settled(), "{label} {}", scan.name);
                assert_eq!(
                    history.records().len(),
                    capture_record_count(scan),
                    "{label} {}",
                    scan.name
                );
                digests.push(history.digest());
            }
            assert!(
                digests.windows(2).all(|pair| pair[0] == pair[1]),
                "{label}: {digests:?}"
            );
        }
    }

    #[tokio::test]
    async fn real_v246_capture_is_stable_double_read_at_every_page_size() {
        for (label, raw) in [("parent", PARENT_CAPTURE), ("child", CHILD_CAPTURE)] {
            let (session, scans) = capture_scans(raw);
            for scan in &scans {
                let mut scripts: Vec<Script> =
                    scan.pages.iter().cloned().map(Script::Reply).collect();
                scripts.extend(scan.pages.iter().cloned().map(Script::Reply));
                let mock = start_mock(scripts).await;
                let http = Http::new(mock.base.clone(), "password".into())
                    .await
                    .unwrap();
                let history = read_stable_full_history(
                    &http,
                    &session,
                    deadline_from_now(Duration::from_secs(30)),
                    HistoryBudgets::default(),
                    scan.limit,
                )
                .await
                .unwrap_or_else(|error| panic!("{label} {}: {error}", scan.name));
                let requests = mock.requests();
                mock.stop();
                assert_eq!(
                    requests.len(),
                    scan.pages.len() * 2,
                    "{label} {}",
                    scan.name
                );
                assert_eq!(
                    history.records().len(),
                    capture_record_count(scan),
                    "{label} {}",
                    scan.name
                );
            }
        }
    }

    #[tokio::test]
    async fn real_v246_capture_proves_child_prefix_before_second_identical_turn() {
        let (parent_session, parent_scans) = capture_scans(PARENT_CAPTURE);
        let parent_scan = parent_scans.iter().find(|scan| scan.limit == 3).unwrap();
        let scripts: Vec<Script> = parent_scan
            .pages
            .iter()
            .cloned()
            .map(Script::Reply)
            .collect();
        let mock = start_mock(scripts).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let parent = read_full_history(
            &http,
            &parent_session,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            3,
        )
        .await
        .unwrap();
        mock.stop();

        // Второй ход повторяет текст первого; границу задаёт команда и точный id.
        let trusted = TrustedCut {
            session_id: parent_session.clone(),
            command_id: "01900000-2210-7000-8000-000000000002".into(),
            message_id: "msg_01900000221070008000000000000002".into(),
            user_text_digest: user_text_digest("msg-SAME"),
        };
        let cut = super::super::prefix::resolve_settled_cut(&parent, &trusted).unwrap();
        assert_eq!(cut.prefix_len(), 3);

        let (child_session, child_scans) = capture_scans(CHILD_CAPTURE);
        let child_scan = child_scans.iter().find(|scan| scan.limit == 2).unwrap();
        let scripts: Vec<Script> = child_scan
            .pages
            .iter()
            .cloned()
            .map(Script::Reply)
            .collect();
        let mock = start_mock(scripts).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let child = read_full_history(
            &http,
            &child_session,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            2,
        )
        .await
        .unwrap();
        mock.stop();

        let evidence = ForkEvidence {
            source_session_id: parent_session,
            child_session_id: child_session,
            before_id: cut.cut_id().to_owned(),
        };
        let verified = verify_child_prefix(&parent, &cut, &child, &evidence).unwrap();
        assert_eq!(
            verified.mapping,
            vec![
                (
                    "msg_01900000221070008000000000000001".to_owned(),
                    "msg_synth0010".to_owned()
                ),
                ("msg_synth0002".to_owned(), "msg_synth0011".to_owned()),
                ("msg_synth0003".to_owned(), "msg_synth0012".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn server_error_tag_and_body_never_reach_reader_error() {
        let body = r#"{"_tag":"SecretTagFromBody","message":"secret body text"}"#;
        let mock = start_mock(vec![Script::Status(500, vec![], body.to_owned())]).await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let error = read_full_history(
            &http,
            PARENT,
            deadline_from_now(Duration::from_secs(30)),
            HistoryBudgets::default(),
            100,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "http_status");
        assert!(!format!("{error:?}").contains("SecretTagFromBody"));
        assert!(!format!("{error:?}").contains("secret body text"));
        assert!(!format!("{error}").contains("SecretTagFromBody"));
        mock.stop();
    }
}
