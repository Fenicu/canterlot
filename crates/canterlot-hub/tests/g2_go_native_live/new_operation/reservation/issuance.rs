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
        let allowed = testkit::revalidate_native_authority_in_tx(
            &mut tx,
            registry,
            control,
            testkit::NativeOperationKey {
                conversation: self.conversation,
                operation_id: self.operation,
                command: &self.command,
            },
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        allowed
    }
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
