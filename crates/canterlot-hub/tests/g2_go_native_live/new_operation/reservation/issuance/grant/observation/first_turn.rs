use super::*;

fn data(hello: &pb::Hello) -> bool {
    hello.stream_kind == pb::StreamKind::Data as i32
}

fn fresh(hello: &mut pb::Hello) {
    hello.truncated = if data(hello) {
        Vec::new()
    } else {
        vec![pb::JournalTruncation {
            journal_id: hello.cj_journal_id.clone(),
            last_intact_seq: 0,
        }]
    };
    hello.cursors = vec![pb::JournalCursor {
        journal_id: hello.cj_journal_id.clone(),
        first_stored_seq: 1,
        last_seq: 0,
        acked_seq_known_to_worker: 0,
    }];
}

async fn issue(mut n: GrantNative) -> (GrantNative, GrantDraft, PersistedInputGrant) {
    let draft = n.draft("synthetic first turn");
    n.submit(&draft).await;
    let (ticket, _, _) = n.indicated_ticket(&draft, None, Some(true)).await;
    let grant = n.issue(ticket).await.unwrap();
    assert_after_issue_charge(&n, &draft).await;
    (n, draft, grant)
}

// Обе стороны Hello уже приняты до резервирования Start. Только после этого
// аутентифицированный Ingest фиксирует Stored(1) и Opened/Starting/Running(1..3).
async fn observe(n: GrantNative, stored: u64, running: u64, snapshots: Option<(u64, u64)>) {
    let (mut n, draft, grant) = issue(n).await;
    let pool = n.g.f.pool.clone();
    let command = n.stored_command(draft.command).await;
    let duplicate = grant.observer().unwrap();
    let pending = grant
        .observer()
        .unwrap()
        .start(&pool, &LimitsConfig::default(), WAIT)
        .await
        .expect("original Hello and applied Start should permit observation");
    let req = request(&mut n).await;
    let key = req.observation.as_ref().unwrap();
    assert_eq!(key.sj_journal_id, n.sj.to_string());
    assert_eq!(key.offer_id, grant.issuance_id().to_string());
    assert_eq!(
        key.correlation.as_ref().unwrap().command_id,
        draft.command.to_string()
    );
    let mut good = prevented(&n, &req);
    good.cj.as_mut().unwrap().last_seq = stored;
    good.sj.as_mut().unwrap().through_seq = Some(running);
    let mut short_cj = good.clone();
    let cj = short_cj.cj.as_mut().unwrap();
    cj.first_stored_seq = 1;
    cj.acked_seq_known_to_worker = 0;
    cj.last_seq = stored - 1;
    reply(&n, short_cj).await;
    let mut short_sj = good.clone();
    short_sj.sj.as_mut().unwrap().through_seq = Some(running - 1);
    reply(&n, short_sj).await;
    let mut early_intent = good.clone();
    early_intent.disposition = Disposition::Intent as i32;
    early_intent.receipt = Receipt::Unspecified as i32;
    early_intent.cj = None;
    let sj = early_intent.sj.as_mut().unwrap();
    sj.through_seq = None;
    sj.intent_seq = Some(running);
    reply(&n, early_intent).await;
    reply(&n, good.clone()).await;
    let result = pending.wait().await.expect("exact provisional cut");
    assert_eq!(
        result.reply, good,
        "accepted a cut below the stronger bound"
    );
    assert_eq!(result.cj_lower_bound.journal_id, n.cj.to_string());
    assert_eq!(result.cj_lower_bound.last_seq, stored);
    assert_eq!(result.sj_lower_bound.journal_id, n.sj.to_string());
    assert_eq!(result.sj_lower_bound.last_seq, running);
    assert_eq!(result.cj_hello.journal_id, n.cj.to_string());
    assert_eq!(result.cj_hello.acked_seq_known_to_worker, 0);
    assert_eq!(result.cj_hello.first_stored_seq, 1);
    assert_eq!(result.cj_hello.last_seq, snapshots.map_or(0, |pair| pair.0));
    assert_eq!(
        result.sj_hello.map(|c| (c.journal_id, c.last_seq)),
        snapshots.map(|pair| (n.sj.to_string(), pair.1))
    );
    assert_eq!(result.fence, GrantFence::Ready);
    assert_eq!(result.disposition, Disposition::Prevented);
    assert!(
        duplicate
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    assert!(
        grant
            .enqueue(&pool, n.control(), &LimitsConfig::default())
            .await
            .is_err()
    );
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.msg, Some(Down::GoNativeInputReconcileRequest(_))))
    );
    assert_eq!(n.stored_command(draft.command).await, command);
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn empty_cj_before_both_launch_journals_uses_applied_minima() {
    let pool = testkit::db().await;
    observe(
        GrantNative::with_hellos(pool, &[V1_PROOF], None, fresh).await,
        1,
        3,
        None,
    )
    .await;
}

#[tokio::test]
async fn pilot_cj_only_in_original_data_supports_new_sj() {
    let pool = testkit::db().await;
    let n = GrantNative::with_hellos(pool, &[V1_PROOF], None, |hello| {
        if data(hello) {
            fresh(hello);
        }
    })
    .await;
    observe(n, 1, 3, None).await;
}

#[tokio::test]
async fn control_only_cj_supports_new_sj() {
    let pool = testkit::db().await;
    let n = GrantNative::with_hellos(pool, &[V1_PROOF], None, |hello| {
        if data(hello) {
            hello.cursors.clear();
            hello.truncated.clear();
        } else {
            fresh(hello);
        }
    })
    .await;
    observe(n, 1, 3, None).await;
}

#[tokio::test]
async fn stronger_data_bounds_survive_control_backlog() {
    let pool = testkit::db().await;
    let n = GrantNative::with_hellos(pool, &[V1_PROOF], Some(Uuid::now_v7()), |hello| {
        if data(hello) {
            hello.cursors[0].last_seq = 4;
            hello.cursors[1].last_seq = 6;
        }
    })
    .await;
    observe(n, 4, 6, Some((4, 6))).await;
}

async fn refuse(n: GrantNative, draft: GrantDraft, grant: PersistedInputGrant) {
    assert!(
        grant
            .observer()
            .unwrap()
            .start(&n.g.f.pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none(),
        "untrustworthy evidence admitted"
    );
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

async fn refuse_data(pool: PgPool, setup: HelloSetup) {
    let n = GrantNative::with_hellos(pool, &[V1_PROOF], Some(Uuid::now_v7()), setup).await;
    let (n, draft, grant) = issue(n).await;
    refuse(n, draft, grant).await;
}

#[tokio::test]
async fn duplicate_data_cj_invalidates_control_backlog() {
    let pool = testkit::db().await;
    refuse_data(pool, |hello| {
        if data(hello) {
            hello.cursors.push(hello.cursors[0].clone());
        }
    })
    .await;
}

#[tokio::test]
async fn malformed_data_sj_invalidates_control_backlog() {
    let pool = testkit::db().await;
    refuse_data(pool, |hello| {
        if data(hello) {
            hello.cursors[1].first_stored_seq = 0;
        }
    })
    .await;
}

#[tokio::test]
async fn regressed_data_cj_invalidates_control_backlog() {
    let pool = testkit::db().await;
    refuse_data(pool, |hello| {
        if data(hello) {
            hello.cursors[0].last_seq = 0;
        }
    })
    .await;
}

#[tokio::test]
async fn other_data_cj_invalidates_control_backlog() {
    let pool = testkit::db().await;
    refuse_data(pool, |hello| {
        if data(hello) {
            hello.cj_journal_id = Uuid::now_v7().to_string();
        }
    })
    .await;
}

#[tokio::test]
async fn other_data_boot_invalidates_control_backlog() {
    let pool = testkit::db().await;
    refuse_data(pool, |hello| {
        if data(hello) {
            hello.boot_id = Uuid::now_v7().to_string();
        }
    })
    .await;
}

#[tokio::test]
async fn replacement_before_ready_cannot_upgrade_missing_cj() {
    let pool = testkit::db().await;
    let mut n = GrantNative::with_offers(pool, &[V1_PROOF]).await;
    drop(n.g.data_tx.take());
    wait_data_detached(&n).await;
    fresh(&mut n.g.data_hello);
    n.g.attach_replacement_data().await;
    let (n, draft, grant) = issue(n).await;
    refuse(n, draft, grant).await;
}

#[tokio::test]
async fn new_sj_cannot_borrow_start_from_another_control_incarnation() {
    let pool = testkit::db().await;
    let n = GrantNative::with_hellos(pool, &[V1_PROOF], None, fresh).await;
    let (n, draft, grant) = issue(n).await;
    change_start_control(&n).await;
    refuse(n, draft, grant).await;
}

#[tokio::test]
async fn missing_launch_running_refuses_even_with_backlog() {
    let pool = testkit::db().await;
    let (n, draft, grant) = issued(pool).await;
    let removed =
        sqlx::query("delete from go_native_journal_facts where command_id=$1 and fact='running'")
            .bind(n.start.command_id.parse::<Uuid>().unwrap())
            .execute(&n.g.f.pool)
            .await
            .unwrap();
    assert_eq!(removed.rows_affected(), 1);
    refuse(n, draft, grant).await;
}

#[tokio::test]
async fn disputed_start_defeats_buffered_reply_on_new_sj() {
    let pool = testkit::db().await;
    let n = GrantNative::with_hellos(pool, &[V1_PROOF], None, fresh).await;
    let (mut n, draft, grant) = issue(n).await;
    let pending = grant
        .observer()
        .unwrap()
        .start(&n.g.f.pool, &LimitsConfig::default(), WAIT)
        .await
        .expect("original Hello and applied Start should permit observation");
    let req = request(&mut n).await;
    reply(&n, prevented(&n, &req)).await;
    assert_control_alive(&mut n.g.f.peer, 811).await;
    sqlx::query("insert into go_native_journal_facts(command_id,fact,journal_id,seq) values ($1,'disputed',$2,1)")
        .bind(n.start.command_id.parse::<Uuid>().unwrap()).bind(n.cj)
        .execute(&n.g.f.pool).await.unwrap();
    assert!(pending.wait().await.is_none());
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn malformed_control_cj_cannot_be_repaired_by_data() {
    let pool = testkit::db().await;
    refuse_data(pool, |hello| {
        hello.cursors[0].acked_seq_known_to_worker = if data(hello) { 0 } else { 2 };
    })
    .await;
}

async fn change_start_control(n: &GrantNative) {
    let changed = sqlx::query(
        "with old as (delete from go_native_transfer_intents where command_id=$1 returning *)
         insert into go_native_transfer_intents
         select command_id,issuance_id,dispatch_attempt,connection_id,$2,
                report_generation,restore_generation,source_profile_id,created_at from old",
    )
    .bind(n.start.command_id.parse::<Uuid>().unwrap())
    .bind(Uuid::now_v7())
    .execute(&n.g.f.pool)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
}

#[tokio::test]
async fn stale_start_before_probe_cannot_establish_new_sj() {
    let pool = testkit::db().await;
    let n = GrantNative::with_hellos(pool, &[V1_PROOF], None, fresh).await;
    change_start_control(&n).await;
    let (n, draft, grant) = issue(n).await;
    refuse(n, draft, grant).await;
}

#[tokio::test]
async fn pilot_cj_only_in_data_can_cover_historical_start_with_sj() {
    let pool = testkit::db().await;
    let n = GrantNative::with_hellos(pool, &[V1_PROOF], Some(Uuid::now_v7()), |hello| {
        if data(hello) {
            hello.cursors.push(pb::JournalCursor {
                journal_id: hello.cj_journal_id.clone(),
                first_stored_seq: 1,
                last_seq: 1,
                acked_seq_known_to_worker: 0,
            });
        } else {
            hello.cursors.remove(0);
        }
    })
    .await;
    change_start_control(&n).await;
    observe(n, 1, 3, Some((1, 3))).await;
}

#[tokio::test]
async fn data_ack_ahead_of_accepted_commit_cannot_supply_a_bound() {
    let pool = testkit::db().await;
    refuse_data(pool, |hello| {
        if data(hello) {
            hello.cursors[0].acked_seq_known_to_worker = 1;
            hello.cursors[0].first_stored_seq = 2;
        }
    })
    .await;
}

#[tokio::test]
async fn cj_open_checkpoint_cannot_exceed_original_cj() {
    let pool = testkit::db().await;
    refuse_data(pool, |hello| {
        if data(hello) {
            hello.truncated.clear();
        } else {
            hello.truncated.push(pb::JournalTruncation {
                journal_id: hello.cj_journal_id.clone(),
                last_intact_seq: 2,
            });
        }
    })
    .await;
}
