use std::time::Duration;

use axum::http::Method;
use canterlot_hub::{
    config::{HubTimers, LimitsConfig},
    grpc::HubGrpc,
    http::{self, AppState},
    machines, testkit,
};
use canterlot_proto::worker::v1::{AgentCallRequest, worker_data_server::WorkerData};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tonic::Request;
use uuid::Uuid;

async fn declare(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    state: &str,
    harnesses: &[&str],
) {
    sqlx::query("insert into go_account_revisions(machine_id,account,revision) values($1,$2,1)")
        .bind(machine)
        .bind(account)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into go_profile_sources
         (machine_id,account,profile_id,binding_revision,source_state,account_revision,
          connection_id,restore_generation)
         select $1,$2,gen_random_uuid(),gen_random_uuid(),$3,1,gen_random_uuid(),restore_generation
           from installation",
    )
    .bind(machine)
    .bind(account)
    .bind(state)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into quota_pair_lifecycle
         (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id,updated_at)
         values($1,'opencode',$2,'named','fresh',now(),gen_random_uuid(),$3,now())",
    )
    .bind(owner)
    .bind(account)
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_launch_declarations
         (machine_id,harness,account,profile_id,binding_revision,catalog_state,
          catalog_generation,connection_id,restore_generation)
         select machine_id,h,account,profile_id,binding_revision,'ready',1,connection_id,restore_generation
           from go_profile_sources cross join unnest($3::text[]) h
          where machine_id=$1 and account=$2",
    )
    .bind(machine)
    .bind(account)
    .bind(harnesses)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_reading(pool: &PgPool, owner: Uuid, account: &str, now: DateTime<Utc>) {
    sqlx::query(
        "update quota_pair_lifecycle set activation_established_at=$2 - interval '1 day'
         where owner_id=$1 and account=$3",
    )
    .bind(owner)
    .bind(now)
    .bind(account)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_usage_snapshots
         (id,owner_id,account,source_machine_id,connection_id,restore_generation,profile_id,
          binding_revision,attempt,hub_started_at,worker_fetched_at,hub_received_at,
          completion_boundary,rolling_status,rolling_percent,rolling_resets_at,weekly_status,
          weekly_percent,weekly_resets_at,monthly_status,monthly_percent,monthly_resets_at,
          poll_kind,activation_epoch,confirmation_id,source_revision)
         select gen_random_uuid(),l.owner_id,l.account,s.machine_id,s.connection_id,s.restore_generation,
                s.profile_id,s.binding_revision,1,$2 - interval '5 min',$2 - interval '4 min',
                $2 - interval '4 min',0,'ok',20,$2 - interval '2 min',
                'rate_limited',99,$2 + interval '1 day','ok',40,$2 + interval '20 days',
                'named',l.activation_epoch,l.confirmation_id,s.account_revision
           from quota_pair_lifecycle l join go_profile_sources s
             on s.machine_id=l.polling_machine_id and s.account=l.account
          where l.owner_id=$1 and l.account=$3",
    )
    .bind(owner)
    .bind(now)
    .bind(account)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_usage_poll_state
         (owner_id,account,source_machine_id,source_profile_id,source_binding_revision,latest_attempt,
          last_success_attempt,last_success_fetched_at,last_success_received_at,last_failure_at,
          last_failure_attempt,last_failure_code,attempt_provenance_attempt,attempt_poll_kind,
          attempt_activation_epoch,attempt_confirmation_id,attempt_source_revision)
         select owner_id,account,source_machine_id,profile_id,binding_revision,2,1,worker_fetched_at,
                hub_received_at,$2 - interval '1 min',2,'wire_unauthorized',2,'named',
                activation_epoch,confirmation_id,source_revision
           from go_usage_snapshots where owner_id=$1 and account=$3",
    )
    .bind(owner)
    .bind(now)
    .bind(account)
    .execute(pool)
    .await
    .unwrap();
}

fn row<'a>(rows: &'a Value, account: &str) -> &'a Value {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|row| row["provider"] == "opencode" && row["account"] == account)
        .unwrap_or_else(|| panic!("missing {account} in {rows}"))
}

async fn get(client: &testkit::TestClient, path: &str) -> Value {
    let reply = client.send(Method::GET, path, None, None).await;
    assert_eq!(reply.status.as_u16(), 200);
    reply.json()
}

fn stable_reading(row: &Value) -> Value {
    let subscription = &row["subscription"];
    let mut reading = subscription
        .as_object()
        .unwrap_or_else(|| panic!("missing subscription on {}", row["account"]))
        .clone();
    assert!(reading.remove("age_seconds").is_some());
    Value::Object(reading)
}

struct ReadFixture {
    pool: PgPool,
    hub: HubGrpc,
    client: testkit::TestClient,
    owner: Uuid,
    machine: machines::NewMachine,
    execution: Uuid,
    _dir: tempfile::TempDir,
}

async fn fixture(stale_after: Duration) -> ReadFixture {
    let pool = testkit::db().await;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let (mut deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let limits = LimitsConfig {
        stale_after,
        ..Default::default()
    };
    deps.limits = limits.clone();
    let owner = deps.installation.owner_id;
    let timers = HubTimers::default();
    let hub = HubGrpc::new(
        pool.clone(),
        deps.registry.clone(),
        deps.installation,
        timers,
    )
    .with_limits(limits);
    let client = testkit::TestClient::in_process(http::router(AppState::new(deps))).as_owner();
    let machine = machines::add(&pool, owner, "synthetic-reader")
        .await
        .unwrap();
    testkit::offer_provider(&pool, machine.machine_id, "opencode").await;
    sqlx::query("insert into provider_limits(provider,account) values('opencode','owner') on conflict do nothing")
        .execute(&pool)
        .await
        .unwrap();
    let conversation = testkit::seed_conversation(&pool, owner, machine.machine_id).await;
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(&pool)
    .await
    .unwrap();
    ReadFixture {
        pool,
        hub,
        client,
        owner,
        machine,
        execution,
        _dir,
    }
}

async fn agent_report(hub: &HubGrpc, execution: Uuid, token: &str) -> Value {
    let mut request = Request::new(AgentCallRequest {
        execution_id: execution.to_string(),
        generation: 1,
        call_id: Uuid::now_v7().to_string(),
        tool: "limits.report".into(),
        arguments_json: json!({"provider":"opencode"}).to_string(),
    });
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let response = WorkerData::agent_call(hub, request)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.error_code, "", "{}", response.error_message);
    serde_json::from_str(&response.result_json).unwrap()
}

#[tokio::test]
async fn named_subscription_uses_one_read_contract_on_http_snapshot_and_agent_report() {
    let ReadFixture {
        pool,
        hub,
        client,
        owner,
        machine,
        execution,
        _dir,
    } = fixture(Duration::from_secs(30)).await;
    declare(
        &pool,
        owner,
        machine.machine_id,
        "go-main",
        "ready",
        &["pi", "opencode"],
    )
    .await;
    declare(
        &pool,
        owner,
        machine.machine_id,
        "go-secondary",
        "missing",
        &["pi"],
    )
    .await;

    let stranger = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(stranger)
        .execute(&pool)
        .await
        .unwrap();
    let other_machine = machines::add(&pool, stranger, "synthetic-foreign")
        .await
        .unwrap();
    declare(
        &pool,
        stranger,
        other_machine.machine_id,
        "go-foreign",
        "ready",
        &["pi"],
    )
    .await;

    let now = Utc::now();
    seed_reading(&pool, owner, "go-main", now).await;
    let all = get(&client, "/api/v1/limits").await;
    let filtered = get(&client, "/api/v1/limits?provider=opencode&account=go-main").await;
    assert_eq!(filtered.as_array().unwrap().len(), 1);
    let account_only = get(&client, "/api/v1/limits?account=go-secondary").await;
    assert_eq!(account_only.as_array().unwrap().len(), 1);
    let provider_only = get(&client, "/api/v1/limits?provider=opencode").await;
    assert_eq!(provider_only.as_array().unwrap().len(), 3);
    let snapshot = get(&client, "/api/v1/snapshot/conversations").await;
    let report = agent_report(&hub, execution, &machine.token).await;

    let main = row(&all, "go-main");
    let secondary = row(&all, "go-secondary");
    assert_eq!(main["weekly"]["used_permille"], 990);
    assert_eq!(main["direct"]["last_failure"], "unauthorized");
    assert!(secondary["weekly"].is_null());
    assert_eq!(
        row(&report["providers"], "go-main")["windows"][1]["fresh"],
        true
    );
    for rows in [&all, &snapshot["data"]["limits"], &report["providers"]] {
        assert!(row(rows, "owner").get("subscription").is_none());
        assert!(!rows.to_string().contains("go-foreign"));
    }

    let main_reading = stable_reading(main);
    let secondary_reading = stable_reading(secondary);
    let wire_time = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    assert_eq!(
        main_reading,
        json!({
            "account":"go-main", "harnesses":["opencode","pi"], "source_available":true,
            "five_hour":{"remaining_percent":80,"resets_at":wire_time(now-TimeDelta::minutes(2)),"status":"ok","historical":true},
            "weekly":{"remaining_percent":1,"resets_at":wire_time(now+TimeDelta::days(1)),"status":"rate_limited","historical":true},
            "monthly":{"remaining_percent":60,"resets_at":wire_time(now+TimeDelta::days(20)),"status":"ok","historical":true},
            "observed_at":wire_time(now-TimeDelta::minutes(5)), "last_failure":"unauthorized",
            "last_failure_at":wire_time(now-TimeDelta::minutes(1)), "last_good_retained":true
        })
    );
    assert_eq!(
        secondary_reading,
        json!({
            "account":"go-secondary", "harnesses":["pi"], "source_available":false,
            "five_hour":null, "weekly":null, "monthly":null, "observed_at":null,
            "last_failure":null, "last_failure_at":null, "last_good_retained":false
        })
    );
    assert!(main["subscription"]["age_seconds"].as_i64().unwrap() >= 300);
    assert!(secondary["subscription"]["age_seconds"].is_null());
    assert_eq!(stable_reading(row(&filtered, "go-main")), main_reading);
    assert_eq!(
        stable_reading(row(&account_only, "go-secondary")),
        secondary_reading
    );
    for rows in [
        &provider_only,
        &snapshot["data"]["limits"],
        &report["providers"],
    ] {
        assert_eq!(stable_reading(row(rows, "go-main")), main_reading);
        assert_eq!(stable_reading(row(rows, "go-secondary")), secondary_reading);
    }

    let text = report["text"].as_str().unwrap();
    for expected in [
        "Go · go-main",
        "Go · go-secondary",
        "80% remaining",
        "1% remaining",
        "60% remaining",
        "rate limited",
        "historical",
        "no reading",
        "source unavailable",
        &format!(
            "refresh failed at {} (unauthorized)",
            wire_time(now - TimeDelta::minutes(1))
        ),
        "last good reading retained",
        &wire_time(now + TimeDelta::days(1)),
        &wire_time(now - TimeDelta::minutes(5)),
    ] {
        assert!(text.contains(expected), "missing {expected} in {text}");
    }
    for private in [
        "synthetic-reader",
        &machine.machine_id.to_string(),
        "wire_unauthorized",
    ] {
        assert!(!text.contains(private), "{text}");
    }
    assert_eq!(
        report["hint"],
        "Fresh means observed within the last ten minutes."
    );

    sqlx::query("update go_profile_sources set source_state='ready' where machine_id=$1 and account='go-secondary'")
        .bind(machine.machine_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update go_usage_snapshots set monthly_resets_at=hub_received_at where owner_id=$1 and account='go-main'")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update go_usage_poll_state set last_failure_code='synthetic-internal-detail' where owner_id=$1 and account='go-main'")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let updated = get(&client, "/api/v1/limits").await;
    let main = &row(&updated, "go-main")["subscription"];
    assert!(main["monthly"].is_null());
    assert_eq!(main["weekly"]["remaining_percent"], 1);
    assert_eq!(main["last_failure"], "unavailable");
    assert_eq!(main["last_good_retained"], true);
    assert!(!main.to_string().contains("synthetic-internal-detail"));
    let secondary = &row(&updated, "go-secondary")["subscription"];
    assert_eq!(secondary["source_available"], true);
    assert!(secondary["observed_at"].is_null());
}

#[tokio::test]
async fn subscription_harnesses_include_unavailable_catalogs_but_not_unmatched_declarations() {
    let f = fixture(Duration::from_secs(30)).await;
    let machine = f.machine.machine_id;
    declare(
        &f.pool,
        f.owner,
        machine,
        "go-pi",
        "ready",
        &["pi", "opencode"],
    )
    .await;
    declare(&f.pool, f.owner, machine, "go-usage-only", "ready", &[]).await;
    sqlx::query("update go_launch_declarations set catalog_state='stale' where machine_id=$1 and account='go-pi' and harness='pi'")
        .bind(machine)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update go_launch_declarations set binding_revision=gen_random_uuid() where machine_id=$1 and account='go-pi' and harness='opencode'")
        .bind(machine)
        .execute(&f.pool)
        .await
        .unwrap();
    let http = get(&f.client, "/api/v1/limits").await;
    let report = agent_report(&f.hub, f.execution, &f.machine.token).await;
    assert_eq!(row(&http, "go-pi")["direct"]["consumers"], json!([]));
    assert_eq!(
        row(&http, "go-pi")["subscription"]["source_available"],
        true
    );
    for rows in [&http, &report["providers"]] {
        assert_eq!(
            row(rows, "go-usage-only")["subscription"]["harnesses"],
            json!([])
        );
        assert_eq!(
            row(rows, "go-pi")["subscription"]["harnesses"],
            json!(["pi"])
        );
    }
}

#[tokio::test]
async fn named_report_renders_only_eligible_forecasts_for_each_pair_and_window() {
    let f = fixture(Duration::from_secs(600)).await;
    for account in ["go-fresh", "go-stale"] {
        declare(
            &f.pool,
            f.owner,
            f.machine.machine_id,
            account,
            "ready",
            &["pi"],
        )
        .await;
    }
    let now = Utc::now();
    seed_reading(&f.pool, f.owner, "go-fresh", now).await;
    seed_reading(&f.pool, f.owner, "go-stale", now - TimeDelta::hours(1)).await;

    let http = get(&f.client, "/api/v1/limits").await;
    let report = agent_report(&f.hub, f.execution, &f.machine.token).await;
    let fresh = row(&http, "go-fresh");
    let stale = row(&http, "go-stale");
    assert_eq!(fresh["subscription"]["weekly"]["historical"], false);
    assert_eq!(stale["subscription"]["weekly"]["historical"], true);
    assert!(fresh["weekly"]["forecast"].is_object());
    assert!(fresh["monthly"]["forecast"].is_object());
    assert!(fresh["five_hour"]["forecast"].is_null());
    assert!(stale["weekly"]["forecast"].is_null());
    for (account, eligible) in [("go-fresh", true), ("go-stale", false)] {
        let windows = &row(&report["providers"], account)["windows"];
        assert!(windows[0]["forecast"].is_null());
        assert_eq!(windows[1]["forecast"].is_object(), eligible);
        assert_eq!(windows[3]["forecast"].is_object(), eligible);
        let budget = report["text"]
            .as_str()
            .unwrap()
            .lines()
            .find(|line| line.starts_with(&format!("Go · {account}:")))
            .unwrap();
        assert_eq!(
            budget.matches("at the average pace").count(),
            if eligible { 2 } else { 0 },
            "{budget}"
        );
        let five = budget.split(';').next().unwrap();
        assert!(five.contains("historical"));
        // Как в листе подписки, после сбоя остаток прошлый даже до сброса.
        assert_eq!(windows[0]["reset_passed"], true);
        assert_eq!(windows[1]["reset_passed"], false);
        assert_eq!(
            (
                five.contains("reset already passed"),
                budget.matches("reset already passed").count(),
                budget.contains("weekly window had 1% remaining")
            ),
            (true, 1, true),
            "{budget}"
        );
    }
}

#[tokio::test]
async fn phone_and_report_keep_two_go_balances_separate_from_legacy_usage() {
    let f = fixture(Duration::from_secs(2100)).await;
    let machine = f.machine.machine_id;
    let pairs = [
        ("main", "opencode", [87, 53, 31]),
        ("secondary", "pi", [64, 42, 16]),
    ];
    for (account, harness, _) in pairs {
        declare(&f.pool, f.owner, machine, account, "ready", &[harness]).await;
    }
    // Отсчёт от регистрации второй пары. Остатки и сроки как в карточках FakeHub.
    let at: DateTime<Utc> = sqlx::query_scalar(
        "select converted_at from quota_pair_lifecycle where owner_id=$1 and account='secondary'",
    )
    .bind(f.owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    for (account, _, [five, week, month]) in pairs {
        // В заготовке начало замера на пять минут раньше опорного времени, здесь нужна одна.
        seed_reading(&f.pool, f.owner, account, at + TimeDelta::minutes(4)).await;
        sqlx::query(
            "update go_usage_snapshots set rolling_percent=$3, weekly_percent=$4, monthly_percent=$5,
                weekly_status='ok', rolling_resets_at=hub_received_at + interval '130 min',
                weekly_resets_at=hub_received_at + interval '3600 min',
                monthly_resets_at=hub_received_at + interval '22080 min'
              where owner_id=$1 and account=$2",
        )
        .bind(f.owner).bind(account).bind(100 - five).bind(100 - week).bind(100 - month)
        .execute(&f.pool).await.unwrap();
    }
    sqlx::query(
        "update go_usage_poll_state set latest_attempt=1, attempt_provenance_attempt=1,
            last_failure_at=null, last_failure_code=null, last_failure_attempt=null where owner_id=$1",
    )
    .bind(f.owner).execute(&f.pool).await.unwrap();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_observed_at)
         values('opencode','main',990,$1)",
    )
    .bind(at)
    .execute(&f.pool)
    .await
    .unwrap();

    let snapshot = get(&f.client, "/api/v1/snapshot/conversations").await;
    let report = agent_report(&f.hub, f.execution, &f.machine.token).await;
    let text = report["text"].as_str().unwrap();
    assert_eq!(text.matches("Go · ").count(), 2, "{text}");
    assert!(text.contains("OpenCode API budget (owner)"));
    assert!(!text.contains("99% used"));
    for (account, harness, balances) in pairs {
        let phone = row(&snapshot["data"]["limits"], account);
        let agent = row(&report["providers"], account);
        let reading = stable_reading(phone);
        assert_eq!(stable_reading(agent), reading);
        assert_eq!(reading["harnesses"], json!([harness]));
        assert_eq!(reading["last_good_retained"], false);
        let line = text
            .lines()
            .find(|line| line.starts_with(&format!("Go · {account}:")))
            .unwrap();
        assert!(line.contains(&format!(
            "observed at {}",
            reading["observed_at"].as_str().unwrap()
        )));
        for ((key, label, index), left) in [
            ("five_hour", "five-hour", 0),
            ("weekly", "weekly", 1),
            ("monthly", "monthly", 3),
        ]
        .into_iter()
        .zip(balances)
        {
            let window = &agent["windows"][index];
            assert_eq!(reading[key]["remaining_percent"], left);
            assert_eq!(window["used_percent"], f64::from(100 - left));
            assert_eq!(window["observed_at"], phone[key]["observed_at"]);
            assert_eq!(window["resets_at"], phone[key]["resets_at"]);
            let reset = reading[key]["resets_at"].as_str().unwrap();
            assert!(
                line.contains(&format!(
                    "{label} window {left}% remaining, reset at {reset}"
                )),
                "{line}"
            );
        }
    }
}
