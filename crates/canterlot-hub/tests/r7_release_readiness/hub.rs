use std::sync::Arc;

use axum::{
    body::Body as HttpBody,
    http::{Method, StatusCode},
};
use canterlot_hub::{
    attachments::{LocalBlobStore, NoTrace, blobstore},
    delivery::{
        SubmittedInput,
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
    },
    executions::{self, StartedExecution},
    http::{self, AppState},
    ingest::{Ingest, IngestOutcome, JournalKind},
    model::ExecutionState,
    session::TestLease,
    testkit::{self, Seed, TestClient, TestResponse},
};
use canterlot_proto::worker::v1::{
    GitCommit, GitFacts, InputAccepted, JournalOpened, JournalRecord, JournalRecords, RecordBody,
    RunEnd, RunFinished, record_body::Body,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

const SOURCE_TITLE: &str = "private-source-title-r7";
const CAPABILITIES: [&str; 3] = ["pilot_v1", "instructions_v1", "session_tools_v1"];

pub(super) struct Hub {
    pub pool: PgPool,
    pub seed: Seed,
    pub workdir: tempfile::TempDir,
    pub blobs: Arc<LocalBlobStore>,
    pub client: TestClient,
    _installation: tempfile::TempDir,
    _worker: TestLease,
}

impl Hub {
    pub async fn new(pool: PgPool) -> Self {
        let config = testkit::test_http_config();
        let (mut deps, installation) = testkit::test_app_deps(pool.clone(), config, None).await;
        let workdir = tempfile::tempdir().unwrap();
        let owner_id = deps.installation.owner_id;
        let machine_id = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
            .bind(machine_id)
            .bind(owner_id)
            .execute(&pool)
            .await
            .unwrap();
        testkit::seed_catalog(&pool, machine_id).await;
        sqlx::query(
            "update machines set availability='available',limits_ok=true,
                 capabilities=$2,worktree_root=$3 where id=$1",
        )
        .bind(machine_id)
        .bind(CAPABILITIES.to_vec())
        .bind(workdir.path().join("worktrees").to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
        let conversation_id = testkit::seed_conversation(&pool, owner_id, machine_id).await;
        let seed = Seed {
            owner_id,
            machine_id,
            conversation_id,
        };
        sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
            .bind(machine_id)
            .bind(seed.credential_digest())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "update conversations set title=$2,title_source='user',workdir=$3,
                 model='synthetic-small',effort='high',permission_mode='bypass' where id=$1",
        )
        .bind(conversation_id)
        .bind(SOURCE_TITLE)
        .bind(workdir.path().to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();

        let worker = deps
            .registry
            .connect_for_tests(machine_id, &CAPABILITIES.map(str::to_owned));
        let blobs = Arc::new(LocalBlobStore::open(&deps.attachments, Arc::new(NoTrace)).unwrap());
        deps.blobs = blobs.clone();
        let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
        Self {
            pool,
            seed,
            workdir,
            blobs,
            client,
            _installation: installation,
            _worker: worker,
        }
    }

    pub async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        status: StatusCode,
    ) -> TestResponse {
        let key = (method != Method::GET).then(|| Uuid::now_v7().to_string());
        let reply = self.client.send(method, path, key.as_deref(), body).await;
        assert_eq!(reply.status, status, "{path}: {:?}", reply.body);
        reply
    }

    pub async fn get(&self, path: &str) -> Value {
        self.request(Method::GET, path, None, StatusCode::OK)
            .await
            .json()
    }

    pub async fn branch_at(&self, input: Uuid) -> Value {
        self.get(&format!(
            "/api/v1/conversations/{}/branch?at={input}",
            self.seed.conversation_id
        ))
        .await
    }

    pub async fn create_branch(&self, input: Uuid) -> Uuid {
        let body = json!({
            "machine_id": self.seed.machine_id, "harness": "synthetic",
            "model":"synthetic-small", "effort":"high", "permission_mode":"bypass",
            "workdir": self.workdir.path(), "start":false,
            "branch_from":{
                "conversation_id":self.seed.conversation_id, "input_id":input,
                "text":"Synthetic follow-up",
            },
        });
        let result = self
            .request(
                Method::POST,
                "/api/v1/conversations",
                Some(body),
                StatusCode::CREATED,
            )
            .await
            .json::<Value>();
        serde_json::from_value(result["conversation_id"].clone()).unwrap()
    }

    pub async fn write_snapshot(&self) -> Value {
        sqlx::query_scalar(
            "select jsonb_build_array(
                (select jsonb_agg(to_jsonb(c) order by c.id) from commands c),
                (select jsonb_agg(to_jsonb(e) order by e.id) from executions e),
                (select jsonb_agg(to_jsonb(i) order by i.id) from inputs i),
                (select jsonb_agg(to_jsonb(j) order by j.id) from jobs j),
                (select count(*) from events)
            )",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    pub async fn upload_report(&self, bytes: &'static [u8]) -> (Uuid, String) {
        let digest = blobstore::hex(&Sha256::digest(bytes));
        let metadata = self
            .request(
                Method::POST,
                "/api/v1/attachments",
                Some(json!({
                    "conversation_id":self.seed.conversation_id,
                    "name":"required-report.txt", "mime":"text/plain",
                    "size":bytes.len(), "sha256":digest,
                })),
                StatusCode::CREATED,
            )
            .await
            .json::<Value>();
        let id = serde_json::from_value(metadata["id"].clone()).unwrap();
        let upload = self
            .client
            .send_body(
                Method::PATCH,
                &format!("/api/v1/attachments/{id}/content"),
                &[("upload-offset", "0".into())],
                HttpBody::from(bytes),
            )
            .await;
        assert_eq!(upload.status, StatusCode::NO_CONTENT, "{:?}", upload.body);
        let completed = self
            .request(
                Method::POST,
                &format!("/api/v1/attachments/{id}/complete"),
                None,
                StatusCode::OK,
            )
            .await
            .json::<Value>();
        assert_eq!(completed["state"], "ready");
        (id, digest)
    }
}

/// Хаб получает квитанции о ходе через обычный журнал, чтобы не подменять
/// сохранённые факты Git строкой, которую этим же тестом затем читаем.
pub(super) struct Turns<'a> {
    hub: &'a Hub,
    execution: StartedExecution,
    journal: Uuid,
    next_seq: u64,
    ingest: Ingest,
}

impl<'a> Turns<'a> {
    pub async fn open(hub: &'a Hub) -> Self {
        let execution = executions::start(
            &hub.pool,
            hub.seed.owner_id,
            hub.seed.conversation_id,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(
                &hub.pool,
                execution.execution_id,
                state,
                None,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
        let opened = Body::JournalOpened(JournalOpened {
            execution_id: execution.execution_id.to_string(),
            generation: execution.generation as u64,
            supervisor_protocol_version: 1,
        });
        let mut turns = Self {
            hub,
            execution,
            journal: Uuid::now_v7(),
            next_seq: 1,
            ingest: Ingest::new(hub.pool.clone()),
        };
        turns.send(opened).await;
        turns
    }

    async fn send(&mut self, body: Body) {
        let seq = self.next_seq;
        let batch = JournalRecords {
            journal_id: self.journal.to_string(),
            records: vec![JournalRecord {
                seq,
                body: Some(RecordBody { body: Some(body) }),
            }],
        };
        assert_eq!(
            self.ingest
                .apply_batch(
                    self.hub.seed.machine_id,
                    &self.hub.seed.credential_digest(),
                    JournalKind::Sj,
                    &batch,
                )
                .await
                .unwrap(),
            IngestOutcome::Committed { up_to_seq: seq }
        );
        self.next_seq += 1;
    }

    pub async fn finish(&mut self, text: &str, before: &str, after: &str) -> SubmittedInput {
        let time_ms = 1_767_225_600_000 + self.next_seq * 1000;
        let input: SubmittedInput = self
            .hub
            .request(
                Method::POST,
                &format!(
                    "/api/v1/conversations/{}/inputs",
                    self.hub.seed.conversation_id
                ),
                Some(json!({"content":[{"type":"text", "text":text}]})),
                StatusCode::CREATED,
            )
            .await
            .json();
        let dispatch = dispatch_next(
            &self.hub.pool,
            self.hub.seed.conversation_id,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: CAPABILITIES.map(str::to_owned).to_vec(),
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert!(
            matches!(dispatch, DispatchOutcome::Dispatched { .. }),
            "{dispatch:?}"
        );
        self.send(Body::InputAccepted(InputAccepted {
            command_id: input.command_id.to_string(),
            dispatch_attempt: 1,
            machine_time_ms: time_ms,
            fork_cut: None,
        }))
        .await;
        self.send(Body::RunFinished(RunFinished {
            execution_id: self.execution.execution_id.to_string(),
            input_command_id: input.command_id.to_string(),
            duration_ms: 10,
            machine_time_ms: time_ms + 10,
            git: Some(GitFacts {
                available: true,
                head_before: before.into(),
                head_after: after.into(),
                commits: vec![GitCommit {
                    sha: after.into(),
                    subject: "Synthetic commit".into(),
                    committed_at_ms: time_ms as i64,
                }],
                ..Default::default()
            }),
            end: RunEnd::Completed as i32,
            ..Default::default()
        }))
        .await;
        input
    }

    pub async fn git(&self, command: Uuid) -> Value {
        sqlx::query_scalar(
            "select git from runs where input_command_id=$1 and execution_id=$2 and finished_at is not null",
        )
        .bind(command)
        .bind(self.execution.execution_id)
        .fetch_one(&self.hub.pool)
        .await
        .unwrap()
    }

    pub async fn stop(self) {
        for (state, outcome) in [
            (ExecutionState::Stopping, None),
            (ExecutionState::Stopped, Some("normal_exit")),
        ] {
            executions::set_state(
                &self.hub.pool,
                self.execution.execution_id,
                state,
                outcome,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
    }
}
