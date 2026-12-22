use super::*;
use sqlx::postgres::PgPoolOptions;
use tracing_subscriber::prelude::*;

#[path = "publication_decision.rs"]
mod publication_decision;

const SEED: u32 = 210;
const NEW: u32 = 535;
const OTHER: u32 = 740;
const PLAN_LOCK: i64 = 241_243;
const PLAN_READ: &str = "select plan from provider_plans where%";
const STATUS_READ: &str =
    "select provider,level,description,%from provider_status order by provider%";

async fn ordered_load_pool(pool: &PgPool) -> PgPool {
    // Только пул этого клона видит представление. Проекция задерживает чтение
    // тарифа B после чтения A и не меняет ни строки, ни результат запроса.
    sqlx::raw_sql(
        "create schema load_fixture;
         create function load_fixture.plan_after_barrier(p text, a text, label text)
           returns text language plpgsql volatile as $$
         begin
           if p = 'codex' and a = 'second' then
             perform pg_advisory_xact_lock(241243);
           end if;
           return label;
         end
         $$;
         create view load_fixture.provider_plans as
           select provider, account, load_fixture.plan_after_barrier(provider, account, plan) as plan
           from public.provider_plans;
         insert into public.provider_plans(provider, account, plan, observed_at)
           values('codex','second','Synthetic Plan',clock_timestamp())",
    )
    .execute(pool)
    .await
    .unwrap();
    PgPoolOptions::new()
        .max_connections(10)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set search_path = load_fixture, public")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

async fn ordered_load(pool: PgPool, repeat: bool, publish_while_pending: bool) {
    assert!(A < B);
    let load_pool = ordered_load_pool(&pool).await;
    let hub = start(&load_pool).await;
    let mut writer = connect(&pool, &hub, "snapshot-writer").await;
    let mut reader = connect(&pool, &hub, "snapshot-reader").await;
    commit_catalog(&pool, &mut writer, "writer-ready", &[A, B]).await;
    snapshot(&mut writer, A, None).await;
    snapshot(&mut writer, B, None).await;
    let now = db_now(&pool).await;
    pulse(&mut writer, now).await;
    let old = now - TimeDelta::minutes(2);
    record(&hub, &writer, A, SEED, old).await;
    record(&hub, &writer, B, OTHER, old).await;
    snapshot(&mut writer, A, Some(SEED)).await;
    snapshot(&mut writer, B, Some(OTHER)).await;
    writer.fence(&hub, "writer baseline drained").await;

    if repeat {
        commit_catalog(&pool, &mut reader, "reader-ready", &[A, B]).await;
        snapshot(&mut reader, A, Some(SEED)).await;
        snapshot(&mut reader, B, Some(OTHER)).await;
        reader.fence(&hub, "reader baseline drained").await;
    }

    let new = old + TimeDelta::seconds(4);
    if !publish_while_pending {
        record(&hub, &writer, A, NEW, new).await;
        snapshot(&mut writer, A, Some(NEW)).await;
        if repeat {
            snapshot(&mut reader, A, Some(NEW)).await;
            reader.fence(&hub, "healthy publication before load").await;
        }
    }

    let mut lock = pool.begin().await.unwrap();
    let holder = backend(&mut lock).await;
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(PLAN_LOCK)
        .execute(&mut *lock)
        .await
        .unwrap();
    commit_catalog(&pool, &mut reader, "reader-ordered-load", &[A, B]).await;
    let waiter = blocked(&pool, holder, PLAN_READ).await;
    let before = history(&pool, A).await;
    let expected_before = if publish_while_pending {
        vec![SEED as i32]
    } else {
        vec![SEED as i32, NEW as i32]
    };
    assert_eq!(before, expected_before);

    if publish_while_pending {
        record(&hub, &writer, A, NEW, new).await;
        snapshot(&mut writer, A, Some(NEW)).await;
    }
    assert_eq!(history(&pool, A).await, [SEED as i32, NEW as i32]);
    assert_eq!(blocked(&pool, holder, PLAN_READ).await, waiter);
    receipts(&mut reader, now).await;
    assert!(
        reader
            .frames
            .iter()
            .all(|f| !is_snapshot(f, A) && !is_snapshot(f, B)),
        "reader had not finished the ordered load"
    );
    reader.frames.clear();
    lock.rollback().await.unwrap();

    // После снятия барьера посылаются только контрольные квитанции.
    // Дедлайн ограничивает наблюдение самостоятельной доставки.
    snapshot(&mut reader, B, Some(OTHER)).await;
    let latest = tokio::time::timeout(Duration::from_secs(3), snapshot(&mut reader, A, Some(NEW)))
        .await
        .is_ok();
    receipts(&mut reader, now).await;
    let frames = reader.fence(&hub, "reader still making progress").await;
    let values: Vec<_> = frames
        .iter()
        .filter(|f| is_snapshot(f, A))
        .map(|f| weekly_value(f, A))
        .collect();
    eprintln!(
        "repeat={repeat} publish_while_pending={publish_while_pending} history_before={before:?}          wire_A={values:?} latest_before_deadline={latest}"
    );
    assert_eq!(history(&pool, B).await, [OTHER as i32]);
    drop((reader, writer));
    finish(hub).await;
    assert!(
        latest && values.iter().all(|value| *value == Some(NEW)),
        "reader did not converge without stale data or a new quota stimulus: {values:?}"
    );
}

#[tokio::test]
async fn initial_ordered_load_after_completed_publication_delivers_latest() {
    let pool = testkit::db().await;
    ordered_load(pool, false, false).await;
}

#[tokio::test]
async fn repeat_ordered_load_after_completed_publication_delivers_latest() {
    let pool = testkit::db().await;
    ordered_load(pool, true, false).await;
}

#[tokio::test]
async fn initial_ordered_load_keeps_overlapping_publication() {
    let pool = testkit::db().await;
    ordered_load(pool, false, true).await;
}

#[tokio::test]
async fn repeat_ordered_load_keeps_overlapping_publication() {
    let pool = testkit::db().await;
    ordered_load(pool, true, true).await;
}

struct FailedLoads(tokio::sync::mpsc::UnboundedSender<String>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for FailedLoads {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        #[derive(Default)]
        struct Fields {
            failed: bool,
            machine: String,
        }

        impl tracing::field::Visit for Fields {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "kind" && value == "machine_report_snapshot_failed" {
                    self.failed = true;
                }
            }

            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "machine_id" {
                    self.machine = format!("{value:?}");
                }
            }
        }

        let mut fields = Fields::default();
        event.record(&mut fields);
        if fields.failed {
            let _ = self.0.send(fields.machine);
        }
    }
}

async fn load_and_intake(pool: PgPool, fail: bool) {
    let (errors, mut failure) = tokio::sync::mpsc::unbounded_channel();
    let trace =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(FailedLoads(errors)));
    let hub = start(&pool).await;
    let mut writer = connect(&pool, &hub, "recovery-writer").await;
    let mut reader = connect(&pool, &hub, "recovery-reader").await;
    commit_catalog(&pool, &mut writer, "writer-ready", &[A, B]).await;
    snapshot(&mut writer, A, None).await;
    snapshot(&mut writer, B, None).await;
    let now = db_now(&pool).await;
    pulse(&mut writer, now).await;
    pulse(&mut reader, now).await;
    let old = now - TimeDelta::minutes(2);
    record(&hub, &writer, A, SEED, old).await;
    record(&hub, &writer, B, OTHER, old).await;
    snapshot(&mut writer, A, Some(SEED)).await;
    snapshot(&mut writer, B, Some(OTHER)).await;
    writer.fence(&hub, "healthy publications drained").await;

    // spawn_test_hub_with использует исходный клон пула, не db::connect.
    let lock_timeout: String = sqlx::query_scalar("show lock_timeout")
        .fetch_one(&pool)
        .await
        .unwrap();
    eprintln!("fixture pool lock_timeout={lock_timeout}");
    let mut lock = pool.begin().await.unwrap();
    let holder = backend(&mut lock).await;
    sqlx::query("lock table provider_status in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    commit_catalog(&pool, &mut reader, "reader-initial-load", &[A]).await;
    let waiter = blocked(&pool, holder, STATUS_READ).await;

    let report_at = old + TimeDelta::seconds(4);
    let reached = hub.limits_report_reached(reader.connection, Some(millis(report_at)));
    let mut completion = submit(
        &hub,
        &reader,
        vec![
            observation(A, NEW, report_at),
            observation(B, 975, report_at),
        ],
    )
    .await;
    within("pending report reached the intake lane", reached)
        .await
        .unwrap();
    receipts(&mut reader, now).await;
    if fail {
        cancel_waiter(&pool, holder, waiter, STATUS_READ).await;
        let failed_machine = within("actual snapshot load failure", failure.recv())
            .await
            .expect("fixture failure observer remained active");
        assert_eq!(failed_machine, reader.machine.to_string());
        eprintln!("observed machine_report_snapshot_failed for pending reader");
        receipts(&mut reader, now).await;
    } else {
        assert_eq!(blocked(&pool, holder, STATUS_READ).await, waiter);
    }

    assert!(
        matches!(
            completion.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ),
        "fixture report completed while the load was still blocked"
    );
    assert_eq!(history(&pool, A).await, [SEED as i32]);
    assert_eq!(history(&pool, B).await, [OTHER as i32]);
    assert!(
        reader
            .frames
            .iter()
            .all(|f| !is_snapshot(f, A) && !is_snapshot(f, B))
    );
    lock.rollback().await.unwrap();

    // Подтверждаем, что причина ошибки исчезла, не вызывая повторную
    // загрузку каталога и не меняя соединение.
    let _: i64 = sqlx::query_scalar("select count(*) from provider_status")
        .fetch_one(&pool)
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(15), completion).await;
    receipts(&mut reader, now).await;
    let frames = reader
        .fence(&hub, "same connection after database recovery")
        .await;
    let values: Vec<_> = frames
        .iter()
        .filter(|f| is_snapshot(f, A))
        .map(|f| weekly_value(f, A))
        .collect();
    let persisted = history(&pool, A).await;
    assert_eq!(
        history(&pool, B).await,
        [OTHER as i32],
        "report gained authority over B"
    );
    assert!(frames.iter().all(|f| !is_snapshot(f, B)));
    assert_eq!(version(&pool, &reader).await, "reader-initial-load");
    eprintln!("fail={fail} completion={result:?} history_A={persisted:?} wire_A={values:?}");

    drop((reader, writer));
    finish(hub).await;
    drop(trace);
    assert!(
        matches!(result, Ok(Ok(Ok(())))),
        "unexpected intake outcome: {result:?}"
    );
    assert_eq!(
        persisted,
        [SEED as i32, NEW as i32],
        "valid frozen observation was lost before autonomous recovery"
    );
    assert!(
        values.contains(&Some(NEW)),
        "latest value missing from recovered reader"
    );
}

#[tokio::test]
async fn pending_report_survives_healthy_load_barrier() {
    let pool = testkit::db().await;
    load_and_intake(pool, false).await;
}

#[tokio::test]
async fn pending_report_survives_one_failed_load_without_new_catalog() {
    let pool = testkit::db().await;
    load_and_intake(pool, true).await;
}
