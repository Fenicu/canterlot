//! Реальный путь Control через цикл сеанса воркера: `job_quiet_v1` согласуется
//! предложением и принятием, закрытие допуска пишется на диск до ответа, а снимок
//! показывает незавершённые записи фактов до их устойчивого применения.

use super::*;
use crate::support::{Behavior, Observed, ProtocolHub};
use canterlot_proto::{
    job_quiet::{CAPABILITY_JOB_QUIET_V1, release_proof, scope_digest_hex},
    worker::v1::{
        ControlDown, Hello, JobQuietAction, JobQuietDrainState, JobQuietFenceState, JobQuietReply,
        JobQuietRequest, StreamKind, control_down::Msg as Down, control_up::Msg as Up,
    },
};
use canterlot_worker::{
    admission::{AdmissionFence, FenceIdentity, FenceState},
    jobs::state::{self, Emitted, Finished, Spec},
};

async fn quiet_connected() -> (
    ProtocolHub,
    Hello,
    watch::Sender<bool>,
    watch::Receiver<SessionState>,
    JoinHandle<Result<(), WorkerError>>,
) {
    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities: vec![CAPABILITY_JOB_QUIET_V1.into()],
        ..Default::default()
    })
    .await;
    let (stop, mut state, join) = start(hub.config.clone(), store);
    wait_state(&mut state, SessionState::Live).await;
    let Observed::Hello(control, _) = hub.event().await else {
        panic!("missing control hello")
    };
    let Observed::Hello(data, _) = hub.event().await else {
        panic!("missing data hello")
    };
    assert!(
        control.job_quiet.is_some(),
        "worker must announce generations"
    );
    assert!(
        data.job_quiet.is_none(),
        "announcement belongs only to Control"
    );
    assert_eq!(data.connection_id, control.connection_id);
    (hub, control, stop, state, join)
}

fn scope_hex(byte: u8) -> String {
    scope_digest_hex(&[byte; 32])
}

fn operation(offset: u128) -> Uuid {
    Uuid::from_u128(0x7000 + offset)
}

fn request_for(
    hello: &Hello,
    action: JobQuietAction,
    operation_id: Uuid,
    round: u64,
    admission_generation: i64,
    scope: &str,
    scope_byte: u8,
) -> JobQuietRequest {
    let announce = hello.job_quiet.as_ref().expect("quiet announcement");
    JobQuietRequest {
        request_id: Uuid::now_v7().to_string(),
        challenge: Uuid::now_v7().to_string(),
        action: action as i32,
        installation_id: hello.installation_id.clone(),
        machine_id: hello.machine_id.clone(),
        restore_generation: hello.restore_generation.clone(),
        operation_id: operation_id.to_string(),
        round,
        admission_generation,
        connection_id: hello.connection_id.clone(),
        process_generation: announce.process_generation.clone(),
        lease_generation: announce.lease_generation.clone(),
        release_proof: if action == JobQuietAction::Release {
            release_proof(&[scope_byte; 32])
        } else {
            String::new()
        },
        scope_digest: scope.to_owned(),
    }
}

fn request(hello: &Hello, action: JobQuietAction, round: u64) -> JobQuietRequest {
    request_for(
        hello,
        action,
        operation(0),
        round,
        3,
        &scope_hex(0x11),
        0x11,
    )
}

async fn reply(hub: &mut ProtocolHub, request_id: &str) -> JobQuietReply {
    timeout(Duration::from_secs(5), async {
        loop {
            match hub.event().await {
                Observed::Control(message) => match message.msg {
                    Some(Up::JobQuietReply(reply)) if reply.request_id == request_id => {
                        return reply;
                    }
                    Some(Up::JobQuietReply(reply)) => {
                        panic!("reply for another request: {reply:?}")
                    }
                    Some(Up::Heartbeat(_) | Up::ReconcileReport(_) | Up::CjRecords(_)) => {}
                    other => panic!("unexpected control frame: {other:?}"),
                },
                Observed::Data(_) => {}
                Observed::Hello(..) => panic!("unexpected reconnect"),
            }
        }
    })
    .await
    .expect("quiet reply")
}

fn attempt(data_dir: &Path, job_id: Uuid, result: bool) {
    let dir = state::attempt_dir(data_dir, &job_id.to_string(), 1);
    std::fs::create_dir_all(&dir).unwrap();
    let spec = Spec {
        job_id: job_id.to_string(),
        attempt: 1,
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        workdir: data_dir.display().to_string(),
        allowed_roots: vec![data_dir.to_path_buf()],
        shell: "true".into(),
        env: vec![],
        timeout_seconds: 60,
        lease: "build".into(),
        lease_socket: None,
        log_max_bytes: 1024,
        label: "quiet".into(),
    };
    state::write_json(&dir.join(state::SPEC), &spec).unwrap();
    if result {
        state::write_json(
            &dir.join(state::RESULT),
            &Finished {
                outcome: "succeeded".into(),
                exit_code: Some(0),
                duration_ms: 1,
                log_bytes: 0,
                truncated: false,
                finished_at_ms: 2,
            },
        )
        .unwrap();
    }
}

#[tokio::test]
async fn quiet_begin_closes_busy_worker_and_drains_after_durable_facts() {
    let (mut hub, hello, stop, _state, join) = quiet_connected().await;
    let job_id = Uuid::now_v7();
    attempt(&hub.config.data_dir, job_id, false);

    let begin = request(&hello, JobQuietAction::Begin, 1);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(begin.clone())),
    })
    .await;
    let begun = reply(&mut hub, &begin.request_id).await;
    assert_eq!(begun.code, "ok", "{begun:?}");
    assert_eq!(begun.state, JobQuietFenceState::Closed as i32);
    assert_eq!(begun.drain, JobQuietDrainState::Pending as i32);
    assert_eq!(begun.pending_jobs, 1);
    assert_eq!(begun.outstanding.len(), 1);
    assert_eq!(begun.outstanding[0].job_id, job_id.to_string());
    assert_eq!(begun.process_generation, begin.process_generation);
    assert_eq!(begun.fence_process_generation, begin.process_generation);
    assert_eq!(begun.connection_id, hello.connection_id);
    assert_eq!(begun.operation_id, begin.operation_id);
    assert_eq!(begun.round, 1);
    assert_eq!(begun.admission_generation, begin.admission_generation);
    assert_eq!(begun.restore_generation, begin.restore_generation);
    assert_eq!(begun.scope_digest, begin.scope_digest);
    assert_eq!(begun.challenge, begin.challenge);

    // Повтор точного BEGIN идемпотентен и не меняет раунд.
    let again_request = JobQuietRequest {
        request_id: Uuid::now_v7().to_string(),
        ..begin.clone()
    };
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(again_request.clone())),
    })
    .await;
    let again = reply(&mut hub, &again_request.request_id).await;
    assert_eq!(again.code, "ok", "{again:?}");
    assert_eq!(again.drain, JobQuietDrainState::Pending as i32);
    assert_eq!(again.pending_jobs, 1);

    let status = request(&hello, JobQuietAction::Status, 1);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(status.clone())),
    })
    .await;
    let pending = reply(&mut hub, &status.request_id).await;
    assert_eq!(pending.drain, JobQuietDrainState::Pending as i32);
    assert_eq!(pending.pending_jobs, 1);

    let dir = state::attempt_dir(&hub.config.data_dir, &job_id.to_string(), 1);
    state::write_json(
        &dir.join(state::RESULT),
        &Finished {
            outcome: "succeeded".into(),
            exit_code: Some(0),
            duration_ms: 1,
            log_bytes: 0,
            truncated: false,
            finished_at_ms: 3,
        },
    )
    .unwrap();
    state::write_json(
        &dir.join(state::EMITTED),
        &Emitted {
            dispatched: true,
            waiting_lease: false,
            started: true,
            finished: true,
        },
    )
    .unwrap();
    state::touch(&dir.join(state::UPLOADED)).unwrap();

    let status2 = request(&hello, JobQuietAction::Status, 1);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(status2.clone())),
    })
    .await;
    let drained = reply(&mut hub, &status2.request_id).await;
    assert_eq!(drained.code, "ok", "{drained:?}");
    assert_eq!(drained.state, JobQuietFenceState::Closed as i32);
    assert_eq!(drained.drain, JobQuietDrainState::Drained as i32);
    assert_eq!(drained.pending_jobs, 0);
    assert!(drained.outstanding.is_empty());
    assert_eq!(drained.pending_results, 0);
    assert_eq!(drained.pending_fact_writes, 0);
    assert_eq!(drained.pending_uploads, 0);
    assert_eq!(drained.cj_journal_id, hello.cj_journal_id);
    assert!(!drained.cj_dirty);
    assert!(!drained.cj_ready_batch);

    stop_worker(stop, join).await;
}

#[tokio::test]
async fn quiet_failed_fact_write_and_bad_release_proof_stay_closed() {
    let (mut hub, hello, stop, _state, join) = quiet_connected().await;
    let job_id = Uuid::now_v7();
    attempt(&hub.config.data_dir, job_id, true);
    let dir = state::attempt_dir(&hub.config.data_dir, &job_id.to_string(), 1);
    // Итог записан, но факт в журнал и выгрузка не подтверждены: тишина не доказана.
    state::write_json(
        &dir.join(state::EMITTED),
        &Emitted {
            dispatched: true,
            waiting_lease: false,
            started: false,
            finished: false,
        },
    )
    .unwrap();

    let begin = request(&hello, JobQuietAction::Begin, 2);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(begin.clone())),
    })
    .await;
    let begun = reply(&mut hub, &begin.request_id).await;
    assert_eq!(begun.drain, JobQuietDrainState::Drained as i32);
    assert_eq!(begun.pending_fact_writes, 1);
    assert_eq!(begun.pending_uploads, 1);

    // Чужое соединение не подтверждает привязку.
    let wrong = JobQuietRequest {
        request_id: Uuid::now_v7().to_string(),
        challenge: Uuid::now_v7().to_string(),
        connection_id: Uuid::now_v7().to_string(),
        ..begin.clone()
    };
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(wrong.clone())),
    })
    .await;
    let refused = reply(&mut hub, &wrong.request_id).await;
    assert_eq!(refused.code, "bad_binding");

    // Освобождение без доказательства отмены до передачи запрещено.
    let mut release = request(&hello, JobQuietAction::Release, 2);
    release.release_proof.clear();
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(release.clone())),
    })
    .await;
    let missing = reply(&mut hub, &release.request_id).await;
    assert_ne!(missing.code, "ok");
    let status = request(&hello, JobQuietAction::Status, 2);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(status.clone())),
    })
    .await;
    assert_eq!(
        reply(&mut hub, &status.request_id).await.state,
        JobQuietFenceState::Closed as i32
    );

    let mut release = request(&hello, JobQuietAction::Release, 2);
    release.release_proof = release_proof(&[0x11; 32]);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(release.clone())),
    })
    .await;
    let released = reply(&mut hub, &release.request_id).await;
    assert_eq!(released.code, "ok", "{released:?}");
    assert_eq!(released.state, JobQuietFenceState::Open as i32);

    // Повтор того же освобождения идемпотентен.
    let repeated = JobQuietRequest {
        request_id: Uuid::now_v7().to_string(),
        challenge: Uuid::now_v7().to_string(),
        ..release
    };
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(repeated.clone())),
    })
    .await;
    let again = reply(&mut hub, &repeated.request_id).await;
    assert_eq!(again.code, "ok", "{again:?}");
    assert_eq!(again.state, JobQuietFenceState::Open as i32);

    stop_worker(stop, join).await;
}

#[tokio::test]
async fn quiet_request_burst_keeps_heartbeat_moving_and_replies_bounded() {
    let (mut hub, hello, stop, _state, join) = quiet_connected().await;
    let mut ids = Vec::new();
    for _ in 0..8 {
        let request = request(&hello, JobQuietAction::Status, 3);
        ids.push(request.request_id.clone());
        hub.send(ControlDown {
            msg: Some(Down::JobQuietRequest(request)),
        })
        .await;
    }
    let replies = timeout(Duration::from_secs(5), async {
        let mut seen_replies = std::collections::HashSet::new();
        let mut saw_reply = false;
        let mut last_heartbeat = None;
        let mut heartbeats_after_reply = 0usize;
        loop {
            match hub.event().await {
                Observed::Control(message) => match message.msg {
                    Some(Up::JobQuietReply(reply)) => {
                        assert!(ids.contains(&reply.request_id));
                        assert!(
                            seen_replies.insert(reply.request_id),
                            "duplicate quiet reply"
                        );
                        assert!(seen_replies.len() <= 8);
                        saw_reply = true;
                    }
                    Some(Up::Heartbeat(heartbeat)) => {
                        if let Some(previous) = last_heartbeat {
                            assert!(
                                heartbeat.seq > previous,
                                "heartbeat sequence must advance after reply: {previous} -> {}",
                                heartbeat.seq
                            );
                        }
                        last_heartbeat = Some(heartbeat.seq);
                        if saw_reply {
                            heartbeats_after_reply += 1;
                            if heartbeats_after_reply >= 2 {
                                return seen_replies.len();
                            }
                        }
                    }
                    Some(Up::ReconcileReport(_) | Up::CjRecords(_)) => {}
                    other => panic!("unexpected control frame: {other:?}"),
                },
                Observed::Data(_) => {}
                Observed::Hello(..) => panic!("unexpected reconnect"),
            }
        }
    })
    .await
    .expect("reply then advancing heartbeats under quiet requests");
    assert!(replies >= 1);
    assert!(replies <= 8);
    stop_worker(stop, join).await;
}

#[tokio::test]
async fn quiet_rejects_wrong_identity_generation_scope_and_duplicate_release() {
    let (mut hub, hello, stop, _state, join) = quiet_connected().await;
    let op = operation(0x10);
    let scope = scope_hex(0x11);
    let other_scope = scope_hex(0x22);
    let begin = request_for(&hello, JobQuietAction::Begin, op, 4, 3, &scope, 0x11);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(begin.clone())),
    })
    .await;
    let begun = reply(&mut hub, &begin.request_id).await;
    assert_eq!(begun.code, "ok", "{begun:?}");
    assert_eq!(begun.operation_id, op.to_string());
    assert_eq!(begun.round, 4);
    assert_eq!(begun.admission_generation, 3);
    assert_eq!(begun.scope_digest, scope);

    for wrong in [
        request_for(
            &hello,
            JobQuietAction::Status,
            operation(0x11),
            4,
            3,
            &scope,
            0x11,
        ),
        request_for(&hello, JobQuietAction::Status, op, 5, 3, &scope, 0x11),
        request_for(&hello, JobQuietAction::Status, op, 4, 4, &scope, 0x11),
        request_for(&hello, JobQuietAction::Status, op, 4, 3, &other_scope, 0x22),
        request_for(&hello, JobQuietAction::Begin, op, 4, 4, &scope, 0x11),
        request_for(&hello, JobQuietAction::Begin, op, 4, 3, &other_scope, 0x22),
    ] {
        hub.send(ControlDown {
            msg: Some(Down::JobQuietRequest(wrong.clone())),
        })
        .await;
        let refused = reply(&mut hub, &wrong.request_id).await;
        assert_ne!(refused.code, "ok", "{refused:?}");
    }

    let good = request_for(&hello, JobQuietAction::Status, op, 4, 3, &scope, 0x11);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(good.clone())),
    })
    .await;
    let status = reply(&mut hub, &good.request_id).await;
    assert_eq!(status.code, "ok", "{status:?}");
    assert_eq!(status.state, JobQuietFenceState::Closed as i32);
    assert_eq!(status.drain, JobQuietDrainState::Drained as i32);

    // Действительно валидная форма доказательства от другого отпечатка не снимает запрет.
    for wrong_release in [
        request_for(
            &hello,
            JobQuietAction::Release,
            op,
            4,
            3,
            &other_scope,
            0x22,
        ),
        {
            let mut request = request_for(&hello, JobQuietAction::Release, op, 4, 3, &scope, 0x11);
            request.release_proof = release_proof(&[0x22; 32]);
            request
        },
    ] {
        hub.send(ControlDown {
            msg: Some(Down::JobQuietRequest(wrong_release.clone())),
        })
        .await;
        let refused = reply(&mut hub, &wrong_release.request_id).await;
        assert_ne!(refused.code, "ok", "{refused:?}");
    }
    let still = request_for(&hello, JobQuietAction::Status, op, 4, 3, &scope, 0x11);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(still.clone())),
    })
    .await;
    assert_eq!(
        reply(&mut hub, &still.request_id).await.state,
        JobQuietFenceState::Closed as i32
    );

    let release = request_for(&hello, JobQuietAction::Release, op, 4, 3, &scope, 0x11);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(release.clone())),
    })
    .await;
    let released = reply(&mut hub, &release.request_id).await;
    assert_eq!(released.code, "ok", "{released:?}");
    assert_eq!(released.state, JobQuietFenceState::Open as i32);
    assert_eq!(released.scope_digest, scope);

    let repeated = JobQuietRequest {
        request_id: Uuid::now_v7().to_string(),
        challenge: Uuid::now_v7().to_string(),
        ..release.clone()
    };
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(repeated.clone())),
    })
    .await;
    let again = reply(&mut hub, &repeated.request_id).await;
    assert_eq!(again.code, "ok", "{again:?}");
    assert_eq!(again.state, JobQuietFenceState::Open as i32);

    let wrong_after_open = request_for(
        &hello,
        JobQuietAction::Release,
        op,
        4,
        3,
        &other_scope,
        0x22,
    );
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(wrong_after_open.clone())),
    })
    .await;
    let refused = reply(&mut hub, &wrong_after_open.request_id).await;
    assert_ne!(refused.code, "ok", "{refused:?}");
    stop_worker(stop, join).await;
}

#[tokio::test]
async fn quiet_legacy_unbound_and_persisted_restore_mismatch_are_rejected() {
    let (mut hub, hello, stop, _state, join) = quiet_connected().await;
    let installation = Uuid::parse_str(&hello.installation_id).unwrap();
    let machine = Uuid::parse_str(&hello.machine_id).unwrap();
    let op = operation(0x20);
    let legacy = AdmissionFence::managed(&hub.config.data_dir, installation, machine);
    legacy.initialize().unwrap();
    legacy
        .begin(&FenceIdentity::new(installation, machine, op, 7))
        .unwrap();
    let status = request_for(
        &hello,
        JobQuietAction::Status,
        op,
        7,
        3,
        &scope_hex(0x11),
        0x11,
    );
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(status.clone())),
    })
    .await;
    let refused = reply(&mut hub, &status.request_id).await;
    assert_ne!(refused.code, "ok", "{refused:?}");
    stop_worker(stop, join).await;

    let (mut hub, hello, stop, _state, join) = quiet_connected().await;
    let begin = request(&hello, JobQuietAction::Begin, 8);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(begin.clone())),
    })
    .await;
    assert_eq!(reply(&mut hub, &begin.request_id).await.code, "ok");
    let path = hub.config.data_dir.join("admission-fence.json");
    let mut fence: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    fence["binding"]["restore_generation"] = serde_json::Value::String(Uuid::now_v7().to_string());
    std::fs::write(&path, serde_json::to_vec_pretty(&fence).unwrap()).unwrap();
    let status = request(&hello, JobQuietAction::Status, 8);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(status.clone())),
    })
    .await;
    let refused = reply(&mut hub, &status.request_id).await;
    assert_ne!(refused.code, "ok", "{refused:?}");
    stop_worker(stop, join).await;
}

#[tokio::test]
async fn quiet_reconnect_revalidates_durable_binding_and_release() {
    let (mut hub, hello, stop, mut state, join) = quiet_connected().await;
    let begin = request(&hello, JobQuietAction::Begin, 9);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(begin.clone())),
    })
    .await;
    assert_eq!(reply(&mut hub, &begin.request_id).await.code, "ok");

    hub.fail(tonic::Status::unavailable("quiet_reconnect"))
        .await;
    let mut next: Option<Hello> = None;
    timeout(Duration::from_secs(5), async {
        loop {
            match hub.event().await {
                Observed::Hello(candidate, _)
                    if candidate.stream_kind == StreamKind::Control as i32
                        && candidate.connection_id != hello.connection_id =>
                {
                    next = Some(candidate);
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("reconnected control hello");
    let next = next.unwrap();
    let next_connection = next.connection_id.clone();
    timeout(Duration::from_secs(5), async {
        loop {
            if let Observed::Hello(data, _) = hub.event().await
                && data.stream_kind == StreamKind::Data as i32
                && data.connection_id == next_connection
            {
                break;
            }
        }
    })
    .await
    .expect("reconnected data hello");
    wait_state(&mut state, SessionState::Live).await;

    let status = request(&next, JobQuietAction::Status, 9);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(status.clone())),
    })
    .await;
    let status_reply = reply(&mut hub, &status.request_id).await;
    assert_eq!(status_reply.code, "ok", "{status_reply:?}");
    assert_eq!(status_reply.state, JobQuietFenceState::Closed as i32);
    assert_eq!(status_reply.drain, JobQuietDrainState::Drained as i32);

    let release = request(&next, JobQuietAction::Release, 9);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(release.clone())),
    })
    .await;
    let released = reply(&mut hub, &release.request_id).await;
    assert_eq!(released.code, "ok", "{released:?}");
    assert_eq!(released.state, JobQuietFenceState::Open as i32);
    let repeated = JobQuietRequest {
        request_id: Uuid::now_v7().to_string(),
        challenge: Uuid::now_v7().to_string(),
        ..release
    };
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(repeated.clone())),
    })
    .await;
    let again = reply(&mut hub, &repeated.request_id).await;
    assert_eq!(again.code, "ok", "{again:?}");
    assert_eq!(again.state, JobQuietFenceState::Open as i32);
    stop_worker(stop, join).await;
}

#[tokio::test]
async fn quiet_failed_scan_closes_durably_and_retries_after_cleanup() {
    let (mut hub, hello, stop, _state, join) = quiet_connected().await;
    let jobs_root = hub.config.data_dir.join("jobs");
    let malformed = jobs_root.join("not-a-uuid");
    std::fs::create_dir_all(&malformed).unwrap();
    let begin = request(&hello, JobQuietAction::Begin, 10);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(begin.clone())),
    })
    .await;
    let failed = reply(&mut hub, &begin.request_id).await;
    assert_eq!(failed.code, "io", "{failed:?}");
    assert_eq!(failed.state, JobQuietFenceState::Closed as i32);
    let installation = Uuid::parse_str(&hello.installation_id).unwrap();
    let machine = Uuid::parse_str(&hello.machine_id).unwrap();
    let fence = AdmissionFence::managed(&hub.config.data_dir, installation, machine);
    assert_eq!(fence.status().state, FenceState::Closed);

    std::fs::remove_dir(&malformed).unwrap();
    let status = request(&hello, JobQuietAction::Status, 10);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(status.clone())),
    })
    .await;
    let clean = reply(&mut hub, &status.request_id).await;
    assert_eq!(clean.code, "ok", "{clean:?}");
    assert_eq!(clean.state, JobQuietFenceState::Closed as i32);
    assert_eq!(clean.drain, JobQuietDrainState::Drained as i32);
    stop_worker(stop, join).await;
}

fn completed_fixture(
    data_dir: &Path,
    dir_job: Uuid,
    dir_attempt: u32,
    spec_job: Uuid,
    spec_attempt: u32,
    command_id: Uuid,
    dispatch_attempt: u32,
) -> std::path::PathBuf {
    let dir = state::attempt_dir(data_dir, &dir_job.to_string(), dir_attempt);
    std::fs::create_dir_all(&dir).unwrap();
    let spec = Spec {
        job_id: spec_job.to_string(),
        attempt: spec_attempt,
        command_id: command_id.to_string(),
        dispatch_attempt,
        workdir: data_dir.display().to_string(),
        allowed_roots: vec![data_dir.to_path_buf()],
        shell: "true".into(),
        env: vec![],
        timeout_seconds: 60,
        lease: "build".into(),
        lease_socket: None,
        log_max_bytes: 1024,
        label: "quiet".into(),
    };
    state::write_json(&dir.join(state::SPEC), &spec).unwrap();
    state::write_json(
        &dir.join(state::RESULT),
        &Finished {
            outcome: "succeeded".into(),
            exit_code: Some(0),
            duration_ms: 1,
            log_bytes: 0,
            truncated: false,
            finished_at_ms: 2,
        },
    )
    .unwrap();
    state::write_json(
        &dir.join(state::EMITTED),
        &Emitted {
            dispatched: true,
            waiting_lease: false,
            started: true,
            finished: true,
        },
    )
    .unwrap();
    state::touch(&dir.join(state::UPLOADED)).unwrap();
    dir
}

fn quiet_fence_is_closed(data_dir: &Path, hello: &Hello) -> bool {
    let installation = Uuid::parse_str(&hello.installation_id).unwrap();
    let machine = Uuid::parse_str(&hello.machine_id).unwrap();
    AdmissionFence::managed(data_dir, installation, machine)
        .status()
        .state
        == FenceState::Closed
}

#[tokio::test]
async fn quiet_rejects_wrong_spec_job_and_attempt_and_recovers() {
    for (round, wrong_job) in [(21u64, true), (22, false)] {
        let (mut hub, hello, stop, _state, join) = quiet_connected().await;
        let dir_job = Uuid::now_v7();
        let spec_job = if wrong_job { Uuid::now_v7() } else { dir_job };
        let dir_attempt = 2;
        let spec_attempt = if wrong_job {
            dir_attempt
        } else {
            dir_attempt + 1
        };
        let command_id = Uuid::now_v7();
        let dir = completed_fixture(
            &hub.config.data_dir,
            dir_job,
            dir_attempt,
            spec_job,
            spec_attempt,
            command_id,
            1,
        );
        let begin = request(&hello, JobQuietAction::Begin, round);
        hub.send(ControlDown {
            msg: Some(Down::JobQuietRequest(begin.clone())),
        })
        .await;
        let bad = reply(&mut hub, &begin.request_id).await;
        assert_ne!(bad.code, "ok", "wrong fixture identity must not drain");
        assert!(
            !(bad.drain == JobQuietDrainState::Drained as i32
                && bad.pending_jobs == 0
                && bad.unknown_jobs == 0
                && bad.pending_results == 0)
        );
        assert!(quiet_fence_is_closed(&hub.config.data_dir, &hello));

        let spec = Spec {
            job_id: dir_job.to_string(),
            attempt: dir_attempt,
            command_id: command_id.to_string(),
            dispatch_attempt: 1,
            workdir: hub.config.data_dir.display().to_string(),
            allowed_roots: vec![hub.config.data_dir.clone()],
            shell: "true".into(),
            env: vec![],
            timeout_seconds: 60,
            lease: "build".into(),
            lease_socket: None,
            log_max_bytes: 1024,
            label: "quiet".into(),
        };
        state::write_json(&dir.join(state::SPEC), &spec).unwrap();
        let status = request(&hello, JobQuietAction::Status, round);
        hub.send(ControlDown {
            msg: Some(Down::JobQuietRequest(status.clone())),
        })
        .await;
        let recovered = reply(&mut hub, &status.request_id).await;
        assert_eq!(recovered.code, "ok", "{recovered:?}");
        assert_eq!(recovered.state, JobQuietFenceState::Closed as i32);
        assert_eq!(recovered.drain, JobQuietDrainState::Drained as i32);
        assert_eq!(recovered.pending_jobs, 0);
        stop_worker(stop, join).await;
    }
}

#[tokio::test]
async fn quiet_rejects_captured_attempt_mismatch_after_begin() {
    let (mut hub, hello, stop, _state, join) = quiet_connected().await;
    let job_id = Uuid::now_v7();
    let command_id = Uuid::now_v7();
    let dir = state::attempt_dir(&hub.config.data_dir, &job_id.to_string(), 1);
    std::fs::create_dir_all(&dir).unwrap();
    let spec = Spec {
        job_id: job_id.to_string(),
        attempt: 1,
        command_id: command_id.to_string(),
        dispatch_attempt: 4,
        workdir: hub.config.data_dir.display().to_string(),
        allowed_roots: vec![hub.config.data_dir.clone()],
        shell: "true".into(),
        env: vec![],
        timeout_seconds: 60,
        lease: "build".into(),
        lease_socket: None,
        log_max_bytes: 1024,
        label: "quiet".into(),
    };
    state::write_json(&dir.join(state::SPEC), &spec).unwrap();
    let begin = request(&hello, JobQuietAction::Begin, 23);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(begin.clone())),
    })
    .await;
    let begun = reply(&mut hub, &begin.request_id).await;
    assert_eq!(begun.code, "ok", "{begun:?}");
    assert_eq!(begun.pending_jobs, 1);

    state::write_json(
        &dir.join(state::RESULT),
        &Finished {
            outcome: "succeeded".into(),
            exit_code: Some(0),
            duration_ms: 1,
            log_bytes: 0,
            truncated: false,
            finished_at_ms: 2,
        },
    )
    .unwrap();
    state::write_json(
        &dir.join(state::EMITTED),
        &Emitted {
            dispatched: true,
            waiting_lease: false,
            started: true,
            finished: true,
        },
    )
    .unwrap();
    state::touch(&dir.join(state::UPLOADED)).unwrap();
    let mut mismatched = spec.clone();
    mismatched.command_id = Uuid::now_v7().to_string();
    mismatched.dispatch_attempt = 5;
    state::write_json(&dir.join(state::SPEC), &mismatched).unwrap();
    let status = request(&hello, JobQuietAction::Status, 23);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(status.clone())),
    })
    .await;
    let held = reply(&mut hub, &status.request_id).await;
    assert_eq!(held.code, "ok", "{held:?}");
    assert_ne!(
        held.drain,
        JobQuietDrainState::Drained as i32,
        "mismatched captured attempt must not drain"
    );
    assert!(held.pending_jobs + held.unknown_jobs > 0);

    state::write_json(&dir.join(state::SPEC), &spec).unwrap();
    let status = request(&hello, JobQuietAction::Status, 23);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(status.clone())),
    })
    .await;
    let recovered = reply(&mut hub, &status.request_id).await;
    assert_eq!(recovered.code, "ok", "{recovered:?}");
    assert_eq!(recovered.drain, JobQuietDrainState::Drained as i32);
    assert_eq!(recovered.pending_jobs, 0);
    stop_worker(stop, join).await;
}

#[tokio::test]
async fn quiet_rejects_oversized_result_and_emitted_trailing_whitespace_and_recovers() {
    for (round, overlay_result) in [(24u64, true), (25, false)] {
        let (mut hub, hello, stop, _state, join) = quiet_connected().await;
        let job_id = Uuid::now_v7();
        let command_id = Uuid::now_v7();
        let dir = completed_fixture(&hub.config.data_dir, job_id, 1, job_id, 1, command_id, 1);
        let path = if overlay_result {
            dir.join(state::RESULT)
        } else {
            dir.join(state::EMITTED)
        };
        let base = if overlay_result {
            serde_json::to_vec(&Finished {
                outcome: "succeeded".into(),
                exit_code: Some(0),
                duration_ms: 1,
                log_bytes: 0,
                truncated: false,
                finished_at_ms: 2,
            })
            .unwrap()
        } else {
            serde_json::to_vec(&Emitted {
                dispatched: true,
                waiting_lease: false,
                started: true,
                finished: true,
            })
            .unwrap()
        };
        let mut oversized = base.clone();
        oversized.extend(std::iter::repeat_n(
            b' ',
            if overlay_result { 96 * 1024 } else { 8 * 1024 },
        ));
        std::fs::write(&path, &oversized).unwrap();
        let begin = request(&hello, JobQuietAction::Begin, round);
        hub.send(ControlDown {
            msg: Some(Down::JobQuietRequest(begin.clone())),
        })
        .await;
        let failed = reply(&mut hub, &begin.request_id).await;
        assert_ne!(failed.code, "ok", "oversized valid JSON must fail closed");
        assert!(quiet_fence_is_closed(&hub.config.data_dir, &hello));

        state::write_atomic(&path, &base).unwrap();
        let status = request(&hello, JobQuietAction::Status, round);
        hub.send(ControlDown {
            msg: Some(Down::JobQuietRequest(status.clone())),
        })
        .await;
        let recovered = reply(&mut hub, &status.request_id).await;
        assert_eq!(recovered.code, "ok", "{recovered:?}");
        assert_eq!(recovered.drain, JobQuietDrainState::Drained as i32);
        stop_worker(stop, join).await;
    }
}

#[tokio::test]
async fn quiet_reconcile_status_and_post_handoff_release_proof_work_after_binding() {
    let (mut hub, hello, stop, _state, join) = quiet_connected().await;
    let begin = request(&hello, JobQuietAction::Begin, 1);
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(begin.clone())),
    })
    .await;
    let begun = reply(&mut hub, &begin.request_id).await;
    assert_eq!(begun.code, "ok", "{begun:?}");
    assert_eq!(begun.state, JobQuietFenceState::Closed as i32);

    let mut reconcile = request(&hello, JobQuietAction::Begin, 1);
    reconcile.request_id = Uuid::now_v7().to_string();
    reconcile.challenge = Uuid::now_v7().to_string();
    reconcile.action = 4;
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(reconcile.clone())),
    })
    .await;
    let checked = reply(&mut hub, &reconcile.request_id).await;
    assert_eq!(checked.code, "ok", "{checked:?}");
    assert_eq!(checked.state, JobQuietFenceState::Closed as i32);
    assert_eq!(checked.drain, JobQuietDrainState::Drained as i32);
    assert_eq!(checked.worker_version, env!("CARGO_PKG_VERSION"));

    let mut release = request(&hello, JobQuietAction::Release, 1);
    release.release_proof = format!("post_handoff_reconcile:{}", scope_hex(0x11));
    hub.send(ControlDown {
        msg: Some(Down::JobQuietRequest(release.clone())),
    })
    .await;
    let released = reply(&mut hub, &release.request_id).await;
    assert_eq!(released.code, "ok", "{released:?}");
    assert_eq!(released.state, JobQuietFenceState::Open as i32);
    stop_worker(stop, join).await;
}
