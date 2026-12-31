//! Локальный транспорт обслуживания установщика: доверие uid, клиент и запуск в serve.

use std::{
    fmt::Write as _,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use canterlot_hub::{
    installation,
    maintenance_transport::{MAX_REQUEST_BYTES, TRANSPORT_DIR, TRANSPORT_SOCKET, peer_uid_matches},
    testkit::{self, tls::test_pki},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::ConnectOptions as _;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    process::Command,
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(30);

fn installer_config(root: &Path) -> (PathBuf, PathBuf) {
    let store = root.join("hub-data");
    fs::create_dir_all(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o750)).unwrap();
    let attachments = store.join("attachments");
    fs::create_dir_all(&attachments).unwrap();
    fs::set_permissions(&attachments, fs::Permissions::from_mode(0o700)).unwrap();
    let config = root.join("hub.toml");
    fs::write(
        &config,
        format!(
            "[attachments]\nblob_dir = {:?}\n\n[deployment]\nkind = \"installer\"\n",
            attachments.to_string_lossy(),
        ),
    )
    .unwrap();
    (config, store)
}

fn minimal_config(root: &Path, kind: &str) -> PathBuf {
    let store = root.join("hub-data");
    fs::create_dir_all(store.join("attachments")).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o750)).unwrap();
    let config = root.join("hub.toml");
    fs::write(
        &config,
        format!(
            "[attachments]\nblob_dir = {:?}\n\n[deployment]\nkind = \"{kind}\"\n",
            store.join("attachments").to_string_lossy(),
        ),
    )
    .unwrap();
    config
}

fn create_socket(root: &Path) -> PathBuf {
    let dir = root.join("hub-data").join(TRANSPORT_DIR);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir.join(TRANSPORT_SOCKET)
}

async fn bind_fake(socket: &Path, reply: Vec<u8>) -> (JoinHandleLike, Arc<AtomicUsize>) {
    let listener = UnixListener::bind(socket).unwrap();
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600)).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let accepted = count.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            accepted.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        request.extend_from_slice(&chunk[..n]);
                        if request.len() > 512 * 1024 {
                            break;
                        }
                    }
                }
            }
            let _ = stream.write_all(&reply).await;
            let _ = stream.shutdown().await;
        }
    });
    (handle, count)
}

type JoinHandleLike = tokio::task::JoinHandle<()>;

async fn client(config: &Path, input: &[u8]) -> (i32, Vec<u8>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
        .args(["maintenance-rpc", "--config"])
        .arg(config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(input).await;
    drop(stdin);
    let output = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .expect("maintenance-rpc timed out")
        .unwrap();
    (
        output.status.code().expect("exit code"),
        output.stdout,
        String::from_utf8(output.stderr).unwrap(),
    )
}

const BUILD_A: &str = "0123456789ab1111111111111111111111111111";

fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn sample_operation() -> Value {
    json!({
        "installation_id": Uuid::from_u128(0x1111).to_string(),
        "restore_generation": Uuid::from_u128(0x2222).to_string(),
        "operation_id": Uuid::from_u128(0x3333).to_string(),
        "round": 1,
        "coordinator_id": Uuid::from_u128(0x4444).to_string(),
        "coordinator_generation": Uuid::from_u128(0x5555).to_string(),
        "carrier_id": Uuid::from_u128(0x6666).to_string(),
        "target": {"version": "1.2.3", "build_identity": BUILD_A}
    })
}

fn binding_for(operation: &Value) -> Value {
    let carrier = Uuid::parse_str(operation["carrier_id"].as_str().unwrap()).unwrap();
    let mut hasher = Sha256::new();
    hasher.update(b"canterlot-maintenance-scope-v1\n");
    hasher.update(b"carrier");
    hasher.update([0]);
    hasher.update(carrier.as_bytes());
    hasher.update(1_i64.to_be_bytes());
    hasher.update([0]);
    json!({
        "installation_id": operation["installation_id"],
        "operation_id": operation["operation_id"],
        "round": operation["round"],
        "coordinator_id": operation["coordinator_id"],
        "coordinator_generation": operation["coordinator_generation"],
        "carrier_id": operation["carrier_id"],
        "restore_generation": operation["restore_generation"],
        "members": [{"machine_id": operation["carrier_id"], "role": "carrier", "admission_generation": 1}],
        "scope_digest": hex(&hasher.finalize()),
        "target": operation["target"]
    })
}

fn pin_for(operation: &Value) -> Value {
    let attempt = Uuid::from_u128(0x7777);
    let issued = 1_700_000_000_i64;
    let notes = format!("pre-{}-{attempt}", &BUILD_A[..12]);
    json!({
        "binding": binding_for(operation),
        "attempt_id": attempt.to_string(),
        "issued_unix": issued,
        "receipt": {
            "attempt_id": attempt.to_string(),
            "snapshot_record_sha256": "a".repeat(64),
            "identity": {
                "volid": "backup/ct/101/2026-12-30T12:00:00Z",
                "notes": notes,
                "started_unix": issued,
                "verified_unix": issued + 5
            }
        }
    })
}

fn request_json(
    command: &str,
    id: Uuid,
    operation: Option<&Value>,
    expected_pin: Option<&Value>,
) -> Value {
    let mut request = json!({
        "version": 1,
        "request_id": id.to_string(),
        "command": command
    });
    if let Some(operation) = operation {
        request["operation"] = operation.clone();
    }
    if let Some(pin) = expected_pin {
        request["expected_pin"] = pin.clone();
    }
    request
}

async fn assert_rejected_reply(request: &Value, reply: &Value) {
    let root = tempfile::tempdir().unwrap();
    let (config, _store) = installer_config(root.path());
    let socket = create_socket(root.path());
    let (task, count) = bind_fake(&socket, serde_json::to_vec(reply).unwrap()).await;
    let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
    assert_eq!(code, 4, "stderr: {stderr}");
    assert!(
        stdout.is_empty(),
        "rejected reply must not be echoed: {}",
        String::from_utf8_lossy(&stdout)
    );
    assert!(stderr.contains("uncertain_delivery"), "{stderr}");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    task.abort();
    let _ = task.await;
}

async fn assert_accepted_reply(request: &Value, reply: &Value) {
    let root = tempfile::tempdir().unwrap();
    let (config, _store) = installer_config(root.path());
    let socket = create_socket(root.path());
    let (task, count) = bind_fake(&socket, serde_json::to_vec(reply).unwrap()).await;
    let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    let printed: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(&printed, reply);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn peer_uid_policy_matches_kernel_credentials() {
    let euid = rustix::process::geteuid().as_raw();
    assert!(peer_uid_matches(Some(euid), euid));
    assert!(!peer_uid_matches(Some(euid.wrapping_add(1)), euid));
    assert!(!peer_uid_matches(None, euid));
    let (left, right) = UnixStream::pair().unwrap();
    let left_cred = left.peer_cred().unwrap();
    let right_cred = right.peer_cred().unwrap();
    assert_eq!(left_cred.uid(), euid);
    assert_eq!(right_cred.uid(), euid);
    assert!(peer_uid_matches(Some(left_cred.uid()), euid));
    assert!(peer_uid_matches(Some(right_cred.uid()), euid));
}

#[tokio::test]
async fn client_reads_early_config_and_prints_only_valid_matching_replies() {
    let root = tempfile::tempdir().unwrap();
    let (config, _store) = installer_config(root.path());
    let socket = create_socket(root.path());
    let request_id = Uuid::now_v7();
    let request = json!({
        "version": 1,
        "request_id": request_id.to_string(),
        "command": "status"
    });
    let installation_id = Uuid::now_v7();
    let restore_generation = Uuid::now_v7();
    let reply = json!({
        "version": 1,
        "request_id": request_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": installation_id.to_string(),
                "restore_generation": restore_generation.to_string(),
                "maximum_round": 0,
                "active": null,
                "last_aborted": null
            }
        }
    });
    let body = serde_json::to_vec(&reply).unwrap();
    let (task, count) = bind_fake(&socket, body).await;
    let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    let printed: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(printed, reply);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn client_reports_waiting_and_refused_with_distinct_nonzero_codes() {
    let build = "0123456789ab1111111111111111111111111111";
    let operation = json!({
        "installation_id": Uuid::now_v7().to_string(),
        "restore_generation": Uuid::now_v7().to_string(),
        "operation_id": Uuid::now_v7().to_string(),
        "round": 1,
        "coordinator_id": Uuid::now_v7().to_string(),
        "coordinator_generation": Uuid::now_v7().to_string(),
        "carrier_id": Uuid::now_v7().to_string(),
        "target": {"version": "1.2.3", "build_identity": build}
    });

    let root = tempfile::tempdir().unwrap();
    let (config, _store) = installer_config(root.path());
    let socket = create_socket(root.path());
    let request_id = Uuid::now_v7();
    let request = json!({
        "version": 1,
        "request_id": request_id.to_string(),
        "command": "prepare_pbs_snapshot",
        "operation": operation
    });
    let reply = json!({
        "version": 1,
        "request_id": request_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "waiting",
            "payload": {"blockers": ["coordinator_missing_session"]}
        }
    });
    let (task, count) = bind_fake(&socket, serde_json::to_vec(&reply).unwrap()).await;
    let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(serde_json::from_slice::<Value>(&stdout).unwrap(), reply);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    task.abort();
    let _ = task.await;

    let root = tempfile::tempdir().unwrap();
    let (config, _store) = installer_config(root.path());
    let socket = create_socket(root.path());
    let request_id = Uuid::now_v7();
    let request = json!({
        "version": 1,
        "request_id": request_id.to_string(),
        "command": "status"
    });
    let reply = json!({
        "version": 1,
        "request_id": request_id.to_string(),
        "ok": false,
        "error": {"kind": "refused", "code": "coordinator_store_busy"}
    });
    let (task, count) = bind_fake(&socket, serde_json::to_vec(&reply).unwrap()).await;
    let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(serde_json::from_slice::<Value>(&stdout).unwrap(), reply);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn client_rejects_local_input_and_non_installer_before_connecting() {
    for kind in ["manual", "compose"] {
        let root = tempfile::tempdir().unwrap();
        let config = minimal_config(root.path(), kind);
        let request =
            json!({"version": 1, "request_id": Uuid::now_v7().to_string(), "command": "status"});
        let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
        assert_eq!(code, 2);
        assert!(stdout.is_empty());
        assert!(
            stderr.contains("transport_unsupported_deployment"),
            "{stderr}"
        );
    }

    let root = tempfile::tempdir().unwrap();
    let (config, _store) = installer_config(root.path());
    let oversized = vec![b' '; MAX_REQUEST_BYTES + 1];
    let cases: Vec<(&[u8], &str)> = vec![
        (br#"{"version":1,"request_id":"x","command":"status"}"#, "request_invalid"),
        (br#"{"version":1,"request_id":"00000000-0000-0000-0000-000000000000","command":"status"}"#, "request_invalid"),
        (br#"{"version":1,"request_id":"00000000-0000-0000-0000-000000000001","command":"status"}{"version":1,"request_id":"00000000-0000-0000-0000-000000000002","command":"status"}"#, "request_invalid"),
        (&oversized, "request_too_large"),
    ];
    for (input, expected) in cases {
        let (code, stdout, stderr) = client(&config, input).await;
        assert_eq!(code, 2);
        assert!(stdout.is_empty());
        assert!(
            stderr.contains(expected),
            "expected {expected}, got {stderr}"
        );
    }
    let operation = sample_operation();
    let operation_array = json!([
        operation["installation_id"],
        operation["restore_generation"],
        operation["operation_id"],
        operation["round"],
        operation["coordinator_id"],
        operation["coordinator_generation"],
        operation["carrier_id"],
        operation["target"]
    ]);
    let array_request = json!({
        "version": 1,
        "request_id": Uuid::now_v7().to_string(),
        "command": "open",
        "operation": operation_array
    });
    let bytes = array_request.to_string();
    let (code, stdout, stderr) = client(&config, bytes.as_bytes()).await;
    assert_eq!(code, 2);
    assert!(stdout.is_empty());
    assert!(stderr.contains("request_invalid"), "{stderr}");
    let mut target_array = operation;
    target_array["target"] = json!(["1.2.3", BUILD_A]);
    let array_request = json!({
        "version": 1,
        "request_id": Uuid::now_v7().to_string(),
        "command": "open",
        "operation": target_array
    });
    let bytes = array_request.to_string();
    let (code, stdout, stderr) = client(&config, bytes.as_bytes()).await;
    assert_eq!(code, 2);
    assert!(stdout.is_empty());
    assert!(stderr.contains("request_invalid"), "{stderr}");
}

#[tokio::test]
async fn client_never_retries_malformed_or_lost_replies() {
    let id = Uuid::now_v7();
    let request = json!({"version": 1, "request_id": id.to_string(), "command": "status"});
    let good_payload = json!({
        "installation_id": Uuid::now_v7().to_string(),
        "restore_generation": Uuid::now_v7().to_string(),
        "maximum_round": 0,
        "active": null,
        "last_aborted": null
    });
    let valid = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {"outcome": "status", "payload": good_payload}
    });
    let cases = vec![
        b"".to_vec(),
        br#"{"version":1,"request_id":"00000000-0000-0000-0000-000000000009","ok":true,"result":{"outcome":"status","payload":{"installation_id":"00000000-0000-0000-0000-00000000000a","restore_generation":"00000000-0000-0000-0000-00000000000b","maximum_round":0,"active":null,"last_aborted":null}}}"#.to_vec(),
        {
            let mut value = valid.clone();
            value["extra"] = json!(true);
            serde_json::to_vec(&value).unwrap()
        },
        {
            let mut value = valid.clone();
            value["result"]["payload"]["extra"] = json!(true);
            serde_json::to_vec(&value).unwrap()
        },
        serde_json::to_vec(&json!({
            "version": 1,
            "request_id": id.to_string(),
            "ok": true,
            "result": {"outcome": "pending", "payload": {"attempt_id": Uuid::now_v7().to_string()}}
        }))
        .unwrap(),
        serde_json::to_vec(&valid).unwrap()[..40].to_vec(),
        vec![b' '; 256 * 1024 + 1],
    ];
    for reply in cases {
        let root = tempfile::tempdir().unwrap();
        let (config, _store) = installer_config(root.path());
        let socket = create_socket(root.path());
        let (task, count) = bind_fake(&socket, reply).await;
        let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
        assert_eq!(code, 4, "stderr: {stderr}");
        assert!(stdout.is_empty());
        assert!(stderr.contains("uncertain_delivery"), "{stderr}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        task.abort();
        let _ = task.await;
    }
}

#[tokio::test]
async fn serve_installer_opens_transport_and_removes_socket_on_shutdown() {
    let pool = testkit::db().await;
    let root = testkit::scratch_dir().unwrap();
    let manifest = root.path().join("installation.toml");
    let installed = installation::init(&pool, &manifest).await.unwrap();
    let store = root.path().join("hub-data");
    fs::create_dir_all(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o750)).unwrap();
    let attachments = store.join("attachments");
    fs::create_dir_all(&attachments).unwrap();
    fs::set_permissions(&attachments, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        root.path().join("db.url"),
        pool.connect_options().to_url_lossy().as_str(),
    )
    .unwrap();
    let pki = test_pki();
    fs::write(root.path().join("cert.pem"), &pki.server_cert_pem).unwrap();
    fs::write(root.path().join("key.pem"), &pki.server_key_pem).unwrap();
    let config = root.path().join("hub.toml");
    let q = |path: &Path| toml::Value::String(path.to_string_lossy().into_owned()).to_string();
    fs::write(
        &config,
        format!(
            "database_url_file = {}\ngrpc_listen = \"127.0.0.1:0\"\ntls_cert = {}\ntls_key = {}\nmanifest = {}\n\n[attachments]\nblob_dir = {}\n\n[deployment]\nkind = \"installer\"\nstarted_file = {}\n\n[provider_status]\nenabled = false\n\n[updates]\ncheck = false\n",
            q(&root.path().join("db.url")),
            q(&root.path().join("cert.pem")),
            q(&root.path().join("key.pem")),
            q(&manifest),
            q(&attachments),
            q(&store.join("started-schema")),
        ),
    )
    .unwrap();
    let mut process = Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
        .args(["serve", "--config"])
        .arg(&config)
        .current_dir(root.path())
        .env_clear()
        .env("HOME", root.path())
        .env("TMPDIR", "/tmp")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = tokio::io::BufReader::new(process.stderr.take().unwrap()).lines();
    tokio::time::timeout(WAIT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("start_recorded") {
                return;
            }
        }
        panic!("hub exited before start_recorded");
    })
    .await
    .expect("hub did not start");
    let log = tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

    let request_id = Uuid::now_v7();
    let request = json!({"version": 1, "request_id": request_id.to_string(), "command": "status"});
    let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    let reply: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(reply["request_id"], json!(request_id.to_string()));
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["result"]["outcome"], json!("status"));
    assert_eq!(
        reply["result"]["payload"]["installation_id"],
        json!(installed.installation_id.to_string())
    );

    let pid = process.id().unwrap();
    let status = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let exit = tokio::time::timeout(WAIT, process.wait())
        .await
        .expect("hub did not stop")
        .unwrap();
    assert!(exit.success(), "hub exit: {exit:?}");
    log.abort();
    let _ = log.await;
    let socket = store.join(TRANSPORT_DIR).join(TRANSPORT_SOCKET);
    assert!(
        !socket.exists(),
        "transport socket must be removed on shutdown"
    );
}

#[tokio::test]
async fn serve_installer_fails_when_transport_socket_cannot_bind() {
    let pool = testkit::db().await;
    let root = testkit::scratch_dir().unwrap();
    let manifest = root.path().join("installation.toml");
    installation::init(&pool, &manifest).await.unwrap();
    let store = root.path().join("hub-data");
    fs::create_dir_all(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o750)).unwrap();
    let attachments = store.join("attachments");
    fs::create_dir_all(&attachments).unwrap();
    fs::set_permissions(&attachments, fs::Permissions::from_mode(0o700)).unwrap();
    let child = store.join(TRANSPORT_DIR);
    fs::create_dir(&child).unwrap();
    fs::set_permissions(&child, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        root.path().join("db.url"),
        pool.connect_options().to_url_lossy().as_str(),
    )
    .unwrap();
    let pki = test_pki();
    fs::write(root.path().join("cert.pem"), &pki.server_cert_pem).unwrap();
    fs::write(root.path().join("key.pem"), &pki.server_key_pem).unwrap();
    let config = root.path().join("hub.toml");
    let q = |path: &Path| toml::Value::String(path.to_string_lossy().into_owned()).to_string();
    fs::write(
        &config,
        format!(
            "database_url_file = {}\ngrpc_listen = \"127.0.0.1:0\"\ntls_cert = {}\ntls_key = {}\nmanifest = {}\n\n[attachments]\nblob_dir = {}\n\n[deployment]\nkind = \"installer\"\nstarted_file = {}\n\n[provider_status]\nenabled = false\n\n[updates]\ncheck = false\n",
            q(&root.path().join("db.url")),
            q(&root.path().join("cert.pem")),
            q(&root.path().join("key.pem")),
            q(&manifest),
            q(&attachments),
            q(&store.join("started-schema")),
        ),
    )
    .unwrap();
    let output = tokio::time::timeout(
        WAIT,
        Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
            .args(["serve", "--config"])
            .arg(&config)
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path())
            .env("TMPDIR", "/tmp")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("hub did not stop after bind failure")
    .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("transport_dir_unsafe"),
        "expected safe bind error code, got: {stderr}"
    );
    assert!(!store.join("started-schema").exists());
    assert_eq!(
        fs::metadata(&child).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[tokio::test]
async fn client_bounds_stdin_without_eof_before_any_server_request() {
    let root = tempfile::tempdir().unwrap();
    let (config, _store) = installer_config(root.path());
    let socket = create_socket(root.path());
    let (task, count) = bind_fake(&socket, Vec::new()).await;
    let request_id = Uuid::now_v7();
    let request = json!({
        "version": 1,
        "request_id": request_id.to_string(),
        "command": "status"
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
        .args(["maintenance-rpc", "--config"])
        .arg(&config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(request.to_string().as_bytes())
        .await
        .unwrap();
    let output = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .expect("client must bound an open stdin")
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("request_timeout"), "{stderr}");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    drop(stdin);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn client_rejects_internally_inconsistent_replies_without_echo() {
    let operation = sample_operation();
    let binding = binding_for(&operation);
    let pin = pin_for(&operation);
    let nil_uuid = "00000000-0000-0000-0000-000000000000";

    let id = Uuid::now_v7();
    let status_request = json!({"version": 1, "request_id": id.to_string(), "command": "status"});
    let mut wrong_installation = json!({
        "installation_id": Uuid::from_u128(0x9001).to_string(),
        "restore_generation": operation["restore_generation"],
        "maximum_round": 1,
        "active": {"binding": binding, "phase": "bound", "attempt_id": null},
        "last_aborted": null
    });
    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {"outcome": "status", "payload": wrong_installation}
    });
    assert_rejected_reply(&status_request, &reply).await;

    wrong_installation["installation_id"] = operation["installation_id"].clone();
    wrong_installation["restore_generation"] = json!(Uuid::from_u128(0x9002).to_string());
    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {"outcome": "status", "payload": wrong_installation}
    });
    assert_rejected_reply(&status_request, &reply).await;

    let mut round_operation = operation.clone();
    round_operation["round"] = json!(2);
    let round_binding = binding_for(&round_operation);
    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": operation["installation_id"],
                "restore_generation": operation["restore_generation"],
                "maximum_round": 1,
                "active": {"binding": round_binding, "phase": "bound", "attempt_id": null},
                "last_aborted": null
            }
        }
    });
    assert_rejected_reply(&status_request, &reply).await;

    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": operation["installation_id"],
                "restore_generation": operation["restore_generation"],
                "maximum_round": 1,
                "active": {"binding": binding, "phase": "pbs_verified", "attempt_id": nil_uuid},
                "last_aborted": null
            }
        }
    });
    assert_rejected_reply(&status_request, &reply).await;

    let open_id = Uuid::now_v7();
    let open_request = request_json("open", open_id, Some(&operation), None);
    let mut wrong_open_binding = binding.clone();
    wrong_open_binding["installation_id"] = json!(Uuid::from_u128(0x9003).to_string());
    let reply = json!({
        "version": 1,
        "request_id": open_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "opened",
            "payload": {
                "binding": wrong_open_binding,
                "phase": "bound",
                "attempt_id": null,
                "replayed": false
            }
        }
    });
    assert_rejected_reply(&open_request, &reply).await;

    let mut wrong_open_generation = binding.clone();
    wrong_open_generation["restore_generation"] = json!(Uuid::from_u128(0x9004).to_string());
    let reply = json!({
        "version": 1,
        "request_id": open_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "opened",
            "payload": {
                "binding": wrong_open_generation,
                "phase": "bound",
                "attempt_id": null,
                "replayed": false
            }
        }
    });
    assert_rejected_reply(&open_request, &reply).await;

    let prepare_id = Uuid::now_v7();
    let prepare_request = request_json("prepare_pbs_snapshot", prepare_id, Some(&operation), None);
    let reply = json!({
        "version": 1,
        "request_id": prepare_id.to_string(),
        "ok": true,
        "result": {"outcome": "pending", "payload": {"attempt_id": nil_uuid}}
    });
    assert_rejected_reply(&prepare_request, &reply).await;
    let reply = json!({
        "version": 1,
        "request_id": prepare_id.to_string(),
        "ok": true,
        "result": {"outcome": "pending", "payload": {}}
    });
    assert_rejected_reply(&prepare_request, &reply).await;

    let verify_id = Uuid::now_v7();
    let verify_request = request_json(
        "verify_pbs_continuity",
        verify_id,
        Some(&operation),
        Some(&pin),
    );
    let reply = json!({
        "version": 1,
        "request_id": verify_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "verified",
            "payload": {"binding": binding, "attempt_id": nil_uuid}
        }
    });
    assert_rejected_reply(&verify_request, &reply).await;
    let reply = json!({
        "version": 1,
        "request_id": verify_id.to_string(),
        "ok": true,
        "result": {"outcome": "verified", "payload": {"binding": binding}}
    });
    assert_rejected_reply(&verify_request, &reply).await;

    let abort_id = Uuid::now_v7();
    let abort_request = request_json("abort", abort_id, Some(&operation), None);
    let reply = json!({
        "version": 1,
        "request_id": abort_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "aborted",
            "payload": {
                "binding": binding,
                "released": true,
                "blockers": ["coordinator_missing_session"]
            }
        }
    });
    assert_rejected_reply(&abort_request, &reply).await;
    let reply = json!({
        "version": 1,
        "request_id": abort_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "aborted",
            "payload": {"binding": binding, "released": false, "blockers": []}
        }
    });
    assert_rejected_reply(&abort_request, &reply).await;

    let release_id = Uuid::now_v7();
    let release_request = request_json("release_after_abort", release_id, Some(&operation), None);
    let reply = json!({
        "version": 1,
        "request_id": release_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "release_result",
            "payload": {
                "released": true,
                "blockers": ["coordinator_missing_session"]
            }
        }
    });
    assert_rejected_reply(&release_request, &reply).await;
    let reply = json!({
        "version": 1,
        "request_id": release_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "release_result",
            "payload": {"released": false, "blockers": []}
        }
    });
    assert_rejected_reply(&release_request, &reply).await;

    let unrecognized_id = Uuid::now_v7();
    let unrecognized_request = json!({
        "version": 1,
        "request_id": unrecognized_id.to_string(),
        "command": "status"
    });
    let reply = json!({
        "version": 1,
        "request_id": unrecognized_id.to_string(),
        "ok": false,
        "error": {"kind": "refused", "code": "coordinator_not_a_real_code"}
    });
    assert_rejected_reply(&unrecognized_request, &reply).await;
}

#[tokio::test]
async fn client_validates_status_history_and_explicit_nullable_keys() {
    let operation = sample_operation();
    let binding = binding_for(&operation);
    let installation = operation["installation_id"].clone();
    let restore = operation["restore_generation"].clone();
    let mut active_operation = operation.clone();
    active_operation["round"] = json!(3);
    let active_binding = binding_for(&active_operation);
    let attempt_id = Uuid::from_u128(0x8888);
    let id = Uuid::now_v7();
    let status_request = json!({"version": 1, "request_id": id.to_string(), "command": "status"});

    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": installation,
                "restore_generation": restore,
                "maximum_round": 3,
                "active": null,
                "last_aborted": null
            }
        }
    });
    assert_rejected_reply(&status_request, &reply).await;

    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": installation,
                "restore_generation": restore,
                "maximum_round": 0,
                "last_aborted": null
            }
        }
    });
    assert_rejected_reply(&status_request, &reply).await;

    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": installation,
                "restore_generation": restore,
                "maximum_round": 0,
                "active": null
            }
        }
    });
    assert_rejected_reply(&status_request, &reply).await;

    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": installation,
                "restore_generation": restore,
                "maximum_round": 2,
                "active": null,
                "last_aborted": binding
            }
        }
    });
    assert_rejected_reply(&status_request, &reply).await;

    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": installation,
                "restore_generation": restore,
                "maximum_round": 3,
                "active": {
                    "binding": active_binding,
                    "phase": "bound",
                    "attempt_id": null
                },
                "last_aborted": active_binding
            }
        }
    });
    assert_rejected_reply(&status_request, &reply).await;

    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": installation,
                "restore_generation": restore,
                "maximum_round": 1,
                "active": {"binding": binding, "phase": "bound"},
                "last_aborted": null
            }
        }
    });
    assert_rejected_reply(&status_request, &reply).await;

    let open_id = Uuid::now_v7();
    let open_request = request_json("open", open_id, Some(&operation), None);
    let reply = json!({
        "version": 1,
        "request_id": open_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "opened",
            "payload": {
                "binding": binding,
                "phase": "bound",
                "replayed": false
            }
        }
    });
    assert_rejected_reply(&open_request, &reply).await;

    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": installation,
                "restore_generation": restore,
                "maximum_round": 1,
                "active": null,
                "last_aborted": binding
            }
        }
    });
    assert_accepted_reply(&status_request, &reply).await;

    let reply = json!({
        "version": 1,
        "request_id": id.to_string(),
        "ok": true,
        "result": {
            "outcome": "status",
            "payload": {
                "installation_id": installation,
                "restore_generation": restore,
                "maximum_round": 3,
                "active": {
                    "binding": active_binding,
                    "phase": "pbs_verified",
                    "attempt_id": attempt_id.to_string()
                },
                "last_aborted": binding
            }
        }
    });
    assert_accepted_reply(&status_request, &reply).await;

    let reply = json!({
        "version": 1,
        "request_id": open_id.to_string(),
        "ok": true,
        "result": {
            "outcome": "opened",
            "payload": {
                "binding": binding,
                "phase": "bound",
                "attempt_id": null,
                "replayed": false
            }
        }
    });
    assert_accepted_reply(&open_request, &reply).await;
}

#[tokio::test]
async fn client_accepts_reconcile_handoff_requests_and_replies() {
    let operation = sample_operation();
    let pin = pin_for(&operation);
    for (outcome, reconcile) in [
        ("updated", json!({"outcome": "updated"})),
        (
            "rolled_back",
            json!({
                "outcome": "rolled_back",
                "rollback": {
                    "record_id": Uuid::from_u128(0x9101).to_string(),
                    "record_target": "1.2.3",
                    "record_previous": "1.2.2",
                    "record_result": "RolledBack",
                    "record_phase": "done",
                    "database_oid": 4242
                }
            }),
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let (config, _store) = installer_config(root.path());
        let socket = create_socket(root.path());
        let request_id = Uuid::now_v7();
        let request = json!({
            "version": 1,
            "request_id": request_id.to_string(),
            "command": "reconcile_handoff",
            "operation": operation.clone(),
            "expected_pin": pin.clone(),
            "reconcile": reconcile.clone(),
        });
        let reply = json!({
            "version": 1,
            "request_id": request_id.to_string(),
            "ok": true,
            "result": {
                "outcome": "reconciled",
                "payload": {
                    "outcome": outcome,
                    "released": true,
                    "blockers": []
                }
            }
        });
        let (task, count) = bind_fake(&socket, serde_json::to_vec(&reply).unwrap()).await;
        let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
        assert_eq!(code, 0, "stderr: {stderr}");
        assert!(stderr.is_empty(), "{stderr}");
        assert_eq!(serde_json::from_slice::<Value>(&stdout).unwrap(), reply);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        task.abort();
        let _ = task.await;

        let request_id = Uuid::now_v7();
        let request = json!({
            "version": 1,
            "request_id": request_id.to_string(),
            "command": "reconcile_handoff",
            "operation": operation.clone(),
            "expected_pin": pin.clone(),
            "reconcile": reconcile.clone(),
        });
        let bad = json!({
            "version": 1,
            "request_id": request_id.to_string(),
            "ok": true,
            "result": {
                "outcome": "reconciled",
                "payload": {
                    "outcome": outcome,
                    "released": true,
                    "blockers": ["coordinator_missing_session"]
                }
            }
        });
        assert_rejected_reply(&request, &bad).await;
    }
}

#[tokio::test]
async fn client_rejects_reconcile_requests_with_missing_or_unexpected_fields() {
    let operation = sample_operation();
    let pin = pin_for(&operation);
    let rollback = json!({
        "record_id": Uuid::from_u128(0x9101).to_string(),
        "record_target": "1.2.3",
        "record_previous": "1.2.2",
        "record_result": "RolledBack",
        "record_phase": "done",
        "database_oid": 4242
    });
    let cases = vec![
        json!({
            "command": "reconcile_handoff",
            "expected_pin": pin.clone(),
            "reconcile": {"outcome": "updated"}
        }),
        json!({
            "command": "reconcile_handoff",
            "operation": operation.clone(),
            "reconcile": {"outcome": "updated"}
        }),
        json!({
            "command": "reconcile_handoff",
            "operation": operation.clone(),
            "expected_pin": pin.clone()
        }),
        json!({
            "command": "reconcile_handoff",
            "operation": operation.clone(),
            "expected_pin": pin.clone(),
            "reconcile": {"outcome": "rolled_back"}
        }),
        json!({
            "command": "reconcile_handoff",
            "operation": operation.clone(),
            "expected_pin": pin.clone(),
            "reconcile": {"outcome": "updated", "rollback": rollback.clone()}
        }),
        json!({
            "command": "reconcile_handoff",
            "operation": operation.clone(),
            "expected_pin": pin.clone(),
            "reconcile": {"outcome": "rolled_back", "rollback": rollback, "extra": true}
        }),
        json!({
            "command": "status",
            "reconcile": {"outcome": "updated"}
        }),
    ];
    for case in cases {
        let root = tempfile::tempdir().unwrap();
        let (config, _store) = installer_config(root.path());
        let mut request = case;
        request["version"] = json!(1);
        request["request_id"] = json!(Uuid::now_v7().to_string());
        let (code, stdout, stderr) = client(&config, request.to_string().as_bytes()).await;
        assert_eq!(code, 2, "{request}: {stderr}");
        assert!(stdout.is_empty());
        assert!(stderr.contains("request_invalid"), "{request}: {stderr}");
    }
}
