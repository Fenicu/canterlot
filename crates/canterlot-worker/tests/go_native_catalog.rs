#![forbid(unsafe_code)]

//! Согласование каталога подготовленных профилей наблюдается на потоке настоящего
//! воркера и в локальных двойниках CLI. Двойники выполняют только чтение каталога.

#[path = "go_native_profiles/rig.rs"]
#[allow(dead_code)]
mod frozen;
#[path = "go_native_catalog/rig.rs"]
mod rig;
#[path = "it/support/mod.rs"]
#[allow(dead_code)]
mod support;

use canterlot_proto::{
    go_declarations::{CAPABILITY_GO_DECLARATIONS_V1, valid_declarations},
    worker::v1::{GoCatalogState, Hello, MachineReport},
};
use canterlot_worker::session::CAPABILITY_GO_EXECUTION_V1;
use prost::Message as _;
use rig::{REVISIONS, Rig, Worker};
use serde_json::{Value, json};

const CAPABILITY_NATIVE_CATALOG: &str = "go_native_catalog_v1";

fn assert_no_execution_offer(hello: &Hello) {
    assert!(
        hello
            .optional_capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_GO_DECLARATIONS_V1)
    );
    assert!(
        hello
            .optional_capabilities
            .iter()
            .all(|cap| cap != CAPABILITY_GO_EXECUTION_V1),
        "catalog-only configuration must not grant managed execution"
    );
}

fn assert_v1_sources(report: &MachineReport, worker: &Worker, rig: &Rig) {
    let v1 = report
        .go_declarations
        .as_ref()
        .expect("negotiated v1 source declarations");
    assert!(valid_declarations(v1));
    assert_eq!(v1.sources.len(), 2);
    assert!(
        v1.launches.is_empty(),
        "usage-only sources must not become v1 launches"
    );
    for (source, revision) in worker.seeded.iter().zip(REVISIONS) {
        let local = &source.profile;
        let row = v1
            .sources
            .iter()
            .find(|row| row.account == local.account)
            .unwrap();
        assert_eq!(row.profile_id, local.profile_id);
        assert_eq!(row.binding_revision, local.binding_revision);
        assert_ne!(row.binding_revision, revision);
    }
    let bytes = report.encode_to_vec();
    let roots = [rig.native_root("opencode"), rig.native_root("pi")];
    for marker in roots.iter().map(|root| root.to_str().unwrap()).chain([
        "fixture-usage-marker-",
        "fixture-inherited-",
        "fixture-private-connection",
        "fixture-unrelated-config",
        "ready-main",
        "empty-main",
        "ready-pi",
    ]) {
        assert!(
            !bytes
                .windows(marker.len())
                .any(|window| window == marker.as_bytes()),
            "private fixture data appeared in MachineReport: {marker}"
        );
    }
    println!("MachineReport retained both registry pins with zero v1 launches");
}

fn assert_no_key_opens(worker: &Worker) {
    assert_eq!(
        worker.seeded.each_ref().map(|source| source.opens()),
        [0, 0],
        "catalog-only activity opened a usage-only key; no usage poll was sent"
    );
}

fn opencode(call: &Value, operation: &str, connections: u64) -> bool {
    call["cli"] == "opencode" && call["op"] == operation && call["connections"] == connections
}

fn pi_complete(call: &Value) -> bool {
    call["cli"] == "node" && call["op"] == "get_available_thinking_levels"
}

#[tokio::test]
async fn old_peer_retains_usage_only_pins_across_reconnect() {
    let rig = Rig::new("ready-main", true);
    let mut worker = rig.start(true).await;
    let first = worker.hello().await;
    assert_no_execution_offer(&first);
    assert!(
        rig.native_calls(&rig.read_calls()).is_empty(),
        "no native probe before Accepted"
    );
    worker.accept(&first, false).await;
    let report = worker.report(|_| true).await;
    assert_v1_sources(&report, &worker, &rig);
    worker.legacy_poll().await;

    worker.disconnect().await;
    let next = worker.hello().await;
    assert_ne!(next.connection_id, first.connection_id);
    worker.accept(&next, false).await;
    let report = worker.report(|_| true).await;
    assert_v1_sources(&report, &worker, &rig);
    worker.stop().await;

    let calls = rig.read_calls();
    assert!(
        rig.native_calls(&calls).is_empty(),
        "old peer triggered a native probe"
    );
    assert_eq!(calls.iter().filter(|call| call["op"] == "usage").count(), 1);
    rig.assert_no_prompts(&calls);
    assert!(
        rig.profile_receivers(&calls).is_empty(),
        "old peer started a profile receiver"
    );
    assert_no_key_opens(&worker);
}

#[tokio::test]
async fn v1_catalogs_calibrate_both_receivers_and_key_watches() {
    let rig = Rig::new("ready-main", true);
    let mut worker = rig.start(false).await;
    let hello = worker.hello().await;
    worker.accept(&hello, false).await;
    let report = worker
        .report(|report| {
            report.go_declarations.as_ref().is_some_and(|v1| {
                v1.launches.len() == 2
                    && v1
                        .launches
                        .iter()
                        .all(|row| row.catalog_state == GoCatalogState::Ready as i32)
            })
        })
        .await;
    worker.stop().await;
    let v1 = report.go_declarations.unwrap();
    for (harness, model, effort) in [
        ("opencode", "opencode-go/opencode-fixture", "default"),
        ("pi", "opencode-go/pi-fixture", "low"),
    ] {
        let row = v1
            .launches
            .iter()
            .find(|row| row.harness == harness)
            .unwrap();
        assert_eq!(row.models, [model]);
        assert_eq!(row.model_details.len(), 1);
        assert_eq!(row.model_details[0].default_effort, effort);
        println!("v1 {harness}: ready model {model}, default effort {effort}");
    }
    let calls = rig.read_calls();
    assert!(
        calls
            .iter()
            .any(|call| call["managed"] == true && call["op"] == "/api/model")
    );
    assert!(
        calls
            .iter()
            .any(|call| call["managed"] == true && pi_complete(call))
    );
    assert!(
        calls.iter().any(|call| {
            call["login"] == "unrelated"
                && call["op"] == "get_available_models"
                && call["inherited"] == true
                && call["credentials"]
                    .as_array()
                    .is_some_and(|keys| keys.iter().any(|key| key == "OPENCODE_GO_API_KEY"))
        }),
        "ordinary Pi discovery must calibrate the unrelated login and inherited env detectors"
    );
    assert!(worker.seeded.iter().all(|source| source.opens() > 0));
    rig.assert_no_prompts(&calls);
}

#[tokio::test]
async fn prepared_profiles_offer_native_catalog_without_managed_execution() {
    let rig = Rig::new("ready-main", true);
    let mut worker = rig.start(true).await;
    let hello = worker.hello().await;
    worker.accept(&hello, false).await;
    let report = worker.report(|_| true).await;
    assert_v1_sources(&report, &worker, &rig);
    worker.stop().await;
    assert_no_execution_offer(&hello);
    assert_no_key_opens(&worker);
    assert!(
        hello
            .optional_capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_NATIVE_CATALOG),
        "Hello did not offer go_native_catalog_v1 with two configured profiles"
    );
    assert!(
        !hello
            .required_capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_NATIVE_CATALOG)
    );
}

async fn negotiated_case(oc_login: &str, pi_login: bool) {
    let rig = Rig::new(oc_login, pi_login);
    let mut worker = rig.start(true).await;
    let hello = worker.hello().await;
    assert_no_execution_offer(&hello);
    assert!(
        rig.native_calls(&rig.read_calls()).is_empty(),
        "no native probe before Accepted"
    );

    worker.accept(&hello, true).await;
    let report = worker.report(|_| true).await;
    assert_v1_sources(&report, &worker, &rig);
    worker.legacy_poll().await;

    let expected_connections = u64::from(oc_login == "ready-main");
    let ready_evidence = rig
        .calls_when(|calls| {
            let calls = rig.native_calls(calls);
            let auth = calls
                .iter()
                .any(|call| opencode(call, "/api/integration/opencode", expected_connections));
            let models = calls
                .iter()
                .any(|call| call["cli"] == "opencode" && call["op"] == "/api/model");
            let pi = calls.iter().any(|call| pi_complete(call));
            auth && (expected_connections == 0 || models) && (!pi_login || pi)
        })
        .await;

    worker.stop().await;
    let all_calls = rig.read_calls();
    rig.assert_no_prompts(&all_calls);
    assert_no_key_opens(&worker);
    let ready_evidence = ready_evidence.unwrap_or_else(|| {
        let ops: Vec<_> = all_calls.iter().filter(|call| call["op"] != "version")
            .map(|call| (&call["cli"], &call["op"], &call["login"])).collect();
        panic!("Accepted did not produce the expected native receiver operations (OpenCode connections={expected_connections}, Pi catalog expected={pi_login}); observed {ops:?}");
    });
    let calls = rig.native_calls(&ready_evidence);
    let oc = calls
        .iter()
        .find(|call| opencode(call, "/api/integration/opencode", expected_connections))
        .unwrap();
    rig.assert_private(oc, "opencode");
    assert_eq!(oc["login"], oc_login);
    if pi_login {
        let pi = calls.iter().find(|call| pi_complete(call)).unwrap();
        rig.assert_private(pi, "pi");
        assert_eq!(pi["login"], "ready-pi");
        assert_ne!(oc["env"]["HOME"], pi["env"]["HOME"]);
        assert_ne!(oc["env"]["TMPDIR"], pi["env"]["TMPDIR"]);
        assert_ne!(oc["cwd"], pi["cwd"]);
        assert!(calls.iter().any(|call| {
            call["pid"] == pi["pid"]
                && call["op"] == "set_model"
                && call["provider"] == "opencode-go"
                && call["model"] == "pi-fixture"
        }));
    }
    for call in rig.profile_receivers(&all_calls) {
        let harness = if call["cli"] == "node" {
            "pi"
        } else {
            "opencode"
        };
        rig.assert_private(call, harness);
        if harness == "pi" && !pi_login {
            assert_eq!(call["login"], "", "a missing Pi login was replaced");
            assert!(
                matches!(call["op"].as_str(), Some("spawn" | "get_available_models")),
                "empty Pi model list must not lead to model selection"
            );
        }
    }
    println!(
        "Accepted: OpenCode connections={expected_connections}, Pi catalog expected={pi_login}"
    );
}

#[tokio::test]
async fn accepted_catalog_reaches_both_prepared_logins() {
    negotiated_case("ready-main", true).await;
}

#[tokio::test]
async fn empty_opencode_connections_leave_pi_catalog_available() {
    negotiated_case("empty-main", true).await;
}

#[tokio::test]
async fn missing_pi_login_leaves_opencode_catalog_available() {
    negotiated_case("ready-main", false).await;
}

#[tokio::test]
async fn worker_data_and_default_pi_catalog_use_independent_receivers() {
    let rig = Rig::new("ready-main", true);
    let mut worker = rig.start_layout(true, true).await;
    let hello = worker.hello().await;
    worker.accept(&hello, true).await;
    let report = worker
        .report(|report| {
            report.go_native_catalog.as_ref().is_some_and(|catalog| {
                catalog.entries.len() == 2
                    && catalog
                        .entries
                        .iter()
                        .all(|row| row.catalog_state == GoCatalogState::Ready as i32)
            })
        })
        .await;
    worker.stop().await;
    let home = rig.native_root("pi");
    // Поле 9 отчёта всегда содержит HOME ОС. Остальные поля, в том числе
    // оба каталога, не должны раскрыть его или пути конкретных ресурсов.
    let mut report = report;
    assert_eq!(std::mem::take(&mut report.home_dir), home.to_str().unwrap());
    assert_v1_sources(&report, &worker, &rig);
    assert_no_key_opens(&worker);
    let calls = rig.read_calls();
    let root = home.join(".local/state/worker/opencode");
    let oc = calls
        .iter()
        .find(|row| {
            opencode(row, "/api/integration/opencode", 1) && row["env"]["HOME"] == json!(root)
        })
        .unwrap();
    let pi = calls
        .iter()
        .find(|row| pi_complete(row) && row["login"] == "ready-pi")
        .unwrap();
    assert_eq!(oc["login"], "ready-main");
    assert_eq!(oc["env"]["XDG_DATA_HOME"], json!(root.join("data")));
    assert_eq!(oc["env"]["XDG_CONFIG_HOME"], json!(home.join(".config")));
    assert_eq!(pi["env"]["HOME"], pi["env"]["TMPDIR"]);
    assert_ne!(pi["env"]["HOME"], json!(home));
    for name in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ] {
        assert_ne!(pi["env"][name], oc["env"][name]);
    }
    for row in [oc, pi] {
        assert_eq!(row["credentials"], json!([]));
        assert_eq!(row["managed"], false);
        assert_eq!(row["inherited"], false);
    }
}
