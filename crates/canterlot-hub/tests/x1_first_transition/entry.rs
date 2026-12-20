//! Проверка границы дампа, выдачи пушей и сохранности вложений при первом переключении.

#[path = "x1_first_transition/fixture.rs"]
mod fixture;
#[path = "x1_first_transition/sample.rs"]
mod sample;

use std::{collections::BTreeSet, fs, net::Ipv4Addr};

use fixture::{Rig, checked, http_addr, reserve_http};
use sample::{COLLECTABLE, Files, HELD, HISTORY, LATE, LINKED, LOST, ORDINARY};
use serde_json::{Value, json};
use tokio::net::TcpSocket;

#[tokio::test]
async fn first_transition_keeps_pending_work_and_files_until_admission() {
    let rig = Rig::new().await;
    let source = rig.side("source").await;
    let refused = rig.side("refused").await;
    let offline = rig.side("offline").await;
    let winner = rig.side("winner").await;
    let sides = [&source, &refused, &offline, &winner];
    assert_eq!(
        sides
            .iter()
            .map(|side| side.oid)
            .collect::<BTreeSet<_>>()
            .len(),
        4
    );
    assert_eq!(
        sides
            .iter()
            .map(|side| side.root_identity)
            .collect::<BTreeSet<_>>()
            .len(),
        4
    );
    let mut observer = rig.receiver().await;

    let source_endpoint = observer.endpoint("source");
    let source_config = source.config(http_addr(), Some(&source_endpoint), "365d");
    checked(source_config.run("init").await);
    let conversation = sample::conversation(&source.db).await;
    let mut old = source_config.start();
    old.signal("start_recorded", "schema=213").await;
    let api = source_config.api();
    let healthy = api.view("/readyz", 200).await;
    assert_eq!(healthy["status"], "ok");
    let config = api.view("/api/v1/config", 200).await;
    assert_eq!(config["version"], "1.78.1");
    assert_eq!(config["deployment"], "compose");
    let files = Files {
        conversation,
        linked: sample::upload(&api, conversation, "linked.bin", LINKED).await,
        collectable: sample::upload(&api, conversation, "unlinked.bin", COLLECTABLE).await,
    };
    files.link(&api).await;
    files.readable(&api, true).await;

    sample::enqueue(&source.db, ORDINARY, true).await;
    let ordinary = observer.received().await;
    assert_eq!(ordinary["path"], "/source/message");
    assert_eq!(ordinary["body"]["title"], ORDINARY);
    assert_eq!(ordinary["body"]["message"], "Synthetic X1 notice");
    old.signal("owner_push_delivery", "sent=1").await;
    sample::row(&source.db, ORDINARY, "sent", 1, Some("204")).await;
    rig.record("ordinary", &json!({"ready": healthy, "received": ordinary}));

    sample::enqueue(&source.db, HELD, false).await;
    let report = sample::lost_ack_push(&source.db, conversation).await;
    let lost = observer.received().await;
    assert_eq!(lost["path"], "/source/message");
    assert_eq!(lost["body"]["title"], format!("{LOST} готов"));
    assert_eq!(
        lost["body"]["extras"]["client::notification"]["click"]["url"],
        format!("https://x1.example.com/c/{conversation}?routine_report={report}"),
    );
    sample::row(&source.db, LOST, "pending", 1, Some("sending")).await;
    sample::row(&source.db, HELD, "pending", 0, None).await;
    old.stop(true).await;
    observer.abandon_reply().await;
    rig.record(
        "ack-interrupted",
        &json!({
            "receiver": lost, "report_id": report, "sender_exit_signal": 9,
            "http_ack_sent": false,
            "state": files.snapshot(&source).await,
        }),
    );

    sample::historical(&source.db).await;
    sample::make_due(&mut *source.db.acquire().await.unwrap(), HELD).await;
    let mut export = source.db.begin().await.unwrap();
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *export)
        .await
        .unwrap();
    let snapshot: String = sqlx::query_scalar("select pg_export_snapshot()")
        .fetch_one(&mut *export)
        .await
        .unwrap();
    let exported = files.snapshot_on(&mut export, &source).await;

    // Второе соединение фиксирует запись после экспорта и до запуска pg_dump.
    sample::enqueue(&source.db, LATE, false).await;
    assert_eq!(
        sqlx::query(
            "update composer_drafts set text=$1, revision=revision+1 where conversation_id=$2"
        )
        .bind(LATE)
        .bind(conversation)
        .execute(&source.db)
        .await
        .unwrap()
        .rows_affected(),
        1,
    );
    let archive = rig.archive(&source, &snapshot).await;
    export.commit().await.unwrap();
    let source_after = files.snapshot(&source).await;
    assert_eq!(source_after["draft"]["text"], LATE);
    assert_eq!(source_after["pushes"][LATE]["state"], "pending");
    assert!(exported["pushes"][LATE].is_null());
    rig.record("exported-source", &exported);
    rig.record("source-after-export", &source_after);

    for side in [&refused, &offline, &winner] {
        side.restore(&source, &archive, &[files.linked, files.collectable])
            .await;
        let restored = files.snapshot(side).await;
        assert_eq!(
            restored, exported,
            "archive plus copied bytes must match its snapshot"
        );
        assert!(restored["pushes"][LATE].is_null());
    }
    assert_eq!(observer.journal().len(), 2);

    let occupied = reserve_http();
    let refused_config = refused.config(occupied.local_addr().unwrap(), None, "1h");
    let result = refused_config.run("serve").await;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("http_bind_error"));
    drop(occupied);
    let refused_after = files.snapshot(&refused).await;
    rig.record("before-readiness-after-bind-refusal", &refused_after);
    assert_eq!(
        observer.journal().len(),
        2,
        "failed start sent a notification"
    );

    // Сроки управляются строками стенда, чтобы сначала независимо получить отказ /readyz.
    sample::defer(&offline.db).await;
    let no_receiver = TcpSocket::new_v4().unwrap();
    no_receiver.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let offline_endpoint = format!("http://{}", no_receiver.local_addr().unwrap());
    assert!(
        tokio::net::TcpStream::connect(no_receiver.local_addr().unwrap())
            .await
            .is_err()
    );
    let offline_config = offline.config(http_addr(), Some(&offline_endpoint), "1h");
    let offline_api = offline_config.api();
    let mut isolated = offline_config.start();
    isolated.signal("start_recorded", "schema=213").await;
    assert_eq!(offline_api.view("/readyz", 200).await["status"], "ok");
    files.readable(&offline_api, true).await;
    let manifest = fs::read_to_string(offline.manifest()).unwrap();
    let interrupted = manifest.replacen(
        "restore_in_progress = false",
        "restore_in_progress = true",
        1,
    );
    assert_ne!(interrupted, manifest);
    fs::write(offline.manifest(), interrupted).unwrap();
    assert_eq!(offline_api.view("/healthz", 200).await["status"], "ok");
    let unready = offline_api.view("/readyz", 503).await;
    assert_eq!(unready["reason"], "database");
    let probe = offline_config.run("probe").await;
    assert_eq!(probe.status.code(), Some(1));
    let probe_json: Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(probe_json["ready"], false);
    assert_eq!(probe_json["status"], unready);
    rig.record("offline-readiness-refusal", &probe_json);

    let mut arm = offline.db.begin().await.unwrap();
    sample::make_due(&mut arm, HELD).await;
    assert_eq!(
        sqlx::query(
            "update attachments set updated_at=clock_timestamp()-interval '2 hours' where id=$1"
        )
        .bind(files.collectable)
        .execute(&mut *arm)
        .await
        .unwrap()
        .rows_affected(),
        1,
    );
    let offline_before = files.snapshot_on(&mut arm, &offline).await;
    arm.commit().await.unwrap();
    rig.record("offline-due-before-background", &offline_before);
    isolated.signal("owner_push_delivery", "retried=1").await;
    isolated.signal("attachment_gc", "released=1").await;
    assert_eq!(offline_api.view("/readyz", 503).await, unready);
    isolated.stop(false).await;
    drop(no_receiver);
    let offline_after = files.snapshot(&offline).await;
    rig.record("offline-after-background", &offline_after);
    assert_eq!(
        observer.journal().len(),
        2,
        "offline receiver count changed"
    );

    // На старом двоичном файле отдельного admit нет. Стенд открывает сроки лишь одному
    // восстановленному экземпляру, после проверки его БД и HTTP.
    sample::defer(&winner.db).await;
    let winner_endpoint = observer.endpoint("winner");
    let winner_config = winner.config(http_addr(), Some(&winner_endpoint), "365d");
    let mut running = winner_config.start();
    running.signal("start_recorded", "schema=213").await;
    let winner_api = winner_config.api();
    let ready = checked(winner_config.run("probe").await);
    let verdict: Value = serde_json::from_slice(&ready.stdout).unwrap();
    assert_eq!(verdict["ready"], true);
    files.readable(&winner_api, true).await;
    sample::row(&winner.db, LOST, "pending", 1, Some("sending")).await;
    sample::row(&winner.db, HELD, "pending", 0, None).await;
    assert_eq!(observer.journal().len(), 2);
    rig.record(
        "winner-before-reconciliation",
        &json!({
            "probe": verdict, "state": files.snapshot(&winner).await,
        }),
    );

    // Сдвиг только метки времени утраченной квитанции до истечения льготного срока.
    assert_eq!(
        sqlx::query(
            "update owner_pushes set updated_at=clock_timestamp()-interval '4 minutes',
             run_at=clock_timestamp()-interval '1 second' where dedupe_key=$1",
        )
        .bind(LOST)
        .execute(&winner.db)
        .await
        .unwrap()
        .rows_affected(),
        1,
    );
    running.signal("owner_push_delivery", "dropped=1").await;
    sample::row(&winner.db, LOST, "dropped", 1, Some("ambiguous_restart")).await;
    sample::row(&winner.db, HELD, "pending", 0, None).await;
    assert_eq!(
        observer.journal().len(),
        2,
        "an ambiguous receipt was duplicated"
    );
    let reconciled = files.snapshot(&winner).await;
    rig.record("winner-after-ambiguous-restart", &reconciled);

    sample::make_due(&mut *winner.db.acquire().await.unwrap(), HELD).await;
    let delivery = observer.received().await;
    assert_eq!(delivery["path"], "/winner/message");
    assert_eq!(delivery["body"]["title"], HELD);
    assert_eq!(delivery["body"]["message"], "Synthetic X1 notice");
    running.signal("owner_push_delivery", "sent=1").await;
    sample::row(&winner.db, HELD, "sent", 1, Some("204")).await;
    files.readable(&winner_api, true).await;
    running.stop(false).await;
    let receipts = observer.journal();
    assert_eq!(receipts, [ordinary, lost, delivery]);
    observer.stop().await;
    let accepted = files.snapshot(&winner).await;
    assert_eq!(accepted["pushes"][LOST], reconciled["pushes"][LOST]);
    assert_eq!(accepted["pushes"][ORDINARY], exported["pushes"][ORDINARY]);
    assert_eq!(accepted["draft"], exported["draft"]);
    assert_eq!(accepted["linked_file"], exported["linked_file"]);
    assert_eq!(accepted["collectable_file"], exported["collectable_file"]);
    assert_eq!(
        files.snapshot(&source).await,
        source_after,
        "disposable effects reached source"
    );
    rig.record("winner-after-single-delivery", &accepted);

    let violations = [
        (
            "refused startup changed the selected pending push",
            &refused_after["pushes"][HELD],
            &exported["pushes"][HELD],
        ),
        (
            "refused startup changed the ambiguous push",
            &refused_after["pushes"][LOST],
            &exported["pushes"][LOST],
        ),
        (
            "refused startup pruned the selected history",
            &refused_after["pushes"][HISTORY],
            &exported["pushes"][HISTORY],
        ),
        (
            "offline readiness failure advanced the due push",
            &offline_after["pushes"][HELD],
            &offline_before["pushes"][HELD],
        ),
        (
            "offline readiness failure changed the unlinked attachment row",
            &offline_after["collectable"],
            &offline_before["collectable"],
        ),
        (
            "offline readiness failure removed the unlinked bytes",
            &offline_after["collectable_file"],
            &offline_before["collectable_file"],
        ),
    ]
    .into_iter()
    .filter_map(|(name, actual, expected)| {
        (actual != expected).then_some(json!({
            "check": name, "actual": actual, "expected": expected,
        }))
    })
    .collect::<Vec<_>>();
    for (after, before) in [
        (&refused_after, &exported),
        (&offline_after, &offline_before),
    ] {
        assert_eq!(after["draft"], before["draft"], "linked draft changed");
        assert_eq!(
            after["linked"], before["linked"],
            "linked attachment row changed"
        );
        assert_eq!(
            after["linked_file"], before["linked_file"],
            "linked bytes changed"
        );
    }
    assert_eq!(
        offline_after["pushes"][LOST],
        offline_before["pushes"][LOST]
    );
    assert_eq!(
        refused_after["collectable_file"],
        exported["collectable_file"]
    );
    rig.record("pre-admission-violations", &json!(violations));
    assert!(
        violations.is_empty(),
        "before admission, both restored branches must preserve selected queue rows, attempt counters and attachment bytes; {} differences (pre-admission-violations.json)",
        violations.len(),
    );
}
