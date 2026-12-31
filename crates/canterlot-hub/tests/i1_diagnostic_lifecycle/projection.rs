use std::time::Duration;

use canterlot_hub::{
    config::GuardsConfig,
    db, events, http, machine_info,
    session_tools::guard,
    testkit::{self, Method, Seed, TestClient},
};
use canterlot_proto::worker::v1::MachineMetrics;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgListener};
use uuid::Uuid;

use super::{disconnect, hub_process::HubProfile, installation, wire};

#[tokio::test]
async fn idle_scope_expires_on_hub_start_without_new_traffic_in_that_scope() {
    let pool = canterlot_hub::testkit::db().await;
    let sentinel = testkit::seed(&pool).await;
    let idle = testkit::seed(&pool).await;
    installation(&pool, &sentinel).await;
    super::history::fill(&pool, &idle, 1, 192).await;
    let expired: Uuid = sqlx::query_scalar("select id from diagnostic_facts")
        .fetch_one(&pool)
        .await
        .unwrap();
    super::history::fill(&pool, &idle, 1, 1).await;
    let recent: Uuid = sqlx::query_scalar("select id from diagnostic_facts where id<>$1")
        .bind(expired)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("update machines set availability='available' where id=$1")
        .bind(sentinel.machine_id)
        .execute(&pool)
        .await
        .unwrap();
    let mut notices = listen(&pool).await;
    let hub = testkit::spawn_test_hub(pool.clone(), Default::default()).await;
    projected(&mut notices, &pool, sentinel.machine_id, "unavailable").await;
    let present: Vec<Uuid> =
        sqlx::query_scalar("select id from diagnostic_facts where machine_id=$1")
            .bind(idle.machine_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
    assert!(
        present.contains(&recent),
        "the recent idle-scope control must survive"
    );
    assert!(
        !present.contains(&expired),
        "startup retention must sweep expired history in idle scopes"
    );
}

async fn view(client: &TestClient, machine: Uuid) -> Value {
    let resp = client
        .send(
            Method::GET,
            &format!("/api/v1/machines/{machine}"),
            None,
            None,
        )
        .await;
    assert_eq!(resp.status.as_u16(), 200);
    resp.json()
}

fn stale(view: &Value) -> bool {
    view["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "metrics_stale")
}

async fn sample(pool: &PgPool, seed: &Seed, cpu: u32) {
    let tick: i64 = sqlx::query_scalar(
        "select greatest(
           floor(extract(epoch from clock_timestamp()) * 1000)::bigint,
           (select machine_time_ms+1 from machine_metrics where machine_id=$1)
         )",
    )
    .bind(seed.machine_id)
    .fetch_one(pool)
    .await
    .unwrap();
    let result = machine_info::apply_metrics(
        pool,
        seed.owner_id,
        seed.machine_id,
        &MachineMetrics {
            machine_time_ms: u64::try_from(tick).unwrap(),
            cpu_cores: 2,
            cpu_permille: cpu,
            mem_total_bytes: 4096,
            mem_available_bytes: 2048,
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(result, machine_info::MetricsOutcome::Stored);
}

async fn listen(pool: &PgPool) -> PgListener {
    let mut listener = PgListener::connect_with(&db::listener_pool(pool))
        .await
        .unwrap();
    listener.listen(events::CHANNEL).await.unwrap();
    listener
}

async fn disconnected(pool: &PgPool, machine: Uuid) -> Option<DateTime<Utc>> {
    sqlx::query_scalar("select disconnected_at from machines where id=$1")
        .bind(machine)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn projected(listener: &mut PgListener, pool: &PgPool, machine: Uuid, expected: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let state: String = sqlx::query_scalar("select availability from machines where id=$1")
                .bind(machine)
                .fetch_one(pool)
                .await
                .unwrap();
            if state == expected {
                return;
            }
            listener.recv().await.unwrap();
        }
    })
    .await
    .expect("availability projection did not commit");
}

#[tokio::test]
async fn startup_uncertainty_invalidates_old_sample_without_a_live_disconnect() {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    sqlx::query("update machine_credentials set token_sha256=$2 where machine_id=$1")
        .bind(seed.machine_id)
        .bind(wire::wire_credential(seed.machine_id))
        .execute(&pool)
        .await
        .unwrap();
    installation(&pool, &seed).await;
    let profile = HubProfile::new(&pool).await;
    let mut notices = listen(&pool).await;
    let client = profile.client().await;
    let first = profile.start().await;
    let journal = Uuid::now_v7();
    let peer = profile.connect_pilot(&seed, journal).await;
    projected(&mut notices, &pool, seed.machine_id, "degraded").await;
    sample(&pool, &seed, 123).await;
    let before = view(&client, seed.machine_id).await;
    assert_eq!(before["metrics"]["cpu_permille"], 123);
    assert!(
        !stale(&before),
        "fixture sample must be fresh before restart"
    );
    let previous_disconnect = disconnected(&pool, seed.machine_id).await;
    assert_eq!(
        wire::count(
            &pool,
            "select count(*) from diagnostic_episodes where closed_at is null"
        )
        .await,
        1
    );

    // Убиваем собственный процесс при открытом Control: старый хаб не
    // наблюдает живого обрыва. Второй процесс читает те же устойчивые факты.
    first.stop().await;
    drop(peer);
    let restarted = profile.start().await;
    projected(&mut notices, &pool, seed.machine_id, "unavailable").await;
    let offline = view(&client, seed.machine_id).await;
    let inferred_close: bool = sqlx::query_scalar(
        "select exists(select 1 from diagnostic_facts where machine_id=$1 and code='connection_closed')",
    )
    .bind(seed.machine_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(offline["availability"], "unavailable");
    assert_eq!(
        disconnected(&pool, seed.machine_id).await,
        previous_disconnect,
        "startup must not open the live-disconnect auto-resume window"
    );

    let new_peer = profile.connect_pilot(&seed, journal).await;
    projected(&mut notices, &pool, seed.machine_id, "degraded").await;
    let before_probe = view(&client, seed.machine_id).await;
    assert_eq!(wire::count(&pool,"select count(*) from diagnostic_episodes where coverage_lost_at is not null and closed_at is null and close_reason is null").await,1);
    assert_eq!(wire::count(&pool,"select count(*) from diagnostic_episodes where coverage_lost_at is null and closed_at is null").await,1);
    let guard_stale = {
        let mut connection = pool.acquire().await.unwrap();
        guard::check_in_tx(
            &mut connection,
            seed.owner_id,
            seed.machine_id,
            None,
            &GuardsConfig::default(),
            sqlx::query_scalar("select clock_timestamp()")
                .fetch_one(&pool)
                .await
                .unwrap(),
        )
        .await
        .unwrap()
        .stale
    };
    assert_eq!(
        before_probe["metrics"]["observed_at"],
        before["metrics"]["observed_at"]
    );

    sample(&pool, &seed, 456).await;
    let recovered = view(&client, seed.machine_id).await;
    assert_eq!(recovered["metrics"]["cpu_permille"], 456);
    assert!(!stale(&recovered));

    drop(new_peer);
    projected(&mut notices, &pool, seed.machine_id, "unavailable").await;
    assert!(
        disconnected(&pool, seed.machine_id).await > previous_disconnect,
        "a live disconnect must still be recorded"
    );
    assert!(stale(&view(&client, seed.machine_id).await));
    restarted.stop().await;

    assert_eq!(
        (
            stale(&offline),
            stale(&before_probe),
            guard_stale,
            inferred_close
        ),
        (true, true, true, false),
        "a young pre-startup sample is historical even after a new connection"
    );
}

#[tokio::test]
async fn projection_uses_actual_negotiated_capabilities_including_empty() {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    sqlx::query("update machine_credentials set token_sha256=$2 where machine_id=$1")
        .bind(seed.machine_id)
        .bind(wire::wire_credential(seed.machine_id))
        .execute(&pool)
        .await
        .unwrap();
    installation(&pool, &seed).await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let journal = Uuid::now_v7();
    let with_option =
        wire::connect_with(&hub, &seed, journal, &["claude_histories_v1"], 1000).await;
    machine_info::project_availability(&pool, &hub.registry, Uuid::now_v7())
        .await
        .unwrap();
    let nonempty = view(&client, seed.machine_id).await;
    disconnect(with_option).await;
    let empty = wire::connect_with(&hub, &seed, journal, &[], 2000).await;
    machine_info::project_availability(&pool, &hub.registry, Uuid::now_v7())
        .await
        .unwrap();
    let no_options = view(&client, seed.machine_id).await;
    disconnect(empty).await;
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
    assert_eq!(
        (&nonempty["capabilities"], &no_options["capabilities"]),
        (
            &serde_json::json!(["claude_histories_v1"]),
            &serde_json::json!([])
        ),
    );
}

#[tokio::test]
async fn availability_payload_tracks_only_the_sample_affected_by_a_disconnect() {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::{session::Registry, snapshot};
    use serde_json::json;

    async fn project(pool: &PgPool, registry: &Registry) -> Vec<Value> {
        let correlation = Uuid::now_v7();
        machine_info::project_availability(pool, registry, correlation)
            .await
            .unwrap();
        sqlx::query_scalar("select payload from events where kind='machine_availability_changed' and correlation_id=$1 order by scope_seq")
            .bind(correlation).fetch_all(pool).await.unwrap()
    }
    async fn snapshot_stale(pool: &PgPool, owner: Uuid) -> bool {
        let snapshot = snapshot::machines(pool, owner).await.unwrap();
        stale(&serde_json::to_value(&snapshot.data.items[0]).unwrap())
    }

    let seed = testkit::seed(&pool).await;
    let id = seed.machine_id;
    let registry = Registry::new(Default::default());
    let control = registry.connect_for_tests(id, &[]);
    assert_eq!(
        project(&pool, &registry).await,
        [json!({"machine_id":id,"availability":"degraded"})]
    );
    drop(control);
    assert_eq!(
        project(&pool, &registry).await,
        [json!({"machine_id":id,"availability":"unavailable"})]
    );

    let connect = || registry.connect_for_tests_with_credential(id, &[], seed.credential_digest());
    let first = connect();
    assert_eq!(
        project(&pool, &registry).await,
        [json!({"machine_id":id,"availability":"available"})]
    );
    sample(&pool, &seed, 123).await;
    assert!(!snapshot_stale(&pool, seed.owner_id).await);

    // Между проходами машина успела вернуться, но замер остался от старого сеанса.
    drop(first);
    let second = connect();
    assert_eq!(
        project(&pool, &registry).await,
        [json!({"machine_id":id,"availability":"available","metrics_invalidated":true})]
    );
    assert!(snapshot_stale(&pool, seed.owner_id).await);
    assert!(project(&pool, &registry).await.is_empty());

    // Если новый замер опередил проекцию, обрыв не должен его затереть.
    drop(second);
    let third = connect();
    sample(&pool, &seed, 456).await;
    assert!(project(&pool, &registry).await.is_empty());
    assert!(!snapshot_stale(&pool, seed.owner_id).await);

    // У нового сеанса истёк heartbeat до обработки предыдущего обрыва.
    // Без явного false клиент пометит свежий замер устаревшим.
    drop(third);
    let fourth = connect();
    sample(&pool, &seed, 789).await;
    registry.expire_control_for_tests(id);
    assert_eq!(
        project(&pool, &registry).await,
        [json!({"machine_id":id,"availability":"unavailable","metrics_invalidated":false})]
    );
    assert!(!snapshot_stale(&pool, seed.owner_id).await);

    // Обрыв самого нового сеанса всё-таки отменяет этот замер.
    drop(fourth);
    assert_eq!(
        project(&pool, &registry).await,
        [json!({"machine_id":id,"availability":"unavailable","metrics_invalidated":true})]
    );
    assert!(snapshot_stale(&pool, seed.owner_id).await);
}

#[tokio::test]
async fn reconnect_recalibrates_clock_without_refreshing_delayed_sample() {
    use canterlot_proto::worker::v1::{ControlUp, control_down, control_up};
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let journal = Uuid::now_v7();
    for (clock, time, stale_expected, known) in [
        (9_000_000, 8_800_000, true, true),
        (9_000_000, 9_120_000, true, false),
        (1000, 1000, false, true),
    ] {
        let mut peer = wire::connect_with(&hub, &seed, journal, &["pilot_v1"], clock).await;
        peer.tx
            .send(ControlUp {
                msg: Some(control_up::Msg::MachineMetrics(wire::metrics(time))),
            })
            .await
            .unwrap();
        peer.tx
            .send(ControlUp {
                msg: Some(control_up::Msg::CjRecords(
                    canterlot_proto::worker::v1::JournalRecords {
                        journal_id: journal.to_string(),
                        records: Vec::new(),
                    },
                )),
            })
            .await
            .unwrap();
        tokio::time::timeout(wire::WAIT, async {
            while !matches!(
                peer.stream.message().await.unwrap().unwrap().msg,
                Some(control_down::Msg::CjAck(_))
            ) {}
        })
        .await
        .unwrap();
        let card = view(&client, seed.machine_id).await;
        assert_eq!(card["metrics"]["machine_time_ms"], time);
        assert_eq!(card["metrics"]["observed_at"].is_string(), known);
        assert_eq!(stale(&card), stale_expected);
        disconnect(peer).await;
    }
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn stale_and_unknown_times_match_the_live_payload() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        Default::default(),
        testkit::test_http_config(),
    )
    .await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let old: i64 =
        sqlx::query_scalar("select (extract(epoch from clock_timestamp())*1000)::bigint-3600000")
            .fetch_one(&pool)
            .await
            .unwrap();
    let future = old + 3_600_000 + 120_000;
    for time in [0, 1, future, old, 0] {
        let outcome = machine_info::apply_metrics(
            &pool,
            seed.owner_id,
            seed.machine_id,
            &wire::metrics(time as u64),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, machine_info::MetricsOutcome::Stored);
        let snapshot = view(&client, seed.machine_id).await;
        assert!(stale(&snapshot));
        let stored = canterlot_hub::snapshot::machines(&pool, seed.owner_id)
            .await
            .unwrap();
        assert_eq!(
            stored.data.items[0].metrics.as_ref().unwrap(),
            &snapshot["metrics"]
        );
        let event:Value=sqlx::query_scalar("select payload from events where kind='machine_metrics' order by scope_seq desc limit 1").fetch_one(&pool).await.unwrap();
        assert!(event.get("observed_at").is_some());
        assert_eq!(event["observed_at"], snapshot["metrics"]["observed_at"]);
        assert_eq!(event["observed_at"].is_null(), time != old);
        assert!(event["received_at"].is_string());
        assert_eq!(event["received_at"], snapshot["metrics"]["received_at"]);
    }
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}
