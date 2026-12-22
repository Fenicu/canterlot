use super::*;

#[tokio::test]
async fn opencode_unknown_connection_type_cannot_publish_ready() {
    let rig = fixture_with_settings_and_connections();
    fs::write(
        rig.native_root("opencode").join("fixture-connections"),
        "unknown",
    )
    .unwrap();

    let mut worker = rig.start(true).await;
    connect(&mut worker, None, true).await;
    let calls = rig
        .calls_when(|calls| {
            rig.native_calls(calls).iter().any(|call| {
                call["op"] == "/api/integration/opencode" && call["connection_case"] == "unknown"
            })
        })
        .await
        .expect("OpenCode receiver returned connections:[{\"type\":\"unknown\"}]");
    let pid = rig
        .native_calls(&calls)
        .into_iter()
        .find(|call| call["connection_case"] == "unknown")
        .unwrap()["pid"]
        .clone();

    let mut oc_ready = false;
    let mut pi_ready = false;
    let _ = observe_native(&mut worker, &rig, |catalog| {
        for row in &catalog?.entries {
            match (row.profile_name.as_str(), state(row)) {
                ("main", GoCatalogState::Ready) => {
                    assert_main_ready(row, ORIGINAL);
                    oc_ready = true;
                }
                ("main", _) => assert!(row.models.is_empty()),
                ("pi-native", GoCatalogState::Ready) => {
                    assert_pi_ready(row);
                    pi_ready = true;
                }
                _ => {}
            }
        }
        (oc_ready && pi_ready).then_some(())
    })
    .await;
    finish(&mut worker, &rig).await;

    let got_models = rig
        .native_calls(&rig.read_calls())
        .iter()
        .any(|call| call["pid"] == pid && call["op"] == "/api/model");
    println!(
        "unknown OpenCode type: queried models={got_models}, OpenCode Ready={oc_ready}, Pi Ready={pi_ready}"
    );
    assert!(pi_ready, "Pi sibling must reach Ready");
    assert!(
        !oc_ready,
        "unrecognized OpenCode connection type authorized Ready"
    );
}

fn model_gate_fixture() -> Rig {
    fixture_with(true, |cli| {
        let model_request = "elif self.path == \"/api/model\":";
        assert_eq!(cli.matches(model_request).count(), 1);
        cli.replace(
            model_request,
            &format!("{model_request}\n                snapshot_model_gate()"),
        )
    })
}

struct PrimaryDatabase {
    main: PathBuf,
    replacement: PathBuf,
    wal: PathBuf,
    shm: PathBuf,
}

impl PrimaryDatabase {
    fn new(root: &Path) -> Self {
        let dir = root.join(".local/share/opencode");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let db = Self {
            main: dir.join("opencode.db"),
            replacement: dir.join("fixture-replacement"),
            wal: dir.join("opencode.db-wal"),
            shm: dir.join("opencode.db-shm"),
        };
        // Пустые файлы представляют только метаданные SQLite в этом опыте.
        for file in [&db.main, &db.replacement, &db.wal, &db.shm] {
            fs::File::create(file).unwrap();
        }
        db
    }

    fn binding(&self) -> (u64, u64) {
        let meta = fs::symlink_metadata(&self.main).unwrap();
        (meta.dev(), meta.ino())
    }

    fn same_file_writes(&self) {
        let before = self.binding();
        for file in [&self.main, &self.wal, &self.shm] {
            fs::write(file, "fixture update").unwrap();
        }
        assert_eq!(before, self.binding());
    }

    fn replace(&self) {
        let before = self.binding();
        fs::rename(&self.replacement, &self.main).unwrap();
        assert_ne!(before, self.binding());
    }
}

async fn database_during_models(replace: bool) {
    let rig = model_gate_fixture();
    let oc = rig.native_root("opencode");
    let database = PrimaryDatabase::new(&oc);
    let mut worker = rig.start(true).await;
    let first = connect(&mut worker, None, true).await;
    let initial = both_ready(&mut worker, &rig, ORIGINAL).await;

    worker.disconnect().await;
    let gate_path = oc.with_file_name("models-gate.sock");
    let gate = UnixListener::bind(&gate_path).unwrap();
    connect(&mut worker, Some(&first), true).await;
    let (mut probe, _) = timeout(Duration::from_secs(8), gate.accept())
        .await
        .expect("OpenCode reached model fetch after connected evidence")
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), probe.read_u8())
            .await
            .expect("model fetch gate marker")
            .unwrap(),
        b'M'
    );

    observe_native(&mut worker, &rig, |catalog| {
        let mut pi_ready = false;
        for row in &catalog?.entries {
            if row.profile_name == "main" {
                assert_ne!(
                    state(row),
                    GoCatalogState::Ready,
                    "OpenCode result was still gated"
                );
                assert!(row.models.is_empty());
            } else if state(row) == GoCatalogState::Ready {
                assert_eq!(row, entry(&initial, "pi-native"));
                pi_ready = true;
            }
        }
        pi_ready.then_some(())
    })
    .await
    .expect("healthy Pi progresses while OpenCode model fetch is held");

    if replace {
        database.replace();
    } else {
        database.same_file_writes();
    }
    fs::remove_file(gate_path).unwrap();
    probe
        .write_all(b"!")
        .await
        .expect("release gated model response");

    let mut oc_ready = false;
    let mut nonready = false;
    let same_frame = observe_native(&mut worker, &rig, |catalog| {
        let mut sibling_ready = false;
        let mut main_ready = false;
        let entries = catalog.map_or(&[][..], |catalog| catalog.entries.as_slice());
        nonready |= entries.iter().all(|row| row.profile_name != "main");
        for row in entries {
            if row.profile_name == "pi-native" {
                assert_eq!(row, entry(&initial, "pi-native"));
                sibling_ready = true;
            } else if state(row) == GoCatalogState::Ready {
                assert_eq!(row, entry(&initial, "main"));
                oc_ready = true;
                main_ready = true;
            } else {
                assert!(row.models.is_empty());
                nonready = true;
            }
        }
        // При замене наблюдаем и поздние результаты, даже после снимка без Ready.
        (!replace && main_ready && sibling_ready || replace && oc_ready).then_some(())
    })
    .await
    .is_some();
    finish(&mut worker, &rig).await;

    println!(
        "primary database replaced={replace}, nonready observed={nonready}, OpenCode Ready={oc_ready}"
    );
    if replace {
        assert!(
            !oc_ready,
            "replaced primary database inherited OpenCode Ready"
        );
    } else {
        assert!(
            same_frame,
            "same-inode primary and sidecar writes must allow both Ready rows"
        );
    }
}

#[tokio::test]
async fn opencode_primary_database_replacement_during_models_cannot_inherit_ready() {
    database_during_models(true).await;
}

#[tokio::test]
async fn opencode_same_database_writes_during_models_preserve_ready() {
    database_during_models(false).await;
}
