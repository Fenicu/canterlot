use super::*;
use crate::{
    ingest::{Ingest, IngestOutcome, JournalKind},
    session::CommandFrameKind,
};
use pb::record_body::Body;

fn batch(journal: Uuid, first: u64, bodies: Vec<Body>) -> pb::JournalRecords {
    pb::JournalRecords {
        journal_id: journal.to_string(),
        records: (first..)
            .zip(bodies)
            .map(|(seq, body)| pb::JournalRecord {
                seq,
                body: Some(pb::RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

async fn post(owner: &TestClient, path: &str, body: Value) -> Value {
    let response = owner
        .send(
            Method::POST,
            path,
            Some(&Uuid::now_v7().to_string()),
            Some(body),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{path} {}",
        response.json::<Value>()
    );
    response.json()
}

// Подключаем настоящую приватную очередь к тому же Control, который
// объявил обе привязки и получил замеры. Ответы журналов даёт стенд.
pub(super) async fn both(hub: &HubGrpc, owner: &TestClient, link: Link) -> Result {
    selected(
        hub,
        owner,
        link,
        &[("main", "opencode"), ("secondary", "pi")],
    )
    .await
}

pub(super) async fn selected(
    hub: &HubGrpc,
    owner: &TestClient,
    link: Link,
    pairs: &[(&str, &str)],
) -> Result {
    let Link {
        id,
        lease,
        _data,
        commands,
    } = link;
    let mut queue = hub.registry.control_queue(&lease, commands);
    let digest = [1u8; 32];
    let cj: Uuid = sqlx::query_scalar("select cj_journal_id from machines where id=$1")
        .bind(SOURCE)
        .fetch_one(&hub.pool)
        .await?;
    let ingest = Ingest::new(hub.pool.clone()).with_registry(hub.registry.clone());
    let wait = std::time::Duration::from_secs(8);
    for (number, &(label, harness)) in (1u64..).zip(pairs) {
        let view = inventory(owner).await;
        let choice = view["native_choices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["label"] == label)
            .unwrap();
        assert_eq!(choice["status"], "measured");
        let created=post(owner,"/api/v1/conversations/go-native",json!({
            "machine_id":SOURCE,"label":label,"revision":choice["revision"],"harness":harness,"model":MODEL,
            "effort":"low","workdir":"/tmp/synthetic","permission_mode":"bypass"
        })).await;
        assert_eq!(created["started"], false);
        let conversation = created["conversation_id"].as_str().unwrap();
        let (down, CommandFrameKind::NativeStart(handoff)) =
            tokio::time::timeout(wait, queue.recv()).await?.unwrap()
        else {
            panic!("expected private start")
        };
        let Some(Msg::Command(start)) = down.msg else {
            panic!("missing start")
        };
        assert!(
            native::start::authorize_dequeue(
                &hub.pool,
                &hub.registry,
                *handoff,
                &start,
                &hub.limits
            )
            .await
        );
        let Some(pb::command::Kind::GoNativeStart(launch)) = &start.kind else {
            panic!("wrong start")
        };
        let pin = launch.binding.as_ref().unwrap();
        assert_eq!(pin.usage_source, label);
        assert_eq!(pin.profile_name, label);
        assert_eq!(pin.harness, harness);
        assert_eq!(pin.pricing, pb::GoPricing::Paid as i32);
        let stored = batch(
            cj,
            number,
            vec![Body::CommandStored(pb::CommandStored {
                command_id: start.command_id.clone(),
                dispatch_attempt: start.dispatch_attempt,
                machine_time_ms: 123,
            })],
        );
        assert_eq!(
            ingest
                .apply_batch(SOURCE, &digest, JournalKind::Cj, &stored)
                .await?,
            IngestOutcome::Committed { up_to_seq: number }
        );
        let state = |s: &str| {
            Body::ExecutionState(pb::ExecutionState {
                execution_id: start.execution_id.clone(),
                generation: 1,
                state: s.into(),
                ..Default::default()
            })
        };
        let running = batch(
            Uuid::now_v7(),
            1,
            vec![
                Body::JournalOpened(pb::JournalOpened {
                    execution_id: start.execution_id.clone(),
                    generation: 1,
                    supervisor_protocol_version: canterlot_proto::limits::IPC_PROTOCOL_VERSION,
                }),
                state("starting"),
                state("running"),
            ],
        );
        assert_eq!(
            ingest
                .apply_batch(SOURCE, &digest, JournalKind::Sj, &running)
                .await?,
            IngestOutcome::Committed { up_to_seq: 3 }
        );
        let turn = post(
            owner,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            json!({"content":[{"type":"text","text":"Synthetic input"}],"device_id":"phone"}),
        )
        .await;
        assert_eq!(turn["go_account"], label);
        assert_eq!(turn["go_confirmed"], true);
        let (down, _) = tokio::time::timeout(wait, queue.recv()).await?.unwrap();
        let Some(Msg::GoNativeInputProbe(probe)) = down.msg else {
            panic!("missing readiness probe")
        };
        assert!(
            hub.registry
                .mark_readiness_probe_sent(&lease, &digest, &probe)
        );
        assert_eq!(turn["command_id"], probe.command_id);
        let offer = Uuid::now_v7().to_string();
        hub.registry.receive_readiness_reply(
            &lease,
            &digest,
            pb::GoNativeInputReadinessReply {
                correlation: Some(probe.clone()),
                status: pb::GoNativeInputReadinessStatus::ProbeReady as i32,
                offer_id: offer.clone(),
                ..Default::default()
            },
        );
        let (down, kind) = tokio::time::timeout(wait, queue.recv()).await?.unwrap();
        assert_eq!(kind, CommandFrameKind::PersistedGrant);
        let Some(Msg::GoNativeInputDelivery(delivery)) = down.msg else {
            panic!("missing delivery")
        };
        assert_eq!(delivery.correlation.as_ref(), Some(&probe));
        assert_eq!(delivery.offer_id, offer);
        assert!(
            crate::grpc::control::deliver_persisted_native_input(
                hub, &lease, OWNER, id, &digest, &delivery
            )
            .await
            .is_some()
        );
        let Some(pb::command::Kind::GoNativeInput(input)) = delivery.command.unwrap().kind else {
            panic!("wrong delivery")
        };
        assert_eq!(input.binding.as_ref(), Some(pin));
        assert_eq!(turn["input_id"], input.input.unwrap().input_id);
        println!("delivered paid input {harness}/{label}");
    }
    let charged: Vec<(String, String)> = sqlx::query_as(
        "select account,harness from quota_turn_assignments
        where billing='paid' and state='assigned' order by account",
    )
    .fetch_all(&hub.pool)
    .await?;
    assert_eq!(
        charged,
        pairs
            .iter()
            .map(|(label, harness)| (label.to_string(), harness.to_string()))
            .collect::<Vec<_>>()
    );
    Ok(())
}
