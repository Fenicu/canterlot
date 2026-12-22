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

use std::{fs, os::unix::fs::DirBuilderExt as _, time::Duration};

use canterlot_proto::{
    go_native_catalog::CAPABILITY_GO_NATIVE_CATALOG_V1,
    worker::v1::{GoCatalogState, GoNativeCatalog, control_up},
};
use rig::Rig;
use support::Observed;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixListener,
    time::timeout,
};

const CAPABILITY_NATIVE_CATALOG: &str = CAPABILITY_GO_NATIVE_CATALOG_V1;

fn fixture_with(adapt: impl FnOnce(String) -> String) -> Rig {
    let rig = Rig::new("ready-main", true);
    let root = rig.native_root("opencode");
    let cli = include_str!("go_native_catalog/cli.py");
    let switch = "if args == [\"--version\"]:";
    assert_eq!(cli.matches(switch).count(), 1);
    let cli = adapt(cli.to_owned());
    for binary in ["node", "opencode"] {
        fs::write(root.parent().unwrap().join("bin").join(binary), &cli).unwrap();
    }
    rig
}

fn inject_function(cli: String, source: &str) -> String {
    let switch = "if args == [\"--version\"]:";
    cli.replace(switch, &format!("{source}\n\n{switch}"))
}

fn row_state(catalog: &GoNativeCatalog, name: &str) -> Option<GoCatalogState> {
    catalog
        .entries
        .iter()
        .find(|row| row.profile_name == name)
        .map(|row| GoCatalogState::try_from(row.catalog_state).unwrap())
}

fn note_ready(catalog: Option<&GoNativeCatalog>, seen: &mut bool) {
    if let Some(catalog) = catalog
        && row_state(catalog, "main") == Some(GoCatalogState::Ready)
    {
        *seen = true;
    }
}

#[tokio::test]
async fn ambiguous_opencode_shapes_are_rejected_before_models() {
    for shape in ["multiple", "bad_method", "needs_auth", "unknown_statusless"] {
        let rig = fixture_with(|cli| {
            let cli = inject_function(cli, include_str!("go_native_architecture/shape.py"));
            let connection = "                record(self.path, connections=len(connections))\n                data = {\"connections\": connections}";
            assert_eq!(cli.matches(connection).count(), 1);
            cli.replace(
                connection,
                "                connections, shape = arch_connections(connections)\n                \
                 record(self.path, connections=len(connections), shape=shape)\n                \
                 data = {\"connections\": connections}",
            )
        });
        let root = rig.native_root("opencode");
        fs::write(root.join("fixture-shape"), shape).unwrap();
        let mut worker = rig.start(true).await;
        let hello = worker.hello().await;
        worker.accept(&hello, true).await;
        let calls = rig
            .calls_when(|calls| {
                rig.native_calls(calls)
                    .iter()
                    .any(|call| call["op"] == "/api/integration/opencode" && call["shape"] == shape)
            })
            .await
            .unwrap_or_else(|| panic!("receiver did not observe shape {shape}"));
        let pid = rig
            .native_calls(&calls)
            .into_iter()
            .find(|call| call["op"] == "/api/integration/opencode" && call["shape"] == shape)
            .unwrap()["pid"]
            .clone();
        let mut oc_ready = false;
        worker
            .receive("bounded native report", |event| {
                if let Observed::Control(up) = event
                    && let Some(control_up::Msg::MachineReport(report)) = up.msg
                    && let Some(catalog) = report.go_native_catalog.as_ref()
                {
                    note_ready(Some(catalog), &mut oc_ready);
                    if row_state(catalog, "pi-native") == Some(GoCatalogState::Ready) {
                        return Some(());
                    }
                }
                None
            })
            .await;
        worker.stop().await;
        let queried = rig
            .native_calls(&rig.read_calls())
            .iter()
            .any(|call| call["pid"] == pid && call["op"] == "/api/model");
        assert!(!queried, "{shape} reached model query before rejection");
        assert!(!oc_ready, "{shape} authorized Ready");
    }
}

#[tokio::test]
async fn primary_database_absent_present_transitions_during_models_are_stale() {
    for create_in_probe in [true, false] {
        let rig = fixture_with(|cli| {
            let cli = inject_function(cli, include_str!("go_native_architecture/gate.py"));
            let model =
                "            elif self.path == \"/api/model\":\n                record(self.path)";
            assert_eq!(cli.matches(model).count(), 1);
            cli.replace(
                model,
                "            elif self.path == \"/api/model\":\n                \
                 arch_model_gate()\n                record(self.path)",
            )
        });
        let oc_root = rig.native_root("opencode");
        let dir = oc_root.join(".local/share/opencode");
        let database = dir.join("opencode.db");
        if !create_in_probe {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&dir).unwrap();
            fs::File::create(&database).unwrap();
        }
        let gate_path = oc_root.parent().unwrap().join("models-gate.sock");
        let gate = UnixListener::bind(&gate_path).unwrap();
        let mut worker = rig.start(true).await;
        let hello = worker.hello().await;
        worker.accept(&hello, true).await;
        let (mut probe, _) = timeout(Duration::from_secs(8), gate.accept())
            .await
            .expect("OpenCode reached the gated model fetch")
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(2), probe.read_u8())
                .await
                .expect("model gate marker")
                .unwrap(),
            b'M'
        );
        if create_in_probe {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&dir).unwrap();
            fs::File::create(&database).unwrap();
        } else {
            fs::remove_file(&database).unwrap();
        }
        fs::remove_file(&gate_path).unwrap();
        probe.write_all(b"!").await.unwrap();

        let mut oc_ready = false;
        worker
            .receive("stale transition report", |event| {
                let Observed::Control(up) = event else {
                    return None;
                };
                let Some(control_up::Msg::MachineReport(report)) = up.msg else {
                    return None;
                };
                let catalog = report.go_native_catalog.as_ref()?;
                note_ready(Some(catalog), &mut oc_ready);
                (row_state(catalog, "main") == Some(GoCatalogState::Stale)
                    && row_state(catalog, "pi-native") == Some(GoCatalogState::Ready))
                .then_some(())
            })
            .await;
        worker.stop().await;
        assert!(
            !oc_ready,
            "database transition create_in_probe={create_in_probe} inherited OpenCode Ready"
        );
    }
}
