//! Реальный путь Control через цикл сеанса воркера: `job_quiet_v1` согласуется
//! предложением и принятием, закрытие допуска пишется на диск до ответа, а снимок
//! показывает незавершённые записи фактов до их устойчивого применения.

use super::*;
use crate::support::{Behavior, Observed, ProtocolHub};
use canterlot_proto::{
    job_quiet::{CAPABILITY_JOB_QUIET_V1, release_proof},
    worker::v1::{
        ControlDown, Hello, JobQuietAction, JobQuietDrainState, JobQuietFenceState, JobQuietReply,
        JobQuietRequest, control_down::Msg as Down, control_up::Msg as Up,
    },
};
use canterlot_worker::jobs::state::{self, Emitted, Finished, Spec};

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

fn request(hello: &Hello, action: JobQuietAction, round: u64) -> JobQuietRequest {
    let announce = hello.job_quiet.as_ref().expect("quiet announcement");
    JobQuietRequest {
        request_id: Uuid::now_v7().to_string(),
        challenge: Uuid::now_v7().to_string(),
        action: action as i32,
        installation_id: hello.installation_id.clone(),
        machine_id: hello.machine_id.clone(),
        restore_generation: hello.restore_generation.clone(),
        operation_id: Uuid::from_u128(0x7000).to_string(),
        round,
        admission_generation: 0,
        connection_id: hello.connection_id.clone(),
        process_generation: announce.process_generation.clone(),
        lease_generation: announce.lease_generation.clone(),
        release_proof: String::new(),
    }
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
    release.release_proof = release_proof(&[0x55; 32]);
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
    hub.send(ControlDown {
        msg: Some(Down::Heartbeat(Heartbeat {
            seq: 99,
            machine_time_ms: 0,
        })),
    })
    .await;
    let replies = timeout(Duration::from_secs(5), async {
        let mut replies = 0;
        loop {
            match hub.event().await {
                Observed::Control(message) => match message.msg {
                    Some(Up::HeartbeatAck(ack)) if ack.seq == 99 => return replies,
                    Some(Up::JobQuietReply(reply)) => {
                        assert!(ids.contains(&reply.request_id));
                        replies += 1;
                        assert!(replies <= 8);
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
    .expect("heartbeat ack under quiet requests");
    assert!(replies <= 8);
    stop_worker(stop, join).await;
}
