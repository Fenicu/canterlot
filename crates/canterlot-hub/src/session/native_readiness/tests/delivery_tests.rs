use super::*;
use canterlot_proto::worker::v1::{
    ContentBlock, DeliverInput, GoNativeExecutionBinding, GoNativeInput, GoPricing, TextBlock,
    content_block,
};
fn readiness_input(
    probe: &GoNativeInputProbe,
    machine: Uuid,
    restore: Uuid,
    conversation: Uuid,
) -> Command {
    let id = || Uuid::now_v7().to_string();
    Command {
        command_id: probe.command_id.clone(),
        execution_id: probe.execution_id.clone(),
        execution_generation: probe.execution_generation,
        dispatch_attempt: probe.dispatch_attempt,
        kind: Some(command::Kind::GoNativeInput(GoNativeInput {
            binding: Some(GoNativeExecutionBinding {
                profile_name: "open-launch".into(),
                harness: "opencode".into(),
                native_profile_id: id(),
                native_revision: id(),
                usage_source: "reader-open".into(),
                source_profile_id: id(),
                source_binding_revision: id(),
                account_revision: 1,
                pair_generation: 1,
                approval_request_id: id(),
                restore_generation: restore.to_string(),
                target_machine_id: machine.to_string(),
                model: "opencode-go/mock-paid".into(),
                pricing: GoPricing::Paid as i32,
            }),
            input: Some(DeliverInput {
                input_id: id(),
                conversation_id: conversation.to_string(),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock {
                        text: "Synthetic input".into(),
                    })),
                }],
                ..Default::default()
            }),
        })),
    }
}

impl Fixture {
    async fn ready_input(&mut self) -> (ReadyReadinessTicket, GoNativeInputDelivery) {
        let t = self.target;
        let command = readiness_input(
            &GoNativeInputProbe {
                command_id: t.command.to_string(),
                execution_id: t.execution.to_string(),
                execution_generation: t.generation,
                dispatch_attempt: t.attempt,
                ..Default::default()
            },
            t.scope.machine,
            t.scope.restore,
            t.conversation,
        );
        let pending = self
            .registry
            .start_test_input_probe(
                ReleaseGates::tests_with_go_native_execution(),
                t,
                CREDENTIAL,
                &command,
            )
            .unwrap();
        let wire = self.take_wire();
        assert!(self.mark_sent(&wire));
        let reply = result(&wire, Status::ProbeReady);
        let delivery = GoNativeInputDelivery {
            correlation: Some(wire),
            offer_id: reply.offer_id.clone(),
            command: Some(command),
        };
        self.reply(reply);
        (pending.wait().await.unwrap(), delivery)
    }

    fn queue(&mut self) -> native_queue::CommandQueue {
        let rx = std::mem::replace(&mut self.commands, mpsc::channel(1).1);
        self.registry.control_queue(&self.lease, rx)
    }
}

#[tokio::test]
async fn readiness_full_retry_single_consumer_and_closed() {
    use NativeCommandEnqueueError::{Closed, Full, StaleScope};
    let mut f = Fixture::new().await;
    let (ticket, delivery) = f.ready_input().await;
    let mut queue = f.queue();
    let capacity = f.with_entry(|entry| entry.commands.max_capacity());
    let filler = ReadinessTarget {
        execution: Uuid::now_v7(),
        ..f.target
    };
    for _ in 0..capacity {
        drop(f.start(filler).unwrap());
    }
    let enqueue = || ticket.enqueue(f.target.operation, CREDENTIAL, delivery.clone());
    assert_eq!(enqueue(), Err(Full));
    assert!(ticket.is_current());
    assert_eq!(queue.recv().await.unwrap().1, CommandFrameKind::Ordinary);
    std::thread::scope(|scope| {
        let a = scope.spawn(enqueue);
        let b = enqueue();
        assert!(matches!(
            (a.join().unwrap(), b),
            (Ok(()), Err(StaleScope)) | (Err(StaleScope), Ok(()))
        ));
    });
    drop(ticket);
    assert!(matches!(f.start(filler), Err(Full)));
    for _ in 1..capacity {
        assert_eq!(queue.recv().await.unwrap().1, CommandFrameKind::Ordinary);
    }
    assert_eq!(
        queue.recv().await.unwrap().1,
        CommandFrameKind::TestTransport
    );
    assert!(f.registry.attempt_delivery(&f.lease, CREDENTIAL, &delivery));
    assert!(!f.registry.attempt_delivery(&f.lease, CREDENTIAL, &delivery));
    assert_eq!(f.with_entry(|e| e.commands.capacity()), capacity);

    let mut f = Fixture::new().await;
    let (ticket, delivery) = f.ready_input().await;
    drop(f.queue());
    assert_eq!(
        ticket.enqueue(f.target.operation, CREDENTIAL, delivery),
        Err(Closed)
    );
    assert!(!ticket.is_current());
}

#[tokio::test(start_paused = true)]
async fn readiness_dequeued_input_revoked_before_attempt() {
    enum Change {
        Cancel,
        Expiry,
        Report,
        Detach,
        Replace,
        Heartbeat,
        Control,
        Supersede,
    }
    use Change::*;
    for change in [
        Cancel, Expiry, Report, Detach, Replace, Heartbeat, Control, Supersede,
    ] {
        let mut f = Fixture::new().await;
        let (ticket, delivery) = f.ready_input().await;
        let mut queue = f.queue();
        let t = f.target;
        let s = t.scope;
        ticket
            .enqueue(t.operation, CREDENTIAL, delivery.clone())
            .unwrap();
        assert_eq!(
            queue.recv().await.unwrap().1,
            CommandFrameKind::TestTransport
        );
        let _replacement;
        let successor;
        let control;
        match change {
            Cancel => ticket.cancel(),
            Expiry => tokio::time::advance(PROBE_TIMEOUT).await,
            Report => {
                let link = f.lease.report_link();
                let token = f.registry.begin_report_apply(s.machine, link).unwrap();
                f.registry.finish_report_apply(s.machine, link, token);
            }
            Detach => drop(f._data),
            Replace => {
                _replacement = f
                    .registry
                    .attach_data(s.machine, s.connection, CREDENTIAL)
                    .unwrap();
            }
            Heartbeat => f.with_entry(|e| e.info.last_heartbeat -= PROBE_TIMEOUT * 5),
            Control => {
                f.registry.revoke(s.machine, s.connection);
                control = f
                    .registry
                    .register(s.machine, s.connection, CREDENTIAL.to_vec())
                    .unwrap();
                assert_ne!(control.0.key, f.lease.key);
            }
            Supersede => {
                successor = f.start(t).unwrap();
                assert_ne!(
                    successor.request_id(),
                    delivery.correlation.as_ref().unwrap().request_id
                );
            }
        }
        assert!(!f.registry.attempt_delivery(&f.lease, CREDENTIAL, &delivery));
    }
}

#[tokio::test]
async fn readiness_only_attempted_offer_accepts_feedback() {
    for status in [Status::DeliveryBusy, Status::DeliveryStale] {
        let mut f = Fixture::new().await;
        let (ticket, delivery) = f.ready_input().await;
        let mut queue = f.queue();
        let mut feedback = result(delivery.correlation.as_ref().unwrap(), status);
        feedback.offer_id.clone_from(&delivery.offer_id);
        f.reply(feedback.clone());
        ticket
            .enqueue(f.target.operation, CREDENTIAL, delivery.clone())
            .unwrap();
        f.reply(feedback.clone());
        assert_eq!(
            queue.recv().await.unwrap().1,
            CommandFrameKind::TestTransport
        );
        assert!(f.registry.attempt_delivery(&f.lease, CREDENTIAL, &delivery));
        f.reply(result(delivery.correlation.as_ref().unwrap(), status));
        f.with_entry(|e| {
            assert!(matches!(
                e.readiness[&f.target.execution].phase,
                Phase::Attempted(_)
            ))
        });
        f.reply(feedback.clone());
        f.reply(feedback);
        f.with_entry(|e| assert!(e.readiness.is_empty()));
    }
}
