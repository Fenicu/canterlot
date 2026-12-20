//! Граница наблюдения на стороне исполнения. Выдача, оболочка и местный сбор настоящие;
//! вместо сети — передача сообщений в памяти, вместо подготовки Git — пустой каталог.
//! Счётчик запусков здесь проверяет повтор доставки, а не происхождение отчёта.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use canterlot_hub::{
    inplace_jobs::{self, Job, carrier, facts, owner, place, retry},
    machines::{self, RevokeJobs, RunnerSpec},
    outbox::{self, CommandRow},
    session::Registry,
    testkit,
};
use canterlot_proto::worker::v1::{
    Command, JobFinished, JobLease, JobOutcome, JobPhase, MediaHeader, OutputFile,
    OutputsCollected, SourceStaged, command::Kind, record_body::Body,
};
use canterlot_worker::{
    carrier::stage::{CollectRequest, Stager, StagerSettings},
    jobs::{JobError, JobManager, JobSink, JobsRuntime, state},
    lease::server::{LeaseServer, ServerConfig},
};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::watch;
use uuid::Uuid;

const CAPS: &[&str] = &["jobs_inplace_v1", "runners_v1"];
const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const SHELL: &str = "pwd -P >> report && echo observed";

#[derive(Default)]
struct Recorder {
    records: Mutex<Vec<Body>>,
    receipts: Mutex<Vec<(String, u32)>>,
}

#[async_trait]
impl JobSink for Recorder {
    async fn facts(&self, facts: Vec<Body>, terminal: Vec<(String, u32)>) -> Result<(), JobError> {
        self.records.lock().unwrap().extend(facts);
        self.receipts.lock().unwrap().extend(terminal);
        Ok(())
    }

    async fn upload_log(&self, _: MediaHeader, _: PathBuf) -> Result<(), JobError> {
        Ok(())
    }
}

async fn settled(manager: &JobManager, dir: &Path) {
    let progress = manager.progress();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let changed = progress.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if manager.watching() == 0 && dir.join(state::UPLOADED).exists() {
                return;
            }
            changed.await;
        }
    })
    .await
    .expect("worker did not settle the attempt");
}

struct Fixture {
    pool: PgPool,
    root: PathBuf,
    carrier: Uuid,
    runner: Uuid,
    registry: Registry,
}

impl Fixture {
    async fn submit(&self, placement: &[&str]) -> Uuid {
        let spec = json!({
            "machine": "auto", "placement": placement, "lease": "gate", "shell": SHELL,
            "source": {"repo": self.root.join("app"), "rev": REV}, "outputs": ["report"]
        });
        owner::submit(&self.pool, &self.registry, self.carrier, &spec.to_string())
            .await
            .unwrap()
    }

    async fn job(&self, id: Uuid) -> Job {
        let mut conn = self.pool.acquire().await.unwrap();
        inplace_jobs::load(&mut conn, id).await.unwrap().unwrap()
    }

    async fn pending(&self, id: Uuid, kind: &str) -> CommandRow {
        let mut rows: Vec<CommandRow> = sqlx::query_as(
            "select * from commands where payload->>'job_id'=$1 and kind=$2 and delivery_state='pending'",
        )
        .bind(id.to_string())
        .bind(kind)
        .fetch_all(&self.pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "pending {kind} for {id}");
        let row = rows.pop().unwrap();
        assert_eq!(row.machine_id, self.carrier);
        row
    }

    async fn claim_start(&self, id: Uuid, fresh: bool) -> Command {
        let row = self.pending(id, "start_inplace_job").await;
        let claim = outbox::claim_for_send(&self.pool, &row)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.newly_claimed, fresh);
        outbox::to_proto_for_session(&claim.row, &self.registry).unwrap()
    }

    async fn stage_local(&self, id: Uuid, attempt: u32, workdir: &str) {
        let job = self.job(id).await;
        assert_eq!(job.state, "staging");
        assert_eq!(job.attempt, attempt as i32);
        assert_eq!(job.machine_id, Some(self.carrier));
        assert_eq!(job.carrier_id, Some(self.carrier));
        assert_eq!(job.workdir.as_deref(), Some(workdir));
        let row = self.pending(id, "stage_source").await;
        let Some(Kind::StageSource(stage)) = outbox::to_proto(&row).unwrap().kind else {
            panic!("expected stage_source");
        };
        assert_eq!(stage.job_id, id.to_string());
        assert_eq!(stage.attempt, attempt);
        assert_eq!(stage.repo, self.root.join("app").to_str().unwrap());
        assert_eq!(stage.rev, REV);
        assert_eq!(stage.target_machine_id, self.carrier.to_string());
        assert!(stage.target_root_dir.is_empty());
        assert_eq!(stage.workdir, workdir);
        fs::create_dir_all(workdir).unwrap();
        let staged = SourceStaged {
            job_id: stage.job_id,
            attempt,
        };
        let mut tx = self.pool.begin().await.unwrap();
        carrier::apply_source_staged(&mut tx, self.carrier, &staged, Uuid::now_v7())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(self.job(id).await.state, "dispatched");
    }

    async fn execute_and_replay(&self, id: Uuid, attempt: u32, workdir: &str) -> JobFinished {
        let command = self.claim_start(id, true).await;
        let Some(Kind::StartInPlaceJob(start)) = &command.kind else {
            panic!("expected start_inplace_job");
        };
        assert_eq!(command.dispatch_attempt, 0);
        assert_eq!(start.job_id, id.to_string());
        assert_eq!(start.attempt, attempt);
        assert_eq!(start.workdir, workdir);
        assert_eq!(start.shell, SHELL);
        assert_eq!(start.lease, JobLease::Gate as i32);

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir(&data).unwrap();
        let (stop, shutdown) = watch::channel(false);
        let config = ServerConfig::new(Some(tmp.path()), &data, 1);
        let mut rt = JobsRuntime::new(
            data.clone(),
            vec![self.root.clone()],
            Default::default(),
            env!("CARGO_BIN_EXE_canterlot-worker").into(),
            Some(config.socket.clone()),
        );
        rt.env = vec![
            ("HOME".into(), tmp.path().display().to_string()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ];
        let server = LeaseServer::start(config, shutdown.clone());
        let sink = Arc::new(Recorder::default());
        let manager = JobManager::new(rt.clone(), sink.clone(), shutdown.clone());
        manager.set_enabled(true);
        let dir = data
            .join("jobs")
            .join(&start.job_id)
            .join(attempt.to_string());
        manager.start(&command).await.unwrap();
        settled(&manager, &dir).await;
        drop(manager);
        let counter = Path::new(workdir).join("report");
        let once = format!("{workdir}\n");
        assert_eq!(fs::read_to_string(&counter).unwrap(), once);

        // Подтверждение ещё не дошло до хаба. Новый менеджер видит только сохранённое состояние.
        let manager = JobManager::new(rt, sink.clone(), shutdown);
        manager.set_enabled(true);
        manager.recover().await;
        let replay = self.claim_start(id, false).await;
        assert_eq!(replay, command);
        manager.start(&replay).await.unwrap();
        settled(&manager, &dir).await;
        let report = manager.report().await;
        stop.send_replace(true);
        server.stop().await;

        let spec: state::Spec = state::read_json(&dir.join(state::SPEC)).unwrap();
        assert_eq!(spec.job_id, start.job_id);
        assert_eq!(spec.attempt, attempt);
        assert_eq!(spec.command_id, command.command_id);
        assert_eq!(spec.dispatch_attempt, command.dispatch_attempt);
        assert_eq!(spec.workdir, workdir);
        let receipt = (command.command_id.clone(), command.dispatch_attempt);
        assert_eq!(*sink.receipts.lock().unwrap(), [receipt.clone(), receipt]);
        assert_eq!(
            fs::read_to_string(counter).unwrap(),
            once,
            "duplicate launch"
        );
        let [snapshot] = report.jobs.as_slice() else {
            panic!("expected one recovered attempt")
        };
        assert_eq!(snapshot.job_id, start.job_id);
        assert_eq!(snapshot.attempt, attempt);
        assert_eq!(snapshot.phase, JobPhase::Finished as i32);
        assert_eq!(snapshot.outcome, JobOutcome::Succeeded as i32);
        assert!(snapshot.log_bytes > 0);

        let records = sink.records.lock().unwrap().clone();
        let [
            Body::JobDispatched(accepted),
            Body::JobWaitingLease(waiting),
            Body::JobStarted(started),
            Body::JobFinished(finished),
        ] = records.as_slice()
        else {
            panic!("expected exactly one dispatch, lease wait, start and finish: {records:?}")
        };
        assert_eq!(accepted.job_id, start.job_id);
        assert_eq!(accepted.command_id, command.command_id);
        assert_eq!((accepted.attempt, accepted.dispatch_attempt), (attempt, 0));
        assert_eq!(started.job_id, start.job_id);
        assert_eq!(started.attempt, attempt);
        assert_eq!(finished.job_id, start.job_id);
        assert_eq!(finished.attempt, attempt);
        assert_eq!(finished.outcome, JobOutcome::Succeeded as i32);
        assert_eq!(finished.exit_code, Some(0));

        // Снимок при подключении не заменяет ещё не доставленный хвост журнала.
        let mut tx = self.pool.begin().await.unwrap();
        facts::apply_report(&mut tx, self.carrier, &report, Uuid::now_v7())
            .await
            .unwrap();
        facts::apply_dispatched(&mut tx, self.carrier, accepted, Uuid::now_v7())
            .await
            .unwrap();
        facts::apply_waiting_lease(&mut tx, self.carrier, waiting, Uuid::now_v7())
            .await
            .unwrap();
        facts::apply_started(&mut tx, self.carrier, started, Uuid::now_v7())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let job = self.job(id).await;
        assert_eq!(job.state, "running");
        assert_eq!(job.finish_report.unwrap()["attempt"], attempt);
        finished.clone()
    }

    async fn finish(&self, from: Uuid, fact: &JobFinished) {
        let mut tx = self.pool.begin().await.unwrap();
        facts::apply_finished(&mut tx, from, fact, Uuid::now_v7())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    async fn outputs(&self, from: Uuid, fact: &OutputsCollected) {
        let mut tx = self.pool.begin().await.unwrap();
        carrier::apply_outputs_collected(&mut tx, from, fact, Uuid::now_v7())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    async fn round_trip(&self, id: Uuid, attempt: u32, leaf: String) {
        let workdir = self.root.join(".canterlot-jobs/app").join(leaf);
        let path = workdir.to_str().unwrap();
        self.stage_local(id, attempt, path).await;
        let finished = self.execute_and_replay(id, attempt, path).await;
        let other = if attempt == 1 { 2 } else { 1 };
        for (from, number) in [
            (self.runner, attempt),
            (self.carrier, other),
            (self.carrier, 0),
        ] {
            self.finish(
                from,
                &JobFinished {
                    attempt: number,
                    ..finished.clone()
                },
            )
            .await;
            let job = self.job(id).await;
            assert_eq!(job.state, "running");
            assert!(job.exit_code.is_none() && job.outcome_state.is_none());
        }
        let expected = format!("{path}\n");
        let dest = self.root.join("outputs").join(id.to_string());
        let fact = OutputsCollected {
            job_id: id.to_string(),
            attempt,
            local_dir: dest.display().to_string(),
            files: vec![OutputFile {
                path: "report".into(),
                bytes: expected.len() as u64,
            }],
            truncated: false,
        };
        self.outputs(self.carrier, &fact).await;
        let early = self.job(id).await;
        assert_eq!(early.state, "running");
        assert!(early.outputs_dir.is_none() && early.outputs_files.is_none());
        self.finish(self.carrier, &finished).await;
        let job = self.job(id).await;
        assert_eq!(job.state, "collecting");
        assert_eq!(job.outcome_state.as_deref(), Some("succeeded"));
        assert_eq!(job.workdir.as_deref(), Some(path));
        assert_eq!(job.attempt, attempt as i32);
        let row = self.pending(id, "collect_outputs").await;
        self.collect(&row, path, &fact, other).await;
        self.verify_collection(id, &fact, other, row.id).await;
    }

    async fn collect(&self, row: &CommandRow, path: &str, fact: &OutputsCollected, other: u32) {
        let Some(Kind::CollectOutputs(collect)) = outbox::to_proto(row).unwrap().kind else {
            panic!("expected collect_outputs");
        };
        assert_eq!(collect.job_id, fact.job_id);
        assert_eq!(collect.attempt, fact.attempt);
        assert_eq!(collect.workdir, path);
        assert_eq!(collect.target_machine_id, self.carrier.to_string());
        assert!(collect.target_root_dir.is_empty());
        assert_eq!(collect.paths, ["report"]);
        let request = CollectRequest {
            job_id: collect.job_id,
            attempt: collect.attempt,
            workdir: collect.workdir,
            target_machine_id: collect.target_machine_id,
            target_root_dir: collect.target_root_dir,
            paths: collect.paths,
            cap_bytes: collect.cap_bytes,
        };
        let stager = Stager::new(StagerSettings {
            ssh_config: None,
            targets: Arc::new(|_| None),
            allowed_roots: vec![self.root.clone()],
            outputs_root: self.root.join("outputs"),
            ssh_limit: Duration::ZERO,
            push_limit: Duration::ZERO,
        });
        let actual = stager.collect(&request).await.unwrap();
        assert_eq!(actual.local_dir, Path::new(&fact.local_dir));
        assert_eq!(
            fs::read_to_string(actual.local_dir.join("report")).unwrap(),
            format!("{path}\n")
        );
        assert_eq!(actual.files.len(), 1);
        assert_eq!(actual.files[0].path, fact.files[0].path);
        assert_eq!(actual.files[0].bytes, fact.files[0].bytes);
        assert!(!actual.truncated && actual.missing.is_empty() && actual.skipped.is_empty());
        let wrong = CollectRequest {
            attempt: other,
            ..request
        };
        assert_eq!(
            stager.collect(&wrong).await.unwrap_err().reason,
            "bad_workdir"
        );
    }

    async fn verify_collection(
        &self,
        id: Uuid,
        fact: &OutputsCollected,
        other: u32,
        command: Uuid,
    ) {
        let attempt = fact.attempt;
        // У старой несущей ноль означает первую попытку. Ко второй он не относится.
        let mut rejected = vec![(self.runner, attempt), (self.carrier, other)];
        if attempt == 2 {
            rejected.push((self.carrier, 0));
        }
        for (from, number) in rejected {
            self.outputs(
                from,
                &OutputsCollected {
                    attempt: number,
                    ..fact.clone()
                },
            )
            .await;
            let job = self.job(id).await;
            assert_eq!(job.state, "collecting");
            assert!(job.outputs_dir.is_none() && job.outputs_files.is_none());
            assert_eq!(self.pending(id, "collect_outputs").await.id, command);
        }
        self.outputs(self.carrier, fact).await;
        let job = self.job(id).await;
        assert_eq!(job.state, "succeeded");
        assert_eq!(job.attempt, attempt as i32);
        assert_eq!(job.outputs_dir.as_deref(), Some(fact.local_dir.as_str()));
        assert_eq!(
            job.outputs_files,
            Some(json!([{"path":"report", "bytes":fact.files[0].bytes}]))
        );
        assert!(job.outputs_note.is_none());
    }
}

#[tokio::test]
async fn local_redelivery_keeps_attempt_one_but_a_released_retry_collects_as_two() {
    let pool = canterlot_hub::testkit::db().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let seed = testkit::seed(&pool).await;
    let carrier = seed.machine_id;
    sqlx::query("update machines set is_carrier=true, availability='available',
                 capabilities=array['jobs_inplace_v1','runners_v1'], jobs_max_running=2 where id=$1")
        .bind(carrier).execute(&pool).await.unwrap();
    let runner = machines::add_runner(
        &pool,
        seed.owner_id,
        "runner-a",
        &RunnerSpec {
            parent: carrier,
            rank: 20,
            labels: vec![],
            root_dir: "/srv/runner-a".into(),
        },
    )
    .await
    .unwrap()
    .machine_id;
    sqlx::query(
        "update machines set availability='available', capabilities=array['jobs_inplace_v1'],
                 jobs_max_running=2 where id=$1",
    )
    .bind(runner)
    .execute(&pool)
    .await
    .unwrap();
    let registry = Registry::new(Default::default());
    let _local = testkit::fake_session(&registry, carrier, CAPS, true);
    let remote = testkit::fake_session(&registry, runner, &["jobs_inplace_v1"], true);
    let fx = Fixture {
        pool,
        root,
        carrier,
        runner,
        registry,
    };

    // Раннер предпочтительнее и ещё не заполнен. Отличается только разрешённое размещение.
    let movable = fx.submit(&["local", "runner"]).await;
    let first = fx.job(movable).await;
    assert_eq!((first.machine_id, first.attempt), (Some(runner), 1));
    assert_eq!(
        first.workdir.unwrap(),
        format!("/srv/runner-a/jobs/personal/{movable}")
    );
    let local = fx.submit(&["local"]).await;
    fx.round_trip(local, 1, local.to_string()).await;

    // Как в runner_jobs: имитируем отзыв до конца подготовки и отдельное подтверждение остановки.
    drop(remote);
    let mut tx = fx.pool.begin().await.unwrap();
    machines::revoke_jobs_in_tx(&mut tx, runner, RevokeJobs::RetryOnce)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let held = fx.job(movable).await;
    assert_eq!((held.state.as_str(), held.attempt), ("retry_pending", 1));
    let mut tx = fx.pool.begin().await.unwrap();
    let released = retry::release_retry_pending_in_tx(&mut tx, runner)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(released, [movable]);
    assert_eq!(
        place::place_carrier(&fx.pool, &fx.registry, carrier)
            .await
            .unwrap(),
        1
    );
    fx.round_trip(movable, 2, format!("{movable}-2")).await;
}
