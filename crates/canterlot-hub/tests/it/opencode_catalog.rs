//! Настройка «Модели OpenCode» машины: HTTP владельца и отправка воркеру по настоящему
//! потоку управления.

use std::{net::SocketAddr, time::Duration};

use axum::http::Method;
use canterlot_hub::{
    config::HubTimers,
    grpc::{self, HubGrpc, PROTOCOL_VERSION},
    http::{self, AppState},
    installation,
    machines::{self, NewMachine},
    session::Registry,
    testkit::{self, TestClient, tls::test_pki},
};
use canterlot_proto::{limits::MAX_MESSAGE_BYTES, worker::v1::*};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Streaming,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

use crate::support::opencode;

const WAIT: Duration = Duration::from_secs(15);

fn code(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body).expect("json")["error"]["code"]
        .as_str()
        .expect("code")
        .to_owned()
}

#[tokio::test]
async fn the_owner_sets_reads_and_resets_the_catalog_setting() {
    let pool = testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'opencode-box')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let state = AppState::new(deps);
    let router = http::router(state.clone());
    let client = TestClient::in_process(router.clone()).as_owner();
    let anonymous = TestClient::in_process(router);
    let path = format!("/api/v1/machines/{machine}/opencode-catalog");
    let preview_path = format!("{path}/preview");
    let setting = json!({
        "providers": ["openrouter", "opencode-go", "openrouter"],
        "only_free": true,
    });

    for (method, body) in [
        (Method::GET, None),
        (Method::PUT, Some(setting.clone())),
        (Method::DELETE, None),
    ] {
        let denied = anonymous.send(method.clone(), &path, None, body).await;
        assert_ne!(denied.status.as_u16(), 200, "{method} must be refused");
    }

    let view = async || -> Value {
        let response = client.send(Method::GET, &path, None, None).await;
        assert_eq!(response.status.as_u16(), 200);
        serde_json::from_slice(&response.body).unwrap()
    };
    let offline = view().await;
    assert_eq!(offline["setting"], Value::Null);
    assert_eq!(offline["available"], false);
    assert_eq!(offline["unavailable_reason"], "machine_unavailable");

    // Старый воркер: настройка недоступна с причиной, и сохранить её нельзя.
    let mut old = state.registry.connect_for_tests(machine, &[]);
    assert_eq!(view().await["unavailable_reason"], "capability_missing");
    let refused = client
        .send(Method::PUT, &path, None, Some(setting.clone()))
        .await;
    assert_eq!(refused.status.as_u16(), 409);
    assert_eq!(code(&refused.body), "capability_missing");
    assert!(
        old.commands().try_recv().is_err(),
        "old worker gets nothing"
    );
    drop(old);

    let invalid = client
        .send(
            Method::PUT,
            &path,
            None,
            Some(json!({"providers": [], "provider_models": {"openrouter": ["*:free"]}})),
        )
        .await;
    assert_eq!(invalid.status.as_u16(), 400);

    let _worker = opencode::answering(&state.registry, machine);
    let local = view().await;
    assert_eq!(local["available"], true);
    assert_eq!(local["unavailable_reason"], Value::Null);
    assert_eq!(local["local"]["providers"], json!(["openrouter"]));
    assert_eq!(
        local["providers"][1],
        json!({"id": "openrouter", "models": 3, "free": 1})
    );
    assert_eq!(local["models"].as_array().unwrap().len(), 5);

    let preview = client
        .send(
            Method::POST,
            &preview_path,
            None,
            Some(json!({"setting": setting})),
        )
        .await;
    assert_eq!(preview.status.as_u16(), 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&preview.body).unwrap()["models"],
        json!(["openrouter/a:free"])
    );

    let saved = client.send(Method::PUT, &path, None, Some(setting)).await;
    assert_eq!(saved.status.as_u16(), 200);
    let saved: Value = serde_json::from_slice(&saved.body).unwrap();
    // Go не перечисляется, повторы убраны.
    let canonical = json!({
        "providers": ["openrouter"],
        "provider_models": {},
        "only_free": true,
        "default_model": null,
    });
    assert_eq!(saved["setting"], canonical);
    assert_eq!(saved["models"], json!(["openrouter/a:free"]));
    assert_eq!(view().await["setting"], canonical);

    let reset = client.send(Method::DELETE, &path, None, None).await;
    assert_eq!(reset.status.as_u16(), 200);
    let reset: Value = serde_json::from_slice(&reset.body).unwrap();
    assert_eq!(reset["setting"], Value::Null);
    assert_eq!(reset["models"].as_array().unwrap().len(), 5);

    let foreign = client
        .send(
            Method::GET,
            &format!("/api/v1/machines/{}/opencode-catalog", Uuid::now_v7()),
            None,
            None,
        )
        .await;
    assert_eq!(foreign.status.as_u16(), 404);
}

struct Worker {
    tx: mpsc::Sender<ControlUp>,
    stream: Streaming<ControlDown>,
}

impl Worker {
    async fn next(&mut self) -> control_down::Msg {
        timeout(WAIT, self.stream.message())
            .await
            .expect("hub message in time")
            .unwrap()
            .expect("stream open")
            .msg
            .expect("message")
    }

    /// Следующая настройка каталога; прочие сообщения пропускаются.
    async fn setting(&mut self) -> Option<OpenCodeModelFilter> {
        loop {
            if let control_down::Msg::OpencodeCatalogSetting(setting) = self.next().await {
                return setting.filter;
            }
        }
    }
}

struct Host {
    address: SocketAddr,
    ca: String,
    installation: installation::Installation,
}

impl Host {
    async fn start(pool: PgPool, directory: &std::path::Path) -> Self {
        let installation = installation::init(&pool, &directory.join("manifest"))
            .await
            .unwrap();
        let timers = HubTimers {
            handshake: Duration::from_secs(5),
            dispatch_sweep: Duration::from_millis(100),
            ..HubTimers::default()
        };
        let registry = Registry::new(timers.clone());
        let state = HubGrpc::new(pool, registry, installation, timers);
        let pki = test_pki();
        let (cert, key) = (pki.server_cert_pem.clone(), pki.server_key_pem.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // Сервер живёт, пока жива среда теста.
        tokio::spawn(async move {
            grpc::serve_with_listener(state, listener, &cert, &key, std::future::pending()).await
        });
        Self {
            address,
            ca: pki.ca_pem.clone(),
            installation,
        }
    }

    async fn connect(&self, machine: &NewMachine, optional: &[&str]) -> Worker {
        let (tx, rx) = mpsc::channel(8);
        let hello = Hello {
            installation_id: self.installation.installation_id.to_string(),
            machine_id: machine.machine_id.to_string(),
            restore_generation: self.installation.restore_generation.to_string(),
            protocol_version: PROTOCOL_VERSION,
            connection_id: Uuid::now_v7().to_string(),
            cj_journal_id: Uuid::now_v7().to_string(),
            boot_id: Uuid::now_v7().to_string(),
            stream_kind: StreamKind::Control as i32,
            optional_capabilities: optional.iter().map(|c| (*c).to_owned()).collect(),
            ..Hello::default()
        };
        tx.send(ControlUp {
            msg: Some(control_up::Msg::Hello(hello)),
        })
        .await
        .unwrap();
        let channel = Endpoint::from_shared(format!("https://{}", self.address))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(&self.ca))
                    .domain_name("localhost"),
            )
            .unwrap()
            .connect_timeout(WAIT)
            .connect()
            .await
            .unwrap();
        let mut client = worker_control_client::WorkerControlClient::new(channel)
            .max_decoding_message_size(MAX_MESSAGE_BYTES)
            .max_encoding_message_size(MAX_MESSAGE_BYTES);
        let mut request = Request::new(ReceiverStream::new(rx));
        let mut credential = format!("Bearer {}", machine.token)
            .parse::<tonic::metadata::MetadataValue<_>>()
            .unwrap();
        credential.set_sensitive(true);
        request.metadata_mut().insert("authorization", credential);
        let stream = client.control(request).await.unwrap().into_inner();
        let mut worker = Worker { tx, stream };
        assert!(matches!(
            worker.next().await,
            control_down::Msg::HelloReply(HelloReply {
                result: Some(hello_reply::Result::Accepted(_))
            })
        ));
        worker
    }
}

#[tokio::test]
async fn a_capable_worker_gets_the_setting_and_an_old_one_nothing() {
    let pool = testkit::db().await;
    let directory = tempfile::tempdir().unwrap();
    let host = Host::start(pool.clone(), directory.path()).await;
    let owner = host.installation.owner_id;
    let capable = machines::add(&pool, owner, "capable").await.unwrap();
    let old = machines::add(&pool, owner, "old").await.unwrap();
    let store = async |machine: Uuid, setting: Option<Value>| {
        let query = match &setting {
            Some(setting) => sqlx::query(
                "insert into machine_opencode_catalog(machine_id,setting) values($1,$2)
                 on conflict (machine_id) do update set setting=excluded.setting",
            )
            .bind(machine)
            .bind(setting),
            None => sqlx::query("delete from machine_opencode_catalog where machine_id=$1")
                .bind(machine),
        };
        query.execute(&pool).await.unwrap();
    };
    let setting = json!({
        "providers": ["openrouter"],
        "provider_models": {"openrouter": ["*:free"]},
        "only_free": true,
        "default_model": "openrouter/a:free",
    });
    store(old.machine_id, Some(setting.clone())).await;

    let mut worker = host.connect(&capable, &[opencode::CAPABILITY]).await;
    let mut ancient = host.connect(&old, &[]).await;
    // При подключении приходит и отсутствие настройки: воркер мог помнить прежнюю.
    assert_eq!(worker.setting().await, None);

    store(capable.machine_id, Some(setting)).await;
    let sent = worker.setting().await.expect("setting");
    assert_eq!(sent.providers, ["openrouter"]);
    assert_eq!(sent.provider_models[0].provider, "openrouter");
    assert_eq!(sent.provider_models[0].patterns, ["*:free"]);
    assert!(sent.only_free);
    assert_eq!(sent.default_model, "openrouter/a:free");

    store(capable.machine_id, None).await;
    assert_eq!(worker.setting().await, None);

    // Старому воркеру настройка не уходит: первым после пульса приходит ответ на него.
    ancient
        .tx
        .send(ControlUp {
            msg: Some(control_up::Msg::Heartbeat(Heartbeat {
                seq: 1,
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    loop {
        match ancient.next().await {
            control_down::Msg::HeartbeatAck(_) => break,
            control_down::Msg::OpencodeCatalogSetting(_) => panic!("unexpected setting"),
            _ => {}
        }
    }
}

fn opencode_report(models: &[&str]) -> MachineReport {
    let mut report = crate::support::task3::report();
    report.harnesses = vec![HarnessInfo {
        harness: "opencode".into(),
        provider: "opencode".into(),
        title: "OpenCode".into(),
        models: models
            .iter()
            .map(|id| ModelInfo {
                id: (*id).into(),
                title: (*id).into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }];
    report
}

async fn apply_opencode_report(pool: &PgPool, owner: Uuid, machine: Uuid, models: &[&str]) {
    let report = opencode_report(models);
    canterlot_hub::machine_info::apply_report(pool, owner, machine, &report, Uuid::now_v7())
        .await
        .unwrap();
}

async fn snapshot_warnings(client: &TestClient, machine: Uuid) -> Vec<String> {
    let response = client
        .send(Method::GET, "/api/v1/snapshot/machines", None, None)
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let body: Value = serde_json::from_slice(&response.body).unwrap();
    let id_text = machine.to_string();
    body["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"].as_str() == Some(id_text.as_str()))
        .map(|item| {
            item["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .map(|w| w.as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Потеря всех моделей `opencode-go/` в принятом каталоге машины даёт нейтральное
/// предупреждение в снимке; пустой список во время загрузки, первая машина без Go и
/// публичный статус на него не влияют; возврат Go снимает предупреждение.
#[tokio::test]
async fn machine_warns_after_all_opencode_go_models_disappear_from_the_accepted_catalog() {
    let pool = testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let machine = machines::add(&pool, owner, "opencode-box")
        .await
        .unwrap()
        .machine_id;
    let other = machines::add(&pool, owner, "other-box")
        .await
        .unwrap()
        .machine_id;
    let state = AppState::new(deps);
    let router = http::router(state.clone());
    let client = TestClient::in_process(router).as_owner();

    // Машина никогда не знала Go: `opencode/*` не считается.
    apply_opencode_report(&pool, owner, machine, &["opencode/zen", "openrouter/a"]).await;
    assert!(
        !snapshot_warnings(&client, machine)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );
    // Первый принятый каталог с Go запоминает его, но ещё не тревожит.
    apply_opencode_report(
        &pool,
        owner,
        machine,
        &["opencode-go/deepseek", "opencode/zen"],
    )
    .await;
    assert!(
        !snapshot_warnings(&client, machine)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );
    // Пустой список во время загрузки/выхода не доказательство потери.
    apply_opencode_report(&pool, owner, machine, &[]).await;
    assert!(
        !snapshot_warnings(&client, machine)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );
    // Все модели Go пропали, чужие семейства остались — предупреждаем.
    apply_opencode_report(&pool, owner, machine, &["opencode/zen", "openrouter/a"]).await;
    let warnings = snapshot_warnings(&client, machine).await;
    assert_eq!(
        warnings
            .iter()
            .filter(|warning| warning.as_str() == "opencode_go_missing")
            .count(),
        1,
        "{warnings:?}"
    );
    // Повтор того же отчёта не удваивает запись, а отчёт без OpenCode не стирает её.
    apply_opencode_report(&pool, owner, machine, &["opencode/zen", "openrouter/a"]).await;
    assert_eq!(
        snapshot_warnings(&client, machine)
            .await
            .iter()
            .filter(|warning| warning.as_str() == "opencode_go_missing")
            .count(),
        1
    );
    let unrelated = crate::support::task3::report();
    canterlot_hub::machine_info::apply_report(&pool, owner, machine, &unrelated, Uuid::now_v7())
        .await
        .unwrap();
    assert!(
        snapshot_warnings(&client, machine)
            .await
            .contains(&"opencode_go_missing".to_owned()),
        "a report without OpenCode does not prove recovery"
    );

    // Вторая машина независима: у неё Go на месте, предупреждения нет.
    apply_opencode_report(&pool, owner, other, &["opencode-go/keep"]).await;
    assert!(
        !snapshot_warnings(&client, other)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );
    // Возврат Go в принятом каталоге снимает предупреждение только с этой машины.
    apply_opencode_report(&pool, owner, machine, &["opencode-go/returned"]).await;
    assert!(
        !snapshot_warnings(&client, machine)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );
    // Снова пропал — снова предупреждение; и снова пустой список его не меняет.
    apply_opencode_report(&pool, owner, machine, &["opencode/zen"]).await;
    assert!(
        snapshot_warnings(&client, machine)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );
    apply_opencode_report(&pool, owner, machine, &[]).await;
    assert!(
        snapshot_warnings(&client, machine)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );
}

/// Старая установка после миграции не имеет строки состояния, но прежний принятый
/// каталог уже содержит Go: первый отчёт без Go обязан включить предупреждение.
#[tokio::test]
async fn upgrade_uses_the_previous_accepted_catalog_without_false_positives() {
    let pool = testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    let upgraded = machines::add(&pool, owner, "legacy-go")
        .await
        .unwrap()
        .machine_id;
    let never = machines::add(&pool, owner, "never-go")
        .await
        .unwrap()
        .machine_id;
    let unrelated = machines::add(&pool, owner, "unrelated-provider")
        .await
        .unwrap()
        .machine_id;
    let state = AppState::new(deps);
    let router = http::router(state.clone());
    let client = TestClient::in_process(router).as_owner();

    apply_opencode_report(&pool, owner, upgraded, &["opencode-go/old", "opencode/zen"]).await;
    // Как у существующей установки до миграции 0199: снимок харнесса есть, состояния нет.
    sqlx::query("delete from machine_catalog_state where machine_id=$1")
        .bind(upgraded)
        .execute(&pool)
        .await
        .unwrap();
    apply_opencode_report(&pool, owner, upgraded, &["opencode/zen"]).await;
    assert!(
        snapshot_warnings(&client, upgraded)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );

    apply_opencode_report(&pool, owner, never, &["opencode/zen"]).await;
    assert!(
        !snapshot_warnings(&client, never)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );

    let mut report = crate::support::task3::report();
    report.harnesses[0].harness = "codex".into();
    report.harnesses[0].provider = "codex".into();
    report.harnesses[0].models = vec![ModelInfo {
        id: "opencode-go/unrelated".into(),
        title: "unrelated".into(),
        ..Default::default()
    }];
    canterlot_hub::machine_info::apply_report(&pool, owner, unrelated, &report, Uuid::now_v7())
        .await
        .unwrap();
    apply_opencode_report(&pool, owner, unrelated, &["opencode/zen"]).await;
    assert!(
        !snapshot_warnings(&client, unrelated)
            .await
            .contains(&"opencode_go_missing".to_owned())
    );
}
