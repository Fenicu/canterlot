use super::*;
use crate::go_native_approval::{
    Scope,
    journal::applied_history::AppliedHistory,
    lifecycle::{
        NativeInputError,
        grant::observation_history::{
            HistoryDecision, ObservationCuts, fenced_history_in_tx, lock_original_scope,
        },
    },
};
use sqlx::{Postgres, Transaction};

/// Запись остаётся исторической после смены живой области или появления
/// противоречия. Текущая проверка не даёт разрешения на выдачу.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputObservationCurrency {
    Missing,
    Historical,
    Current,
}

/// Устойчивый результат одной сверки и исходная живая область для проверки.
/// Поля нельзя восстановить из предварительного ответа или строки БД.
pub struct RecordedInputObservation {
    plan: Arc<Plan>,
    registry: Registry,
    pool: PgPool,
    fence: AuthenticatedFence,
    applied: AppliedHistory,
}

struct AuthenticatedFence {
    id: Uuid,
    receipt: Receipt,
    cj_through: i64,
    sj_through: Option<i64>,
    frame_observed: Option<bool>,
}

impl AuthenticatedFence {
    fn from_reply(
        plan: &Plan,
        sent: GrantFence,
        disposition: Disposition,
        reply: Reply,
    ) -> Option<Self> {
        // Исходный образ у воркера появляется только после попытки выдачи.
        if sent != GrantFence::Attempted
            || plan.validator.control_reply(&reply) != Some(disposition)
        {
            return None;
        }
        let receipt = Receipt::try_from(reply.receipt).ok()?;
        match (disposition, receipt) {
            (Disposition::PreIpc, Receipt::Absent | Receipt::Pending)
            | (Disposition::Prevented, Receipt::ExactHandoff) => {}
            _ => return None,
        }
        let id = reply.observation.as_ref()?.observation_id.parse().ok()?;
        let cj_through = i64::try_from(reply.cj.as_ref()?.last_seq).ok()?;
        let (sj_through, frame_observed) = if receipt == Receipt::ExactHandoff {
            let sj = reply.sj.as_ref()?;
            (
                Some(i64::try_from(sj.through_seq?).ok()?),
                Some(sj.frame_observed?),
            )
        } else {
            (None, None)
        };
        Some(Self {
            id,
            receipt,
            cj_through,
            sj_through,
            frame_observed,
        })
    }

    fn cuts(&self, plan: &Plan) -> ObservationCuts {
        ObservationCuts {
            cj: self.cj_through.unsigned_abs(),
            sj_minimum: plan.sj.last_seq,
            sj: self.sj_through.map(i64::unsigned_abs),
            stored: self.receipt != Receipt::Absent,
        }
    }

    async fn insert(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        issuance: Uuid,
        applied: &AppliedHistory,
    ) -> Result<bool, sqlx::Error> {
        let receipt = match self.receipt {
            Receipt::Absent => "absent",
            Receipt::Pending => "pending",
            Receipt::ExactHandoff => "exact_handoff",
            Receipt::Unspecified => unreachable!("authenticated fence"),
        };
        let row = sqlx::query(
            "insert into go_native_input_observations
                (issuance_id,observation_id,receipt,cj_through,sj_through,frame_observed,
                 cj_head,sj_head,stored_seq)
             values($1,$2,$3,$4,$5,$6,$7,$8,$9) on conflict do nothing",
        )
        .bind(issuance)
        .bind(self.id)
        .bind(receipt)
        .bind(self.cj_through)
        .bind(self.sj_through)
        .bind(self.frame_observed)
        .bind(applied.cj_head)
        .bind(applied.sj_head)
        .bind(applied.stored_seq)
        .execute(&mut **tx)
        .await?;
        Ok(row.rows_affected() == 1)
    }
}

async fn begin(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = crate::db::begin_with(pool, "begin isolation level read committed").await?;
    for setting in [
        "set local lock_timeout = '300ms'",
        "set local statement_timeout = '800ms'",
    ] {
        sqlx::query(setting).execute(&mut *tx).await?;
    }
    Ok(tx)
}

fn lock_busy(error: &NativeInputError) -> bool {
    matches!(error, NativeInputError::Db(sqlx::Error::Database(db))
        if db.code().as_deref() == Some("55P03"))
}

fn scope(plan: &Plan) -> Scope {
    let binding = plan.binding.scope;
    Scope {
        owner: binding.owner,
        machine: binding.machine,
        control: binding.connection,
        restore: binding.restore,
    }
}

impl Guard {
    fn still_waiting(&self) -> bool {
        let mut entries = self.registry.entries.lock().expect("session registry lock");
        entries
            .get_mut(&self.plan.binding.scope.machine)
            .and_then(|entry| self.current(entry))
            .is_some_and(|waiter| waiter.sent && waiter.reply.is_none())
    }
}

async fn check(
    tx: &mut Transaction<'_, Postgres>,
    plan: &Plan,
    registry: &Registry,
    fence: &AuthenticatedFence,
    still_live: impl Fn() -> bool,
) -> Result<HistoryDecision, NativeInputError> {
    let scope = scope(plan);
    let Some(credential) = registry.control_credential_for_incarnation(
        scope.machine,
        scope.control,
        plan.binding.scope.incarnation,
    ) else {
        return Ok(HistoryDecision::Refused);
    };
    if !lock_original_scope(tx, plan.binding.scope, &credential).await? || !still_live() {
        return Ok(HistoryDecision::Refused);
    }
    let Some(control) = ExecutionControl::capture(registry, scope) else {
        return Ok(HistoryDecision::Refused);
    };
    fenced_history_in_tx(tx, control, &plan.binding, plan.probe, fence.cuts(plan)).await
}

impl PendingInputObservation {
    /// Сигнал тесту после чтения отстающего префикса и снятия замков.
    #[cfg(feature = "fault-injection")]
    pub fn test_backlog_signal(&self) -> Arc<Notify> {
        self.backlog.clone()
    }

    /// Завершить исходное ожидание и зафиксировать проверенный результат.
    /// Потеря ответа, истечение срока или отказ навсегда расходуют ожидание.
    pub async fn wait_and_record(
        self,
    ) -> Result<Option<RecordedInputObservation>, NativeInputError> {
        let Self {
            guard,
            fence,
            reply,
            pool,
            #[cfg(feature = "fault-injection")]
            backlog,
            ..
        } = self;
        let plan = &guard.plan;
        let Ok(Ok((disposition, reply))) = timeout_at(plan.deadline, reply).await else {
            return Ok(None);
        };
        let Some(fence) = AuthenticatedFence::from_reply(plan, fence, disposition, reply) else {
            return Ok(None);
        };

        let mut backoff = Duration::from_millis(25);
        while guard.still_waiting() {
            let opened = timeout_at(plan.deadline, begin(&pool)).await;
            let Ok(tx) = opened else { return Ok(None) };
            let mut tx = tx?;
            let decision = timeout_at(
                plan.deadline,
                check(&mut tx, plan, &guard.registry, &fence, || {
                    guard.still_waiting()
                }),
            )
            .await;
            let Ok(decision) = decision else {
                tx.rollback().await?;
                return Ok(None);
            };
            match decision {
                Ok(HistoryDecision::Covered(applied)) => {
                    if !guard.still_waiting()
                        || !fence
                            .insert(&mut tx, plan.probe.issuance_id, &applied)
                            .await?
                        || !guard.still_waiting()
                    {
                        tx.rollback().await?;
                        return Ok(None);
                    }
                    // Эта проверка реестра завершает решение под замками БД.
                    // Последующий обрыв потока оставляет только историю.
                    tx.commit().await?;
                    return Ok(Some(RecordedInputObservation {
                        plan: plan.clone(),
                        registry: guard.registry.clone(),
                        pool,
                        fence,
                        applied,
                    }));
                }
                Ok(HistoryDecision::Refused) => {
                    tx.rollback().await?;
                    return Ok(None);
                }
                Ok(HistoryDecision::Backlog) => {
                    tx.rollback().await?;
                    #[cfg(feature = "fault-injection")]
                    backlog.notify_one();
                }
                Err(error) if lock_busy(&error) => tx.rollback().await?,
                Err(error) => {
                    tx.rollback().await?;
                    return Err(error);
                }
            }
            // Следующая транзакция увидит только действительно применённый
            // префикс. Задержка никогда не считается доказательством.
            let now = Instant::now();
            tokio::time::sleep_until((now + backoff).min(plan.deadline)).await;
            backoff = (backoff * 2).min(Duration::from_millis(200));
        }
        Ok(None)
    }
}

impl RecordedInputObservation {
    pub fn issuance_id(&self) -> Uuid {
        self.plan.probe.issuance_id
    }

    pub fn observation_id(&self) -> Uuid {
        self.fence.id
    }

    fn live(&self) -> bool {
        let mut entries = self.registry.entries.lock().expect("session registry lock");
        entries
            .get_mut(&self.plan.binding.scope.machine)
            .is_some_and(|entry| self.plan.current_scope(&self.registry, entry))
    }

    /// Повторное чтение с теми же замками и проверкой обеих текущих голов.
    /// Current действительно только в момент проверки. Для действия,
    /// меняющего состояние, нужна новая атомарная проверка в его транзакции.
    pub async fn revalidate(&self) -> Result<InputObservationCurrency, NativeInputError> {
        let mut tx = begin(&self.pool).await?;
        let decision = if self.live() {
            check(&mut tx, &self.plan, &self.registry, &self.fence, || {
                self.live()
            })
            .await
        } else {
            Ok(HistoryDecision::Refused)
        };
        match decision {
            Ok(HistoryDecision::Covered(history)) => {
                let current = history.cj_head >= self.applied.cj_head
                    && history.sj_head >= self.applied.sj_head
                    && history.stored_seq == self.applied.stored_seq
                    && self.live();
                if current && self.exists(&mut tx).await? && self.live() {
                    tx.rollback().await?;
                    return Ok(InputObservationCurrency::Current);
                }
            }
            Ok(_) => {}
            Err(error) if lock_busy(&error) => {}
            Err(error) => {
                tx.rollback().await?;
                return Err(error);
            }
        }
        tx.rollback().await?;
        let mut conn = self.pool.acquire().await?;
        Ok(if self.exists(&mut conn).await? {
            InputObservationCurrency::Historical
        } else {
            InputObservationCurrency::Missing
        })
    }

    async fn exists(&self, conn: &mut sqlx::PgConnection) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "select exists(select 1 from go_native_input_observations
                             where issuance_id=$1 and observation_id=$2)",
        )
        .bind(self.issuance_id())
        .bind(self.observation_id())
        .fetch_one(conn)
        .await
    }
}
