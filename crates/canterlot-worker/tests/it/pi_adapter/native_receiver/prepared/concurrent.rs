use super::*;
use canterlot_worker::machine::go_native::{LEASES_DIR, acquire_profile_lease};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
};

// Закрытие дескриптора отмечает первую попытку взять замок. До этого
// момента не снимаем барьер и не меняем подготовленный вход.
fn watch_attempt(local: &Local) -> impl Future<Output = ()> + use<> {
    let fd = inotify::init(CreateFlags::CLOEXEC).unwrap();
    let name = format!("{}.lock", local.pins[TARGET].native_profile_id);
    let path = local.config.data_dir.join(LEASES_DIR).join(name);
    // При отмене ожидания закрытие этого файла разбудит блокирующее чтение.
    let wake = fs::OpenOptions::new().write(true).open(&path).unwrap();
    inotify::add_watch(&fd, &path, WatchFlags::CLOSE_WRITE).unwrap();
    async move {
        let mut events = tokio::fs::File::from_std(fd.into());
        let mut buf = [0; 256];
        assert!(events.read(&mut buf).await.unwrap() > 0);
        drop(wake);
    }
}

#[tokio::test]
async fn simultaneous_starts_serialize_probes_and_release_catalog() {
    let (mut bench, local, log) = fixture();
    let pin = local.pins[TARGET].clone();
    configure(&mut bench, &local, pin.clone());
    let mut second = prepared_adapter(&bench, &local, pin.clone());
    let mut spec = bench.spec.clone();
    spec.execution_id = Uuid::new_v4();
    let group = TreeContainment::new().unwrap();
    let socket = bench._root.path().join("probe.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let contender = async {
        let (mut channel, _) = listener.accept().await.unwrap();
        assert!(acquire_profile_lease(&local.config.data_dir, &pin.native_profile_id).is_none());
        let attempt = watch_attempt(&local);
        let start = second.start(&spec, &group);
        tokio::pin!(start);
        let early = tokio::select! {
            result = &mut start => Some(result),
            () = attempt => None
        };
        fs::remove_file(socket).unwrap();
        channel.write_all(b"+").await.unwrap();
        match early {
            Some(result) => result,
            None => start.await,
        }
    };
    let (a, b) = tokio::time::timeout(WAIT, async { tokio::join!(bench.start(), contender) })
        .await
        .unwrap();
    let a = a.unwrap();
    if b.is_err() {
        bench.close().await;
    }
    let b = b.expect("second start after the first probe");
    local.assert_catalog_available(TARGET);
    let rows = observations(&log);
    let launches: Vec<_> = rows
        .iter()
        .filter(|row| matches!(row["op"].as_str(), Some("probe" | "exec")))
        .collect();
    assert_eq!(launches.len(), 4);
    assert_eq!(
        launches
            .iter()
            .map(|row| row["op"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["probe", "exec", "probe", "exec"]
    );
    assert_ne!(launches[1]["sessions"], launches[3]["sessions"]);
    for (i, row) in launches.iter().enumerate() {
        assert_receiver(row);
        for prev in &launches[..i] {
            assert_ne!(row["agent"], prev["agent"]);
            assert_ne!(row["paths"]["TMPDIR"], prev["paths"]["TMPDIR"]);
        }
        let agent = bench._root.path().join(row["agent"].as_str().unwrap());
        if row["op"] == "probe" {
            assert!(!agent.exists());
        } else {
            for name in ["auth.json", "models.json"] {
                assert_eq!(
                    fs::read_link(agent.join(name)).unwrap(),
                    local.roots[TARGET].join(".pi/agent").join(name)
                );
            }
        }
    }
    assert_ne!(a.native_conversation_id, b.native_conversation_id);
    second.close(CloseMode::Graceful, &group).await.unwrap();
    bench.turn("still live").await;
    bench.close().await;
    assert_gone(&a);
    assert_gone(&b);
    for row in launches {
        let agent = bench._root.path().join(row["agent"].as_str().unwrap());
        assert!(!agent.exists());
    }
    local.assert_catalog_available(TARGET);
    local.assert_no_key_opens();
}

#[tokio::test]
async fn catalog_contention_rechecks_credentials_before_probe() {
    for change in ["source", "login", "models", "unchanged"] {
        let (mut bench, local, log) = fixture();
        let pin = local.pins[TARGET].clone();
        configure(&mut bench, &local, pin.clone());
        let lease = acquire_profile_lease(&local.config.data_dir, &pin.native_profile_id).unwrap();
        let attempt = watch_attempt(&local);
        let release = async {
            attempt.await;
            local.assert_no_key_opens();
            match change {
                "source" => local.rotate_source(TARGET),
                "login" | "models" => {
                    let agent = local.roots[TARGET].join(".pi/agent");
                    let file = agent.join(if change == "login" {
                        "auth.json"
                    } else {
                        "models.json"
                    });
                    let fresh = agent.join("fresh");
                    fs::copy(&file, &fresh).unwrap();
                    fs::rename(fresh, file).unwrap();
                }
                _ => {}
            }
            drop(lease);
        };
        let (result, ()) =
            tokio::time::timeout(WAIT, async { tokio::join!(bench.start(), release) })
                .await
                .unwrap();
        if change == "unchanged" {
            result.expect("healthy start after catalog release");
            bench.close().await;
        } else {
            assert!(result.is_err(), "{change}");
            assert!(observations(&log).is_empty(), "{change}");
        }
        local.assert_no_key_opens();
        local.assert_catalog_available(TARGET);
    }
}

#[tokio::test]
async fn busy_catalog_has_a_bounded_wait_without_a_late_probe() {
    let (mut bench, local, log) = fixture();
    let pin = local.pins[TARGET].clone();
    configure(&mut bench, &local, pin.clone());
    let lease = acquire_profile_lease(&local.config.data_dir, &pin.native_profile_id).unwrap();
    let attempt = watch_attempt(&local);
    let start = bench.adapter.start(&bench.spec, &bench.group);
    tokio::pin!(start);
    tokio::select! {
        () = attempt => {},
        result = &mut start => panic!("unexpected early result {result:?}"),
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(46)).await;
    assert!(matches!(
        start.await,
        Err(AdapterError::StartFailed("go_native_pi_catalog_busy"))
    ));
    drop(lease);
    local.assert_catalog_available(TARGET);
    local.assert_no_key_opens();
    assert!(observations(&log).is_empty());
}

#[tokio::test]
async fn changed_login_or_source_during_probe_stops_before_execution() {
    for source in [false, true] {
        let (mut bench, local, log) = fixture();
        configure(&mut bench, &local, local.pins[TARGET].clone());
        let listener = UnixListener::bind(bench._root.path().join("probe.sock")).unwrap();
        let change = async {
            let (mut channel, _) = listener.accept().await.unwrap();
            local.assert_no_key_opens();
            if source {
                local.rotate_source(TARGET);
            } else {
                let agent = local.roots[TARGET].join(".pi/agent");
                fs::rename(agent.join("auth.json"), agent.join("previous")).unwrap();
                seed_agent(&agent, "ready-pi");
            }
            channel.write_all(b"+").await.unwrap();
        };
        let (result, ()) =
            tokio::time::timeout(WAIT, async { tokio::join!(bench.start(), change) })
                .await
                .unwrap();
        assert!(result.is_err());
        let rows = observations(&log);
        assert_eq!(rows.iter().filter(|row| row["op"] == "probe").count(), 1);
        assert!(!rows.iter().any(|row| row["op"] == "exec"));
        local.assert_no_key_opens();
        local.assert_catalog_available(TARGET);
    }
}
