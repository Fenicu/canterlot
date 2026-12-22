use super::*;
use canterlot_hub::{fault_injection::Point, grpc::Ingest as _, ingest::Ingest};
use testkit::{Method, TestClient};

async fn refresh(client: &TestClient, expected: u16) {
    let reply = within(
        "owner refresh HTTP",
        client.send(Method::POST, "/api/v1/limits/refresh", None, None),
    )
    .await;
    eprintln!("HTTP refresh status={}", reply.status);
    assert_eq!(reply.status.as_u16(), expected);
    if expected == 202 {
        let body = reply.json::<serde_json::Value>();
        assert_eq!(
            body["requested_accounts"],
            serde_json::json!([{"provider": A.0, "account": A.1}])
        );
        assert_eq!(body["retry_after_secs"], 15);
    }
}

async fn claim(pool: &PgPool) -> Option<DateTime<Utc>> {
    sqlx::query_scalar("select last_requested_at from limit_polls where provider=$1 and account=$2")
        .bind(A.0)
        .bind(A.1)
        .fetch_optional(pool)
        .await
        .unwrap()
}

fn is_manual_poll(frame: &Down) -> bool {
    matches!(frame, Down::PollLimits(p) if p.owner_refresh && (p.provider.as_str(), p.account.as_str()) == A)
}

#[derive(Clone, Copy, Debug)]
enum Scenario {
    Direct,
    Deferred,
    NewCatalog,
}

async fn exercise(pool: PgPool, scenario: Scenario, repeat: bool) {
    let hub = start(&pool).await;
    let client = TestClient::over_socket(hub.http_addr()).await.as_owner();
    let mut peer = connect(&pool, &hub, "poll-peer").await;
    commit_catalog(&pool, &mut peer, "poll-ready", &[A]).await;
    snapshot(&mut peer, A, None).await;
    peer.fence(&hub, "fixture drained before refresh").await;

    let pause = hub.faults.pause_next(Point::BeforeCommandSend);
    refresh(&client, 202).await;
    let send = within("accepted command entered BeforeCommandSend", pause)
        .await
        .unwrap();
    let accepted = claim(&pool).await.expect("202 committed a claim");

    let send = if matches!(scenario, Scenario::Direct) {
        send
    } else {
        const MACHINE_READ: &str =
            "%select id from machines where id=$1 and owner_id=$2 for no key update%";
        let mut lock = pool.begin().await.unwrap();
        let holder = backend(&mut lock).await;
        sqlx::query("select id from machines where id=$1 for update")
            .bind(peer.machine)
            .fetch_one(&mut *lock)
            .await
            .unwrap();
        let report = tokio::spawn({
            let ingest = Ingest::new(pool.clone()).with_registry(hub.registry.clone());
            let machine = peer.machine;
            let connection = peer.connection;
            async move {
                ingest
                    .machine_report(machine, connection, catalog("poll-new", &[A]))
                    .await
            }
        });
        let waiter = blocked(&pool, holder, MACHINE_READ).await;
        // Нет других пакетов в очереди. Повторный вход означает, что исходный
        // опрос прошёл первый барьер и теперь извлечён из отложенной очереди.
        let deferred = hub.faults.pause_next(Point::BeforeCommandSend);
        send.send(()).unwrap();
        let send = within("deferred command entered BeforeCommandSend", deferred)
            .await
            .unwrap();
        if matches!(scenario, Scenario::NewCatalog) {
            lock.rollback().await.unwrap();
            within("new catalog commit on same stream", report)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(version(&pool, &peer).await, "poll-new");
        } else {
            if repeat {
                refresh(&client, 429).await;
                assert_eq!(claim(&pool).await, Some(accepted));
            }
            // Откат попытки обновить каталог оставляет прежнее поколение.
            cancel_waiter(&pool, holder, waiter, MACHINE_READ).await;
            let error = within("cancelled catalog apply", report)
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(error.message(), "machine_report_database");
            lock.rollback().await.unwrap();
            assert_eq!(version(&pool, &peer).await, "poll-ready");
        }
        send
    };

    if matches!(scenario, Scenario::Direct) && repeat {
        refresh(&client, 429).await;
        assert_eq!(claim(&pool).await, Some(accepted));
        assert_eq!(version(&pool, &peer).await, "poll-ready");
    }
    send.send(()).unwrap();
    let frames = peer.fence(&hub, "accepted poll settled").await;
    let delivered = frames.iter().filter(|f| is_manual_poll(f)).count();
    let retained = claim(&pool).await;
    eprintln!(
        "scenario={scenario:?} repeat={repeat} wire_polls={delivered} accepted_claim={accepted} retained_claim={retained:?}"
    );
    receipts(&mut peer, db_now(&pool).await).await;

    if matches!(scenario, Scenario::NewCatalog) {
        assert_eq!(delivered, 0, "old generation crossed a real catalog commit");
        assert_eq!(retained, None, "old generation left its claim behind");
        refresh(&client, 202).await;
        let fresh = peer.fence(&hub, "new generation poll settled").await;
        assert_eq!(fresh.iter().filter(|f| is_manual_poll(f)).count(), 1);
    } else {
        // Проверяем дросселирование уже после сверки доставки и строки.
        let reply = within(
            "check retained throttle",
            client.send(Method::POST, "/api/v1/limits/refresh", None, None),
        )
        .await;
        let status = reply.status.as_u16();
        let after = peer.fence(&hub, "post-settlement refresh drained").await;
        let extra = after.iter().filter(|f| is_manual_poll(f)).count();
        eprintln!("after settlement status={status} extra_wire_polls={extra}");
        assert_eq!(
            (delivered, retained, status, extra),
            (1, Some(accepted), 429, 0),
            "a rejected competing claim must preserve the queued winner and throttle"
        );
    }

    drop(peer);
    finish(hub).await;
}

#[tokio::test]
async fn manual_poll_without_repeat_delivers_once() {
    let pool = testkit::db().await;
    exercise(pool, Scenario::Direct, false).await;
}

#[tokio::test]
async fn throttled_repeat_preserves_direct_poll() {
    let pool = testkit::db().await;
    exercise(pool, Scenario::Direct, true).await;
}

#[tokio::test]
async fn deferred_manual_poll_without_repeat_delivers_once() {
    let pool = testkit::db().await;
    exercise(pool, Scenario::Deferred, false).await;
}

#[tokio::test]
async fn throttled_repeat_preserves_deferred_poll() {
    let pool = testkit::db().await;
    exercise(pool, Scenario::Deferred, true).await;
}

#[tokio::test]
async fn deferred_poll_from_old_generation_is_discarded() {
    let pool = testkit::db().await;
    exercise(pool, Scenario::NewCatalog, false).await;
}
