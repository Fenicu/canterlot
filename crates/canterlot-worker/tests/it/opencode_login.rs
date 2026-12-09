#![forbid(unsafe_code)]

//! Вход в OpenCode на двойнике `fake-opencode`: настоящий процесс, HTTP и код устройства.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use canterlot_worker::{
    adapter::opencode::{
        auth_cli,
        login::{self, LoginState, Snapshot, Update},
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

async fn run(
    fake: &Fake,
    data_dir: &std::path::Path,
    cancel: watch::Receiver<bool>,
    snapshot: Snapshot,
) -> Vec<LoginState> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    tokio::time::timeout(
        WAIT,
        login::run(config(fake), data_dir.to_path_buf(), snapshot, tx, cancel),
    )
    .await
    .expect("login must finish");
    let mut states = Vec::new();
    while let Ok(update) = rx.try_recv() {
        if let Update::State(state) = update {
            states.push(state);
        }
    }
    states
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
    let snapshot: Snapshot = Arc::new(Mutex::new(None));
    let (_cancel, cancel_rx) = watch::channel(false);
    let states = run(&fake, root.path(), cancel_rx, snapshot.clone()).await;

    assert_eq!(states[0].state, "pending");
    assert_eq!(
        states[0].url,
        "https://opencode.ai/auth/device?client_id=client&user_code=AB12-CD34"
    );
    assert_eq!(states[0].user_code, "AB12-CD34");
    let last = states.last().unwrap();
    assert_eq!(last.state, "complete");
    assert_eq!(last.account_label, "Owner Account");

    // Метка входа лежит в раскладке воркера: по ней каталог пойдёт в пробу заново.
    let stamp = root.path().join("opencode").join(auth_cli::STAMP);
    assert!(stamp.exists(), "stamp at {}", stamp.display());

    let requests = fake.requests();
    let connect =
        crate::opencode::find_exact(&requests, "POST", "/api/integration/opencode/connect/oauth")
            .expect("connect request");
    assert_eq!(connect["body"], json!({"methodID": "device"}));
    assert!(connect["body"].get("answer").is_none());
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
        let snapshot: Snapshot = Arc::new(Mutex::new(None));
        let (cancel, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(login::run(
            config(&fake),
            root.path().to_path_buf(),
            snapshot.clone(),
            tx,
            cancel_rx,
        ));
        // Ждём `pending`: попытка открыта, отменять есть что.
        let mut opened = false;
        while let Some(Update::State(state)) = rx.recv().await {
            if state.state == "pending" {
                opened = true;
                break;
            }
        }
        assert!(opened);
        cancel.send(true).unwrap();
        tokio::time::timeout(WAIT, task)
            .await
            .expect("cancel must finish")
            .unwrap();
        let last = snapshot.lock().unwrap().clone().expect("final state");
        assert_eq!(last.state, expected);
        if expected == "cancelled" {
            assert_eq!(last.reason, "cancelled");
        } else {
            assert_eq!(last.account_label, "Owner Account");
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
    let snapshot: Snapshot = Arc::new(Mutex::new(None));
    let (cancel, cancel_rx) = watch::channel(false);
    let (tx, mut rx) = mpsc::unbounded_channel();
    cancel.send(true).unwrap();
    tokio::time::timeout(
        WAIT,
        login::run(
            config(&fake),
            root.path().to_path_buf(),
            snapshot.clone(),
            tx,
            cancel_rx,
        ),
    )
    .await
    .expect("cancel must finish");

    let mut states = Vec::new();
    while let Ok(update) = rx.try_recv() {
        if let Update::State(state) = update {
            states.push(state);
        }
    }
    assert!(
        states
            .iter()
            .all(|state| state.url.is_empty() && state.user_code.is_empty()),
        "{states:?}"
    );
    assert_eq!(
        snapshot.lock().unwrap().as_ref().unwrap().state,
        "cancelled"
    );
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

/// Срок OpenCode: истёкшая попытка сообщается как `expired`.
#[tokio::test]
async fn an_expired_attempt_is_reported_as_expired() {
    let fake = Fake::new(script(
        device_attempt(),
        vec![status("expired", "")],
        "Owner Account",
    ));
    let root = tempfile::TempDir::new().unwrap();
    let snapshot: Snapshot = Arc::new(Mutex::new(None));
    let (_cancel, cancel_rx) = watch::channel(false);
    let states = run(&fake, root.path(), cancel_rx, snapshot).await;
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
        let snapshot: Snapshot = Arc::new(Mutex::new(None));
        let (_cancel, cancel_rx) = watch::channel(false);
        let states = run(&fake, root.path(), cancel_rx, snapshot).await;
        let last = states.last().unwrap();
        assert_eq!(last.state, "failed");
        assert_eq!(last.reason, "unexpected_flow");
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
    let snapshot: Snapshot = Arc::new(Mutex::new(None));
    let (_cancel, cancel_rx) = watch::channel(false);
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let writer = Capture(bytes.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_max_level(tracing::level_filters::LevelFilter::TRACE)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let states = run(&fake, root.path(), cancel_rx, snapshot).await;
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

/// Повторный старт отдаёт идущую попытку, а не открывает вторую.
#[test]
fn a_repeated_start_returns_the_running_attempt() {
    let snapshot: Snapshot = Arc::new(Mutex::new(Some(LoginState {
        state: "pending",
        url: "https://opencode.ai/auth/device?user_code=AB".into(),
        user_code: "AB".into(),
        expires_at_ms: 5,
        account_label: String::new(),
        reason: "",
    })));
    let running = canterlot_worker::session::running_login(Some(&snapshot)).expect("running");
    assert_eq!(running.state, "pending");
    assert_eq!(running.user_code, "AB");
    assert!(canterlot_worker::session::running_login(None).is_none());
}
