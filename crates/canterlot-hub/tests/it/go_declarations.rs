//! Настоящий gRPC-отчёт машины с объявлениями именованных профилей Go проходит
//! через согласованную возможность в одноразовую PostgreSQL и читается обратно
//! точным запросом источника и запусков.

use crate::support::task3::{connect_with, installed_wire_seed};
use canterlot_hub::{config::HubTimers, go_declarations, testkit};
use canterlot_proto::go_declarations::{SCHEMA_VERSION, empty_declarations};
use canterlot_proto::worker::v1::{
    ControlUp, GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel,
    GoSourceDeclaration, GoSourceState, control_up,
};
use sqlx::PgPool;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const PROFILE_A: Uuid = Uuid::from_u128(0x4510_0000_0000_7000_8000_0000_0000_0030);
const PROFILE_B: Uuid = Uuid::from_u128(0x4510_0000_0000_7000_8000_0000_0000_0031);
const REV_A: Uuid = Uuid::from_u128(0x4510_0000_0000_7000_8000_0000_0000_0040);
const REV_B: Uuid = Uuid::from_u128(0x4510_0000_0000_7000_8000_0000_0000_0041);
const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/subq-savant-1.4-free";

fn model_details(models: &[&str]) -> Vec<GoLaunchModel> {
    models
        .iter()
        .map(|model| GoLaunchModel {
            model: (*model).into(),
            efforts: vec!["medium".into(), "high".into()],
            default_effort: "medium".into(),
        })
        .collect()
}

fn declarations() -> GoDeclarations {
    GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources: vec![
            GoSourceDeclaration {
                account: "go-primary".into(),
                profile_id: PROFILE_A.to_string(),
                binding_revision: REV_A.to_string(),
                source_state: GoSourceState::Ready as i32,
            },
            GoSourceDeclaration {
                account: "go-pi".into(),
                profile_id: PROFILE_B.to_string(),
                binding_revision: REV_B.to_string(),
                source_state: GoSourceState::Ready as i32,
            },
        ],
        launches: vec![
            GoLaunchDeclaration {
                harness: "pi".into(),
                account: "go-primary".into(),
                profile_id: PROFILE_A.to_string(),
                binding_revision: REV_A.to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.into(), MODEL_FREE.into()],
                model_details: model_details(&[MODEL_PAID, MODEL_FREE]),
            },
            GoLaunchDeclaration {
                harness: "opencode".into(),
                account: "go-primary".into(),
                profile_id: PROFILE_A.to_string(),
                binding_revision: REV_A.to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.into()],
                model_details: model_details(&[MODEL_PAID]),
            },
            GoLaunchDeclaration {
                harness: "pi".into(),
                account: "go-pi".into(),
                profile_id: PROFILE_B.to_string(),
                binding_revision: REV_B.to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.into()],
                model_details: model_details(&[MODEL_PAID]),
            },
        ],
    }
}

async fn wait_declarations(pool: &PgPool, machine: Uuid) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from go_launch_declarations where machine_id=$1",
            )
            .bind(machine)
            .fetch_one(pool)
            .await
            .expect("declaration count");
            if count > 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn negotiated_machine_report_persists_exact_go_declarations() -> TestResult {
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub(pool.clone(), HubTimers::default()).await;
    let seed = installed_wire_seed(&pool, &hub).await;
    let client = connect_with(
        &hub,
        &seed,
        Uuid::now_v7(),
        &[
            "pilot_v1",
            canterlot_proto::go_declarations::CAPABILITY_GO_DECLARATIONS_V1,
        ],
        chrono::Utc::now().timestamp_millis() as u64,
    )
    .await;
    let mut report = crate::support::task3::report();
    report.go_declarations = Some(declarations());
    client
        .tx
        .send(ControlUp {
            msg: Some(control_up::Msg::MachineReport(report)),
        })
        .await?;
    wait_declarations(&pool, seed.machine_id).await?;

    let connection = hub
        .registry
        .connection_id(seed.machine_id)
        .expect("accepted control connection");
    let restore = hub.installation.restore_generation;
    let mut conn = pool.acquire().await?;
    let poll = go_declarations::load_poll_source_in_tx(
        &mut conn,
        seed.owner_id,
        seed.machine_id,
        connection,
        restore,
        "go-pi",
    )
    .await?
    .expect("Pi-only poll source persisted");
    assert_eq!(poll.profile_id, PROFILE_B);
    assert_eq!(poll.binding_revision, REV_B);
    let sets = go_declarations::load_launch_sets_in_tx(
        &mut conn,
        seed.owner_id,
        seed.machine_id,
        connection,
        restore,
    )
    .await?;
    assert_eq!(sets.len(), 3);
    let a_oc = go_declarations::load_launch_set_in_tx(
        &mut conn,
        seed.owner_id,
        seed.machine_id,
        connection,
        restore,
        "opencode",
        "go-primary",
    )
    .await?
    .expect("shared A opencode launch");
    assert_eq!(a_oc.models, vec![MODEL_PAID]);
    assert!(
        go_declarations::load_launch_set_in_tx(
            &mut conn,
            seed.owner_id,
            seed.machine_id,
            connection,
            restore,
            "opencode",
            "go-pi",
        )
        .await?
        .is_none()
    );

    // Поддерживающий воркер присылает пустой полный снимок — строки очищаются.
    let mut empty_report = crate::support::task3::report();
    empty_report.go_declarations = Some(empty_declarations());
    client
        .tx
        .send(ControlUp {
            msg: Some(control_up::Msg::MachineReport(empty_report)),
        })
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from go_launch_declarations where machine_id=$1",
            )
            .bind(seed.machine_id)
            .fetch_one(&pool)
            .await
            .expect("declaration count");
            if count == 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(
        go_declarations::load_launch_sets_in_tx(
            &mut conn,
            seed.owner_id,
            seed.machine_id,
            connection,
            restore,
        )
        .await?
        .is_empty()
    );

    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}
