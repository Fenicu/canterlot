use super::*;
use canterlot_proto::worker::v1::{RevokeSecret, SecretDeliver};

enum Boundary {
    Disconnect,
    Retire,
    Published,
}

async fn at_fence(boundary: Boundary) {
    let (_root, thread, manager, _relay) = catalog_environment().await;
    let base = tempfile::tempdir_in("/dev/shm").unwrap();
    let config = crate::config::SecretConfig {
        base_dir: Some(base.path().join("files")),
    };
    manager.set_secrets(config.clone());
    let conversation = Uuid::now_v7();
    let execution = Uuid::now_v7();
    catalog_execution(&manager.shared, execution, conversation, 1);
    let request_id = Uuid::now_v7().to_string();
    let request = SecretDeliver {
        conversation_id: conversation.to_string(),
        request_id: request_id.clone(),
        generation: 1,
        value: b"synthetic".to_vec(),
        expires_at_ms: i64::MAX as u64,
    };
    let (resume, gate) = std::sync::mpsc::channel();
    let (entered, paused) = tokio::sync::oneshot::channel();
    let probe = if matches!(boundary, Boundary::Published) {
        &crate::secret::AFTER_FENCE
    } else {
        &crate::secret::DELIVERY_PROBE
    };
    *probe.lock().unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        gate.recv_timeout(Duration::from_secs(10)).unwrap();
    }));
    let shared = manager.shared();
    let delivery =
        tokio::spawn(async move { crate::secret::publish(&shared, config, request).await });
    paused.await.unwrap();
    if matches!(boundary, Boundary::Retire) {
        manager
            .shared
            .infos
            .lock()
            .unwrap()
            .get_mut(&execution)
            .unwrap()
            .retired = true;
        resume.send(()).unwrap();
        delivery.await.unwrap().unwrap();
    } else {
        delivery.abort();
        assert!(delivery.await.unwrap_err().is_cancelled());
        resume.send(()).unwrap();
    }
    if matches!(boundary, Boundary::Published) {
        let revoke = RevokeSecret {
            conversation_id: conversation.to_string(),
            request_id: request_id.clone(),
            up_to: 1,
            max_expires_at_ms: i64::MAX as u64,
            reason: "revoked".into(),
        };
        let command = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            kind: Some(Kind::RevokeSecret(revoke.clone())),
            ..Default::default()
        };
        revoke_secret(&manager.shared, &command, &revoke)
            .await
            .unwrap();
    }
    manager.shutdown().await;
    let facts = thread
        .client()
        .call(|slot| {
            Ok(open(slot)?
                .cj_records_from(1, usize::MAX)?
                .into_iter()
                .filter_map(|record| record.body?.body)
                .collect::<Vec<_>>())
        })
        .await
        .unwrap();
    thread.close().await.unwrap();
    let fence = base
        .path()
        .join("files/.fences")
        .join(format!("{request_id}.json"));
    match boundary {
        Boundary::Disconnect => {
            assert!(
                !fence.exists(),
                "disconnect before fence published a generation"
            );
            assert!(facts.is_empty());
        }
        Boundary::Retire => {
            assert!(
                !fence.exists(),
                "retired conversation received a generation"
            );
            assert!(
                matches!(&facts[..], [Body::SecretFailed(f)] if f.reason == "unknown_conversation")
            );
        }
        Boundary::Published => {
            assert!(
                matches!(&facts[..], [Body::SecretDelivered(f), Body::SecretRemoved(r)]
                if f.request_id == request_id && r.request_id == request_id && !Path::new(&f.path).exists())
            );
        }
    }
}

#[tokio::test]
async fn disconnect_before_fence_cancels_publication() {
    at_fence(Boundary::Disconnect).await;
}

#[tokio::test]
async fn retirement_before_fence_prevents_publication() {
    at_fence(Boundary::Retire).await;
}

#[tokio::test]
async fn disconnect_after_fence_settles_before_revoke() {
    at_fence(Boundary::Published).await;
}
