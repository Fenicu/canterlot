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
    if result.is_err() {
        assert_eq!(h.ordinary_state(stop).await, ("pending".into(), None));
        let sql = if reject {
            "update commands set delivery_state='completed', completed_at=coalesce(completed_at,now()),result='{}' where id=$1 and dispatch_attempt=1 and delivery_state<>'completed'"
        } else {
            "update commands set machine_stored_at_ms=coalesce(machine_stored_at_ms,123) where id=$1 and dispatch_attempt=1"
        };
        let error = sqlx::query(sql)
            .bind(cmd.command_id.parse::<Uuid>().unwrap())
            .execute(&h.f.pool)
            .await
            .unwrap_err();
        let db = error.as_database_error().unwrap();
        assert_eq!(db.code().as_deref(), Some("P0001"));
        assert_eq!(db.message(), "native Go reservation is immutable");
        eprintln!("isolated mutation P0001, native Go reservation is immutable");
    }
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
}
