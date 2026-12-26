use super::*;
use canterlot_hub::ingest::{Ingest, IngestError, IngestOutcome, JournalKind};
use pb::record_body::Body;
use sha2::{Digest, Sha256};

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

    async fn submit(
        &self,
        kind: JournalKind,
        journal: Uuid,
        seq: u64,
        bodies: Vec<Body>,
    ) -> Result<IngestOutcome, IngestError> {
        Ingest::new(self.f.pool.clone())
            .apply_batch(
                self.f.scope().machine,
                &Sha256::digest(self.f.machine.token.as_bytes()),
                kind,
                &batch(journal, seq, bodies),
            )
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

    async fn commit(&self, kind: JournalKind, journal: Uuid, seq: u64, records: Vec<Body>) {
        let last = seq + records.len() as u64 - 1;
        assert_eq!(
            self.submit(kind, journal, seq, records).await.unwrap(),
            IngestOutcome::Committed { up_to_seq: last }
        );
        assert_eq!(self.cursor(journal).await, Some(last as i64));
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
    async fn stored_start(&self) {
        self.commit(
            JournalKind::Cj,
            self.cj,
            1,
            vec![stored(&self.start.command_id, 1)],
        )
        .await;
    }

    async fn execution_state(&self) -> String {
        sqlx::query_scalar("select state from executions where id=$1")
            .bind(self.execution)
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }
}

async fn check_launch(h: &History, cj_first: bool) {
    let sj = Uuid::now_v7();
    let before = h.image().await;
    if cj_first {
        h.stored_start().await;
    }
    h.commit(JournalKind::Sj, sj, 1, launch(h.execution)).await;
    assert_eq!(h.execution_state().await, "running");
    if !cj_first {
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
}
