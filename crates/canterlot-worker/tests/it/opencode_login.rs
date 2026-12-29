#![forbid(unsafe_code)]

//! Вход в OpenCode на двойнике `fake-opencode`: настоящий процесс, HTTP и код устройства.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use canterlot_worker::{
    adapter::opencode::{
        auth_cli,
        login::{self, Login, LoginState, Started},
        replay::{Reply, Script},
    },
    config::OpenCodeConfig,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::opencode::Fake;

const WAIT: Duration = Duration::from_secs(30);
/// Срок попытки в сценарии; часы теста не читаются (храповик запрещает `SystemTime`).
const EXPIRES: u64 = 4_000_000_000_000;

fn route(script: &mut Script, method: &str, path: &str, replies: Vec<Reply>) {
    script.set_route(method, path, replies);
}

fn ok(body: Value) -> Reply {
    Reply {
        status: 200,
        body: Some(body),
        ..Default::default()
    }
}

fn no_content() -> Reply {
    Reply {
        status: 204,
        body: None,
        ..Default::default()
    }
}

fn device_attempt() -> Reply {
    // Хост в верхнем регистре: разбор приводит его к нижнему, и по нему видно, что
    // наружу уходит разобранная ссылка, а не сырая строка ответа OpenCode.
    ok(json!({"data": {
        "attemptID": "con_test",
        "url": "https://OpenCode.AI/auth/device?client_id=client&user_code=AB12-CD34",
        "instructions": "Enter code AB12-CD34",
        "mode": "auto",
        "time": {"created": 1_000, "expires": EXPIRES},
    }}))
}

fn status(state: &str, message: &str) -> Reply {
    let mut body =
        json!({"data": {"status": state, "time": {"created": 1_000, "expires": EXPIRES}}});
    if !message.is_empty() {
        body["data"]["message"] = message.into();
    }
    ok(body)
}

fn integration_with_device() -> Reply {
    ok(json!({"data": {
        "id": "opencode", "name": "OpenCode",
        "methods": [{"type": "key"}, {"type": "env"}, {"id": "device", "type": "oauth", "label": "Device"}],
        "connections": [],
    }}))
}

fn integration_before_device() -> Reply {
    ok(json!({"data": {
        "id": "opencode", "name": "OpenCode",
        "methods": [{"type": "key"}, {"type": "env"}],
        "connections": [],
    }}))
}

fn integration_connected(label: &str) -> Reply {
    ok(json!({"data": {
        "id": "opencode", "name": "OpenCode",
        "methods": [{"id": "device", "type": "oauth", "label": "Device"}],
        "connections": [{"type": "credential", "id": "cred", "label": label, "method": "oauth"}],
    }}))
}

fn script(connect: Reply, statuses: Vec<Reply>, label: &str) -> Script {
    let mut script = Script {
        version: "opencode v2.4.6".into(),
        ..Default::default()
    };
    route(
        &mut script,
        "GET",
        "/api/integration/opencode",
        vec![
            integration_before_device(),
            integration_with_device(),
            integration_connected(label),
        ],
    );
    route(
        &mut script,
        "POST",
        "/api/integration/opencode/connect/oauth",
        vec![connect],
    );
    route(
        &mut script,
        "GET",
        "/api/integration/opencode/connect/oauth/con_test",
        statuses,
    );
    route(
        &mut script,
        "DELETE",
        "/api/integration/opencode/connect/oauth/con_test",
        vec![no_content()],
    );
    script
}

fn config(fake: &Fake) -> OpenCodeConfig {
    OpenCodeConfig {
        executable: fake.exe.clone(),
        owner_config: Some(fake.dir.path().join("owner-config")),
        ..Default::default()
    }
}

/// Запустить попытку через держателя и собрать состояния до терминального.
async fn run(
    fake: &Fake,
    data_dir: &std::path::Path,
    login: Arc<Login>,
    request_id: &str,
) -> Vec<LoginState> {
    let mut connection = login.connect();
    login.request(request_id, config(fake), data_dir.to_path_buf());
    let mut states = Vec::new();
    tokio::time::timeout(WAIT, async {
        loop {
            let update = connection.recv().await.expect("update");
            let state = update.state;
            let terminal = matches!(state.state, "complete" | "failed" | "expired" | "cancelled");
            states.push(state);
            if terminal {
                return;
            }
        }
    })
    .await
    .expect("login must finish");
    states
}

/// Держатель попытки: одно поле воркера на все соединения.
fn holder() -> Arc<Login> {
    Login::new()
}

/// Последнее состояние попытки: его переотправляет новое соединение.
fn last(login: &Login) -> LoginState {
    login.connect().current.expect("final state").state
}

/// Ожидание метода `device`, `connect`, `pending` с кодом из ссылки, `complete` с
/// подписью и метка входа. `answer` не передаётся никогда.
#[tokio::test]
async fn a_login_pends_completes_and_writes_the_stamp() {
    let fake = Fake::new(script(
        device_attempt(),
        vec![status("pending", ""), status("complete", "")],
        "Owner Account",
    ));
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let states = run(&fake, root.path(), login.clone(), "request-1").await;

    assert_eq!(states[0].state, "pending");
    assert_eq!(
        states[0].url,
        "https://opencode.ai/auth/device?client_id=client&user_code=AB12-CD34"
    );
    assert_eq!(states[0].user_code, "AB12-CD34");
    let final_state = states.last().unwrap();
    assert_eq!(final_state.state, "complete");
    assert_eq!(final_state.account_label, "Owner Account");
    assert_eq!(last(&login).state, "complete");

    // Метка входа лежит в раскладке воркера: по ней каталог пойдёт в пробу заново.
    let stamp = root.path().join("opencode").join(auth_cli::STAMP);
    assert!(stamp.exists(), "stamp at {}", stamp.display());
    let content: Value = serde_json::from_str(
        fake.boot()["env"]["OPENCODE_CONFIG_CONTENT"]
            .as_str()
            .expect("login server carries the suppression layer"),
    )
    .unwrap();
    assert_eq!(
        content,
        json!({"plugins": ["-opencode.fork-notice", "-opencode.goal"]})
    );

    let requests = fake.requests();
    let connect =
        crate::opencode::find_exact(&requests, "POST", "/api/integration/opencode/connect/oauth")
            .expect("connect request");
    assert_eq!(connect["body"], json!({"methodID": "device"}));
    assert!(connect["body"].get("answer").is_none());
}

#[tokio::test]
async fn login_probe_layer_guards_cross_session_on_2_6() {
    let mut script = script(
        device_attempt(),
        vec![status("pending", ""), status("complete", "")],
        "Owner Account",
    );
    script.version = "opencode v2.6.0".into();
    let fake = Fake::new(script);
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let states = run(&fake, root.path(), login, "request-2").await;
    assert_eq!(states.last().unwrap().state, "complete");
    let content: Value = serde_json::from_str(
        fake.boot()["env"]["OPENCODE_CONFIG_CONTENT"]
            .as_str()
            .expect("login server carries the versioned layer"),
    )
    .unwrap();
    assert_eq!(
        content,
        json!({
            "plugins": [
                "-opencode.fork-notice",
                "-opencode.goal",
                "-opencode.tool.cross-session"
            ],
            "experimental": {"subagent_depth": 1}
        })
    );
}

#[tokio::test]
async fn login_probe_layer_is_absent_before_2_4_1() {
    let mut script = script(
        device_attempt(),
        vec![status("pending", ""), status("complete", "")],
        "Owner Account",
    );
    script.version = "opencode v2.1.4".into();
    let fake = Fake::new(script);
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let states = run(&fake, root.path(), login, "request-3").await;
    assert_eq!(states.last().unwrap().state, "complete");
    assert!(fake.boot()["env"].get("OPENCODE_CONFIG_CONTENT").is_none());
}

/// Доставка состояний идёт подписке соединения, а не задаче: обрыв соединения их не
/// теряет.
#[tokio::test]
async fn a_reconnect_mid_attempt_reports_the_result_on_the_new_connection() {
    let fake = Fake::new(script(
        device_attempt(),
        vec![status("pending", ""), status("complete", "")],
        "Owner Account",
    ));
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let mut first = login.connect();
    assert!(matches!(
        login.request("request-1", config(&fake), root.path().to_path_buf()),
        Started::Started
    ));
    let pending = tokio::time::timeout(WAIT, first.recv())
        .await
        .expect("pending must arrive")
        .expect("update");
    assert_eq!(pending.request_id, "request-1");
    assert_eq!(pending.state.state, "pending");
    // Обрыв управления посреди попытки: подписка пропала, задача осталась.
    drop(first);

    let mut second = login.connect();
    let current = second.current.clone().expect("re-reported state");
    assert_eq!(current.request_id, "request-1");
    assert_eq!(current.state.state, "pending");
    tokio::time::timeout(WAIT, async {
        loop {
            let update = second.recv().await.expect("update");
            if update.state.state == "complete" {
                assert_eq!(update.request_id, "request-1");
                assert_eq!(update.state.account_label, "Owner Account");
                return;
            }
        }
    })
    .await
    .expect("the success must be reported on the new connection");
}

/// Отмена гасит сервер и сообщает `cancelled`; отмена может закончиться входом, и тогда
/// сообщается `complete`.
#[tokio::test]
async fn a_cancel_reports_cancelled_and_a_cancel_that_completed_reports_complete() {
    for (statuses, expected) in [
        (
            vec![status("pending", ""), status("pending", "")],
            "cancelled",
        ),
        (vec![status("complete", "")], "complete"),
    ] {
        let fake = Fake::new(script(device_attempt(), statuses, "Owner Account"));
        let root = tempfile::TempDir::new().unwrap();
        let login = holder();
        let mut connection = login.connect();
        assert!(matches!(
            login.request("request-1", config(&fake), root.path().to_path_buf()),
            Started::Started
        ));
        // Ждём `pending`: попытка открыта, отменять есть что.
        let final_state = tokio::time::timeout(WAIT, async {
            loop {
                let update = connection.recv().await.expect("update");
                match update.state.state {
                    "pending" => assert!(login.cancel("request-1")),
                    "cancelled" | "complete" => return update.state,
                    _ => {}
                }
            }
        })
        .await
        .expect("cancel must finish");
        assert_eq!(final_state.state, expected);
        if expected == "cancelled" {
            assert_eq!(final_state.reason, "cancelled");
        } else {
            assert_eq!(final_state.account_label, "Owner Account");
        }
        let requests = fake.requests();
        assert!(
            crate::opencode::find_exact(
                &requests,
                "DELETE",
                "/api/integration/opencode/connect/oauth/con_test"
            )
            .is_some(),
            "cancel sends DELETE"
        );
    }
}

/// Отмена на этапе готовности, до `connect`: ни ссылка, ни код наружу не уходят.
#[tokio::test]
async fn a_cancel_during_readiness_publishes_no_url_or_code() {
    let mut script = Script {
        version: "opencode v2.4.6".into(),
        ..Default::default()
    };
    // Метода `device` нет: попытка стоит в готовности, пока её не отменят.
    route(
        &mut script,
        "GET",
        "/api/integration/opencode",
        vec![integration_before_device()],
    );
    route(
        &mut script,
        "POST",
        "/api/integration/opencode/connect/oauth",
        vec![device_attempt()],
    );
    let fake = Fake::new(script);
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let mut connection = login.connect();
    login.request("request-1", config(&fake), root.path().to_path_buf());
    assert!(login.cancel("request-1"));
    let mut states = Vec::new();
    tokio::time::timeout(WAIT, async {
        loop {
            let update = connection.recv().await.expect("update");
            let state = update.state;
            let terminal = matches!(state.state, "complete" | "failed" | "expired" | "cancelled");
            states.push(state);
            if terminal {
                return;
            }
        }
    })
    .await
    .expect("cancel must finish");
    assert!(
        states
            .iter()
            .all(|state| state.url.is_empty() && state.user_code.is_empty()),
        "{states:?}"
    );
    assert_eq!(last(&login).state, "cancelled");
    assert!(
        crate::opencode::find_exact(
            &fake.requests(),
            "POST",
            "/api/integration/opencode/connect/oauth"
        )
        .is_none(),
        "no connect after the owner cancelled"
    );
}

/// Соединение ушло: отправитель отмены потерян, и это отмена, а не повод крутить
/// запросы к серверу до самого срока.
#[tokio::test]
async fn a_dropped_cancel_stops_the_attempt_without_spinning() {
    let fake = Fake::new(script(
        device_attempt(),
        vec![status("pending", ""), status("pending", "")],
        "Owner Account",
    ));
    let root = tempfile::TempDir::new().unwrap();
    let (out, mut states) = mpsc::unbounded_channel();
    let (cancel, cancel_rx) = watch::channel(false);
    let task = tokio::spawn(login::run(
        config(&fake),
        root.path().to_path_buf(),
        out,
        cancel_rx,
    ));
    tokio::time::timeout(WAIT, async {
        loop {
            let state = states.recv().await.expect("state");
            if state.state == "pending" {
                return;
            }
        }
    })
    .await
    .expect("pending must arrive");
    // Соединение ушло: отправитель отмены пропал, и это отмена.
    drop(cancel);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("a dropped cancel must stop the attempt")
        .unwrap();
    let mut final_state = None;
    while let Ok(state) = states.try_recv() {
        final_state = Some(state);
    }
    assert_eq!(final_state.expect("final state").state, "cancelled");
    let polls = fake
        .requests()
        .iter()
        .filter(|request| {
            request["method"] == "GET"
                && crate::opencode::path_of(request)
                    == "/api/integration/opencode/connect/oauth/con_test"
        })
        .count();
    assert!(polls <= 2, "the attempt polled {polls} times");
}

/// Срок OpenCode: истёкшая попытка сообщается как `expired`.
#[tokio::test]
async fn an_expired_attempt_is_reported_as_expired() {
    let fake = Fake::new(script(
        device_attempt(),
        vec![status("expired", "")],
        "Owner Account",
    ));
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let states = run(&fake, root.path(), login, "request-1").await;
    assert_eq!(states.last().unwrap().state, "expired");
}

/// Ссылка не на `opencode.ai` или ручной поток — `unexpected_flow`, без опроса попытки.
#[tokio::test]
async fn a_bad_flow_fails_with_unexpected_flow() {
    for connect in [
        {
            let mut reply = device_attempt();
            reply.body.as_mut().unwrap()["data"]["url"] =
                "https://evil.example/auth?user_code=AB".into();
            reply
        },
        {
            let mut reply = device_attempt();
            reply.body.as_mut().unwrap()["data"]["mode"] = "code".into();
            reply
        },
    ] {
        let fake = Fake::new(script(
            connect,
            vec![status("complete", "")],
            "Owner Account",
        ));
        let root = tempfile::TempDir::new().unwrap();
        let login = holder();
        let states = run(&fake, root.path(), login, "request-1").await;
        let final_state = states.last().unwrap();
        assert_eq!(final_state.state, "failed");
        assert_eq!(final_state.reason, "unexpected_flow");
        assert!(
            crate::opencode::find(
                &fake.requests(),
                "GET",
                "/api/integration/opencode/connect/oauth/con_test"
            )
            .is_none(),
            "no polling after a bad flow"
        );
    }
}

/// Ссылка на страницу входа и код не попадают в журнал: в лог идут только состояние и
/// причина отказа.
#[tokio::test]
async fn the_url_and_code_never_reach_the_log() {
    let fake = Fake::new(script(
        device_attempt(),
        vec![status("pending", ""), status("complete", "")],
        "Owner Account",
    ));
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let writer = Capture(bytes.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_max_level(tracing::level_filters::LevelFilter::TRACE)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let states = run(&fake, root.path(), login, "request-1").await;
    drop(guard);
    assert_eq!(states.last().unwrap().state, "complete");
    let log = String::from_utf8_lossy(&bytes.lock().unwrap()).into_owned();
    assert!(!log.contains("AB12-CD34"), "{log}");
    assert!(!log.contains("opencode.ai/auth/device"), "{log}");
}

#[derive(Clone)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Проба каталога читает потерянный вход у самого OpenCode: помечаются оба провайдера
/// учётной записи, а ссылка SSO даёт причину `sso_required`.
#[tokio::test]
async fn the_catalog_probe_reads_needs_auth_from_the_integration() {
    for (url, expected) in [
        (None, ""),
        (Some("https://console.example/sso"), "sso_required"),
    ] {
        let mut script = Script {
            version: "opencode v2.4.6".into(),
            ..Default::default()
        };
        script.set_route(
            "GET",
            "/api/model",
            vec![ok(json!({"data": [
                {"id": "go-model", "providerID": "opencode-go", "name": "Go",
                 "variants": [], "enabled": true, "status": "active"}
            ]}))],
        );
        script.set_route(
            "POST",
            "/api/session",
            vec![ok(json!({"data": {"id": "ses_probe"}}))],
        );
        script.set_route("DELETE", "/api/session/ses_probe", vec![no_content()]);
        let mut status = json!({"status": "needs_auth", "message": "Reconnect"});
        if let Some(url) = url {
            status["url"] = url.into();
        }
        script.set_route(
            "GET",
            "/api/integration/opencode",
            vec![ok(json!({"data": {
                "id": "opencode", "name": "OpenCode",
                "methods": [{"id": "device", "type": "oauth", "label": "Device"}],
                "connections": [{"type": "credential", "id": "cred", "label": "OpenCode",
                                 "method": "oauth", "status": status}],
            }}))],
        );
        let fake = Fake::new(script);
        let data = fake.dir.path().join("data");
        let catalog = tokio::time::timeout(
            WAIT,
            canterlot_worker::adapter::opencode::discover(&config(&fake), &data),
        )
        .await
        .expect("discover must finish")
        .expect("catalog");
        fake.wait_gone().await;
        let marks: Vec<(String, String)> = catalog
            .auth_required
            .iter()
            .map(|mark| (mark.provider.clone(), mark.reason.clone()))
            .collect();
        assert_eq!(
            marks,
            [
                ("opencode".to_owned(), expected.to_owned()),
                ("opencode-go".to_owned(), expected.to_owned()),
            ]
        );
    }
}

/// Второй запрос в окне готовности, когда метода `device` ещё нет, продолжает ту же
/// попытку: второго `opencode serve` и второго потока устройств не будет.
#[tokio::test]
async fn two_requests_during_readiness_start_one_server() {
    let fake = Fake::new(script(
        device_attempt(),
        vec![status("complete", "")],
        "Owner Account",
    ));
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let mut connection = login.connect();
    assert!(matches!(
        login.request("request-1", config(&fake), root.path().to_path_buf()),
        Started::Started
    ));
    assert!(!matches!(
        login.request("request-1", config(&fake), root.path().to_path_buf()),
        Started::Started
    ));
    tokio::time::timeout(WAIT, async {
        loop {
            let update = connection.recv().await.expect("update");
            if update.state.state == "complete" {
                return;
            }
        }
    })
    .await
    .expect("the one attempt must finish");
    fake.wait_gone().await;
    let boots = fake
        .entries()
        .iter()
        .filter(|entry| entry["boot"] == true)
        .count();
    assert_eq!(boots, 1, "one opencode serve for two requests");
}

/// Запрос с другим идентификатором отменяет идущую попытку: сервер один.
#[tokio::test]
async fn a_new_request_cancels_the_running_attempt() {
    let fake = Fake::new(script(
        device_attempt(),
        vec![status("complete", "")],
        "Owner Account",
    ));
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let mut connection = login.connect();
    login.request("request-1", config(&fake), root.path().to_path_buf());
    assert!(matches!(
        login.request("request-2", config(&fake), root.path().to_path_buf()),
        Started::Started
    ));
    // До первой уступки исполнителю одна задача ещё не завершена, вторая
    // ждёт её остановки. Третья не должна вытеснять уже принятую замену.
    assert!(!matches!(
        login.request("request-3", config(&fake), root.path().to_path_buf()),
        Started::Started
    ));
    tokio::time::timeout(WAIT, async {
        loop {
            let update = connection.recv().await.expect("update");
            if update.state.state == "complete" {
                assert_eq!(update.request_id, "request-2");
                return;
            }
        }
    })
    .await
    .expect("the second attempt must finish");
    fake.wait_gone().await;
    let boots = fake
        .entries()
        .iter()
        .filter(|entry| entry["boot"] == true)
        .count();
    assert_eq!(boots, 2, "each attempt opens its own server");
}

#[tokio::test]
async fn duplicate_finished_login_replays_the_result_without_another_server() {
    let fake = Fake::new(script(
        device_attempt(),
        vec![status("complete", "")],
        "Synthetic",
    ));
    let root = tempfile::TempDir::new().unwrap();
    let login = holder();
    let id = "request-1";
    let updates = run(&fake, root.path(), login.clone(), id).await;
    let result = updates.last().unwrap();
    assert_eq!(result.state, "complete");
    fake.wait_gone().await;
    let repeated = login.request(id, config(&fake), root.path().to_path_buf());
    assert!(matches!(repeated, Started::Running(Some(ref prior)) if prior == result));
    assert_eq!(last(&login), *result);
    let mut next = login.connect();
    assert!(matches!(
        login.request("request-2", config(&fake), root.path().to_path_buf()),
        Started::Started
    ));
    assert!(!login.cancel(id));
    assert!(
        matches!(login.request(id, config(&fake), root.path().to_path_buf()), Started::Running(Some(ref prior)) if prior == result)
    );
    tokio::time::timeout(WAIT, async {
        loop {
            let update = next.recv().await.unwrap();
            assert_eq!(update.request_id, "request-2");
            if update.state.state != "pending" {
                assert_eq!(update.state.state, "complete");
                break;
            }
        }
    })
    .await
    .unwrap();
    fake.wait_gone().await;
    assert_eq!(
        fake.entries().iter().filter(|e| e["boot"] == true).count(),
        2
    );
}
