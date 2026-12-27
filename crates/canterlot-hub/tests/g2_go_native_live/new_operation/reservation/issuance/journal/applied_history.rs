use super::*;
use prost::Message;

struct Case {
    h: History,
    input: pb::Command,
    sj: Uuid,
}

impl Case {
    async fn new(pool: PgPool) -> Self {
        let h = History::new(pool, true).await;
        let sj = Uuid::now_v7();
        h.stored_start().await;
        h.commit(JournalKind::Sj, sj, 1, launch(h.execution)).await;
        assert!(h.established().await);
        let input = h.paid(false).await;
        Self { h, input, sj }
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

    // До появления сплошной проверки доступна только проекция применённых фактов.
    async fn clean(&self) -> bool {
        let progresses: bool = sqlx::query_scalar(
            "select exists(select 1 from go_native_input_facts where command_id=$1)",
        )
        .bind(self.input_id())
        .fetch_one(&self.h.f.pool)
        .await
        .unwrap();
        self.h.established().await && !progresses && self.h.facts(&self.input).await.is_empty()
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
