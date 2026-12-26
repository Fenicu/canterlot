//! История квоты именованной подписки при смене источника под прежней меткой.

use canterlot_hub::{
    db,
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollStart, PollStartRequest,
        RecordedPollReply,
    },
    machine_info::{ReportOrigin, apply_report_with_origin},
    quota_identity::QuotaPair,
    quota_lifecycle::{ConversionOutcome, FreshPairConfirmation, confirm_fresh_named_pair_in_tx},
    testkit,
};
use canterlot_proto::{
    go_declarations::{CAPABILITY_GO_DECLARATIONS_V1, SCHEMA_VERSION},
    worker::v1::{
        GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel, GoSourceDeclaration,
        GoSourceState, GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow,
        GoUsageWindowStatus,
    },
};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::support::{task3, task7::Fixture};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const PRIMARY: &str = "go-primary";
const SECONDARY: &str = "go-secondary";
const HISTORY: &str = "/api/v1/limits/history?provider=opencode";

#[derive(Clone, Copy)]
struct Binding {
    account: &'static str,
    profile: Uuid,
    revision: Uuid,
}

impl Binding {
    fn new(account: &'static str) -> Self {
        Self {
            account,
            profile: Uuid::now_v7(),
            revision: Uuid::now_v7(),
        }
    }

    fn declared_source(self) -> GoSourceDeclaration {
        GoSourceDeclaration {
            account: self.account.into(),
            profile_id: self.profile.to_string(),
            binding_revision: self.revision.to_string(),
            source_state: GoSourceState::Ready as i32,
        }
    }

    fn declared_launch(self) -> GoLaunchDeclaration {
        let model = "opencode-go/test-paid";
        GoLaunchDeclaration {
            harness: "opencode".into(),
            account: self.account.into(),
            profile_id: self.profile.to_string(),
            binding_revision: self.revision.to_string(),
            catalog_state: GoCatalogState::Ready as i32,
            models: vec![model.into()],
            model_details: vec![GoLaunchModel {
                model: model.into(),
                efforts: vec!["medium".into()],
                default_effort: "medium".into(),
            }],
        }
    }
}

async fn report(f: &Fixture, connection: Uuid, bindings: &[Binding]) -> TestResult {
    let mut report = task3::report();
    report.harnesses.clear();
    report.go_declarations = Some(GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources: bindings.iter().map(|b| b.declared_source()).collect(),
        launches: bindings.iter().map(|b| b.declared_launch()).collect(),
    });
    apply_report_with_origin(
        &f.pool,
        f.seed.owner_id,
        f.seed.machine_id,
        &report,
        &[CAPABILITY_GO_DECLARATIONS_V1.to_owned()],
        Uuid::now_v7(),
        ReportOrigin {
            connection_id: Some(connection),
            registry: None,
        },
    )
    .await?;
    Ok(())
}

async fn publish(
    f: &Fixture,
    connection_id: Uuid,
    account: &str,
    used_percent: u32,
    kind: &str,
) -> TestResult {
    let restore_generation = f.state.installation.restore_generation;
    let connection = AuthenticatedConnection {
        machine_id: f.seed.machine_id,
        connection_id,
    };
    let mut tx = db::begin(&f.pool).await?;
    let at: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    go_usage::request_poll_in_tx(&mut tx, f.seed.owner_id, account, at).await?;
    let start = go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: f.seed.owner_id,
            account: account.into(),
            connection,
            restore_generation,
            reply_deadline: at + Duration::seconds(60),
        },
        at,
    )
    .await?;
    let PollStart::Started(started) = start else {
        panic!("expected poll start for {account}: {start:?}");
    };
    tx.commit().await?;

    let window = |duration| {
        let reset: DateTime<Utc> = at + duration;
        GoUsagePollWindow {
            status: GoUsageWindowStatus::Ok as i32,
            percent: Some(used_percent),
            resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
            resets_at_nanos: reset.timestamp_subsec_nanos(),
        }
    };
    let reply = GoUsagePollResult {
        account: account.into(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: restore_generation.to_string(),
        connection_id: connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(at.timestamp_millis()).unwrap(),
            rolling: Some(window(Duration::hours(4))),
            weekly: Some(window(Duration::days(6))),
            monthly: Some(window(Duration::days(20))),
        }),
        failure: None,
    };
    let mut tx = db::begin(&f.pool).await?;
    let reply = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: f.seed.owner_id,
            connection,
            restore_generation,
            hub_received_at: at,
            next_due_at: at,
        },
        &reply,
    )
    .await?;
    assert!(
        matches!(reply, RecordedPollReply::Published { .. }),
        "{reply:?}"
    );
    let provenance: (String, bool) = sqlx::query_as(
        "select s.poll_kind, coalesce(
            s.activation_epoch=l.activation_epoch and s.confirmation_id=l.confirmation_id
            and s.attempt>l.activation_attempt_floor and s.hub_started_at>=l.activation_established_at
            and s.source_revision=d.account_revision and s.profile_id=d.profile_id
            and s.binding_revision=d.binding_revision and s.restore_generation=d.restore_generation,
            false)
           from go_usage_snapshots s
           join go_profile_sources d on d.machine_id=s.source_machine_id and d.account=s.account
           left join quota_pair_lifecycle l on (l.owner_id,l.provider,l.account)=
                (s.owner_id,s.provider,s.account)
          where s.owner_id=$1 and s.account=$2 order by s.attempt desc limit 1",
    )
    .bind(f.seed.owner_id)
    .bind(account)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(provenance, (kind.into(), kind == "named"));
    tx.commit().await?;
    Ok(())
}

async fn activate(f: &Fixture, account: &str) -> TestResult {
    let mut tx = db::begin(&f.pool).await?;
    let at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let outcome = confirm_fresh_named_pair_in_tx(
        &mut tx,
        f.seed.owner_id,
        &QuotaPair::new("opencode", account)?,
        &FreshPairConfirmation {
            confirmation_id: Uuid::now_v7(),
            polling_machine_id: f.seed.machine_id,
            expected: None,
        },
        at,
    )
    .await?;
    assert_eq!(
        outcome,
        ConversionOutcome::Confirmed {
            copied_free_blocks: 0
        }
    );
    tx.commit().await?;
    Ok(())
}

fn series(history: &Value, account: &str) -> Option<Value> {
    history["series"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == account)
        .cloned()
}

fn values(row: &Value, window: &str) -> Vec<i64> {
    row[window]
        .as_array()
        .unwrap()
        .iter()
        .map(|point| point["used_permille"].as_i64().unwrap())
        .collect()
}

fn windows(row: &Value) -> [Vec<i64>; 3] {
    ["five_hour", "weekly", "monthly"].map(|window| values(row, window))
}

async fn initial_history(f: &Fixture) -> TestResult<(Uuid, Binding, Binding, Value)> {
    let connection = Uuid::now_v7();
    let primary = Binding::new(PRIMARY);
    let secondary = Binding::new(SECONDARY);
    report(f, connection, &[primary, secondary]).await?;
    publish(f, connection, PRIMARY, 17, "trial").await?;
    let trial = f.get(&format!("{HISTORY}&account={PRIMARY}")).await;
    assert!(series(&trial, PRIMARY).is_none_or(|row| windows(&row).iter().all(Vec::is_empty)));

    activate(f, PRIMARY).await?;
    publish(f, connection, PRIMARY, 31, "named").await?;
    publish(f, connection, SECONDARY, 49, "trial").await?;
    activate(f, SECONDARY).await?;
    publish(f, connection, SECONDARY, 53, "named").await?;
    let baseline = f.get(HISTORY).await;
    assert!(
        windows(&series(&baseline, PRIMARY).unwrap())
            .iter()
            .all(|points| points.contains(&310))
    );
    assert!(
        windows(&series(&baseline, SECONDARY).unwrap())
            .iter()
            .all(|points| points.contains(&530))
    );
    Ok((connection, primary, secondary, baseline))
}

#[tokio::test]
async fn exact_reconnect_preserves_named_quota_history() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (_, primary, secondary, baseline) = initial_history(&f).await?;
    for (account, used) in [(PRIMARY, 310), (SECONDARY, 530)] {
        assert_eq!(
            windows(&series(&baseline, account).unwrap()),
            [vec![used], vec![used], vec![used]],
            "the confirmation projection must not add a trial to named history",
        );
    }
    let connection = Uuid::now_v7();
    report(&f, connection, &[primary, secondary]).await?;
    let reconnected = f.get(HISTORY).await;
    assert_eq!(baseline["series"], reconnected["series"]);

    let primary_row = series(&reconnected, PRIMARY).unwrap();
    let observed_at = primary_row["weekly"][0]["observed_at"].as_str().unwrap();
    let before = f
        .get(&format!("{HISTORY}&account={PRIMARY}&to={observed_at}"))
        .await;
    assert!(
        windows(&series(&before, PRIMARY).unwrap())
            .iter()
            .all(Vec::is_empty)
    );
    let since = f
        .get(&format!("{HISTORY}&account={PRIMARY}&from={observed_at}"))
        .await;
    assert_eq!(series(&since, PRIMARY), Some(primary_row));

    publish(&f, connection, PRIMARY, 36, "named").await?;
    let after = f.get(HISTORY).await;
    let old = series(&baseline, PRIMARY).unwrap();
    let new = series(&after, PRIMARY).unwrap();
    for window in ["five_hour", "weekly", "monthly"] {
        let old_points = old[window].as_array().unwrap();
        let new_points = new[window].as_array().unwrap();
        assert_eq!(&new_points[..old_points.len()], old_points);
        assert_eq!(new_points.len(), old_points.len() + 1);
        assert_eq!(new_points.last().unwrap()["used_permille"], 360);
    }
    assert_eq!(series(&baseline, SECONDARY), series(&after, SECONDARY));
    Ok(())
}

#[tokio::test]
async fn binding_replacement_isolates_named_quota_history() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (connection, _, secondary, baseline) = initial_history(&f).await?;

    report(&f, connection, &[Binding::new(PRIMARY), secondary]).await?;
    let pending = f.get(HISTORY).await;
    publish(&f, connection, PRIMARY, 72, "named").await?;
    let replaced = f.get(HISTORY).await;
    for response in [&pending, &replaced] {
        assert_eq!(series(&baseline, SECONDARY), series(response, SECONDARY));
    }
    assert_eq!(
        [
            windows(&series(&pending, PRIMARY).unwrap()),
            windows(&series(&replaced, PRIMARY).unwrap()),
        ],
        [[vec![], vec![], vec![]], [vec![720], vec![720], vec![720]]],
        "old subscription must be absent both before and after the first replacement poll",
    );
    Ok(())
}

#[tokio::test]
async fn removed_then_reoffered_binding_cannot_recover_old_quota_history() -> TestResult {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (connection, _, secondary, baseline) = initial_history(&f).await?;

    report(&f, connection, &[secondary]).await?;
    let removed = f.get(HISTORY).await;
    assert!(series(&removed, PRIMARY).is_none());
    let filtered = f.get(&format!("{HISTORY}&account={PRIMARY}")).await;

    report(&f, connection, &[Binding::new(PRIMARY), secondary]).await?;
    let reoffered = f.get(HISTORY).await;
    for response in [&removed, &reoffered] {
        assert_eq!(series(&baseline, SECONDARY), series(response, SECONDARY));
    }
    assert!(
        series(&filtered, PRIMARY).is_none_or(|row| windows(&row).iter().all(Vec::is_empty))
            && series(&reoffered, PRIMARY)
                .is_some_and(|row| windows(&row).iter().all(Vec::is_empty)),
        "old subscription must be hidden in filtered removal and unfiltered reoffer: filtered={filtered}, reoffered={reoffered}"
    );
    Ok(())
}
