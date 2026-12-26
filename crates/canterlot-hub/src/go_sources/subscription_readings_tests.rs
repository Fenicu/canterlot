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

    // Сравнение с поведением действующего обзора до добавления новой проекции.
    async fn read(&self, owner: Uuid, now: DateTime<Utc>) -> Value {
        let view = inventory(&self.pool, owner, now, &LimitsConfig::default())
            .await
            .unwrap();
        Value::Array(view.accounts.into_iter().filter(|a| a.lifecycle.mode == GoPairLifecycleMode::Named).map(|a| {
            let window = |w: Option<GoWindowView>| w.map(|w| json!({
                "remaining_percent": 100 - w.used_permille / 10,
                "resets_at": w.resets_at,
                "status": w.status,
                "historical": w.resets_at.is_some_and(|reset| reset <= wire_time(now))
            }));
            let (five_hour, weekly, monthly) = a.windows.map_or((None, None, None), |w| (w.five_hour, w.weekly, w.monthly));
            json!({
                "account": a.account,
                "five_hour": window(five_hour), "weekly": window(weekly), "monthly": window(monthly),
                "observed_at": a.poll.started_at, "age_seconds": a.poll.age_seconds,
                "last_failure": a.poll.last_failure, "last_failure_at": a.poll.last_failure_at,
                "last_good_retained": a.poll.last_good_retained
            })
        }).collect())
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
    Ok(())
}

#[tokio::test]
async fn trial_is_unknown_at_named_activation() -> TestResult {
    let fixture = Fixture::new().await;
    let start = DateTime::parse_from_rfc3339("2025-01-01T12:00:00Z")?.with_timezone(&Utc);
    fixture.observe("alpha", start, true, 32).await?;
    let now = fixture.activate("alpha").await?;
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
