//! Приём отчётов о квотах через управляющий поток и повтор журнала через поток данных.
//! Все показания и профили синтетические.

#[path = "g1_live_reports/wire.rs"]
mod wire;

use canterlot_hub::{
    db, events, installation,
    limits::{self, ProviderLimits},
    machines, testkit,
};
use canterlot_proto::{
    go_declarations::{SCHEMA_VERSION, valid_declarations},
    worker::v1::{control_up::Msg as Up, record_body::Body, *},
};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{PgPool, postgres::PgListener};
use uuid::Uuid;
use wire::{Peer, WAIT, within};

const GO: &str = "opencode";
const CLAUDE: &str = "claude";
const MODEL: &str = "opencode-go/deepseek-v4.1-flash";

async fn start(pool: &PgPool) -> testkit::TestHub {
    testkit::spawn_test_hub_with(
        pool.clone(),
        testkit::TestHubOptions {
            // Старый адрес согласуется только при включённой возможности Go.
            go_usage_poll: Some(canterlot_hub::go_usage::GoUsageSchedulerConfig {
                tick: std::time::Duration::from_secs(3600),
                startup_invalidate: false,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
}

fn catalog(accounts: &[(&str, &str)]) -> MachineReport {
    MachineReport {
        worker_version: "1.78.1".into(),
        allowed_roots: vec!["/tmp".into()],
        containment: "process_group".into(),
        os: "linux".into(),
        max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
        harnesses: accounts
            .iter()
            .map(|&(provider, account)| HarnessInfo {
                harness: provider.into(),
                provider: provider.into(),
                title: provider.into(),
                account: account.into(),
                permission_modes: vec!["bypass".into()],
                models: vec![ModelInfo {
                    id: if provider == GO { MODEL } else { "synthetic" }.into(),
                    title: "Test model".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

async fn clock(pool: &PgPool) -> DateTime<Utc> {
    sqlx::query_scalar("select date_trunc('milliseconds',clock_timestamp())")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn millis(at: DateTime<Utc>) -> u64 {
    at.timestamp_millis().try_into().unwrap()
}

fn observation(
    provider: &str,
    account: &str,
    window: LimitWindow,
    used: u32,
    at: DateTime<Utc>,
) -> LimitObservation {
    LimitObservation {
        provider: provider.into(),
        account: account.into(),
        window: window as i32,
        used_permille: used,
        observed_machine_ms: millis(at),
        resets_at_ms: millis(at + TimeDelta::days(4)),
        data_confidence: LimitDataConfidence::Exact as i32,
    }
}

fn report(
    provider: &str,
    account: &str,
    weekly: u32,
    five_hour: Option<u32>,
    plan: &str,
    at: DateTime<Utc>,
) -> LimitsReport {
    let observation = |window, used| observation(provider, account, window, used, at);
    let mut report = LimitsReport {
        observations: vec![observation(LimitWindow::Weekly, weekly)],
        plans: vec![ProviderPlan {
            provider: provider.into(),
            account: account.into(),
            plan: plan.into(),
            observed_machine_ms: millis(at),
        }],
        ..Default::default()
    };
    if provider == GO {
        report
            .observations
            .push(observation(LimitWindow::Monthly, weekly - 10));
    }
    if let Some(used) = five_hour {
        report
            .observations
            .push(observation(LimitWindow::FiveHour, used));
    } else {
        report.absent.push(LimitAbsence {
            provider: provider.into(),
            account: account.into(),
            window: LimitWindow::FiveHour as i32,
            observed_machine_ms: millis(at),
        });
    }
    report
}

fn merge(report: &mut LimitsReport, next: LimitsReport) {
    report.observations.extend(next.observations);
    report.absent.extend(next.absent);
    report.plans.extend(next.plans);
}

async fn healthy(peer: &mut Peer, report: LimitsReport) {
    let weekly = report.observations[0].clone();
    peer.send(Up::LimitsReport(report)).await;
    peer.snapshot(&weekly.provider, &weekly.account, weekly.used_permille)
        .await;
}

async fn assert_catalog(pool: &PgPool, peer: &Peer, expected: &[(&str, &str)]) {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "select provider, account from machine_harnesses where machine_id=$1 order by provider, account",
    )
    .bind(peer.machine_id).fetch_all(pool).await.unwrap();
    let actual: Vec<_> = rows.iter().map(|(p, a)| (p.as_str(), a.as_str())).collect();
    assert_eq!(actual, expected, "fixture catalog");
}

type WindowReading = (u16, DateTime<Utc>, Option<DateTime<Utc>>);

#[derive(Debug, PartialEq, Eq)]
struct PairState {
    windows: [Option<WindowReading>; 3],
    absent: Option<DateTime<Utc>>,
    plan: Option<String>,
    reserve: (bool, Option<DateTime<Utc>>),
}

impl From<ProviderLimits> for PairState {
    fn from(pair: ProviderLimits) -> Self {
        Self {
            windows: [pair.five_hour, pair.weekly, pair.monthly]
                .map(|window| window.map(|w| (w.used_permille, w.observed_at, w.resets_at))),
            absent: pair.five_hour_absent_at,
            plan: pair.plan,
            reserve: (pair.weekly_reserve_active, pair.weekly_reserve_resets_at),
        }
    }
}

async fn state(pool: &PgPool, provider: &str, account: &str) -> PairState {
    limits::current_for(
        &mut pool.acquire().await.unwrap(),
        Some((provider, account)),
    )
    .await
    .unwrap()
    .pop()
    .expect("expected stored pair")
    .into()
}

impl PairState {
    fn used(&self) -> [Option<u16>; 3] {
        self.windows.map(|w| w.map(|(used, _, _)| used))
    }
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct Reading {
    machine_id: Uuid,
    execution_id: Option<Uuid>,
    window_kind: String,
    used_permille: i32,
    source: String,
}

async fn history(pool: &PgPool, provider: &str, account: &str) -> Vec<Reading> {
    sqlx::query_as(
        "select machine_id,execution_id,window_kind,used_permille,source from limit_snapshots
         where provider=$1 and account=$2 order by id",
    )
    .bind(provider)
    .bind(account)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn journal_control(pool: &PgPool, owner: Uuid, peer: &mut Peer, at: DateTime<Utc>) {
    let conversation = testkit::seed_conversation(pool, owner, peer.machine_id).await;
    sqlx::query("update conversations set harness='opencode' where id=$1")
        .bind(conversation)
        .execute(pool)
        .await
        .unwrap();
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: [
            Body::JournalOpened(JournalOpened {
                execution_id: execution.to_string(),
                generation: 1,
                supervisor_protocol_version: 1,
            }),
            Body::LimitObserved(observation(GO, "delta", LimitWindow::Weekly, 360, at)),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, body)| JournalRecord {
            seq: index as u64 + 1,
            body: Some(RecordBody { body: Some(body) }),
        })
        .collect(),
    };
    peer.journal.commit(batch.clone(), 2).await;
    peer.journal.commit(batch, 2).await;
    let rows = history(pool, GO, "delta").await;
    let session: Vec<_> = rows.iter().filter(|r| r.source == "session").collect();
    assert_eq!(
        session,
        [&Reading {
            machine_id: peer.machine_id,
            execution_id: Some(execution),
            window_kind: "weekly".into(),
            used_permille: 360,
            source: "session".into(),
        }],
        "ordinary SJ replay must acknowledge twice and store once"
    );
}

async fn stop(hub: testkit::TestHub) {
    hub.shutdown.send(()).unwrap();
    within("hub stop", hub.join).await.unwrap().unwrap();
}

#[tokio::test]
async fn disagreeing_live_address_keeps_pair_state_and_ordinary_journal_history() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let owner = hub.installation.owner_id;
    let rightful = machines::add(&pool, owner, "rightful").await.unwrap();
    let reporter = machines::add(&pool, owner, "reporter").await.unwrap();
    let anchor = clock(&pool).await;
    let early = anchor - TimeDelta::minutes(2);
    let mut delta = Peer::connect(&hub, &rightful, "delta").await;
    let mut incoming = Peer::connect(&hub, &reporter, "owner").await;
    delta.catalog(catalog(&[(GO, "delta")])).await;
    incoming
        .catalog(catalog(&[(GO, "owner"), (CLAUDE, "owner")]))
        .await;
    delta.transport_fence(millis(anchor)).await;
    incoming.transport_fence(millis(anchor)).await;
    healthy(
        &mut delta,
        report(GO, "delta", 350, Some(250), "Delta Base", early),
    )
    .await;
    journal_control(&pool, owner, &mut delta, early + TimeDelta::seconds(1)).await;
    healthy(
        &mut incoming,
        report(GO, "owner", 410, Some(310), "Owner Base", early),
    )
    .await;
    healthy(
        &mut incoming,
        report(CLAUDE, "owner", 420, Some(320), "Claude Base", early),
    )
    .await;
    let delta_before = state(&pool, GO, "delta").await;
    let owner_before = state(&pool, GO, "owner").await;
    assert_eq!(delta_before.used(), [Some(250), Some(360), Some(340)]);
    assert_eq!(delta_before.reserve, (false, None));
    assert_eq!(owner_before.used(), [Some(310), Some(410), Some(400)]);
    let history_before = history(&pool, GO, "delta").await;

    incoming
        .catalog(catalog(&[(GO, "delta"), (CLAUDE, "owner")]))
        .await;
    assert_catalog(&pool, &incoming, &[(CLAUDE, "owner"), (GO, "delta")]).await;
    delta.command_fence(&hub).await;
    incoming.command_fence(&hub).await;
    let later = early + TimeDelta::seconds(2);
    let mut mixed = report(CLAUDE, "owner", 732, None, "Claude Current", later);
    merge(
        &mut mixed,
        report(GO, "delta", 979, None, "Disputed Delta", later),
    );
    healthy(&mut incoming, mixed).await;
    incoming.transport_fence(0).await;
    incoming.command_fence(&hub).await;
    delta.command_fence(&hub).await;

    let claude = state(&pool, CLAUDE, "owner").await;
    assert_eq!(claude.used(), [None, Some(732), None]);
    assert!(claude.absent.is_some());
    assert_eq!(claude.plan.as_deref(), Some("Claude Current"));
    assert_eq!(state(&pool, GO, "owner").await, owner_before);
    let observed = state(&pool, GO, "delta").await;
    let rows = history(&pool, GO, "delta").await;
    eprintln!(
        "mismatch delta={observed:?} history={rows:?}; Claude={claude:?}; outgoing command counts={}/{}",
        incoming.commands.len(),
        delta.commands.len()
    );
    drop((incoming, delta));
    stop(hub).await;
    assert_eq!(
        (observed, rows),
        (delta_before, history_before),
        "live mismatch must preserve windows, absence, plan, reserve and history"
    );
}

#[tokio::test]
async fn empty_legacy_stamp_uses_sole_owner_when_named_beta_is_visible() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "mixed").await.unwrap();
    let beta_machine = machines::add(&pool, owner, "old-beta").await.unwrap();
    let mut peer = Peer::connect(&hub, &machine, "owner").await;
    let mut beta = Peer::connect(&hub, &beta_machine, "beta").await;
    peer.catalog(catalog(&[(GO, "owner"), (CLAUDE, "owner")]))
        .await;
    beta.catalog(catalog(&[(GO, "beta")])).await;
    let anchor = clock(&pool).await;
    let early = anchor - TimeDelta::minutes(2);
    peer.transport_fence(millis(anchor)).await;
    beta.transport_fence(millis(anchor)).await;
    healthy(
        &mut peer,
        report(GO, "owner", 650, Some(550), "Owner Base", early),
    )
    .await;
    healthy(
        &mut peer,
        report(CLAUDE, "owner", 380, Some(280), "Claude Base", early),
    )
    .await;
    healthy(
        &mut beta,
        report(GO, "beta", 510, Some(420), "Beta Base", early),
    )
    .await;
    let beta_before = state(&pool, GO, "beta").await;
    let beta_history = history(&pool, GO, "beta").await;
    drop(beta);

    // Задаём уже подтверждённый режим пары. Подключение профиля здесь не испытывается.
    sqlx::query(
        "insert into quota_pair_lifecycle
         (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
         values ($1,'opencode','beta','named','fresh',now(),$2,$3)",
    )
    .bind(owner)
    .bind(Uuid::now_v7())
    .bind(machine.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let profile_id = Uuid::now_v7().to_string();
    let revision = Uuid::now_v7().to_string();
    let declarations = GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources: vec![GoSourceDeclaration {
            account: "beta".into(),
            profile_id: profile_id.clone(),
            binding_revision: revision.clone(),
            source_state: GoSourceState::Ready as i32,
        }],
        launches: vec![GoLaunchDeclaration {
            harness: "pi".into(),
            account: "beta".into(),
            profile_id,
            binding_revision: revision,
            catalog_state: GoCatalogState::Ready as i32,
            models: vec![MODEL.into()],
            model_details: vec![GoLaunchModel {
                model: MODEL.into(),
                efforts: vec!["medium".into()],
                default_effort: "medium".into(),
            }],
        }],
    };
    assert!(valid_declarations(&declarations));
    let mut mixed_catalog = catalog(&[(GO, "owner"), (CLAUDE, "owner"), ("pi", "owner")]);
    mixed_catalog.harnesses[2].models[0].id = MODEL.into();
    mixed_catalog.go_declarations = Some(declarations);
    peer.catalog(mixed_catalog).await;
    let offers = limits::offerings(
        &mut pool.acquire().await.unwrap(),
        Some(owner),
        Some(machine.machine_id),
    )
    .await
    .unwrap();
    let go_accounts: Vec<_> = offers
        .iter()
        .filter(|o| o.provider == GO)
        .map(|o| o.account.as_str())
        .collect();
    assert_eq!(
        go_accounts,
        ["beta", "owner"],
        "fixture must have named beta and legacy owner"
    );
    assert_catalog(
        &pool,
        &peer,
        &[(CLAUDE, "owner"), (GO, "owner"), ("pi", "owner")],
    )
    .await;
    peer.command_fence(&hub).await;

    let later = early + TimeDelta::seconds(1);
    let mut mixed = report(CLAUDE, "owner", 481, None, "Claude Current", later);
    merge(
        &mut mixed,
        report(GO, "", 975, None, "Owner Current", later),
    );
    merge(
        &mut mixed,
        report(GO, "beta", 995, None, "Disputed Beta", later),
    );
    healthy(&mut peer, mixed).await;
    peer.command_fence(&hub).await;
    let claude = state(&pool, CLAUDE, "owner").await;
    assert_eq!(claude.used(), [None, Some(481), None]);
    assert!(claude.absent.is_some());
    assert_eq!(claude.plan.as_deref(), Some("Claude Current"));
    assert_eq!(state(&pool, GO, "beta").await, beta_before);
    assert_eq!(history(&pool, GO, "beta").await, beta_history);
    let owner_state = state(&pool, GO, "owner").await;
    let owner_history = history(&pool, GO, "owner").await;
    eprintln!(
        "unstamped owner={owner_state:?} history={owner_history:?}; beta={beta_before:?}; Claude={claude:?}; commands={}",
        peer.commands.len()
    );
    drop(peer);
    stop(hub).await;

    let accepted: Vec<_> = owner_history
        .iter()
        .filter(|r| r.used_permille >= 965)
        .map(|r| (r.machine_id, r.window_kind.as_str(), r.used_permille))
        .collect();
    assert_eq!(
        (
            owner_state.used(),
            owner_state.absent.is_some(),
            owner_state.plan.as_deref(),
            owner_state.reserve,
            accepted
        ),
        (
            [None, Some(975), Some(965)],
            true,
            Some("Owner Current"),
            (true, Some(later + TimeDelta::days(4))),
            vec![
                (machine.machine_id, "weekly", 975),
                (machine.machine_id, "monthly", 965)
            ]
        ),
        "empty legacy stamp belongs to the confirmed owner only",
    );
}

#[tokio::test]
async fn machine_report_backlog_preserves_independent_provider_reports() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "backlog")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &machine, "owner").await;
    let mut catalog = catalog(&[(CLAUDE, "owner"), ("codex", "owner")]);
    peer.catalog(catalog.clone()).await;
    let anchor = clock(&pool).await;
    let early = anchor - TimeDelta::minutes(2);
    peer.transport_fence(millis(anchor)).await;
    healthy(
        &mut peer,
        report(CLAUDE, "owner", 132, Some(101), "Claude Base", early),
    )
    .await;
    healthy(
        &mut peer,
        report("codex", "owner", 240, Some(201), "Codex Base", early),
    )
    .await;
    peer.command_fence(&hub).await;

    let mut listener = PgListener::connect_with(&db::listener_pool(&pool))
        .await
        .unwrap();
    listener.listen(events::CHANNEL).await.unwrap();
    let mut held = pool.begin().await.unwrap();
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .unwrap();
    sqlx::query("select id from machines where id=$1 for no key update")
        .bind(machine.machine_id)
        .execute(&mut *held)
        .await
        .unwrap();
    // Отчёты остаются незафиксированными и при раздельных очередях приёма.
    let locked: Vec<String> = sqlx::query_scalar(
        "select provider from provider_limits
         where account='owner' and provider in ('claude','codex')
         order by provider for update",
    )
    .fetch_all(&mut *held)
    .await
    .unwrap();
    assert_eq!(locked, [CLAUDE, "codex"], "fixture provider locks");
    catalog.worker_version = "1.78.1-queued".into();
    peer.send(Up::MachineReport(catalog.clone())).await;
    // Подтверждаем ожидающий SQL отчёта, а не только доставку пакета до потока.
    within("machine-report lock barrier", async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists(select 1 from pg_stat_activity
                 where datname=current_database() and $1=any(pg_blocking_pids(pid))
                   and query like 'select id from machines where id=$1 and owner_id=$2 for no key update%')",
            ).bind(holder).fetch_one(&pool).await.unwrap();
            if waiting { break; }
        }
    }).await;
    let later = early + TimeDelta::seconds(1);
    peer.send(Up::LimitsReport(report(
        CLAUDE,
        "owner",
        391,
        Some(202),
        "Claude Queued",
        later,
    )))
    .await;
    peer.send(Up::LimitsReport(report(
        "codex",
        "owner",
        581,
        Some(491),
        "Codex Queued",
        later,
    )))
    .await;
    peer.transport_fence(0).await;
    peer.command_fence(&hub).await;
    assert_eq!(
        state(&pool, CLAUDE, "owner").await.used(),
        [Some(101), Some(132), None]
    );
    assert_eq!(
        state(&pool, "codex", "owner").await.used(),
        [Some(201), Some(240), None]
    );
    held.rollback().await.unwrap();
    let both = tokio::time::timeout(WAIT, async {
        loop {
            let claude = state(&pool, CLAUDE, "owner").await;
            let codex = state(&pool, "codex", "owner").await;
            if claude.used()[1] == Some(391) && codex.used()[1] == Some(581) {
                break;
            }
            listener.recv().await.unwrap();
        }
    })
    .await;
    peer.transport_fence(0).await;
    peer.command_fence(&hub).await;
    let version: String = sqlx::query_scalar("select worker_version from machines where id=$1")
        .bind(machine.machine_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        version, catalog.worker_version,
        "held catalog never committed"
    );
    let claude = state(&pool, CLAUDE, "owner").await;
    let codex = state(&pool, "codex", "owner").await;
    let claude_history = history(&pool, CLAUDE, "owner").await;
    let codex_history = history(&pool, "codex", "owner").await;
    eprintln!(
        "released: Claude={claude:?} history={claude_history:?}, Codex={codex:?} history={codex_history:?}; commands={}",
        peer.commands.len()
    );
    drop(peer);
    stop(hub).await;
    assert_eq!(
        (
            claude.used(),
            codex.used(),
            claude.plan.as_deref(),
            codex.plan.as_deref(),
            claude_history.len(),
            codex_history.len()
        ),
        (
            [Some(202), Some(391), None],
            [Some(491), Some(581), None],
            Some("Claude Queued"),
            Some("ChatGPT Codex Queued"),
            4,
            4
        ),
        "both accepted reports must persist after release, wait result {both:?}",
    );
}

async fn installed_weekly_history(client: &testkit::TestClient) -> Vec<u16> {
    let reply = within(
        "read installed owner history",
        client.send(
            testkit::Method::GET,
            "/api/v1/limits/history?provider=opencode&account=owner",
            None,
            None,
        ),
    )
    .await;
    assert_eq!(reply.status.as_u16(), 200);
    let history = reply.json::<serde_json::Value>();
    let series = history["series"].as_array().expect("weekly history series");
    assert_eq!(series.len(), 1);
    assert_eq!(series[0]["provider"], GO);
    assert_eq!(series[0]["account"], "owner");
    series[0]["weekly"]
        .as_array()
        .expect("weekly history points")
        .iter()
        .map(|point| point["used_permille"].as_u64().unwrap().try_into().unwrap())
        .collect()
}

async fn installed_quota(pool: &PgPool, owner: Uuid) -> PairState {
    let mut rows = limits::shown_filtered(
        &mut pool.acquire().await.unwrap(),
        owner,
        Some(GO),
        Some("owner"),
    )
    .await
    .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "installed owner should have one visible pair"
    );
    rows.pop().unwrap().into()
}

async fn poll_time(pool: &PgPool) -> Option<DateTime<Utc>> {
    sqlx::query_scalar(
        "select last_requested_at from limit_polls where provider='opencode' and account='owner'",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
}

fn go_weekly_frames(peer: &Peer) -> Vec<u32> {
    peer.snapshots
        .iter()
        .filter(|s| s.provider == GO && s.account == "owner")
        .flat_map(|s| &s.current)
        .filter(|w| w.window == LimitWindow::Weekly as i32)
        .map(|w| w.used_permille)
        .collect()
}

#[derive(Clone, Default)]
struct VolatileErrors(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for VolatileErrors {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct ErrorKind(bool);

        impl tracing::field::Visit for ErrorKind {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "kind" && value == "volatile_ingest_failed" {
                    self.0 = true;
                }
            }

            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }

        let mut kind = ErrorKind(false);
        event.record(&mut kind);
        if kind.0 {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

#[tokio::test]
async fn foreign_machine_cannot_share_the_installed_owners_legacy_quota() {
    use tracing_subscriber::prelude::*;

    // Ошибка приёма отчёта скрыта от потока и не доказывает изоляцию.
    let ingest_errors = VolatileErrors::default();
    let _trace = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(ingest_errors.clone()),
    );
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        testkit::TestHubOptions {
            http: Some(testkit::test_http_config()),
            go_usage_poll: Some(canterlot_hub::go_usage::GoUsageSchedulerConfig {
                tick: std::time::Duration::from_secs(3600),
                startup_invalidate: false,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let client = testkit::TestClient::over_socket(hub.http_addr())
        .await
        .as_owner();
    let installed_machine = machines::add(&pool, owner, "installed-machine")
        .await
        .unwrap();
    let mut installed = Peer::connect(&hub, &installed_machine, "owner").await;
    installed.catalog(catalog(&[(GO, "owner")])).await;
    let anchor = clock(&pool).await;
    let early = anchor - TimeDelta::minutes(2);
    installed.transport_fence(millis(anchor)).await;
    healthy(
        &mut installed,
        report(GO, "owner", 402, Some(302), "Installed Base", early),
    )
    .await;
    installed.command_fence(&hub).await;
    let baseline = installed_quota(&pool, owner).await;
    assert_eq!(baseline.used(), [Some(302), Some(402), Some(392)]);
    assert_eq!(baseline.plan.as_deref(), Some("Installed Base"));
    assert_eq!(baseline.reserve, (false, None));
    assert_eq!(installed_weekly_history(&client).await, [402]);

    let dir = testkit::scratch_dir().unwrap();
    assert!(matches!(
        installation::init(&pool, &dir.path().join("manifest")).await,
        Err(installation::InstallationError::AlreadyInitialized)
    ));
    // Строка из другой области проверяет защиту установки с одним владельцем.
    let outside = Uuid::now_v7();
    sqlx::query("insert into owners (id) values ($1)")
        .bind(outside)
        .execute(&pool)
        .await
        .unwrap();
    let foreign_machine = machines::add(&pool, outside, "outside-machine")
        .await
        .unwrap();
    let mut foreign = Peer::admit(&hub, &foreign_machine, "owner").await;
    let before_poll = poll_time(&pool).await;
    if let Some(peer) = &mut foreign {
        peer.catalog(catalog(&[(GO, "owner")])).await;
        peer.transport_fence(millis(anchor)).await;
        peer.send(Up::LimitsReport(report(
            GO,
            "owner",
            981,
            None,
            "Outside Plan",
            early + TimeDelta::seconds(1),
        )))
        .await;
        peer.transport_fence(0).await;
        // Отчёт машины и квитанция дают отдельную границу проверки рассылки.
        peer.catalog(catalog(&[(GO, "owner")])).await;
        peer.command_fence(&hub).await;
    } else {
        assert_eq!(hub.registry.connection_id(foreign_machine.machine_id), None);
    }
    installed.command_fence(&hub).await;
    let after_report = installed_quota(&pool, owner).await;
    let after_report_history = installed_weekly_history(&client).await;
    let after_report_poll = poll_time(&pool).await;

    let refresh = within(
        "request installed owner refresh",
        client.send(testkit::Method::POST, "/api/v1/limits/refresh", None, None),
    )
    .await;
    assert_eq!(refresh.status.as_u16(), 202, "installed owner refresh");
    assert_eq!(
        refresh.json::<serde_json::Value>()["requested_accounts"],
        serde_json::json!([{"provider": GO, "account": "owner"}])
    );
    installed.command_fence(&hub).await;
    assert_eq!(
        installed.polls,
        [PollLimits {
            provider: GO.into(),
            account: "owner".into(),
            owner_refresh: true
        }]
    );
    let after_owner_refresh = poll_time(&pool).await;
    assert!(after_owner_refresh > after_report_poll);

    healthy(
        &mut installed,
        report(
            GO,
            "owner",
            472,
            Some(372),
            "Installed Current",
            early + TimeDelta::seconds(2),
        ),
    )
    .await;
    installed.transport_fence(0).await;
    installed.command_fence(&hub).await;
    if let Some(peer) = &mut foreign {
        peer.transport_fence(0).await;
        peer.command_fence(&hub).await;
    }
    let final_quota = installed_quota(&pool, owner).await;
    let final_history = installed_weekly_history(&client).await;
    let installed_frames = go_weekly_frames(&installed);
    let foreign_frames = foreign.as_ref().map(go_weekly_frames).unwrap_or_default();
    let foreign_polls = foreign
        .as_ref()
        .map(|p| p.polls.as_slice())
        .unwrap_or_default();
    let foreign_received_owner_data = foreign_frames.iter().any(|used| [402, 472].contains(used));
    let owner_received_foreign_data = installed_frames.contains(&981);
    eprintln!(
        "other owner admitted={} installed after report={after_report:?} history={after_report_history:?} poll={before_poll:?}->{after_report_poll:?}; final={final_quota:?} history={final_history:?}; weekly frames installed={installed_frames:?} other={foreign_frames:?}; polls installed={:?} other={foreign_polls:?}; commands installed={} other={}",
        foreign.is_some(),
        installed.polls,
        installed.commands.len(),
        foreign.as_ref().map_or(0, |p| p.commands.len()),
    );
    let foreign_poll_count = foreign_polls.len();
    drop((installed, foreign));
    stop(hub).await;
    assert_eq!(
        ingest_errors.0.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "volatile ingest failed before isolation could be measured",
    );
    assert_eq!(
        (
            after_report,
            after_report_history,
            after_report_poll,
            foreign_received_owner_data,
            owner_received_foreign_data,
            foreign_poll_count
        ),
        (baseline, vec![402], before_poll, false, false, 0),
        "identical labels must not cross the installation owner boundary",
    );
    assert_eq!(final_quota.used(), [Some(372), Some(472), Some(462)]);
    assert_eq!(final_quota.plan.as_deref(), Some("Installed Current"));
    assert_eq!(final_quota.reserve, (false, None));
    assert_eq!(final_history, [402, 472]);
}
