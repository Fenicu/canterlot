use super::*;

const RENAMED: &str = "usage-renamed";
const INDEPENDENT: &str = "usage-independent";
const MAIN_PROFILE: u128 = 10;
const MAIN_REVISION: u128 = 20;
const INDEPENDENT_PROFILE: u128 = 50;
const INDEPENDENT_REVISION: u128 = 60;
const REPLACEMENT_PROFILE: u128 = 310;
const REPLACEMENT_REVISION: u128 = 320;
const ROTATED_REVISION: u128 = 21;

fn declaration(account: &str, profile: Uuid, revision: Uuid) -> pb::GoSourceDeclaration {
    pb::GoSourceDeclaration {
        account: account.into(),
        profile_id: profile.to_string(),
        binding_revision: revision.to_string(),
        source_state: pb::GoSourceState::Ready as i32,
    }
}

fn declarations_for(accounts: &[(&str, Uuid, Uuid)]) -> pb::GoDeclarations {
    pb::GoDeclarations {
        schema_version: V1_SCHEMA,
        sources: accounts
            .iter()
            .map(|(account, profile, revision)| declaration(account, *profile, *revision))
            .collect(),
        launches: Vec::new(),
    }
}

fn paid_entry(name: &str, index: u128, usage_source: &str) -> pb::GoNativeCatalogEntry {
    entry(
        name,
        "opencode",
        index,
        usage_source,
        pb::GoCatalogState::Ready,
        vec![model(MODEL, &["medium", "high"], "medium")],
    )
}

fn catalog_of(entries: Vec<pb::GoNativeCatalogEntry>) -> pb::GoNativeCatalog {
    pb::GoNativeCatalog {
        pending_profiles: Vec::new(),
        schema_version: SCHEMA_VERSION,
        entries,
    }
}

async fn activate_account(f: &Fixture, account: &str) {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
         values($1,'opencode',$2,'named','fresh',clock_timestamp(),$3,$4)",
    )
    .bind(f.scope().owner)
    .bind(account)
    .bind(Uuid::now_v7())
    .bind(f.scope().machine)
    .execute(&f.pool)
    .await
    .unwrap();
}

async fn bind_profile(
    f: &Fixture,
    receipt: &ApprovalReceipt,
    profile: &str,
) -> pb::GoNativeExecutionBinding {
    let candidate = resolve(
        &f.pool,
        &f.hub,
        f.scope().owner,
        f.scope().machine,
        f.scope().control,
        f.scope().restore,
        profile,
    )
    .await
    .expect("candidate");
    let pair_generation: i64 = sqlx::query_scalar(
        "select pair_generation from go_native_owner_approvals where request_id=$1",
    )
    .bind(receipt.request_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    pb::GoNativeExecutionBinding {
        profile_name: candidate.profile_name,
        harness: candidate.harness,
        native_profile_id: candidate.native_profile_id.to_string(),
        native_revision: candidate.native_revision.to_string(),
        usage_source: candidate.usage_source,
        source_profile_id: candidate.source_profile_id.to_string(),
        source_binding_revision: candidate.source_binding_revision.to_string(),
        account_revision: candidate.account_revision,
        pair_generation,
        approval_request_id: receipt.request_id.to_string(),
        restore_generation: f.scope().restore.to_string(),
        target_machine_id: f.scope().machine.to_string(),
        model: MODEL.into(),
        pricing: pb::GoPricing::Paid as i32,
    }
}

async fn set_monthly(f: &Fixture, monthly: f64) {
    sqlx::query(
        "update owners set routing_policy=jsonb_set(
             routing_policy,'{providers,opencode,max_monthly_percent}',to_jsonb($2::float8))
          where id=$1",
    )
    .bind(f.scope().owner)
    .bind(monthly)
    .execute(&f.pool)
    .await
    .unwrap();
}

async fn check_at(f: &Fixture, binding: &pb::GoNativeExecutionBinding, monthly: f64) -> Decision {
    set_monthly(f, monthly).await;
    let mut tx = f.pool.begin().await.unwrap();
    let decision = native(f, &mut tx, binding).await;
    tx.rollback().await.unwrap();
    decision
}

struct OldTurn {
    conversation: Uuid,
    execution: Uuid,
    operation: Uuid,
    command: pb::Command,
}

impl OldTurn {
    fn command_id(&self) -> Uuid {
        self.command.command_id.parse().unwrap()
    }
}

async fn reserve_paid(f: &Fixture, binding: &pb::GoNativeExecutionBinding) -> OldTurn {
    let (conversation, execution) = target(f, binding).await;
    let mut tx = f.pool.begin().await.unwrap();
    start(f, &mut tx, conversation, execution, binding).await;
    let command = input(conversation, execution, binding);
    let operation = Uuid::now_v7();
    let reserved = reserve(f, &mut tx, conversation, operation, &command)
        .await
        .expect("paid reservation");
    assert!(reserved.assignment.is_some());
    tx.commit().await.unwrap();
    OldTurn {
        conversation,
        execution,
        operation,
        command,
    }
}

async fn mark_uncertain(f: &Fixture, turn: &OldTurn) {
    let now = f.now().await;
    let mut tx = f.pool.begin().await.unwrap();
    quota_turns::mark_turn_transmission_started_in_tx(
        &mut tx,
        f.scope().owner,
        turn.command_id(),
        now,
    )
    .await
    .unwrap();
    quota_turns::mark_turn_uncertain_in_tx(&mut tx, f.scope().owner, turn.command_id(), now)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn complete(f: &Fixture, turn: &OldTurn) {
    let now = f.now().await;
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        quota_turns::complete_turn_in_tx(&mut tx, f.scope().owner, turn.command_id(), now)
            .await
            .unwrap()
            .advanced_completion()
    );
    tx.commit().await.unwrap();
}

async fn rename_source(
    f: &mut Fixture,
    account: &str,
    profile: Uuid,
    revision: Uuid,
) -> pb::GoNativeExecutionBinding {
    f.report(
        "rename-source",
        declarations_for(&[(account, profile, revision)]),
        catalog_of(vec![paid_entry(MAIN.0, 0, account)]),
    )
    .await;
    activate_account(f, account).await;
    let receipt = f.approve(MAIN.0).await;
    let binding = bind_profile(f, &receipt, MAIN.0).await;
    let now = f.now().await;
    f.reading_at(account, now, now).await;
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Fresh(receipt));
    binding
}

fn operation_key<'a>(conversation: Uuid, turn: &'a OldTurn) -> testkit::NativeOperationKey<'a> {
    testkit::NativeOperationKey {
        conversation,
        operation_id: turn.operation,
        command: &turn.command,
    }
}

async fn record_old_intent(f: &Fixture, turn: &OldTurn) -> Option<testkit::TransferIntentResult> {
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    let result = record_intent(
        f,
        &mut tx,
        control,
        operation_key(turn.conversation, turn),
        Uuid::now_v7(),
    )
    .await;
    tx.commit().await.unwrap();
    result
}

async fn reserved_current(f: &Fixture, turn: &OldTurn) -> bool {
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    let result = current(
        &mut tx,
        &f.hub.registry,
        control,
        operation_key(turn.conversation, turn),
    )
    .await
    .is_some();
    tx.rollback().await.unwrap();
    result
}

#[tokio::test]
async fn renamed_same_source_live_uncertain_and_completed_flip_paid_headroom_boundary() {
    let (mut f, binding_a) = named_fixture(testkit::db().await).await;
    // K=5; monthly threshold 65 against 55% used gives margin 10 / 11 at 65 / 66.
    policy(&f, 100.0, 65.0, 5).await;
    let old = reserve_paid(&f, &binding_a).await;
    mark_uncertain(&f, &old).await;
    let binding_b = rename_source(
        &mut f,
        RENAMED,
        Uuid::from_u128(MAIN_PROFILE),
        Uuid::from_u128(MAIN_REVISION),
    )
    .await;

    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) = check_at(&f, &binding_b, 65.0).await
    else {
        panic!("renamed source omitted live uncertain paid work");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (1, 1, 0)
    );
    assert_eq!(
        (
            facts.headroom.margin,
            facts.headroom.turn_cost,
            facts.headroom.unobserved,
            facts.headroom.score
        ),
        (10.0, 5, 1, 0.0)
    );
    let Decision::Paid { facts, .. } = check_at(&f, &binding_b, 66.0).await else {
        panic!("margin 11 must admit one renamed-source obligation");
    };
    assert_eq!(facts.workload.active_paid, 1);
    assert_eq!((facts.headroom.unobserved, facts.headroom.score), (1, 1.0));

    complete(&f, &old).await;
    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) = check_at(&f, &binding_b, 65.0).await
    else {
        panic!("renamed source omitted unreflected completion");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (0, 0, 1)
    );
    assert_eq!((facts.headroom.unobserved, facts.headroom.score), (1, 0.0));
    let Decision::Paid { facts, .. } = check_at(&f, &binding_b, 66.0).await else {
        panic!("margin 11 must admit one unreflected completion");
    };
    assert_eq!(facts.workload.awaiting_reflection_paid, 1);
    assert_eq!((facts.headroom.unobserved, facts.headroom.score), (1, 1.0));
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where owner_id=$1")
            .bind(f.scope().owner)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(assignments, 1);
}

#[tokio::test]
async fn renamed_same_source_purged_work_counts_once_across_new_reservation_purge() {
    let (mut f, binding_a) = named_fixture(testkit::db().await).await;
    policy(&f, 100.0, 65.0, 5).await;
    let old = reserve_paid(&f, &binding_a).await;
    assert_eq!(
        record_old_intent(&f, &old).await,
        Some(testkit::TransferIntentResult::Recorded)
    );
    trash_reserved_chat(&f, old.conversation).await;
    purge_reserved_chat(&f, old.conversation).await;
    let archive: Vec<(String, Option<Uuid>, i64)> = sqlx::query_as(
        "select account,source_profile_id,unresolved_paid from go_purged_paid_workload
          where owner_id=$1 order by account",
    )
    .bind(f.scope().owner)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        archive,
        [(MAIN.1.to_owned(), Some(Uuid::from_u128(MAIN_PROFILE)), 1)]
    );
    let binding_b = rename_source(
        &mut f,
        RENAMED,
        Uuid::from_u128(MAIN_PROFILE),
        Uuid::from_u128(MAIN_REVISION),
    )
    .await;

    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) = check_at(&f, &binding_b, 65.0).await
    else {
        panic!("renamed source lost purged work of its own profile");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (1, 1, 0)
    );
    assert_eq!((facts.headroom.unobserved, facts.headroom.score), (1, 0.0));
    let Decision::Paid { facts, .. } = check_at(&f, &binding_b, 66.0).await else {
        panic!("margin 11 must admit one purged obligation");
    };
    assert_eq!((facts.workload.active_paid, facts.headroom.score), (1, 1.0));

    let fresh = reserve_paid(&f, &binding_b).await;
    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) = check_at(&f, &binding_b, 66.0).await
    else {
        panic!("purged plus live work must be two obligations");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (2, 0)
    );
    assert_eq!(
        (
            facts.headroom.margin,
            facts.headroom.unobserved,
            facts.headroom.score
        ),
        (11.0, 2, -4.0)
    );
    assert_eq!(
        record_old_intent(&f, &fresh).await,
        Some(testkit::TransferIntentResult::Recorded)
    );
    let mut tx = f.pool.begin().await.unwrap();
    let replay = reserve(
        &f,
        &mut tx,
        fresh.conversation,
        fresh.operation,
        &fresh.command,
    )
    .await
    .expect("exact replay");
    assert_eq!(replay.command_id, fresh.command_id());
    tx.commit().await.unwrap();

    trash_reserved_chat(&f, fresh.conversation).await;
    purge_reserved_chat(&f, fresh.conversation).await;
    let archive: Vec<(String, Option<Uuid>, i64)> = sqlx::query_as(
        "select account,source_profile_id,unresolved_paid from go_purged_paid_workload
          where owner_id=$1 order by account",
    )
    .bind(f.scope().owner)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        archive,
        [
            (MAIN.1.to_owned(), Some(Uuid::from_u128(MAIN_PROFILE)), 1),
            (RENAMED.to_owned(), Some(Uuid::from_u128(MAIN_PROFILE)), 1),
        ]
    );
    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) = check_at(&f, &binding_b, 70.0).await
    else {
        panic!("two purged obligations must exhaust margin 15");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (2, 2, 0)
    );
    assert_eq!(
        (
            facts.headroom.margin,
            facts.headroom.unobserved,
            facts.headroom.score
        ),
        (15.0, 2, 0.0)
    );
    let Decision::Paid { facts, .. } = check_at(&f, &binding_b, 71.0).await else {
        panic!("margin 16 must admit two obligations");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.headroom.unobserved,
            facts.headroom.score
        ),
        (2, 2, 1.0)
    );
}

#[tokio::test]
async fn renamed_same_source_rechecks_reservation_and_transfer_intent_without_leaks() {
    let (mut f, binding_a) = named_fixture(testkit::db().await).await;
    policy(&f, 100.0, 65.0, 5).await;
    let old = reserve_paid(&f, &binding_a).await;
    mark_uncertain(&f, &old).await;
    let binding_b = rename_source(
        &mut f,
        RENAMED,
        Uuid::from_u128(MAIN_PROFILE),
        Uuid::from_u128(MAIN_REVISION),
    )
    .await;

    let (conversation, execution) = target(&f, &binding_b).await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding_b).await;
    let denied_command = input(conversation, execution, &binding_b);
    let denied_operation = Uuid::now_v7();
    assert!(
        reserve(&f, &mut tx, conversation, denied_operation, &denied_command)
            .await
            .is_none(),
        "margin 10 must deny a new paid reservation owed by renamed-source work"
    );
    tx.commit().await.unwrap();
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from commands where conversation_id=$1),
                (select count(*) from go_native_reservations where conversation_id=$1),
                (select count(*) from quota_turn_assignments where conversation_id=$1),
                (select count(*) from go_native_transfer_intents y
                   join go_native_reservations r on r.command_id=y.command_id
                  where r.conversation_id=$1)",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1, 0, 0));

    set_monthly(&f, 66.0).await;
    let mut tx = f.pool.begin().await.unwrap();
    let command = input(conversation, execution, &binding_b);
    let operation = Uuid::now_v7();
    let reserved = reserve(&f, &mut tx, conversation, operation, &command)
        .await
        .expect("margin 11 must admit the reservation after the renamed-source obligation");
    let assignment = reserved.assignment.clone().expect("paid assignment");
    assert_eq!(assignment.pair.account, RENAMED);
    tx.commit().await.unwrap();
    let fresh = OldTurn {
        conversation,
        execution,
        operation,
        command,
    };

    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) = check_at(&f, &binding_b, 66.0).await
    else {
        panic!("new turn must add one future unit on top of both obligations");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (2, 1, 0)
    );
    assert_eq!(
        (
            facts.headroom.margin,
            facts.headroom.unobserved,
            facts.headroom.score
        ),
        (11.0, 2, -4.0)
    );
    assert!(
        reserved_current(&f, &fresh).await,
        "current workload counts reservation exactly once at margin 11"
    );
    set_monthly(&f, 65.0).await;
    assert!(
        !reserved_current(&f, &fresh).await,
        "current workload must deny the exact reservation at margin 10"
    );
    assert_eq!(
        record_old_intent(&f, &fresh).await,
        None,
        "transfer intent must recheck current headroom after the reservation"
    );
    let (intents, assignments, state): (i64, i64, String) = sqlx::query_as(
        "select (select count(*) from go_native_transfer_intents y
                   join go_native_reservations r on r.command_id=y.command_id
                  where r.conversation_id=$1),
                (select count(*) from quota_turn_assignments where conversation_id=$1),
                (select state from quota_turn_assignments where conversation_id=$1)",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!((intents, assignments, state.as_str()), (0, 1, "assigned"));

    set_monthly(&f, 66.0).await;
    assert_eq!(
        record_old_intent(&f, &fresh).await,
        Some(testkit::TransferIntentResult::Recorded)
    );
    assert_eq!(
        record_old_intent(&f, &fresh).await,
        Some(testkit::TransferIntentResult::AlreadyRecorded)
    );
    let mut tx = f.pool.begin().await.unwrap();
    let replay = reserve(&f, &mut tx, conversation, operation, &command)
        .await
        .expect("exact replay");
    assert_eq!(replay.command_id, fresh.command_id());
    tx.commit().await.unwrap();
    let current_count: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(current_count, 1);

    complete(&f, &fresh).await;
    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) = check_at(&f, &binding_b, 66.0).await
    else {
        panic!("completed reservation still awaits reflection alongside old uncertain work");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (1, 1, 1)
    );
    let now = f.now().await;
    f.reading_at(RENAMED, now, now).await;
    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) = check_at(&f, &binding_b, 65.0).await
    else {
        panic!("reflecting poll must retire only the new completion, keeping the old obligation");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (1, 1, 0)
    );
    assert_eq!((facts.headroom.unobserved, facts.headroom.score), (1, 0.0));
    let Decision::Paid { facts, .. } = check_at(&f, &binding_b, 66.0).await else {
        panic!("margin 11 must admit after reflecting the new completion");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.awaiting_reflection_paid,
            facts.headroom.unobserved,
            facts.headroom.score
        ),
        (1, 0, 1, 1.0)
    );
}

#[tokio::test]
async fn same_account_replacement_keeps_live_and_completed_obligations_by_label() {
    let (mut f, binding_a) = named_fixture(testkit::db().await).await;
    policy(&f, 100.0, 65.0, 5).await;
    let old = reserve_paid(&f, &binding_a).await;
    mark_uncertain(&f, &old).await;
    f.report(
        "replace-profile",
        declarations_for(&[(
            MAIN.1,
            Uuid::from_u128(REPLACEMENT_PROFILE),
            Uuid::from_u128(REPLACEMENT_REVISION),
        )]),
        catalog_of(vec![paid_entry(MAIN.0, 0, MAIN.1)]),
    )
    .await;
    let receipt = f.approve(MAIN.0).await;
    let binding_new = bind_profile(&f, &receipt, MAIN.0).await;
    let now = f.now().await;
    f.reading_at(MAIN.1, now, now).await;
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Fresh(receipt));

    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) =
        check_at(&f, &binding_new, 65.0).await
    else {
        panic!("same-account replacement omitted live work under the pair label");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (1, 1, 0)
    );
    assert_eq!((facts.headroom.unobserved, facts.headroom.score), (1, 0.0));
    let Decision::Paid { facts, .. } = check_at(&f, &binding_new, 66.0).await else {
        panic!("margin 11 must admit same-account replacement work");
    };
    assert_eq!((facts.workload.active_paid, facts.headroom.score), (1, 1.0));

    complete(&f, &old).await;
    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) =
        check_at(&f, &binding_new, 65.0).await
    else {
        panic!("same-account replacement omitted unreflected completion by label");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.awaiting_reflection_paid
        ),
        (0, 1)
    );
    let Decision::Paid { facts, .. } = check_at(&f, &binding_new, 66.0).await else {
        panic!("margin 11 must admit completion by label");
    };
    assert_eq!(
        (
            facts.workload.awaiting_reflection_paid,
            facts.headroom.score
        ),
        (1, 1.0)
    );

    f.report(
        "rotate-original-profile",
        declarations_for(&[(
            MAIN.1,
            Uuid::from_u128(MAIN_PROFILE),
            Uuid::from_u128(ROTATED_REVISION),
        )]),
        catalog_of(vec![paid_entry(MAIN.0, 0, MAIN.1)]),
    )
    .await;
    let now = f.now().await;
    f.reading_at(MAIN.1, now, now).await;
    let receipt = f.approve(MAIN.0).await;
    let binding_rotated = bind_profile(&f, &receipt, MAIN.0).await;
    let now = f.now().await;
    f.reading_at(MAIN.1, now, now).await;
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Fresh(receipt));
    let Decision::Paid { facts, .. } = check_at(&f, &binding_rotated, 65.0).await else {
        panic!("reflecting poll must retire the completion exactly once");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid,
            facts.headroom.score
        ),
        (0, 0, 0, 5.0)
    );
}

#[tokio::test]
async fn renamed_source_ignores_unproven_old_label_and_independent_profile_work() {
    let mut f = Fixture::new(testkit::db().await).await;
    f.report(
        "independent-sources",
        declarations_for(&[
            (
                MAIN.1,
                Uuid::from_u128(MAIN_PROFILE),
                Uuid::from_u128(MAIN_REVISION),
            ),
            (
                INDEPENDENT,
                Uuid::from_u128(INDEPENDENT_PROFILE),
                Uuid::from_u128(INDEPENDENT_REVISION),
            ),
        ]),
        catalog_of(vec![
            paid_entry(MAIN.0, 0, MAIN.1),
            paid_entry("native-independent", 1, INDEPENDENT),
        ]),
    )
    .await;
    policy(&f, 100.0, 65.0, 5).await;
    let main_receipt = f.approve(MAIN.0).await;
    let binding_main = bind_profile(&f, &main_receipt, MAIN.0).await;
    activate_account(&f, MAIN.1).await;
    let now = f.now().await;
    f.reading_at(MAIN.1, now, now).await;
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Fresh(main_receipt));

    let independent_receipt = f.approve("native-independent").await;
    let binding_independent = bind_profile(&f, &independent_receipt, "native-independent").await;
    activate_account(&f, INDEPENDENT).await;
    let now = f.now().await;
    f.reading_at(INDEPENDENT, now, now).await;
    assert_eq!(
        f.eligible("native-independent").await,
        Eligibility::Fresh(independent_receipt)
    );
    let _independent_turn = reserve_paid(&f, &binding_independent).await;

    let mut tx = f.pool.begin().await.unwrap();
    let unproven = prepare_turn(&f, &mut tx, "opencode").await;
    let now = f.now().await;
    quota_turns::register_turn_assignment_in_tx(&mut tx, &unproven, now)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let fields: i32 = sqlx::query_scalar(
        "select num_nonnulls(completion_machine_id,completion_profile_id,
                              completion_binding_revision,completion_account_revision,
                              completion_activation_epoch,completion_restore_generation)
           from quota_turn_assignments where turn_id=$1",
    )
    .bind(unproven.turn_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(fields, 0, "control: old writer left no source identity");
    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) =
        check_at(&f, &binding_main, 65.0).await
    else {
        panic!("same-label unproven assignment must stay counted");
    };
    assert_eq!((facts.workload.active_paid, facts.headroom.score), (1, 0.0));

    f.report(
        "rename-with-independent",
        declarations_for(&[
            (
                RENAMED,
                Uuid::from_u128(MAIN_PROFILE),
                Uuid::from_u128(MAIN_REVISION),
            ),
            (
                INDEPENDENT,
                Uuid::from_u128(INDEPENDENT_PROFILE),
                Uuid::from_u128(INDEPENDENT_REVISION),
            ),
        ]),
        catalog_of(vec![
            paid_entry(MAIN.0, 0, RENAMED),
            paid_entry("native-independent", 1, INDEPENDENT),
        ]),
    )
    .await;
    activate_account(&f, RENAMED).await;
    let renamed_receipt = f.approve(MAIN.0).await;
    let binding_renamed = bind_profile(&f, &renamed_receipt, MAIN.0).await;
    let now = f.now().await;
    f.reading_at(RENAMED, now, now).await;
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::Fresh(renamed_receipt)
    );

    let Decision::Paid { facts, .. } = check_at(&f, &binding_renamed, 61.0).await else {
        panic!("unproven old-label or independent-profile work was charged to renamed source");
    };
    assert_eq!(
        (
            facts.workload.active_paid,
            facts.workload.uncertain_paid,
            facts.workload.awaiting_reflection_paid,
            facts.headroom.margin,
            facts.headroom.unobserved,
            facts.headroom.score
        ),
        (0, 0, 0, 6.0, 0, 1.0)
    );
    let Decision::Denied(Denial::NonPositiveHeadroom(facts)) =
        check_at(&f, &binding_independent, 61.0).await
    else {
        panic!("independent live work must still count on its own binding");
    };
    assert_eq!(
        (facts.workload.active_paid, facts.headroom.score),
        (1, -4.0)
    );
}
