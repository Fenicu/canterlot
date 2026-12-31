use crate::{
    events::{self, NewEvent, Scope},
    session::{Availability, Registry},
};
use canterlot_proto::{
    limits::{MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS_PER_INPUT, MAX_METRICS_EXECUTIONS},
    worker::v1::{MachineMetrics, MachineReport},
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use std::{
    collections::HashSet,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use utoipa::ToSchema;
use uuid::Uuid;

/// Перечень приходит от воркера и показывается владельцу: число записей и длина строк ограничены.
const MAX_MISSING_HARNESSES: usize = 8;
const MAX_MISSING_NAME_CHARS: usize = 64;
const MAX_MISSING_ERROR_CHARS: usize = 1000;
const DUPLICATE_HARNESS_ERROR: &str = "duplicate_harness";

/// CLI, обещанный образом контейнера и не установленный на машине.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct MissingHarnessView {
    pub id: String,
    pub title: String,
    /// Почему не установился в последний раз; `null`, если воркер причину не записал.
    pub error: Option<String>,
}

/// Что из отчёта хранить: без `cli_missing_v1` ничего, а харнесс из `harnesses` установлен.
fn missing_harnesses(report: &MachineReport, capabilities: &[String]) -> Vec<MissingHarnessView> {
    if !capabilities
        .iter()
        .any(|capability| capability == crate::session::CAPABILITY_CLI_MISSING_V1)
    {
        return Vec::new();
    }
    let bounded = |text: &str, limit: usize| text.chars().take(limit).collect::<String>();
    // Повтор идентификатора ломает список с ключами на экране машины.
    let mut seen: HashSet<&str> = report
        .harnesses
        .iter()
        .map(|h| h.harness.as_str())
        .collect();
    report
        .missing_clis
        .iter()
        .filter(|cli| !cli.harness.is_empty() && seen.insert(cli.harness.as_str()))
        .take(MAX_MISSING_HARNESSES)
        .map(|cli| MissingHarnessView {
            id: bounded(&cli.harness, MAX_MISSING_NAME_CHARS),
            title: bounded(&cli.title, MAX_MISSING_NAME_CHARS),
            error: (!cli.error.is_empty()).then(|| bounded(&cli.error, MAX_MISSING_ERROR_CHARS)),
        })
        .collect()
}

/// Пометка воркера о потерянном входе провайдера: хранится в строке харнесса.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMark {
    pub provider: String,
    pub reason: String,
}

/// Пометки харнесса без пустых и негодных провайдеров: наружу они идут как `auth`.
fn auth_marks(harness: &canterlot_proto::worker::v1::HarnessInfo) -> Vec<AuthMark> {
    let mut marks: Vec<AuthMark> = Vec::new();
    for mark in &harness.auth_required {
        if !crate::opencode_catalog::provider_id(&mark.provider) {
            continue;
        }
        let reason = if mark.reason == "sso_required" {
            "sso_required"
        } else {
            ""
        };
        if marks.iter().any(|known| known.provider == mark.provider) {
            continue;
        }
        marks.push(AuthMark {
            provider: mark.provider.clone(),
            reason: reason.to_owned(),
        });
    }
    marks
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsOutcome {
    Stored,
    Ignored(&'static str),
}
async fn machine(conn: &mut PgConnection, owner: Uuid, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("select id from machines where id=$1 and owner_id=$2 for no key update")
        .bind(id)
        .bind(owner)
        .fetch_one(conn)
        .await?;
    Ok(())
}
/// Имена моделей приходят от CLI. Отказ закрыл бы поток, и воркер прислал бы тот же отчёт снова.
fn replace_nul(report: &mut MachineReport) {
    let mut texts: Vec<&mut String> = vec![
        &mut report.worker_version,
        &mut report.containment,
        &mut report.os,
        &mut report.home_dir,
        &mut report.worktree_root,
    ];
    texts.extend(&mut report.allowed_roots);
    texts.extend(&mut report.memory_work_roots);
    for cli in &mut report.missing_clis {
        texts.extend([&mut cli.harness, &mut cli.title, &mut cli.error]);
    }
    for harness in &mut report.harnesses {
        texts.extend([
            &mut harness.harness,
            &mut harness.provider,
            &mut harness.title,
            &mut harness.installed_version,
            &mut harness.latest_version,
            &mut harness.min_version,
            &mut harness.update_command,
            &mut harness.sandbox_unavailable,
        ]);
        texts.extend(&mut harness.permission_modes);
        for entry in &mut harness.catalog {
            texts.extend([
                &mut entry.name,
                &mut entry.description,
                &mut entry.kind,
                &mut entry.argument_hint,
            ]);
        }
        for model in &mut harness.models {
            texts.extend([&mut model.id, &mut model.title]);
            texts.extend(&mut model.efforts);
        }
        for mark in &mut harness.auth_required {
            texts.extend([&mut mark.provider, &mut mark.reason]);
        }
    }
    texts.into_iter().for_each(crate::blocks::replace_nul);
}

pub async fn apply_report(
    pool: &PgPool,
    owner_id: Uuid,
    machine_id: Uuid,
    report: &MachineReport,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    apply_report_with_capabilities(pool, owner_id, machine_id, report, &[], correlation_id)
        .await
        .map(|_| ())
}

/// Харнессы, для которых отчёт меняет не только список моделей: добавление,
/// исчезновение, смена провайдера или метки. Только для них нужен исторический
/// поиск существующих ключей; одинаковый отчёт и правка каталога моделей его не делают.
fn historical_lookup_harnesses(
    old: &std::collections::BTreeMap<String, (String, String, Vec<String>)>,
    new: &std::collections::BTreeMap<String, (String, String, Vec<String>)>,
) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for harness in old.keys().chain(new.keys()) {
        match (old.get(harness), new.get(harness)) {
            (Some((old_provider, old_account, _)), Some((new_provider, new_account, _)))
                if old_provider == new_provider && old_account == new_account => {}
            _ => {
                names.insert(harness.clone());
            }
        }
    }
    names.into_iter().collect()
}

/// Ключи харнесса, которые уже существуют в базе или подтверждены разговором:
/// поколения, ручные привязки, неизменяемые назначения и подтверждённые модели.
/// Нужны при смене метки/провайдера и исчезновении/возврате харнесса, чтобы не
/// пропустить префикс, которого больше нет в каталоге. Поиск ограничен только
/// затронутыми харнессами и не выполняется на обычном отчёте.
async fn extant_binding_keys_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harnesses: &[String],
) -> Result<
    std::collections::BTreeMap<
        String,
        std::collections::BTreeSet<crate::quota_identity::BindingKey>,
    >,
    sqlx::Error,
> {
    let mut keys: std::collections::BTreeMap<
        String,
        std::collections::BTreeSet<crate::quota_identity::BindingKey>,
    > = std::collections::BTreeMap::new();
    let stored: Vec<(String, String, String)> = sqlx::query_as(
        "select harness, group_kind, provider_group from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness=any($3::text[])
         union
         select harness, group_kind, provider_group from quota_binding_overrides
          where owner_id=$1 and machine_id=$2 and harness=any($3::text[])
         union
         select harness, group_kind, provider_group from quota_dispatch_assignments
          where owner_id=$1 and machine_id=$2 and harness=any($3::text[])",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(harnesses)
    .fetch_all(&mut *conn)
    .await?;
    for (harness, group_kind, provider_group) in stored {
        if let Some(group) =
            crate::quota_identity::ProviderGroup::parse(&group_kind, &provider_group)
            && let Ok(key) = crate::quota_identity::BindingKey::new(machine_id, &harness, group)
        {
            keys.entry(harness).or_default().insert(key);
        }
    }
    let confirmed: Vec<(String, String)> = sqlx::query_as(
        "select distinct harness, model from conversations
          where owner_id=$1 and machine_id=$2 and harness=any($3::text[]) and model<>''",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(harnesses)
    .fetch_all(&mut *conn)
    .await?;
    for (harness, model) in confirmed {
        if let Ok(group) = crate::quota_identity::binding_group_for_model(&harness, &model)
            && let Ok(key) = crate::quota_identity::BindingKey::new(machine_id, &harness, group)
        {
            keys.entry(harness).or_default().insert(key);
        }
    }
    Ok(keys)
}

/// `negotiated` — необязательные возможности живого соединения: PWA читает их из строки машины.
/// Возвращает разговоры, у которых смена метки харнесса сняла удержания: их очередь надо разбудить.
/// Доверенный контекст управляющего соединения для отчёта машины.
#[derive(Clone)]
pub enum ReportOrigin<'a> {
    Direct(Option<Uuid>),
    Control {
        registry: &'a Registry,
        link: crate::session::ReportLink,
    },
}

struct ReportApplyGuard {
    registry: Registry,
    machine_id: Uuid,
    link: crate::session::ReportLink,
    token: u64,
}

impl Drop for ReportApplyGuard {
    fn drop(&mut self) {
        self.registry
            .finish_report_apply(self.machine_id, self.link, self.token);
    }
}

pub async fn apply_report_with_capabilities(
    pool: &PgPool,
    owner_id: Uuid,
    machine_id: Uuid,
    report: &MachineReport,
    negotiated: &[String],
    correlation_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    apply_report_with_origin(
        pool,
        owner_id,
        machine_id,
        report,
        negotiated,
        correlation_id,
        ReportOrigin::Direct(None),
    )
    .await
}

pub async fn apply_report_with_origin(
    pool: &PgPool,
    owner_id: Uuid,
    machine_id: Uuid,
    report: &MachineReport,
    negotiated: &[String],
    correlation_id: Uuid,
    origin: ReportOrigin<'_>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let mut capabilities = vec!["pilot_v1".to_owned()];
    let mut extra: Vec<String> = negotiated
        .iter()
        .filter(|c| *c != "pilot_v1")
        .cloned()
        .collect();
    extra.sort();
    extra.dedup();
    capabilities.extend(extra);
    let go_declarations_supported = capabilities
        .iter()
        .any(|capability| capability == crate::session::CAPABILITY_GO_DECLARATIONS_V1);
    let go_native_catalog_supported = go_declarations_supported
        && capabilities
            .iter()
            .any(|capability| capability == crate::session::CAPABILITY_GO_NATIVE_CATALOG_V1);
    let (origin_connection_id, apply_guard) = match origin {
        ReportOrigin::Direct(connection_id) => (connection_id, None),
        ReportOrigin::Control { registry, link } => {
            let Some(token) = registry.begin_report_apply(machine_id, link) else {
                return Ok(Vec::new());
            };
            (
                Some(link.connection_id),
                Some(ReportApplyGuard {
                    registry: registry.clone(),
                    machine_id,
                    link,
                    token,
                }),
            )
        }
    };
    let origin_control = apply_guard
        .as_ref()
        .map(|guard| (guard.registry.clone(), guard.link));
    let mut report = report.clone();
    replace_nul(&mut report);
    // Негодное необязательное поле не мешает обычному отчёту и v1; без
    // согласования обеих возможностей доказательство не публикуется вовсе.
    let native_catalog = if go_native_catalog_supported {
        report
            .go_native_catalog
            .as_ref()
            .filter(|catalog| canterlot_proto::go_native_catalog::valid_native_catalog(catalog))
            .cloned()
    } else {
        None
    };
    // Для запрета на машине различаем отсутствие каталога и исключённую
    // из области ошибочную метку. Старая выдача по-прежнему требует область.
    let invalid_shutdown_scope = report.harnesses.iter().any(|h| {
        (h.harness == "opencode" || h.provider == "opencode")
            && (h.provider != "opencode" || !canterlot_proto::limits::valid_account(&h.account))
    });
    let native_catalog_in_tx = native_catalog.clone();
    let result = crate::db::in_tx::<
        (
            Vec<Uuid>,
            bool,
            Vec<(String, String)>,
            Option<Uuid>,
            Vec<crate::session::EffectiveNativeSource>,
        ),
        sqlx::Error,
        _,
    >(pool, move |conn| {
        Box::pin(async move {
    crate::conversations::lock_owner(&mut *conn, owner_id).await?;
    machine(&mut *conn, owner_id, machine_id).await?;
    // Допуск нового Control берёт тот же замок строки машины. Если A уже
    // прошёл проверку под замком, его запись предшествует допуску B. После
    // допуска B старый ключ A не может начать запись даже с тем же UUID Hello.
    if let Some((registry, link)) = &origin_control
        && !registry.report_link_is_current(machine_id, *link)
    {
        return Ok((Vec::new(), false, Vec::new(), None, Vec::new()));
    }
    let mut seen_harnesses = HashSet::with_capacity(report.harnesses.len());
    if !report
        .harnesses
        .iter()
        .all(|harness| seen_harnesses.insert(harness.harness.as_str()))
    {
        return Err(sqlx::Error::Protocol(DUPLICATE_HARNESS_ERROR.to_owned()));
    }
    let now = Utc::now();
    let mut previous_declared_accounts: Vec<String> = Vec::new();
    let mut previous_source_signature: Vec<(String, Uuid, Uuid, String, i64)> = Vec::new();
    let mut previous_launch_signature: Vec<(String, String, Uuid, Uuid, String, i64)> = Vec::new();
    let restore_generation =
        crate::go_declarations::load_installation_restore_generation_in_tx(&mut *conn).await?;
    if let Some(restore_generation) = restore_generation {
        previous_declared_accounts = sqlx::query_scalar(
            "select s.account from go_profile_sources s join machines m on m.id=s.machine_id
              where m.owner_id=$1 and s.machine_id=$2 order by s.account",
        )
        .bind(owner_id)
        .bind(machine_id)
        .fetch_all(&mut *conn)
        .await?;
        previous_source_signature = sqlx::query_as(
            "select s.account, s.profile_id, s.binding_revision, s.source_state, s.account_revision
               from go_profile_sources s join machines m on m.id=s.machine_id
              where m.owner_id=$1 and s.machine_id=$2 order by s.account",
        )
        .bind(owner_id)
        .bind(machine_id)
        .fetch_all(&mut *conn)
        .await?;
        previous_launch_signature = sqlx::query_as(
            "select l.harness, l.account, l.profile_id, l.binding_revision,
                    l.catalog_state, l.catalog_generation
               from go_launch_declarations l join machines m on m.id=l.machine_id
              where m.owner_id=$1 and l.machine_id=$2 order by l.harness, l.account",
        )
        .bind(owner_id)
        .bind(machine_id)
        .fetch_all(&mut *conn)
        .await?;
        crate::go_declarations::apply_report_declarations_in_tx(
            &mut *conn,
            owner_id,
            machine_id,
            origin_connection_id.unwrap_or_else(Uuid::nil),
            restore_generation,
            go_declarations_supported,
            report.go_declarations.as_ref(),
            now,
        )
        .await?;
    }
    let current_source_rows: Vec<(String, Uuid, Uuid, String, i64, Uuid, Uuid)> = sqlx::query_as(
        "select s.account, s.profile_id, s.binding_revision, s.source_state, s.account_revision,
                s.connection_id, s.restore_generation
           from go_profile_sources s join machines m on m.id=s.machine_id
          where m.owner_id=$1 and s.machine_id=$2 order by s.account",
    )
    .bind(owner_id)
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let current_source_signature: Vec<(String, Uuid, Uuid, String, i64)> = current_source_rows
        .iter()
        .map(
            |(account, profile, revision, state, account_revision, _, _)| {
                (
                    account.clone(),
                    *profile,
                    *revision,
                    state.clone(),
                    *account_revision,
                )
            },
        )
        .collect();
    // Действующие источники этого же отчёта запоминаются вместе с нативным
    // снимком: разрешение в чужой REPEATABLE READ транзакции не смешает эпохи.
    let effective_sources: Vec<crate::session::EffectiveNativeSource> =
        match (origin_connection_id, restore_generation) {
            (Some(connection_id), Some(restore_generation)) => current_source_rows
                .iter()
                .filter(|(_, _, _, _, _, connection, restore)| {
                    *connection == connection_id && *restore == restore_generation
                })
                .filter_map(
                    |(account, profile, revision, state, account_revision, _, _)| {
                        Some(crate::session::EffectiveNativeSource {
                            account: account.clone(),
                            profile_id: *profile,
                            binding_revision: *revision,
                            source_state: crate::go_declarations::SourceState::parse(state)?,
                            account_revision: *account_revision,
                        })
                    },
                )
                .collect(),
            _ => Vec::new(),
        };
    if origin_connection_id.is_some()
        && let Some(restore_generation) = restore_generation
    {
        // Поколения одобрения запираются до пар опроса: тот же порядок, что у
        // подтверждения владельцем и отключения пары.
        crate::go_native_approval::reconcile_pairs_in_tx(
            &mut *conn,
            owner_id,
            machine_id,
            restore_generation,
            native_catalog_in_tx.as_ref(),
            &effective_sources,
            now,
        )
        .await?;
    }
    let poll_changed = crate::go_usage::reconcile_declared_sources_in_tx(
        &mut *conn,
        owner_id,
        machine_id,
        &previous_declared_accounts,
        now,
    )
    .await?;
    let current_launch_signature: Vec<(String, String, Uuid, Uuid, String, i64)> = sqlx::query_as(
        "select l.harness, l.account, l.profile_id, l.binding_revision,
                l.catalog_state, l.catalog_generation
           from go_launch_declarations l join machines m on m.id=l.machine_id
          where m.owner_id=$1 and l.machine_id=$2 order by l.harness, l.account",
    )
    .bind(owner_id)
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    if previous_source_signature != current_source_signature
        || previous_launch_signature != current_launch_signature
    {
        let mut accounts = std::collections::BTreeSet::new();
        for (account, _, _, _, _) in previous_source_signature
            .iter()
            .chain(current_source_signature.iter())
        {
            accounts.insert(account.clone());
        }
        for (_, account, _, _, _, _) in previous_launch_signature
            .iter()
            .chain(current_launch_signature.iter())
        {
            accounts.insert(account.clone());
        }
        for account in accounts {
            if canterlot_proto::limits::valid_account(&account)
                && crate::quota_lifecycle::is_named_pair_in_tx(
                    &mut *conn,
                    owner_id,
                    "opencode",
                    &account,
                )
                .await?
            {
                crate::limits::emit_pair_invalidated(
                    &mut *conn,
                    owner_id,
                    &account,
                    correlation_id,
                )
                .await?;
            }
        }
    }
    let previous: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "select c.id,c.harness,coalesce(h.title,'Неизвестный харнесс'),coalesce(h.provider,'')
         from conversations c left join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness
         where c.machine_id=$1 and c.owner_id=$2 order by c.id",
    ).bind(machine_id).bind(owner_id).fetch_all(&mut *conn).await?;
    sqlx::query("update machines set capabilities=$9,worker_version=$2,allowed_roots=$3,containment=$4,os=$5,reported_at=clock_timestamp(),limits_ok=$6,home_dir=nullif($7,''),worktree_root=nullif($8,''),memory_work_roots=case when 'memory_scope_v1'=any($9) then $10 end,jobs_max_running=case when 'jobs_inplace_v1'=any($9) and $11>0 then $11 end where id=$1")
 .bind(machine_id).bind(&report.worker_version).bind(json!(report.allowed_roots)).bind(&report.containment).bind(&report.os).bind(report.max_attachment_bytes==MAX_ATTACHMENT_BYTES && report.max_attachments_per_input as usize==MAX_ATTACHMENTS_PER_INPUT).bind(&report.home_dir).bind(&report.worktree_root).bind(&capabilities).bind(json!(report.memory_work_roots)).bind(i32::try_from(report.jobs_max_running).unwrap_or(0)).execute(&mut *conn).await?;
    let offered = crate::limits::offered_accounts(&mut *conn, owner_id).await?;
    let harness_state = crate::machine_updates::previous_for_report(&mut *conn, machine_id).await?;
    // Метки и каталог до отчёта: смена метки или набора моделей поднимает поколение
    // затронутых ключей, включая возврат A→B→A и пересоздание строк.
    let previous_harnesses: Vec<(String, String, String, serde_json::Value)> = sqlx::query_as(
        "select harness, provider, account, models from machine_harnesses
          where machine_id=$1 order by harness",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let previous_accounts: Vec<(String, String, String)> = previous_harnesses
        .iter()
        .map(|(harness, provider, account, _)| {
            (harness.clone(), provider.clone(), account.clone())
        })
        .collect();
    let report_scopes = crate::limits::report_harness_scope(&report.harnesses, &previous_accounts);

    // Пометки потерянного входа до отчёта: по их смене открывается и закрывается эпизод.
    let previous_auth: Vec<(String, sqlx::types::Json<Vec<AuthMark>>)> = sqlx::query_as(
        "select harness, auth_required from machine_harnesses where machine_id=$1",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    // Вход Console общий для провайдеров OpenCode: эпизод — на харнесс и интеграцию,
    // а не на каждую пометку провайдера.
    let previous_auth: Vec<String> = previous_auth
        .into_iter()
        .filter(|(_, marks)| !marks.0.is_empty())
        .map(|(harness, _)| harness)
        .collect();
    let reported_harnesses: Vec<String> = report
        .harnesses
        .iter()
        .map(|harness| harness.harness.clone())
        .collect();
    sqlx::query(
        "delete from machine_harnesses
          where machine_id=$1 and not (harness = any($2::text[]))",
    )
    .bind(machine_id)
    .bind(&reported_harnesses)
    .execute(&mut *conn)
    .await?;

    // Принятый каталог OpenCode: пустой список и отчёт без OpenCode состояние не меняют.
    let opencode_models: Option<Vec<String>> = report
        .harnesses
        .iter()
        .find(|h| h.harness == "opencode")
        .map(|h| h.models.iter().map(|m| m.id.clone()).collect());
    let previous_opencode_models: Option<Vec<String>> = previous_harnesses
        .iter()
        .find(|(harness, _, _, _)| harness == "opencode")
        .map(|(_, _, _, models)| {
            models
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|model| model["id"].as_str().map(str::to_owned))
                .collect()
        });
    crate::opencode_catalog::observe_report_in_tx(
        &mut *conn,
        machine_id,
        opencode_models.as_deref(),
        previous_opencode_models.as_deref(),
        now,
    )
    .await?;
    // Харнесс, интеграция, первый провайдер и причина пометки: один эпизод на интеграцию.
    let mut current_auth: Vec<(String, String, String, String)> = Vec::new();
    for h in &report.harnesses {
        let models: Vec<_> = h
            .models
            .iter()
            .map(|m| json!({"id":m.id,"title":m.title,"efforts":m.efforts,"images":m.images,"context_window":m.context_window,"free":m.free}))
            .collect();
        let catalog: Vec<_> = h
            .catalog
            .iter()
            .map(|e| json!({"name":e.name,"description":e.description,"kind":e.kind,"argument_hint":e.argument_hint}))
            .collect();
        let account = reported_account(&previous_accounts, h);
        let marks = auth_marks(h);
        if let Some(mark) = marks.first()
            && !current_auth.iter().any(|(harness, _, _, _)| harness == &h.harness)
        {
            current_auth.push((
                h.harness.clone(),
                crate::opencode_login::HARNESS.to_owned(),
                mark.provider.clone(),
                mark.reason.clone(),
            ));
        }
        sqlx::query("insert into machine_harnesses(machine_id,harness,provider,title,images,settings_midsession,permission_modes,models,settings_midsession_effort,installed_version,latest_version,min_version,update_command,catalog,goals,account,sandbox_unavailable,auth_required) values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18) on conflict (machine_id,harness) do update set provider=excluded.provider,title=excluded.title,images=excluded.images,settings_midsession=excluded.settings_midsession,permission_modes=excluded.permission_modes,models=excluded.models,settings_midsession_effort=excluded.settings_midsession_effort,installed_version=excluded.installed_version,latest_version=excluded.latest_version,min_version=excluded.min_version,update_command=excluded.update_command,catalog=excluded.catalog,goals=excluded.goals,account=excluded.account,sandbox_unavailable=excluded.sandbox_unavailable,auth_required=excluded.auth_required")
  .bind(machine_id).bind(&h.harness).bind(&h.provider).bind(&h.title).bind(h.images).bind(h.settings_midsession).bind(json!(h.permission_modes)).bind(json!(models)).bind(h.settings_midsession_effort.unwrap_or(true)).bind(&h.installed_version).bind(&h.latest_version).bind(&h.min_version).bind(&h.update_command).bind(json!(catalog)).bind(h.goals).bind(account).bind(&h.sandbox_unavailable).bind(sqlx::types::Json(&marks)).execute(&mut *conn).await?;
    }
    // Пометка появилась — новый эпизод и один пуш; снята — эпизод закрыт, и только
    // новая пометка откроет следующий.
    for (harness, integration, provider, reason) in &current_auth {
        if previous_auth.iter().any(|old| old == harness) {
            continue;
        }
        crate::opencode_login::open_episode_in_tx(
            &mut *conn,
            machine_id,
            harness,
            integration,
            provider,
            reason,
            now,
        )
        .await?;
    }
    for harness in &previous_auth {
        if current_auth
            .iter()
            .any(|(new_harness, _, _, _)| new_harness == harness)
        {
            continue;
        }
        crate::opencode_login::close_episode_in_tx(
            &mut *conn,
            machine_id,
            harness,
            crate::opencode_login::HARNESS,
            now,
        )
        .await?;
    }
    // Пуши могли быть выключены при открытии эпизода: при следующем отчёте попробуем снова.
    crate::opencode_login::push_pending_episodes_in_tx(&mut *conn, machine_id).await?;
    let mut relabelled = Vec::new();
    let mut bump_keys = std::collections::BTreeSet::new();
    let mut scope_keys = std::collections::BTreeSet::new();
    let mut affected_pairs = std::collections::BTreeSet::new();
    let model_ids = |models: &serde_json::Value| -> Vec<String> {
        models
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(|id| id.as_str()).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let old_by_harness: std::collections::BTreeMap<String, (String, String, Vec<String>)> =
        previous_harnesses
            .iter()
            .map(|(harness, provider, account, models)| {
                (
                    harness.clone(),
                    (provider.clone(), account.clone(), model_ids(models)),
                )
            })
            .collect();
    let new_by_harness: std::collections::BTreeMap<String, (String, String, Vec<String>)> =
        report
            .harnesses
            .iter()
            .map(|h| {
                let account = reported_account(&previous_accounts, h);
                (
                    h.harness.clone(),
                    (
                        h.provider.clone(),
                        account.to_owned(),
                        h.models.iter().map(|m| m.id.clone()).collect(),
                    ),
                )
            })
            .collect();
    let historical_harnesses = historical_lookup_harnesses(&old_by_harness, &new_by_harness);
    let extant_keys = if historical_harnesses.is_empty() {
        std::collections::BTreeMap::new()
    } else {
        extant_binding_keys_in_tx(&mut *conn, owner_id, machine_id, &historical_harnesses).await?
    };
    let listed_keys_for =
        |harness: &str, models: &[String]| -> std::collections::BTreeSet<crate::quota_identity::BindingKey> {
            let mut groups = std::collections::BTreeSet::new();
            if crate::quota_identity::is_multi_provider_harness(harness) {
                for model in models {
                    if let Some((prefix, _)) = crate::quota_identity::split_model_prefix(model)
                        && let Ok(key) = crate::quota_identity::BindingKey::new(
                            machine_id,
                            harness,
                            crate::quota_identity::ProviderGroup::Prefix(prefix.to_owned()),
                        )
                    {
                        groups.insert(key);
                    }
                }
            } else if let Ok(key) = crate::quota_identity::BindingKey::new(
                machine_id,
                harness,
                crate::quota_identity::ProviderGroup::Native,
            ) {
                groups.insert(key);
            }
            groups
        };
    let keys_for = |harness: &str, models: &[String]| -> Vec<crate::quota_identity::BindingKey> {
        let mut groups = listed_keys_for(harness, models);
        if let Some(extant) = extant_keys.get(harness) {
            groups.extend(extant.iter().cloned());
        }
        groups.into_iter().collect()
    };
    let grouped_models =
        |harness: &str, models: &[String]| -> std::collections::BTreeMap<
            crate::quota_identity::ProviderGroup,
            Vec<String>,
        > {
            let mut groups = std::collections::BTreeMap::new();
            if crate::quota_identity::is_multi_provider_harness(harness) {
                for model in models {
                    if let Some((prefix, _)) = crate::quota_identity::split_model_prefix(model) {
                        groups
                            .entry(crate::quota_identity::ProviderGroup::Prefix(
                                prefix.to_owned(),
                            ))
                            .or_insert_with(Vec::new)
                            .push(model.clone());
                    }
                }
            } else {
                groups.insert(
                    crate::quota_identity::ProviderGroup::Native,
                    models.to_vec(),
                );
            }
            groups
        };
    let add_pairs = |harness: &str,
                     provider: &str,
                     account: &str,
                     models: &[String],
                     out: &mut std::collections::BTreeSet<
                         crate::quota_identity::QuotaPair,
                     >| {
        if !canterlot_proto::limits::valid_account(account) {
            return;
        }
        if crate::subscription_registry::by_id(provider).is_some()
            && let Ok(pair) = crate::quota_identity::QuotaPair::new(provider, account)
        {
            out.insert(pair);
        }
        for model in models {
            let subscription = match crate::quota_identity::auto_subscription(harness, model) {
                crate::quota_identity::AutoSubscription::Subscription(id) => Some(id),
                _ => crate::subscription_registry::subscription_of(harness, model)
                    .map(|subscription| subscription.id),
            };
            if let Some(id) = subscription
                && let Ok(pair) = crate::quota_identity::QuotaPair::new(id, account)
            {
                out.insert(pair);
            }
        }
    };
    let mut harness_names: std::collections::BTreeSet<String> =
        old_by_harness.keys().cloned().collect();
    harness_names.extend(new_by_harness.keys().cloned());
    for harness in harness_names {
        let old = old_by_harness.get(&harness);
        let new = new_by_harness.get(&harness);
        match (old, new) {
            (Some((old_provider, old_account, old_models)), Some((new_provider, new_account, new_models))) => {
                if old_account != new_account {
                    relabelled.push((
                        harness.clone(),
                        old_account.clone(),
                        new_account.clone(),
                    ));
                }
                if old_provider != new_provider || old_account != new_account {
                    let keys = keys_for(&harness, old_models)
                        .into_iter()
                        .chain(keys_for(&harness, new_models))
                        .collect::<Vec<_>>();
                    bump_keys.extend(keys.iter().cloned());
                    scope_keys.extend(keys);
                    add_pairs(
                        &harness,
                        old_provider,
                        old_account,
                        old_models,
                        &mut affected_pairs,
                    );
                    add_pairs(
                        &harness,
                        new_provider,
                        new_account,
                        new_models,
                        &mut affected_pairs,
                    );
                } else {
                    let old_groups = grouped_models(&harness, old_models);
                    let new_groups = grouped_models(&harness, new_models);
                    let groups: std::collections::BTreeSet<_> =
                        old_groups.keys().chain(new_groups.keys()).cloned().collect();
                    for group in groups {
                        let mut old_list = old_groups.get(&group).cloned().unwrap_or_default();
                        let mut new_list = new_groups.get(&group).cloned().unwrap_or_default();
                        old_list.sort();
                        new_list.sort();
                        if old_list == new_list {
                            continue;
                        }
                        if let Ok(key) = crate::quota_identity::BindingKey::new(
                            machine_id,
                            &harness,
                            group,
                        ) {
                            bump_keys.insert(key.clone());
                            scope_keys.insert(key);
                        }
                        add_pairs(
                            &harness,
                            old_provider,
                            old_account,
                            &old_list,
                            &mut affected_pairs,
                        );
                        add_pairs(
                            &harness,
                            new_provider,
                            new_account,
                            &new_list,
                            &mut affected_pairs,
                        );
                    }
                }
            }
            (Some((old_provider, old_account, old_models)), None) => {
                let keys = keys_for(&harness, old_models);
                bump_keys.extend(keys.iter().cloned());
                scope_keys.extend(keys);
                add_pairs(
                    &harness,
                    old_provider,
                    old_account,
                    old_models,
                    &mut affected_pairs,
                );
            }
            (None, Some((new_provider, new_account, new_models))) => {
                let listed = listed_keys_for(&harness, new_models);
                scope_keys.extend(keys_for(&harness, new_models));
                if let Some(extant) = extant_keys.get(&harness) {
                    bump_keys.extend(
                        extant
                            .iter()
                            .filter(|key| !listed.contains(*key))
                            .cloned(),
                    );
                }
                add_pairs(
                    &harness,
                    new_provider,
                    new_account,
                    new_models,
                    &mut affected_pairs,
                );
            }
            (None, None) => {}
        }
    }
    if !bump_keys.is_empty() {
        let keys: Vec<_> = bump_keys.into_iter().collect();
        crate::quota_store::bump_binding_generations_in_tx(&mut *conn, owner_id, &keys)
            .await
            .map_err(|error| match error {
                crate::quota_store::QuotaStoreError::Db(error) => error,
                other => sqlx::Error::Protocol(other.to_string()),
            })?;
    }
    let scope_keys: Vec<_> = scope_keys.into_iter().collect();
    let affected_pairs: Vec<_> = affected_pairs.into_iter().collect();
    let released = crate::crunch::reconcile_machine_catalog_in_tx(
        &mut *conn,
        owner_id,
        machine_id,
        &scope_keys,
        &affected_pairs,
        &relabelled,
        now,
        correlation_id,
    )
    .await?;
    let missing = missing_harnesses(&report, &capabilities);
    sqlx::query("update machines set missing_harnesses=$2 where id=$1")
        .bind(machine_id)
        .bind(sqlx::types::Json(&missing))
        .execute(&mut *conn)
        .await?;
    let versions_enabled = capabilities
        .iter()
        .any(|capability| capability == crate::session::CAPABILITY_CLI_VERSIONS_V1);
    crate::machine_updates::generate_in_tx(
        &mut *conn,
        owner_id,
        machine_id,
        &harness_state,
        &report,
        versions_enabled,
        correlation_id,
    )
    .await?;
    let mut updates = Vec::new();
    for (id, harness, old_title, old_provider) in previous {
        let current = report.harnesses.iter().find(|h| h.harness == harness);
        let title = current.map_or("Неизвестный харнесс", |h| {
            h.title.as_str()
        });
        let provider = current.map_or("", |h| h.provider.as_str());
        if title != old_title || provider != old_provider {
            let payload = crate::conversations::attribute_payload(&mut *conn, owner_id, id).await?;
            crate::conversations::append(
                &mut *conn,
                Scope::Conversation { id },
                "conversation_updated",
                Some(id),
                payload.clone(),
                correlation_id,
            )
            .await?;
            updates.push((id, payload));
        }
    }
    for (id, payload) in updates {
        crate::conversations::append(
            &mut *conn,
            Scope::Conversations { owner_id },
            "conversation_updated",
            Some(id),
            payload,
            correlation_id,
        )
        .await?;
    }
    crate::limits::emit_offered_changed(&mut *conn, owner_id, &offered, correlation_id).await?;
    emit(&mut *conn,owner_id,"machine_report_updated",json!({"machine_id":machine_id,"worker_version":report.worker_version,"capabilities":capabilities,"limits_ok":report.max_attachment_bytes==MAX_ATTACHMENT_BYTES&&report.max_attachments_per_input as usize==MAX_ATTACHMENTS_PER_INPUT,"home_dir":(!report.home_dir.is_empty()).then_some(&report.home_dir),"missing_harnesses":missing}),correlation_id).await?;
    let declarations_changed = previous_source_signature != current_source_signature
        || previous_launch_signature != current_launch_signature;
    Ok((
        released,
        poll_changed || declarations_changed,
        report_scopes,
        restore_generation,
        effective_sources,
    ))
        })
    })
    .await?;
    if let Some(guard) = &apply_guard {
        let _ = guard
            .registry
            .publish_report_scope(
                machine_id,
                guard.link,
                Some(guard.token),
                result.2,
                crate::session::ReportScopePublication {
                    owner_id,
                    restore_generation: result.3,
                    native_catalog,
                    effective_sources: result.4,
                },
                invalid_shutdown_scope,
            )
            .await;
    }
    drop(apply_guard);
    if result.1 {
        crate::go_usage::notify_poll_demand();
    }
    Ok(result.0)
}
/// Метка харнесса, которую отчёт делает сохранённой. Воркер с учётными записями всегда
/// называет метку явно, в том числе `owner`; пустая метка значит воркер старше учётных
/// записей или откатившийся, и такой отчёт не меняет прежде сохранённую метку (для харнесса,
/// которого ещё не было, это `owner`). Так факты без метки продолжают отбрасываться, пока
/// машина объявляла чужую запись, и не попадают в данные `owner`. Негодная непустая метка
/// читается как `owner`.
fn reported_account<'a>(
    previous: &'a [(String, String, String)],
    harness: &'a canterlot_proto::worker::v1::HarnessInfo,
) -> &'a str {
    if harness.account.is_empty() {
        return previous
            .iter()
            .find(|(name, _, _)| *name == harness.harness)
            .map_or(canterlot_proto::limits::OWNER_ACCOUNT, |(_, _, account)| {
                account.as_str()
            });
    }
    if canterlot_proto::limits::valid_account(&harness.account) {
        harness.account.as_str()
    } else {
        canterlot_proto::limits::OWNER_ACCOUNT
    }
}

/// Машинный `cpu_permille` нормирован на всю машину, поэтому 1000 — его потолок.
/// Битые счётчики исполнений отбрасываются по одному в `sanitize_executions`.
fn validate(metrics: &MachineMetrics) -> Option<&'static str> {
    if metrics.cpu_permille > 1000 {
        return Some("cpu_permille");
    }
    if metrics.executions.len() > MAX_METRICS_EXECUTIONS {
        return Some("executions_bound");
    }
    if metrics.mem_available_bytes > metrics.mem_total_bytes {
        return Some("memory_range");
    }
    for d in &metrics.disks {
        if d.label != "data"
            && !d.label.strip_prefix("root_").is_some_and(|n| {
                !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u32>().is_ok()
            })
        {
            return Some("disk_label");
        }
        if d.free_bytes > d.total_bytes {
            return Some("disk_range");
        }
    }
    if [
        metrics.machine_time_ms,
        metrics.mem_total_bytes,
        metrics.mem_available_bytes,
    ]
    .into_iter()
    .any(|n| n > i64::MAX as u64)
        || [
            metrics.cpu_cores,
            metrics.load1_centi,
            metrics.load5_centi,
            metrics.load15_centi,
        ]
        .into_iter()
        .any(|n| n > i32::MAX as u32)
    {
        return Some("counter_overflow");
    }
    None
}
/// `cpu_permille` исполнения — тысячные доли одного ядра, сумма по его дереву
/// процессов, поэтому многопоточный CLI или сборка даёт больше 1000
/// (2400 = 2,4 ядра). Принимаем все ядра машины и 5% на дрожание замера.
fn execution_cpu_limit(cpu_cores: u32) -> u64 {
    u64::from(cpu_cores.max(1)) * 1000 * 105 / 100
}
/// Сломанный счётчик повторяется в каждой выборке; предупреждаем редко.
const DROPPED_EXECUTIONS_WARN: Duration = Duration::from_secs(300);
fn warn_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.saturating_duration_since(last) >= DROPPED_EXECUTIONS_WARN)
}
fn warn_dropped_executions(dropped: usize) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let now = Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if warn_due(*last, now) {
        *last = Some(now);
        tracing::warn!(
            kind = "machine_metrics_execution_dropped",
            reason = "execution_counter",
            dropped,
            "metrics execution dropped"
        );
    }
}
/// Одна битая запись исполнения не повод выбрасывать машину, память, диски и
/// остальные исполнения: отбрасываем только её.
fn sanitize_executions(metrics: &mut MachineMetrics) -> usize {
    let limit = execution_cpu_limit(metrics.cpu_cores);
    let before = metrics.executions.len();
    metrics
        .executions
        .retain(|e| u64::from(e.cpu_permille) <= limit && e.rss_bytes <= i64::MAX as u64);
    before - metrics.executions.len()
}
fn ignored(reason: &'static str) -> MetricsOutcome {
    tracing::warn!(kind = "machine_metrics_ignored", reason, "metrics ignored");
    MetricsOutcome::Ignored(reason)
}
pub async fn apply_metrics(
    pool: &PgPool,
    owner_id: Uuid,
    machine_id: Uuid,
    m: &MachineMetrics,
    correlation_id: Uuid,
) -> Result<MetricsOutcome, sqlx::Error> {
    let sample = SampleTime::capture(None, machine_id, m.machine_time_ms);
    apply_metrics_with_registry(pool, owner_id, machine_id, m, None, sample, correlation_id).await
}

/// Границы правдоподобия проверяем в часах хаба на момент приёма.
const SAMPLE_TIME_MAX_AGE: TimeDelta = TimeDelta::hours(24);
// Замер смещения включает задержку передачи. Допускаем небольшую
// погрешность сверки, но не скачок часов на минуты.
pub(crate) const SAMPLE_TIME_MAX_AHEAD: TimeDelta = TimeDelta::seconds(5);

/// Для уже записанных выборок проверяем исходный приём даже после того,
/// как часы хаба догнали ошибочную отметку. У старых строк приёма может не быть.
pub(crate) fn trusted_observation(
    observed: Option<DateTime<Utc>>,
    received: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let reference = received.map_or(now, |at| at.min(now));
    observed.filter(|at| *at - reference <= SAMPLE_TIME_MAX_AHEAD)
}

/// Время выборки в часах хаба: смещение сеанса, если оно известно, иначе
/// собственные часы выборки в пределах правдоподобия. Нулевая или нелепая
/// отметка не даёт даже приблизительного времени наблюдения.
pub(crate) fn sample_observed_at(
    registry: Option<&Registry>,
    machine_id: Uuid,
    machine_ms: u64,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if machine_ms == 0 {
        return None;
    }
    let mapped = registry
        .and_then(|registry| registry.to_hub_time(machine_id, machine_ms))
        .or_else(|| {
            i64::try_from(machine_ms)
                .ok()
                .and_then(DateTime::from_timestamp_millis)
        });
    mapped.filter(|at| *at >= now - SAMPLE_TIME_MAX_AGE && *at <= now + SAMPLE_TIME_MAX_AHEAD)
}

/// Время фиксируется при приёме, а не при освобождении очереди записи.
#[derive(Clone, Copy)]
pub struct SampleTime {
    received: DateTime<Utc>,
    observed: Option<DateTime<Utc>>,
    link: Option<crate::session::ReportLink>,
}

impl SampleTime {
    pub(crate) fn capture(
        source: Option<(&Registry, crate::session::ReportLink)>,
        machine: Uuid,
        millis: u64,
    ) -> Self {
        let received = Utc::now();
        let observed = sample_observed_at(source.map(|(r, _)| r), machine, millis, received);
        Self {
            received,
            observed,
            link: source.map(|(_, link)| link),
        }
    }
}

pub(crate) async fn apply_metrics_with_registry(
    pool: &PgPool,
    owner_id: Uuid,
    machine_id: Uuid,
    m: &MachineMetrics,
    registry: Option<&Registry>,
    sample: SampleTime,
    correlation_id: Uuid,
) -> Result<MetricsOutcome, sqlx::Error> {
    if let Some(reason) = validate(m) {
        return Ok(ignored(reason));
    }
    let m = {
        let mut metrics = m.clone();
        let dropped = sanitize_executions(&mut metrics);
        if dropped > 0 {
            warn_dropped_executions(dropped);
        }
        metrics
    };
    let mut ids = Vec::new();
    for e in &m.executions {
        let Ok(id) = Uuid::parse_str(&e.execution_id) else {
            return Ok(ignored("execution_id"));
        };
        ids.push(id);
    }
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != m.executions.len() {
        return Ok(ignored("duplicate_execution"));
    }
    let observed_at = sample.observed;
    let registry = registry.cloned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
    machine(&mut *conn, owner_id, machine_id).await?;
    if let (Some(registry), Some(link)) = (&registry, sample.link)
        && !registry.report_link_is_current(machine_id, link) {
        return Ok(ignored("replaced_connection"));
    }
    let owned:i64=sqlx::query_scalar("select count(*) from executions e join conversations c on c.id=e.conversation_id where e.id=any($1) and c.machine_id=$2 and c.owner_id=$3").bind(&ids).bind(machine_id).bind(owner_id).fetch_one(&mut *conn).await?;
    if owned as usize != ids.len() {
        return Ok(ignored("foreign_execution"));
    }
    let disks: Vec<_> = m
        .disks
        .iter()
        .map(|d| json!({"label":d.label,"total_bytes":d.total_bytes,"free_bytes":d.free_bytes}))
        .collect();
    let executions:Vec<_>=m.executions.iter().map(|e| {
        let mut row = json!({"execution_id":e.execution_id,"alive":e.alive,"cpu_permille":e.cpu_permille,"rss_bytes":e.rss_bytes});
        if let Some(valid) = e.cpu_valid {
            row["cpu_valid"] = json!(valid);
        }
        if let Some(alive) = e.cli_alive {
            row["cli_alive"] = json!(alive);
        }
        if let Some(descendants) = e.descendants {
            row["descendants"] = json!(descendants);
        }
        row
    }).collect();
    // Свежесть стража и будильников — время самой выборки, а не приёма:
    // задержанный отчёт не должен выглядеть свежим.
    // Сырые часы сравнимы только в одном сеансе. Ноль сообщает об
    // отсутствии времени и не оставляет прежнюю выборку свежей.
    let stored = sqlx::query(
        "insert into machine_metrics(
            machine_id,machine_time_ms,cpu_cores,cpu_permille,mem_total_bytes,mem_available_bytes,
            load1_centi,load5_centi,load15_centi,disks,executions,observed_at,received_at,sample_link)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
         on conflict(machine_id) do update set
            received_at=excluded.received_at,sample_link=excluded.sample_link,invalidated=false,
            observed_at=excluded.observed_at,machine_time_ms=excluded.machine_time_ms,
            cpu_cores=excluded.cpu_cores,cpu_permille=excluded.cpu_permille,
            mem_total_bytes=excluded.mem_total_bytes,mem_available_bytes=excluded.mem_available_bytes,
            load1_centi=excluded.load1_centi,load5_centi=excluded.load5_centi,load15_centi=excluded.load15_centi,
            disks=excluded.disks,executions=excluded.executions
         where machine_metrics.sample_link is distinct from excluded.sample_link
            or excluded.machine_time_ms=0
            or machine_metrics.machine_time_ms<excluded.machine_time_ms
            or (excluded.observed_at is not null and (machine_metrics.observed_at is null
                or machine_metrics.observed_at > machine_metrics.received_at + $15::bigint * interval '1 second'))")
        .bind(machine_id).bind(m.machine_time_ms as i64)
        .bind(m.cpu_cores as i32).bind(m.cpu_permille as i32)
        .bind(m.mem_total_bytes as i64).bind(m.mem_available_bytes as i64)
        .bind(m.load1_centi as i32).bind(m.load5_centi as i32).bind(m.load15_centi as i32)
        .bind(json!(disks)).bind(json!(executions)).bind(observed_at)
        .bind(sample.received).bind(sample.link.map(|link| link.key))
        .bind(SAMPLE_TIME_MAX_AHEAD.num_seconds())
        .execute(&mut *conn).await?.rows_affected();
    if stored == 0 {
        return Ok(ignored("stale_sample"));
    }
    // Занятость после хода считается по настоящему id исполнения: две выборки подряд
    // выше порога; пропуск в отчёте сбрасывает серию.
    for e in &m.executions {
        let Ok(id) = Uuid::parse_str(&e.execution_id) else {
            continue;
        };
        let busy = observed_at.is_some() && e.alive && e.cpu_permille >= 150;
        if busy {
            sqlx::query(
                "update executions set cpu_busy_streak=cpu_busy_streak+1,
                     cpu_busy_first_at=coalesce(cpu_busy_first_at,$2)
                 where id=$1",
            )
            .bind(id)
            .bind(observed_at)
            .execute(&mut *conn)
            .await?;
        } else {
            sqlx::query(
                "update executions set cpu_busy_streak=0,cpu_busy_first_at=null where id=$1",
            )
            .bind(id)
            .execute(&mut *conn)
            .await?;
        }
    }
    sqlx::query(
        "update executions e set cpu_busy_streak=0,cpu_busy_first_at=null
         from conversations c
         where c.id=e.conversation_id and c.machine_id=$1 and e.id<>all($2)
           and (e.cpu_busy_streak<>0 or e.cpu_busy_first_at is not null)",
    )
    .bind(machine_id)
    .bind(&ids)
    .execute(&mut *conn)
    .await?;
    emit(&mut *conn, owner_id, "machine_metrics", json!({
        "machine_id": machine_id,
        "observed_at": observed_at.map(crate::conversations::time),
        "received_at": crate::conversations::time(sample.received),
        "machine_time_ms": m.machine_time_ms,
        "cpu_cores": m.cpu_cores, "cpu_permille": m.cpu_permille,
        "mem_total_bytes": m.mem_total_bytes, "mem_available_bytes": m.mem_available_bytes,
        "load1_centi": m.load1_centi, "load5_centi": m.load5_centi, "load15_centi": m.load15_centi,
        "disks": disks, "executions": executions
    }),correlation_id).await?;
    // Сторож машины проверяет взведённые будильники этой машины на каждом свежем отчёте.
    // Выборка могла быть снята раньше приёма: оба условия сверяются с её временем.
    if let Some(at) = observed_at {
        crate::session_tools::alarms::evaluate_machine_in_tx(
            &mut *conn, machine_id, &m, at, Utc::now(), correlation_id,
        ).await?;
    }
    Ok(MetricsOutcome::Stored)
        })
    })
    .await
}
async fn emit(
    conn: &mut PgConnection,
    owner_id: Uuid,
    kind: &'static str,
    payload: serde_json::Value,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    events::append(
        conn,
        NewEvent {
            scope: Scope::Machines { owner_id },
            kind,
            conversation_id: None,
            execution_id: None,
            payload,
            correlation_id,
        },
    )
    .await?;
    Ok(())
}
fn availability(a: Availability) -> &'static str {
    match a {
        Availability::Available => "available",
        Availability::Degraded => "degraded",
        Availability::Unavailable => "unavailable",
    }
}
pub async fn project_availability(
    pool: &PgPool,
    registry: &Registry,
    correlation_id: Uuid,
) -> Result<usize, sqlx::Error> {
    project(pool, Some(registry), correlation_id).await
}
async fn project(
    pool: &PgPool,
    registry: Option<&Registry>,
    correlation_id: Uuid,
) -> Result<usize, sqlx::Error> {
    let registry = registry.cloned();
    let detached = registry
        .as_ref()
        .map(Registry::disconnects)
        .unwrap_or_default();
    let clear_registry = registry.clone();
    let clear_detached = detached.clone();
    // Решение о доступности принимается по реестру до транзакции: снимок очереди,
    // принятый позже (быстрое переподключение), очистка не трогает.
    let decided_at = Utc::now();
    let result = crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            let rows: Vec<(Uuid, Uuid, String, String, Option<String>)> = sqlx::query_as(
                "select id,owner_id,availability,role,runner_availability from machines
                 order by id for no key update",
            )
            .fetch_all(&mut *conn)
            .await?;
            // Во время остановки хаба потоки сеансов кончаются штатно: пустой реестр
            // здесь не обрыв и не повод закрывать ожидающие задания.
            if registry.as_ref().is_some_and(Registry::is_shutting_down) {
                return Ok(0);
            }
            let mut changes = Vec::new();
            // Раннер сообщает клиентам свой словарь (online, offline, unknown) с возрастом
            // наблюдения; прежняя колонка `availability` у него по-прежнему идёт по сеансу
            // воркера (аренды, простои), но отдельного события не даёт.
            let mut runner_changes = Vec::new();
            for (id, owner, old, role, old_runner) in rows {
                let new = registry
                    .as_ref()
                    .map_or("unavailable", |r| availability(r.availability(id)));
                // Отметка обрыва пишется, даже если машина успела вернуться: иначе
                // короткий обрыв не оставил бы следа и задание пережило бы его.
                let detached_at = detached
                    .iter()
                    .find(|(machine, _)| *machine == id)
                    .map(|(_, at)| *at);
                let invalidated = if registry.is_none() || detached_at.is_some() || (old != new && new == "unavailable") {
                    sqlx::query("update machine_metrics set invalidated=true where machine_id=$1
                        and not invalidated and ($2::timestamptz is null or received_at is null or received_at <= $2)")
                        .bind(id).bind(detached_at).execute(&mut *conn).await?.rows_affected() != 0
                } else { false };
                if old != new || detached_at.is_some() {
                    // `disconnected_at` — уход по живому реестру. Первый проход после старта
                    // хаба идёт без реестра: это неизвестность, а не обрыв, и задание
                    // автопродолжения после перезапуска хаба не должно её принять за обрыв.
                    sqlx::query(
                        "update machines set availability=$2,availability_at=clock_timestamp(),
                           disconnected_at=case
                             when $4::timestamptz is not null
                               then greatest(coalesce(disconnected_at,$4),$4)
                             when $3 and $2='unavailable'
                               then clock_timestamp() else disconnected_at end
                         where id=$1",
                    )
                    .bind(id)
                    .bind(new)
                    .bind(registry.is_some())
                    .bind(detached_at)
                    .execute(&mut *conn)
                    .await?;
                    if old != new || invalidated {
                        changes.push((owner, id, new, role == crate::machines::ROLE_RUNNER, invalidated));
                    }
                }
                if role == crate::machines::ROLE_RUNNER {
                    // Первый разбор после старта хаба реестра не имеет: доступность неизвестна.
                    let (state, observed_at) = match registry.as_ref() {
                        Some(registry) => {
                            crate::machines::runner_availability_of(
                                &mut *conn,
                                registry,
                                id,
                                Utc::now(),
                            )
                            .await?
                        }
                        None => (crate::machines::RunnerAvailability::Unknown, None),
                    };
                    if old_runner.as_deref() != Some(state.as_str()) {
                        // Время хаба, с которого раннер `offline`; любое другое состояние
                        // его снимает. Правило этапа C отсчитывает от него десять минут.
                        sqlx::query(
                            "update machines set runner_availability=$2,
                                    runner_offline_since=case when $2='offline'
                                        then clock_timestamp() end
                             where id=$1",
                        )
                        .bind(id)
                        .bind(state.as_str())
                        .execute(&mut *conn)
                        .await?;
                        runner_changes.push((owner, id, state.as_str(), observed_at));
                    }
                }
            }
            changes.sort_unstable();
            runner_changes.sort_unstable_by_key(|change| (change.0, change.1));
            for &(owner, id, new, is_runner, invalidated) in &changes {
                if new == "unavailable" {
                    crate::leases::clear_in_tx(&mut *conn, owner, id, decided_at, correlation_id)
                        .await?;
                }
                if !is_runner {
                    let mut payload = json!({"machine_id":id,"availability":new});
                    if invalidated {
                        payload["metrics_invalidated"] = json!(true);
                    } else if new == "unavailable" {
                        // Без поля клиент считает прежний замер устаревшим. Исключение —
                        // замер нового сеанса, уже принятый после отложенного обрыва.
                        let survived: bool = sqlx::query_scalar(
                            "select exists(select 1 from machine_metrics where machine_id=$1 and not invalidated)",
                        )
                        .bind(id)
                        .fetch_one(&mut *conn)
                        .await?;
                        if survived {
                            payload["metrics_invalidated"] = json!(false);
                        }
                    }
                    emit(
                        &mut *conn,
                        owner,
                        "machine_availability_changed",
                        payload,
                        correlation_id,
                    )
                    .await?;
                }
            }
            for &(owner, id, state, observed_at) in &runner_changes {
                let mut payload = json!({"machine_id":id,"availability":state});
                if let Some(at) = observed_at {
                    payload["observed_at"] =
                        json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
                }
                emit(
                    &mut *conn,
                    owner,
                    "machine_availability_changed",
                    payload,
                    correlation_id,
                )
                .await?;
            }
            Ok(changes.len() + runner_changes.len())
        })
    })
    .await;
    if result.is_ok()
        && let Some(registry) = clear_registry
    {
        registry.clear_disconnects(&clear_detached);
    }
    result
}

pub async fn run_status_projection(
    pool: PgPool,
    registry: Registry,
    shutdown: watch::Receiver<bool>,
) {
    run_status_projection_with(pool, registry, Default::default(), shutdown).await
}

/// Сроки проекции доступности машин. Боевые значения дают `Default`; тесты сжимают
/// их, не меняя формы: пауза захвата так же растёт вдвое.
#[derive(Clone, Copy, Debug)]
pub struct StatusProjectionTimers {
    /// Пауза между захватами замка после сбоя.
    pub backoff: crate::singleton::Backoff,
    /// Плановый пересчёт доступности помимо изменений сеансов.
    pub tick: std::time::Duration,
}

impl Default for StatusProjectionTimers {
    fn default() -> Self {
        Self {
            backoff: Default::default(),
            tick: std::time::Duration::from_secs(5),
        }
    }
}

pub async fn run_status_projection_with(
    pool: PgPool,
    registry: Registry,
    timers: StatusProjectionTimers,
    shutdown: watch::Receiver<bool>,
) {
    let first_acquire = std::sync::atomic::AtomicBool::new(true);
    crate::singleton::supervise_with(
        &pool,
        "machine_status",
        timers.backoff,
        shutdown,
        || async {
            let first = first_acquire.load(std::sync::atomic::Ordering::Relaxed);
            if crate::diagnostics::history::sweep(&pool,&registry).await.is_err(){
                tracing::warn!(kind="diagnostic_sweep_failed","diagnostic history sweep failed");
            }
            if project(
                &pool,
                if first { None } else { Some(&registry) },
                Uuid::now_v7(),
            )
            .await
            .is_err()
            {
                tracing::warn!(
                    kind = "machine_status_database",
                    "initial projection failed"
                );
                return;
            }
            // Только успешный проход без реестра подтверждает, что перезапуск хаба
            // разобран и дальше можно судить об обрывах.
            if first {
                first_acquire.store(false, std::sync::atomic::Ordering::Relaxed);
            }
            let mut changes = registry.subscribe_changes();
            let mut tick = tokio::time::interval(timers.tick);
            let mut sweep = tokio::time::interval(Duration::from_secs(300));
            sweep.tick().await;
            loop {
                tokio::select! {_=tick.tick()=>{},_=changes.recv()=>{},_=sweep.tick()=>{
                    if crate::diagnostics::history::sweep(&pool,&registry).await.is_err() {
                        tracing::warn!(kind="diagnostic_sweep_failed","diagnostic history sweep failed");
                    }
                }}
                if project_availability(&pool, &registry, Uuid::now_v7())
                    .await
                    .is_err()
                {
                    tracing::warn!(kind = "machine_status_database", "projection failed");
                }
            }
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn sample_time_checks_skew_at_receipt_before_write_lag() {
        let received = DateTime::from_timestamp_millis(100_000_000).unwrap();
        let sample = |ms| sample_observed_at(None, Uuid::nil(), ms, received);
        assert_eq!(sample(0), None);
        assert_eq!(sample(1), None);
        assert_eq!(sample(100_003_000), Some(received + TimeDelta::seconds(3)));
        assert_eq!(sample(100_120_000), None);
        let later = received + TimeDelta::minutes(3);
        assert_eq!(
            trusted_observation(
                Some(received + TimeDelta::minutes(2)),
                Some(received),
                later
            ),
            None
        );
    }

    #[test]
    fn dropped_execution_warning_is_rate_limited() {
        let now = Instant::now();
        assert!(warn_due(None, now), "первое предупреждение проходит");
        assert!(
            !warn_due(Some(now), now + Duration::from_secs(1)),
            "следующая выборка не повторяет предупреждение"
        );
        assert!(warn_due(Some(now), now + DROPPED_EXECUTIONS_WARN));
    }

    #[test]
    fn execution_cpu_limit_allows_all_cores_with_jitter() {
        assert_eq!(execution_cpu_limit(0), 1050);
        assert_eq!(execution_cpu_limit(36), 37800);
    }

    #[test]
    fn historical_lookup_only_for_catalog_membership_changes() {
        use std::collections::BTreeMap;
        let entry = |provider: &str, account: &str, models: &[&str]| {
            (
                provider.to_owned(),
                account.to_owned(),
                models.iter().map(|model| (*model).to_owned()).collect(),
            )
        };
        let old = BTreeMap::from([
            ("pi".to_owned(), entry("pi", "work", &["openai-codex/a"])),
            ("codex".to_owned(), entry("codex", "work", &["gpt"])),
        ]);
        assert!(historical_lookup_harnesses(&old, &old.clone()).is_empty());
        let list_only = BTreeMap::from([
            (
                "pi".to_owned(),
                entry("pi", "work", &["openai-codex/a", "kimi-coding/k3"]),
            ),
            ("codex".to_owned(), entry("codex", "work", &["gpt"])),
        ]);
        assert!(historical_lookup_harnesses(&old, &list_only).is_empty());
        let account = BTreeMap::from([
            ("pi".to_owned(), entry("pi", "other", &["openai-codex/a"])),
            ("codex".to_owned(), entry("codex", "work", &["gpt"])),
        ]);
        assert_eq!(
            historical_lookup_harnesses(&old, &account),
            vec!["pi".to_owned()]
        );
        let provider = BTreeMap::from([
            ("pi".to_owned(), entry("pi", "work", &["openai-codex/a"])),
            ("codex".to_owned(), entry("claude", "work", &["gpt"])),
        ]);
        assert_eq!(
            historical_lookup_harnesses(&old, &provider),
            vec!["codex".to_owned()]
        );
        let removed = BTreeMap::from([("codex".to_owned(), entry("codex", "work", &["gpt"]))]);
        assert_eq!(
            historical_lookup_harnesses(&old, &removed),
            vec!["pi".to_owned()]
        );
        let added = BTreeMap::from([
            ("pi".to_owned(), entry("pi", "work", &["openai-codex/a"])),
            ("codex".to_owned(), entry("codex", "work", &["gpt"])),
            (
                "opencode".to_owned(),
                entry("opencode", "work", &["opencode-go/x"]),
            ),
        ]);
        assert_eq!(
            historical_lookup_harnesses(&old, &added),
            vec!["opencode".to_owned()]
        );
    }
}
