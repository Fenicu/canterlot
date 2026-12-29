//! Только откат неиспользованной пары до 0215. Свидетельство старого
//! опросчика не доказывает ни вид опроса, ни право запуска.
use super::*;
use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use prost::Message;

pub(super) async fn lock_before_pair(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
) -> Result<(), GoSourcesError> {
    if !crate::go_native_approval::lock_machine_in_tx(conn, owner, machine).await? {
        return Err(GoSourcesError::Invalid("polling_machine"));
    }
    go_usage::legacy_drain::lock_owner_in_tx(conn, owner).await?;
    sqlx::query(
        "select generation from go_native_pair_generations
         where owner_id=$1 and machine_id=$2
         order by harness, profile_name for update",
    )
    .bind(owner)
    .bind(machine)
    .execute(conn)
    .await?;
    Ok(())
}

async fn prior_work(
    conn: &mut PgConnection,
    sample: &go_usage::PublishedSnapshot,
) -> Result<bool, sqlx::Error> {
    let owner = sample.owner_id;
    let account = sample.pair.account.as_str();
    let profile = sample.profile_id;
    let used:bool = sqlx::query_scalar(
        "select exists(select from go_chat_bindings where owner_id=$1 and (account=$2 or profile_id=$3))
          or exists(select from quota_turn_assignments where owner_id=$1 and (account=$2 or completion_profile_id=$3))
          or exists(select from quota_dispatch_assignments where owner_id=$1 and
             ((subscription='opencode' and account=$2) or (physical_account=$2 and
                (provider_group='opencode-go' or harness='opencode'))))
          or exists(select from quota_episodes where owner_id=$1 and subscription='opencode' and account=$2)
          or exists(select from go_pi_manual_refusals where owner_id=$1 and (account=$2 or profile_id=$3))
          or exists(select from go_completed_paid_workload where owner_id=$1 and (account=$2 or source_profile_id=$3))
          or exists(select from go_purged_paid_workload where owner_id=$1 and (account=$2 or source_profile_id=$3))
          or exists(select from go_explicit_approvals where owner_id=$1 and (account=$2 or profile_id=$3))
          or exists(select from go_native_owner_approvals where owner_id=$1 and (usage_source=$2 or source_profile_id=$3))
          or exists(select from schedules where owner_id=$1 and go_account=$2)
          or exists(select from go_request_permission_pins where owner_id=$1 and account=$2)
          or exists(select from go_usage_poll_state where owner_id=$1 and account=$2 and completion_seq<>0)"
    ).bind(owner).bind(account).bind(profile).fetch_one(&mut *conn).await?;
    if used {
        return Ok(true);
    }
    // Резерв переживает отзыв допуска. Неизвестную привязку нельзя
    // приписать другой подписке по имени чата или машины.
    let bindings: Vec<Vec<u8>> =
        sqlx::query_scalar("select distinct binding from go_native_reservations where owner_id=$1")
            .bind(owner)
            .fetch_all(&mut *conn)
            .await?;
    for bytes in bindings {
        let Ok(binding) = GoNativeExecutionBinding::decode(bytes.as_slice()) else {
            return Ok(true);
        };
        if !valid_account(&binding.usage_source)
            || binding.usage_source == account
            || Uuid::parse_str(&binding.source_profile_id)
                .ok()
                .is_none_or(|id| id == profile || id.is_nil())
        {
            return Ok(true);
        }
    }
    // После исчезновения объявления у старого незавершённого запуска
    // может не остаться области. Не пропускаем его из-за пустого списка.
    let chats: Vec<Uuid> = sqlx::query_scalar(
        "select c.id from conversations c where c.owner_id=$1
           and (c.model like 'opencode-go/%' or c.pending_settings->>'model' like 'opencode-go/%')
           and not exists(select from go_chat_bindings b where b.conversation_id=c.id)
           and not exists(select from go_native_reservations r where r.conversation_id=c.id)",
    )
    .bind(owner)
    .fetch_all(&mut *conn)
    .await?;
    match quota_lifecycle::legacy_go_idle_blocker_in_tx(conn, owner, &chats, &[], false).await? {
        None => Ok(false),
        Some("command_in_flight" | "input_in_flight") => {
            Ok(!only_unrelated_opencode_inputs(conn, sample, &chats).await?)
        }
        Some(_) => Ok(true),
    }
}

// Только для первой связи Pi. Поколение каталога остаётся даже после
// удаления объявления. Любой след OpenCode у этой пары исключает послабление.
// Живые и возвращаемые исполнения проверены выше независимо от харнесса.
async fn only_unrelated_opencode_inputs(
    conn: &mut PgConnection,
    sample: &go_usage::PublishedSnapshot,
    chats: &[Uuid],
) -> Result<bool, sqlx::Error> {
    let pi_only: bool = sqlx::query_scalar(
        "select exists(select from go_native_pair_generations
             where owner_id=$1 and machine_id=$3 and usage_source=$2 and harness='pi'
               and state='ready' and generation=1)
           and (select count(*)=1 and bool_and(g.machine_id=$3 and g.harness='pi')
                  from go_catalog_generations g join machines m on m.id=g.machine_id
                 where m.owner_id=$1 and g.account=$2)
           and not exists(select from go_launch_declarations d join machines m on m.id=d.machine_id
                 where m.owner_id=$1 and d.account=$2 and (d.harness<>'pi' or d.machine_id<>$3))",
    )
    .bind(sample.owner_id)
    .bind(&sample.pair.account)
    .bind(sample.machine_id)
    .fetch_one(&mut *conn)
    .await?;
    if !pi_only {
        return Ok(false);
    }
    // До появления источника старый ввод не мог расходовать его квоту.
    // После этой границы допустима лишь очередь без единой попытки выдачи.
    // Учитываем и команду без ввода, и ввод с чужой командой. NULL не даёт допуска.
    sqlx::query_scalar(
        "with boundary as (
           select least(r.updated_at, min(s.hub_started_at)) as first_seen
             from go_account_revisions r join go_usage_snapshots s on s.account=r.account
            where s.owner_id=$1 and r.account=$2 and r.machine_id=$3 and r.revision=1
            group by r.updated_at
         ), pending as (
           select id from commands where conversation_id=any($4) and
             (delivery_state<>'completed' or last_status in ('transmission_started','acceptance_undetermined'))
           union
           select command_id from inputs where conversation_id=any($4) and
             state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed')
         )
         select count(*)>0 and bool_and((
            c.harness='opencode' and h.account='owner' and h.provider='opencode'
            and c.owner_id=$1 and c.machine_id=d.machine_id and d.kind='deliver_input'
            and i.owner_id=c.owner_id and i.conversation_id=c.id
            and not exists(select from quota_dispatch_assignments a where a.command_id=d.id
                  and (a.physical_account<>'owner' or a.harness<>'opencode' or a.owner_id<>$1
                    or a.machine_id<>c.machine_id or a.conversation_id<>c.id
                    or (a.target_kind='pair' and (a.subscription<>'opencode' or a.account<>'owner'))))
            and ((d.delivery_state='held' and i.state='queued' and d.dispatch_attempt=0
                  and d.dispatch_claimed_at is null and d.stored_at is null and d.machine_stored_at_ms is null
                  and d.last_status is null and d.last_status_rank=0 and d.result is null
                  and d.completed_at is null and i.transmitted_machine_ms is null and i.agent_confirmed_at is null)
              or (d.created_at<first_seen and i.received_at<first_seen and d.last_status_rank=3
                  and (d.stored_at is null or d.stored_at<first_seen)
                  and (d.dispatch_claimed_at is null or d.dispatch_claimed_at<first_seen)
                  and ((d.delivery_state='held' and i.state='queued' and d.dispatch_attempt=1
                        and d.last_status='withdrawn' and i.transmitted_machine_ms is null
                        and i.agent_confirmed_at is null and d.completed_at is null)
                    or (d.delivery_state='completed' and d.last_status='acceptance_undetermined'
                        and i.state='acceptance_unconfirmed' and d.completed_at<first_seen
                        and d.completed_at>=d.created_at and d.dispatch_attempt>0))))
         ) is true)
           from pending p cross join boundary
           left join commands d on d.id=p.id
           left join inputs i on i.command_id=d.id
           left join conversations c on c.id=d.conversation_id
           left join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness"
    ).bind(sample.owner_id).bind(&sample.pair.account).bind(sample.machine_id).bind(chats)
     .fetch_one(conn).await
}

pub(super) async fn evidence(
    conn: &mut PgConnection,
    sample: &go_usage::PublishedSnapshot,
    native: NativeCatalog<'_>,
    confirmation: Uuid,
) -> Result<Result<serde_json::Value, Blocker>, sqlx::Error> {
    let owner = sample.owner_id;
    let account = &sample.pair.account;
    let Some((registry, restore)) = native else {
        return Ok(Err(Blocker::new(
            "catalog_missing",
            "Нет живого каталога запуска",
        )));
    };
    let lifecycle: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select q.updated_at from quota_pair_lifecycle q
           join _sqlx_migrations m on m.version=215 and m.success and q.updated_at<m.installed_on
          where owner_id=$1 and provider='opencode' and account=$2 and mode='legacy'
            and origin='fresh' and polling_machine_id is null and activation_epoch is null
            and activation_attempt_floor is null and activation_established_at is null",
    )
    .bind(owner)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(rollback) = lifecycle else {
        return Ok(Err(Blocker::new(
            "recovery_lifecycle",
            "Нет отката новой подписки до появления истории активаций",
        )));
    };
    let legacy:bool = sqlx::query_scalar(
        "select exists(select from quota_pair_legacy_scopes where owner_id=$1 and account=$2)
          or exists(select from quota_binding_overrides where owner_id=$1 and target_subscription='opencode' and target_account=$2)
          or exists(select from go_legacy_drain where owner_id=$1 and account=$2)"
    ).bind(owner).bind(account).fetch_one(&mut *conn).await?;
    if legacy {
        return Ok(Err(Blocker::new(
            "recovery_legacy",
            "Обнаружена прежняя область или привязка",
        )));
    }
    let trial: Option<(Uuid,Uuid)> = sqlx::query_as(
        "select s.declaration_lineage,p.id from go_profile_sources s
          join installation i on i.restore_generation=s.restore_generation and i.owner_id=$1
          join go_account_revisions r on r.machine_id=s.machine_id and r.account=s.account and r.revision=1
          join go_usage_poll_state t on t.owner_id=$1 and t.account=s.account
          join go_usage_snapshots p on p.owner_id=t.owner_id and p.account=t.account
           and p.attempt=t.latest_attempt and p.attempt=t.last_success_attempt
           and p.source_machine_id=s.machine_id and p.profile_id=s.profile_id
           and p.binding_revision=s.binding_revision and p.source_revision=s.account_revision
           and p.connection_id=s.connection_id and p.restore_generation=s.restore_generation
         where s.account=$2 and s.machine_id=$3 and s.account_revision=1 and s.restore_generation=$4
           and p.attempt=$5 and p.poll_kind='trial' and p.activation_epoch is null and p.confirmation_id is null
           and p.hub_started_at>$6 and t.hard_failure_code is null
           and not exists(select from go_account_revisions other join machines m on m.id=other.machine_id
               where m.owner_id=$1 and other.account=$2 and other.machine_id<>$3)
           and not exists(select from go_profile_sources other join machines m on m.id=other.machine_id
               where m.owner_id=$1 and other.account<>$2 and (other.profile_id=s.profile_id or other.binding_revision=s.binding_revision))"
    ).bind(owner).bind(account).bind(sample.machine_id).bind(restore)
     .bind(sample.attempt as i64).bind(rollback).fetch_optional(&mut *conn).await?;
    let Some((lineage, trial_id)) =
        trial.filter(|_| registry.connection_id(sample.machine_id) == Some(sample.connection_id))
    else {
        return Ok(Err(Blocker::new(
            "recovery_trial",
            "Нужен новый пробный замер исходного профиля без замены или ротации",
        )));
    };
    let Some(live) =
        registry.native_catalog_snapshot(owner, sample.machine_id, sample.connection_id, restore)
    else {
        return Ok(Err(Blocker::new(
            "catalog_missing",
            "Нет живого каталога запуска",
        )));
    };
    let data = registry.go_native_start_data(crate::session::NativeCommandScope {
        owner,
        machine: sample.machine_id,
        connection: sample.connection_id,
        restore,
        incarnation: live.incarnation,
        report_generation: live.report_generation,
    });
    let original: bool = sqlx::query_scalar(
        "select count(*)=1 and bool_and(machine_id=$3 and generation=1 and state='ready')
           from go_native_pair_generations where owner_id=$1 and usage_source=$2",
    )
    .bind(owner)
    .bind(account)
    .bind(sample.machine_id)
    .fetch_one(&mut *conn)
    .await?;
    if !original || data.is_none() {
        return Ok(Err(Blocker::new(
            "recovery_catalog",
            "Неоднозначная или изменённая привязка запуска",
        )));
    }
    let prior:bool = sqlx::query_scalar(
        "select exists(select from go_confirmed_source_pins where owner_id=$1
                   and (account=$2 or profile_id=$3 or confirmation_id=$4))
          or exists(select from go_usage_snapshots where owner_id=$1 and account=$2 and poll_kind='named')
          or exists(select from quota_pair_lifecycle where owner_id=$1 and confirmation_id=$4)"
    ).bind(owner).bind(account).bind(sample.profile_id).bind(confirmation).fetch_one(&mut *conn).await?;
    if prior {
        return Ok(Err(Blocker::new(
            "recovery_activation",
            "Есть свидетельство другой активации",
        )));
    }
    // Первая проба старого соединения могла опередить объявление. Без
    // ревизии она не доказывает непрерывность и не входит в число старых
    // замеров. Выше уже проверена более поздняя полная проба нового канала.
    // Сверяем всю цепочку, включая промежуточные пробы и замеры после
    // отката. Ревизия 1 исключает возврат к тем же UUID после замены.
    let (before,consistent,ids):(i64,bool,Vec<Uuid>)=sqlx::query_as(
        "select count(*) filter(where p.poll_kind is null and p.hub_received_at<$3),
          bool_and(p.account=$2 and p.source_machine_id=$4 and p.profile_id=$5 and p.binding_revision=$6
           and p.restore_generation=$7 and p.completion_boundary=0 and p.hub_started_at<=p.hub_received_at
           and p.activation_epoch is null and p.confirmation_id is null
           and ((p.poll_kind is null and p.source_revision is null and p.hub_received_at<m.installed_on)
                or (p.poll_kind is not distinct from 'trial' and p.hub_started_at>$3
                    and (p.source_revision is not distinct from 1
                      or (p.source_revision is null and p.attempt<$8 and p.hub_received_at<$9
                          and p.connection_id<>$10 and p.connection_id<>'00000000-0000-0000-0000-000000000000'
                          and not exists(select from go_usage_snapshots prev
                            where prev.owner_id=p.owner_id and prev.account=p.account
                              and prev.connection_id=p.connection_id and prev.attempt<p.attempt)))))),
          array_agg(p.id order by p.attempt)
         from go_usage_snapshots p cross join _sqlx_migrations m
         where m.version=215 and p.owner_id=$1 and (p.account=$2 or p.profile_id=$5 or p.binding_revision=$6)"
    ).bind(owner).bind(account).bind(rollback).bind(sample.machine_id).bind(sample.profile_id)
    .bind(sample.binding_revision).bind(restore)
    .bind(sample.attempt as i64).bind(sample.hub_started_at).bind(sample.connection_id)
    .fetch_one(&mut *conn).await?;
    if !consistent {
        return Ok(Err(Blocker::new(
            "recovery_history_conflict",
            "История источника или восстановления противоречива",
        )));
    }
    if before < 2 {
        return Ok(Err(Blocker::new(
            "recovery_history_missing",
            "Недостаточно замеров исходного профиля до отката",
        )));
    }
    if prior_work(conn, sample).await? {
        return Ok(Err(Blocker::new(
            "recovery_work",
            "Есть следы использования, прежнего допуска или незавершённой работы",
        )));
    }
    Ok(Ok(serde_json::json!([
        restore,
        lineage,
        trial_id,
        ids,
        live.incarnation,
        live.report_generation,
        data
    ])))
}
