use super::*;
use quota_turns::TurnCompletion;
use serde_json::Value;

async fn single_turn(
    f: Fixture,
    binding: pb::GoNativeExecutionBinding,
    manual_compact: bool,
) -> ReservedPaid {
    policy(&f, 100.0, 63.5, 5).await;
    let (conversation, execution) = target(&f, &binding).await;
    let command = if manual_compact {
        compact(execution, &binding)
    } else {
        input(conversation, execution, &binding)
    };
    let operation = Uuid::now_v7();
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    let first = reserve(&f, &mut tx, conversation, operation, &command)
        .await
        .unwrap();
    let assignment = first.assignment.unwrap();
    assert_eq!(assignment.billing, TurnBilling::Paid);
    assert_eq!(assignment.turn_id, first.command_id);
    tx.commit().await.unwrap();
    assert_eq!(workload(&f).await.active_paid, 1);
    ReservedPaid {
        fixture: f,
        binding,
        conversation,
        operation,
        command,
    }
}

async fn saved(r: &ReservedPaid) -> Value {
    let rows: Vec<Value> = sqlx::query_scalar(
        "select to_jsonb(a) from quota_turn_assignments a where conversation_id=$1",
    )
    .bind(r.conversation)
    .fetch_all(&r.fixture.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["turn_id"], r.command.command_id);
    rows.into_iter().next().unwrap()
}

async fn replay_and_record(r: &ReservedPaid) {
    use testkit::TransferIntentResult::{AlreadyRecorded, Recorded};
    let f = &r.fixture;
    let before = saved(r).await;
    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        reserve(f, &mut tx, r.conversation, r.operation, &r.command)
            .await
            .unwrap()
            .command_id,
        r.command_id()
    );
    tx.commit().await.unwrap();
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let issuance = Uuid::now_v7();
    for expected in [Recorded, AlreadyRecorded] {
        let mut tx = f.pool.begin().await.unwrap();
        assert_eq!(
            record_intent(f, &mut tx, control, r.key(), issuance).await,
            Some(expected)
        );
        tx.commit().await.unwrap();
        assert_eq!(saved(r).await, before);
    }
}

// Журнал нативных операций ещё не подключён. Завершаем настоящее назначение
// напрямую, чтобы проверить границу опроса без имитации доставки команды.
async fn complete_directly(r: &ReservedPaid) {
    let f = &r.fixture;
    let mut tx = f.pool.begin().await.unwrap();
    let owner = f.scope().owner;
    assert!(matches!(
        quota_turns::complete_turn_in_tx(&mut tx, owner, r.command_id(), f.now().await)
            .await
            .unwrap(),
        TurnCompletion::Completed {
            completion_seq: Some(1),
            advanced_completion: true,
            ..
        }
    ));
    assert!(matches!(
        quota_turns::complete_turn_in_tx(&mut tx, owner, r.command_id(), f.now().await)
            .await
            .unwrap(),
        TurnCompletion::Replayed { .. }
    ));
    tx.commit().await.unwrap();
}

async fn counters(f: &Fixture) -> (i64, i64, i64, u64, u64) {
    let state = f.quota_counts().await.2;
    let count = sqlx::query_scalar(
        "select coalesce(sum(outstanding_paid),0)::bigint from go_completed_paid_workload
          where owner_id=$1 and provider='opencode' and account=$2 and not synthetic",
    )
    .bind(f.scope().owner)
    .bind(MAIN.1)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let load = workload(f).await;
    (
        state.completion_seq,
        state.covered_completion_seq,
        count,
        load.active_paid,
        load.awaiting_reflection_paid,
    )
}

async fn assert_retirement(manual_compact: bool) {
    let (f, binding) = named_fixture(testkit::db().await).await;
    let r = single_turn(f, binding, manual_compact).await;
    let f = &r.fixture;
    let source = saved(&r).await;
    let epoch: Uuid = sqlx::query_scalar(
        "select activation_epoch from go_native_reservations where command_id=$1",
    )
    .bind(r.command_id())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_ne!(r.binding.source_profile_id, r.binding.native_profile_id);
    assert_eq!(source["account"], MAIN.1);
    assert_eq!(source["owner_id"], f.scope().owner.to_string());
    assert_eq!(source["subscription"], "opencode");
    assert!(source["confirmed_source_pin_id"].is_null());
    assert!(source["through_pin_id"].is_null());
    replay_and_record(&r).await;
    assert_eq!(counters(f).await, (0, 0, 0, 1, 0));

    let now = f.now().await;
    let early = f.begin_at(MAIN.1, now, now + TimeDelta::minutes(1)).await;
    complete_directly(&r).await;
    assert_eq!(counters(f).await, (1, 0, 1, 0, 1));
    let now = f.now().await;
    assert!(matches!(
        f.record(&success(&early, now), now).await,
        RecordedPollReply::Published { snapshot, .. } if snapshot.completion_boundary == 0
    ));
    assert_eq!(counters(f).await, (1, 0, 1, 0, 1));

    let poll = reading_now(f).await;
    assert_eq!(poll.completion_boundary, 1);
    let mut tx = f.pool.begin().await.unwrap();
    go_usage::lock_poll_pair_in_tx(&mut tx, f.scope().owner, MAIN.1)
        .await
        .unwrap();
    assert!(
        go_usage::has_current_named_provenance_in_tx(
            &mut tx,
            f.scope().owner,
            MAIN.1,
            poll.attempt
        )
        .await
        .unwrap()
    );
    tx.commit().await.unwrap();
    assert_eq!(
        counters(f).await,
        (1, 1, 0, 0, 0),
        "covering poll must retire one paid completion"
    );
    assert_eq!(
        source["completion_machine_id"],
        f.scope().machine.to_string()
    );
    assert_eq!(source["completion_profile_id"], r.binding.source_profile_id);
    assert_eq!(
        source["completion_binding_revision"],
        r.binding.source_binding_revision
    );
    assert_eq!(
        source["completion_account_revision"],
        r.binding.account_revision
    );
    assert_eq!(source["completion_activation_epoch"], epoch.to_string());
    assert_eq!(
        source["completion_restore_generation"],
        f.scope().restore.to_string()
    );
    reading_now(f).await;
    assert_eq!(counters(f).await, (1, 1, 0, 0, 0));
    assert_eq!(saved(&r).await["completion_seq"], 1);
}

#[tokio::test]
async fn paid_input_retires_on_first_covering_poll() {
    assert_retirement(false).await;
}

#[tokio::test]
async fn paid_compact_retires_on_first_covering_poll() {
    assert_retirement(true).await;
}

#[tokio::test]
async fn paid_registration_pins_usage_profile_before_intent() {
    let (f, binding) = named_fixture(testkit::db().await).await;
    let r = single_turn(f, binding, false).await;
    let row = saved(&r).await;
    assert_eq!(row["completion_profile_id"], r.binding.source_profile_id);
    assert_ne!(row["completion_profile_id"], r.binding.native_profile_id);
}

#[tokio::test]
async fn stale_source_refuses_new_charge_atomically() {
    let (f, binding) = named_fixture(testkit::db().await).await;
    let (conversation, execution) = target(&f, &binding).await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    tx.commit().await.unwrap();
    sqlx::query(
        "update go_account_revisions set revision=revision+1 where machine_id=$1 and account=$2",
    )
    .bind(f.scope().machine)
    .bind(MAIN.1)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    for cmd in [
        input(conversation, execution, &binding),
        compact(execution, &binding),
    ] {
        assert!(
            reserve(&f, &mut tx, conversation, Uuid::now_v7(), &cmd)
                .await
                .is_none()
        );
    }
    tx.commit().await.unwrap();
    let counts: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from commands where conversation_id=$1),
                (select count(*) from go_native_reservations where conversation_id=$1),
                (select count(*) from quota_turn_assignments where conversation_id=$1)",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1, 0));
    assert_eq!(counters(&f).await, (0, 0, 0, 0, 0));
}

#[tokio::test]
async fn free_assignment_has_no_paid_source_or_completion_charge() {
    let (f, mut binding) = named_fixture(testkit::db().await).await;
    binding.pricing = pb::GoPricing::Free as i32;
    let (conversation, execution) = target(&f, &binding).await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    let cmd = input(conversation, execution, &binding);
    let turn = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &cmd)
        .await
        .unwrap()
        .command_id;
    tx.commit().await.unwrap();
    assert_eq!(workload(&f).await.free, 1);
    let fields: i32 = sqlx::query_scalar(
        "select num_nonnulls(completion_machine_id,completion_profile_id,completion_binding_revision,
          completion_account_revision,completion_activation_epoch,completion_restore_generation,
          confirmed_source_pin_id,through_pin_id) from quota_turn_assignments where turn_id=$1"
    ).bind(turn).fetch_one(&f.pool).await.unwrap();
    assert_eq!(fields, 0);
    let mut tx = f.pool.begin().await.unwrap();
    assert!(matches!(
        quota_turns::complete_turn_in_tx(&mut tx, f.scope().owner, turn, f.now().await)
            .await
            .unwrap(),
        TurnCompletion::Completed {
            completion_seq: None,
            advanced_completion: false,
            ..
        }
    ));
    tx.commit().await.unwrap();
    assert_eq!(workload(&f).await.free, 0);
    assert_eq!(counters(&f).await, (0, 0, 0, 0, 0));
}
