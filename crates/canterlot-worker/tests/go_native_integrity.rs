#![forbid(unsafe_code)]

#[path = "go_native_profiles/rig.rs"]
#[allow(dead_code)]
mod frozen;
#[path = "go_native_catalog/rig.rs"]
#[allow(dead_code)]
mod rig;
#[path = "it/support/mod.rs"]
#[allow(dead_code)]
mod support;

use std::{
    fs, io,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
};

use canterlot_proto::{
    go_native_catalog::{CAPABILITY_GO_NATIVE_CATALOG_V1, valid_native_catalog},
    worker::v1::{GoCatalogState, GoNativeCatalog, Hello, control_up},
};
use canterlot_worker::machine::go_native::STORE_FILE;
use rig::{Rig, Worker};
use serde_json::Value;
use support::Observed;

const CAPABILITY_NATIVE_CATALOG: &str = CAPABILITY_GO_NATIVE_CATALOG_V1;
const PROFILES: [&str; 2] = ["main", "pi-native"];
const MODELS: [&str; 2] = ["opencode-go/opencode-fixture", "opencode-go/pi-fixture"];

async fn hello(worker: &mut Worker, previous: Option<&Hello>) -> Hello {
    let hello = worker.hello().await;
    assert!(
        hello
            .optional_capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_NATIVE_CATALOG)
    );
    if let Some(previous) = previous {
        assert_ne!(hello.connection_id, previous.connection_id);
    }
    hello
}

fn ready(catalog: &GoNativeCatalog) -> [bool; 2] {
    assert!(valid_native_catalog(catalog));
    let mut ready = [false; 2];
    for row in &catalog.entries {
        let index = PROFILES
            .iter()
            .position(|name| *name == row.profile_name)
            .expect("known fixture profile");
        if row.catalog_state == GoCatalogState::Ready as i32 {
            assert_eq!(row.models.len(), 1);
            assert_eq!(row.models[0].model, MODELS[index]);
            ready[index] = true;
        }
    }
    ready
}

async fn both_ready(worker: &mut Worker) -> GoNativeCatalog {
    worker
        .report(|report| {
            report
                .go_native_catalog
                .as_ref()
                .is_some_and(|catalog| ready(catalog) == [true, true])
        })
        .await
        .go_native_catalog
        .unwrap()
}

fn connection_fixture(reply: &str) -> Rig {
    let rig = Rig::new("ready-main", true);
    let root = rig.native_root("opencode");
    fs::write(root.join("fixture-integration.json"), reply).unwrap();
    let cli = include_str!("go_native_catalog/cli.py");
    let start = "if args == [\"--version\"]:";
    let response = "            body = json.dumps({\"data\": data}).encode()";
    let eof = "                break\n            server.handle_request()";
    for marker in [start, response, eof] {
        assert_eq!(cli.matches(marker).count(), 1);
    }
    // Меняем только ответ нативного получателя и отмечаем, что воркер закрыл stdin.
    let cli = cli
        .replace(
            start,
            "integration_reply = read(home / \"fixture-integration.json\")\n\nif args == [\"--version\"]:",
        )
        .replace(
            response,
            concat!(
                "            if self.path == \"/api/integration/opencode\" and integration_reply:\n",
                "                body = integration_reply.encode()\n",
                "            else:\n",
                "                body = json.dumps({\"data\": data}).encode()",
            ),
        )
        .replace(
            eof,
            concat!(
                "                if sys.stdin in readable and integration_reply:\n",
                "                    record(\"integrity-stdin-closed\")\n",
                "                break\n",
                "            server.handle_request()",
            ),
        );
    fs::write(root.with_file_name("bin").join("opencode"), cli).unwrap();
    rig
}

async fn check_connections(reply: &str, positive: bool) {
    let rig = connection_fixture(reply);
    let mut worker = rig.start(true).await;
    let current = hello(&mut worker, None).await;
    worker.accept(&current, true).await;

    let calls = rig
        .calls_when(|calls| {
            rig.native_calls(calls)
                .iter()
                .any(|call| call["op"] == "integrity-stdin-closed")
        })
        .await
        .expect("native OpenCode receiver reached stdin EOF");
    let native_calls = rig.native_calls(&calls);
    let eof = native_calls
        .iter()
        .position(|call| call["op"] == "integrity-stdin-closed")
        .unwrap();
    let pid = &native_calls[eof]["pid"];
    let requests = &native_calls[..eof];
    assert!(
        requests
            .iter()
            .any(|call| call["pid"] == *pid && call["op"] == "/api/integration/opencode"),
        "the completed receiver must have served the scripted reply"
    );
    let queried_models = requests
        .iter()
        .any(|call| call["pid"] == *pid && call["op"] == "/api/model");

    let mut open_code_ready = false;
    let mut pi_ready = false;
    // Снимки проверяются с начала соединения до готовности Pi и следующего heartbeat.
    worker
        .receive("healthy Pi and a subsequent Control heartbeat", |event| {
            if let Observed::Control(up) = event {
                match up.msg {
                    Some(control_up::Msg::MachineReport(report)) => {
                        if let Some(catalog) = report.go_native_catalog {
                            let [main, pi] = ready(&catalog);
                            open_code_ready |= main;
                            pi_ready |= pi;
                            if positive && main && pi {
                                return Some(());
                            }
                        }
                    }
                    Some(control_up::Msg::Heartbeat(_)) if !positive && pi_ready => {
                        return Some(());
                    }
                    _ => {}
                }
            }
            None
        })
        .await;
    worker.stop().await;
    println!(
        "receiver completed: models queried={queried_models}, OpenCode Ready={open_code_ready}, Pi Ready={pi_ready}"
    );
    assert_eq!(
        (queried_models, open_code_ready),
        (positive, positive),
        "ambiguous envelopes must be refused before models and never publish Ready"
    );
}

const CONNECTED: &str =
    r#"[{"label":"fixture-private-connection","status":{"status":"connected"}}]"#;
const NEEDS_AUTH: &str = r#"[{"status":{"status":"needs_auth"}}]"#;

#[tokio::test]
async fn nested_connected_conflicts_with_top_level_needs_auth() {
    check_connections(
        &format!(r#"{{"data":{{"connections":{CONNECTED}}},"connections":{NEEDS_AUTH}}}"#),
        false,
    )
    .await;
}

#[tokio::test]
async fn top_level_connected_conflicts_with_nested_needs_auth() {
    check_connections(
        &format!(r#"{{"connections":{CONNECTED},"data":{{"connections":{NEEDS_AUTH}}}}}"#),
        false,
    )
    .await;
}

#[tokio::test]
async fn nested_connected_envelope_reaches_ready() {
    check_connections(
        &format!(r#"{{"data":{{"connections":{CONNECTED}}}}}"#),
        true,
    )
    .await;
}

#[tokio::test]
async fn top_level_connected_envelope_reaches_ready() {
    check_connections(&format!(r#"{{"connections":{CONNECTED}}}"#), true).await;
}

#[tokio::test]
async fn statusless_credential_envelope_reaches_ready() {
    check_connections(
        r#"{"data":{"connections":[{"type":"credential","id":"fixture-private-credential","label":"fixture-private-connection","method":"oauth"}]}}"#,
        true,
    )
    .await;
}

fn identity_path(rig: &Rig) -> PathBuf {
    let paths =
        fs::read_to_string(rig.native_root("opencode").with_file_name("store-path")).unwrap();
    Path::new(paths.lines().next().unwrap()).join(STORE_FILE)
}

fn identity_ids(catalog: &GoNativeCatalog) -> [&str; 2] {
    PROFILES.map(|name| {
        catalog
            .entries
            .iter()
            .find(|row| row.profile_name == name)
            .unwrap()
            .native_profile_id
            .as_str()
    })
}

#[derive(Clone, Copy, Debug)]
enum StoreFault {
    Unreadable,
    MalformedJson,
    InvalidEntry,
    MissingRootDevice,
    MissingRootInode,
}

impl StoreFault {
    fn inject(self, path: &Path, original: &[u8]) -> Vec<u8> {
        match self {
            Self::Unreadable => {
                // Каталог доступен для атомарной замены, но файл нельзя прочитать.
                fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
                assert_eq!(
                    fs::read(path).unwrap_err().kind(),
                    io::ErrorKind::PermissionDenied
                );
                original.to_vec()
            }
            Self::MalformedJson => {
                let bytes = [original, b"\nfixture-invalid-tail"].concat();
                fs::write(path, &bytes).unwrap();
                assert!(serde_json::from_slice::<Value>(&bytes).is_err());
                bytes
            }
            Self::InvalidEntry => {
                let mut damaged: Value = serde_json::from_slice(original).unwrap();
                damaged["profiles"]["main"]["native_profile_id"] =
                    Value::String("fixture-invalid-identity".into());
                let bytes = serde_json::to_vec(&damaged).unwrap();
                fs::write(path, &bytes).unwrap();
                bytes
            }
            Self::MissingRootDevice => omit_binding_fields(path, original, &["root_dev"]),
            Self::MissingRootInode => omit_binding_fields(path, original, &["root_ino"]),
        }
    }
}

fn omit_binding_fields(path: &Path, original: &[u8], fields: &[&str]) -> Vec<u8> {
    let mut store: Value = serde_json::from_slice(original).unwrap();
    let main = store["profiles"]["main"].as_object_mut().unwrap();
    for field in ["root_dev", "root_ino"] {
        assert!(main[field].is_u64(), "initial binding must be complete");
    }
    for field in fields {
        main.remove(*field).unwrap();
    }
    let bytes = serde_json::to_vec(&store).unwrap();
    fs::write(path, &bytes).unwrap();
    bytes
}

async fn check_store_fault(fault: StoreFault) {
    let rig = Rig::new("ready-main", true);
    let mut worker = rig.start(true).await;
    let first = hello(&mut worker, None).await;
    let path = identity_path(&rig);
    assert_eq!(fs::read(&path).unwrap_err().kind(), io::ErrorKind::NotFound);
    worker.accept(&first, true).await;
    let initial = both_ready(&mut worker).await;
    let ids = identity_ids(&initial);
    let original = fs::read(&path).unwrap();
    let original_store: Value = serde_json::from_slice(&original).unwrap();
    for (name, id) in PROFILES.into_iter().zip(ids) {
        assert_eq!(original_store["profiles"][name]["native_profile_id"], id);
    }
    assert_ne!(ids[0], ids[1]);

    worker.disconnect().await;
    let damaged = hello(&mut worker, Some(&first)).await;
    let mode = fs::metadata(&path).unwrap().permissions();
    let expected = fault.inject(&path, &original);
    let before = fs::metadata(&path).unwrap();
    worker.accept(&damaged, true).await;

    let mut ever_ready = [false; 2];
    let mut empty = false;
    let mut ever_entries = false;
    // После пустого снимка проверяем и отчёты до следующего heartbeat в том же потоке.
    worker
        .receive(
            "explicit empty catalog and heartbeat, or both Ready after store fault",
            |event| {
                if let Observed::Control(up) = event {
                    match up.msg {
                        Some(control_up::Msg::MachineReport(report)) => {
                            if let Some(catalog) = report.go_native_catalog {
                                let observed = ready(&catalog);
                                for (seen, current) in ever_ready.iter_mut().zip(observed) {
                                    *seen |= current;
                                }
                                empty |= catalog.entries.is_empty();
                                ever_entries |= !catalog.entries.is_empty();
                                if observed == [true, true] {
                                    return Some(());
                                }
                            }
                        }
                        Some(control_up::Msg::Heartbeat(_)) if empty => return Some(()),
                        _ => {}
                    }
                }
                None
            },
        )
        .await;
    worker.disconnect().await;
    let restored = hello(&mut worker, Some(&damaged)).await;

    let after = fs::metadata(&path).unwrap();
    let same_file = (after.dev(), after.ino()) == (before.dev(), before.ino());
    let same_mode = after.permissions().mode() == before.permissions().mode();
    fs::set_permissions(&path, mode).unwrap();
    let actual = fs::read(&path).unwrap();
    let same_bytes = actual == expected;
    let sibling_preserved = serde_json::from_slice::<Value>(&actual).map_or(same_bytes, |store| {
        store["profiles"]["pi-native"] == original_store["profiles"]["pi-native"]
    });

    fs::write(&path, original).unwrap();
    worker.accept(&restored, true).await;
    let recovered = both_ready(&mut worker).await;
    let recovered_ids = identity_ids(&recovered) == ids;
    worker.stop().await;

    println!(
        "{fault:?}: initial absence persisted two distinct IDs, explicit empty={empty}, Ready main/Pi={ever_ready:?}, bytes preserved={same_bytes}, sibling preserved={sibling_preserved}, restored IDs recovered={recovered_ids}"
    );
    assert!(
        recovered_ids,
        "restoring the original store must recover both IDs"
    );
    assert!(
        empty
            && ever_ready == [false, false]
            && same_file
            && same_mode
            && same_bytes
            && sibling_preserved,
        "{fault:?} must publish an explicit empty catalog without changing the store or publishing any Ready profile (same file={same_file}, same mode={same_mode})"
    );
    assert!(
        !ever_entries,
        "{fault:?} published profiles from a damaged store"
    );
}

#[tokio::test]
async fn unreadable_identity_store_preserves_both_bindings() {
    check_store_fault(StoreFault::Unreadable).await;
}

#[tokio::test]
async fn malformed_identity_store_preserves_both_bindings() {
    check_store_fault(StoreFault::MalformedJson).await;
}

#[tokio::test]
async fn partially_invalid_identity_store_preserves_the_valid_sibling() {
    check_store_fault(StoreFault::InvalidEntry).await;
}

#[tokio::test]
async fn identity_store_with_only_root_inode_is_withheld() {
    check_store_fault(StoreFault::MissingRootDevice).await;
}

#[tokio::test]
async fn identity_store_with_only_root_device_is_withheld() {
    check_store_fault(StoreFault::MissingRootInode).await;
}

#[tokio::test]
async fn identity_store_binds_paired_unknown_and_rotates_replaced_root() {
    let rig = Rig::new("ready-main", true);
    let mut worker = rig.start(true).await;
    let first = hello(&mut worker, None).await;
    let path = identity_path(&rig);
    assert_eq!(fs::read(&path).unwrap_err().kind(), io::ErrorKind::NotFound);
    worker.accept(&first, true).await;
    let initial = both_ready(&mut worker).await;
    let ids = identity_ids(&initial);
    assert_ne!(ids[0], ids[1]);
    let original = fs::read(&path).unwrap();

    worker.disconnect().await;
    let unknown = hello(&mut worker, Some(&first)).await;
    omit_binding_fields(&path, &original, &["root_dev", "root_ino"]);
    worker.accept(&unknown, true).await;
    let rebound = both_ready(&mut worker).await;
    assert_eq!(identity_ids(&rebound), ids);
    let bound: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let root = rig.native_root("opencode");
    let root_metadata = fs::metadata(&root).unwrap();
    assert_eq!(bound["profiles"]["main"]["root_dev"], root_metadata.dev());
    assert_eq!(bound["profiles"]["main"]["root_ino"], root_metadata.ino());

    worker.disconnect().await;
    let rotated = hello(&mut worker, Some(&unknown)).await;
    fs::rename(&root, root.with_file_name("previous-main")).unwrap();
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("fixture-login"), "ready-main").unwrap();
    let replacement = fs::metadata(&root).unwrap();
    assert_ne!(replacement.ino(), root_metadata.ino());

    worker.accept(&rotated, true).await;
    let ready_again = both_ready(&mut worker).await;
    let rotated_ids = identity_ids(&ready_again);
    let updated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    worker.stop().await;
    assert_ne!(rotated_ids[0], ids[0]);
    assert_eq!(rotated_ids[1], ids[1]);
    assert_eq!(
        updated["profiles"]["main"]["native_profile_id"],
        rotated_ids[0]
    );
    assert_eq!(updated["profiles"]["main"]["root_dev"], replacement.dev());
    assert_eq!(updated["profiles"]["main"]["root_ino"], replacement.ino());
    assert_eq!(
        updated["profiles"]["pi-native"],
        bound["profiles"]["pi-native"]
    );
}
