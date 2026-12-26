use super::*;
use crate::quota_turns::tests::{assert_purged_clean, purge_conversation};

impl Fixture {
    async fn workload_turn(&self, a: &Endpoint, canary: &str) -> ValueResult<TurnRegistration> {
        let turn = self.assignment_command(a, TurnBilling::Paid, true).await?;
        sqlx::query("insert into queue_state(conversation_id) values($1)")
            .bind(turn.conversation_id)
            .execute(&self.pool)
            .await?;
        sqlx::query("update commands set payload=$2 where id=$1")
            .bind(turn.turn_id)
            .bind(serde_json::json!({"text": canary}))
            .execute(&self.pool)
            .await?;
        assert!(matches!(
            self.register(&turn, true).await?,
            TurnRegistrationOutcome::Created(_)
        ));
        let mut tx = crate::db::begin(&self.pool).await?;
        quota_turns::mark_turn_transmission_started_in_tx(
            &mut tx,
            self.owner,
            turn.turn_id,
            at(12),
        )
        .await?;
        tx.commit().await?;
        Ok(turn)
    }

    async fn settle(
        &self,
        turn: &TurnRegistration,
        commit: bool,
    ) -> ValueResult<quota_turns::TurnCompletion> {
        let mut tx = crate::db::begin(&self.pool).await?;
        let result =
            quota_turns::complete_turn_in_tx(&mut tx, self.owner, turn.turn_id, at(16)).await?;
        if commit {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(result)
    }

    async fn purge_turn(&self, turn: &TurnRegistration, canary: &str) -> TestResult {
        purge_conversation(
            &self.pool,
            self.owner,
            turn.conversation_id,
            &format!("purge-workload-{}", Uuid::now_v7()),
        )
        .await?;
        assert_purged_clean(
            &self.pool,
            turn.conversation_id,
            Uuid::now_v7(),
            turn.turn_id,
            canary,
        )
        .await
    }

    async fn workload_poll<'a>(
        &self,
        a: &'a Endpoint,
        start: i64,
    ) -> ValueResult<PollSnapshotSpec<'a>> {
        let activated: DateTime<Utc> = sqlx::query_scalar(
            "select activation_established_at from quota_pair_lifecycle
              where owner_id=$1 and provider='opencode' and account=$2",
        )
        .bind(self.owner)
        .bind(a.account)
        .fetch_one(&self.pool)
        .await?;
        let time = |offset| activated + Duration::seconds(offset);
        Ok(PollSnapshotSpec {
            owner: self.owner,
            machine: a.source.machine_id,
            account: a.account,
            set_source: None,
            started_at: time(start),
            deadline: time(start + 60),
            fetched_at: time(start + 1),
            received_at: time(start + 2),
            next_due_at: time(start + 3),
            resets: [time(10_000), time(300_000), time(1_000_000)],
            percents: [32, 42, 22],
            statuses: [WindowStatus::Ok; 3],
        })
    }

    async fn completed(&self) -> ValueResult<Vec<CompletedCohort>> {
        Ok(sqlx::query_as(
            "select source_profile_id, (to_jsonb(w)->>'confirmed_source_pin_id')::bigint,
                    (to_jsonb(w)->>'through_pin_id')::bigint, outstanding_paid, earliest_seq
               from go_completed_paid_workload w where owner_id=$1
              order by earliest_seq",
        )
        .bind(self.owner)
        .fetch_all(&self.pool)
        .await?)
    }

    async fn archived(&self) -> ValueResult<Vec<ArchivedCohort>> {
        Ok(sqlx::query_as(
            "select source_profile_id, (to_jsonb(w)->>'confirmed_source_pin_id')::bigint,
                    (to_jsonb(w)->>'through_pin_id')::bigint, unresolved_paid
               from go_purged_paid_workload w where owner_id=$1
              order by 3 nulls last",
        )
        .bind(self.owner)
        .fetch_all(&self.pool)
        .await?)
    }
}

type CompletedCohort = (Uuid, Option<i64>, Option<i64>, i64, i64);
type ArchivedCohort = (Uuid, Option<i64>, Option<i64>, i64);

async fn workload_fixture(pool: PgPool) -> ValueResult<(Fixture, Endpoint, Endpoint)> {
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    let b = fixture.endpoint("go-beta").await?;
    fixture.prepare(&a).await?;
    fixture.prepare(&b).await?;
    fixture.confirm(&a, false, true).await?;
    Ok((fixture, a, b))
}

#[tokio::test]
async fn workload_poll_preserves_assignment_cutoff() -> TestResult {
    let pool = crate::testkit::db().await;
    workload_poll_order(pool, false).await
}

#[tokio::test]
async fn workload_poll_preserves_assignment_cutoff_reverse() -> TestResult {
    let pool = crate::testkit::db().await;
    workload_poll_order(pool, true).await
}

async fn workload_poll_order(pool: PgPool, reverse: bool) -> TestResult {
    let (fixture, a, b) = workload_fixture(pool).await?;
    let a1 = fixture.workload_turn(&a, "private-cohort-a1").await?;
    fixture.confirm(&b, false, true).await?;
    let a2 = fixture.workload_turn(&a, "private-cohort-a2").await?;
    let (before, during) = if reverse { (&a2, &a1) } else { (&a1, &a2) };
    let (profile, pin, cutoff) = fixture.saved(during).await?.unwrap();
    assert_eq!(profile, Some(a.source.profile_id));
    assert!(pin.is_some() && cutoff.is_some());
    assert_ne!(cutoff, fixture.saved(before).await?.unwrap().2);
    assert!(fixture.settle(before, true).await?.advanced_completion());
    let spec = fixture.workload_poll(&a, 20).await?;
    let poll = start_poll_snapshot(&fixture.pool, &spec, fixture.restore).await?;
    assert_eq!(poll.completion_boundary, 1);
    assert!(fixture.settle(during, false).await?.advanced_completion());
    assert_eq!(
        fixture
            .completed()
            .await?
            .iter()
            .map(|row| row.3)
            .sum::<i64>(),
        1
    );
    assert!(fixture.settle(during, true).await?.advanced_completion());
    assert_eq!(
        fixture
            .completed()
            .await?
            .iter()
            .map(|row| row.3)
            .sum::<i64>(),
        2
    );
    fixture.purge_turn(&a1, "private-cohort-a1").await?;
    fixture.purge_turn(&a2, "private-cohort-a2").await?;
    assert!(fixture.archived().await?.is_empty());
    record_poll_snapshot(&fixture.pool, &spec, fixture.restore, &poll).await?;
    let mut conn = fixture.pool.acquire().await?;
    assert!(
        go_usage::has_current_named_provenance_in_tx(
            &mut conn,
            fixture.owner,
            a.account,
            poll.request.attempt
        )
        .await?,
        "the poll must prove the current named source"
    );
    let remaining = fixture.completed().await?;
    assert_eq!(remaining.iter().map(|row| row.3).sum::<i64>(), 1);
    assert_eq!(
        remaining,
        [(a.source.profile_id, pin, cutoff, 1, 2)],
        "the completed cohort keeps the original assignment cutoff"
    );
    Ok(())
}

#[tokio::test]
async fn workload_purge_groups_equal_assignment_cutoffs() -> TestResult {
    let pool = crate::testkit::db().await;
    let (fixture, a, b) = workload_fixture(pool).await?;
    let a1 = fixture.workload_turn(&a, "private-archive-a1").await?;
    let (profile, pin, first) = fixture.saved(&a1).await?.unwrap();
    fixture.confirm(&b, false, true).await?;
    let a2 = fixture.workload_turn(&a, "private-archive-a2").await?;
    let a3 = fixture.workload_turn(&a, "private-archive-a3").await?;
    let (_, _, second) = fixture.saved(&a2).await?.unwrap();
    assert_eq!(profile, Some(a.source.profile_id));
    assert_ne!(first, second);
    assert_eq!(fixture.saved(&a2).await?, fixture.saved(&a3).await?);
    let mut tx = crate::db::begin(&fixture.pool).await?;
    quota_turns::archive_purged_workload_in_tx(&mut tx, fixture.owner, a2.conversation_id).await?;
    tx.rollback().await?;
    assert!(fixture.archived().await?.is_empty());
    fixture.purge_turn(&a2, "private-archive-a2").await?;
    assert!(matches!(
        fixture.settle(&a2, true).await?,
        quota_turns::TurnCompletion::NoAssignment
    ));
    fixture.purge_turn(&a1, "private-archive-a1").await?;
    fixture.purge_turn(&a3, "private-archive-a3").await?;
    let spec = fixture.workload_poll(&a, 20).await?;
    publish_poll_snapshot_with_restore(&fixture.pool, &spec, fixture.restore).await?;
    let archived = fixture.archived().await?;
    assert_eq!(archived.iter().map(|row| row.3).sum::<i64>(), 3);
    assert_eq!(
        archived,
        [
            (a.source.profile_id, pin, first, 1),
            (a.source.profile_id, pin, second, 2)
        ],
        "the archive groups by the original assignment cutoff"
    );
    Ok(())
}

#[tokio::test]
async fn workload_poll_updates_each_cutoff_after_failure_and_rotation() -> TestResult {
    let pool = crate::testkit::db().await;
    let (fixture, mut a, b) = workload_fixture(pool).await?;
    let before = fixture.workload_turn(&a, "private-cutoff-before").await?;
    let after_one = fixture
        .workload_turn(&a, "private-cutoff-after-one")
        .await?;
    let (_, pin, first) = fixture.saved(&before).await?.unwrap();
    fixture.confirm(&b, false, true).await?;
    let after_two = fixture
        .workload_turn(&a, "private-cutoff-after-two")
        .await?;
    let after_three = fixture
        .workload_turn(&a, "private-cutoff-after-three")
        .await?;
    let (_, _, second) = fixture.saved(&after_two).await?.unwrap();
    let unknown = fixture.workload_turn(&a, "private-cutoff-unknown").await?;
    // Назначение прежней версии с тем же известным источником завершения.
    sqlx::query(
        "update quota_turn_assignments set confirmed_source_pin_id=null, through_pin_id=null
          where turn_id=$1",
    )
    .bind(unknown.turn_id)
    .execute(&fixture.pool)
    .await?;
    for turn in [&before, &unknown] {
        assert!(fixture.settle(turn, true).await?.advanced_completion());
    }
    let initial = fixture.completed().await?;
    assert_eq!(
        initial,
        [
            (a.source.profile_id, pin, first, 1, 1),
            (a.source.profile_id, None, None, 1, 2),
        ]
    );

    let failure = fixture.workload_poll(&a, 20).await?;
    record_failed_poll(
        &fixture.pool,
        &PollFailureSpec {
            owner: failure.owner,
            machine: failure.machine,
            account: failure.account,
            started_at: failure.started_at,
            deadline: failure.deadline,
            received_at: failure.received_at,
            next_due_at: failure.next_due_at,
        },
    )
    .await?;
    assert_eq!(fixture.completed().await?, initial);
    let unrelated = fixture.workload_poll(&b, 30).await?;
    publish_poll_snapshot_with_restore(&fixture.pool, &unrelated, fixture.restore).await?;
    assert_eq!(fixture.completed().await?, initial);

    a.source.binding_revision = Uuid::now_v7();
    fixture.report(&a, true).await?;
    let spec = fixture.workload_poll(&a, 40).await?;
    let poll = start_poll_snapshot(&fixture.pool, &spec, fixture.restore).await?;
    assert_eq!(poll.request.binding_revision, a.source.binding_revision);
    assert_eq!(poll.completion_boundary, 2);
    for turn in [&after_two, &after_one, &after_three] {
        assert!(fixture.settle(turn, true).await?.advanced_completion());
    }
    record_poll_snapshot(&fixture.pool, &spec, fixture.restore, &poll).await?;
    assert_eq!(
        fixture.completed().await?,
        [
            (a.source.profile_id, pin, second, 2, 3),
            (a.source.profile_id, pin, first, 1, 4),
        ]
    );
    let next = fixture.workload_poll(&a, 50).await?;
    publish_poll_snapshot_with_restore(&fixture.pool, &next, fixture.restore).await?;
    assert!(fixture.completed().await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn workload_cohort_upgrade_preserves_populated_counters(pool: PgPool) -> TestResult {
    let through = |version| sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let old = through(227);
    old.run(&pool).await?;
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    let b = fixture.endpoint("go-beta").await?;
    let owner = fixture.owner;
    let profile = a.source.profile_id;
    let legacy = "go-legacy";
    let mut tx = crate::db::begin(&fixture.pool).await?;
    go_usage::set_poll_source_in_tx(&mut tx, owner, legacy, a.source, at(0)).await?;
    tx.commit().await?;
    sqlx::query(
        "update go_usage_poll_state set completion_seq=9, covered_completion_seq=2
          where owner_id=$1 and account=$2",
    )
    .bind(owner)
    .bind(legacy)
    .execute(&fixture.pool)
    .await?;
    let spec = PollSnapshotSpec {
        owner,
        machine: a.source.machine_id,
        account: legacy,
        set_source: None,
        started_at: at(20),
        deadline: at(80),
        fetched_at: at(21),
        received_at: at(22),
        next_due_at: at(23),
        resets: [at(10_000), at(300_000), at(1_000_000)],
        percents: [32, 42, 22],
        statuses: [WindowStatus::Ok; 3],
    };
    let poll = start_poll_snapshot(&fixture.pool, &spec, fixture.restore).await?;
    assert_eq!(poll.completion_boundary, 9);
    sqlx::query(
        "update go_usage_poll_state set completion_seq=12 where owner_id=$1 and account=$2",
    )
    .bind(owner)
    .bind(legacy)
    .execute(&fixture.pool)
    .await?;
    sqlx::query(
        "insert into go_completed_paid_workload
           (owner_id,provider,account,source_machine_id,source_profile_id,activation_epoch,
            restore_generation,outstanding_paid,earliest_seq,post_attempt,post_paid,post_earliest_seq)
         values ($1,'opencode',$2,$3,$4,gen_random_uuid(),$5,6,3,$6,2,10),
                ($1,'opencode',$2,null,null,null,null,4,4,$6,1,12)",
    )
    .bind(owner)
    .bind(legacy)
    .bind(a.source.machine_id)
    .bind(profile)
    .bind(fixture.restore)
    .bind(i64::try_from(poll.request.attempt)?)
    .execute(&fixture.pool)
    .await?;
    sqlx::query(
        "insert into go_purged_paid_workload
           (owner_id,subscription,account,source_profile_id,unresolved_paid)
         values($1,'opencode',$2,$3,5),($1,'opencode',$2,null,7)",
    )
    .bind(owner)
    .bind(a.account)
    .bind(profile)
    .execute(&fixture.pool)
    .await?;

    async fn stored(pool: &PgPool) -> ValueResult<serde_json::Value> {
        Ok(sqlx::query_scalar(
            "select jsonb_build_array(
                  (select jsonb_agg(to_jsonb(w) order by earliest_seq)
                     from go_completed_paid_workload w),
                  (select jsonb_agg(to_jsonb(w) order by unresolved_paid)
                     from go_purged_paid_workload w),
                  (select jsonb_agg(to_jsonb(p) order by account) from go_usage_poll_state p)
                )",
        )
        .fetch_one(pool)
        .await?)
    }
    let mut expected = stored(&fixture.pool).await?;
    for table in [0, 1] {
        for row in expected[table].as_array_mut().expect("populated workload") {
            row["confirmed_source_pin_id"] = serde_json::Value::Null;
            row["through_pin_id"] = serde_json::Value::Null;
        }
    }

    through(228).run(&fixture.pool).await?;
    assert_eq!(stored(&fixture.pool).await?, expected);
    assert_eq!(
        crate::db::schema_newer_than(&fixture.pool, &old).await?,
        Some(crate::db::SchemaNewer { from: 228, to: 227 })
    );
    assert!(matches!(
        old.run(&fixture.pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(228))
    ));

    // Как при запуске хаба, до работы с очередью и очистки применяем
    // оставшиеся миграции к той же базе с незавершённым опросом.
    crate::db::MIGRATOR.run(&fixture.pool).await?;
    assert_eq!(stored(&fixture.pool).await?, expected);
    let state = go_usage::load_poll_state_in_tx(&mut *fixture.pool.acquire().await?, owner, legacy)
        .await?
        .expect("preserved legacy poll state");
    assert_eq!(state.source, Some(a.source));
    assert_eq!(state.covered_completion_seq, 2);
    assert_eq!(state.completion_seq, 12);
    let outstanding = state.outstanding.expect("preserved active poll");
    assert_eq!(outstanding.request, poll.request);
    assert_eq!(outstanding.completion_boundary, 9);

    fixture.prepare(&a).await?;
    fixture.prepare(&b).await?;
    fixture.confirm(&a, false, true).await?;
    let before = fixture.workload_turn(&a, "private-upgrade-before").await?;
    fixture.confirm(&b, false, true).await?;
    let after = fixture.workload_turn(&a, "private-upgrade-after").await?;
    let (source, pin, first) = fixture.saved(&before).await?.unwrap();
    let (later_source, later_pin, second) = fixture.saved(&after).await?.unwrap();
    assert_eq!(source, Some(profile));
    assert_eq!(later_source, Some(profile));
    assert!(pin.is_some());
    assert_eq!(later_pin, pin);
    assert!(matches!((first, second), (Some(x), Some(y)) if x < y));
    fixture
        .purge_turn(&before, "private-upgrade-before")
        .await?;
    fixture.purge_turn(&after, "private-upgrade-after").await?;
    type PurgedWorkloadCounts = (Option<Uuid>, Option<i64>, Option<i64>, i64);
    let counts: Vec<PurgedWorkloadCounts> = sqlx::query_as(
        "select source_profile_id, confirmed_source_pin_id, through_pin_id, unresolved_paid
           from go_purged_paid_workload where owner_id=$1
          order by through_pin_id nulls last, unresolved_paid",
    )
    .bind(owner)
    .fetch_all(&fixture.pool)
    .await?;
    assert_eq!(
        counts,
        [
            (Some(profile), pin, first, 1),
            (Some(profile), pin, second, 1),
            (Some(profile), None, None, 5),
            (None, None, None, 7),
        ]
    );
    Ok(())
}

mod historical;
