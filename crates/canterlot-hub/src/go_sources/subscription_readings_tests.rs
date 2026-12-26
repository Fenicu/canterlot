use super::*;
use chrono::Duration;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct Fixture {
    pool: PgPool,
    owner: Uuid,
    other: Uuid,
    machine: Uuid,
    restore: Uuid,
}

impl Fixture {
    async fn new() -> Self {
        let fixture = Self {
            pool: crate::testkit::db().await,
            owner: Uuid::now_v7(),
            other: Uuid::now_v7(),
            machine: Uuid::now_v7(),
            restore: Uuid::now_v7(),
        };
        sqlx::query("insert into owners(id) values($1),($2)")
            .bind(fixture.owner)
            .bind(fixture.other)
            .execute(&fixture.pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into machines(id,owner_id,name) values($1,$2,'machine-private-sentinel')",
        )
        .bind(fixture.machine)
        .bind(fixture.owner)
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into installation(installation_id,restore_generation,owner_id)
                     values(gen_random_uuid(),$1,$2)",
        )
        .bind(fixture.restore)
        .bind(fixture.owner)
        .execute(&fixture.pool)
        .await
        .unwrap();
        fixture
    }

    async fn activate(&self, account: &str) -> Result<DateTime<Utc>, sqlx::Error> {
        sqlx::query_scalar(
            "insert into quota_pair_lifecycle
               (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
             values($1,'opencode',$2,'named','fresh',clock_timestamp(),gen_random_uuid(),$3)
             returning activation_established_at",
        )
        .bind(self.owner)
        .bind(account)
        .bind(self.machine)
        .fetch_one(&self.pool)
        .await
    }

    async fn observe(
        &self,
        account: &str,
        started: DateTime<Utc>,
        trial: bool,
        used: i32,
    ) -> TestResult {
        sqlx::query(
            "insert into go_account_revisions(machine_id,account,revision) values($1,$2,731)",
        )
        .bind(self.machine)
        .bind(account)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "insert into go_profile_sources
               (machine_id,account,profile_id,binding_revision,source_state,account_revision,
                connection_id,restore_generation)
             values($1,$2,gen_random_uuid(),gen_random_uuid(),'ready',731,gen_random_uuid(),$3)",
        )
        .bind(self.machine)
        .bind(account)
        .bind(self.restore)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "insert into go_launch_declarations
               (machine_id,harness,account,profile_id,binding_revision,catalog_state,
                catalog_generation,connection_id,restore_generation)
             select machine_id,h,account,profile_id,binding_revision,'missing',1,
                    connection_id,restore_generation
               from go_profile_sources cross join (values ('pi'),('opencode')) as harnesses(h)
              where machine_id=$1 and account=$2",
        )
        .bind(self.machine)
        .bind(account)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "insert into go_usage_poll_state
               (owner_id,account,source_machine_id,source_profile_id,source_binding_revision,
                latest_attempt,last_success_attempt,last_success_fetched_at,last_success_received_at)
             select $1,account,machine_id,profile_id,binding_revision,1,1,$4,$4
               from go_profile_sources where machine_id=$2 and account=$3",
        )
        .bind(self.owner)
        .bind(self.machine)
        .bind(account)
        .bind(started)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "insert into go_usage_snapshots
               (id,owner_id,account,source_machine_id,connection_id,restore_generation,
                profile_id,binding_revision,attempt,hub_started_at,worker_fetched_at,hub_received_at,
                completion_boundary,rolling_status,rolling_percent,rolling_resets_at,
                weekly_status,weekly_percent,weekly_resets_at,
                monthly_status,monthly_percent,monthly_resets_at,
                poll_kind,activation_epoch,confirmation_id,source_revision)
             select gen_random_uuid(),$1,d.account,d.machine_id,d.connection_id,d.restore_generation,
                    d.profile_id,d.binding_revision,1,$4,$4,$4,
                    0,'ok',$5,$4+interval '2 minutes',
                    'rate_limited',$5+1,$4+interval '6 days',
                    'ok',$5+2,$4+interval '29 days',
                    case when $6 then 'trial' else 'named' end,
                    l.activation_epoch,l.confirmation_id,d.account_revision
               from go_profile_sources d left join quota_pair_lifecycle l
                 on l.owner_id=$1 and l.provider='opencode' and l.account=d.account
              where d.machine_id=$2 and d.account=$3",
        )
        .bind(self.owner)
        .bind(self.machine)
        .bind(account)
        .bind(started)
        .bind(used)
        .bind(trial)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn fail(&self, account: &str, at: DateTime<Utc>) -> TestResult {
        sqlx::query(
            "update go_usage_poll_state p
                set latest_attempt=2,last_failure_attempt=2,last_failure_at=$3,
                    last_failure_code='private-sentinel:/mock/internal/path',
                    attempt_provenance_attempt=2,attempt_poll_kind='named',
                    attempt_activation_epoch=l.activation_epoch,
                    attempt_confirmation_id=l.confirmation_id,attempt_source_revision=731
               from quota_pair_lifecycle l
              where p.owner_id=$1 and p.account=$2
                and (l.owner_id,l.provider,l.account)=(p.owner_id,p.provider,p.account)",
        )
        .bind(self.owner)
        .bind(account)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn read(&self, owner: Uuid, now: DateTime<Utc>) -> Value {
        let view = subscription_readings::read(&self.pool, owner, now, &LimitsConfig::default())
            .await
            .unwrap();
        serde_json::to_value(view).unwrap()
    }
}

#[tokio::test]
async fn named_controls_preserve_independent_readings_and_safe_failure() -> TestResult {
    let fixture = Fixture::new().await;
    fixture.activate("alpha").await?;
    let activated = fixture.activate("bravo").await?;
    let start = activated + Duration::seconds(1);
    let now = start + Duration::minutes(3);
    fixture.observe("alpha", start, false, 32).await?;
    fixture.observe("bravo", start, false, 63).await?;
    fixture.fail("alpha", start + Duration::seconds(10)).await?;
    let view = fixture.read(fixture.owner, now).await;
    let rows = view.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        json!({
            "account": "alpha",
            "harnesses": ["opencode", "pi"], "source_available": true,
            "five_hour": {"remaining_percent":68,"resets_at":wire_time(start+Duration::minutes(2)),"status":"ok","historical":true},
            "weekly": {"remaining_percent":67,"resets_at":wire_time(start+Duration::days(6)),"status":"rate_limited","historical":false},
            "monthly": {"remaining_percent":66,"resets_at":wire_time(start+Duration::days(29)),"status":"ok","historical":false},
            "observed_at": wire_time(start), "age_seconds": 180,
            "last_failure":"unavailable","last_failure_at":wire_time(start+Duration::seconds(10)),
            "last_good_retained":true
        })
    );
    assert_eq!(rows[1]["account"], "bravo");
    assert_eq!(rows[1]["five_hour"]["remaining_percent"], 37);
    assert_eq!(rows[1]["weekly"]["remaining_percent"], 36);
    assert_eq!(rows[1]["monthly"]["remaining_percent"], 35);
    assert_eq!(rows[1]["last_failure"], Value::Null);
    let output = view.to_string();
    for sentinel in [
        "machine-private-sentinel",
        "private-sentinel",
        "/mock/internal/path",
        &fixture.owner.to_string(),
        &fixture.machine.to_string(),
        &fixture.restore.to_string(),
    ] {
        assert!(!output.contains(sentinel), "{sentinel}");
    }
    assert_eq!(fixture.read(fixture.other, now).await, json!([]));
    sqlx::query(
        "update go_usage_poll_state set last_failure_code='wire_rate_limited'
                 where owner_id=$1 and account='alpha'",
    )
    .bind(fixture.owner)
    .execute(&fixture.pool)
    .await?;
    let limited = fixture.read(fixture.owner, now).await;
    assert_eq!(limited[0]["last_failure"], "rate_limited");
    assert_eq!(limited[0]["last_good_retained"], true);

    Ok(())
}

#[tokio::test]
async fn trial_is_unknown_at_named_activation() -> TestResult {
    let fixture = Fixture::new().await;
    let start = DateTime::parse_from_rfc3339("2025-01-01T12:00:00Z")?.with_timezone(&Utc);
    fixture.observe("alpha", start, true, 32).await?;
    fixture.activate("alpha").await?;
    let now = start + Duration::seconds(1);
    // Закрепляем время активации, чтобы окна пробного замера ещё не истекли.
    sqlx::query(
        "update quota_pair_lifecycle set activation_established_at=$2
                 where owner_id=$1 and provider='opencode' and account='alpha'",
    )
    .bind(fixture.owner)
    .bind(now)
    .execute(&fixture.pool)
    .await?;
    let view = fixture.read(fixture.owner, now).await;
    assert_eq!(view[0]["account"], "alpha");
    assert_eq!(
        view[0]["five_hour"],
        Value::Null,
        "trial must not appear as named"
    );
    assert_eq!(view[0]["observed_at"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn stale_named_reading_keeps_its_date_and_missing_windows_stay_unknown() -> TestResult {
    let fixture = Fixture::new().await;
    let activated = fixture.activate("alpha").await?;
    fixture.activate("empty").await?;
    let start = activated + Duration::seconds(1);
    let now = start + Duration::hours(1);
    fixture.observe("alpha", start, false, 32).await?;
    sqlx::query(
        "update go_usage_snapshots set monthly_resets_at=hub_received_at where owner_id=$1",
    )
    .bind(fixture.owner)
    .execute(&fixture.pool)
    .await?;
    let view = fixture.read(fixture.owner, now).await;
    assert_eq!(view[0]["weekly"]["historical"], true);
    assert_eq!(view[0]["weekly"]["remaining_percent"], 67);
    assert_eq!(view[0]["weekly"]["status"], "rate_limited");
    assert_eq!(view[0]["monthly"], Value::Null);
    assert_eq!(view[0]["observed_at"], wire_time(start));
    assert_eq!(view[0]["age_seconds"], 3600);
    assert_eq!(
        view[1],
        json!({
            "account":"empty", "harnesses":[], "source_available":false,
            "five_hour":null, "weekly":null, "monthly":null,
            "observed_at":null,"age_seconds":null, "last_failure":null, "last_failure_at":null,
            "last_good_retained":false
        })
    );
    Ok(())
}

#[tokio::test]
async fn replacement_and_return_do_not_restore_previous_reading_or_failure() -> TestResult {
    let fixture = Fixture::new().await;
    let activated = fixture.activate("alpha").await?;
    let start = activated + Duration::seconds(1);
    let now = start + Duration::seconds(20);
    fixture.observe("alpha", start, false, 32).await?;
    fixture.fail("alpha", start + Duration::seconds(10)).await?;
    let original = fixture.read(fixture.owner, now).await;
    assert_eq!(original[0]["five_hour"]["remaining_percent"], 68);
    assert_eq!(original[0]["last_failure"], "unavailable");
    let binding: Uuid = sqlx::query_scalar(
        "select binding_revision from go_profile_sources where machine_id=$1 and account='alpha'",
    )
    .bind(fixture.machine)
    .fetch_one(&fixture.pool)
    .await?;
    for (revision, binding) in [(732_i64, Uuid::now_v7()), (733, binding)] {
        let mut tx = crate::db::begin(&fixture.pool).await?;
        sqlx::query(
            "update go_profile_sources set account_revision=$2,binding_revision=$3
                     where machine_id=$1 and account='alpha'",
        )
        .bind(fixture.machine)
        .bind(revision)
        .bind(binding)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update go_account_revisions set revision=$2
                     where machine_id=$1 and account='alpha'",
        )
        .bind(fixture.machine)
        .bind(revision)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update go_usage_poll_state set source_binding_revision=$2
                     where owner_id=$1 and account='alpha'",
        )
        .bind(fixture.owner)
        .bind(binding)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let view = fixture.read(fixture.owner, now).await;
        assert_eq!(view[0]["account"], "alpha");
        assert_eq!(view[0]["five_hour"], Value::Null);
        assert_eq!(view[0]["observed_at"], Value::Null);
        assert_eq!(view[0]["last_failure"], Value::Null);
        assert_eq!(view[0]["last_good_retained"], false);
    }
    Ok(())
}

#[tokio::test]
async fn reactivation_with_same_label_and_source_requires_new_evidence() -> TestResult {
    let fixture = Fixture::new().await;
    let activated = fixture.activate("alpha").await?;
    let start = activated + Duration::seconds(1);
    fixture.observe("alpha", start, false, 32).await?;
    fixture.fail("alpha", start + Duration::seconds(10)).await?;
    let now = start + Duration::seconds(20);
    assert_eq!(
        fixture.read(fixture.owner, now).await[0]["last_good_retained"],
        true
    );
    sqlx::query(
        "update quota_pair_lifecycle set confirmation_id=gen_random_uuid()
                 where owner_id=$1 and provider='opencode' and account='alpha'",
    )
    .bind(fixture.owner)
    .execute(&fixture.pool)
    .await?;
    let view = fixture.read(fixture.owner, now).await;
    assert_eq!(view[0]["account"], "alpha");
    assert_eq!(view[0]["five_hour"], Value::Null);
    assert_eq!(view[0]["last_failure"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn failed_refresh_stays_visible_during_retry_until_new_success() -> TestResult {
    use canterlot_proto::worker::v1::{
        GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollResult, GoUsagePollSuccess,
        GoUsagePollWindow, GoUsageWindowStatus,
    };
    use go_usage::{
        AuthenticatedConnection, PollReplyTrust, PollStart, PollStartRequest, RecordedPollReply,
        StartedPoll, record_reply_in_tx, request_poll_in_tx, start_poll_in_tx,
    };

    let fixture = Fixture::new().await;
    let observed = fixture.activate("alpha").await? + Duration::seconds(1);
    fixture.observe("alpha", observed, false, 32).await?;
    let connection = AuthenticatedConnection {
        machine_id: fixture.machine,
        connection_id: sqlx::query_scalar(
            "select connection_id from go_profile_sources where machine_id=$1 and account='alpha'",
        )
        .bind(fixture.machine)
        .fetch_one(&fixture.pool)
        .await?,
    };
    let start = |now| {
        let fixture = &fixture;
        async move {
            let mut tx = crate::db::begin(&fixture.pool).await?;
            request_poll_in_tx(&mut tx, fixture.owner, "alpha", now).await?;
            let result = start_poll_in_tx(
                &mut tx,
                &PollStartRequest {
                    owner_id: fixture.owner,
                    account: "alpha".into(),
                    connection,
                    restore_generation: fixture.restore,
                    reply_deadline: now + Duration::seconds(30),
                },
                now,
            )
            .await?;
            tx.commit().await?;
            let PollStart::Started(started) = result else {
                panic!("expected poll start, got {result:?}");
            };
            Ok::<_, sqlx::Error>(started)
        }
    };
    let reply = |poll: &StartedPoll| GoUsagePollResult {
        account: poll.request.account.clone(),
        profile_id: poll.request.profile_id.to_string(),
        binding_revision: poll.request.binding_revision.to_string(),
        attempt: poll.request.attempt,
        restore_generation: poll.request.restore_generation.to_string(),
        connection_id: poll.request.connection_id.to_string(),
        success: None,
        failure: None,
    };
    let record = |at, response| {
        let fixture = &fixture;
        async move {
            let mut tx = crate::db::begin(&fixture.pool).await?;
            let result = record_reply_in_tx(
                &mut tx,
                PollReplyTrust {
                    owner_id: fixture.owner,
                    connection,
                    restore_generation: fixture.restore,
                    hub_received_at: at,
                    next_due_at: at + Duration::seconds(5),
                },
                &response,
            )
            .await?;
            tx.commit().await?;
            Ok::<_, sqlx::Error>(result)
        }
    };

    let refresh = start(observed + Duration::seconds(5)).await?;
    let failed_at = observed + Duration::seconds(7);
    assert!(matches!(
        record(
            failed_at,
            GoUsagePollResult {
                failure: Some(GoUsagePollFailure {
                    code: GoUsagePollFailureCode::RateLimited as i32,
                    retry_after_seconds: None,
                }),
                ..reply(&refresh)
            },
        )
        .await?,
        RecordedPollReply::Failed { attempt: 2, .. }
    ));
    let before = fixture.read(fixture.owner, failed_at).await;
    assert_eq!(before[0]["last_failure"], "rate_limited");
    assert_eq!(before[0]["last_good_retained"], true);

    let retry_at = failed_at + Duration::seconds(5);
    let retry = start(retry_at).await?;
    let during = fixture.read(fixture.owner, retry_at).await;
    assert_eq!(during[0]["observed_at"], wire_time(observed));
    assert_eq!(during[0]["five_hour"]["remaining_percent"], 68);

    let fetched = retry_at + Duration::seconds(1);
    let window = |delay: Duration| {
        let reset = fetched + delay;
        Some(GoUsagePollWindow {
            status: GoUsageWindowStatus::Ok as i32,
            percent: Some(35),
            resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
            resets_at_nanos: reset.timestamp_subsec_nanos(),
        })
    };
    let received = fetched + Duration::seconds(1);
    assert!(matches!(
        record(
            received,
            GoUsagePollResult {
                success: Some(GoUsagePollSuccess {
                    fetched_at_ms: u64::try_from(fetched.timestamp_millis()).unwrap(),
                    rolling: window(Duration::hours(4)),
                    weekly: window(Duration::days(6)),
                    monthly: window(Duration::days(29)),
                }),
                ..reply(&retry)
            },
        )
        .await?,
        RecordedPollReply::Published { .. }
    ));
    let after = fixture.read(fixture.owner, received).await;
    assert_eq!(after[0]["observed_at"], wire_time(retry_at));
    assert_eq!(after[0]["five_hour"]["remaining_percent"], 65);
    assert_eq!(after[0]["last_good_retained"], false);
    assert_eq!(after[0]["last_failure"], Value::Null);
    assert_eq!(
        during[0]["last_good_retained"], true,
        "failed refresh must stay visible during retry"
    );
    assert_eq!(during[0]["last_failure"], "unavailable");
    assert_eq!(during[0]["last_failure_at"], wire_time(failed_at));
    Ok(())
}

#[tokio::test]
async fn named_projection_marks_fractional_expiry_and_exact_reset() -> TestResult {
    let fixture = Fixture::new().await;
    let activated = fixture.activate("alpha").await?;
    let start = activated + Duration::seconds(1);
    fixture.observe("alpha", start, false, 32).await?;
    let cutoff = Duration::from_std(LimitsConfig::default().stale_after)?;
    for (elapsed, five_hour, weekly) in [
        (
            Duration::minutes(2) - Duration::milliseconds(1),
            false,
            false,
        ),
        (Duration::minutes(2), true, false),
        (cutoff, true, false),
        (cutoff + Duration::milliseconds(1), true, true),
    ] {
        let rows = fixture.read(fixture.owner, start + elapsed).await;
        assert_eq!(rows[0]["five_hour"]["historical"], five_hour);
        assert_eq!(rows[0]["weekly"]["historical"], weekly);
    }
    Ok(())
}
