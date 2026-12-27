#[path = "issuance/completion.rs"]
mod completion;
#[path = "issuance/current_workload.rs"]
mod current_workload;
#[path = "issuance/grant.rs"]
mod grant;
#[path = "issuance/journal.rs"]
mod journal;
#[path = "issuance/lifecycle.rs"]
mod lifecycle;
#[path = "issuance/source_change.rs"]
mod source_change;

use super::*;

struct ReservedPaid {
    fixture: Fixture,
    binding: pb::GoNativeExecutionBinding,
    conversation: Uuid,
    operation: Uuid,
    command: pb::Command,
}

impl ReservedPaid {
    async fn new(pool: PgPool, manual_compact: bool) -> Self {
        let mut fixture = Fixture::new(pool).await;
        activate(&fixture).await;
        policy(&fixture, 100.0, 68.0, 5).await;
        let binding = bind_shared_source(&mut fixture, 0).await;
        let (conversation, execution) = target(&fixture, &binding).await;
        let mut tx = fixture.pool.begin().await.unwrap();
        let now = fixture.now().await;
        let v1 = register(&fixture, &mut tx, &binding.harness, now).await;
        mark_v1_input(&mut tx, v1, &binding).await;
        quota_turns::mark_turn_transmission_started_in_tx(&mut tx, fixture.scope().owner, v1, now)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let mut tx = fixture.pool.begin().await.unwrap();
        start(&fixture, &mut tx, conversation, execution, &binding).await;
        let command = if manual_compact {
            compact(execution, &binding)
        } else {
            input(conversation, execution, &binding)
        };
        let operation = Uuid::now_v7();
        reserve(&fixture, &mut tx, conversation, operation, &command)
            .await
            .expect("reservation must claim the last paid slot");
        tx.commit().await.unwrap();
        Self {
            fixture,
            binding,
            conversation,
            operation,
            command,
        }
    }

    async fn current_eligibility(&self) -> bool {
        let f = &self.fixture;
        let registry = &f.hub.registry;
        let control = approval::ExecutionControl::capture(registry, f.scope()).unwrap();
        let mut tx = f.pool.begin().await.unwrap();
        let eligible = current(&mut tx, registry, control, self.key()).await;
        tx.rollback().await.unwrap();
        eligible.is_some()
    }

    fn key(&self) -> testkit::NativeOperationKey<'_> {
        testkit::NativeOperationKey {
            conversation: self.conversation,
            operation_id: self.operation,
            command: &self.command,
        }
    }

    fn command_id(&self) -> Uuid {
        self.command.command_id.parse().unwrap()
    }
}

async fn current(
    tx: &mut Transaction<'_, Postgres>,
    registry: &canterlot_hub::session::Registry,
    control: approval::ExecutionControl,
    key: testkit::NativeOperationKey<'_>,
) -> Option<testkit::ReservedEligibility> {
    testkit::check_native_reserved_eligibility_in_tx(
        tx,
        registry,
        control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn issuance_allows_only_the_exact_assignment_at_the_last_paid_slot() {
    assert_last_slot(false).await;
}

#[tokio::test]
async fn issuance_allows_manual_compact_at_the_last_paid_slot() {
    assert_last_slot(true).await;
}

async fn assert_last_slot(manual_compact: bool) {
    let reserved = ReservedPaid::new(testkit::db().await, manual_compact).await;
    let f = &reserved.fixture;
    assert!(reserved.current_eligibility().await);
    assert_eq!(workload(f).await.active_paid, 2);
    let mut tx = f.pool.begin().await.unwrap();
    assert!(matches!(
        native(f, &mut tx, &reserved.binding).await,
        Decision::Denied(Denial::NonPositiveHeadroom(_))
    ));
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn issuance_denies_a_new_paid_hold_for_an_exact_reservation() {
    let pool = testkit::db().await;
    let reserved = ReservedPaid::new(pool, false).await;
    assert!(reserved.current_eligibility().await);
    let f = &reserved.fixture;
    sqlx::query(
        "insert into quota_episodes
            (id,owner_id,subscription,account,kind,window_kind,config_generation,state,opened_at)
         values($1,$2,'opencode',$3,'quota','weekly',0,'active',clock_timestamp())",
    )
    .bind(Uuid::now_v7())
    .bind(f.scope().owner)
    .bind(MAIN.1)
    .execute(&f.pool)
    .await
    .unwrap();
    assert!(
        !reserved.current_eligibility().await,
        "paid hold must block an exact reservation"
    );
}

#[tokio::test]
async fn issuance_denies_reduced_headroom_for_an_exact_reservation() {
    let pool = testkit::db().await;
    let reserved = ReservedPaid::new(pool, true).await;
    assert!(reserved.current_eligibility().await);
    let f = &reserved.fixture;
    sqlx::query(
        "update owners set routing_policy=jsonb_set(routing_policy,'{providers,opencode,max_monthly_percent}','63')
          where id=$1",
    )
    .bind(f.scope().owner)
    .execute(&f.pool)
    .await
    .unwrap();
    assert!(
        !reserved.current_eligibility().await,
        "reduced headroom must block an exact reservation"
    );
}

#[tokio::test]
async fn issuance_requires_the_current_named_measurement() {
    let reserved = ReservedPaid::new(testkit::db().await, false).await;
    let f = &reserved.fixture;
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    assert!(reserved.current_eligibility().await);
    for mutation in [
        "update go_usage_snapshots set hub_started_at=clock_timestamp()-interval '6 minutes'
          where owner_id=$1",
        "update go_usage_poll_state set latest_attempt=latest_attempt+1,
            last_failure_attempt=latest_attempt+1,last_failure_at=clock_timestamp(),
            last_failure_code='wire_server_error' where owner_id=$1",
    ] {
        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query(mutation)
            .bind(f.scope().owner)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(
            current(&mut tx, &f.hub.registry, control, reserved.key())
                .await
                .is_none()
        );
        tx.rollback().await.unwrap();
    }
    reading_now(f).await;
    assert!(
        reserved.current_eligibility().await,
        "a new valid reading may cover the same reservation"
    );
}

#[tokio::test]
async fn issuance_requires_the_exact_assigned_turn_and_envelope() {
    let reserved = ReservedPaid::new(testkit::db().await, true).await;
    let f = &reserved.fixture;
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let mut changed_attempt = reserved.command.clone();
    changed_attempt.dispatch_attempt += 1;
    let wrong = testkit::NativeOperationKey {
        command: &changed_attempt,
        ..reserved.key()
    };
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        current(&mut tx, &f.hub.registry, control, wrong)
            .await
            .is_none()
    );
    assert!(
        current(
            &mut tx,
            &f.hub.registry,
            control,
            operation_key(reserved.conversation, &reserved.command)
        )
        .await
        .is_none()
    );
    tx.rollback().await.unwrap();

    for mutation in [
        "delete from quota_turn_assignments where turn_id=$1",
        // Бесплатная строка не может хранить свидетельство платного хода.
        // Отказ в выдаче должен дать проверяющий код уже после успешной подмены.
        "update quota_turn_assignments set billing='free',
            completion_machine_id=null, completion_profile_id=null, completion_binding_revision=null,
            completion_account_revision=null, completion_activation_epoch=null,
            completion_restore_generation=null, confirmed_source_pin_id=null, through_pin_id=null
          where turn_id=$1",
        "update quota_turn_assignments set account='unrelated' where turn_id=$1",
        "update quota_turn_assignments set harness='unrelated' where turn_id=$1",
        "update quota_turn_assignments set state='uncertain', transmission_started_at=clock_timestamp() where turn_id=$1",
        "update quota_turn_assignments set state='cancelled', cancelled_at=clock_timestamp() where turn_id=$1",
        "update quota_turn_assignments set state='completed', transmission_started_at=clock_timestamp(),
            completed_at=clock_timestamp(), completion_seq=1 where turn_id=$1",
    ] {
        let mut tx = f.pool.begin().await.unwrap();
        let changed = sqlx::query(mutation)
            .bind(reserved.command_id())
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        assert!(current(&mut tx, &f.hub.registry, control, reserved.key()).await.is_none(), "{mutation}");
        tx.rollback().await.unwrap();
    }
    assert!(reserved.current_eligibility().await);
}

#[tokio::test]
async fn issuance_observes_assignment_transition_after_lock_wait() {
    let reserved = ReservedPaid::new(testkit::db().await, false).await;
    let f = &reserved.fixture;
    let mut writer = f.pool.begin().await.unwrap();
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    quota_turns::mark_turn_transmission_started_in_tx(
        &mut writer,
        f.scope().owner,
        reserved.command_id(),
        f.now().await,
    )
    .await
    .unwrap();
    let release = async {
        wait_blocking_query(&f.pool, pid, "select turn_id from quota_turn_assignments%").await;
        writer.commit().await.unwrap();
    };
    let (eligible, ()) = tokio::join!(reserved.current_eligibility(), release);
    assert!(!eligible);
    let mut tx = f.pool.begin().await.unwrap();
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    assert!(
        testkit::revalidate_native_authority_in_tx(
            &mut tx,
            &f.hub.registry,
            control,
            reserved.key(),
            &LimitsConfig::default(),
        )
        .await
        .unwrap(),
        "historical authority remains independently verifiable"
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn issuance_rechecks_exact_free_exhaustion_and_delegation() {
    let (f, mut binding) = named_fixture(testkit::db().await).await;
    binding.pricing = pb::GoPricing::Free as i32;
    let registry = free_price_registry(&f);
    let control = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    let (conversation, execution) = target(&f, &binding).await;
    let start = start_command(conversation, execution, &binding, "");
    let start_key = operation_key(conversation, &start);
    let input = input(conversation, execution, &binding);
    let key = operation_key(conversation, &input);
    let grant_id = set_grant(&f, &binding, 0).await;
    let mut tx = f.pool.begin().await.unwrap();
    let owner = f.scope().owner;
    assert!(
        reserve_as(
            &f,
            &mut tx,
            start_key,
            testkit::OperationAuthority::DirectOwner { owner }
        )
        .await
        .unwrap()
        .assignment
        .is_none()
    );
    assert!(
        reserve_as(
            &f,
            &mut tx,
            key,
            testkit::OperationAuthority::DirectDelegate {
                owner,
                sender: Uuid::now_v7(),
                grant_id,
            }
        )
        .await
        .is_some()
    );
    tx.commit().await.unwrap();

    for (model, expected) in [("synthetic-other/model", true), (MODEL, false)] {
        let mut tx = f.pool.begin().await.unwrap();
        canterlot_hub::free_tier::record_scoped_in_tx(
            &mut tx,
            f.scope().machine,
            &binding.harness,
            model,
            MAIN.1,
            None,
            f.now().await,
        )
        .await
        .unwrap();
        assert_eq!(
            current(&mut tx, &registry, control, key).await.is_some(),
            expected
        );
        tx.rollback().await.unwrap();
    }

    let mut tx = f.pool.begin().await.unwrap();
    for key in [start_key, key] {
        assert_eq!(
            testkit::record_native_transfer_intent_in_tx(
                &mut tx,
                &registry,
                control,
                key,
                Uuid::now_v7(),
                &LimitsConfig::default(),
            )
            .await
            .unwrap(),
            Some(testkit::TransferIntentResult::Recorded)
        );
    }
    tx.commit().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        testkit::revoke_native_delegation_in_tx(&mut tx, delegation(&f, &binding, 1))
            .await
            .unwrap()
            .is_some()
    );
    tx.commit().await.unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assert!(current(&mut tx, &registry, control, key).await.is_none());
    assert!(
        current(&mut tx, &registry, control, start_key)
            .await
            .is_some()
    );
    assert_eq!(
        testkit::record_native_transfer_intent_in_tx(
            &mut tx,
            &registry,
            control,
            key,
            Uuid::now_v7(),
            &LimitsConfig::default(),
        )
        .await
        .unwrap(),
        None
    );
    tx.rollback().await.unwrap();
    trash_reserved_chat(&f, conversation).await;
    purge_reserved_chat(&f, conversation).await;
    assert!(archived_intent_workload(&f).await.is_empty());
}

#[tokio::test]
async fn issuance_preserves_proven_report_and_control_incarnation() {
    let (mut f, mut binding) = named_fixture(testkit::db().await).await;
    binding.pricing = pb::GoPricing::Free as i32;
    let registry = free_price_registry(&f);
    let (conversation, execution) = target(&f, &binding).await;
    let command = start_command(conversation, execution, &binding, "");
    let key = operation_key(conversation, &command);
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        reserve_as(
            &f,
            &mut tx,
            key,
            testkit::OperationAuthority::DirectOwner {
                owner: f.scope().owner
            }
        )
        .await
        .is_some()
    );
    tx.commit().await.unwrap();

    let original = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    let first = current(&mut tx, &registry, original, key)
        .await
        .unwrap()
        .scope;
    tx.rollback().await.unwrap();
    f.report("refreshed", declarations(), catalog()).await;
    let refreshed = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assert!(current(&mut tx, &registry, original, key).await.is_none());
    let second = current(&mut tx, &registry, refreshed, key)
        .await
        .unwrap()
        .scope;
    assert_eq!(first.incarnation, second.incarnation);
    assert!(second.report_generation > first.report_generation);
    tx.rollback().await.unwrap();

    f.peer = f
        .peer
        .reconnect_reusing_id(&f.hub, &f.machine, &[PILOT, V1, NATIVE])
        .await;
    f.report("replacement", declarations(), catalog()).await;
    let replacement = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assert!(current(&mut tx, &registry, refreshed, key).await.is_none());
    let third = current(&mut tx, &registry, replacement, key)
        .await
        .unwrap()
        .scope;
    assert_eq!(second.connection, third.connection);
    assert_ne!(second.incarnation, third.incarnation);
    assert_eq!(third.incarnation, replacement.incarnation());
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn issuance_free_steer_requires_its_persisted_target() {
    let (f, mut binding) = named_fixture(testkit::db().await).await;
    binding.pricing = pb::GoPricing::Free as i32;
    let (conversation, execution) = target(&f, &binding).await;
    let registry = free_price_registry(&f);
    let control = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;

    let mut running = input(conversation, execution, &binding);
    let running_id = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &running)
        .await
        .unwrap()
        .command_id;
    let running_input = input_body(&mut running);
    materialize_input(&f, &mut tx, running_input, running_id, 1, "accepted").await;
    quota_turns::mark_turn_transmission_started_in_tx(
        &mut tx,
        f.scope().owner,
        running_id,
        f.now().await,
    )
    .await
    .unwrap();
    sqlx::query("update executions set state='running' where id=$1")
        .bind(execution)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "update queue_state set run_slot='running',run_slot_input_id=$2 where conversation_id=$1",
    )
    .bind(conversation)
    .bind(running_input.input_id.parse::<Uuid>().unwrap())
    .execute(&mut *tx)
    .await
    .unwrap();

    let mut queued = input(conversation, execution, &binding);
    let body = input_body(&mut queued);
    body.settings = None;
    body.content = vec![text_block("synthetic steer target")];
    let steer = command(
        execution,
        pb::command::Kind::GoNativeSteer(pb::GoNativeSteer {
            binding: Some(binding),
            steer: Some(pb::SteerInput {
                conversation_id: conversation.to_string(),
                input_id: body.input_id.clone(),
                expected_running_command_id: running_id.to_string(),
                content: body.content.clone(),
                ..Default::default()
            }),
        }),
    );
    let queued_id = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &queued)
        .await
        .unwrap()
        .command_id;
    materialize_input(&f, &mut tx, input_body(&mut queued), queued_id, 2, "queued").await;
    let key = operation_key(conversation, &steer);
    assert!(
        reserve(&f, &mut tx, conversation, key.operation_id, &steer)
            .await
            .is_some()
    );
    tx.commit().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    assert!(current(&mut tx, &registry, control, key).await.is_some());
    assert_eq!(
        testkit::record_native_transfer_intent_in_tx(
            &mut tx,
            &registry,
            control,
            key,
            Uuid::now_v7(),
            &LimitsConfig::default(),
        )
        .await
        .unwrap(),
        None
    );
    let mut paid = steer.clone();
    let Some(pb::command::Kind::GoNativeSteer(body)) = paid.kind.as_mut() else {
        unreachable!()
    };
    body.binding.as_mut().unwrap().pricing = pb::GoPricing::Paid as i32;
    assert!(
        current(
            &mut tx,
            &registry,
            control,
            testkit::NativeOperationKey {
                command: &paid,
                ..key
            }
        )
        .await
        .is_none()
    );
    sqlx::query("delete from go_native_reservations where command_id=$1")
        .bind(queued_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(current(&mut tx, &registry, control, key).await.is_none());
    tx.rollback().await.unwrap();
}

async fn trash_reserved_chat(f: &Fixture, conversation: Uuid) {
    use canterlot_hub::deletion;
    sqlx::query(
        "update executions set state='stopped',outcome='user_stop' where conversation_id=$1",
    )
    .bind(conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    let owner = f.scope().owner;
    deletion::trash(&f.pool, owner, conversation, "intent-trash", Uuid::now_v7())
        .await
        .unwrap();
}

#[path = "issuance/locks.rs"]
mod locks;

async fn purge_reserved_chat(f: &Fixture, conversation: Uuid) {
    purge_on(&f.pool, f.scope().owner, conversation, f.now().await).await;
}

async fn purge_on(pool: &PgPool, owner: Uuid, conversation: Uuid, cutoff: DateTime<Utc>) {
    use canterlot_hub::deletion;
    let dir = tempfile::tempdir().unwrap();
    let (_, blobs) = testkit::test_blob_store(dir.path());
    deletion::purge(
        pool,
        blobs.as_ref(),
        owner,
        conversation,
        cutoff,
        "intent-purge",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
}

// Уборка сама открывает транзакцию. В отдельном пуле только один известный процесс.
async fn purge_backend(f: &Fixture) -> (PgPool, i32) {
    let pool = locks::dedicated_pool(&f.pool, 1).await;
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    (pool, pid)
}

async fn assert_chat_removed(r: &ReservedPaid) {
    let retained: bool = sqlx::query_scalar(
        "select exists(select from conversations where id=$1)
             or exists(select from queue_state where conversation_id=$1)
             or exists(select from executions where conversation_id=$1)
             or exists(select from commands where conversation_id=$1)
             or exists(select from quota_turn_assignments where conversation_id=$1)
             or exists(select from go_native_reservations where conversation_id=$1)
             or exists(select from go_native_transfer_intents where command_id=$2)",
    )
    .bind(r.conversation)
    .bind(r.command_id())
    .fetch_one(&r.fixture.pool)
    .await
    .unwrap();
    assert!(!retained, "purge retained chat or issuance data");
    let archive: Vec<String> =
        sqlx::query_scalar("select to_jsonb(w)::text from go_purged_paid_workload w")
            .fetch_all(&r.fixture.pool)
            .await
            .unwrap();
    for id in [
        r.conversation,
        r.operation,
        r.command_id(),
        r.command.execution_id.parse().unwrap(),
        r.binding.native_profile_id.parse().unwrap(),
    ] {
        assert!(archive.iter().all(|row| !row.contains(&id.to_string())));
    }
}

async fn archived_intent_workload(f: &Fixture) -> Vec<(String, Option<Uuid>, i64)> {
    sqlx::query_as(
        "select account,source_profile_id,unresolved_paid from go_purged_paid_workload
          where owner_id=$1 order by account,source_profile_id",
    )
    .bind(f.scope().owner)
    .fetch_all(&f.pool)
    .await
    .unwrap()
}

async fn assert_possible_transfer_survives_purge(manual_compact: bool) {
    let mut reserved = ReservedPaid::new(testkit::db().await, manual_compact).await;
    let f = &reserved.fixture;
    let source: Uuid = reserved.binding.source_profile_id.parse().unwrap();
    assert_ne!(source.to_string(), reserved.binding.native_profile_id);
    let issuance = Uuid::now_v7();
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    let proof = current(&mut tx, &f.hub.registry, control, reserved.key())
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        record_intent(f, &mut tx, control, reserved.key(), issuance).await,
        Some(testkit::TransferIntentResult::Recorded)
    );
    let recorded: (i32, Uuid, Uuid, String, Uuid, Uuid) = sqlx::query_as(
        "select dispatch_attempt,connection_id,control_incarnation,report_generation::text,
                restore_generation,source_profile_id
           from go_native_transfer_intents where command_id=$1 and issuance_id=$2",
    )
    .bind(reserved.command_id())
    .bind(issuance)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        recorded,
        (
            reserved.command.dispatch_attempt as i32,
            proof.scope.connection,
            proof.scope.incarnation,
            proof.scope.report_generation.to_string(),
            proof.scope.restore,
            source,
        )
    );
    tx.commit().await.unwrap();

    let assigned: (String, bool) = sqlx::query_as(
        "select state,transmission_started_at is null from quota_turn_assignments where turn_id=$1",
    )
    .bind(reserved.command_id())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(assigned, ("assigned".into(), true));
    assert_eq!(workload(f).await.active_paid, 2);
    if !manual_compact {
        let mut sources = declarations();
        sources.sources[0].profile_id = Uuid::now_v7().to_string();
        reserved
            .fixture
            .report("new-poll-profile", sources, catalog())
            .await;
        assert!(!reserved.current_eligibility().await);
    }
    let f = &reserved.fixture;
    trash_reserved_chat(f, reserved.conversation).await;
    purge_reserved_chat(f, reserved.conversation).await;
    let count: i64 =
        sqlx::query_scalar("select count(*) from go_native_transfer_intents where issuance_id=$1")
            .bind(issuance)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        archived_intent_workload(f).await,
        [(MAIN.1.into(), Some(source), 1)],
        "purge must retain the possible paid transfer with its original polling source"
    );
    let after = workload(f).await;
    assert_eq!(after.unobserved_paid(), 2);
    if manual_compact {
        reading_now(f).await;
        assert_eq!(workload(f).await, after);
    }
}

#[tokio::test]
async fn possible_paid_input_survives_permanent_purge() {
    assert_possible_transfer_survives_purge(false).await;
}

#[tokio::test]
async fn possible_paid_compact_survives_permanent_purge() {
    assert_possible_transfer_survives_purge(true).await;
}

#[tokio::test]
async fn unissued_paid_native_reservation_leaves_no_purge_charge() {
    let reserved = ReservedPaid::new(testkit::db().await, false).await;
    assert!(reserved.current_eligibility().await);
    let f = &reserved.fixture;
    trash_reserved_chat(f, reserved.conversation).await;
    purge_reserved_chat(f, reserved.conversation).await;
    assert!(archived_intent_workload(f).await.is_empty());
    assert_eq!(workload(f).await.unobserved_paid(), 1);
}

async fn record_intent(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    control: approval::ExecutionControl,
    key: testkit::NativeOperationKey<'_>,
    issuance: Uuid,
) -> Option<testkit::TransferIntentResult> {
    testkit::record_native_transfer_intent_in_tx(
        tx,
        &f.hub.registry,
        control,
        key,
        issuance,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn transfer_intent_rolls_back_and_serializes_exact_replay() {
    use testkit::TransferIntentResult::{AlreadyRecorded, Recorded};
    let mut reserved = ReservedPaid::new(testkit::db().await, false).await;
    let f = &reserved.fixture;
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let (other, execution) = target(f, &reserved.binding).await;
    let issuance = Uuid::now_v7();
    let mut writer = f.pool.begin().await.unwrap();
    assert_eq!(
        record_intent(f, &mut writer, control, reserved.key(), issuance).await,
        Some(Recorded)
    );
    writer.rollback().await.unwrap();

    let mut writer = f.pool.begin().await.unwrap();
    let holder = locks::pid(&mut writer).await;
    let mut reader = f.pool.begin().await.unwrap();
    let waiter = locks::pid(&mut reader).await;
    let mut observer = f.pool.acquire().await.unwrap();
    assert_eq!(
        record_intent(f, &mut writer, control, reserved.key(), issuance).await,
        Some(Recorded)
    );
    let result = {
        let replay = record_intent(f, &mut reader, control, reserved.key(), issuance);
        tokio::pin!(replay);
        locks::wait(&mut observer, waiter, holder, "owner", &mut replay)
            .await
            .expect("replay completed before the owner lock");
        writer.commit().await.unwrap();
        timeout(WAIT, replay).await.expect("replay after commit")
    };
    reader.commit().await.unwrap();
    assert_eq!(result, Some(AlreadyRecorded));
    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        record_intent(f, &mut tx, control, reserved.key(), Uuid::now_v7()).await,
        None
    );
    let mut changed_attempt = reserved.command.clone();
    changed_attempt.dispatch_attempt += 1;
    let wrong = testkit::NativeOperationKey {
        command: &changed_attempt,
        ..reserved.key()
    };
    assert_eq!(
        record_intent(f, &mut tx, control, wrong, issuance).await,
        None
    );

    let start = start_command(other, execution, &reserved.binding, "");
    let start_key = operation_key(other, &start);
    assert!(
        reserve(f, &mut tx, other, start_key.operation_id, &start)
            .await
            .is_some()
    );
    assert_eq!(
        record_intent(f, &mut tx, control, start_key, issuance).await,
        None
    );
    assert_eq!(
        record_intent(f, &mut tx, control, start_key, Uuid::now_v7()).await,
        Some(Recorded)
    );
    tx.rollback().await.unwrap();

    reserved
        .fixture
        .report("next-report", declarations(), catalog())
        .await;
    let f = &reserved.fixture;
    let refreshed = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        current(&mut tx, &f.hub.registry, refreshed, reserved.key())
            .await
            .is_some()
    );
    assert_eq!(
        record_intent(f, &mut tx, control, reserved.key(), issuance).await,
        None
    );
    assert_eq!(
        record_intent(f, &mut tx, refreshed, reserved.key(), issuance).await,
        None
    );
    tx.rollback().await.unwrap();
    let rejected =
        sqlx::query("update go_native_transfer_intents set issuance_id=$2 where command_id=$1")
            .bind(reserved.command_id())
            .bind(Uuid::now_v7())
            .execute(&f.pool)
            .await
            .unwrap_err();
    assert!(
        rejected
            .to_string()
            .contains("native Go reservation is immutable")
    );
}

#[tokio::test]
async fn transfer_intent_committed_while_permanent_purge_waits_is_archived() {
    let reserved = ReservedPaid::new(testkit::db().await, false).await;
    let f = &reserved.fixture;
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let mut writer = f.pool.begin().await.unwrap();
    let holder = locks::pid(&mut writer).await;
    let (pool, purge_pid) = purge_backend(f).await;
    let mut observer = f.pool.acquire().await.unwrap();
    assert_eq!(
        record_intent(f, &mut writer, control, reserved.key(), Uuid::now_v7()).await,
        Some(testkit::TransferIntentResult::Recorded)
    );
    // Сделать разговор доступным уборке в той же фиксации, на которой она ждёт.
    sqlx::query(
        "update executions set state='stopped',outcome='user_stop' where conversation_id=$1",
    )
    .bind(reserved.conversation)
    .execute(&mut *writer)
    .await
    .unwrap();
    sqlx::query("update conversations set trashed_at=transaction_timestamp() where id=$1")
        .bind(reserved.conversation)
        .execute(&mut *writer)
        .await
        .unwrap();

    let purge = purge_on(&pool, f.scope().owner, reserved.conversation, f.now().await);
    tokio::pin!(purge);
    locks::wait(&mut observer, purge_pid, holder, "owner", &mut purge)
        .await
        .expect("purge completed before the owner lock");
    writer.commit().await.unwrap();
    timeout(WAIT, purge)
        .await
        .expect("purge after intent commit");
    assert_chat_removed(&reserved).await;
    assert_eq!(workload(f).await.unobserved_paid(), 2);
    assert_eq!(
        archived_intent_workload(f).await,
        [(
            MAIN.1.into(),
            Some(reserved.binding.source_profile_id.parse().unwrap()),
            1
        )]
    );
}

// Наблюдатель получает отдельное соединение до начала гонки. Пул занят
// также фоновыми задачами хаба. При отказе показываем только метку этапа,
// PID, события ожидания и доказанную цепочку к держателю строки очереди.
async fn wait_for_issuance_lock(
    observer: &mut sqlx::PgConnection,
    waiter: i32,
    holder: i32,
    conversation: Uuid,
    stage: &'static str,
    statement: &str,
) -> locks::IssuanceQueueWait {
    let mut last = None;
    let matched = observe_backend(async || {
        let sample =
            locks::observe_issuance_queue(observer, waiter, holder, conversation, statement).await;
        let matched = sample
            .as_ref()
            .is_some_and(locks::IssuanceQueueWait::matched);
        if sample.is_some() {
            last = sample;
        }
        matched.then_some(())
    })
    .await;
    match matched {
        Some(()) => last.expect("matched issuance queue observation was recorded"),
        None => panic!(
            "waiter {waiter} did not reach {stage} queue lock behind holder {holder}; last observation: {last:?}"
        ),
    }
}

#[tokio::test]
async fn transfer_intent_refuses_purge_winner_and_unavailable_queue() {
    let reserved = ReservedPaid::new(testkit::db().await, true).await;
    let f = &reserved.fixture;
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    for mutation in [
        "update queue_state set closed=true where conversation_id=$1",
        "delete from queue_state where conversation_id=$1",
    ] {
        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query(mutation)
            .bind(reserved.conversation)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            record_intent(f, &mut tx, control, reserved.key(), Uuid::now_v7()).await,
            None
        );
        tx.rollback().await.unwrap();
    }
    trash_reserved_chat(f, reserved.conversation).await;
    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        record_intent(f, &mut tx, control, reserved.key(), Uuid::now_v7()).await,
        None
    );
    tx.rollback().await.unwrap();

    let (pool, purge_pid) = purge_backend(f).await;
    let conversation = reserved.conversation;
    let mut blocker = f.pool.begin().await.unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    let waiter = locks::pid(&mut tx).await;
    let mut contender = f.pool.begin().await.unwrap();
    let contender_pid = locks::pid(&mut contender).await;
    let mut observer = f.pool.acquire().await.unwrap();
    let holder = locks::hold_queue(&mut blocker, conversation).await;
    let competing = async move {
        let open = sqlx::query_scalar::<_, bool>(locks::QUEUE_NOT_CLOSED)
            .bind(conversation)
            .fetch_one(&mut *contender)
            .await
            .unwrap();
        contender.rollback().await.unwrap();
        open
    };
    tokio::pin!(competing);
    let contender_observed = locks::wait_for_queue(
        &mut observer,
        contender_pid,
        holder,
        conversation,
        "contender_queue",
        locks::QUEUE_NOT_CLOSED,
        &mut competing,
    )
    .await
    .unwrap_or_else(|open| panic!("controlled queue contender completed early (open={open})"));
    assert!(contender_observed.matched());
    let purge = purge_on(&pool, f.scope().owner, conversation, f.now().await);
    tokio::pin!(purge);
    let purge_observed = locks::wait_for_queue(
        &mut observer,
        purge_pid,
        holder,
        conversation,
        "purge_queue",
        locks::PURGE_QUEUE,
        &mut purge,
    )
    .await
    .unwrap_or_else(|_| panic!("purge completed before the queue lock"));
    assert!(purge_observed.matched());
    assert_eq!(purge_observed.stage, "purge_queue");
    assert_ne!(
        purge_observed.blockers,
        [holder],
        "purge waiter did not wait behind an earlier queue waiter"
    );

    let record = async {
        let result = record_intent(f, &mut tx, control, reserved.key(), Uuid::now_v7()).await;
        tx.commit().await.unwrap();
        result
    };
    tokio::pin!(record);
    tokio::select! {
        () = &mut purge => panic!("purge completed while the queue was held"),
        lock = locks::wait(&mut observer, waiter, purge_pid, "owner", &mut record) => {
            lock.expect("intent completed before the purge owner lock");
        }
    }
    blocker.commit().await.unwrap();
    let open = timeout(WAIT, competing)
        .await
        .expect("controlled queue contender after holder release");
    assert!(open);
    let ((), result) = timeout(WAIT, async { tokio::join!(purge, record) })
        .await
        .expect("purge and intent after queue release");
    assert_eq!(result, None);
    assert_chat_removed(&reserved).await;
    assert_eq!(workload(f).await.unobserved_paid(), 1);
    assert!(archived_intent_workload(f).await.is_empty());
}

#[tokio::test]
async fn transfer_intent_rechecks_reservation_after_queue_wait() {
    check_reservation_after_queue_wait(true).await;
}

#[tokio::test]
async fn transfer_intent_survives_rolled_back_deletion_after_queue_wait() {
    check_reservation_after_queue_wait(false).await;
}

async fn check_reservation_after_queue_wait(commit_deletion: bool) {
    use testkit::TransferIntentResult::{AlreadyRecorded, Recorded};
    let reserved = ReservedPaid::new(testkit::db().await, false).await;
    let f = &reserved.fixture;
    let conversation = reserved.conversation;
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    assert!(reserved.current_eligibility().await);
    // Все места заняты участниками и наблюдателем. Пока очередь заперта,
    // повторное получение соединения здесь не сможет продвинуть проверку.
    let pool = locks::dedicated_pool(&f.pool, 4).await;
    let mut blocker = pool.begin().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let waiter = locks::pid(&mut tx).await;
    let mut contender = pool.begin().await.unwrap();
    let contender_pid = locks::pid(&mut contender).await;
    let mut observer = pool.acquire().await.unwrap();
    assert_eq!((pool.size(), pool.num_idle()), (4, 0));
    let holder = locks::hold_queue(&mut blocker, conversation).await;
    let competing = async move {
        let open = sqlx::query_scalar::<_, bool>(locks::QUEUE_NOT_CLOSED)
            .bind(conversation)
            .fetch_one(&mut *contender)
            .await
            .unwrap();
        contender.rollback().await.unwrap();
        open
    };
    tokio::pin!(competing);
    let contender_observed = locks::wait_for_queue(
        &mut observer,
        contender_pid,
        holder,
        conversation,
        "contender_queue",
        locks::QUEUE_NOT_CLOSED,
        &mut competing,
    )
    .await
    .unwrap_or_else(|open| panic!("controlled queue contender completed early (open={open})"));
    assert!(contender_observed.matched());
    let issuance = Uuid::now_v7();
    let record = async {
        let result = record_intent(f, &mut tx, control, reserved.key(), issuance).await;
        tx.commit().await.unwrap();
        result
    };
    tokio::pin!(record);
    let observed = locks::wait_for_queue(
        &mut observer,
        waiter,
        holder,
        conversation,
        "issuance_queue",
        locks::QUEUE_NOT_CLOSED,
        &mut record,
    )
    .await
    .unwrap_or_else(|result| panic!("intent completed before queue lock (result={result:?})"));
    assert!(observed.matched());
    assert_ne!(
        observed.blockers,
        [holder],
        "issuance waiter did not wait behind an earlier queue waiter"
    );
    let deleted = sqlx::query("delete from go_native_reservations where command_id=$1")
        .bind(reserved.command_id())
        .execute(&mut *blocker)
        .await
        .unwrap();
    assert_eq!(deleted.rows_affected(), 1);
    if commit_deletion {
        blocker.commit().await.unwrap();
    } else {
        blocker.rollback().await.unwrap();
    }
    let open = timeout(WAIT, competing)
        .await
        .expect("controlled queue contender after holder release");
    assert!(open);
    let result = timeout(WAIT, record)
        .await
        .expect("intent after queue release");
    assert_eq!(result, (!commit_deletion).then_some(Recorded));
    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        record_intent(f, &mut tx, control, reserved.key(), issuance).await,
        (!commit_deletion).then_some(AlreadyRecorded)
    );
    tx.commit().await.unwrap();
    let stored: (bool, i64, bool) = sqlx::query_as(
        "select exists(select from go_native_reservations where command_id=$1),
                count(*), coalesce(bool_and(issuance_id=$2),false)
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(reserved.command_id())
    .bind(issuance)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        (
            !commit_deletion,
            i64::from(!commit_deletion),
            !commit_deletion
        )
    );
}

#[tokio::test]
async fn transfer_intent_stale_proof_does_not_inherit_another_queue_wait() {
    let reserved = ReservedPaid::new(testkit::db().await, false).await;
    let f = &reserved.fixture;
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    assert!(reserved.current_eligibility().await);
    sqlx::query(
        "update go_usage_snapshots set hub_started_at=clock_timestamp()-interval '6 minutes'
          where owner_id=$1",
    )
    .bind(f.scope().owner)
    .execute(&f.pool)
    .await
    .unwrap();
    assert!(!reserved.current_eligibility().await);

    let conversation = reserved.conversation;
    let mut blocker = f.pool.begin().await.unwrap();
    let mut other = f.pool.begin().await.unwrap();
    let other_pid = locks::pid(&mut other).await;
    let mut tx = f.pool.begin().await.unwrap();
    let waiter = locks::pid(&mut tx).await;
    let mut observer = f.pool.acquire().await.unwrap();
    let holder = locks::hold_queue(&mut blocker, conversation).await;
    // Другой участник уже ждёт тем же запросом на той же строке.
    let competing = sqlx::query_scalar::<_, bool>(locks::QUEUE_NOT_CLOSED)
        .bind(conversation)
        .fetch_one(&mut *other);
    tokio::pin!(competing);
    let competing_observed = locks::wait_for_queue(
        &mut observer,
        other_pid,
        holder,
        conversation,
        "competing_queue",
        locks::QUEUE_NOT_CLOSED,
        &mut competing,
    )
    .await
    .unwrap_or_else(|open| panic!("competing queue reader completed early (open={open:?})"));
    assert!(competing_observed.matched());
    locks::assert_no_queue_wait(
        &mut observer,
        waiter,
        holder,
        conversation,
        locks::QUEUE_NOT_CLOSED,
    )
    .await;
    let observed = {
        let record = record_intent(f, &mut tx, control, reserved.key(), Uuid::now_v7());
        tokio::pin!(record);
        locks::wait_for_queue(
            &mut observer,
            waiter,
            holder,
            conversation,
            "stale_refusal_queue",
            locks::QUEUE_NOT_CLOSED,
            &mut record,
        )
        .await
    };
    assert_eq!(
        observed,
        Err(None),
        "refused waiter {waiter} credited with another queue wait"
    );
    tx.commit().await.unwrap();
    blocker.rollback().await.unwrap();
    assert!(
        timeout(WAIT, competing)
            .await
            .expect("queue release")
            .unwrap()
    );
    let recorded: bool = sqlx::query_scalar(
        "select exists(select from go_native_transfer_intents where command_id=$1)",
    )
    .bind(reserved.command_id())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(!recorded);
}
