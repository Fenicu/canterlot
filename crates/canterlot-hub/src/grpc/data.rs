use canterlot_proto::worker::v1::{worker_data_server::WorkerData, *};
use tonic::{Request, Response, Status, Streaming};

use super::{
    HubGrpc, IngestLane, LaneKind, ReplyStream,
    auth::{self, AuthenticatedMachine},
    rejection,
};

#[tonic::async_trait]
impl WorkerData for HubGrpc {
    type FetchAttachmentStream = ReplyStream<canterlot_proto::worker::v1::AttachmentChunk>;

    async fn fetch_attachment(
        &self,
        request: Request<canterlot_proto::worker::v1::FetchAttachmentRequest>,
    ) -> Result<Response<Self::FetchAttachmentStream>, Status> {
        super::attachments::fetch(self, request).await
    }

    async fn put_media(
        &self,
        request: Request<Streaming<MediaChunk>>,
    ) -> Result<Response<MediaStored>, Status> {
        super::media::put(self, request).await
    }

    type DataStream = ReplyStream<DataDown>;

    async fn agent_call(
        &self,
        request: Request<canterlot_proto::worker::v1::AgentCallRequest>,
    ) -> Result<Response<canterlot_proto::worker::v1::AgentCallResponse>, Status> {
        // Вызовы инструментов агента: разговор и владелец — из живого исполнения.
        super::agent::agent_call(self, request).await
    }

    async fn data(
        &self,
        mut request: Request<Streaming<DataUp>>,
    ) -> Result<Response<Self::DataStream>, Status> {
        if let Err(mut error) = auth::intercept(&self.pool, &mut request).await {
            let correlation_id = super::diagnostics::correlate(&mut error);
            tracing::warn!(kind = "session_rejected", %correlation_id, site = "data_auth", reason = ?error.code(), machine_id = %uuid::Uuid::nil(), connection_id = %uuid::Uuid::nil(), stream = "data", "session authentication rejected");
            return Err(error);
        }
        let authenticated = request
            .extensions()
            .get::<AuthenticatedMachine>()
            .expect("authenticated machine")
            .clone();
        let machine_id = authenticated.machine_id;
        let mut inbound = request.into_inner();
        let state = self.clone();
        let output = async_stream::try_stream! {
            let mut session_log = super::revocation::SessionLog { machine_id, connection_id: uuid::Uuid::nil(), stream: "data",
                reason: "handshake_incomplete", cancelled: state.shutdown.clone(), accepted: false, diagnostic: None };
            let first = tokio::select! {
                biased;
                _ = state.shutdown.cancelled() => return,
                first = tokio::time::timeout(state.timers.handshake, inbound.message()) => first,
            }
                .map_err(|_| session_log.error("data_hello_timeout", Status::deadline_exceeded("stream handshake timed out")))?
                .map_err(|error| session_log.error("data_hello_receive", Status::new(error.code(), "stream receive failed")))?
                .ok_or_else(|| session_log.error("data_hello_missing", Status::invalid_argument("missing stream handshake")))?;
            let Some(data_up::Msg::Hello(hello)) = first.msg else {
                Err(session_log.error("data_hello_frame", Status::invalid_argument("first data message must be hello")))?;
                return;
            };
            session_log.connection_id = uuid::Uuid::parse_str(&hello.connection_id).unwrap_or_default();
            let connection_id = match state.validate_hello(&hello, machine_id, StreamKind::Data) {
                Ok(id) => id,
                Err(rejected) => {
                    session_log.reason = super::rejection_kind(rejected.reason);
                    tracing::warn!(kind = "session_rejected", site = "data_hello_reject", reason = super::rejection_kind(rejected.reason),
                        machine_id = %machine_id, connection_id = ?uuid::Uuid::parse_str(&hello.connection_id).ok(), stream = "data", "handshake rejected");
                    let reply = HelloReply { result: Some(hello_reply::Result::Rejected(rejected)) };
                    yield session_log.checked(DataDown { msg: Some(data_down::Msg::HelloReply(reply)) })?;
                    return;
                }
            };
            let attachment = async {
                let Some(control) = state.registry.data_control(
                    machine_id, connection_id, &authenticated.credential, &hello,
                ) else {
                    return Ok(None);
                };
                let accepted = state.accepted(machine_id, &hello, control.capabilities).await?;
                #[cfg(feature = "testkit")]
                let proof = crate::session::Registry::proof_hello(&hello, &accepted);
                let reply = HelloReply { result: Some(hello_reply::Result::Accepted(accepted)) };
                let reply = session_log.checked(DataDown { msg: Some(data_down::Msg::HelloReply(reply)) })?;
                let mut db = state.pool.acquire().await.map_err(|error| super::diagnostics::database("data_acquire", Some(connection_id), &error, "database"))?;
                let active = crate::machines::credential_active(&mut db, machine_id, &authenticated.credential)
                    .await.map_err(|error| super::diagnostics::database("data_credential", Some(connection_id), &error, "database"))?;
                drop(db);
                if !active {
                    state.registry.revoke_control_serialized(machine_id, connection_id, control.key).await;
                    return Err(Status::unauthenticated("credential_revoked"));
                }
                Ok(state.registry.attach_data_stream(
                    machine_id, control.key, hello.machine_time_ms,
                    #[cfg(feature = "testkit")]
                    proof,
                )
                    .map(|lease| (lease, control.key, reply)))
            }.await.map_err(|error| session_log.error("data_attach", error))?;
            let Some((lease, control_key, reply)) = attachment else {
                session_log.reason = "connection_binding_mismatch";
                tracing::warn!(kind = "session_rejected", site = "data_hello_reject", reason = "connection_binding_mismatch", machine_id = %machine_id,
                    connection_id = %connection_id, stream = "data", "handshake rejected");
                let reply = HelloReply {
                    result: Some(hello_reply::Result::Rejected(rejection(RejectReason::ConnectionBindingMismatch))),
                };
                yield session_log.checked(DataDown { msg: Some(data_down::Msg::HelloReply(reply)) })?;
                return;
            };
            tracing::info!(kind = "session_accepted", reason = "handshake_accepted", machine_id = %machine_id,
                connection_id = %connection_id, stream = "data", "session accepted");
            session_log.accepted = true;
            session_log.reason = "stream_end";
            session_log.cancelled = lease.cancel.clone();
            yield reply;
            #[cfg(feature = "fault-injection")]
            let mut failures = state.faults.data_failures();
            #[cfg(not(feature = "fault-injection"))]
            let mut failures = ();
            let mut lane = IngestLane::start(state.ingest.clone(), machine_id, connection_id, authenticated.credential.clone(), LaneKind::Sj);
            loop {
                let next = tokio::select! {
                    biased;
                    _ = state.shutdown.cancelled() => break,
                    _ = lease.cancel.cancelled() => break,
                    code = fault_signal(&mut failures) => Err(Err(Status::new(code, "injected data failure"))),
                    ack = lane.next_ack() => Ok(ack),
                    next = inbound.message() => Err(next),
                };
                let message = match next {
                    Ok(ack) => {
                        let Some(ack) = ack else { break; };
                        let ack = match ack {
                            Ok(ack) => ack,
                            Err((site, error)) => {
                                let error = state
                                    .revoked_by_ingest(machine_id, connection_id, control_key, error)
                                    .await;
                                Err(session_log.error(site, error))?
                            }
                        };
                        let Some(ack) = ack else { continue; };
                        #[cfg(feature = "fault-injection")]
                        if state.faults.ack(&state.pool, machine_id, &ack).await { continue; }
                        yield session_log.checked(DataDown { msg: Some(data_down::Msg::SjAck(ack)) })?;
                        continue;
                    }
                    Err(message) => {
                        let Some(message) = message.map_err(|error| session_log.error("data_receive", Status::new(error.code(), "stream receive failed")))? else { break; };
                        message
                    }
                };
                match message.msg {
                    Some(data_up::Msg::SjRecords(records)) => lane.submit(records).map_err(|error| session_log.error("data_sj_queue", error))?,
                    _ => Err(session_log.error("data_unexpected_frame", Status::invalid_argument("unexpected data message")))?,
                }
            }
            if lease.is_revoked() {
                session_log.reason = "credential_revoked";
                Err(session_log.error("data_revoked", Status::unauthenticated("credential_revoked")))?;
            }
        };
        Ok(Response::new(Box::pin(output)))
    }
}

#[cfg(feature = "fault-injection")]
async fn fault_signal(failures: &mut tokio::sync::broadcast::Receiver<tonic::Code>) -> tonic::Code {
    loop {
        if let Ok(code) = failures.recv().await {
            return code;
        }
    }
}

#[cfg(not(feature = "fault-injection"))]
fn fault_signal(_: &mut ()) -> std::future::Pending<tonic::Code> {
    std::future::pending()
}
