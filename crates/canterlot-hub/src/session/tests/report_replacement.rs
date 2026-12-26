use super::*;
use crate::{grpc::Ingest as _, ingest::Ingest, machine_info, testkit};
use canterlot_proto::worker::v1::{Hello, MachineReport};
use sqlx::{PgPool, postgres::PgPoolOptions};

struct Fixture {
    pool: PgPool,
    registry: Registry,
    ingest: Ingest,
    owner: Uuid,
    machine: Uuid,
    hello: Uuid,
    restore: Uuid,
    capabilities: Vec<String>,
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        let seed = testkit::seed(&pool).await;
        let restore = Uuid::from_u128(4);
        sqlx::query(
            "insert into installation(installation_id,restore_generation,owner_id) values($1,$2,$3)",
        )
        .bind(Uuid::from_u128(5))
        .bind(restore)
        .bind(seed.owner_id)
        .execute(&pool)
        .await
        .unwrap();
        let registry = Registry::new(HubTimers::default());
        let ingest = Ingest::new(pool.clone()).with_registry(registry.clone());
        let mut capabilities = native_caps();
        capabilities.extend([
            CAPABILITY_PILOT_V1.to_owned(),
            CAPABILITY_GO_NATIVE_EXECUTION_V1.to_owned(),
            go_native_execution::CAPABILITY_DATA_INCARNATION_V1.to_owned(),
        ]);
        Self {
            pool,
            registry,
            ingest,
            owner: seed.owner_id,
            machine: seed.machine_id,
            hello: Uuid::from_u128(3),
            restore,
            capabilities,
        }
    }

    async fn connect(&self) -> (ControlLease, mpsc::Receiver<ControlDown>) {
        let (lease, commands) = self
            .registry
            .register_serialized(self.machine, self.hello, b"fixture".to_vec())
            .await
            .unwrap();
        assert!(
            self.registry
                .accept_control(&lease, &self.capabilities)
                .is_some()
        );
        assert!(self.registry.reconcile_control(&lease));
        (lease, commands)
    }

    async fn replace(
        &self,
        old: &ControlLease,
    ) -> (ControlLease, DataLease, mpsc::Receiver<ControlDown>) {
        self.registry
            .revoke_serialized(self.machine, self.hello)
            .await;
        let (current, commands) = self.connect().await;
        assert!(old.cancel.is_cancelled());
        assert_ne!(old.key, current.key);
        assert_eq!(old.connection_id, current.connection_id);
        let data = self.attach_data(&current);
        (current, data, commands)
    }

    fn attach_data(&self, lease: &ControlLease) -> DataLease {
        let data_incarnation = self.registry.entries.lock().unwrap()[&self.machine]
            .control_acceptance
            .unwrap()
            .data_incarnation
            .unwrap();
        let data_hello = Hello {
            optional_capabilities: self.capabilities.clone(),
            data_incarnation: Some(data_incarnation.to_string()),
            ..Default::default()
        };
        let control = self
            .registry
            .data_control(self.machine, self.hello, b"fixture", &data_hello)
            .unwrap();
        assert_eq!(control.key, lease.key);
        self.registry
            .attach_data_to_control(self.machine, control.key, 0)
            .unwrap()
    }

    async fn single_connection_pool(&self) -> PgPool {
        PgPoolOptions::new()
            .max_connections(1)
            .connect_with(self.pool.connect_options().as_ref().clone())
            .await
            .unwrap()
    }

    async fn apply(&self, lease: &ControlLease, pool: &PgPool, report: &MachineReport) {
        machine_info::apply_report_with_origin(
            pool,
            self.owner,
            self.machine,
            report,
            &self.capabilities,
            Uuid::now_v7(),
            machine_info::ReportOrigin::Control {
                link: lease.report_link(),
                registry: &self.registry,
            },
        )
        .await
        .unwrap();
    }

    async fn ingest(&self, lease: &ControlLease, report: MachineReport) {
        self.ingest
            .machine_report_commit(self.machine, lease.report_link(), report)
            .await
            .unwrap();
        self.sync(lease).await;
    }

    async fn sync(&self, lease: &ControlLease) {
        self.ingest
            .machine_report_snapshot(self.machine, lease.report_link())
            .await
            .unwrap();
    }

    fn tokens(&self) -> Vec<u64> {
        self.registry.entries.lock().unwrap()[&self.machine]
            .report_apply_active
            .iter()
            .copied()
            .collect()
    }

    fn publication(&self, lease: &ControlLease) -> (bool, u64, Option<String>) {
        let current = self.registry.legacy_control_channel(self.machine).unwrap();
        assert_eq!(current.incarnation, lease.key);
        assert_eq!(current.availability, Availability::Available);
        assert!(!current.report_sync_pending);

        let snapshot = self.registry.native_catalog_snapshot(
            self.owner,
            self.machine,
            self.hello,
            self.restore,
        );
        let model = snapshot.map(|snapshot| {
            assert_eq!(snapshot.incarnation, lease.key);
            assert_eq!(snapshot.report_generation, current.report_generation);
            snapshot.catalog.entries[0].models[0].model.clone()
        });
        (
            current.report_apply_pending,
            current.report_generation,
            model,
        )
    }

    async fn observed(&self, lease: &ControlLease) -> (Option<String>, u64, Option<String>) {
        let version = sqlx::query_scalar("select worker_version from machines where id=$1")
            .bind(self.machine)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        let (pending, generation, model) = self.publication(lease);
        assert!(!pending);
        (version, generation, model)
    }
}

fn report(version: &str, model: Option<&str>) -> MachineReport {
    MachineReport {
        worker_version: version.into(),
        go_native_catalog: model.map(native_catalog),
        ..Default::default()
    }
}

#[tokio::test]
async fn ordinary_and_fresh_reports_publish() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (old, _commands) = f.connect().await;
    let _old_data = f.attach_data(&old);
    f.ingest(&old, report("ordinary-a", None)).await;
    assert_eq!(f.observed(&old).await, (Some("ordinary-a".into()), 1, None));

    let (current, _data, _current_commands) = f.replace(&old).await;
    f.ingest(&current, report("fresh-b", Some("opencode-go/fresh")))
        .await;
    assert_eq!(
        f.observed(&current).await,
        (Some("fresh-b".into()), 1, Some("opencode-go/fresh".into()))
    );
    f.ingest(&current, report("ordinary-b", None)).await;
    assert_eq!(
        f.observed(&current).await,
        (Some("ordinary-b".into()), 2, None)
    );
}

#[tokio::test]
async fn stale_ingest_before_begin_preserves_replacement_report() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (old, _commands) = f.connect().await;
    // Поиск владельца в ingest ещё ждёт соединения, токена отчёта у A нет.
    let old_pool = f.single_connection_pool().await;
    let held = old_pool.acquire().await.unwrap();
    let old_ingest = Ingest::new(old_pool.clone()).with_registry(f.registry.clone());
    let mut delayed = old_ingest.machine_report_commit(
        f.machine,
        old.report_link(),
        report("stale-a", Some("opencode-go/stale")),
    );
    assert!(futures_util::poll!(delayed.as_mut()).is_pending());
    assert!(f.tokens().is_empty());
    let (current, _data, _current_commands) = f.replace(&old).await;
    f.ingest(&current, report("fresh-b", Some("opencode-go/fresh")))
        .await;
    let fresh = f.observed(&current).await;
    assert_eq!(
        fresh,
        (Some("fresh-b".into()), 1, Some("opencode-go/fresh".into()))
    );

    drop(held);
    delayed.await.unwrap();
    f.sync(&old).await;
    assert_eq!(
        f.observed(&current).await,
        fresh,
        "delayed ingest replaced B's current report and scoped native catalog"
    );
}

#[tokio::test]
async fn stale_finish_preserves_replacement_publication() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (old, _commands) = f.connect().await;
    let old_report = report("stale-a", Some("opencode-go/stale"));
    let fresh_report = report("fresh-b", Some("opencode-go/fresh"));
    // Замок задерживает A после выдачи токена и до записи отчёта.
    let mut lock = crate::db::begin(&f.pool).await.unwrap();
    crate::conversations::lock_owner(&mut lock, f.owner)
        .await
        .unwrap();
    let mut delayed = Box::pin(f.apply(&old, &f.pool, &old_report));
    assert!(futures_util::poll!(delayed.as_mut()).is_pending());
    assert_eq!(f.tokens(), [1]);

    let (current, _data, _current_commands) = f.replace(&old).await;
    // B получает токен, пока отдельный пул не даёт начать транзакцию B.
    let fresh_pool = f.single_connection_pool().await;
    let held = fresh_pool.acquire().await.unwrap();
    let mut fresh = Box::pin(f.apply(&current, &fresh_pool, &fresh_report));
    assert!(futures_util::poll!(fresh.as_mut()).is_pending());
    assert_eq!(f.tokens(), [1]);
    assert_eq!(f.publication(&current), (true, 0, None));

    lock.rollback().await.unwrap();
    delayed.await;
    f.sync(&old).await;
    let after_stale = f.publication(&current);
    drop(held);
    fresh.await;
    f.sync(&current).await;
    assert_eq!(
        (after_stale, f.observed(&current).await),
        (
            (true, 0, None),
            (Some("fresh-b".into()), 1, Some("opencode-go/fresh".into()))
        ),
        "A's completion must leave B pending and allow B's own publication"
    );
}

#[tokio::test]
async fn stale_abort_preserves_replacement_publication() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (old, _commands) = f.connect().await;
    let old_report = report("aborted-a", Some("opencode-go/stale"));
    let fresh_report = report("fresh-b", Some("opencode-go/fresh"));
    let mut lock = crate::db::begin(&f.pool).await.unwrap();
    crate::conversations::lock_owner(&mut lock, f.owner)
        .await
        .unwrap();
    let mut delayed = Box::pin(f.apply(&old, &f.pool, &old_report));
    assert!(futures_util::poll!(delayed.as_mut()).is_pending());
    assert_eq!(f.tokens(), [1]);

    let (current, _data, _current_commands) = f.replace(&old).await;
    let fresh_pool = f.single_connection_pool().await;
    let held = fresh_pool.acquire().await.unwrap();
    let mut fresh = Box::pin(f.apply(&current, &fresh_pool, &fresh_report));
    assert!(futures_util::poll!(fresh.as_mut()).is_pending());
    assert_eq!(f.tokens(), [1]);
    assert_eq!(f.publication(&current), (true, 0, None));

    drop(delayed);
    let after_stale = f.publication(&current);
    lock.rollback().await.unwrap();
    drop(held);
    fresh.await;
    f.sync(&current).await;
    assert_eq!(
        (after_stale, f.observed(&current).await),
        (
            (true, 0, None),
            (Some("fresh-b".into()), 1, Some("opencode-go/fresh".into()))
        ),
        "A's abort must leave B pending and allow B's own publication"
    );
}

#[tokio::test]
async fn stale_snapshot_and_retry_leave_replacement_work_pending() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let (old, _commands) = f.connect().await;
    let _old_data = f.attach_data(&old);
    f.ingest(&old, report("ordinary-a", None)).await;
    assert_eq!(f.observed(&old).await, (Some("ordinary-a".into()), 1, None));

    let (current, _data, _current_commands) = f.replace(&old).await;
    f.ingest
        .machine_report_commit(f.machine, current.report_link(), report("fresh-b", None))
        .await
        .unwrap();
    assert!(
        f.registry
            .report_sync_pending(f.machine, current.report_link())
    );
    f.sync(&old).await;
    assert!(
        f.registry
            .report_sync_pending(f.machine, current.report_link())
    );
    f.sync(&current).await;
    assert_eq!(
        f.observed(&current).await,
        (Some("fresh-b".into()), 1, None)
    );

    // Представляем потерянный под давлением снимок первого поколения B.
    f.registry
        .entries
        .lock()
        .unwrap()
        .get_mut(&f.machine)
        .unwrap()
        .snapshot_retries
        .insert(("opencode-go".into(), "fixture".into()), 1);
    assert!(
        f.ingest
            .machine_report_snapshot_retry_pending(f.machine, current.report_link())
    );
    f.ingest
        .machine_report_snapshot_retry(f.machine, old.report_link())
        .await
        .unwrap();
    assert!(
        f.ingest
            .machine_report_snapshot_retry_pending(f.machine, current.report_link())
    );
}
