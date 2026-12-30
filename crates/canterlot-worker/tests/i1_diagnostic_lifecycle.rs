//! Один настоящий процесс воркера и синтетический хаб: теряем квитанцию,
//! прерываем процесс и проверяем устойчивый номер вместе со счётчиком потерь.
#[path = "i1_diagnostic_lifecycle/wire.rs"]
mod wire;

use canterlot_hub::{diagnostics::history::Source, testkit};
use canterlot_proto::worker::v1::{ControlDown, DiagnosticAck, DiagnosticBatch, control_down};
use sqlx::PgPool;
use std::fs;
use uuid::Uuid;

async fn fixture(pool: &PgPool) -> (wire::Fixture, Source) {
    let f = wire::Fixture::new(true);
    let s = testkit::seed(pool).await;
    sqlx::query(
        "insert into installation(installation_id,restore_generation,owner_id) values($1,$2,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(f.generation)
    .bind(s.owner_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("update machines set cj_journal_id=$1 where id=$2")
        .bind(f.journal)
        .bind(s.machine_id)
        .execute(pool)
        .await
        .unwrap();
    let a = Source::fixture(
        s.machine_id,
        f.generation,
        f.journal,
        Uuid::now_v7(),
        s.credential_digest(),
    );
    a.open(pool).await.unwrap();
    a.close(pool, "stream_end").await.unwrap();
    let snapshot = serde_json::json!({"journal":f.journal,"restore":f.generation,"seq":0,"lost":1,
        "facts":[{"origin":a.connection,"code":3,"count":7,"observed_at_ms":canterlot_worker::machine::now_ms()}],"pending":null});
    fs::write(
        f.root.path().join("store/diagnostics.json"),
        snapshot.to_string(),
    )
    .unwrap();
    (f, a)
}
async fn totals(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as("select coalesce((select lost from diagnostic_cursors),0),
        coalesce((select sum(occurrences)::bigint from diagnostic_facts where code='journal_refused'),0)").fetch_one(pool).await.unwrap()
}
async fn ack(out: &wire::Downlink, ack: DiagnosticAck) {
    out.send(Ok(ControlDown {
        msg: Some(control_down::Msg::DiagnosticAck(ack)),
    }))
    .await
    .unwrap();
}
async fn interruption(pool: PgPool, blocked: bool) {
    let (mut f, mut source) = fixture(&pool).await;
    let root = f.root.path();
    let temporary = root.join("store/diagnostics.tmp");
    if blocked {
        fs::create_dir(&temporary).unwrap();
    }
    let log = root.join("first.log");
    let mut child = wire::launch(root, &log);
    let (hello, out) = wire::step(&mut child, &log, "hello", wire::hello(&mut f.events)).await;
    source.connection = hello.connection_id.parse().unwrap();
    source.open(&pool).await.unwrap();
    let mut offers = wire::step(
        &mut child,
        &log,
        "cancel while publishing",
        wire::command_receipt(&mut f.events, &out, 1),
    )
    .await;
    if !blocked {
        if offers.is_empty() {
            offers.push(
                wire::step(
                    &mut child,
                    &log,
                    "first batch",
                    wire::next_batch(&mut f.events),
                )
                .await,
            );
        }
        let persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("store/diagnostics.json")).unwrap())
                .unwrap();
        assert_eq!(persisted["pending"]["seq"], offers[0].seq);
        assert!(source.ingest(&pool, &offers[0]).await.unwrap().accepted);
        // Пакет принят, квитанцию не отправляем.
        assert_eq!(totals(&pool).await, (1, 7));
    }
    wire::stop(&mut child).await;
    drop(out);
    offers.extend(wire::drain_closed(&mut f.events).await);
    if blocked {
        assert!(offers.is_empty(), "offered before durable publication");
        assert_eq!(totals(&pool).await, (0, 0));
        fs::remove_dir(&temporary).unwrap();
    }
    let log = root.join("second.log");
    let mut child = wire::launch(root, &log);
    let (replacement, out) =
        wire::step(&mut child, &log, "replacement", wire::hello(&mut f.events)).await;
    assert_ne!(hello.connection_id, replacement.connection_id);
    assert_eq!(hello.cj_journal_id, replacement.cj_journal_id);
    source.connection = replacement.connection_id.parse().unwrap();
    source.open(&pool).await.unwrap();
    let batch = wire::step(&mut child, &log, "replay", wire::next_batch(&mut f.events)).await;
    assert_eq!((batch.seq, batch.count, batch.lost), (1, 7, 1));
    for mut old in offers {
        old.connection_id.clone_from(&batch.connection_id);
        assert_eq!(old, batch);
    }
    let receipt = source.ingest(&pool, &batch).await.unwrap();
    assert!(receipt.accepted);
    ack(&out, receipt).await;
    wire::step(
        &mut child,
        &log,
        "cancel after recovery",
        wire::command_receipt(&mut f.events, &out, 2),
    )
    .await;
    wire::stop(&mut child).await;
    assert_eq!(totals(&pool).await, (1, 7));
}
#[tokio::test]
async fn durable_loss_and_uid_survive_interruption_with_publication_blocked() {
    let pool = canterlot_hub::testkit::db().await;
    interruption(pool, true).await;
}
#[tokio::test]
async fn already_persisted_batch_conserves_occurrences_after_ack_loss() {
    let pool = canterlot_hub::testkit::db().await;
    interruption(pool, false).await;
}
#[tokio::test]
async fn diagnostic_delivery_resumes_after_four_failed_stores_on_same_control() {
    let pool = canterlot_hub::testkit::db().await;
    let (mut f, mut source) = fixture(&pool).await;
    let root = f.root.path();
    let log = root.join("retry.log");
    let mut child = wire::launch(root, &log);
    let (hello, out) = wire::step(&mut child, &log, "hello", wire::hello(&mut f.events)).await;
    source.connection = hello.connection_id.parse().unwrap();
    source.open(&pool).await.unwrap();
    sqlx::raw_sql(
        "create function fail_store() returns trigger language plpgsql as $$
        begin raise exception 'synthetic diagnostic store unavailable'; end $$;
        create constraint trigger fail_diagnostic after insert on diagnostic_facts
        deferrable initially deferred for each row execute function fail_store();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut attempts: Vec<DiagnosticBatch> = wire::step(
        &mut child,
        &log,
        "cancel during outage",
        wire::command_receipt(&mut f.events, &out, 1),
    )
    .await;
    while attempts.len() < 4 {
        attempts.push(wire::step(&mut child, &log, "retry", wire::next_batch(&mut f.events)).await);
    }
    for batch in &attempts {
        assert_eq!(batch, &attempts[0]);
        let error = source.ingest(&pool, batch).await.unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().message(),
            "synthetic diagnostic store unavailable"
        );
    }
    assert_eq!(totals(&pool).await, (0, 0));
    let more = wire::step(
        &mut child,
        &log,
        "cancel after four failures",
        wire::command_receipt(&mut f.events, &out, 2),
    )
    .await;
    assert!(more.iter().all(|b| b == &attempts[0]));
    sqlx::query("drop trigger fail_diagnostic on diagnostic_facts")
        .execute(&pool)
        .await
        .unwrap();
    let batch = wire::step(
        &mut child,
        &log,
        "retry after recovery",
        wire::next_batch(&mut f.events),
    )
    .await;
    assert_eq!(batch, attempts[0]);
    ack(&out, source.ingest(&pool, &batch).await.unwrap()).await;
    wire::step(
        &mut child,
        &log,
        "cancel after recovery",
        wire::command_receipt(&mut f.events, &out, 3),
    )
    .await;
    wire::stop(&mut child).await;
    assert_eq!(totals(&pool).await, (1, 7));
}
#[tokio::test]
async fn old_hub_does_not_receive_a_batch() {
    let mut f = wire::Fixture::new(false);
    let root = f.root.path();
    let log = root.join("old.log");
    let mut child = wire::launch(root, &log);
    let (hello, out) = wire::step(&mut child, &log, "hello", wire::hello(&mut f.events)).await;
    assert!(
        hello
            .optional_capabilities
            .iter()
            .any(|c| c == canterlot_proto::diagnostics::CAPABILITY)
    );
    assert!(
        wire::step(
            &mut child,
            &log,
            "cancel",
            wire::command_receipt(&mut f.events, &out, 1)
        )
        .await
        .is_empty()
    );
    wire::stop(&mut child).await;
    assert!(wire::drain_closed(&mut f.events).await.is_empty());
}
