use super::*;

// На схеме до 0235 доказательства нет. Ошибка чтения существующей таблицы
// всегда проваливает тест, даже когда ожидается отсутствие связи.
pub(super) async fn rows(pool: &PgPool) -> Vec<(Uuid, Uuid, i16, Option<i16>)> {
    let present: bool =
        sqlx::query_scalar("select to_regclass('go_native_input_probes') is not null")
            .fetch_one(pool)
            .await
            .unwrap();
    if !present {
        return Vec::new();
    }
    sqlx::query_as(
        "select issuance_id,request_id,format_version,proof_version from go_native_input_probes",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn only_the_issued_ready_probe_survives_until_purge() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool.clone()).await;
    let draft = n.draft("synthetic original probe");
    n.submit(&draft).await;
    let (old, first, _) = n.observed_ticket(&draft, None).await;
    let (ticket, request, offer) = n.observed_ticket(&draft, None).await;
    assert_ne!(first, request);
    assert_ne!(offer, request);
    assert!(!request.is_nil());
    assert!(matches!(
        n.issue(old).await,
        Err(testkit::NativeGrantError::StaleScope)
    ));
    assert!(rows(&pool).await.is_empty());
    let grant = n.issue(ticket).await.unwrap();
    assert_eq!(grant.issuance_id(), offer);
    assert_after_issue_charge(&n, &draft).await;
    let intent: Uuid = sqlx::query_scalar(
        "select issuance_id from go_native_transfer_intents where command_id=$1",
    )
    .bind(draft.command)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(intent, offer);
    assert_eq!(
        rows(&pool).await,
        [(offer, request, 1, None)],
        "missing original Ready association"
    );

    let error = sqlx::query("update go_native_input_probes set request_id=$1 where issuance_id=$2")
        .bind(first)
        .bind(offer)
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().message(),
        "native Go reservation is immutable"
    );
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 1);
    assert_eq!(rows(&pool).await, [(offer, request, 1, None)]);
    let f = &n.g.f;
    trash_reserved_chat(f, n.conversation).await;
    assert_eq!(rows(&pool).await, [(offer, request, 1, None)]);
    purge_reserved_chat(f, n.conversation).await;
    assert!(rows(&pool).await.is_empty());
    assert_eq!(
        archived_intent_workload(f).await,
        [(
            n.binding.usage_source.clone(),
            Some(n.binding.source_profile_id.parse().unwrap()),
            1
        )]
    );
    shutdown(n).await;
}

async fn insert(pool: &PgPool, offer: Uuid, request: Uuid, format: i16, proof: Option<i16>) {
    sqlx::query(
        "insert into go_native_input_probes(issuance_id,request_id,format_version,proof_version)
        values($1,$2,$3,$4)",
    )
    .bind(offer)
    .bind(request)
    .bind(format)
    .bind(proof)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn request_collision_rolls_back_the_whole_new_issue() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool.clone()).await;
    let draft = n.draft("synthetic collision");
    n.submit(&draft).await;
    let (ticket, request, _) = n.observed_ticket(&draft, None).await;

    // Другой оплаченный ввод уже занял UUID запроса.
    let f = &n.g.f;
    let (conversation, execution) = target(f, &n.binding).await;
    let other = input(conversation, execution, &n.binding);
    let operation_id = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    start(f, &mut tx, conversation, execution, &n.binding).await;
    reserve(f, &mut tx, conversation, operation_id, &other)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let offer = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    let key = testkit::NativeOperationKey {
        conversation,
        operation_id,
        command: &other,
    };
    assert_eq!(
        record_intent(f, &mut tx, n.control(), key, offer).await,
        Some(testkit::TransferIntentResult::Recorded)
    );
    tx.commit().await.unwrap();
    insert(&pool, offer, request, 1, None).await;

    let before = grant_counts(&n).await;
    assert!(matches!(
        n.issue(ticket).await,
        Err(testkit::NativeGrantError::Refused)
    ));
    for alias in [offer, request] {
        let reused = n.ready_ticket_with_offer(&draft, Some(alias)).await;
        assert!(matches!(
            n.issue(reused).await,
            Err(testkit::NativeGrantError::Refused)
        ));
    }
    assert_eq!(rows(&pool).await, [(offer, request, 1, None)]);
    let after = grant_counts(&n).await;
    assert_eq!(after.intents, 0);
    assert_eq!(after.input_events, before.input_events);
    assert_eq!(after.assignments, before.assignments);
    assert_eq!(after.next_seq, before.next_seq);
    let state: (String, String, String) = sqlx::query_as(
        "select i.state,q.run_slot,a.state from inputs i join queue_state q using(conversation_id)
         join quota_turn_assignments a on a.turn_id=i.command_id where i.id=$1",
    )
    .bind(draft.input)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, ("queued".into(), "free".into(), "assigned".into()));
    let marker = send_marker(&n).await;
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        0
    );

    let fresh = n.ready_ticket(&draft).await;
    drop(n.issue(fresh).await.unwrap());
    assert_eq!(rows(&pool).await.len(), 2);
    trash_reserved_chat(&n.g.f, n.conversation).await;
    purge_reserved_chat(&n.g.f, n.conversation).await;
    assert_eq!(rows(&pool).await, [(offer, request, 1, None)]);
    shutdown(n).await;
}

#[tokio::test]
async fn cj_stop_during_association_write_rolls_back_issue() {
    use canterlot_hub::grpc::Ingest as _;

    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool.clone()).await;
    let draft = n.draft("synthetic blocked association");
    n.submit(&draft).await;
    let before = grant_counts(&n).await;
    let ticket = n.ready_ticket(&draft).await;
    let mut holder = pool.begin().await.unwrap();
    let pid = locks::pid(&mut holder).await;
    sqlx::query("lock table go_native_input_probes in share mode")
        .execute(&mut *holder)
        .await
        .unwrap();
    // Стоп проходит через обычную публикацию, пока выдача уже записала
    // намерение и события, но ещё не завершила запись пробы.
    let stop = async {
        wait_blocking_query(&pool, pid, "insert into go_native_input_probes%").await;
        let error = Ingest::new(pool.clone())
            .cj_records(
                n.g.f.machine.machine_id,
                &n.credential(),
                pb::JournalRecords {
                    journal_id: n.cj.to_string(),
                    records: vec![pb::JournalRecord {
                        seq: 2,
                        body: Some(pb::RecordBody { body: None }),
                    }],
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.message(), "unknown_record");
        let reason: String =
            sqlx::query_scalar("select reason from journal_stops where journal_id=$1 and seq=2")
                .bind(n.cj)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reason, "unknown_record");
        holder.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(n.issue(ticket), stop);
    assert!(matches!(result, Err(testkit::NativeGrantError::Refused)));
    assert!(rows(&pool).await.is_empty());
    let after = grant_counts(&n).await;
    assert_eq!(after.intents, 0);
    assert_eq!(after.input_events, before.input_events);
    assert_eq!(input_row(&n, draft.input).await.0, "queued");
    shutdown(n).await;
}

#[derive(Clone, Copy)]
enum Damage {
    Missing,
    Request,
    Format,
    Proof,
}

async fn damage(pool: &PgPool, damage: Damage, offer: Uuid, request: Uuid) {
    assert_eq!(rows(pool).await, [(offer, request, 1, None)]);
    sqlx::query("delete from go_native_input_probes where issuance_id=$1")
        .bind(offer)
        .execute(pool)
        .await
        .unwrap();
    match damage {
        Damage::Missing => (),
        Damage::Request => insert(pool, offer, Uuid::now_v7(), 1, None).await,
        Damage::Format => insert(pool, offer, request, 2, None).await,
        Damage::Proof => insert(pool, offer, request, 1, Some(1)).await,
    }
}

async fn refuse_enqueue(pool: PgPool, change: Damage) {
    let mut n = GrantNative::new(pool.clone()).await;
    let draft = n.draft("synthetic refused enqueue");
    n.submit(&draft).await;
    let (ticket, request, offer) = n.observed_ticket(&draft, None).await;
    let grant = n.issue(ticket).await.unwrap();
    damage(&pool, change, offer, request).await;
    let before = rows(&pool).await;
    let error = grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap_err();
    assert!(
        matches!(error, testkit::NativeGrantError::Refused),
        "{error:?}"
    );
    assert_eq!(rows(&pool).await, before);
    assert_after_issue_charge(&n, &draft).await;
    let marker = send_marker(&n).await;
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        0
    );
    shutdown(n).await;
}

#[tokio::test]
async fn missing_probe_cannot_enqueue() {
    let pool = testkit::db().await;
    refuse_enqueue(pool, Damage::Missing).await;
}

#[tokio::test]
async fn different_probe_cannot_enqueue() {
    let pool = testkit::db().await;
    refuse_enqueue(pool, Damage::Request).await;
}

#[tokio::test]
async fn unsupported_format_cannot_enqueue() {
    let pool = testkit::db().await;
    refuse_enqueue(pool, Damage::Format).await;
}

#[tokio::test]
async fn unnegotiated_proof_version_cannot_enqueue() {
    let pool = testkit::db().await;
    refuse_enqueue(pool, Damage::Proof).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn dequeue_rechecks_the_exact_request_after_enqueue() {
    let pool = testkit::db().await;
    let mut n = GrantNative::new(pool.clone()).await;
    let draft = n.draft("synthetic dequeue");
    n.submit(&draft).await;
    let (ticket, request, offer) = n.observed_ticket(&draft, None).await;
    let grant = n.issue(ticket).await.unwrap();
    let pause =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let resume = timeout(WAIT, pause).await.unwrap().unwrap();
    damage(&pool, Damage::Request, offer, request).await;
    let marker = send_marker(&n).await;
    resume.send(()).unwrap();
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        0
    );
    assert_after_issue_charge(&n, &draft).await;
    assert_control_alive(&mut n.g.f.peer, 101).await;
    shutdown(n).await;
}

#[sqlx::test(migrations = false)]
async fn upgrade_keeps_old_issuance_unattributed_and_blocks_downgrade(pool: PgPool) {
    use canterlot_hub::db::{MIGRATOR, SchemaNewer, schema_newer_than};
    use sqlx::migrate::{MigrateError, Migrator};
    let through = |v| Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= v)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    let old = through(234);
    old.run(&pool).await.unwrap();
    let mut n = GrantNative::new(pool.clone()).await;
    let draft = n.draft("synthetic legacy");
    n.submit(&draft).await;
    let offer = Uuid::now_v7();
    let ticket = n.ready_ticket_with_offer(&draft, Some(offer)).await;
    n.issue_low_level(&draft, offer).await;
    assert_after_issue_charge(&n, &draft).await;
    let new = through(235);
    new.run(&pool).await.unwrap();
    assert_eq!(schema_newer_than(&pool, &new).await.unwrap(), None);
    assert_eq!(
        schema_newer_than(&pool, &old).await.unwrap(),
        Some(SchemaNewer { from: 235, to: 234 })
    );
    assert!(matches!(
        old.run(&pool).await,
        Err(MigrateError::VersionMissing(235))
    ));
    let columns: Vec<String> = sqlx::query_scalar(
        "select column_name::text from information_schema.columns
         where table_schema='public' and table_name='go_native_input_probes' order by ordinal_position")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(
        columns,
        [
            "issuance_id",
            "request_id",
            "format_version",
            "proof_version"
        ]
    );
    for invalid in [Uuid::nil(), offer] {
        let err = sqlx::query(
            "insert into go_native_input_probes(issuance_id,request_id,format_version) values($1,$2,1)")
            .bind(offer).bind(invalid).execute(&pool).await.unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().code().as_deref(),
            Some("23514")
        );
    }
    assert!(rows(&pool).await.is_empty());
    assert!(matches!(
        n.issue(ticket).await,
        Err(testkit::NativeGrantError::AlreadyIssued)
    ));
    assert!(rows(&pool).await.is_empty());
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}
