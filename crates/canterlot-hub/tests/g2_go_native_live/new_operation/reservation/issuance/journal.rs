use super::*;
use canterlot_hub::ingest::{Ingest, IngestError, IngestOutcome, JournalKind};
use pb::record_body::Body;
use sha2::{Digest, Sha256};

const QUEUE_NOT_CLOSED: &str =
    "select not closed from queue_state where conversation_id=$1 for update";
const CJ_INTENT_QUEUE: &str = "select q.conversation_id from queue_state q join go_native_reservations r on r.conversation_id=q.conversation_id where r.command_id=$1 and r.machine_id=$2 for update of q";
const SJ_INTENT_QUEUE: &str = "select q.conversation_id from queue_state q join executions e on e.conversation_id = q.conversation_id join conversations c on c.id = q.conversation_id where e.id = $1 and c.machine_id = $2 for update of q";

struct History {
    f: Fixture,
    conversation: Uuid,
    execution: Uuid,
    binding: pb::GoNativeExecutionBinding,
    start: pb::Command,
    operation: Uuid,
    cj: Uuid,
}

impl History {
    async fn new(pool: PgPool, issue: bool) -> Self {
        let mut f = Fixture::new(pool).await;
        activate(&f).await;
        policy(&f, 100.0, 100.0, 5).await;
        let binding = bind_shared_source(&mut f, 0).await;
        let (conversation, execution) = target(&f, &binding).await;
        let start = start_command(conversation, execution, &binding, "");
        let cj = f.peer.journal.parse().unwrap();
        let h = Self {
            f,
            conversation,
            execution,
            binding,
            start,
            cj,
            operation: Uuid::now_v7(),
        };
        h.prepare(&h.start, h.operation, issue).await;
        h
    }

    async fn prepare(&self, command: &pb::Command, operation: Uuid, issue: bool) {
        let f = &self.f;
        let mut tx = f.pool.begin().await.unwrap();
        reserve(f, &mut tx, self.conversation, operation, command)
            .await
            .expect("native reservation");
        tx.commit().await.unwrap();
        if issue {
            let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
            let key = testkit::NativeOperationKey {
                conversation: self.conversation,
                operation_id: operation,
                command,
            };
            let mut tx = f.pool.begin().await.unwrap();
            assert_eq!(
                record_intent(f, &mut tx, control, key, Uuid::now_v7()).await,
                Some(testkit::TransferIntentResult::Recorded)
            );
            tx.commit().await.unwrap();
        }
    }

    async fn paid(&self, manual: bool) -> pb::Command {
        let cmd = if manual {
            compact(self.execution, &self.binding)
        } else {
            let mut cmd = input(self.conversation, self.execution, &self.binding);
            input_body(&mut cmd).content = vec![text_block("synthetic message")];
            cmd
        };
        self.prepare(&cmd, Uuid::now_v7(), true).await;
        cmd
    }

    async fn submit_with(
        &self,
        pool: &PgPool,
        kind: JournalKind,
        journal: Uuid,
        seq: u64,
        bodies: Vec<Body>,
    ) -> Result<IngestOutcome, IngestError> {
        Ingest::new(pool.clone())
            .apply_batch(
                self.f.scope().machine,
                &Sha256::digest(self.f.machine.token.as_bytes()),
                kind,
                &batch(journal, seq, bodies),
            )
            .await
    }

    async fn submit(
        &self,
        kind: JournalKind,
        journal: Uuid,
        seq: u64,
        bodies: Vec<Body>,
    ) -> Result<IngestOutcome, IngestError> {
        self.submit_with(&self.f.pool, kind, journal, seq, bodies)
            .await
    }

    async fn cursor(&self, journal: Uuid) -> Option<i64> {
        sqlx::query_scalar(
            "select committed_seq from journal_cursors where journal_id=$1 and machine_id=$2",
        )
        .bind(journal)
        .bind(self.f.scope().machine)
        .fetch_optional(&self.f.pool)
        .await
        .unwrap()
    }

    async fn image(&self) -> Vec<serde_json::Value> {
        sqlx::query_scalar(
            "select jsonb_build_array(c,r,i,a) from go_native_reservations r
             join commands c on c.id=r.command_id
             left join go_native_transfer_intents i on i.command_id=r.command_id
             left join quota_turn_assignments a on a.turn_id=r.command_id
             where r.execution_id=$1 order by c.id",
        )
        .bind(self.execution)
        .fetch_all(&self.f.pool)
        .await
        .unwrap()
    }

    async fn facts(&self, cmd: &pb::Command) -> Vec<(String, Uuid, i64)> {
        sqlx::query_as("select fact,journal_id,seq from go_native_journal_facts where command_id=$1 order by fact")
            .bind(cmd.command_id.parse::<Uuid>().unwrap()).fetch_all(&self.f.pool).await.unwrap()
    }

    async fn commit_with(
        &self,
        pool: &PgPool,
        kind: JournalKind,
        journal: Uuid,
        seq: u64,
        records: Vec<Body>,
    ) {
        let last = seq + records.len() as u64 - 1;
        assert_eq!(
            self.submit_with(pool, kind, journal, seq, records)
                .await
                .unwrap(),
            IngestOutcome::Committed { up_to_seq: last }
        );
        assert_eq!(self.cursor(journal).await, Some(last as i64));
    }

    async fn commit(&self, kind: JournalKind, journal: Uuid, seq: u64, records: Vec<Body>) {
        self.commit_with(&self.f.pool, kind, journal, seq, records)
            .await;
    }

    async fn ordinary(&self) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("insert into commands (id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state,dispatch_attempt)
            values ($1,$2,$3,$4,1,'stop_execution','{}','pending',1)")
            .bind(id).bind(self.f.scope().machine).bind(self.conversation).bind(self.execution)
            .execute(&self.f.pool).await.unwrap();
        id
    }

    async fn ordinary_state(&self, id: Uuid) -> (String, Option<i64>) {
        sqlx::query_as("select delivery_state,machine_stored_at_ms from commands where id=$1")
            .bind(id)
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }
}

fn batch(journal: Uuid, first: u64, bodies: Vec<Body>) -> pb::JournalRecords {
    pb::JournalRecords {
        journal_id: journal.to_string(),
        records: (first..)
            .zip(bodies)
            .map(|(seq, body)| pb::JournalRecord {
                seq,
                body: Some(pb::RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

fn stored(id: &str, attempt: u32) -> Body {
    Body::CommandStored(pb::CommandStored {
        command_id: id.into(),
        dispatch_attempt: attempt,
        machine_time_ms: 123,
    })
}

fn rejected(id: &str, attempt: u32) -> Body {
    Body::CommandRejected(pb::CommandRejected {
        command_id: id.into(),
        dispatch_attempt: attempt,
        reason: "synthetic private detail".into(),
    })
}

async fn check_receipt(h: &History, cmd: &pb::Command, reject: bool) {
    let stop = h.ordinary().await;
    let before = h.image().await;
    let receipt = if reject { rejected } else { stored };
    let records = vec![receipt(&cmd.command_id, 1), stored(&stop.to_string(), 1)];
    let result = h.submit(JournalKind::Cj, h.cj, 1, records.clone()).await;
    let cursor = h.cursor(h.cj).await;
    assert_eq!(before, h.image().await);
    assert!(
        matches!(result, Ok(IngestOutcome::Committed { up_to_seq: 2 })),
        "CJ stalled: result={result:?}, cursor={cursor:?}"
    );
    assert_eq!(cursor, Some(2));
    assert_eq!(
        h.ordinary_state(stop).await,
        ("stored_on_machine".into(), Some(123))
    );
    assert_eq!(
        h.submit(JournalKind::Cj, h.cj, 1, records).await.unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(before, h.image().await);
    let kind = if reject { "rejected" } else { "stored" };
    assert_eq!(h.facts(cmd).await, [(kind.into(), h.cj, 1)]);
}

#[tokio::test]
async fn stored_start() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_receipt(&h, &h.start, false).await;
}

#[tokio::test]
async fn rejected_start() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_receipt(&h, &h.start, true).await;
}

#[tokio::test]
async fn stored_input() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_receipt(&h, &h.paid(false).await, false).await;
}

#[tokio::test]
async fn rejected_input() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_receipt(&h, &h.paid(false).await, true).await;
}

#[tokio::test]
async fn stored_compact() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_receipt(&h, &h.paid(true).await, false).await;
}

#[tokio::test]
async fn rejected_compact() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_receipt(&h, &h.paid(true).await, true).await;
}

#[tokio::test]
async fn stale_attempts_leave_native_history_intact_and_ordinary_cj_progresses() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let input = h.paid(false).await;
    let first = h.ordinary().await;
    let last = h.ordinary().await;
    let before = h.image().await;
    let records = vec![
        stored(&first.to_string(), 1),
        stored(&input.command_id, 2),
        rejected(&h.start.command_id, 2),
        rejected(&last.to_string(), 1),
    ];
    assert!(matches!(
        Ingest::new(h.f.pool.clone())
            .apply_batch(
                h.f.scope().machine,
                &[0; 32],
                JournalKind::Cj,
                &batch(h.cj, 1, records.clone())
            )
            .await,
        Err(IngestError::CredentialRevoked)
    ));
    assert_eq!(
        h.submit(JournalKind::Cj, h.cj, 1, records).await.unwrap(),
        IngestOutcome::Committed { up_to_seq: 4 }
    );
    assert_eq!(h.cursor(h.cj).await, Some(4));
    assert_eq!(
        h.ordinary_state(first).await,
        ("stored_on_machine".into(), Some(123))
    );
    assert_eq!(h.ordinary_state(last).await, ("completed".into(), None));
    assert_eq!(h.image().await, before);
    assert!(h.facts(&h.start).await.is_empty());
    assert!(h.facts(&input).await.is_empty());
}

#[tokio::test]
async fn cj_conflicting_facts_after_revocation_survive_once_until_purge() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let input = h.paid(false).await;
    let f = &h.f;
    let before = h.image().await;
    assert!(
        approval::disable(&f.pool, &f.hub.registry, f.scope(), MAIN.0)
            .await
            .unwrap()
    );
    let id = &input.command_id;
    h.commit(
        JournalKind::Cj,
        h.cj,
        1,
        vec![
            stored(id, 1),
            rejected(id, 1),
            stored(id, 1),
            rejected(id, 1),
        ],
    )
    .await;
    assert_eq!(
        h.facts(&input).await,
        [("rejected".into(), h.cj, 2), ("stored".into(), h.cj, 1)]
    );
    assert_eq!(h.image().await, before);
    assert_eq!(workload(f).await.active_paid, 1);
    let err = sqlx::query("update go_native_journal_facts set seq=5 where journal_id=$1")
        .bind(h.cj)
        .execute(&f.pool)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("P0001")
    );
    trash_reserved_chat(f, h.conversation).await;
    purge_reserved_chat(f, h.conversation).await;
    assert!(h.facts(&input).await.is_empty());
    h.commit(
        JournalKind::Cj,
        h.cj,
        5,
        vec![stored(id, 1), rejected(id, 1)],
    )
    .await;
    assert!(h.facts(&input).await.is_empty());
    assert!(h.image().await.is_empty());
    assert_eq!(
        archived_intent_workload(f).await,
        [(
            MAIN.1.into(),
            Some(h.binding.source_profile_id.parse().unwrap()),
            1
        )]
    );
}

#[tokio::test]
async fn cj_cursor_failure_rolls_back_only_the_uncommitted_receipt() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let cmd = h.paid(false).await;
    let stop = h.ordinary().await;
    let batch = vec![
        stored(&h.start.command_id, 1),
        rejected(&cmd.command_id, 1),
        stored(&stop.to_string(), 1),
    ];
    let before = h.image().await;
    sqlx::query(
        "alter table journal_cursors add constraint fail_second check(committed_seq<>2) not valid",
    )
    .execute(&h.f.pool)
    .await
    .unwrap();
    assert!(matches!(
        h.submit(JournalKind::Cj, h.cj, 1, batch.clone()).await,
        Err(IngestError::Database)
    ));
    assert_eq!(h.cursor(h.cj).await, Some(1));
    assert_eq!(h.facts(&h.start).await, [("stored".into(), h.cj, 1)]);
    assert!(h.facts(&cmd).await.is_empty());
    assert_eq!(h.ordinary_state(stop).await, ("pending".into(), None));
    sqlx::query("alter table journal_cursors drop constraint fail_second")
        .execute(&h.f.pool)
        .await
        .unwrap();
    h.commit(JournalKind::Cj, h.cj, 1, batch).await;
    assert_eq!(h.facts(&cmd).await, [("rejected".into(), h.cj, 2)]);
    assert_eq!(
        h.ordinary_state(stop).await,
        ("stored_on_machine".into(), Some(123))
    );
    assert_eq!(h.image().await, before);
}

#[tokio::test]
async fn only_the_registered_machine_cj_can_attest_storage() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let id = &h.start.command_id;
    let records = vec![stored(id, 1), rejected(id, 1)];
    let other = testkit::seed(&h.f.pool).await;
    let other_cj = Uuid::now_v7();
    let ingest = Ingest::new(h.f.pool.clone());
    assert_eq!(
        ingest
            .apply_batch(
                other.machine_id,
                &other.credential_digest(),
                JournalKind::Cj,
                &batch(other_cj, 1, records.clone())
            )
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert!(matches!(
        h.submit(JournalKind::Cj, other_cj, 3, records.clone())
            .await,
        Err(IngestError::ForeignJournal)
    ));
    h.commit(JournalKind::Cj, Uuid::now_v7(), 1, records.clone())
        .await;
    h.commit(JournalKind::Sj, Uuid::now_v7(), 1, records).await;
    assert!(h.facts(&h.start).await.is_empty());
    h.commit(JournalKind::Cj, h.cj, 1, vec![stored(id, 1)])
        .await;
    assert_eq!(h.facts(&h.start).await, [("stored".into(), h.cj, 1)]);
}

#[sqlx::test(migrations = false)]
async fn upgrade_preserves_issued_history_without_inventing_receipts(pool: PgPool) {
    use canterlot_hub::db::{MIGRATOR, SchemaNewer, schema_newer_than};
    use sqlx::migrate::{MigrateError, Migrator};
    let through = |v| Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= v)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    let old = through(232);
    old.run(&pool).await.unwrap();
    let h = History::new(pool, true).await;
    let input = h.paid(false).await;
    let before = h.image().await;
    let new = through(233);
    new.run(&h.f.pool).await.unwrap();
    assert_eq!(schema_newer_than(&h.f.pool, &new).await.unwrap(), None);
    assert_eq!(
        schema_newer_than(&h.f.pool, &old).await.unwrap(),
        Some(SchemaNewer { from: 233, to: 232 })
    );
    assert!(matches!(
        old.run(&h.f.pool).await,
        Err(MigrateError::VersionMissing(233))
    ));
    assert_eq!(h.image().await, before);
    assert!(h.facts(&h.start).await.is_empty());
    assert!(h.facts(&input).await.is_empty());
    h.commit(JournalKind::Cj, h.cj, 1, vec![stored(&input.command_id, 1)])
        .await;
    assert_eq!(h.facts(&input).await, [("stored".into(), h.cj, 1)]);
}

fn opened(execution: Uuid) -> Body {
    Body::JournalOpened(pb::JournalOpened {
        execution_id: execution.to_string(),
        generation: 1,
        supervisor_protocol_version: canterlot_proto::limits::IPC_PROTOCOL_VERSION,
    })
}

fn state(execution: Uuid, value: &str) -> Body {
    Body::ExecutionState(pb::ExecutionState {
        execution_id: execution.to_string(),
        generation: 1,
        state: value.into(),
        ..Default::default()
    })
}

fn launch(execution: Uuid) -> Vec<Body> {
    vec![
        opened(execution),
        state(execution, "starting"),
        state(execution, "running"),
    ]
}

impl History {
    async fn stored_start_with(&self, pool: &PgPool) {
        self.commit_with(
            pool,
            JournalKind::Cj,
            self.cj,
            1,
            vec![stored(&self.start.command_id, 1)],
        )
        .await;
    }

    async fn stored_start(&self) {
        self.stored_start_with(&self.f.pool).await;
    }

    async fn execution_state(&self) -> String {
        sqlx::query_scalar("select state from executions where id=$1")
            .bind(self.execution)
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }

    async fn report(self, truncated: Vec<pb::JournalTruncation>) -> Self {
        let History {
            f,
            conversation,
            execution,
            binding,
            start,
            operation,
            cj,
        } = self;
        let f = super::lifecycle::rehandshake_with_truncated(f, truncated).await;
        let h = Self {
            f,
            conversation,
            execution,
            binding,
            start,
            operation,
            cj,
        };
        assert!(
            super::lifecycle::live_approval_proof(&h.f, &h.binding).await,
            "replacement Control must keep ordinary live approval eligibility"
        );
        h
    }

    async fn report_cj(self, last_intact_seq: u64) -> Self {
        let cj = self.cj.to_string();
        self.report(vec![pb::JournalTruncation {
            journal_id: cj,
            last_intact_seq,
        }])
        .await
    }

    async fn report_sj(self, sj: Uuid, last_intact_seq: u64) -> Self {
        self.report(vec![pb::JournalTruncation {
            journal_id: sj.to_string(),
            last_intact_seq,
        }])
        .await
    }
}

async fn loss_report(h: &History) -> Option<(i64, i64)> {
    sqlx::query_as("select last_intact_seq,committed_seq from journal_losses where journal_id=$1")
        .bind(h.cj)
        .fetch_optional(&h.f.pool)
        .await
        .unwrap()
}

async fn loss_stop(h: &History, journal: Uuid) -> Option<(String, i64, String)> {
    sqlx::query_as("select kind,seq,reason from journal_stops where journal_id=$1")
        .bind(journal)
        .fetch_optional(&h.f.pool)
        .await
        .unwrap()
}

async fn advance_cj_without_effect(h: &History, seq: u64) {
    let unknown = Uuid::now_v7().to_string();
    h.commit(JournalKind::Cj, h.cj, seq, vec![stored(&unknown, 1)])
        .await;
}

async fn ship_cj_records(h: &History, records: pb::JournalRecords) -> Result<u64, tonic::Status> {
    let ingest = Ingest::new(h.f.pool.clone());
    let credential = Sha256::digest(h.f.machine.token.as_bytes());
    let ack =
        canterlot_hub::grpc::Ingest::cj_records(&ingest, h.f.scope().machine, &credential, records)
            .await?;
    Ok(ack.up_to_seq)
}

async fn check_launch(h: &History, cj_first: bool) -> Uuid {
    let sj = Uuid::now_v7();
    let before = h.image().await;
    assert!(!h.established().await);
    if cj_first {
        h.stored_start().await;
        assert!(!h.established().await);
    }
    h.commit(JournalKind::Sj, sj, 1, launch(h.execution)).await;
    assert_eq!(h.execution_state().await, "running");
    if !cj_first {
        assert!(!h.established().await);
        h.stored_start().await;
    }
    h.commit(JournalKind::Sj, sj, 1, launch(h.execution)).await;
    h.commit(JournalKind::Sj, sj, 4, vec![state(h.execution, "running")])
        .await;
    assert_eq!(h.image().await, before);
    assert_eq!(
        h.facts(&h.start).await,
        [
            ("opened".into(), sj, 1),
            ("running".into(), sj, 3),
            ("starting".into(), sj, 2),
            ("stored".into(), h.cj, 1)
        ],
        "missing authenticated Start history"
    );
    assert!(h.established().await);
    sj
}

#[tokio::test]
async fn cj_before_sj_establishes_one_start_history() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_launch(&h, true).await;
}

#[tokio::test]
async fn sj_before_cj_establishes_one_start_history() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_launch(&h, false).await;
}

#[tokio::test]
async fn running_without_original_intent_has_no_launch_evidence() {
    let pool = testkit::db().await;
    let h = History::new(pool, false).await;
    h.stored_start().await;
    h.commit(JournalKind::Sj, Uuid::now_v7(), 1, launch(h.execution))
        .await;
    assert_eq!(h.execution_state().await, "running");
    assert_eq!(h.facts(&h.start).await, [("unissued".into(), h.cj, 1)]);
    assert!(!h.established().await);
}

impl History {
    fn control(&self) -> approval::ExecutionControl {
        approval::ExecutionControl::capture(&self.f.hub.registry, self.f.scope()).unwrap()
    }

    fn key(&self) -> testkit::NativeOperationKey<'_> {
        testkit::NativeOperationKey {
            conversation: self.conversation,
            operation_id: self.operation,
            command: &self.start,
        }
    }

    async fn check(
        &self,
        control: approval::ExecutionControl,
        key: testkit::NativeOperationKey<'_>,
    ) -> bool {
        let mut tx = self.f.pool.begin().await.unwrap();
        let result = testkit::native_start_established_in_tx(
            &mut tx,
            &self.f.hub.registry,
            control,
            key,
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        result
    }

    async fn established(&self) -> bool {
        self.check(self.control(), self.key()).await
    }
}

#[tokio::test]
async fn state_and_foreign_sj_cannot_supply_running_evidence() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    h.stored_start().await;
    let sj = Uuid::now_v7();
    let mut bad = opened(h.execution);
    if let Body::JournalOpened(f) = &mut bad {
        f.generation += 1;
    }
    assert!(matches!(
        h.submit(JournalKind::Sj, sj, 1, vec![bad]).await,
        Err(IngestError::ForeignExecution)
    ));
    assert_eq!(h.cursor(sj).await.unwrap_or_default(), 0);
    h.commit(
        JournalKind::Sj,
        sj,
        1,
        vec![opened(h.execution), state(h.execution, "starting")],
    )
    .await;
    assert!(!h.established().await);
    let mut stale = state(h.execution, "running");
    if let Body::ExecutionState(f) = &mut stale {
        f.generation += 1;
    }
    h.commit(JournalKind::Sj, sj, 3, vec![stale]).await;
    let (_, other) = target(&h.f, &h.binding).await;
    h.commit(
        JournalKind::Sj,
        Uuid::now_v7(),
        1,
        vec![opened(other), state(h.execution, "running")],
    )
    .await;
    assert_eq!(h.execution_state().await, "starting");
    sqlx::query("update executions set state='running' where id=$1")
        .bind(h.execution)
        .execute(&h.f.pool)
        .await
        .unwrap();
    h.commit(JournalKind::Sj, sj, 4, vec![state(h.execution, "running")])
        .await;
    assert!(!h.established().await);
    assert_eq!(
        h.facts(&h.start).await,
        [
            ("opened".into(), sj, 1),
            ("starting".into(), sj, 2),
            ("stored".into(), h.cj, 1)
        ]
    );
}

#[tokio::test]
async fn journal_opened_before_intent_cannot_be_adopted() {
    let pool = testkit::db().await;
    let h = History::new(pool, false).await;
    let sj = Uuid::now_v7();
    h.commit(JournalKind::Sj, sj, 1, vec![opened(h.execution)])
        .await;
    h.prepare(&h.start, h.operation, true).await;
    h.stored_start().await;
    h.commit(JournalKind::Sj, sj, 1, launch(h.execution)).await;
    assert_eq!(h.execution_state().await, "running");
    assert_eq!(h.facts(&h.start).await, [("stored".into(), h.cj, 1)]);
    assert!(!h.established().await);
}

#[tokio::test]
async fn second_sj_and_close_never_replace_the_original_journal() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let original = check_launch(&h, true).await;
    let facts = h.facts(&h.start).await;
    let other = Uuid::now_v7();
    h.commit(JournalKind::Sj, other, 1, launch(h.execution))
        .await;
    assert!(!h.established().await);
    h.commit(JournalKind::Sj, other, 4, vec![closed(h.execution)])
        .await;
    assert!(!h.established().await);
    h.commit(
        JournalKind::Sj,
        original,
        5,
        vec![state(h.execution, "running")],
    )
    .await;
    assert_eq!(h.facts(&h.start).await, facts);
    assert!(!h.established().await);
}

fn closed(execution: Uuid) -> Body {
    Body::JournalClosed(pb::JournalClosed {
        execution_id: execution.to_string(),
        generation: 1,
        reason: "normal_exit".into(),
    })
}

#[tokio::test]
async fn closed_journal_and_late_storage_cannot_reopen_execution() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let sj = check_launch(&h, false).await;
    h.commit(JournalKind::Sj, sj, 5, vec![closed(h.execution)])
        .await;
    assert_eq!(h.execution_state().await, "running");
    assert!(!h.established().await);
    h.commit(
        JournalKind::Cj,
        h.cj,
        2,
        vec![stored(&h.start.command_id, 1)],
    )
    .await;
    assert!(!h.established().await);
}

#[tokio::test]
async fn terminal_state_blocks_start_and_purge_discards_late_facts() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let sj = check_launch(&h, true).await;
    let mut stopped = state(h.execution, "stopped");
    if let Body::ExecutionState(f) = &mut stopped {
        f.outcome = "user_stop".into();
    }
    h.commit(
        JournalKind::Sj,
        sj,
        5,
        vec![state(h.execution, "stopping"), stopped],
    )
    .await;
    assert_eq!(h.execution_state().await, "stopped");
    assert!(!h.established().await);
    h.commit(JournalKind::Sj, sj, 7, vec![closed(h.execution)])
        .await;
    trash_reserved_chat(&h.f, h.conversation).await;
    purge_reserved_chat(&h.f, h.conversation).await;
    h.commit(JournalKind::Sj, sj, 8, vec![state(h.execution, "running")])
        .await;
    h.commit(
        JournalKind::Cj,
        h.cj,
        2,
        vec![stored(&h.start.command_id, 1)],
    )
    .await;
    assert!(h.facts(&h.start).await.is_empty());
    assert!(!h.established().await);
}

#[tokio::test]
async fn conflicting_rejection_and_late_storage_keep_start_ineligible() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let sj = check_launch(&h, true).await;
    h.commit(
        JournalKind::Cj,
        h.cj,
        2,
        vec![
            rejected(&h.start.command_id, 1),
            stored(&h.start.command_id, 1),
        ],
    )
    .await;
    assert!(!h.established().await);
    assert_eq!(h.execution_state().await, "running");
    h.commit(JournalKind::Sj, sj, 5, vec![state(h.execution, "running")])
        .await;
    assert!(!h.established().await);
}

#[tokio::test]
async fn live_control_and_exact_key_are_required_even_after_reattachment() {
    let pool = testkit::db().await;
    let mut h = History::new(pool, true).await;
    let old = h.control();
    let sj = Uuid::now_v7();
    h.commit(
        JournalKind::Sj,
        sj,
        1,
        vec![opened(h.execution), state(h.execution, "starting")],
    )
    .await;
    h.f.peer =
        h.f.peer
            .reconnect_reusing_id(&h.f.hub, &h.f.machine, &[PILOT, V1, NATIVE])
            .await;
    h.f.report("replacement", declarations(), catalog()).await;
    reading_now(&h.f).await;
    h.commit(JournalKind::Sj, sj, 3, vec![state(h.execution, "running")])
        .await;
    h.stored_start().await;
    assert_ne!(old.incarnation(), h.control().incarnation());
    assert!(!h.check(old, h.key()).await);
    assert!(h.established().await);
    for mutation in 0..4 {
        let mut cmd = h.start.clone();
        match mutation {
            0 => cmd.execution_generation += 1,
            1 => cmd.execution_id = Uuid::now_v7().to_string(),
            2 => cmd.dispatch_attempt += 1,
            _ => cmd.command_id = Uuid::now_v7().to_string(),
        }
        assert!(
            !h.check(
                h.control(),
                testkit::NativeOperationKey {
                    command: &cmd,
                    ..h.key()
                }
            )
            .await
        );
    }
    assert!(
        !h.check(h.control(), operation_key(h.conversation, &h.start))
            .await
    );
    let before = h.facts(&h.start).await;
    assert!(
        approval::disable(&h.f.pool, &h.f.hub.registry, h.f.scope(), MAIN.0)
            .await
            .unwrap()
    );
    assert!(!h.established().await);
    assert_eq!(h.facts(&h.start).await, before);
}

#[tokio::test]
async fn journal_loss_or_an_unresolved_switch_blocks_fixed_binding() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let sj = check_launch(&h, true).await;
    for journal in [h.cj, sj] {
        let mut tx = h.f.pool.begin().await.unwrap();
        sqlx::query("insert into journal_losses(journal_id,machine_id,last_intact_seq,committed_seq)
              select journal_id,machine_id,0,committed_seq from journal_cursors where journal_id=$1")
            .bind(journal).execute(&mut *tx).await.unwrap();
        assert!(
            !testkit::native_start_established_in_tx(
                &mut tx,
                &h.f.hub.registry,
                h.control(),
                h.key(),
                &LimitsConfig::default()
            )
            .await
            .unwrap()
        );
        tx.rollback().await.unwrap();
        assert!(h.established().await);
    }
    let mut switched = h.binding.clone();
    switched.pricing = pb::GoPricing::Free as i32;
    let mut cmd = input(h.conversation, h.execution, &switched);
    input_body(&mut cmd).content = vec![text_block("synthetic switch")];
    h.prepare(&cmd, Uuid::now_v7(), false).await;
    assert!(!h.established().await);
}

#[tokio::test]
async fn healthy_cj_checkpoint_equal_or_ahead_stays_established_after_late_advancement() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let _sj = check_launch(&h, true).await;
    assert!(h.established().await);
    assert_eq!(h.cursor(h.cj).await, Some(1));
    let h = h.report_cj(1).await;
    assert_eq!(loss_report(&h).await, Some((1, 1)));
    assert_eq!(loss_stop(&h, h.cj).await, None);
    assert!(
        h.established().await,
        "healthy CJ checkpoint equal to the hub cursor is not journal loss"
    );
    advance_cj_without_effect(&h, 2).await;
    assert_eq!(h.cursor(h.cj).await, Some(2));
    assert_eq!(loss_report(&h).await, Some((1, 1)));
    assert_eq!(loss_stop(&h, h.cj).await, None);
    assert!(
        h.established().await,
        "the old CJ end must not be compared with today's live cursor"
    );

    let h = h.report_cj(5).await;
    assert_eq!(loss_report(&h).await, Some((5, 2)));
    assert_eq!(loss_stop(&h, h.cj).await, None);
    assert!(
        h.established().await,
        "CJ checkpoint ahead of the hub cursor is not journal loss"
    );
    advance_cj_without_effect(&h, 3).await;
    assert_eq!(h.cursor(h.cj).await, Some(3));
    assert_eq!(loss_report(&h).await, Some((5, 2)));
    assert!(
        h.established().await,
        "later legitimate advancement keeps the clean CJ checkpoint"
    );
}

#[tokio::test]
async fn healthy_zero_cj_checkpoint_survives_launch_and_advancement() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let h = h.report_cj(0).await;
    assert_eq!(loss_report(&h).await, Some((0, 0)));
    assert_eq!(loss_stop(&h, h.cj).await, None);
    let _sj = check_launch(&h, true).await;
    assert_eq!(h.cursor(h.cj).await, Some(1));
    assert_eq!(loss_report(&h).await, Some((0, 0)));
    assert_eq!(loss_stop(&h, h.cj).await, None);
    assert!(
        h.established().await,
        "zero CJ checkpoint equal to the zero cursor is not journal loss"
    );
    advance_cj_without_effect(&h, 2).await;
    assert_eq!(h.cursor(h.cj).await, Some(2));
    assert_eq!(loss_report(&h).await, Some((0, 0)));
    assert!(h.established().await);
}

#[tokio::test]
async fn real_cj_loss_and_healthy_report_with_unresolved_stop_stay_blocked() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let _sj = check_launch(&h, true).await;
    assert!(h.established().await);
    let h = h.report_cj(0).await;
    assert_eq!(loss_report(&h).await, Some((0, 1)));
    assert_eq!(
        loss_stop(&h, h.cj).await,
        Some(("cj".into(), 2, "storage_lost_data".into()))
    );
    assert!(!h.established().await);
    let h = h.report_cj(9).await;
    assert_eq!(loss_report(&h).await, Some((9, 1)));
    assert_eq!(
        loss_stop(&h, h.cj).await,
        Some(("cj".into(), 2, "storage_lost_data".into()))
    );
    assert_eq!(h.cursor(h.cj).await, Some(1));
    assert!(
        !h.established().await,
        "a healthy report must not clear an unresolved storage loss stop"
    );
}

#[tokio::test]
async fn real_sj_loss_and_clean_looking_report_stay_blocked() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let sj = check_launch(&h, true).await;
    assert_eq!(h.cursor(sj).await, Some(4));
    let h = h.report_sj(sj, 0).await;
    assert_eq!(
        sqlx::query_as::<_, (i64, i64)>(
            "select last_intact_seq,committed_seq from journal_losses where journal_id=$1"
        )
        .bind(sj)
        .fetch_one(&h.f.pool)
        .await
        .unwrap(),
        (0, 4)
    );
    assert_eq!(
        loss_stop(&h, sj).await,
        Some(("sj".into(), 5, "storage_lost_data".into()))
    );
    assert!(!h.established().await);
    let h = h.report_sj(sj, 9).await;
    assert_eq!(
        sqlx::query_as::<_, (i64, i64)>(
            "select last_intact_seq,committed_seq from journal_losses where journal_id=$1"
        )
        .bind(sj)
        .fetch_one(&h.f.pool)
        .await
        .unwrap(),
        (9, 4)
    );
    assert_eq!(
        loss_stop(&h, sj).await,
        Some(("sj".into(), 5, "storage_lost_data".into()))
    );
    assert!(
        !h.established().await,
        "a healthy report must not clear an unresolved SJ storage loss stop"
    );
}

#[tokio::test]
async fn sj_report_at_or_above_cursor_remains_conservative_loss() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let sj = check_launch(&h, true).await;
    let h = h.report_sj(sj, 4).await;
    assert_eq!(
        sqlx::query_as::<_, (i64, i64)>(
            "select last_intact_seq,committed_seq from journal_losses where journal_id=$1"
        )
        .bind(sj)
        .fetch_one(&h.f.pool)
        .await
        .unwrap(),
        (4, 4)
    );
    assert_eq!(loss_stop(&h, sj).await, None);
    assert!(
        !h.established().await,
        "SJ metadata is emitted only for truncation and remains conservative"
    );
    let h = h.report_sj(sj, 7).await;
    assert_eq!(
        sqlx::query_as::<_, (i64, i64)>(
            "select last_intact_seq,committed_seq from journal_losses where journal_id=$1"
        )
        .bind(sj)
        .fetch_one(&h.f.pool)
        .await
        .unwrap(),
        (7, 4)
    );
    assert_eq!(loss_stop(&h, sj).await, None);
    assert!(!h.established().await);
}

#[tokio::test]
async fn ordinary_stop_blocks_new_start_admission_until_range_ack_clears_it() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let _sj = check_launch(&h, true).await;
    assert!(h.established().await);
    let unknown = pb::JournalRecords {
        journal_id: h.cj.to_string(),
        records: vec![pb::JournalRecord {
            seq: 2,
            body: Some(pb::RecordBody { body: None }),
        }],
    };
    let error = ship_cj_records(&h, unknown).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), "unknown_record");
    assert_eq!(h.cursor(h.cj).await, Some(1));
    assert_eq!(
        loss_stop(&h, h.cj).await,
        Some(("cj".into(), 2, "unknown_record".into()))
    );
    assert!(
        !h.established().await,
        "new Start admission must stay blocked by any unresolved stop"
    );
    let valid = batch(h.cj, 2, vec![stored(&Uuid::now_v7().to_string(), 1)]);
    assert_eq!(ship_cj_records(&h, valid).await.unwrap(), 2);
    assert_eq!(h.cursor(h.cj).await, Some(2));
    assert_eq!(loss_stop(&h, h.cj).await, None);
    assert!(
        h.established().await,
        "cleared ordinary stop must restore new Start eligibility"
    );
}

#[tokio::test]
async fn healthy_cj_report_with_mismatched_machine_stays_blocked() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let _sj = check_launch(&h, true).await;
    let mut tx = h.f.pool.begin().await.unwrap();
    sqlx::query(
        "insert into journal_losses(journal_id,machine_id,last_intact_seq,committed_seq)
         values($1,$2,9,1)",
    )
    .bind(h.cj)
    .bind(Uuid::now_v7())
    .execute(&mut *tx)
    .await
    .unwrap();
    assert!(
        !testkit::native_start_established_in_tx(
            &mut tx,
            &h.f.hub.registry,
            h.control(),
            h.key(),
            &LimitsConfig::default()
        )
        .await
        .unwrap()
    );
    tx.rollback().await.unwrap();
    assert!(
        h.established().await,
        "mismatched fixed metadata must roll back to the clean control"
    );
}

#[tokio::test]
async fn admission_rechecks_the_execution_after_waiting_for_the_queue() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_launch(&h, true).await;
    assert!(
        h.established().await,
        "control: unchanged launch must stay eligible"
    );
    let conversation = h.conversation;
    let execution = h.execution;
    let mut writer = h.f.pool.begin().await.unwrap();
    let holder = locks::hold_queue(&mut writer, conversation).await;
    let mut observer = h.f.pool.acquire().await.unwrap();

    // Контролируемый более ранний ожидающий очереди: ожидаемый процесс должен
    // действительно ждать за ним, а не обгонять его в очереди блокировок.
    let mut contender = h.f.pool.begin().await.unwrap();
    let contender_pid = locks::pid(&mut contender).await;
    let competing = async move {
        let open = sqlx::query_scalar::<_, bool>(QUEUE_NOT_CLOSED)
            .bind(conversation)
            .fetch_one(&mut *contender)
            .await
            .unwrap();
        contender.rollback().await.unwrap();
        open
    };
    tokio::pin!(competing);
    let contender_observed = {
        let barrier = wait_for_issuance_lock(
            &mut observer,
            contender_pid,
            holder,
            conversation,
            "contender_queue",
            QUEUE_NOT_CLOSED,
        );
        tokio::pin!(barrier);
        tokio::select! {
            biased;
            open = &mut competing => panic!("controlled queue contender completed early (open={open})"),
            observed = &mut barrier => observed,
        }
    };
    assert!(contender_observed.matched());

    let mut tx = h.f.pool.begin().await.unwrap();
    let waiter = locks::pid(&mut tx).await;
    let history = &h;
    let check = async move {
        let result = testkit::native_start_established_in_tx(
            &mut tx,
            &history.f.hub.registry,
            history.control(),
            history.key(),
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        result
    };
    tokio::pin!(check);
    let observed = {
        let barrier = wait_for_issuance_lock(
            &mut observer,
            waiter,
            holder,
            conversation,
            "admission_queue",
            QUEUE_NOT_CLOSED,
        );
        tokio::pin!(barrier);
        tokio::select! {
            biased;
            result = &mut check => panic!("admission completed before waiting for queue (eligible={result})"),
            observed = &mut barrier => observed,
        }
    };
    assert!(observed.matched());
    assert_ne!(
        observed.blockers,
        [holder],
        "admission waiter was not behind the earlier competing waiter"
    );
    sqlx::query("update executions set state='stopping' where id=$1")
        .bind(execution)
        .execute(&mut *writer)
        .await
        .unwrap();
    writer.commit().await.unwrap();
    let open = timeout(WAIT, competing)
        .await
        .expect("controlled queue contender after holder release");
    assert!(open);
    let eligible = timeout(WAIT, check)
        .await
        .expect("admission after retirement queue release");
    assert!(!eligible);
}

#[tokio::test]
async fn owner_loss_does_not_turn_replayed_running_into_a_new_start() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let sj = check_launch(&h, true).await;
    let before = h.facts(&h.start).await;
    Ingest::new(h.f.pool.clone())
        .reconcile(h.f.scope().machine, &pb::ReconcileReport::default())
        .await
        .unwrap();
    assert_eq!(h.execution_state().await, "owner_lost");
    h.commit(JournalKind::Sj, sj, 5, vec![state(h.execution, "running")])
        .await;
    assert!(!h.established().await);
    assert_eq!(h.facts(&h.start).await, before);
}

#[tokio::test]
async fn mixed_cj_preserves_managed_storage_and_skips_orphan_native_commands() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let f = &h.f;
    let mut tx = f.pool.begin().await.unwrap();
    let turn = register(f, &mut tx, &h.binding.harness, f.now().await).await;
    mark_v1_input(&mut tx, turn, &h.binding).await;
    let chat: Uuid = sqlx::query_scalar(
        "update commands set dispatch_attempt=1 where id=$1 returning conversation_id",
    )
    .bind(turn)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let input_id = Uuid::now_v7();
    sqlx::query(
        "insert into queue_state(conversation_id,run_slot,run_slot_input_id,run_slot_attempt)
            values($1,'dispatching',$2,1)",
    )
    .bind(chat)
    .bind(input_id)
    .execute(&mut *tx)
    .await
    .unwrap();
    materialize_input(
        f,
        &mut tx,
        &pb::DeliverInput {
            input_id: input_id.to_string(),
            conversation_id: chat.to_string(),
            content: vec![text_block("synthetic managed input")],
            ..Default::default()
        },
        turn,
        1,
        "dispatched",
    )
    .await;
    let orphan = Uuid::now_v7();
    sqlx::query("insert into commands (id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state,dispatch_attempt)
            values ($1,$2,$3,$4,1,'go_native_steer','{}','native_reserved',1)")
        .bind(orphan).bind(f.scope().machine).bind(h.conversation).bind(h.execution)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let before = h.image().await;
    h.commit(
        JournalKind::Cj,
        h.cj,
        1,
        vec![
            stored(&orphan.to_string(), 1),
            rejected(&orphan.to_string(), 1),
            stored(&h.start.command_id, 1),
            stored(&turn.to_string(), 1),
        ],
    )
    .await;
    assert_eq!(
        h.ordinary_state(orphan).await,
        ("native_reserved".into(), None)
    );
    assert_eq!(
        h.ordinary_state(turn).await,
        ("stored_on_machine".into(), Some(123))
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("select state from inputs where id=$1")
            .bind(input_id)
            .fetch_one(&f.pool)
            .await
            .unwrap(),
        "on_machine"
    );
    assert_eq!(h.facts(&h.start).await, [("stored".into(), h.cj, 3)]);
    assert_eq!(h.image().await, before);
}

#[tokio::test]
async fn cj_changed_replay_disputes_storage_without_replacing_it() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    check_launch(&h, true).await;
    h.commit(
        JournalKind::Cj,
        h.cj,
        1,
        vec![rejected(&h.start.command_id, 1)],
    )
    .await;
    assert!(
        !h.established().await,
        "conflicting CJ digest left Start eligible"
    );
    let facts = h.facts(&h.start).await;
    assert!(facts.contains(&("stored".into(), h.cj, 1)));
    assert!(!facts.iter().any(|(fact, _, _)| fact == "rejected"));
}

#[tokio::test]
async fn sj_changed_replay_disputes_running_without_replacing_it() {
    let pool = testkit::db().await;
    let h = History::new(pool, true).await;
    let sj = Uuid::now_v7();
    h.stored_start().await;
    h.commit(JournalKind::Sj, sj, 1, launch(h.execution)).await;
    assert!(h.established().await);
    h.commit(JournalKind::Sj, sj, 3, vec![closed(h.execution)])
        .await;
    assert!(
        !h.established().await,
        "conflicting SJ digest left Start eligible"
    );
    assert_eq!(h.execution_state().await, "running");
    assert!(h.facts(&h.start).await.contains(&("running".into(), sj, 3)));
}

async fn journal_during_intent(h: &History, cj_first: bool) {
    let conversation = h.conversation;
    let execution = h.execution;
    let mut observer = h.f.pool.acquire().await.unwrap();
    let mut writer = h.f.pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    assert_eq!(
        record_intent(&h.f, &mut writer, h.control(), h.key(), Uuid::now_v7()).await,
        Some(testkit::TransferIntentResult::Recorded)
    );
    let ingest_pool = locks::dedicated_pool(&h.f.pool, 1).await;
    let ingest_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&ingest_pool)
        .await
        .unwrap();

    let mut contender = h.f.pool.begin().await.unwrap();
    let contender_pid = locks::pid(&mut contender).await;
    let competing = async move {
        let open = sqlx::query_scalar::<_, bool>(QUEUE_NOT_CLOSED)
            .bind(conversation)
            .fetch_one(&mut *contender)
            .await
            .unwrap();
        contender.rollback().await.unwrap();
        open
    };
    tokio::pin!(competing);
    let contender_observed = {
        let barrier = wait_for_issuance_lock(
            &mut observer,
            contender_pid,
            holder,
            conversation,
            "contender_queue",
            QUEUE_NOT_CLOSED,
        );
        tokio::pin!(barrier);
        tokio::select! {
            biased;
            open = &mut competing => panic!("controlled queue contender completed early (open={open})"),
            observed = &mut barrier => observed,
        }
    };
    assert!(contender_observed.matched());

    let sj = Uuid::now_v7();
    let (statement, stage) = if cj_first {
        (CJ_INTENT_QUEUE, "cj_receipt_queue")
    } else {
        (SJ_INTENT_QUEUE, "sj_start_queue")
    };
    let ingest = ingest_pool.clone();
    let first = async {
        if cj_first {
            h.stored_start_with(&ingest).await;
        } else {
            h.commit_with(&ingest, JournalKind::Sj, sj, 1, launch(execution))
                .await;
        }
    };
    tokio::pin!(first);
    let observed = {
        let barrier = wait_for_issuance_lock(
            &mut observer,
            ingest_pid,
            holder,
            conversation,
            stage,
            statement,
        );
        tokio::pin!(barrier);
        tokio::select! {
            biased;
            () = &mut first => panic!("journal operation completed before waiting for queue behind holder {holder}"),
            observed = &mut barrier => observed,
        }
    };
    assert!(observed.matched());
    assert_ne!(
        observed.blockers,
        [holder],
        "real Ingest waiter was not behind the earlier competing queue waiter"
    );
    writer.commit().await.unwrap();
    let open = timeout(WAIT, competing)
        .await
        .expect("controlled queue contender after intent commit");
    assert!(open);
    timeout(WAIT, first)
        .await
        .expect("Ingest after intent commit");
    ingest_pool.close().await;
    if cj_first {
        h.commit(JournalKind::Sj, sj, 1, launch(execution)).await;
    } else {
        h.stored_start().await;
    }
    assert_eq!(h.execution_state().await, "running");
    assert!(
        !h.established().await,
        "intent committed after receipt arrived"
    );
}

#[tokio::test]
async fn cj_must_see_original_intent_before_waiting_for_queue() {
    let pool = testkit::db().await;
    let h = History::new(pool, false).await;
    journal_during_intent(&h, true).await;
}

#[tokio::test]
async fn sj_must_see_original_intent_before_waiting_for_queue() {
    let pool = testkit::db().await;
    let h = History::new(pool, false).await;
    journal_during_intent(&h, false).await;
}

#[path = "journal/applied_history.rs"]
mod applied_history;
