use super::*;
use canterlot_proto::go_declarations::{SCHEMA_VERSION, valid_declarations};
use canterlot_proto::worker::v1::{
    GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel, GoNativeCatalog,
    GoNativeCatalogEntry, GoSourceDeclaration as ProtoSourceDeclaration, GoSourceState,
};
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::time::Duration;

const OWNER: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0001);
const OTHER_OWNER: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0002);
const MACHINE_A: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0010);
const MACHINE_B: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0011);
const CONN_A: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0020);
const CONN_B: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0021);
const PROFILE_A: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0030);
const PROFILE_B: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0031);
const REVISION_A: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0040);
const REVISION_B: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0041);
const REVISION_B2: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0042);
const RESTORE: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0050);
const RESTORE_2: Uuid = Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0051);
const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/subq-savant-1.4-free";
const SECRET_SENTINEL: &str = "go-declarations-secret-sentinel-never-here";

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-17T12:00:00Z")
        .expect("fixed UTC")
        .with_timezone(&Utc)
}

fn source(
    account: &str,
    profile: Uuid,
    revision: Uuid,
    state: GoSourceState,
) -> ProtoSourceDeclaration {
    ProtoSourceDeclaration {
        account: account.into(),
        profile_id: profile.to_string(),
        binding_revision: revision.to_string(),
        source_state: state as i32,
    }
}

fn launch(
    harness: &str,
    account: &str,
    profile: Uuid,
    revision: Uuid,
    state: GoCatalogState,
    models: &[&str],
) -> GoLaunchDeclaration {
    GoLaunchDeclaration {
        harness: harness.into(),
        account: account.into(),
        profile_id: profile.to_string(),
        binding_revision: revision.to_string(),
        catalog_state: state as i32,
        models: models.iter().map(|m| (*m).to_owned()).collect(),
        model_details: if state == GoCatalogState::Ready {
            models
                .iter()
                .map(|m| canterlot_proto::worker::v1::GoLaunchModel {
                    model: (*m).to_owned(),
                    efforts: vec!["medium".into(), "high".into()],
                    default_effort: "medium".into(),
                })
                .collect()
        } else {
            Vec::new()
        },
    }
}

fn snapshot(labels: bool) -> GoDeclarations {
    let mut sources = vec![
        source("go-primary", PROFILE_A, REVISION_A, GoSourceState::Ready),
        source("go-pi", PROFILE_B, REVISION_B, GoSourceState::Ready),
    ];
    if labels {
        sources.push(source(
            "go-other",
            Uuid::from_u128(0x99),
            REVISION_B2,
            GoSourceState::Ready,
        ));
    }
    GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources,
        launches: vec![
            launch(
                "pi",
                "go-primary",
                PROFILE_A,
                REVISION_A,
                GoCatalogState::Ready,
                &[MODEL_PAID, MODEL_FREE],
            ),
            launch(
                "opencode",
                "go-primary",
                PROFILE_A,
                REVISION_A,
                GoCatalogState::Ready,
                &[MODEL_PAID],
            ),
            launch(
                "pi",
                "go-pi",
                PROFILE_B,
                REVISION_B,
                GoCatalogState::Ready,
                &[MODEL_PAID],
            ),
        ],
    }
}

async fn seed(pool: &PgPool) -> TestResult {
    sqlx::query("insert into owners(id) values($1)")
        .bind(OWNER)
        .execute(pool)
        .await?;
    sqlx::query("insert into owners(id) values($1)")
        .bind(OTHER_OWNER)
        .execute(pool)
        .await?;
    sqlx::query(
        "insert into installation(installation_id,restore_generation,owner_id) values($1,$2,$3)",
    )
    .bind(Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0009))
    .bind(RESTORE)
    .bind(OWNER)
    .execute(pool)
    .await?;
    for (id, name) in [(MACHINE_A, "machine-a"), (MACHINE_B, "machine-b")] {
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,$3)")
            .bind(id)
            .bind(OWNER)
            .bind(name)
            .execute(pool)
            .await?;
    }
    // Старый путь: строка харнесса с owner и разговор не должны измениться.
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'opencode','opencode','OpenCode','owner')",
    )
    .bind(MACHINE_A)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,workdir)
         values($1,$2,$3,'pi','/srv/work')",
    )
    .bind(Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0070))
    .bind(OWNER)
    .bind(MACHINE_A)
    .execute(pool)
    .await?;
    Ok(())
}

async fn apply(
    pool: &PgPool,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    supported: bool,
    declarations: Option<&GoDeclarations>,
) -> Result<DeclarationOutcome, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    let outcome = apply_report_declarations_in_tx(
        &mut tx,
        OWNER,
        machine,
        connection,
        restore,
        supported,
        declarations,
        now(),
    )
    .await?;
    tx.commit().await?;
    Ok(outcome)
}

async fn source_of(
    pool: &PgPool,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
    account: &str,
) -> Option<super::GoSourceDeclaration> {
    let mut conn = pool.acquire().await.ok()?;
    load_source_in_tx(&mut conn, OWNER, machine, connection, restore, account)
        .await
        .ok()
        .flatten()
}

fn report_with(declarations: Option<GoDeclarations>) -> canterlot_proto::worker::v1::MachineReport {
    canterlot_proto::worker::v1::MachineReport {
        worker_version: "test".into(),
        go_declarations: declarations,
        ..Default::default()
    }
}

async fn launch_of(
    pool: &PgPool,
    machine: Uuid,
    conn: Uuid,
    restore: Uuid,
    harness: &str,
    account: &str,
) -> Option<GoLaunchSet> {
    let mut c = pool.acquire().await.ok()?;
    load_launch_set_in_tx(&mut c, OWNER, machine, conn, restore, harness, account)
        .await
        .ok()
        .flatten()
}

async fn declaration_texts(pool: &PgPool) -> String {
    let rows: Vec<(String,)> = sqlx::query_as(
        "select row_to_json(t)::text from (
           select account, profile_id::text, binding_revision::text, source_state
             from go_profile_sources
         union all
           select account, profile_id::text, binding_revision::text, catalog_state
             from go_launch_declarations
         union all
           select account, model, '', '' from go_launch_models
         ) t order by 1",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|(row,)| row)
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn stores_sources_and_exact_launch_sets_without_legacy_pollution() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let before_snapshot = {
        let mut conn = pool.acquire().await?;
        crate::quota_snapshot::load_snapshot_in_tx(&mut conn, OWNER).await?
    };
    let before_local = before_snapshot.local_source_accounts(MACHINE_A, "opencode");
    let before_harnesses: Vec<(String, String, String)> = sqlx::query_as(
        "select harness, provider, account from machine_harnesses where machine_id=$1 order by harness",
    )
    .bind(MACHINE_A)
    .fetch_all(&pool)
    .await?;
    let before_conversations: Vec<(Uuid, String, String)> = sqlx::query_as(
        "select id, harness, workdir from conversations where owner_id=$1 order by id",
    )
    .bind(OWNER)
    .fetch_all(&pool)
    .await?;

    let deck = snapshot(false);
    assert!(valid_declarations(&deck));
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&deck)).await?,
        DeclarationOutcome::Applied {
            sources: 2,
            launches: 3
        }
    );

    let mut conn = pool.acquire().await?;
    let sources = load_sources_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE).await?;
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().all(|s| s.source_state == SourceState::Ready));
    assert!(sources.iter().all(|s| s.account_revision > 0));

    let polls = load_poll_sources_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE).await?;
    assert_eq!(polls.len(), 2);
    let poll_b = load_poll_source_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE, "go-pi")
        .await?
        .expect("Pi-only source must be pollable without OpenCode");
    assert_eq!(poll_b.profile_id, PROFILE_B);
    assert_eq!(poll_b.binding_revision, REVISION_B);
    assert!(
        load_poll_source_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE, "owner")
            .await?
            .is_none()
    );

    let sets = load_launch_sets_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE).await?;
    assert_eq!(sets.len(), 3);
    let labels: Vec<(&str, &str)> = sets
        .iter()
        .map(|s| (s.harness.as_str(), s.account.as_str()))
        .collect();
    assert_eq!(
        labels,
        vec![
            ("opencode", "go-primary"),
            ("pi", "go-pi"),
            ("pi", "go-primary")
        ]
    );
    let a_pi = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-primary")
        .await
        .expect("A pi");
    assert_eq!(a_pi.models, vec![MODEL_PAID, MODEL_FREE]);
    let detail = a_pi.model_detail(MODEL_PAID).expect("detail A paid");
    assert_eq!(detail.efforts, vec!["medium", "high"]);
    assert_eq!(detail.default_effort, "medium");
    let a_oc = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "opencode", "go-primary")
        .await
        .expect("A opencode");
    assert_eq!(a_oc.models, vec![MODEL_PAID]);
    let b_pi = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-pi")
        .await
        .expect("B pi");
    assert_eq!(b_pi.models, vec![MODEL_PAID]);
    assert!(b_pi.catalog_generation > 0 && b_pi.account_revision > 0);
    // Pi-only B не создаёт фиктивный OpenCode.
    assert!(
        launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "opencode", "go-pi")
            .await
            .is_none()
    );
    // Строгий отрицательный контроль владельца, машины, соединения и поколения восстановления.
    assert!(
        load_launch_set_in_tx(
            &mut conn,
            OTHER_OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE,
            "pi",
            "go-pi"
        )
        .await?
        .is_none()
    );
    assert!(
        load_launch_set_in_tx(&mut conn, OWNER, MACHINE_B, CONN_A, RESTORE, "pi", "go-pi")
            .await?
            .is_none()
    );
    assert!(
        load_launch_set_in_tx(&mut conn, OWNER, MACHINE_A, CONN_B, RESTORE, "pi", "go-pi")
            .await?
            .is_none()
    );
    assert!(
        load_launch_set_in_tx(
            &mut conn, OWNER, MACHINE_A, CONN_A, RESTORE_2, "pi", "go-pi"
        )
        .await?
        .is_none()
    );

    // Старый путь и история не изменены, именованные аккаунты не попали в local_source_accounts.
    let after_harnesses: Vec<(String, String, String)> = sqlx::query_as(
        "select harness, provider, account from machine_harnesses where machine_id=$1 order by harness",
    )
    .bind(MACHINE_A)
    .fetch_all(&pool)
    .await?;
    assert_eq!(after_harnesses, before_harnesses);
    let after_conversations: Vec<(Uuid, String, String)> = sqlx::query_as(
        "select id, harness, workdir from conversations where owner_id=$1 order by id",
    )
    .bind(OWNER)
    .fetch_all(&pool)
    .await?;
    assert_eq!(after_conversations, before_conversations);
    let after_snapshot = crate::quota_snapshot::load_snapshot_in_tx(&mut conn, OWNER).await?;
    assert_eq!(
        after_snapshot.local_source_accounts(MACHINE_A, "opencode"),
        before_local
    );
    assert!(
        !after_snapshot
            .local_source_accounts(MACHINE_A, "opencode")
            .contains("go-primary")
    );

    let db_text = declaration_texts(&pool).await;
    assert!(!db_text.contains(SECRET_SENTINEL));
    assert!(!db_text.contains("/srv/"));
    Ok(())
}

#[tokio::test]
async fn replacement_empty_invalid_and_unsupported_are_distinct_and_fail_closed() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let deck = snapshot(false);
    assert!(matches!(
        apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&deck)).await?,
        DeclarationOutcome::Applied { .. }
    ));
    // Пустой поддерживаемый снимок заменяет прежние объявления и очищает их.
    let empty = canterlot_proto::go_declarations::empty_declarations();
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&empty)).await?,
        DeclarationOutcome::Cleared
    );
    let mut conn = pool.acquire().await?;
    assert!(
        load_sources_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?
            .is_empty()
    );
    assert!(
        load_launch_sets_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?
            .is_empty()
    );

    // Возврат после очистки не оживляет прежние поколения.
    apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&deck)).await?;
    let first_rev: i64 = sqlx::query_scalar(
        "select revision from go_account_revisions where machine_id=$1 and account='go-primary'",
    )
    .bind(MACHINE_A)
    .fetch_one(&mut *conn)
    .await?;
    assert!(first_rev > 0);

    // Неподдерживающая сторона: поле игнорируется, прежние объявления гаснут.
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_A, RESTORE, false, Some(&deck)).await?,
        DeclarationOutcome::Unsupported
    );
    assert!(
        load_launch_sets_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?
            .is_empty()
    );

    // Согласованная возможность без поля — не пустой снимок, а некорректный отчёт.
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_A, RESTORE, true, None).await?,
        DeclarationOutcome::Invalid
    );
    assert!(
        load_sources_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?
            .is_empty()
    );

    // Дубликаты, несовпадение профиля/ревизии, пустой ready и модели у не-ready отклоняются целиком.
    let invalid_cases = vec![
        GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![
                source("go-primary", PROFILE_A, REVISION_A, GoSourceState::Ready),
                source("go-primary", PROFILE_B, REVISION_B, GoSourceState::Ready),
            ],
            launches: vec![],
        },
        GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![source(
                "go-primary",
                PROFILE_A,
                REVISION_A,
                GoSourceState::Ready,
            )],
            launches: vec![launch(
                "pi",
                "go-primary",
                PROFILE_B,
                REVISION_A,
                GoCatalogState::Ready,
                &[MODEL_PAID],
            )],
        },
        GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![source(
                "go-primary",
                PROFILE_A,
                REVISION_A,
                GoSourceState::Ready,
            )],
            launches: vec![launch(
                "pi",
                "go-primary",
                PROFILE_A,
                REVISION_A,
                GoCatalogState::Ready,
                &[],
            )],
        },
        GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![source(
                "go-primary",
                PROFILE_A,
                REVISION_A,
                GoSourceState::Ready,
            )],
            launches: vec![launch(
                "pi",
                "go-primary",
                PROFILE_A,
                REVISION_A,
                GoCatalogState::Uncertain,
                &[MODEL_PAID],
            )],
        },
        GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![source(
                "go-primary",
                PROFILE_A,
                REVISION_A,
                GoSourceState::Ready,
            )],
            launches: vec![launch(
                "pi",
                "go-primary",
                PROFILE_A,
                REVISION_A,
                GoCatalogState::Ready,
                &[SECRET_SENTINEL],
            )],
        },
        GoDeclarations {
            schema_version: SCHEMA_VERSION + 1,
            sources: vec![],
            launches: vec![],
        },
    ];
    for invalid in invalid_cases {
        apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&deck)).await?;
        assert_eq!(
            apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&invalid)).await?,
            DeclarationOutcome::Invalid
        );
        assert!(
            load_sources_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE)
                .await?
                .is_empty()
        );
        assert!(
            load_launch_sets_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE)
                .await?
                .is_empty()
        );
    }
    let text = declaration_texts(&pool).await;
    assert!(!text.contains(SECRET_SENTINEL));
    Ok(())
}

#[tokio::test]
async fn rotation_catalog_change_restart_and_restore_preserve_other_pairs() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let deck = snapshot(false);
    apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&deck)).await?;
    let a_source0 = source_of(&pool, MACHINE_A, CONN_A, RESTORE, "go-primary")
        .await
        .expect("A source");
    let b_source0 = source_of(&pool, MACHINE_A, CONN_A, RESTORE, "go-pi")
        .await
        .expect("B source");
    let a_pi0 = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-primary")
        .await
        .expect("A pi");
    let a_oc0 = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "opencode", "go-primary")
        .await
        .expect("A oc");
    let b_pi0 = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-pi")
        .await
        .expect("B pi");

    // Смена только усилий B поднимает поколение B, не затрагивая A.
    let mut b_effort = deck.clone();
    b_effort.launches[2].model_details[0].efforts = vec!["medium".into()];
    b_effort.launches[2].model_details[0].default_effort = "medium".into();
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&b_effort)).await?,
        DeclarationOutcome::Applied {
            sources: 2,
            launches: 3
        }
    );
    let b_pi_effort = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-pi")
        .await
        .expect("B pi effort");
    assert_eq!(
        b_pi_effort
            .model_detail(MODEL_PAID)
            .expect("detail B")
            .efforts,
        vec!["medium"]
    );
    assert!(b_pi_effort.catalog_generation > b_pi0.catalog_generation);
    let a_pi_effort = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-primary")
        .await
        .expect("A pi effort");
    assert_eq!(a_pi_effort.catalog_generation, a_pi0.catalog_generation);
    assert_eq!(
        a_pi_effort
            .model_detail(MODEL_PAID)
            .expect("detail A effort")
            .efforts,
        vec!["medium", "high"]
    );

    // Меняется только каталог B: B получает новое поколение, A не меняется вовсе.
    let mut b_changed = deck.clone();
    b_changed.launches[2] = launch(
        "pi",
        "go-pi",
        PROFILE_B,
        REVISION_B,
        GoCatalogState::Ready,
        &[MODEL_FREE],
    );
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&b_changed)).await?,
        DeclarationOutcome::Applied {
            sources: 2,
            launches: 3
        }
    );
    let b_pi1 = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-pi")
        .await
        .expect("B pi 1");
    assert_eq!(b_pi1.models, vec![MODEL_FREE]);
    assert!(b_pi1.catalog_generation > b_pi0.catalog_generation);
    assert_eq!(b_pi1.account_revision, b_source0.account_revision);
    let a_source1 = source_of(&pool, MACHINE_A, CONN_A, RESTORE, "go-primary")
        .await
        .expect("A source 1");
    let a_pi1 = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-primary")
        .await
        .expect("A pi 1");
    let a_oc1 = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "opencode", "go-primary")
        .await
        .expect("A oc 1");
    assert_eq!(a_source1.account_revision, a_source0.account_revision);
    assert_eq!(a_pi1.catalog_generation, a_pi0.catalog_generation);
    assert_eq!(a_oc1.catalog_generation, a_oc0.catalog_generation);
    assert_eq!(a_pi1.models, a_pi0.models);
    assert_eq!(a_oc1.models, a_oc0.models);

    // Плановая ротация B: меняется ревизия аккаунта B и B-запусков, A остаётся прежней.
    let mut b_rotated = b_changed.clone();
    b_rotated.sources[1] = source("go-pi", PROFILE_B, REVISION_B2, GoSourceState::Ready);
    b_rotated.launches[2] = launch(
        "pi",
        "go-pi",
        PROFILE_B,
        REVISION_B2,
        GoCatalogState::Ready,
        &[MODEL_FREE],
    );
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&b_rotated)).await?,
        DeclarationOutcome::Applied {
            sources: 2,
            launches: 3
        }
    );
    let b_source2 = source_of(&pool, MACHINE_A, CONN_A, RESTORE, "go-pi")
        .await
        .expect("B source 2");
    assert_eq!(b_source2.binding_revision, REVISION_B2);
    assert!(b_source2.account_revision > b_source0.account_revision);
    let b_pi2 = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-pi")
        .await
        .expect("B pi 2");
    assert_eq!(b_pi2.binding_revision, REVISION_B2);
    assert!(b_pi2.catalog_generation > b_pi1.catalog_generation);
    assert!(b_pi2.account_revision > b_pi1.account_revision);
    let a_source2 = source_of(&pool, MACHINE_A, CONN_A, RESTORE, "go-primary")
        .await
        .expect("A source 2");
    let a_pi2 = launch_of(&pool, MACHINE_A, CONN_A, RESTORE, "pi", "go-primary")
        .await
        .expect("A pi 2");
    assert_eq!(a_source2.account_revision, a_source0.account_revision);
    assert_eq!(a_pi2.catalog_generation, a_pi0.catalog_generation);
    let poll_b = {
        let mut conn = pool.acquire().await?;
        load_poll_source_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE, "go-pi").await?
    }
    .expect("poll B after rotation");
    assert_eq!(poll_b.profile_id, PROFILE_B);
    assert_eq!(poll_b.binding_revision, REVISION_B2);
    assert_eq!(poll_b.account_revision, b_source2.account_revision);

    // Рестарт с новым соединением и тем же снимком не двигает ревизии и поколения,
    // но старое соединение больше не авторизует чтение.
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_B, RESTORE, true, Some(&b_rotated)).await?,
        DeclarationOutcome::Applied {
            sources: 2,
            launches: 3
        }
    );
    let b_source3 = source_of(&pool, MACHINE_A, CONN_B, RESTORE, "go-pi")
        .await
        .expect("B source 3");
    let b_pi3 = launch_of(&pool, MACHINE_A, CONN_B, RESTORE, "pi", "go-pi")
        .await
        .expect("B pi 3");
    assert_eq!(b_source3.account_revision, b_source2.account_revision);
    assert_eq!(b_pi3.catalog_generation, b_pi2.catalog_generation);
    assert_eq!(b_pi3.connection_id, CONN_B);
    let mut read_conn = pool.acquire().await?;
    assert!(
        load_launch_set_in_tx(
            &mut read_conn,
            OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE,
            "pi",
            "go-pi"
        )
        .await?
        .is_none()
    );
    drop(read_conn);

    // Восстановление хаба: старое поколение восстановления не читается, новый отчёт его заменяет.
    sqlx::query("update installation set restore_generation=$1")
        .bind(RESTORE_2)
        .execute(&pool)
        .await?;
    let mut conn = pool.acquire().await?;
    assert!(
        load_launch_sets_in_tx(&mut conn, OWNER, MACHINE_A, CONN_B, RESTORE)
            .await?
            .is_empty()
    );
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_B, RESTORE, true, Some(&b_rotated)).await?,
        DeclarationOutcome::DiscardedStale
    );
    assert_eq!(
        apply(&pool, MACHINE_A, CONN_B, RESTORE_2, true, Some(&b_rotated)).await?,
        DeclarationOutcome::Applied {
            sources: 2,
            launches: 3
        }
    );
    let restored = load_launch_sets_in_tx(&mut conn, OWNER, MACHINE_A, CONN_B, RESTORE_2).await?;
    assert_eq!(restored.len(), 3);
    let b_pi4 = launch_of(&pool, MACHINE_A, CONN_B, RESTORE_2, "pi", "go-pi")
        .await
        .expect("B pi 4");
    assert_eq!(b_pi4.catalog_generation, b_pi2.catalog_generation);
    assert_eq!(b_pi4.account_revision, b_source2.account_revision);
    Ok(())
}

#[tokio::test]
async fn stale_connection_report_is_discarded_before_any_write() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let registry = crate::session::Registry::new(Default::default());
    let capabilities = vec![
        "pilot_v1".to_owned(),
        crate::session::CAPABILITY_GO_DECLARATIONS_V1.to_owned(),
    ];
    let old_conn = CONN_A;
    let (old_lease, _old_commands) = registry
        .register(MACHINE_A, old_conn, Vec::new())
        .expect("old session slot");
    registry.mark_accepted(MACHINE_A, old_conn, &capabilities);
    let test_report = report_with(Some(snapshot(false)));
    let origin = crate::machine_info::ReportOrigin::Control {
        link: old_lease.report_link(),
        registry: registry.clone(),
    };
    crate::machine_info::apply_report_with_origin(
        &pool,
        OWNER,
        MACHINE_A,
        &test_report,
        &capabilities,
        Uuid::now_v7(),
        origin.clone(),
    )
    .await?;
    assert!(
        launch_of(&pool, MACHINE_A, old_conn, RESTORE, "pi", "go-pi")
            .await
            .is_some()
    );

    drop(old_lease);
    let new_conn = CONN_B;
    let (new_lease, _new_commands) = registry
        .register(MACHINE_A, new_conn, Vec::new())
        .expect("new session slot");
    registry.mark_accepted(MACHINE_A, new_conn, &capabilities);
    assert_ne!(old_conn, new_conn);
    let stale = report_with(Some(canterlot_proto::go_declarations::empty_declarations()));
    let outcome = crate::machine_info::apply_report_with_origin(
        &pool,
        OWNER,
        MACHINE_A,
        &stale,
        &capabilities,
        Uuid::now_v7(),
        origin,
    )
    .await?;
    assert!(outcome.is_empty(), "stale report must not trigger wakeups");
    // Старые строки не переписаны пустым отчётом старого соединения.
    assert!(
        launch_of(&pool, MACHINE_A, old_conn, RESTORE, "pi", "go-pi")
            .await
            .is_some()
    );
    let mut read_conn = pool.acquire().await?;
    assert!(
        load_launch_set_in_tx(
            &mut read_conn,
            OWNER,
            MACHINE_A,
            new_conn,
            RESTORE,
            "pi",
            "go-pi"
        )
        .await?
        .is_none()
    );
    drop(read_conn);

    let fresh_origin = crate::machine_info::ReportOrigin::Control {
        link: new_lease.report_link(),
        registry: registry,
    };
    let fresh = report_with(Some(snapshot(false)));
    crate::machine_info::apply_report_with_origin(
        &pool,
        OWNER,
        MACHINE_A,
        &fresh,
        &capabilities,
        Uuid::now_v7(),
        fresh_origin,
    )
    .await?;
    assert!(
        launch_of(&pool, MACHINE_A, new_conn, RESTORE, "pi", "go-pi")
            .await
            .is_some()
    );
    drop(new_lease);
    Ok(())
}

#[tokio::test]
async fn concurrent_report_write_serializes_and_queries_read_without_blocking() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let mut holder = crate::db::begin(&pool).await?;
    sqlx::query("select id from owners where id=$1 for update")
        .bind(OWNER)
        .execute(&mut *holder)
        .await?;
    sqlx::query("select id from machines where id=$1 for no key update")
        .bind(MACHINE_A)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let deck = snapshot(false);
    let writer = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let report = report_with(Some(deck));
            let registry = crate::session::Registry::new(Default::default());
            let conn = CONN_B;
            let (_lease, _commands) = registry
                .register(MACHINE_A, conn, Vec::new())
                .expect("writer session slot");
            crate::machine_info::apply_report_with_origin(
                &pool,
                OWNER,
                MACHINE_A,
                &report,
                &[
                    "pilot_v1".to_owned(),
                    crate::session::CAPABILITY_GO_DECLARATIONS_V1.to_owned(),
                ],
                Uuid::now_v7(),
                crate::machine_info::ReportOrigin::Control {
                    link: _lease.report_link(),
                    registry: registry,
                },
            )
            .await
        })
    };
    waiting_behind(&pool, holder_pid, 1).await;
    // NOWAIT на строке машины видит занятость, а чтение объявлений не ждёт писателя.
    let mut probe = pool.acquire().await?;
    let busy = sqlx::query("select id from machines where id=$1 for no key update nowait")
        .bind(MACHINE_A)
        .execute(&mut *probe)
        .await
        .unwrap_err();
    assert_eq!(
        busy.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("55P03")
    );
    let read = load_launch_sets_in_tx(&mut probe, OWNER, MACHINE_A, CONN_A, RESTORE);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), read)
            .await?
            .is_ok()
    );
    assert!(
        load_launch_sets_in_tx(&mut probe, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?
            .is_empty()
    );

    holder.rollback().await?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), writer).await??;
    result?;
    // После блокировки строки машины отчёт применился целиком; читаемое поколение то же.
    let applied = load_launch_sets_in_tx(&mut probe, OWNER, MACHINE_A, CONN_A, RESTORE).await?;
    assert!(applied.is_empty(), "writer used its own connection id");
    let count: i64 =
        sqlx::query_scalar("select count(*) from go_launch_declarations where machine_id=$1")
            .bind(MACHINE_A)
            .fetch_one(&pool)
            .await?;
    assert_eq!(count, 3);
    Ok(())
}

async fn waiting_behind(pool: &PgPool, holder: i32, count: i64) {
    for _ in 0..500_000 {
        let waiting: i64 = sqlx::query_scalar(
            "with recursive chain(pid) as (
               select pid from pg_stat_activity
                where datname=current_database() and $1=any(pg_blocking_pids(pid))
               union
               select a.pid from pg_stat_activity a
                 join chain c on c.pid=any(pg_blocking_pids(a.pid))
             ) select count(*) from chain",
        )
        .bind(holder)
        .fetch_one(pool)
        .await
        .expect("blocking count");
        if waiting >= count {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("{count} waiting backends never appeared");
}

async fn waiting_behind_result(
    pool: &PgPool,
    holder: i32,
    count: i64,
) -> Result<bool, sqlx::Error> {
    for _ in 0..500_000 {
        let waiting: i64 = sqlx::query_scalar(
            "with recursive chain(pid) as (
               select pid from pg_stat_activity
                where datname=current_database() and $1=any(pg_blocking_pids(pid))
               union
               select a.pid from pg_stat_activity a
                 join chain c on c.pid=any(pg_blocking_pids(a.pid))
             ) select count(*) from chain",
        )
        .bind(holder)
        .fetch_one(pool)
        .await?;
        if waiting >= count {
            return Ok(true);
        }
        tokio::task::yield_now().await;
    }
    Ok(false)
}

fn one_account_deck(profile: Uuid, revision: Uuid, model: &str) -> GoDeclarations {
    GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources: vec![source(
            "go-primary",
            profile,
            revision,
            GoSourceState::Ready,
        )],
        launches: vec![launch(
            "pi",
            "go-primary",
            profile,
            revision,
            GoCatalogState::Ready,
            &[model],
        )],
    }
}

async fn concurrent_replacement_case(
    pool: &PgPool,
    plural: bool,
    old_set: &GoLaunchSet,
) -> TestResult {
    let new_deck = one_account_deck(PROFILE_B, REVISION_B2, MODEL_FREE);
    let (sources, launches) = parse_declarations(&new_deck).expect("valid new deck");
    let mut holder = crate::db::begin(pool).await?;
    replace_declarations_in_tx(
        &mut holder,
        MACHINE_A,
        CONN_B,
        RESTORE,
        now(),
        sources,
        launches,
    )
    .await?;
    sqlx::query("lock table go_launch_models in access exclusive mode")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let mut probe = crate::db::begin(pool).await?;
    let busy = sqlx::query("lock table go_launch_models in access share mode nowait")
        .execute(&mut *probe)
        .await
        .unwrap_err();
    assert_eq!(
        busy.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("55P03")
    );
    let _ = probe.rollback().await;
    let pool_for_query = pool.clone();
    let mut query = tokio::spawn(async move {
        let mut conn = pool_for_query.acquire().await?;
        if plural {
            Ok::<_, sqlx::Error>(
                load_launch_sets_in_tx(&mut conn, OWNER, MACHINE_A, CONN_A, RESTORE)
                    .await?
                    .into_iter()
                    .next(),
            )
        } else {
            load_launch_set_in_tx(
                &mut conn,
                OWNER,
                MACHINE_A,
                CONN_A,
                RESTORE,
                "pi",
                "go-primary",
            )
            .await
        }
    });
    let blocked = waiting_behind_result(pool, holder_pid, 1).await;
    let blocked = match blocked {
        Ok(value) => value,
        Err(error) => {
            let _ = holder.rollback().await;
            query.abort();
            let _ = query.await;
            return Err(error.into());
        }
    };
    if !blocked {
        let _ = holder.rollback().await;
        query.abort();
        let _ = query.await;
        return Err("query never blocked behind replacement".into());
    }
    if let Err(error) = holder.commit().await {
        query.abort();
        let _ = query.await;
        return Err(error.into());
    }
    let result = match tokio::time::timeout(Duration::from_secs(10), &mut query).await {
        Ok(joined) => joined??,
        Err(_) => {
            query.abort();
            let _ = query.await;
            return Err("blocked query did not finish after commit".into());
        }
    };
    if let Some(found) = result {
        assert_eq!(&found, old_set, "read must be one complete snapshot");
    }
    // Контроль нового состояния: после COMMIT читается целая новая запись.
    let new_set = load_launch_set_in_tx(
        &mut *pool.acquire().await?,
        OWNER,
        MACHINE_A,
        CONN_B,
        RESTORE,
        "pi",
        "go-primary",
    )
    .await?
    .expect("new launch after commit");
    assert_eq!(new_set.profile_id, PROFILE_B);
    assert_eq!(new_set.binding_revision, REVISION_B2);
    assert_eq!(new_set.models, vec![MODEL_FREE]);
    assert_eq!(new_set.connection_id, CONN_B);
    assert!(
        load_launch_set_in_tx(
            &mut *pool.acquire().await?,
            OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE,
            "pi",
            "go-primary",
        )
        .await?
        .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn concurrent_replacement_reads_one_complete_launch_snapshot_for_single_and_plural()
-> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    for plural in [false, true] {
        let old_deck = one_account_deck(PROFILE_A, REVISION_A, MODEL_PAID);
        assert_eq!(
            apply(&pool, MACHINE_A, CONN_A, RESTORE, true, Some(&old_deck)).await?,
            DeclarationOutcome::Applied {
                sources: 1,
                launches: 1
            }
        );
        let old_set = load_launch_set_in_tx(
            &mut *pool.acquire().await?,
            OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE,
            "pi",
            "go-primary",
        )
        .await?
        .expect("old control launch");
        assert_eq!(old_set.models, vec![MODEL_PAID]);
        concurrent_replacement_case(&pool, plural, &old_set).await?;
    }
    Ok(())
}

fn native_test_catalog(profile_name: &str, source: &str) -> GoNativeCatalog {
    GoNativeCatalog {
        pending_profiles: Vec::new(),
        schema_version: canterlot_proto::go_native_catalog::SCHEMA_VERSION,
        entries: vec![GoNativeCatalogEntry {
            profile_name: profile_name.into(),
            harness: "pi".into(),
            native_profile_id: Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0060)
                .to_string(),
            native_revision: Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0061).to_string(),
            usage_source: source.into(),
            catalog_state: GoCatalogState::Ready as i32,
            models: vec![GoLaunchModel {
                model: MODEL_PAID.into(),
                efforts: vec!["medium".into(), "high".into()],
                default_effort: "medium".into(),
            }],
        }],
    }
}

async fn finish_native_scope_sync(
    registry: &crate::session::Registry,
    machine: Uuid,
    connection: Uuid,
) -> u64 {
    let scope = registry
        .live_connection_scope(machine, connection)
        .expect("live scope");
    assert!(scope.report_sync_pending);
    let generation = scope.report_generation;
    let scopes = scope.report_scopes.clone().unwrap_or_default();
    let finished = registry
        .finish_report_scope_update_and_send(machine, connection, generation, &scopes, Vec::new())
        .await;
    assert!(matches!(finished, crate::session::SnapshotFinish::Sent(0)));
    generation
}

#[tokio::test]
async fn native_reader_and_resolution_require_same_live_committed_report() -> TestResult {
    let pool = crate::testkit::db().await;
    seed(&pool).await?;
    let registry = crate::session::Registry::new(Default::default());
    let capabilities = vec![
        "pilot_v1".to_owned(),
        crate::session::CAPABILITY_GO_DECLARATIONS_V1.to_owned(),
        crate::session::CAPABILITY_GO_NATIVE_CATALOG_V1.to_owned(),
    ];
    let (_lease, _commands) = registry.register(MACHINE_A, CONN_A, Vec::new()).unwrap();
    registry.mark_accepted(MACHINE_A, CONN_A, &capabilities);
    let origin = crate::machine_info::ReportOrigin::Control {
        link: _lease.report_link(),
        registry: registry.clone(),
    };
    let native = native_test_catalog("native-main", "go-primary");
    assert!(canterlot_proto::go_native_catalog::valid_native_catalog(
        &native
    ));
    let mut report = report_with(Some(snapshot(false)));
    report.go_native_catalog = Some(native.clone());
    crate::machine_info::apply_report_with_origin(
        &pool,
        OWNER,
        MACHINE_A,
        &report,
        &capabilities,
        Uuid::now_v7(),
        origin.clone(),
    )
    .await?;

    let mut conn = pool.acquire().await?;
    assert!(
        load_current_native_catalog_in_tx(&mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?
            .is_none(),
        "evidence must stay hidden while report sync is pending"
    );
    assert!(
        resolve_native_candidate_in_tx(
            &mut conn,
            &registry,
            OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE,
            "native-main",
        )
        .await?
        .is_none()
    );
    drop(conn);

    let generation = finish_native_scope_sync(&registry, MACHINE_A, CONN_A).await;
    let mut conn = pool.acquire().await?;
    assert_eq!(
        load_current_native_catalog_in_tx(&mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?,
        Some(native.clone())
    );
    let candidate = resolve_native_candidate_in_tx(
        &mut conn,
        &registry,
        OWNER,
        MACHINE_A,
        CONN_A,
        RESTORE,
        "native-main",
    )
    .await?
    .expect("ready candidate");
    assert_eq!(
        candidate.native_profile_id,
        Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0060)
    );
    assert_eq!(
        candidate.native_revision,
        Uuid::from_u128(0x4500_0000_0000_7000_8000_0000_0000_0061)
    );
    assert_eq!(candidate.source_profile_id, PROFILE_A);
    assert_eq!(candidate.source_binding_revision, REVISION_A);
    assert!(candidate.account_revision > 0);
    assert_eq!(candidate.harness, "pi");
    assert_eq!(candidate.usage_source, "go-primary");
    assert_eq!(candidate.models.len(), 1);
    assert_eq!(candidate.models[0].model, MODEL_PAID);
    drop(conn);

    let pending = registry
        .begin_report_apply(MACHINE_A, CONN_A)
        .expect("live apply token");
    let mut conn = pool.acquire().await?;
    assert!(
        load_current_native_catalog_in_tx(&mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?
            .is_none(),
        "evidence must stay hidden while report apply is pending"
    );
    assert!(
        resolve_native_candidate_in_tx(
            &mut conn,
            &registry,
            OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE,
            "native-main",
        )
        .await?
        .is_none()
    );
    drop(conn);
    registry.finish_report_apply(MACHINE_A, CONN_A, pending);
    let mut conn = pool.acquire().await?;
    assert_eq!(
        load_current_native_catalog_in_tx(&mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?,
        Some(native.clone()),
        "an aborted newer apply must not erase the committed snapshot"
    );
    drop(conn);

    // Новый отчёт с прежними метками поднимает поколение и снова скрывает
    // доказательства до окончания синхронизации.
    crate::machine_info::apply_report_with_origin(
        &pool,
        OWNER,
        MACHINE_A,
        &report,
        &capabilities,
        Uuid::now_v7(),
        origin.clone(),
    )
    .await?;
    let mut conn = pool.acquire().await?;
    assert!(
        load_current_native_catalog_in_tx(&mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?
            .is_none()
    );
    drop(conn);
    let next_generation = finish_native_scope_sync(&registry, MACHINE_A, CONN_A).await;
    assert_eq!(next_generation, generation + 1);
    let mut conn = pool.acquire().await?;
    assert_eq!(
        load_current_native_catalog_in_tx(&mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?,
        Some(native.clone())
    );
    assert!(
        resolve_native_candidate_in_tx(
            &mut conn,
            &registry,
            OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE,
            "native-main",
        )
        .await?
        .is_some()
    );
    drop(conn);

    let empty = canterlot_proto::go_native_catalog::empty_native_catalog();
    let mut empty_report = report_with(Some(snapshot(false)));
    empty_report.go_native_catalog = Some(empty.clone());
    crate::machine_info::apply_report_with_origin(
        &pool,
        OWNER,
        MACHINE_A,
        &empty_report,
        &capabilities,
        Uuid::now_v7(),
        origin.clone(),
    )
    .await?;
    finish_native_scope_sync(&registry, MACHINE_A, CONN_A).await;
    let mut conn = pool.acquire().await?;
    assert_eq!(
        load_current_native_catalog_in_tx(&mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?,
        Some(empty)
    );
    assert!(
        resolve_native_candidate_in_tx(
            &mut conn,
            &registry,
            OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE,
            "native-main",
        )
        .await?
        .is_none()
    );
    drop(conn);

    // Смена поколения восстановления и владельца должна проверяться по базе.
    crate::machine_info::apply_report_with_origin(
        &pool,
        OWNER,
        MACHINE_A,
        &report,
        &capabilities,
        Uuid::now_v7(),
        origin.clone(),
    )
    .await?;
    finish_native_scope_sync(&registry, MACHINE_A, CONN_A).await;
    sqlx::query("update installation set restore_generation=$1")
        .bind(RESTORE_2)
        .execute(&pool)
        .await?;
    let mut conn = pool.acquire().await?;
    assert!(
        load_current_native_catalog_in_tx(&mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE)
            .await?
            .is_none()
    );
    assert!(
        load_current_native_catalog_in_tx(
            &mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE_2
        )
        .await?
        .is_none()
    );
    drop(conn);
    crate::machine_info::apply_report_with_origin(
        &pool,
        OWNER,
        MACHINE_A,
        &report,
        &capabilities,
        Uuid::now_v7(),
        origin.clone(),
    )
    .await?;
    finish_native_scope_sync(&registry, MACHINE_A, CONN_A).await;
    let mut conn = pool.acquire().await?;
    assert_eq!(
        load_current_native_catalog_in_tx(
            &mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE_2
        )
        .await?,
        Some(native.clone())
    );
    sqlx::query("update machines set owner_id=$2 where id=$1")
        .bind(MACHINE_A)
        .bind(OTHER_OWNER)
        .execute(&pool)
        .await?;
    assert!(
        load_current_native_catalog_in_tx(
            &mut conn, &registry, OWNER, MACHINE_A, CONN_A, RESTORE_2
        )
        .await?
        .is_none()
    );
    assert!(
        load_current_native_catalog_in_tx(
            &mut conn,
            &registry,
            OTHER_OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE_2
        )
        .await?
        .is_none()
    );
    drop(conn);

    // Замена соединения убирает прежние доказательства и не пускает отчёт
    // старого соединения в новый слот.
    registry.revoke(MACHINE_A, CONN_A);
    assert!(
        load_current_native_catalog_in_tx(
            &mut *pool.acquire().await?,
            &registry,
            OTHER_OWNER,
            MACHINE_A,
            CONN_A,
            RESTORE_2
        )
        .await?
        .is_none()
    );
    let (_new_lease, _new_commands) = registry.register(MACHINE_A, CONN_B, Vec::new()).unwrap();
    registry.mark_accepted(MACHINE_A, CONN_B, &capabilities);
    assert!(
        load_current_native_catalog_in_tx(
            &mut *pool.acquire().await?,
            &registry,
            OTHER_OWNER,
            MACHINE_A,
            CONN_B,
            RESTORE_2
        )
        .await?
        .is_none()
    );
    let stale_origin = crate::machine_info::ReportOrigin::Control {
        link: _lease.report_link(),
        registry: registry.clone(),
    };
    let released = crate::machine_info::apply_report_with_origin(
        &pool,
        OTHER_OWNER,
        MACHINE_A,
        &report,
        &capabilities,
        Uuid::now_v7(),
        stale_origin,
    )
    .await?;
    assert!(released.is_empty());
    assert!(
        load_current_native_catalog_in_tx(
            &mut *pool.acquire().await?,
            &registry,
            OTHER_OWNER,
            MACHINE_A,
            CONN_B,
            RESTORE_2
        )
        .await?
        .is_none()
    );
    let fresh_origin = crate::machine_info::ReportOrigin::Control {
        link: _new_lease.report_link(),
        registry: registry.clone(),
    };
    crate::machine_info::apply_report_with_origin(
        &pool,
        OTHER_OWNER,
        MACHINE_A,
        &report,
        &capabilities,
        Uuid::now_v7(),
        fresh_origin,
    )
    .await?;
    finish_native_scope_sync(&registry, MACHINE_A, CONN_B).await;
    let mut conn = pool.acquire().await?;
    assert_eq!(
        load_current_native_catalog_in_tx(
            &mut conn,
            &registry,
            OTHER_OWNER,
            MACHINE_A,
            CONN_B,
            RESTORE_2
        )
        .await?,
        Some(native)
    );
    Ok(())
}
