#![forbid(unsafe_code)]

//! Типизированные снимки читаются с управляющего потока настоящего воркера.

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
    fs,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use canterlot_proto::{
    go_declarations::{canonical_uuid, valid_declarations},
    go_native_catalog::{CAPABILITY_GO_NATIVE_CATALOG_V1, valid_native_catalog},
    worker::v1::{
        GoCatalogState, GoLaunchModel, GoNativeCatalog, GoNativeCatalogEntry, GoSourceState, Hello,
        MachineReport, control_up,
    },
};
use prost::Message as _;
use rig::{REVISIONS, Rig, Worker};
use support::Observed;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixListener,
    time::timeout,
};

const CAPABILITY_NATIVE_CATALOG: &str = CAPABILITY_GO_NATIVE_CATALOG_V1;
const ORIGINAL: &str = "opencode-go/opencode-fixture";
const REPLACEMENT: &str = "opencode-go/replacement-fixture";

fn fixture(pi_login: bool) -> Rig {
    fixture_with(pi_login, |cli| cli)
}

fn fixture_with(pi_login: bool, adapt: impl FnOnce(String) -> String) -> Rig {
    let rig = Rig::new("ready-main", pi_login);
    let root = rig.native_root("opencode");
    let cli = include_str!("go_native_catalog/cli.py");
    let switch = "if args == [\"--version\"]:";
    let model = "\"id\": \"opencode-fixture\"";
    let spawn = "    record(\"spawn\")";
    assert_eq!(cli.matches(switch).count(), 1);
    assert_eq!(cli.matches(model).count(), 1);
    assert_eq!(cli.matches(spawn).count(), 2);
    // Сохраняем команды и ответы замороженного двойника, добавляя только управление пробой.
    let cli = cli
        .replace(
            switch,
            &format!(
                "{}\n\n{switch}",
                include_str!("go_native_snapshot/receiver.py")
            ),
        )
        .replace(model, "\"id\": snapshot_model()")
        .replace(spawn, "    snapshot_probe_gate()\n    record(\"spawn\")");
    let cli = adapt(cli);
    for binary in ["node", "opencode"] {
        fs::write(root.parent().unwrap().join("bin").join(binary), &cli).unwrap();
    }
    rig
}

fn fixture_with_settings_and_connections() -> Rig {
    fixture_with(true, |cli| {
        let switch = "if args == [\"--version\"]:";
        let connection = "record(self.path, connections=len(connections))";
        let rpc =
            "record(kind, provider=request.get(\"provider\"), model=request.get(\"modelId\"))";
        for marker in [switch, connection, rpc] {
            assert_eq!(cli.matches(marker).count(), 1);
        }
        cli.replace(
            switch,
            &format!(
                "{}\n\n{switch}",
                include_str!("go_native_snapshot/settings_and_connections.py")
            ),
        )
        .replace(
            connection,
            "connections, connection_case = snapshot_connections(connections)\n                \
             record(self.path, connections=len(connections), connection_case=connection_case)",
        )
        .replace(
            rpc,
            "record(kind, provider=request.get(\"provider\"), model=request.get(\"modelId\"),\n               \
             **snapshot_settings_write(kind, request))",
        )
    })
}

fn state(entry: &GoNativeCatalogEntry) -> GoCatalogState {
    GoCatalogState::try_from(entry.catalog_state).expect("known native state")
}

fn entry<'a>(catalog: &'a GoNativeCatalog, name: &str) -> &'a GoNativeCatalogEntry {
    catalog
        .entries
        .iter()
        .find(|row| row.profile_name == name)
        .unwrap_or_else(|| panic!("missing profile {name}: {catalog:?}"))
}

fn ready(entry: &GoNativeCatalogEntry, model: &str, efforts: &[&str], default_effort: &str) {
    assert_eq!(state(entry), GoCatalogState::Ready);
    assert_eq!(
        entry.models,
        [GoLaunchModel {
            model: model.into(),
            efforts: efforts.iter().map(|effort| (*effort).into()).collect(),
            default_effort: default_effort.into(),
        }]
    );
}

fn assert_main_ready(entry: &GoNativeCatalogEntry, model: &str) {
    ready(entry, model, &["default", "high"], "default");
}

fn assert_pi_ready(entry: &GoNativeCatalogEntry) {
    ready(entry, "opencode-go/pi-fixture", &["high", "low"], "low");
}

fn assert_v1(report: &MachineReport, worker: &Worker) {
    let v1 = report.go_declarations.as_ref().expect("v1 declarations");
    assert!(valid_declarations(v1));
    assert!(
        v1.launches.is_empty(),
        "usage-only source became a v1 launch"
    );
    assert_eq!(v1.sources.len(), 2);
    for local in worker.seeded.iter().map(|seed| &seed.profile) {
        let row = v1
            .sources
            .iter()
            .find(|row| row.account == local.account)
            .unwrap();
        assert_eq!(row.profile_id, local.profile_id);
        assert_eq!(row.binding_revision, local.binding_revision);
        assert_eq!(row.source_state, GoSourceState::Ready as i32);
    }
}

fn snapshot<'a>(report: &'a MachineReport, worker: &Worker, rig: &Rig) -> &'a GoNativeCatalog {
    assert_v1(report, worker);
    let catalog = report
        .go_native_catalog
        .as_ref()
        .expect("native MachineReport field 15");
    assert_eq!(catalog.schema_version, 1);
    assert!(valid_native_catalog(catalog), "{catalog:?}");
    let bytes = catalog.encode_to_vec();
    let roots = [rig.native_root("opencode"), rig.native_root("pi")];
    for marker in roots.iter().map(|path| path.to_str().unwrap()).chain([
        "fixture-private-connection",
        "fixture-usage-marker-",
        "fixture-inherited-",
        "ready-main",
        "empty-main",
        "ready-pi",
    ]) {
        assert!(
            !bytes
                .windows(marker.len())
                .any(|part| part == marker.as_bytes()),
            "native catalog leaked {marker}"
        );
    }
    catalog
}

fn assert_bindings(catalog: &GoNativeCatalog, worker: &Worker) {
    assert_eq!(catalog.entries.len(), 2);
    for (name, harness, usage_source, revision) in [
        ("main", "opencode", "main", REVISIONS[0]),
        ("pi-native", "pi", "secondary", REVISIONS[1]),
    ] {
        let row = entry(catalog, name);
        assert_eq!(row.harness, harness);
        assert_eq!(row.usage_source, usage_source);
        assert_eq!(row.native_revision, revision);
        assert!(canonical_uuid(&row.native_profile_id));
        for source in worker.seeded.iter().map(|seed| &seed.profile) {
            assert_ne!(row.native_profile_id, source.profile_id);
            assert_ne!(row.native_revision, source.binding_revision);
        }
    }
    assert_ne!(
        entry(catalog, "main").native_profile_id,
        entry(catalog, "pi-native").native_profile_id
    );
}

async fn connect(worker: &mut Worker, previous: Option<&Hello>, native: bool) -> Hello {
    let hello = worker.hello().await;
    assert!(
        hello
            .optional_capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_NATIVE_CATALOG),
        "configured worker must offer native catalog"
    );
    if let Some(previous) = previous {
        assert_ne!(hello.connection_id, previous.connection_id);
    }
    worker.accept(&hello, native).await;
    hello
}

async fn both_ready(worker: &mut Worker, rig: &Rig, main_model: &str) -> GoNativeCatalog {
    let report = worker
        .report(|report| {
            report.go_native_catalog.as_ref().is_some_and(|catalog| {
                catalog.entries.len() == 2
                    && catalog
                        .entries
                        .iter()
                        .all(|row| state(row) == GoCatalogState::Ready)
            })
        })
        .await;
    let catalog = snapshot(&report, worker, rig);
    assert_bindings(catalog, worker);
    assert_main_ready(entry(catalog, "main"), main_model);
    assert_pi_ready(entry(catalog, "pi-native"));
    catalog.clone()
}

async fn finish(worker: &mut Worker, rig: &Rig) {
    worker.stop().await;
    let calls = rig.read_calls();
    rig.assert_no_prompts(&calls);
    for call in rig.profile_receivers(&calls) {
        rig.assert_private(
            call,
            if call["cli"] == "node" {
                "pi"
            } else {
                "opencode"
            },
        );
    }
    assert_eq!(worker.seeded.each_ref().map(|seed| seed.opens()), [0, 0]);
}

async fn observe_until_heartbeat(worker: &mut Worker, observe: impl Fn(&MachineReport)) {
    worker
        .receive("control heartbeat", |event| {
            if let Observed::Control(up) = event {
                match up.msg {
                    Some(control_up::Msg::MachineReport(report)) => observe(&report),
                    Some(control_up::Msg::Heartbeat(_)) => return Some(()),
                    _ => {}
                }
            }
            None
        })
        .await;
}

fn assert_pi_unready(report: &MachineReport) {
    if let Some(pi) = report.go_native_catalog.as_ref().and_then(|catalog| {
        catalog
            .entries
            .iter()
            .find(|row| row.profile_name == "pi-native")
    }) {
        assert_ne!(state(pi), GoCatalogState::Ready);
        assert!(pi.models.is_empty());
    }
}

#[tokio::test]
async fn missing_pi_login_has_no_models_and_open_code_stays_ready() {
    let rig = fixture(false);
    let mut worker = rig.start(true).await;
    connect(&mut worker, None, true).await;
    rig.calls_when(|calls| {
        rig.native_calls(calls).iter().any(|call| {
            call["cli"] == "node" && call["op"] == "get_available_models" && call["login"] == ""
        })
    })
    .await
    .expect("Pi receiver was asked for models without a login");
    let report = worker
        .report(|report| {
            assert_pi_unready(report);
            report.go_native_catalog.as_ref().is_some_and(|catalog| {
                catalog
                    .entries
                    .iter()
                    .any(|row| row.harness == "opencode" && state(row) == GoCatalogState::Ready)
            })
        })
        .await;
    let catalog = snapshot(&report, &worker, &rig);
    assert_bindings(catalog, &worker);
    assert_main_ready(entry(catalog, "main"), ORIGINAL);
    observe_until_heartbeat(&mut worker, assert_pi_unready).await;
    finish(&mut worker, &rig).await;
    assert!(
        rig.native_calls(&rig.read_calls())
            .iter()
            .filter(|call| call["cli"] == "node")
            .all(|call| { matches!(call["op"].as_str(), Some("spawn" | "get_available_models")) }),
        "missing Pi login must not lead to model selection"
    );
}

#[tokio::test]
async fn observable_login_change_to_empty_connections_revokes_only_open_code() {
    let rig = fixture(true);
    let mut worker = rig.start(true).await;
    connect(&mut worker, None, true).await;
    let initial = both_ready(&mut worker, &rig, ORIGINAL).await;

    fs::write(
        rig.native_root("opencode").join("fixture-login"),
        "empty-main",
    )
    .unwrap();
    rig.calls_when(|calls| {
        rig.native_calls(calls).iter().any(|call| {
            call["op"] == "/api/integration/opencode"
                && call["connections"] == 0
                && call["login"] == "empty-main"
        })
    })
    .await
    .expect("OpenCode receiver observed the changed login");
    let report = worker
        .report(|report| {
            report.go_native_catalog.as_ref().is_some_and(|catalog| {
                catalog
                    .entries
                    .iter()
                    .any(|row| row.harness == "opencode" && state(row) == GoCatalogState::Missing)
            })
        })
        .await;
    let catalog = snapshot(&report, &worker, &rig);
    assert_bindings(catalog, &worker);
    assert!(entry(catalog, "main").models.is_empty());
    assert_eq!(
        entry(catalog, "main").native_profile_id,
        entry(&initial, "main").native_profile_id
    );
    assert_eq!(entry(catalog, "pi-native"), entry(&initial, "pi-native"));
    finish(&mut worker, &rig).await;
}

fn replace_root(root: &Path) {
    let original = fs::symlink_metadata(root).unwrap();
    let staged = root.with_file_name("staged-main");
    fs::DirBuilder::new().mode(0o700).create(&staged).unwrap();
    fs::write(staged.join("fixture-login"), "ready-main").unwrap();
    fs::write(staged.join("fixture-model"), "replacement-fixture").unwrap();
    fs::rename(root, root.with_file_name("displaced-main")).unwrap();
    fs::rename(staged, root).unwrap();
    let replacement = fs::symlink_metadata(root).unwrap();
    assert!(replacement.is_dir());
    assert_eq!(replacement.uid(), original.uid());
    assert_eq!(replacement.mode() & 0o777, 0o700);
    assert_ne!(
        (replacement.dev(), replacement.ino()),
        (original.dev(), original.ino())
    );
}

async fn release_reconnect_probes(gate: UnixListener, path: PathBuf) {
    timeout(Duration::from_secs(10), async {
        let mut probes = Vec::new();
        for _ in 0..2 {
            let (mut probe, _) = gate.accept().await.unwrap();
            let harness = probe.read_u8().await.unwrap();
            probes.push((harness, probe));
        }
        probes.sort_by_key(|(harness, _)| *harness);
        assert_eq!([probes[0].0, probes[1].0], *b"OP");
        fs::remove_file(path).unwrap();
        for (_, mut probe) in probes {
            probe.write_all(b"!").await.unwrap();
        }
    })
    .await
    .expect("both fresh native probes reached their gate");
}

#[tokio::test]
async fn replacement_root_never_inherits_ready_identity_across_live_stream_and_reconnect() {
    let rig = fixture(true);
    let mut worker = rig.start(true).await;
    let first = connect(&mut worker, None, true).await;
    let initial = both_ready(&mut worker, &rig, ORIGINAL).await;
    let original_id = &entry(&initial, "main").native_profile_id;

    let root = rig.native_root("opencode");
    replace_root(&root);
    let mut withheld = false;
    let mut fresh_live_identity = false;
    let reused_identity = timeout(
        Duration::from_secs(8),
        worker.receive("replacement native evidence", |event| {
            let Observed::Control(up) = event else {
                return None;
            };
            let Some(control_up::Msg::MachineReport(report)) = up.msg else {
                return None;
            };
            let Some(catalog) = report.go_native_catalog else {
                withheld = true;
                return None;
            };
            assert!(valid_native_catalog(&catalog));
            if catalog.entries.is_empty() {
                withheld = true;
                return None;
            }
            assert_eq!(entry(&catalog, "pi-native"), entry(&initial, "pi-native"));
            let Some(main) = catalog
                .entries
                .iter()
                .find(|row| row.profile_name == "main")
            else {
                withheld = true;
                return None;
            };
            withheld |= state(main) != GoCatalogState::Ready;
            if main.models.iter().any(|model| model.model == REPLACEMENT) {
                assert_main_ready(main, REPLACEMENT);
                if &main.native_profile_id == original_id {
                    return Some(());
                }
                fresh_live_identity = true;
            }
            None
        }),
    )
    .await
    .ok();

    worker.disconnect().await;
    let old = connect(&mut worker, Some(&first), false).await;
    let old_report = worker.report(|_| true).await;
    assert_v1(&old_report, &worker);
    assert!(old_report.go_native_catalog.is_none());
    let call_boundary = rig.native_calls(&rig.read_calls()).len();
    observe_until_heartbeat(&mut worker, |report| {
        assert!(report.go_native_catalog.is_none())
    })
    .await;
    assert_eq!(rig.native_calls(&rig.read_calls()).len(), call_boundary);

    let gate_path = root.with_file_name("snapshot-gate.sock");
    let gate = UnixListener::bind(&gate_path).unwrap();
    worker.disconnect().await;
    connect(&mut worker, Some(&old), true).await;
    let report = worker.report(|_| true).await;
    let fresh = snapshot(&report, &worker, &rig);
    assert_bindings(fresh, &worker);
    assert!(
        fresh
            .entries
            .iter()
            .all(|row| state(row) != GoCatalogState::Ready && row.models.is_empty()),
        "first snapshot carried stale readiness while fresh probes were gated: {fresh:?}"
    );
    assert_ne!(&entry(fresh, "main").native_profile_id, original_id);
    assert_eq!(
        entry(fresh, "pi-native").native_profile_id,
        entry(&initial, "pi-native").native_profile_id
    );
    release_reconnect_probes(gate, gate_path).await;
    let recovered = both_ready(&mut worker, &rig, REPLACEMENT).await;
    assert_eq!(
        entry(&recovered, "main").native_profile_id,
        entry(fresh, "main").native_profile_id
    );
    finish(&mut worker, &rig).await;

    println!(
        "Downgraded peer received no native field; gated reconnect acquired a fresh identity and the replacement catalog"
    );
    assert!(
        reused_identity.is_none(),
        "replacement root published its distinct Ready model under the previous native profile ID on a live connection"
    );
    assert!(
        withheld || fresh_live_identity,
        "no withdrawal or fresh replacement observed within the live observation window"
    );
    if !fresh_live_identity {
        println!("Live replacement evidence was withheld in the bounded observation window");
    }
}

#[tokio::test]
async fn unavailable_identity_store_sends_explicit_empty_snapshot() {
    let rig = fixture(true);
    let mut worker = rig.start(true).await;
    let first = connect(&mut worker, None, true).await;
    both_ready(&mut worker, &rig, ORIGINAL).await;
    worker.disconnect().await;
    let next = worker.hello().await;
    assert_ne!(next.connection_id, first.connection_id);

    let root = rig.native_root("opencode");
    let paths = fs::read_to_string(root.with_file_name("store-path")).unwrap();
    let store = Path::new(paths.lines().next().unwrap()).join("go-native-profiles.json");
    // Каталог на месте файла срывает сохранение личностей без изменения конфигурации.
    fs::rename(&store, store.with_extension("saved")).unwrap();
    fs::create_dir(&store).unwrap();
    worker.accept(&next, true).await;
    let report = worker.report(|_| true).await;
    let catalog = snapshot(&report, &worker, &rig);
    assert!(
        catalog.entries.is_empty(),
        "failed persistence must send an explicit empty replacement"
    );
    finish(&mut worker, &rig).await;
}

async fn observe_native<T>(
    worker: &mut Worker,
    mut observe: impl FnMut(&GoNativeCatalog) -> Option<T>,
) -> Option<T> {
    timeout(
        Duration::from_secs(8),
        worker.receive("bounded native catalog observation", |event| {
            let Observed::Control(up) = event else {
                return None;
            };
            let Some(control_up::Msg::MachineReport(report)) = up.msg else {
                return None;
            };
            report.go_native_catalog.as_ref().and_then(&mut observe)
        }),
    )
    .await
    .ok()
}

#[tokio::test]
async fn pi_selection_writes_only_probe_settings_and_catalog_stays_ready() {
    let rig = fixture_with_settings_and_connections();
    let home = rig.native_root("pi");
    fs::write(home.with_file_name("exercise-pi-settings"), "").unwrap();
    let settings = home.join(".pi/agent/settings.json");
    let original = br#"{"defaultProvider":"opencode-go","defaultModel":"initial-fixture","defaultThinkingLevel":"low"}"#;
    fs::write(&settings, original).unwrap();

    let mut worker = rig.start(true).await;
    connect(&mut worker, None, true).await;
    rig.calls_when(|calls| {
        rig.native_calls(calls)
            .iter()
            .any(|call| call["op"] == "set_model" && call.get("settings_prepared").is_some())
    })
    .await
    .expect("Pi completed the modeled settings write");

    let mut oc_ready = false;
    let mut pi_stale = false;
    let pi_ready = observe_native(&mut worker, |catalog| {
        let oc = entry(catalog, "main");
        if state(oc) == GoCatalogState::Ready {
            assert_main_ready(oc, ORIGINAL);
            oc_ready = true;
        }
        let pi = entry(catalog, "pi-native");
        pi_stale |= state(pi) == GoCatalogState::Stale;
        if state(pi) == GoCatalogState::Ready {
            assert_pi_ready(pi);
            return oc_ready.then_some(());
        }
        None
    })
    .await
    .is_some();
    worker.stop().await;

    let calls = rig.read_calls();
    rig.assert_no_prompts(&calls);
    let writes: Vec<_> = rig
        .native_calls(&calls)
        .into_iter()
        .filter(|call| call["op"] == "set_model" && call.get("settings_prepared").is_some())
        .collect();
    let first_write = writes.first().expect("recorded Pi settings write");
    assert_eq!(worker.seeded.each_ref().map(|seed| seed.opens()), [0, 0]);
    assert!(
        oc_ready,
        "OpenCode sibling did not establish the control catalog"
    );
    let prepared_changed = fs::read(settings).unwrap() != original;
    let touched_prepared = writes.iter().any(|call| call["settings_prepared"] == true);
    println!(
        "Pi set_model wrote synthetic settings (previous model {}); prepared_changed={prepared_changed}, touched_prepared={touched_prepared}, pi_stale={pi_stale}, pi_ready={pi_ready}",
        first_write["settings_previous"]
    );
    assert!(
        pi_ready && !prepared_changed && !touched_prepared,
        "Pi catalog probe must preserve prepared settings and still publish Ready"
    );
}

#[tokio::test]
async fn opencode_empty_connection_object_cannot_substitute_for_legacy_credential() {
    let rig = fixture_with_settings_and_connections();
    let mode = rig.native_root("opencode").join("fixture-connections");
    fs::write(&mode, "legacy").unwrap();

    let mut worker = rig.start(true).await;
    let first = connect(&mut worker, None, true).await;
    both_ready(&mut worker, &rig, ORIGINAL).await;
    assert!(
        rig.native_calls(&rig.read_calls()).iter().any(|call| {
            call["op"] == "/api/integration/opencode" && call["connection_case"] == "legacy"
        }),
        "statusless legacy credential control did not reach the native receiver"
    );

    worker.disconnect().await;
    let next = worker.hello().await;
    assert_ne!(next.connection_id, first.connection_id);
    fs::write(mode, "ambiguous").unwrap();
    worker.accept(&next, true).await;
    let calls = rig
        .calls_when(|calls| {
            rig.native_calls(calls).iter().any(|call| {
                call["op"] == "/api/integration/opencode" && call["connection_case"] == "ambiguous"
            })
        })
        .await
        .expect("OpenCode receiver returned connections:[{}]");
    let pid = rig
        .native_calls(&calls)
        .into_iter()
        .find(|call| {
            call["op"] == "/api/integration/opencode" && call["connection_case"] == "ambiguous"
        })
        .unwrap()["pid"]
        .clone();

    let mut pi_ready = false;
    let mut oc_ready = false;
    let _ = observe_native(&mut worker, |catalog| {
        let pi = entry(catalog, "pi-native");
        if state(pi) == GoCatalogState::Ready {
            assert_pi_ready(pi);
            pi_ready = true;
        }
        let oc = entry(catalog, "main");
        if state(oc) == GoCatalogState::Ready {
            assert_main_ready(oc, ORIGINAL);
            oc_ready = true;
            return pi_ready.then_some(());
        }
        assert!(oc.models.is_empty());
        None
    })
    .await;
    finish(&mut worker, &rig).await;

    let got_models = rig
        .native_calls(&rig.read_calls())
        .iter()
        .any(|call| call["pid"] == pid && call["op"] == "/api/model");
    println!(
        "OpenCode returned connections:[{{}}]; same receiver queried for models={got_models}, oc_ready={oc_ready}, pi_ready={pi_ready}"
    );
    assert!(pi_ready, "Pi sibling did not establish the control catalog");
    assert!(
        !oc_ready,
        "OpenCode published Ready after receiving connections:[{{}}]"
    );
}
