mod partial_write;
#[cfg(feature = "test-seams")]
mod reconciliation;

use super::*;
use crate::{
    attachments::{AttachmentSource, ChunkStream},
    exec::NativeHubLink,
};
use canterlot_proto::{
    go_native_input_readiness::{CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_ipc_delivery},
    worker::{
        ipc::Attached,
        v1::{
            AttachmentChunk, ControlUp, GoNativeInput, GoNativeInputDelivery, GoNativeInputProbe,
            GoNativeInputReadinessReply, GoNativeInputReadinessStatus, control_up,
        },
    },
};
use tokio::{net::UnixStream, sync::oneshot, time::timeout};

const CONTENT: &[u8] = b"Synthetic attachment";
const BOUND: Duration = Duration::from_secs(5);

struct PausedAttachment {
    id: Uuid,
    gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

#[async_trait::async_trait]
impl AttachmentSource for PausedAttachment {
    async fn open(&self, id: Uuid, offset: u64) -> Result<ChunkStream, FetchError> {
        assert_eq!(id, self.id);
        assert_eq!(offset, 0);
        let (entered, permit) = self.gate.lock().unwrap().take().expect("one fetch");
        assert!(entered.send(()).is_ok());
        permit.await.map_err(|_| FetchError::Transport)?;
        Ok(Box::pin(tokio_stream::iter([Ok(AttachmentChunk {
            offset,
            data: CONTENT.to_vec(),
            last: true,
        })])))
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    store: StoreThread,
    manager: ExecutionManager,
    relay: mpsc::Receiver<SjRelay>,
    actor: Actor,
    peer: UnixStream,
    control: NativeHubLink,
    journal: Uuid,
    input: Command,
    reference: AttachmentRef,
}

impl Fixture {
    async fn start() -> Self {
        let (root, store, manager, relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let mut start = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        configure_watch_native_start(root.path(), &manager, &mut start);
        let journal = Uuid::now_v7();
        let (admission, owner) = g2_352_attached_start(&store, &start, journal, true).await;
        let control = manager.native_hub_link(Uuid::now_v7(), Some(admission));
        catalog_execution(
            &manager.shared,
            execution,
            owner.conversation_id.parse().unwrap(),
            1,
        );
        let reference = AttachmentRef {
            attachment_id: Uuid::now_v7().to_string(),
            name: "fixture.txt".into(),
            mime: "text/plain".into(),
            size: CONTENT.len() as u64,
            sha256: canterlot_hub::attachments::blobstore::hex(&Sha256::digest(CONTENT)),
            image: false,
        };
        let input = Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(Kind::GoNativeInput(GoNativeInput {
                binding: owner.go_native_binding.clone(),
                input: Some(DeliverInput {
                    conversation_id: owner.conversation_id,
                    input_id: Uuid::now_v7().to_string(),
                    content: vec![ContentBlock {
                        block: Some(content_block::Block::Attachment(reference.clone())),
                    }],
                    ..Default::default()
                }),
            })),
            ..start
        };
        let mut actor = Self::registered_actor(root.path(), &manager, &input);
        fs::create_dir(actor.exec_dir.as_ref().unwrap()).unwrap();
        let peer = relink(&mut actor, journal).await;
        Self {
            _root: root,
            store,
            manager,
            relay,
            actor,
            peer,
            control,
            journal,
            input,
            reference,
        }
    }

    fn registered_actor(root: &Path, manager: &ExecutionManager, input: &Command) -> Actor {
        let execution = input.execution_id.parse().unwrap();
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut actor = Actor::new(
            manager.shared.clone(),
            execution,
            input.execution_generation,
            receiver,
        );
        actor.native_binding = crate::go_execution::native_command_binding(input).cloned();
        actor.cli_started = true;
        actor.exec_dir = Some(root.join("execution"));
        actor.registration = Some(sender.downgrade());
        manager
            .shared
            .actors
            .lock()
            .unwrap()
            .insert(execution, sender);
        actor
    }

    fn pause_fetch(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, wait) = oneshot::channel();
        let (resume, permit) = oneshot::channel();
        self.manager
            .set_attachment_source(Some(Arc::new(PausedAttachment {
                id: self.reference.attachment_id.parse().unwrap(),
                gate: Mutex::new(Some((entered, permit))),
            })));
        (wait, resume)
    }

    fn correlation(&self) -> GoNativeInputProbe {
        GoNativeInputProbe {
            request_id: Uuid::now_v7().to_string(),
            command_id: self.input.command_id.clone(),
            dispatch_attempt: self.input.dispatch_attempt,
            execution_id: self.input.execution_id.clone(),
            execution_generation: self.input.execution_generation,
        }
    }

    async fn ingress(&mut self) -> native_probe::Ingress {
        timeout(
            BOUND,
            native_probe::next_ingress(&mut self.actor.native_probe),
        )
        .await
        .expect("IPC readiness ingress")
    }

    async fn ready(&mut self) -> GoNativeInputDelivery {
        let (tx, mut rx) = mpsc::channel::<ControlUp>(1);
        let correlation = self.correlation();
        self.control.try_probe(correlation.clone(), &tx);
        let native_probe::Ingress::Probe(probe) = self.ingress().await else {
            panic!("expected probe ingress");
        };
        self.actor.on_native_probe(probe);
        assert_eq!(
            read_catalog_down(&mut self.peer).await,
            down::Msg::GoNativeInputProbe(correlation.clone())
        );
        let reply = GoNativeInputReadinessReply {
            go_native_input_reconcile_v1: None,
            correlation: Some(correlation.clone()),
            status: GoNativeInputReadinessStatus::ProbeReady as i32,
            offer_id: Uuid::now_v7().to_string(),
        };
        write_catalog_up(
            &mut self.peer,
            up::Msg::GoNativeInputReadinessReply(reply.clone()),
        )
        .await;
        let Some(Up::ProbeReply(original, observed, _permit)) =
            timeout(BOUND, recv_up(&mut self.actor.link)).await.unwrap()
        else {
            panic!("expected Ready on current IPC attachment");
        };
        self.actor.on_native_probe_reply(original, observed);
        assert_eq!(
            rx.try_recv().unwrap().msg,
            Some(control_up::Msg::GoNativeInputReadinessReply(reply.clone()))
        );
        GoNativeInputDelivery {
            correlation: Some(correlation),
            offer_id: reply.offer_id,
            command: Some(self.input.clone()),
        }
    }

    async fn deliver(&mut self, wrapper: GoNativeInputDelivery) {
        self.control.try_input_delivery(wrapper, true);
        let native_probe::Ingress::Delivery(delivery) = self.ingress().await else {
            panic!("expected delivery ingress");
        };
        self.actor.on_offered_input(*delivery).await.unwrap();
    }

    async fn replacement(&mut self, replace_control_and_ipc: bool) {
        if replace_control_and_ipc {
            let prior = self.control.dispatch.as_ref().unwrap();
            self.control = self
                .manager
                .native_hub_link(prior.connection_id, Some(prior.admission));
            self.peer = relink(&mut self.actor, self.journal).await;
        }
    }

    async fn completion(&mut self) -> Msg {
        timeout(BOUND, async {
            loop {
                let message = self.actor.rx.recv().await.unwrap();
                if matches!(message, Msg::FetchFinished { files: Ok(_), .. }) {
                    return message;
                }
                assert!(matches!(
                    message,
                    Msg::AttachmentProgress { result: Ok(()), .. }
                ));
            }
        })
        .await
        .expect("successful fetch completion")
    }

    async fn receipt(&self) -> (Option<u64>, bool) {
        let input = self.input.clone();
        self.store
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                Ok((
                    store.native_pending_inbox_seq(&input.command_id, input.dispatch_attempt),
                    store.native_handoff_reserved(&input.command_id, input.dispatch_attempt),
                ))
            })
            .await
            .unwrap()
    }

    async fn shutdown_stop(&mut self) {
        let execution = self.actor.id;
        let (stopping, ()) = tokio::join!(
            self.manager.machine_shutdown(Duration::from_secs(2)),
            async {
                let message = timeout(BOUND, self.actor.rx.recv()).await.unwrap().unwrap();
                assert!(matches!(message, Msg::MachineShutdown { .. }));
                self.actor.on_msg(message).await.unwrap();
                assert!(matches!(
                    read_catalog_down(&mut self.peer).await,
                    down::Msg::Stop(request) if request.machine_shutdown
                ));
            },
        );
        assert_eq!(stopping, [execution]);
    }

    fn no_frame(&self) -> bool {
        matches!(self.peer.try_read(&mut [0]), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    }

    async fn close(self) {
        drop(self.actor);
        drop(self.control);
        self.manager.shutdown().await;
        self.store.close().await.unwrap();
    }
}

async fn relink(actor: &mut Actor, journal: Uuid) -> UnixStream {
    let (worker, peer) = UnixStream::pair().unwrap();
    attach_pair(actor, journal, worker, peer).await
}

async fn attach_pair(
    actor: &mut Actor,
    journal: Uuid,
    worker: UnixStream,
    peer: UnixStream,
) -> UnixStream {
    worker.writable().await.unwrap();
    let (read, write) = worker.into_split();
    actor.relink(spawn::Linked {
        read,
        write,
        attached: Attached {
            sj_journal_id: journal.to_string(),
            ipc_capabilities: vec![
                IPC_CAP_GO_NATIVE_EXECUTION_V1.into(),
                CAPABILITY_GO_NATIVE_INPUT_READY_V1.into(),
                IPC_CAP_SHUTDOWN_STOP.into(),
            ],
            ..Default::default()
        },
    });
    peer
}

#[tokio::test]
async fn g2_498_completed_attachment_requires_the_current_ready_offer() {
    for replace in [false, true] {
        let mut fixture = Fixture::start().await;
        let (paused, resume) = fixture.pause_fetch();
        let old = fixture.ready().await;
        fixture.deliver(old.clone()).await;
        timeout(BOUND, paused).await.unwrap().unwrap();
        resume.send(()).unwrap();
        // Реальная загрузка завершилась, но её сообщение ещё не обработано актором.
        let old_completion = fixture.completion().await;
        let first = fixture.receipt().await;
        assert!(first.0.is_some() && !first.1);
        fixture.replacement(replace).await;
        let fresh = fixture.ready().await;

        fixture.actor.on_msg(old_completion).await.unwrap();
        assert_eq!(
            fixture.receipt().await,
            first,
            "obsolete completion changed the receipt"
        );
        assert!(fixture.no_frame(), "obsolete completion wrote IPC");
        fixture.control.try_input_delivery(old, true);
        fixture.deliver(fresh.clone()).await;
        let current = fixture.completion().await;
        fixture.actor.on_msg(current).await.unwrap();
        let down::Msg::GoNativeInputDelivery(frame) = read_catalog_down(&mut fixture.peer).await
        else {
            panic!("current offer must send the wrapped attachment");
        };
        assert!(valid_ipc_delivery(&frame));
        assert_eq!(frame.correlation, fresh.correlation);
        assert_eq!(frame.offer_id, fresh.offer_id);
        let deliver = frame.delivery.unwrap().deliver.unwrap();
        assert_eq!(deliver.command.as_ref(), Some(&fixture.input));
        let [file] = deliver.files.as_slice() else {
            panic!("one checked attachment required");
        };
        assert_eq!(file.size, CONTENT.len() as u64);
        assert_eq!(fs::read(&file.path).unwrap(), CONTENT);
        assert_eq!(fixture.receipt().await, (first.0, true));
        assert!(fixture.no_frame());
        fixture.close().await;
    }
}

#[tokio::test]
async fn g2_519_machine_shutdown_fences_a_successful_attachment_completion() {
    let mut fixture = Fixture::start().await;
    let (paused, resume) = fixture.pause_fetch();
    let offer = fixture.ready().await;
    fixture.deliver(offer).await;
    timeout(BOUND, paused).await.unwrap().unwrap();
    resume.send(()).unwrap();
    let completion = fixture.completion().await;
    let before = fixture.receipt().await;
    assert!(before.0.is_some() && !before.1);

    fixture.shutdown_stop().await;
    fixture.actor.on_msg(completion).await.unwrap();
    let after = fixture.receipt().await;
    let no_frame = fixture.no_frame();
    fixture.close().await;

    assert_eq!(
        (after, no_frame),
        (before, true),
        "machine Stop reply must fence the queued successful attachment completion"
    );
}

#[tokio::test]
async fn g2_519_machine_shutdown_fences_ready_and_new_probes() {
    let mut fixture = Fixture::start().await;
    let offer = fixture.ready().await;
    fixture.shutdown_stop().await;
    fixture.control.try_input_delivery(offer, true);
    let (tx, _rx) = mpsc::channel(1);
    fixture.control.try_probe(fixture.correlation(), &tx);
    let mut queued_delivery = false;
    loop {
        match fixture.ingress().await {
            #[cfg(feature = "test-seams")]
            native_probe::Ingress::Observe(_) => panic!("unexpected observation"),
            native_probe::Ingress::Delivery(delivery) => {
                queued_delivery = true;
                fixture.actor.on_offered_input(*delivery).await.unwrap();
            }
            native_probe::Ingress::Probe(probe) => {
                fixture.actor.on_native_probe(probe);
                break;
            }
        }
    }
    let effects = (queued_delivery, fixture.receipt().await, fixture.no_frame());
    fixture.close().await;
    assert_eq!(
        effects,
        (false, (None, false), true),
        "machine shutdown must fence Ready delivery and later probes"
    );
}

#[tokio::test]
async fn g2_519_machine_shutdown_replies_while_fetch_is_paused() {
    let mut fixture = Fixture::start().await;
    let (paused, resume) = fixture.pause_fetch();
    let offer = fixture.ready().await;
    fixture.deliver(offer).await;
    timeout(BOUND, paused).await.unwrap().unwrap();
    let before = fixture.receipt().await;
    assert!(before.0.is_some() && !before.1);

    fixture.shutdown_stop().await;
    let _ = resume.send(());
    let key = native_key(&fixture.input).unwrap();
    if let Some(fetch) = fixture.actor.fetching.get_mut(&key) {
        timeout(BOUND, &mut fetch.task).await.unwrap().unwrap();
    }
    while let Ok(message) = fixture.actor.rx.try_recv() {
        fixture.actor.on_msg(message).await.unwrap();
    }
    let effects = (fixture.receipt().await, fixture.no_frame());
    fixture.close().await;

    assert_eq!(
        effects,
        (before, true),
        "machine Stop reply must fence the fetch held across shutdown"
    );
}
