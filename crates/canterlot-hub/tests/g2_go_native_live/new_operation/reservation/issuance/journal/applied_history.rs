use super::*;
use prost::Message;

struct Case {
    h: History,
    input: pb::Command,
    sj: Uuid,
    operation: Uuid,
    issuance: Uuid,
}

impl Case {
    async fn new(pool: PgPool) -> Self {
        let h = History::new(pool, true).await;
        let sj = Uuid::now_v7();
        h.stored_start().await;
        h.commit(JournalKind::Sj, sj, 1, launch(h.execution)).await;
        assert!(h.established().await);
        let c = Self::issue(h, sj).await;
        assert!(
            c.clean().await,
            "authenticated launch history must be covered"
        );
        c
    }

    async fn issue(h: History, sj: Uuid) -> Self {
        let input = h.paid(false).await;
        let (operation, issuance) = sqlx::query_as(
            "select r.operation_id,i.issuance_id from go_native_reservations r
              join go_native_transfer_intents i using(command_id) where r.command_id=$1",
        )
        .bind(input.command_id.parse::<Uuid>().unwrap())
        .fetch_one(&h.f.pool)
        .await
        .unwrap();
        Self {
            h,
            input,
            sj,
            operation,
            issuance,
        }
    }

    fn input_id(&self) -> Uuid {
        self.input.command_id.parse().unwrap()
    }

    fn diagnostic(&self) -> Body {
        Body::AdapterDiagnostic(pb::AdapterDiagnostic {
            execution_id: self.h.execution.to_string(),
            ..Default::default()
        })
    }

    fn finish(&self) -> Body {
        Body::RunFinished(pb::RunFinished {
            execution_id: self.h.execution.to_string(),
            input_command_id: self.input.command_id.clone(),
            end: pb::RunEnd::Completed as i32,
            ..Default::default()
        })
    }

    async fn image(&self) -> (Vec<serde_json::Value>, serde_json::Value) {
        let queue = sqlx::query_scalar(
            "select jsonb_build_array(run_slot, run_slot_input_id, run_slot_attempt,
                (select count(*) from commands where conversation_id=$1),
                (select count(*) from runs where conversation_id=$1))
             from queue_state where conversation_id=$1",
        )
        .bind(self.h.conversation)
        .fetch_one(&self.h.f.pool)
        .await
        .unwrap();
        (self.h.image().await, queue)
    }

    async fn head(&self, journal: Uuid) -> (i64, Vec<u8>) {
        sqlx::query_as(
            "select committed_seq,last_record_digest from journal_cursors
             where machine_id=$1 and journal_id=$2",
        )
        .bind(self.h.f.scope().machine)
        .bind(journal)
        .fetch_one(&self.h.f.pool)
        .await
        .unwrap()
    }

    async fn replay(&self, kind: JournalKind, journal: Uuid, seq: u64, body: Body) {
        let head = self.head(journal).await;
        assert_eq!(
            self.h.submit(kind, journal, seq, vec![body]).await.unwrap(),
            IngestOutcome::Committed {
                up_to_seq: head.0.try_into().unwrap()
            }
        );
        assert_eq!(self.head(journal).await, head);
    }

    async fn assert_tail(&self, journal: Uuid, seq: i64, tail: Body) {
        let digest = Sha256::digest(pb::RecordBody { body: Some(tail) }.encode_to_vec()).to_vec();
        assert_eq!(self.head(journal).await, (seq, digest));
    }

    fn request(&self) -> testkit::AppliedHistoryRequest<'_> {
        testkit::AppliedHistoryRequest {
            scope: self.h.f.scope(),
            key: testkit::NativeOperationKey {
                conversation: self.h.conversation,
                operation_id: self.operation,
                command: &self.input,
            },
            issuance: self.issuance,
            start: self.h.start.command_id.parse().unwrap(),
            cj: self.h.cj,
            cj_through: 1,
            sj: self.sj,
            sj_hello_bound: 3,
            sj_through: None,
        }
    }

    async fn covered(
        &self,
        request: testkit::AppliedHistoryRequest<'_>,
    ) -> Option<testkit::AppliedHistory> {
        let mut tx = self.h.f.pool.begin().await.unwrap();
        let result = testkit::applied_history_in_tx(&mut tx, request)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        result
    }

    async fn clean(&self) -> bool {
        self.covered(self.request()).await.is_some()
    }

    async fn evidence(&self, command: Uuid) -> Vec<(Uuid, i64, String, String, bool)> {
        sqlx::query_as(
            "select journal_id,seq,class,outcome,equality_tag is not null
               from go_native_screened_records where command_id=$1 order by journal_id,seq,dispute",
        )
        .bind(command)
        .fetch_all(&self.h.f.pool)
        .await
        .unwrap()
    }

    async fn cj_prefix(&self, first: Body, clean: bool) {
        let tail = stored(&Uuid::now_v7().to_string(), 1);
        let before = self.image().await;
        self.h
            .commit(JournalKind::Cj, self.h.cj, 2, vec![first, tail.clone()])
            .await;
        self.assert_tail(self.h.cj, 3, tail).await;
        assert_eq!(self.image().await, before);
        assert!(self.h.facts(&self.input).await.is_empty());
        assert_eq!(self.clean().await, clean, "CJ prefix hidden by the tail");
        assert_eq!(
            self.evidence(self.input_id()).await.len(),
            usize::from(!clean)
        );
    }

    async fn sj_prefix(&self, first: Body, clean: bool) {
        let tail = self.diagnostic();
        let before = self.image().await;
        self.h
            .commit(JournalKind::Sj, self.sj, 4, vec![first, tail.clone()])
            .await;
        self.assert_tail(self.sj, 5, tail).await;
        assert_eq!(self.image().await, before);
        assert!(self.h.facts(&self.input).await.is_empty());
        assert_eq!(self.clean().await, clean, "SJ prefix hidden by the tail");
        assert_eq!(
            self.evidence(self.input_id()).await.len(),
            usize::from(!clean)
        );
    }
}

#[tokio::test]
async fn cj_tail_preserves_ignored_native_target() {
    let c = Case::new(testkit::db().await).await;
    c.cj_prefix(stored(&c.input.command_id, 2), false).await;
}

#[tokio::test]
async fn cj_tail_preserves_native_defer_noop() {
    let c = Case::new(testkit::db().await).await;
    c.cj_prefix(
        Body::DispatchDeferred(pb::InputDispatchDeferred {
            command_id: c.input.command_id.clone(),
            dispatch_attempt: 1,
            reason: "synthetic detail".into(),
        }),
        false,
    )
    .await;
}

#[tokio::test]
async fn cj_unrelated_ignored_receipt_is_clean() {
    let c = Case::new(testkit::db().await).await;
    c.cj_prefix(stored(&Uuid::now_v7().to_string(), 2), true)
        .await;
}

#[tokio::test]
async fn sj_tail_preserves_finish_without_acceptance() {
    let c = Case::new(testkit::db().await).await;
    c.sj_prefix(c.finish(), false).await;
}

#[tokio::test]
async fn sj_ordinary_telemetry_is_clean() {
    let c = Case::new(testkit::db().await).await;
    c.sj_prefix(c.diagnostic(), true).await;
}

#[tokio::test]
async fn cj_below_head_replay_preserves_original_start_attribution() {
    let c = Case::new(testkit::db().await).await;
    advance_cj_without_effect(&c.h, 2).await;
    let before = (c.image().await, c.head(c.h.cj).await);
    c.replay(JournalKind::Cj, c.h.cj, 1, stored(&c.h.start.command_id, 1))
        .await;
    assert!(c.clean().await, "exact launch replay must be inert");
    c.replay(
        JournalKind::Cj,
        c.h.cj,
        1,
        rejected(&Uuid::now_v7().to_string(), 1),
    )
    .await;
    assert_eq!((c.image().await, c.head(c.h.cj).await), before);
    assert!(
        !c.clean().await,
        "CJ replay below head lost the original target"
    );
}

#[tokio::test]
async fn sj_below_head_replay_preserves_claimed_target() {
    let c = Case::new(testkit::db().await).await;
    c.h.commit(
        JournalKind::Sj,
        c.sj,
        4,
        vec![c.diagnostic(), c.diagnostic()],
    )
    .await;
    let before = (c.image().await, c.head(c.sj).await);
    assert!(c.clean().await);
    c.replay(JournalKind::Sj, c.sj, 4, c.finish()).await;
    assert_eq!((c.image().await, c.head(c.sj).await), before);
    assert!(
        !c.clean().await,
        "SJ replay below head lost the claimed target"
    );
}

#[tokio::test]
async fn cj_late_completed_control_receipt_preserves_input_attribution() {
    let c = Case::new(testkit::db().await).await;
    let control = Uuid::now_v7();
    sqlx::query(
        "insert into commands (id,machine_id,conversation_id,execution_id,
                execution_generation,kind,payload,delivery_state,dispatch_attempt,target_command_id)
         values ($1,$2,$3,$4,1,'withdraw_input',jsonb_build_object(
                    'target_dispatch_attempt',1,'target_command_id',$5::uuid::text),'completed',1,$5)",
    )
    .bind(control)
    .bind(c.h.f.scope().machine)
    .bind(c.h.conversation)
    .bind(c.h.execution)
    .bind(c.input_id())
    .execute(&c.h.f.pool)
    .await
    .unwrap();
    c.cj_prefix(stored(&control.to_string(), 1), false).await;
    assert_eq!(
        c.evidence(c.input_id()).await,
        [(c.h.cj, 2, "control_receipt".into(), "noop".into(), false)]
    );
}

#[tokio::test]
async fn cj_gap_heals_with_contiguous_replay() {
    let c = Case::new(testkit::db().await).await;
    let missing = stored(&Uuid::now_v7().to_string(), 1);
    let tail = stored(&Uuid::now_v7().to_string(), 1);
    assert_eq!(
        c.h.submit(JournalKind::Cj, c.h.cj, 3, vec![tail.clone()])
            .await
            .unwrap(),
        IngestOutcome::Gap {
            committed_seq: 1,
            got_seq: 3
        }
    );
    assert_eq!(c.h.cursor(c.h.cj).await, Some(1));
    c.h.commit(JournalKind::Cj, c.h.cj, 2, vec![missing, tail])
        .await;
    assert!(c.clean().await);
}

#[tokio::test]
async fn exact_bounds_and_stored_are_independent() {
    let c = Case::new(testkit::db().await).await;
    let mut request = c.request();
    request.cj_through = 2;
    request.sj_through = Some(4);
    assert!(c.covered(request).await.is_none());
    c.h.commit(
        JournalKind::Cj,
        c.h.cj,
        2,
        vec![stored(&c.input.command_id, 1)],
    )
    .await;
    assert!(c.covered(request).await.is_none());
    assert!(!c.clean().await, "stored beyond the claimed CJ cut");
    c.h.commit(JournalKind::Sj, c.sj, 4, vec![c.diagnostic()])
        .await;
    assert_eq!(
        c.covered(request).await,
        Some(testkit::AppliedHistory {
            cj_head: 2,
            sj_head: 4,
            stored_seq: Some(2),
        })
    );
    request.sj_through = None;
    assert!(c.covered(request).await.is_some());
    request.issuance = Uuid::now_v7();
    assert!(c.covered(request).await.is_none());
    let mut request = c.request();
    request.cj_through = 2;
    request.sj = Uuid::now_v7();
    assert!(c.covered(request).await.is_none());
}

#[tokio::test]
async fn contained_named_limit_is_recorded_after_savepoint_rollback() {
    let c = Case::new(testkit::db().await).await;
    let ingest = Ingest::new(c.h.f.pool.clone());
    let digest = Sha256::digest(c.h.f.machine.token.as_bytes());
    let refusal = Body::LimitReached(pb::LimitReached {
        execution_id: c.h.execution.to_string(),
        provider: "synthetic-invalid-provider".into(),
        input_command_id: c.input.command_id.clone(),
        ..Default::default()
    });
    let result = canterlot_hub::grpc::Ingest::sj_records(
        &ingest,
        c.h.f.scope().machine,
        &digest,
        batch(c.sj, 4, vec![c.diagnostic(), refusal]),
    )
    .await
    .unwrap();
    assert_eq!(result.up_to_seq, 5);
    assert_eq!(
        c.evidence(c.input_id()).await,
        [(c.sj, 5, "named_limit".into(), "contained".into(), false)]
    );
    assert!(!c.clean().await);
    assert!(c.h.facts(&c.input).await.is_empty());
}

#[tokio::test]
async fn mixed_writer_hole_does_not_heal_from_new_tail() {
    let c = Case::new(testkit::db().await).await;
    sqlx::query("update journal_cursors set committed_seq=2 where journal_id=$1")
        .bind(c.h.cj)
        .execute(&c.h.f.pool)
        .await
        .unwrap();
    assert!(!c.clean().await);
    advance_cj_without_effect(&c.h, 3).await;
    assert!(!c.clean().await);
    let bounds: (i64, i64) = sqlx::query_as(
        "select native_screen_floor,native_screen_head from journal_cursors where journal_id=$1",
    )
    .bind(c.h.cj)
    .fetch_one(&c.h.f.pool)
    .await
    .unwrap();
    assert_eq!(bounds, (1, 1));
}

#[tokio::test]
async fn discarded_journal_replay_cannot_resurrect_history() {
    let c = Case::new(testkit::db().await).await;
    c.sj_prefix(c.finish(), false).await;
    c.h.commit(
        JournalKind::Sj,
        c.sj,
        6,
        vec![state(c.h.execution, "stopped"), closed(c.h.execution)],
    )
    .await;
    trash_reserved_chat(&c.h.f, c.h.conversation).await;
    purge_reserved_chat(&c.h.f, c.h.conversation).await;
    assert!(c.evidence(c.input_id()).await.is_empty());
    assert!(
        c.evidence(c.h.start.command_id.parse().unwrap())
            .await
            .is_empty()
    );
    c.replay(JournalKind::Sj, c.sj, 4, c.finish()).await;
    c.h.commit(
        JournalKind::Cj,
        c.h.cj,
        2,
        vec![stored(&c.input.command_id, 1)],
    )
    .await;
    assert!(c.evidence(c.input_id()).await.is_empty());
    assert!(!c.clean().await);
}

#[sqlx::test(migrations = false)]
async fn upgrade_does_not_certify_legacy_launch_facts(pool: PgPool) {
    use canterlot_hub::db::{MIGRATOR, SchemaNewer, schema_newer_than};
    use sqlx::migrate::Migrator;
    let old = Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= 235)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let h = History::new(pool, true).await;
    let sj = Uuid::now_v7();
    let machine = h.f.scope().machine;
    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq,execution_id)
         values($1,$2,'cj',1,null),($1,$3,'sj',3,$4)",
    )
    .bind(machine)
    .bind(h.cj)
    .bind(sj)
    .bind(h.execution)
    .execute(&h.f.pool)
    .await
    .unwrap();
    sqlx::query("update executions set state='running' where id=$1")
        .bind(h.execution)
        .execute(&h.f.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into go_native_journal_facts(command_id,fact,journal_id,seq)
         values($1,'stored',$2,1),($1,'opened',$3,1),($1,'starting',$3,2),($1,'running',$3,3)",
    )
    .bind(h.start.command_id.parse::<Uuid>().unwrap())
    .bind(h.cj)
    .bind(sj)
    .execute(&h.f.pool)
    .await
    .unwrap();
    let c = Case::issue(h, sj).await;
    let before = c.image().await;
    MIGRATOR.run(&c.h.f.pool).await.unwrap();
    assert_eq!(
        schema_newer_than(&c.h.f.pool, &old).await.unwrap(),
        Some(SchemaNewer {
            from: MIGRATOR.iter().last().unwrap().version,
            to: 235,
        })
    );
    assert!(c.h.established().await);
    assert!(!c.clean().await);
    advance_cj_without_effect(&c.h, 2).await;
    c.h.commit(JournalKind::Sj, sj, 4, vec![c.diagnostic()])
        .await;
    assert!(!c.clean().await);
    assert_eq!(c.image().await, before);
}

#[tokio::test]
async fn cj_conflicting_head_replay_without_original_fact() {
    let c = Case::new(testkit::db().await).await;
    let wrong = stored(&c.input.command_id, 2);
    c.h.commit(JournalKind::Cj, c.h.cj, 2, vec![wrong.clone()])
        .await;
    c.replay(JournalKind::Cj, c.h.cj, 2, wrong).await;
    assert_eq!(
        c.evidence(c.input_id()).await,
        [(c.h.cj, 2, "stored".into(), "ignored".into(), true),]
    );
    c.replay(
        JournalKind::Cj,
        c.h.cj,
        2,
        stored(&Uuid::now_v7().to_string(), 1),
    )
    .await;
    assert_eq!(
        c.evidence(c.input_id()).await,
        [
            (c.h.cj, 2, "stored".into(), "ignored".into(), true),
            (c.h.cj, 2, "stored".into(), "disputed".into(), false),
        ]
    );
    assert!(c.h.facts(&c.input).await.is_empty());
    assert!(!c.clean().await);
}

#[tokio::test]
async fn sj_pre_intent_prefix_remains_ignored_after_issuance() {
    let h = History::new(testkit::db().await, true).await;
    let sj = Uuid::now_v7();
    h.stored_start().await;
    h.commit(JournalKind::Sj, sj, 1, launch(h.execution)).await;
    let mut command = input(h.conversation, h.execution, &h.binding);
    input_body(&mut command).content = vec![text_block("synthetic message")];
    let operation = Uuid::now_v7();
    let issuance = Uuid::now_v7();
    h.prepare(&command, operation, false).await;
    let c = Case {
        h,
        input: command,
        sj,
        operation,
        issuance,
    };
    c.h.commit(JournalKind::Sj, sj, 4, vec![c.finish(), c.diagnostic()])
        .await;
    let f = &c.h.f;
    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        record_intent(
            f,
            &mut tx,
            approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap(),
            c.request().key,
            c.issuance
        )
        .await,
        Some(testkit::TransferIntentResult::Recorded)
    );
    tx.commit().await.unwrap();
    assert_eq!(
        c.evidence(c.input_id()).await,
        [(sj, 4, "finished".into(), "ignored".into(), false),]
    );
    assert!(!c.clean().await);
}

impl Case {
    async fn upload_numbered(
        &self,
        pool: &PgPool,
        kind: JournalKind,
        journal: Uuid,
        records: impl IntoIterator<Item = (u64, Body)>,
    ) -> u64 {
        use canterlot_hub::grpc::Ingest as _;

        let ingest = Ingest::new(pool.clone());
        let machine = self.h.f.scope().machine;
        let credential = Sha256::digest(self.h.f.machine.token.as_bytes());
        let records = pb::JournalRecords {
            journal_id: journal.to_string(),
            records: records
                .into_iter()
                .map(|(seq, body)| pb::JournalRecord {
                    seq,
                    body: Some(pb::RecordBody { body: Some(body) }),
                })
                .collect(),
        };
        match kind {
            JournalKind::Cj => ingest.cj_records(machine, &credential, records).await,
            JournalKind::Sj => ingest.sj_records(machine, &credential, records).await,
        }
        .unwrap()
        .up_to_seq
    }
}

#[tokio::test]
async fn cj_moving_head_screens_conflicting_input_claim() {
    let c = Case::new(testkit::db().await).await;
    let before = c.image().await;
    let tail = stored(&Uuid::now_v7().to_string(), 1);
    assert_eq!(
        c.upload_numbered(
            &c.h.f.pool,
            JournalKind::Cj,
            c.h.cj,
            [
                (2, stored(&Uuid::now_v7().to_string(), 1)),
                (3, tail.clone()),
                (2, stored(&c.input.command_id, 1)),
            ],
        )
        .await,
        3
    );
    c.assert_tail(c.h.cj, 3, tail).await;
    assert_eq!(c.image().await, before);
    assert!(c.h.facts(&c.input).await.is_empty());
    assert!(!c.clean().await, "CJ moving head lost the claimed target");
    assert_eq!(
        c.evidence(c.input_id()).await,
        [(c.h.cj, 2, "stored".into(), "disputed".into(), false)]
    );
}

#[tokio::test]
async fn cj_moving_head_screens_original_start() {
    let c = Case::new(testkit::db().await).await;
    let before = c.image().await;
    let tail = stored(&Uuid::now_v7().to_string(), 1);
    assert_eq!(
        c.upload_numbered(
            &c.h.f.pool,
            JournalKind::Cj,
            c.h.cj,
            [
                (2, tail.clone()),
                (1, rejected(&Uuid::now_v7().to_string(), 1))
            ],
        )
        .await,
        2
    );
    c.assert_tail(c.h.cj, 2, tail).await;
    assert_eq!(c.image().await, before);
    assert!(!c.clean().await, "CJ moving head lost the original Start");
    assert!(
        c.evidence(c.h.start.command_id.parse().unwrap())
            .await
            .contains(&(c.h.cj, 1, "stored".into(), "disputed".into(), false))
    );
}

// Один и тот же запрос читает курсоры разных журналов. Проверяем строку,
// на которой отстающий приём ждёт завершения транзакции победителя.
async fn blocked_cursor(
    observer: &mut sqlx::PgConnection,
    waiter: i32,
    winner: i32,
) -> Option<Uuid> {
    sqlx::query_scalar(
        "select c.journal_id from pg_stat_activity a
           join pg_locks l on l.pid=a.pid and l.locktype='tuple' and l.granted
                          and l.relation='journal_cursors'::regclass
           join journal_cursors c on c.ctid::text=format('(%s,%s)',l.page,l.tuple)
          where a.datname=current_database() and a.pid=$1
            and a.wait_event_type='Lock' and a.wait_event='transactionid'
            and pg_blocking_pids(a.pid)=array[$2]
            and a.query='select machine_id, kind, committed_seq, last_record_digest from journal_cursors where journal_id = $1 for update'",
    )
    .bind(waiter)
    .bind(winner)
    .fetch_optional(observer)
    .await
    .unwrap()
}

#[tokio::test]
async fn cj_moving_head_screens_after_concurrent_cursor_refresh() {
    const COMMAND_QUEUE: &str = "select q.conversation_id from queue_state q join commands c on c.conversation_id = q.conversation_id where c.id = $1 for update of q";
    let c = Case::new(testkit::db().await).await;
    let ordinary = Uuid::now_v7();
    sqlx::query(
        "insert into commands (id,machine_id,conversation_id,execution_id,execution_generation,
                               kind,payload,delivery_state,dispatch_attempt)
         values ($1,$2,$3,$4,1,'remove_worktree','{}','pending',1)",
    )
    .bind(ordinary)
    .bind(c.h.f.scope().machine)
    .bind(c.h.conversation)
    .bind(c.h.execution)
    .execute(&c.h.f.pool)
    .await
    .unwrap();
    let before = c.image().await;
    let pool = &c.h.f.pool;
    let conversation = c.h.conversation;
    let mut observer = pool.acquire().await.unwrap();
    let winner_pool = locks::dedicated_pool(pool, 1).await;
    let lagging_pool = locks::dedicated_pool(pool, 1).await;
    let winner_pid = locks::pid(&mut winner_pool.acquire().await.unwrap()).await;
    let lagging_pid = locks::pid(&mut lagging_pool.acquire().await.unwrap()).await;
    let mut contender = pool.acquire().await.unwrap();
    let contender_pid = locks::pid(&mut contender).await;
    let mut held = pool.begin().await.unwrap();
    let holder = locks::pid(&mut held).await;
    assert!(
        sqlx::query_scalar::<_, bool>(QUEUE_NOT_CLOSED)
            .bind(conversation)
            .fetch_one(&mut *held)
            .await
            .unwrap()
    );

    // Перед квитанцией за той же строкой может встать проектор. Тогда
    // прямой блокировщик приёма — другой ожидающий, а не держатель строки.
    let competing = sqlx::query_scalar::<_, bool>(QUEUE_NOT_CLOSED)
        .bind(conversation)
        .fetch_one(&mut *contender);
    tokio::pin!(competing);
    locks::wait_for_queue(
        &mut observer,
        contender_pid,
        holder,
        conversation,
        "contender",
        QUEUE_NOT_CLOSED,
        &mut competing,
    )
    .await
    .expect("contender must wait for the queue");

    let receipt = stored(&ordinary.to_string(), 1);
    let winner = c.upload_numbered(
        &winner_pool,
        JournalKind::Cj,
        c.h.cj,
        [(2, receipt.clone())],
    );
    tokio::pin!(winner);
    let queue = locks::wait_for_queue(
        &mut observer,
        winner_pid,
        holder,
        conversation,
        "cj_winner",
        COMMAND_QUEUE,
        &mut winner,
    )
    .await
    .expect("CJ winner must wait for the queue");
    assert!(
        !queue.blockers.contains(&holder),
        "expected an intervening waiter: {queue:?}"
    );
    let lagging = c.upload_numbered(
        &lagging_pool,
        JournalKind::Cj,
        c.h.cj,
        [
            (2, receipt.clone()),
            (1, rejected(&Uuid::now_v7().to_string(), 1)),
        ],
    );
    tokio::pin!(lagging);
    tokio::select! {
        biased;
        ack = &mut winner => panic!("CJ winner bypassed the held queue (ACK {ack})"),
        ack = &mut lagging => panic!("lagging CJ ingest bypassed the held cursor (ACK {ack})"),
        cursor = observe_backend(async || blocked_cursor(&mut observer, lagging_pid, winner_pid).await) => {
            assert_eq!(cursor, Some(c.h.cj), "lagging CJ {lagging_pid} must wait on the cursor behind {winner_pid}");
        }
    }
    assert_eq!(
        blocked_cursor(&mut observer, lagging_pid, holder).await,
        None
    );
    let still_waiting = locks::observe_issuance_queue(
        &mut observer,
        winner_pid,
        holder,
        conversation,
        COMMAND_QUEUE,
    )
    .await
    .unwrap();
    assert!(
        still_waiting.matched(),
        "winner left the queue: {still_waiting:?}"
    );
    held.commit().await.unwrap();
    let (open, winner_ack, lagging_ack) =
        timeout(WAIT, async { tokio::join!(competing, winner, lagging) })
            .await
            .expect("contender and both CJ uploads must finish after releasing the queue");
    assert!(open.unwrap());
    assert_eq!((winner_ack, lagging_ack), (2, 2));
    assert_eq!(
        c.h.ordinary_state(ordinary).await,
        ("stored_on_machine".into(), Some(123))
    );
    c.assert_tail(c.h.cj, 2, receipt).await;
    assert_eq!(c.image().await, before);
    assert!(
        !c.clean().await,
        "CJ cursor refresh lost the original Start"
    );
    assert!(
        c.evidence(c.h.start.command_id.parse().unwrap())
            .await
            .contains(&(c.h.cj, 1, "stored".into(), "disputed".into(), false))
    );
}

#[tokio::test]
async fn cj_moving_head_keeps_exact_and_unrelated_replays_clean() {
    let c = Case::new(testkit::db().await).await;
    let before = c.image().await;
    let tail = stored(&Uuid::now_v7().to_string(), 1);
    let unrelated = stored(&Uuid::now_v7().to_string(), 1);
    let start = c.h.start.command_id.parse().unwrap();
    let original = c.evidence(start).await;
    assert_eq!(
        c.upload_numbered(
            &c.h.f.pool,
            JournalKind::Cj,
            c.h.cj,
            [
                (2, unrelated.clone()),
                (3, tail.clone()),
                (3, tail.clone()),
                (1, stored(&c.h.start.command_id, 1)),
                (2, unrelated),
                (2, rejected(&Uuid::now_v7().to_string(), 1)),
            ],
        )
        .await,
        3
    );
    c.assert_tail(c.h.cj, 3, tail).await;
    assert_eq!(c.image().await, before);
    assert_eq!(c.evidence(start).await, original);
    assert!(c.evidence(c.input_id()).await.is_empty());
    assert!(c.clean().await);
}

#[tokio::test]
async fn sj_moving_head_screens_conflicting_input_claim() {
    let c = Case::new(testkit::db().await).await;
    let before = c.image().await;
    let tail = c.diagnostic();
    assert_eq!(
        c.upload_numbered(
            &c.h.f.pool,
            JournalKind::Sj,
            c.sj,
            [(4, c.diagnostic()), (5, tail.clone()), (4, c.finish())],
        )
        .await,
        5
    );
    c.assert_tail(c.sj, 5, tail).await;
    assert_eq!(c.image().await, before);
    assert!(c.h.facts(&c.input).await.is_empty());
    assert!(
        !c.clean().await,
        "SJ moving head must record the claimed target"
    );
    assert_eq!(
        c.evidence(c.input_id()).await,
        [(c.sj, 4, "finished".into(), "disputed".into(), false)]
    );
}
