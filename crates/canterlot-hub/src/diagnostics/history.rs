//! Курсор пакета и сам факт фиксируются вместе. Все писатели области
//! сначала захватывают строку машины, как при замене управляющего потока.

use crate::session::{Registry, ReportLink};
use canterlot_proto::worker::v1::{DiagnosticAck, DiagnosticBatch, DiagnosticCode};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

// Смена процесса означает потерю наблюдения, а не наблюдавшийся обрыв.
static OBSERVER: std::sync::LazyLock<Uuid> = std::sync::LazyLock::new(Uuid::now_v7);

#[derive(Clone)]
pub struct Source {
    pub(crate) machine: Uuid,
    pub(crate) restore: Uuid,
    pub(crate) journal: Uuid,
    pub connection: Uuid,
    pub credential: Vec<u8>,
    pub(crate) live: Option<(Registry, ReportLink)>,
}

impl Source {
    #[cfg(feature = "testkit")]
    pub fn fixture(
        machine: Uuid,
        restore: Uuid,
        journal: Uuid,
        connection: Uuid,
        credential: Vec<u8>,
    ) -> Self {
        Self {
            machine,
            restore,
            journal,
            connection,
            credential,
            live: None,
        }
    }
    #[cfg(feature = "testkit")]
    pub fn replacement(&self) -> Self {
        Self {
            connection: Uuid::now_v7(),
            ..self.clone()
        }
    }

    fn current(&self) -> Result<(), sqlx::Error> {
        if self
            .live
            .as_ref()
            .is_some_and(|(r, link)| !r.report_link_is_current(self.machine, *link))
        {
            return Err(sqlx::Error::RowNotFound);
        }
        Ok(())
    }

    async fn authority(&self, conn: &mut PgConnection) -> Result<Uuid, sqlx::Error> {
        sqlx::query(
            "select m.id from machines m join installation i on m.owner_id=i.owner_id
            where m.id=$1 and m.cj_journal_id=$2 and i.restore_generation=$3
            for no key update of m for share of i",
        )
        .bind(self.machine)
        .bind(self.journal)
        .bind(self.restore)
        .fetch_one(&mut *conn)
        .await?;
        self.current()?;
        sqlx::query_scalar(
            "select diagnostic_authority from machine_credentials
            where machine_id=$1 and token_sha256=$2 and revoked_at is null for share",
        )
        .bind(self.machine)
        .bind(&self.credential)
        .fetch_one(conn)
        .await
    }

    pub async fn open(&self, pool: &PgPool) -> Result<(), sqlx::Error> {
        let mut tx = crate::db::begin(pool).await?;
        let authority = self.authority(&mut tx).await?;
        sqlx::query(
            "update diagnostic_episodes set
            closed_at=case when observer=$2 then clock_timestamp() end,
            close_reason=case when observer=$2 then 'connection_replaced' end,
            coverage_lost_at=case when observer<>$2 then clock_timestamp() end
            where machine_id=$1 and closed_at is null and coverage_lost_at is null",
        )
        .bind(self.machine)
        .bind(*OBSERVER)
        .execute(&mut *tx)
        .await?;
        sqlx::query("insert into diagnostic_episodes(machine_id,connection_id,journal_id,restore_generation,authority,observer)
             values($1,$2,$3,$4,$5,$6)")
            .bind(self.machine).bind(self.connection).bind(self.journal).bind(self.restore).bind(authority).bind(*OBSERVER)
            .execute(&mut *tx).await?;
        prune(&mut tx, self.machine).await?;
        self.current()?;
        tx.commit().await
    }

    pub async fn close(&self, pool: &PgPool, reason: &str) -> Result<(), sqlx::Error> {
        let reason = match reason {
            "resource_exhausted"
            | "credential_revoked"
            | "deadline_exceeded"
            | "invalid_argument"
            | "failed_precondition"
            | "permission_denied"
            | "internal"
            | "cancelled"
            | "unavailable"
            | "transport_error"
            | "session_cancelled"
            | "stream_end"
            | "command_stored_timeout"
            | "connection_replaced" => reason,
            _ => "unknown_reason",
        };
        let mut tx = crate::db::begin(pool).await?;
        lock(&mut tx, self.machine).await?;
        sqlx::query("update diagnostic_episodes set closed_at=clock_timestamp(),close_reason=$3
            where machine_id=$1 and connection_id=$2 and closed_at is null and coverage_lost_at is null and restore_generation=$4 and journal_id=$5")
            .bind(self.machine).bind(self.connection).bind(reason).bind(self.restore).bind(self.journal)
            .execute(&mut *tx).await?;
        prune(&mut tx, self.machine).await?;
        tx.commit().await
    }

    pub async fn ingest(
        &self,
        pool: &PgPool,
        batch: &DiagnosticBatch,
    ) -> Result<DiagnosticAck, sqlx::Error> {
        let seq = i64::try_from(batch.seq)
            .ok()
            .filter(|n| *n > 0)
            .ok_or(sqlx::Error::RowNotFound)?;
        if batch.connection_id != self.connection.to_string()
            || prost::Message::encoded_len(batch) > canterlot_proto::diagnostics::MAX_BATCH_BYTES
        {
            return Err(sqlx::Error::RowNotFound);
        }
        let mut tx = crate::db::begin(pool).await?;
        let authority = self.authority(&mut tx).await?;
        sqlx::query(
            "select connection_id from diagnostic_episodes where machine_id=$1 and connection_id=$2
            and journal_id=$3 and restore_generation=$4 and authority=$5 and closed_at is null and coverage_lost_at is null",
        )
        .bind(self.machine)
        .bind(self.connection)
        .bind(self.journal)
        .bind(self.restore)
        .bind(authority)
        .fetch_one(&mut *tx)
        .await?;
        let cursor: Option<(i64, bool)> = sqlx::query_as(
            "select seq,accepted from diagnostic_cursors
            where machine_id=$1 and restore_generation=$2 and journal_id=$3",
        )
        .bind(self.machine)
        .bind(self.restore)
        .bind(self.journal)
        .fetch_optional(&mut *tx)
        .await?;
        let (last, prior) = cursor.unwrap_or_default();
        let accepted = if last == seq {
            prior
        } else {
            if seq - 1 != last {
                return Err(sqlx::Error::RowNotFound);
            }
            let origin = Uuid::parse_str(&batch.origin)
                .ok()
                .filter(|id| !id.is_nil() && id.to_string() == batch.origin);
            let known:Option<bool>=sqlx::query_scalar("select coalesce(closed_at,coverage_lost_at) is not null from diagnostic_episodes
                where machine_id=$1 and connection_id=$2 and journal_id=$3 and restore_generation=$4 and authority=$5
                and coalesce(closed_at,coverage_lost_at,now())>now()-interval '7 days'")
                .bind(self.machine).bind(origin).bind(self.journal).bind(self.restore).bind(authority)
                .fetch_optional(&mut *tx).await?;
            let code = match batch.code() {
                DiagnosticCode::Connected => "connected",
                DiagnosticCode::JournalWithheld => "journal_withheld",
                DiagnosticCode::JournalRefused => "journal_refused",
                DiagnosticCode::Gap => "gap",
                DiagnosticCode::Unspecified => "",
            };
            let accepted = known.is_some() && !code.is_empty() && batch.count > 0;
            // Отказ окончательный: воркер уберёт из очереди весь агрегат.
            // У специальной отметки пробела нет собственного наблюдения.
            let lost = i64::from(batch.lost)
                + if accepted || batch.code() == DiagnosticCode::Gap {
                    0
                } else {
                    i64::from(batch.count.max(1))
                };
            sqlx::query("insert into diagnostic_cursors(machine_id,restore_generation,journal_id,seq,accepted,lost)
                values($1,$2,$3,$4,$5,$6) on conflict(machine_id,restore_generation,journal_id) do update
                set seq=excluded.seq,accepted=excluded.accepted,lost=diagnostic_cursors.lost+excluded.lost")
                .bind(self.machine).bind(self.restore).bind(self.journal).bind(seq).bind(accepted).bind(lost)
                .execute(&mut *tx).await?;
            if accepted {
                sqlx::query("insert into diagnostic_facts(machine_id,restore_generation,connection_id,code,occurrences,observed_at_ms,late)
                    values($1,$2,$3,$4,$5,$6,$7)")
                    .bind(self.machine).bind(self.restore).bind(origin).bind(code).bind(i64::from(batch.count))
                    .bind(i64::try_from(batch.observed_at_ms).ok().filter(|ms|*ms>0)).bind(known)
                    .execute(&mut *tx).await?;
            }
            prune(&mut tx, self.machine).await?;
            accepted
        };
        self.current()?;
        tx.commit().await?;
        Ok(DiagnosticAck {
            connection_id: self.connection.to_string(),
            seq: batch.seq,
            accepted,
        })
    }
}

async fn lock(conn: &mut PgConnection, machine: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("select id from machines where id=$1 for no key update")
        .bind(machine)
        .fetch_one(conn)
        .await?;
    Ok(())
}

pub async fn record_watch(conn: &mut PgConnection, machine: Uuid) -> Result<(), sqlx::Error> {
    lock(conn, machine).await?;
    sqlx::query(
        "insert into diagnostic_facts(machine_id,code,restore_generation)
        values($1,'watch_observed',(select restore_generation from installation))",
    )
    .bind(machine)
    .execute(&mut *conn)
    .await?;
    prune(conn, machine).await
}

async fn prune(conn: &mut PgConnection, machine: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("delete from diagnostic_facts where machine_id=$1 and
        (received_at<=now()-interval '7 days' or id in
        (select id from diagnostic_facts where machine_id=$1 order by received_at desc,id offset 2000))")
        .bind(machine).execute(&mut *conn).await?;
    sqlx::query("delete from diagnostic_episodes where machine_id=$1 and
        (coalesce(closed_at,coverage_lost_at)<=now()-interval '7 days' or connection_id in
        (select connection_id from diagnostic_episodes where machine_id=$1 and coalesce(closed_at,coverage_lost_at) is not null
         order by coalesce(closed_at,coverage_lost_at) desc,connection_id offset 2000))")
        .bind(machine).execute(conn).await?;
    Ok(())
}

pub(crate) async fn sweep(pool: &PgPool, registry: &Registry) -> Result<(), sqlx::Error> {
    let machines: Vec<Uuid> = sqlx::query_scalar(
        "select machine_id from diagnostic_facts where received_at<=now()-interval '7 days'
        union select machine_id from diagnostic_episodes where coalesce(closed_at,coverage_lost_at)<=now()-interval '7 days'
        or (closed_at is null and coverage_lost_at is null)",
    )
    .fetch_all(pool)
    .await?;
    for machine in machines {
        let mut tx = crate::db::begin(pool).await?;
        lock(&mut tx, machine).await?;
        // Если отложенная запись закрытия не прошла, точной причины уже нет.
        sqlx::query("update diagnostic_episodes set coverage_lost_at=clock_timestamp()
            where machine_id=$1 and closed_at is null and coverage_lost_at is null
            and (observer<>$2 or (connection_id is distinct from $3 and opened_at<now()-interval '1 minute'))")
            .bind(machine).bind(*OBSERVER).bind(registry.connection_id(machine)).execute(&mut *tx).await?;
        prune(&mut tx, machine).await?;
        tx.commit().await?;
    }
    Ok(())
}
