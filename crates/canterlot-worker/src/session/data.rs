use std::{collections::HashMap, sync::Arc};

use canterlot_proto::limits::MAX_SJ_BATCH_RECORDS;

use super::*;
use crate::config::WorkerTimers;
use tonic::{service::interceptor::InterceptedService, transport::Channel};

type Client = WorkerDataClient<InterceptedService<Channel, Bearer>>;

struct Range {
    message: DataUp,
    journal: Uuid,
    last: u64,
    records: usize,
    deadline: Option<Instant>,
    retried: bool,
}

pub(super) fn committed(
    hello: &Hello,
    accepted: &Accepted,
    sealed: &std::collections::HashSet<Uuid>,
) -> Result<HashMap<Uuid, u64>, WorkerError> {
    let mut committed = HashMap::new();
    for cursor in &hello.cursors {
        // Общий Hello описывает оба потока. Подтверждать CJ можно только
        // в Control, здесь его номер не даёт права принимать SjAck.
        if cursor.journal_id == hello.cj_journal_id {
            continue;
        }
        let id = Uuid::parse_str(&cursor.journal_id).map_err(|_| WorkerError::Protocol)?;
        let seq = accepted
            .committed
            .iter()
            .find(|c| c.journal_id == cursor.journal_id)
            .map_or(0, |c| c.committed_seq);
        if !sealed.contains(&id)
            && (seq > cursor.last_seq
                || seq < cursor.acked_seq_known_to_worker
                || cursor.first_stored_seq > seq.saturating_add(1))
        {
            return Err(WorkerError::StateDivergence);
        }
        // Запечатанный журнал не переигрывается: хаб уже видел записи выше точки
        // обрезки, и его больший курсор — не расхождение.
        committed.insert(
            id,
            if sealed.contains(&id) {
                cursor.last_seq
            } else {
                seq
            },
        );
    }
    Ok(committed)
}

pub(super) fn session_committed(
    hello: &Hello,
    accepted: &Accepted,
    manager: &ExecutionManager,
) -> Result<HashMap<Uuid, u64>, WorkerError> {
    let cursors = committed(hello, accepted, &manager.sealed_journals())?;
    let mut cursors = cursors;
    for local in manager.journal_cursors() {
        let id = Uuid::parse_str(&local.journal_id).map_err(|_| WorkerError::Protocol)?;
        cursors.entry(id).or_insert(local.acked_seq_known_to_worker);
    }
    Ok(cursors)
}

pub(super) struct Stream {
    pub pilot: bool,
    pub hub_records: HubRecords,
    pub diagnostics: JournalDiagnostics,
    pub live_limits: crate::machine::limits::LiveLimits,
    #[cfg(feature = "fault-injection")]
    pub probe: crate::fault_injection::SessionProbe,
    pub client: Client,
    pub hello: Hello,
    pub tx: mpsc::Sender<DataUp>,
    pub inbound: tonic::Streaming<DataDown>,
    pub committed: HashMap<Uuid, u64>,
}

pub(super) async fn run(
    stream: Stream,
    manager: &ExecutionManager,
    relay: &mut mpsc::Receiver<SjRelay>,
    timers: &WorkerTimers,
    attached: watch::Sender<bool>,
    store: crate::session_store::StoreClient,
    mut active: watch::Receiver<bool>,
) -> Result<(), WorkerError> {
    let Stream {
        pilot,
        mut hub_records,
        diagnostics,
        live_limits,
        #[cfg(feature = "fault-injection")]
        probe,
        mut client,
        mut hello,
        mut tx,
        mut inbound,
        committed: mut cursors,
    } = stream;
    #[cfg(feature = "fault-injection")]
    probe.data_attached();
    hello.stream_kind = StreamKind::Data as i32;
    // Предел пакета переживает переподключения: следующая попытка после таймаута
    // начинает с меньшего пакета, а не с того, на котором хаб не уложился в окно.
    let batch_limit = BatchLimit::default();
    let mut cap = timers.backoff_min;
    let mut live_since = Instant::now();
    loop {
        let error = ship(
            &tx,
            &mut inbound,
            manager,
            relay,
            timers,
            &mut active,
            (
                cursors,
                pilot,
                hub_records,
                diagnostics.clone(),
                live_limits.clone(),
                batch_limit.clone(),
            ),
        )
        .await
        .unwrap_err();
        tracing::warn!(error_kind = ?error.kind(), "data stream failed");
        attached.send_replace(false);
        // Закрытие sender освобождает привязку data на хабе до нового Hello.
        drop(tx);
        drop(inbound);
        if live_since.elapsed() >= timers.backoff_reset_after {
            cap = timers.backoff_min;
        }
        loop {
            let delay = Duration::from_nanos(rand::random_range(
                0..=cap.as_nanos().min(u64::MAX as u128) as u64,
            ));
            sleep(delay).await;
            cap = cap.saturating_mul(2).min(timers.backoff_max);
            let result = timeout(timers.handshake, async {
                let cursor = store
                    .call(|slot| Ok(slot.as_ref().ok_or(WorkerError::StoreThread)?.cj_cursor()?))
                    .await
                    .map_err(at("reattach_cj_cursor"))?;
                let cj_id = Uuid::parse_str(&cursor.journal_id)
                    .map_err(|_| failure("reattach_cj_id", WorkerError::Protocol))?;
                let cj_pilot = store
                    .call(move |slot| {
                        Ok(slot
                            .as_ref()
                            .ok_or(WorkerError::StoreThread)?
                            .journal_next_requires_pilot(cj_id)?)
                    })
                    .await
                    .map_err(at("reattach_cj_capabilities"))?;
                hello.cursors = (pilot || !cj_pilot)
                    .then_some(cursor)
                    .into_iter()
                    .chain(
                        manager
                            .permitted_cursors(pilot)
                            .await
                            .map_err(at("reattach_sj_cursors"))?,
                    )
                    .collect();
                hello.machine_time_ms = crate::machine::now_ms();
                let (sender, rx) = mpsc::channel(1);
                send(
                    &sender,
                    DataUp {
                        msg: Some(data_up::Msg::Hello(hello.clone())),
                    },
                    timers.handshake,
                )
                .await
                .map_err(at("reattach_hello_send"))?;
                let mut stream = client
                    .data(ReceiverStream::new(rx))
                    .await
                    .map_err(hub_error("reattach_open"))?
                    .into_inner();
                let accepted = match stream
                    .message()
                    .await
                    .map_err(hub_error("reattach_hello_receive"))?
                    .and_then(|m| m.msg)
                {
                    Some(data_down::Msg::HelloReply(reply)) => {
                        accept(reply).map_err(at("reattach_hello_result"))?
                    }
                    _ => return Err(failure("reattach_frame", WorkerError::Protocol)),
                };
                if accepted.data_incarnation.is_some() {
                    return Err(failure("reattach_incarnation", WorkerError::Protocol));
                }
                let generation = Uuid::parse_str(&hello.restore_generation)
                    .map_err(|_| failure("reattach_generation_id", WorkerError::Protocol))?;
                check_generation(generation, &accepted).map_err(at("reattach_generation"))?;
                let committed = session_committed(&hello, &accepted, manager)
                    .map_err(at("reattach_committed"))?;
                // Хаб мог смениться между подключениями, в том числе откатиться на старую версию.
                hub_records = HubRecords::from_capabilities(&accepted.capabilities);
                manager.reset_data_relay(relay, &committed, *active.borrow());
                Ok((sender, stream, committed))
            })
            .await
            .map_err(|_| failure("reattach_timeout", WorkerError::Timeout))
            .and_then(|result| result);
            match result {
                Ok((sender, stream, committed)) => {
                    #[cfg(feature = "fault-injection")]
                    probe.data_attached();
                    tx = sender;
                    inbound = stream;
                    cursors = committed;
                    live_since = Instant::now();
                    attached.send_replace(true);
                    break;
                }
                Err(
                    error @ (WorkerError::RestoreGenerationChanged | WorkerError::StateDivergence),
                ) => return Err(error),
                Err(error @ WorkerError::Rejected { reason, .. })
                    if reason == RejectReason::ConnectionBindingMismatch as i32 =>
                {
                    return Err(error);
                }
                Err(
                    error @ WorkerError::Rejected {
                        retryable: false, ..
                    },
                ) => return Err(error),
                Err(
                    error @ WorkerError::Hub {
                        code: tonic::Code::Unauthenticated,
                        ..
                    },
                ) => return Err(error),
                Err(error) => tracing::warn!(error_kind = ?error.kind(), "data reattach failed"),
            }
        }
    }
}

async fn ship(
    tx: &mpsc::Sender<DataUp>,
    inbound: &mut tonic::Streaming<DataDown>,
    manager: &ExecutionManager,
    relay: &mut mpsc::Receiver<SjRelay>,
    timers: &WorkerTimers,
    active: &mut watch::Receiver<bool>,
    session: (
        HashMap<Uuid, u64>,
        bool,
        HubRecords,
        JournalDiagnostics,
        crate::machine::limits::LiveLimits,
        BatchLimit,
    ),
) -> Result<(), WorkerError> {
    let (cursors, pilot, hub_records, diagnostics, live_limits, batch_limit) = session;
    let mut withheld = diagnostics.parked();
    let mut pending: VecDeque<Range> = VecDeque::new();
    let mut sent = cursors.clone();
    let mut acknowledged = cursors;
    let mut ready = VecDeque::new();
    let mut retry = None;
    loop {
        let deadline = pending.front().and_then(|p| p.deadline);
        tokio::select! {
            result = active.changed() => { result.map_err(|_| failure("data_active", WorkerError::Transport))?; }
            message = inbound.message() => {
                let message = match message {
                    Ok(message) => message.ok_or_else(|| failure("data_eof", WorkerError::Transport))?,
                    Err(status) => {
                        // Хаб отвечает строго по порядку: отказ относится к старейшему диапазону.
                        if refused_record(status.message()) && let Some(head) = pending.front() {
                            diagnostics.refused(head.journal, status.message());
                        }
                        return Err(hub_error("data_receive")(status));
                    }
                };
                let Some(data_down::Msg::SjAck(ack)) = message.msg else { return Err(failure("data_frame", WorkerError::Protocol)); };
                let journal = Uuid::parse_str(&ack.journal_id).map_err(|_| failure("sj_ack_journal", WorkerError::Protocol))?;
                let Some(&last_sent) = sent.get(&journal) else {
                    return Err(failure("sj_ack_unknown", WorkerError::Protocol));
                };
                if ack.up_to_seq > last_sent { return Err(failure("sj_ack_range", WorkerError::Protocol)); }
                let previous = acknowledged.entry(journal).or_default();
                if ack.up_to_seq > *previous {
                    *previous = ack.up_to_seq;
                    manager.on_sj_ack(journal, ack.up_to_seq);
                    let head_progress = pending.front().is_some_and(|head| head.journal == journal);
                    let shipped: usize = pending
                        .iter()
                        .filter(|p| p.journal == journal && p.last <= ack.up_to_seq)
                        .map(|p| p.records)
                        .sum();
                    batch_limit.on_acked(shipped);
                    pending.retain(|p| p.journal != journal || p.last > ack.up_to_seq);
                    if head_progress {
                        for range in &mut pending { range.deadline = None; range.retried = false; }
                        if let Some(head) = pending.front_mut() { head.deadline = Some(Instant::now() + timers.range_ack); }
                        retry = None;
                    }
                }
            }
            batch = relay.recv(), if *active.borrow() && ready.is_empty() && pending.len() < 8 => {
                let Some(batch) = batch else { return Err(failure("sj_relay", WorkerError::Execution)); };
                let journal = batch.journal_id;
                // Наблюдатель мог объявить журнал уже после сбора курсоров.
                // Без его подтверждённого префикса первая запись выглядит разрывом.
                if let std::collections::hash_map::Entry::Vacant(slot) = sent.entry(journal)
                    && let Some(confirmed) = manager.lost_acknowledged(journal)
                {
                    slot.insert(confirmed);
                    acknowledged.insert(journal, confirmed);
                }
                let after = sent.get(&journal).copied().unwrap_or(0);
                let resent_up_to = batch.records.last().map_or(0, |r| r.seq);
                let mut records: Vec<_> = batch.records.into_iter().filter(|r| r.seq > after).collect();
                if records.is_empty() {
                    // Всё это уже ушло при живом акторе, хаб ответил ему и второй раз не ответит.
                    // Говорить за хаб можно только о том, что он правда подтвердил.
                    if let Some(acked) = acknowledged.get(&journal).copied().filter(|a| *a >= resent_up_to) {
                        manager.on_sj_resend_committed(journal, acked);
                    }
                    continue;
                }
                if withheld.contains(&journal){continue}
                if !pilot && let Some(index)=records.iter().position(|r|r.body.as_ref().is_some_and(crate::store::requires_pilot)) {
                    records.truncate(index);
                    if withheld.insert(journal){diagnostics.withheld(journal);}
                }
                if records.is_empty() { continue; }
                if records[0].seq != after + 1 {
                    manager.replay_sj(journal, after);
                    continue;
                }
                for record in &records {
                    match record.body.as_ref().and_then(|record| record.body.as_ref()) {
                        Some(record_body::Body::LimitObserved(observation)) => live_limits.note_observation(observation),
                        Some(record_body::Body::RunFinished(finished)) => live_limits.note_run_finished(finished),
                        _ => {}
                    }
                }
                ready = pack(journal, records, hub_records, batch_limit.records()).map_err(at("sj_pack"))?;
            }
            permit = tx.reserve(), if retry.is_some() || (!ready.is_empty() && pending.len() < 8) => {
                let permit = permit.map_err(|_| failure("data_send", WorkerError::Transport))?;
                let message = if let Some(message) = retry.take() { message } else {
                    let (message, journal, last) = ready.pop_front().unwrap();
                    sent.insert(journal, last);
                    let records = match &message.msg {
                        Some(data_up::Msg::SjRecords(batch)) => batch.records.len(),
                        _ => 0,
                    };
                    let deadline = pending.is_empty().then(|| Instant::now() + timers.range_ack);
                    pending.push_back(Range { message: message.clone(), journal, last, records, deadline, retried: false });
                    message
                };
                permit.send(message);
            }
            _ = async { match deadline { Some(deadline) => sleep_until(deadline).await, None => std::future::pending().await } } => {
                let head = pending.front_mut().unwrap();
                if head.retried {
                    // Хаб не уложил коммит этого пакета в два окна, а закрытие потока откатит
                    // его транзакцию: тот же пакет после переподключения упёрся бы в то же.
                    batch_limit.on_timeout(head.records);
                    return Err(failure("sj_ack_timeout", WorkerError::Timeout));
                }
                head.retried = true;
                head.deadline = Some(Instant::now() + timers.range_ack);
                retry = Some(head.message.clone());
            }
        }
    }
}

type Batch = (DataUp, Uuid, u64);

/// Сколько записей воркер кладёт в один пакет SJ. Хаб коммитит пакет одной транзакцией и
/// откатывает её, когда воркер закрыл поток; воркер закрывает поток, если пакет не
/// подтверждён за два окна `range_ack`. Пакет, чей коммит длиннее двух окон, поэтому
/// не проходит никогда, а после переподключения копится ещё больший: поток данных
/// стоял бы вечно. Предел делает так, чтобы повтор был меньше: таймаут вдвое уменьшает
/// его (до одной записи), подтверждённые записи возвращают по одной на предел, как при
/// избегании затора в TCP, поэтому у порога, на котором хаб не успевает, воркер не
/// проводит большинство попыток.
#[derive(Clone, Debug)]
pub(super) struct BatchLimit(Arc<std::sync::Mutex<BatchLimitState>>);

#[derive(Debug)]
struct BatchLimitState {
    records: usize,
    credit: usize,
}

impl Default for BatchLimit {
    fn default() -> Self {
        Self(Arc::new(std::sync::Mutex::new(BatchLimitState {
            records: MAX_SJ_BATCH_RECORDS,
            credit: 0,
        })))
    }
}

impl BatchLimit {
    pub(super) fn records(&self) -> usize {
        self.0.lock().expect("batch limit lock").records
    }

    /// Пакет из `shipped` записей хаб подтвердил.
    fn on_acked(&self, shipped: usize) {
        let mut state = self.0.lock().expect("batch limit lock");
        state.credit += shipped;
        while state.records < MAX_SJ_BATCH_RECORDS && state.credit >= state.records {
            state.credit -= state.records;
            state.records += 1;
        }
        if state.records >= MAX_SJ_BATCH_RECORDS {
            state.credit = 0;
        }
    }

    /// Пакет из `head` записей не подтверждён за два окна.
    fn on_timeout(&self, head: usize) {
        let mut state = self.0.lock().expect("batch limit lock");
        state.records = (head.min(state.records) / 2).max(1);
        state.credit = 0;
    }
}

fn pack(
    journal: Uuid,
    records: Vec<JournalRecord>,
    hub_records: HubRecords,
    max_records: usize,
) -> Result<VecDeque<Batch>, WorkerError> {
    if records.len() > 256 {
        return Err(WorkerError::Protocol);
    }
    let mut result = VecDeque::new();
    let mut batch = JournalRecords {
        journal_id: journal.to_string(),
        records: Vec::new(),
    };
    for record in records {
        if batch.records.len() >= max_records.max(1) {
            result.push_back(envelope(
                journal,
                std::mem::replace(
                    &mut batch,
                    JournalRecords {
                        journal_id: journal.to_string(),
                        records: Vec::new(),
                    },
                ),
            )?);
        }
        batch
            .records
            .push(shippable(journal, compatible_for_hub(record, hub_records)));
        let bytes = batch.encoded_len();
        if prost::encoding::key_len(2) + prost::length_delimiter_len(bytes) + bytes
            > MAX_EVENT_BATCH_BYTES
        {
            let record = batch.records.pop().unwrap();
            result.push_back(envelope(journal, batch)?);
            batch = JournalRecords {
                journal_id: journal.to_string(),
                records: vec![record],
            };
        }
    }
    if !batch.records.is_empty() {
        result.push_back(envelope(journal, batch)?);
    }
    Ok(result)
}

/// Записи журнала, которые знает хаб текущего подключения. Пересчитывается при каждом
/// подключении: сопровождение переживает и перезапуск воркера, и откат хаба.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HubRecords {
    pub limits_fable: bool,
    pub prompt_suggestions: bool,
    pub credential_expiry: bool,
}

impl HubRecords {
    pub(super) fn from_capabilities(capabilities: &[String]) -> Self {
        let has = |name: &str| capabilities.iter().any(|cap| cap == name);
        Self {
            limits_fable: has(crate::session::CAPABILITY_LIMITS_FABLE_V1),
            prompt_suggestions: has(crate::session::CAPABILITY_PROMPT_SUGGESTIONS_V1),
            credential_expiry: has(crate::session::CAPABILITY_CREDENTIAL_EXPIRY_V1),
        }
    }
}

/// Безвредная отметка с тем же seq: её принимает и пропускает любой хаб, начиная с 1.x,
/// а непрерывность журнала, которой хаб требует от seq, сохраняется.
fn placeholder(seq: u64, event_type: &str) -> JournalRecord {
    JournalRecord {
        seq,
        body: Some(RecordBody {
            body: Some(record_body::Body::AdapterDiagnostic(
                canterlot_proto::worker::v1::AdapterDiagnostic {
                    execution_id: Uuid::nil().to_string(),
                    kind: "unknown_optional_event".into(),
                    event_type: event_type.into(),
                    ..Default::default()
                },
            )),
        }),
    }
}

/// Хаб без возможности не должен получить незнакомую запись: отказ SJ-записи останавливает
/// журнал. Наблюдение Fable и подсказка заменяются безвредной отметкой, упор Fable едет
/// недельным окном с тем же сбросом. Замена делается при отправке, поэтому покрывает и
/// записи, попавшие в журнал при прежнем хабе.
fn compatible_for_hub(mut record: JournalRecord, hub: HubRecords) -> JournalRecord {
    // Старый журнал мог содержать произвольные ключи, а прежний хаб их не проверит.
    if let Some(record_body::Body::AdapterDiagnostic(f)) =
        record.body.as_mut().and_then(|b| b.body.as_mut())
    {
        canterlot_proto::diagnostics::sanitize(f);
    }
    let Some(body) = record.body.as_ref().and_then(|body| body.body.as_ref()) else {
        return record;
    };
    match body {
        record_body::Body::PromptSuggested(_) if !hub.prompt_suggestions => {
            placeholder(record.seq, "prompt_suggestion_unsupported")
        }
        record_body::Body::ProviderCredential(_) if !hub.credential_expiry => {
            placeholder(record.seq, "provider_credential_unsupported")
        }
        record_body::Body::LimitObserved(observation)
            if !hub.limits_fable
                && observation.window
                    == canterlot_proto::worker::v1::LimitWindow::WeeklyFable as i32 =>
        {
            placeholder(record.seq, "limit_window_unsupported")
        }
        record_body::Body::LimitReached(reached)
            if !hub.limits_fable
                && reached.window
                    == canterlot_proto::worker::v1::LimitWindow::WeeklyFable as i32 =>
        {
            let mut reached = reached.clone();
            reached.window = canterlot_proto::worker::v1::LimitWindow::Weekly as i32;
            JournalRecord {
                seq: record.seq,
                body: Some(RecordBody {
                    body: Some(record_body::Body::LimitReached(reached)),
                }),
            }
        }
        _ => record,
    }
}

/// Поток данных общий для всех сессий машины, поэтому запись, не влезающая в пакет,
/// не должна его рвать: хаб получает с тем же seq отметку без ссылки на исполнение.
pub(super) fn shippable(journal: Uuid, record: JournalRecord) -> JournalRecord {
    let alone = JournalRecords {
        journal_id: journal.to_string(),
        records: vec![record],
    };
    let bytes = alone.encoded_len();
    let framed = prost::encoding::key_len(2) + prost::length_delimiter_len(bytes) + bytes;
    let mut records = alone.records;
    let record = records.pop().unwrap();
    if framed <= MAX_EVENT_BATCH_BYTES {
        return record;
    }
    tracing::warn!(kind = "record_too_large", %journal, seq = record.seq, "oversized record replaced");
    placeholder(record.seq, "record_too_large")
}

fn envelope(journal: Uuid, batch: JournalRecords) -> Result<Batch, WorkerError> {
    let last = batch.records.last().unwrap().seq;
    let message = DataUp {
        msg: Some(data_up::Msg::SjRecords(batch)),
    };
    if message.encoded_len() > MAX_EVENT_BATCH_BYTES {
        return Err(WorkerError::Protocol);
    }
    Ok((message, journal, last))
}

#[cfg(test)]
mod tests;
