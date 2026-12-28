use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    ApprovalError, Preview, load_approval_by_request, load_generation, lock_machine_in_tx,
    validate_live_preview,
};
use crate::{go_usage, session::Registry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelegationState {
    pub revision: i64,
    pub grant_id: Option<Uuid>,
}

/// Прочитать ревизию и разрешение точного одобрения для решения владельца.
#[cfg_attr(not(any(test, feature = "testkit")), allow(dead_code))]
pub async fn read_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    approval_id: Uuid,
) -> Result<Option<DelegationState>, ApprovalError> {
    let row: Option<(i64, Option<Uuid>)> = sqlx::query_as(
        "select delegation_revision, case when state='active' then delegation_grant_id end
           from go_native_owner_approvals where owner_id=$1 and request_id=$2",
    )
    .bind(owner)
    .bind(approval_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|(revision, grant_id)| DelegationState { revision, grant_id }))
}

/// Доверенный запрос владельца. Ревизия берётся при чтении решения,
/// до подтверждения изменения владельцем.
pub struct DelegationChange {
    pub owner: Uuid,
    pub approval_id: Uuid,
    pub expected_revision: i64,
}

#[cfg_attr(not(any(test, feature = "testkit")), allow(dead_code))]
pub async fn grant_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    preview: &Preview,
    change: DelegationChange,
) -> Result<Option<DelegationState>, ApprovalError> {
    change_in_tx(tx, change, Some((registry, preview))).await
}

#[cfg_attr(not(any(test, feature = "testkit")), allow(dead_code))]
pub async fn revoke_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    change: DelegationChange,
) -> Result<Option<DelegationState>, ApprovalError> {
    change_in_tx(tx, change, None).await
}

async fn change_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    change: DelegationChange,
    enable: Option<(&Registry, &Preview)>,
) -> Result<Option<DelegationState>, ApprovalError> {
    if change.owner.is_nil() || change.approval_id.is_nil() || change.expected_revision < 0 {
        return Ok(None);
    }
    let isolation: String = sqlx::query_scalar("show transaction_isolation")
        .fetch_one(&mut **tx)
        .await?;
    if isolation != "read committed" {
        return Ok(None);
    }
    crate::conversations::lock_owner(tx, change.owner).await?;
    let Some(approval) = load_approval_by_request(tx, change.approval_id)
        .await?
        .filter(|row| row.owner_id == change.owner)
    else {
        return Ok(None);
    };
    if !lock_machine_in_tx(tx, change.owner, approval.machine_id).await? {
        return Ok(None);
    }
    go_usage::legacy_drain::lock_owner_in_tx(tx, change.owner).await?;
    if let Some((registry, preview)) = enable {
        let pair = &preview.binding;
        if !pair.validate() || !approval.matches_live_binding(pair) {
            return Ok(None);
        }
        let current = load_generation(
            tx,
            change.owner,
            pair.machine,
            &pair.harness,
            &pair.profile_name,
            true,
        )
        .await?;
        if !current
            .is_some_and(|row| row.generation == pair.pair_generation && row.matches_binding(pair))
        {
            return Ok(None);
        }
        go_usage::lock_poll_pair_in_tx(tx, change.owner, &pair.pins.usage_source).await?;
        if !validate_live_preview(tx, registry, pair).await? {
            return Ok(None);
        }
    }
    let grant_id = enable.map(|_| Uuid::now_v7());
    let revision: Option<i64> = sqlx::query_scalar(
        "update go_native_owner_approvals
            set delegation_revision=delegation_revision+1, delegation_grant_id=$3
          where request_id=$1 and delegation_revision=$2
            and ($3::uuid is null or (state='active' and delegation_grant_id is null))
          returning delegation_revision",
    )
    .bind(change.approval_id)
    .bind(change.expected_revision)
    .bind(grant_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(revision.map(|revision| DelegationState { revision, grant_id }))
}

/// Полномочия явного действия. Идентификаторы берутся из
/// аутентифицированного запроса владельца или контекста чата отправителя MCP.
/// Доступ отправителя к цели проверяет вызывающий до этого вызова.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationAuthority {
    Schedule {
        owner: Uuid,
        run: Uuid,
        grant_id: Option<Uuid>,
    },
    DirectOwner {
        owner: Uuid,
    },
    DirectDelegate {
        owner: Uuid,
        sender: Uuid,
        grant_id: Uuid,
    },
}

impl OperationAuthority {
    pub(super) fn origin(self) -> &'static str {
        match self {
            Self::Schedule { .. } => "schedule",
            _ => "direct",
        }
    }

    /// Вместе с полномочиями проверяем горизонт прогноза. У расписания он
    /// закреплён за одобренной задачей и одинаков до резерва и при выдаче.
    pub(super) async fn authorized_minutes_in_tx(
        self,
        tx: &mut Transaction<'_, Postgres>,
        owner: Uuid,
        approval_id: Uuid,
        kind: &str,
        key: super::reservation::OperationKey<'_>,
        input: Option<Uuid>,
    ) -> Result<Option<i64>, sqlx::Error> {
        use crate::session_tools::routing::DEFAULT_EXPECTED_MINUTES;
        let allowed = match self {
            Self::Schedule {
                owner: actor,
                run,
                grant_id,
            } => {
                if actor != owner
                    || run.is_nil()
                    || !matches!(kind, "go_native_start" | "go_native_input")
                {
                    return Ok(None);
                }
                return sqlx::query_scalar(
                    "select (s.go_native_choice->>'expected_minutes')::bigint from schedule_runs r
                       join schedules s on s.id=r.schedule_id and s.owner_id=r.owner_id
                       join go_native_owner_approvals a on a.owner_id=s.owner_id and a.request_id=$3
                       where r.id=$1 and r.owner_id=$2 and r.claimed_revision=s.revision
                         and (s.enabled or r.manual) and a.state='active'
                         and s.agent_origin=($4::uuid is not null)
                         and ((s.go_intent='explicit' and s.go_native_choice->>'approval'=a.request_id::text
                               and s.go_native_choice->>'grant' is not distinct from ($4::uuid)::text)
                           or (s.go_intent='native_auto' and exists(
                               select 1 from jsonb_array_elements(s.go_native_choice->'choices') m
                                where m->'choice'->>'approval'=a.request_id::text
                                  and m->'choice'->>'grant' is not distinct from ($4::uuid)::text
                                  and m->>'consent' = (case when s.agent_origin then a.delegate_auto_grant_id
                                                           else a.owner_auto_grant_id end)::text)))
                         and ($4 is null or a.delegation_grant_id=$4)
                         and (($5='go_native_start' and r.id=$6 and
                                 (r.state in ('claimed','prechecking') or (r.state='started' and r.session_id=$7)))
                            or ($5='go_native_input' and r.state='started' and r.session_id=$7 and r.input_id=$8))",
                )
                .bind(run)
                .bind(owner)
                .bind(approval_id)
                .bind(grant_id)
                .bind(kind)
                .bind(key.operation_id)
                .bind(key.conversation)
                .bind(input)
                .fetch_optional(&mut **tx)
                .await;
            }
            Self::DirectOwner { owner: actor } => actor == owner,
            Self::DirectDelegate {
                owner: actor,
                sender,
                grant_id,
            } => {
                if actor != owner
                    || sender.is_nil()
                    || grant_id.is_nil()
                    || kind == "go_native_compact"
                {
                    return Ok(None);
                }
                sqlx::query_scalar(
                    "select exists(select 1 from go_native_owner_approvals
                      where request_id=$1 and owner_id=$2 and state='active' and delegation_grant_id=$3)",
                )
                .bind(approval_id)
                .bind(owner)
                .bind(grant_id)
                .fetch_one(&mut **tx)
                .await?
            }
        };
        Ok(allowed.then_some(DEFAULT_EXPECTED_MINUTES))
    }

    pub(super) fn columns(self) -> (&'static str, Uuid, Option<Uuid>) {
        match self {
            Self::Schedule { run, grant_id, .. } => (
                if grant_id.is_some() {
                    "delegate"
                } else {
                    "owner"
                },
                run,
                grant_id,
            ),
            Self::DirectOwner { owner } => ("owner", owner, None),
            Self::DirectDelegate {
                sender, grant_id, ..
            } => ("delegate", sender, Some(grant_id)),
        }
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct StoredAuthority {
    authority_actor: Option<String>,
    authority_initiator: Option<Uuid>,
    authority_origin: Option<String>,
    authority_selection: Option<String>,
    authority_grant_id: Option<Uuid>,
    pub(super) auto_selection: Option<sqlx::types::Json<super::auto::Pin>>,
}

impl StoredAuthority {
    pub(super) fn for_owner(&self, owner: Uuid) -> Option<OperationAuthority> {
        if self.authority_selection.as_deref()
            != Some(if self.auto_selection.is_some() {
                "auto"
            } else {
                "explicit"
            })
        {
            return None;
        }
        if self.authority_origin.as_deref() == Some("schedule") {
            let authority = OperationAuthority::Schedule {
                owner,
                run: self.authority_initiator?,
                grant_id: self.authority_grant_id,
            };
            return (self.authority_actor.as_deref() == Some(authority.columns().0))
                .then_some(authority);
        }
        if self.authority_origin.as_deref() != Some("direct") {
            return None;
        }
        match (
            self.authority_actor.as_deref(),
            self.authority_initiator?,
            self.authority_grant_id,
        ) {
            (Some("owner"), actor, None) if actor == owner => {
                Some(OperationAuthority::DirectOwner { owner })
            }
            (Some("delegate"), sender, Some(grant_id)) => {
                Some(OperationAuthority::DirectDelegate {
                    owner,
                    sender,
                    grant_id,
                })
            }
            _ => None,
        }
    }
}

pub(super) async fn load_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    command_id: Uuid,
) -> Result<Option<StoredAuthority>, sqlx::Error> {
    sqlx::query_as(
        "select authority_actor,authority_initiator,authority_origin,
                authority_selection,authority_grant_id,provenance->'auto_selection' as auto_selection
           from go_native_reservations where command_id=$1",
    )
    .bind(command_id)
    .fetch_optional(&mut **tx)
    .await
}

#[derive(Default, sqlx::FromRow)]
pub(super) struct AutoGrants {
    pub auto_revision: i64,
    pub delegation_revision: i64,
    pub owner_auto_grant_id: Option<Uuid>,
    pub delegate_auto_grant_id: Option<Uuid>,
    pub delegation_grant_id: Option<Uuid>,
}

pub(super) async fn auto_grants(
    conn: &mut sqlx::PgConnection,
    owner: Uuid,
    approval: Uuid,
) -> Result<Option<AutoGrants>, sqlx::Error> {
    sqlx::query_as(
        "select auto_revision,delegation_revision,owner_auto_grant_id,delegate_auto_grant_id,delegation_grant_id
           from go_native_owner_approvals where owner_id=$1 and request_id=$2 and state='active'",
    )
    .bind(owner)
    .bind(approval)
    .fetch_optional(conn)
    .await
}
