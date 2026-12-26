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
