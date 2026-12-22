use super::*;
use crate::session::{
    Worker,
    catalog::CatalogState,
    tests::support::{Behavior, Observed, ProtocolHub},
};
use canterlot_proto::{
    go_declarations::{CAPABILITY_GO_DECLARATIONS_V1, empty_declarations},
    go_native_catalog::{CAPABILITY_GO_NATIVE_CATALOG_V1, valid_native_catalog},
    worker::v1::{
        CancelInput, Command, ControlDown, GoCatalogState, Hello, StreamKind, command,
        control_down, control_up, record_body,
    },
};
use std::{
    io::Write as _,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{sync::oneshot, time::timeout};
use uuid::Uuid;

const OBSERVE: Duration = Duration::from_secs(3);
const LATE_ID: &str = "00000000-0000-0000-0000-000000000075";

async fn control_hello(hub: &mut ProtocolHub) -> Hello {
    timeout(OBSERVE, async {
        loop {
            if let Observed::Hello(hello, _) = hub.event().await
                && hello.stream_kind == StreamKind::Control as i32
            {
                return hello;
            }
        }
    })
    .await
    .expect("worker Control Hello")
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PendingProgress {
    report: bool,
    heartbeat: bool,
    receipt: bool,
}

impl PendingProgress {
    const COMPLETE: Self = Self {
        report: true,
        heartbeat: true,
        receipt: true,
    };
}

async fn pending_progress(hub: &mut ProtocolHub, roots: &[String]) -> PendingProgress {
    let command_id = Uuid::now_v7().to_string();
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(Command {
            command_id: command_id.clone(),
            kind: Some(command::Kind::CancelInput(CancelInput::default())),
            ..Default::default()
        })),
    })
    .await;
    let mut progress = PendingProgress::default();
    let _ = timeout(OBSERVE, async {
        while progress != PendingProgress::COMPLETE {
            let Observed::Control(frame) = hub.events.recv().await.expect("Control stream events")
            else {
                continue;
            };
            match frame.msg {
                Some(control_up::Msg::MachineReport(report)) => {
                    assert_eq!(report.go_declarations, Some(empty_declarations()));
                    assert!(
                        report.go_native_catalog.is_none(),
                        "native store still held"
                    );
                    progress.report |= report.allowed_roots == roots;
                }
                Some(control_up::Msg::Heartbeat(_)) => progress.heartbeat = true,
                Some(control_up::Msg::CjRecords(batch)) => {
                    progress.receipt |= batch.records.iter().any(|record| {
                        matches!(
                            record.body.as_ref().and_then(|body| body.body.as_ref()),
                            Some(record_body::Body::CommandStored(fact))
                                if fact.command_id == command_id
                        )
                    });
                }
                _ => {}
            }
        }
    })
    .await;
    progress
}

#[tokio::test]
async fn pending_native_store_preserves_live_and_reconnected_control_reports() {
    let capabilities = [
        "pilot_v1",
        CAPABILITY_GO_DECLARATIONS_V1,
        CAPABILITY_GO_NATIVE_CATALOG_V1,
    ]
    .map(str::to_owned)
    .into();
    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities,
        ..Default::default()
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut config = hub.config.clone();
    let prepared = root.path().join("prepared-main");
    fs::DirBuilder::new().mode(0o700).create(&prepared).unwrap();
    config.go_profiles = super::tests::config_for(&config.data_dir, &prepared).go_profiles;
    let project = root.path().join("project");
    config.execution.allowed_workdir_roots = vec![project.clone()];

    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (completed_tx, completed_rx) = oneshot::channel();
    let once = Mutex::new(Some((entered_tx, release_rx, completed_tx)));
    let attempts = Arc::new(AtomicUsize::new(0));
    let stage_hook: go_native::IdentityStageHook = {
        let attempts = Arc::clone(&attempts);
        Arc::new(
            move |staged: &std::path::Path, live: &(dyn Fn() -> bool + Sync)| {
                attempts.fetch_add(1, Ordering::SeqCst);
                let held = once.lock().unwrap().take();
                if let Some((entered, release, completed)) = held {
                    // Подставляем опоздавшую личность прямо в подготовленный
                    // временный файл: если старый rename случится после
                    // отставки эпохи, LATE_ID окажется на диске.
                    let mut value: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(staged).unwrap()).unwrap();
                    value["profiles"]["main"]["native_profile_id"] =
                        serde_json::Value::String(LATE_ID.into());
                    let bytes = serde_json::to_vec(&value).unwrap();
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(staged)
                        .unwrap();
                    file.write_all(&bytes).unwrap();
                    file.sync_all().unwrap();
                    let _ = entered.send(());
                    if release.blocking_recv().is_err() {
                        return;
                    }
                    let _ = completed.send(live());
                }
            },
        )
    };
    let mut worker = Worker::new(config.clone(), store);
    worker.native_catalog_runtime = Arc::new(NativeCatalogRuntime {
        identity_stage_hook: Some(stage_hook),
        ..NativeCatalogRuntime::new()
    });
    let catalogs = worker.catalogs.clone();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));

    let hello = control_hello(&mut hub).await;
    assert!(
        hello
            .optional_capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_GO_NATIVE_CATALOG_V1)
    );
    timeout(OBSERVE, entered_rx)
        .await
        .expect("native reconcile reached its gate")
        .unwrap();
    let live = pending_progress(&mut hub, &[]).await;

    // Появление рабочего каталога меняет обычный отчёт при той же заблокированной сверке.
    fs::create_dir(&project).unwrap();
    catalogs.publish(&config, CatalogState::default());
    let roots = [project.to_string_lossy().into_owned()];
    let live_update = pending_progress(&mut hub, &roots).await;

    hub.fail(tonic::Status::unavailable("synthetic reconnect"))
        .await;
    let next = control_hello(&mut hub).await;
    assert_ne!(hello.connection_id, next.connection_id);
    let reconnected = pending_progress(&mut hub, &roots).await;
    let attempts_before_release = attempts.load(Ordering::SeqCst);
    let store_file = config.data_dir.join(go_native::STORE_FILE);
    if store_file.exists() {
        assert!(
            !std::fs::read_to_string(&store_file)
                .unwrap_or_default()
                .contains(LATE_ID),
            "held staged identity landed on disk before release"
        );
    }

    release_tx.send(()).unwrap();
    let old_still_live = timeout(OBSERVE, completed_rx).await.unwrap().unwrap();
    let recovered = timeout(OBSERVE, async {
        loop {
            if let Observed::Control(frame) = hub.events.recv().await.unwrap()
                && let Some(control_up::Msg::MachineReport(report)) = frame.msg
            {
                assert_eq!(report.go_declarations, Some(empty_declarations()));
                assert_eq!(report.allowed_roots, roots);
                if let Some(catalog) = report.go_native_catalog {
                    assert!(valid_native_catalog(&catalog));
                    for row in &catalog.entries {
                        assert_ne!(row.native_profile_id, LATE_ID, "old epoch reached Control");
                        assert_ne!(row.catalog_state, GoCatalogState::Ready as i32);
                        assert_eq!(row.profile_name, "main");
                        assert!(row.models.is_empty());
                    }
                    if !catalog.entries.is_empty() {
                        break;
                    }
                }
            }
        }
    })
    .await;
    stop.send_replace(true);
    timeout(OBSERVE, join).await.unwrap().unwrap().unwrap();

    assert!(!old_still_live, "old reconcile retained a live epoch");
    assert_eq!(
        attempts_before_release, 1,
        "overlapping store reconciliation"
    );
    assert!(
        recovered.is_ok(),
        "new epoch never published its current identity"
    );
    let on_disk = std::fs::read_to_string(&store_file).expect("committed identity store");
    assert!(
        !on_disk.contains(LATE_ID),
        "retired staged identity was committed to disk"
    );

    println!(
        "pending native store: live {live:?}, ordinary update {live_update:?}, reconnect {reconnected:?}"
    );
    assert_eq!(
        [live, live_update, reconnected],
        [
            PendingProgress::COMPLETE,
            PendingProgress::COMPLETE,
            PendingProgress::COMPLETE
        ],
        "Control must deliver ordinary and v1 reports while the native store is held"
    );
}
