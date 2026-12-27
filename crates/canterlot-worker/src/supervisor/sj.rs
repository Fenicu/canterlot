use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    time::Duration,
};

use canterlot_journal::{Journal, JournalError, JournalId, JournalOptions};
use canterlot_proto::{
    limits::{MAX_EVENT_BATCH_BYTES, MAX_SJ_BATCH_RECORDS, check_record_batch},
    worker::{
        ipc::SjBatch,
        v1::{JournalRecord, JournalRecords, RecordBody, RequestOpened, record_body::Body},
    },
};
use prost::Message;
use tokio::time::Instant;
use uuid::Uuid;

use super::SupervisorError;

const WINDOW: usize = 4;

/// Как часто файл `ack` переписывается на диск. Подтверждения хаба копятся в памяти:
/// после падения хаб повторит записи от старого `ack`, а дубликаты он пропускает по
/// номеру записи. Отдельная запись `ack` идёт при прокрутке сегмента и при остановке.
const ACK_PERSIST_INTERVAL: Duration = Duration::from_millis(500);

/// Сколько байт очереди записи сопровождение копит, пока журнал не пишется, прежде чем
/// перестать принимать новые команды. Обязательные итоги остановки (закрытие блоков,
/// исходы вводов, итог исполнения, `journal_closed`) пишутся и сверх этого: их число
/// ограничено, потому что новых вводов в остановке нет.
const BACKLOG_LIMIT: usize = 8 * 1024 * 1024;

pub(super) struct RequestState {
    pub opened: RequestOpened,
    pub opened_seq: u64,
    pub transmission: Option<String>,
    pub terminal: bool,
    /// Номер записи, закрывшей запрос: ниже подтверждённого он больше не нужен.
    pub terminal_seq: Option<u64>,
}

struct Ship {
    next: u64,
    inflight: VecDeque<u64>,
}

// Только создатель журнала наблюдал все решения с начала исполнения.
// При повторном открытии даже целый хвост не восстанавливает эту связь.
#[cfg(feature = "test-seams")]
struct InputLineage {
    directory: (u64, u64),
    execution: Option<(Uuid, u64)>,
    last_intent: u64,
}

#[cfg(feature = "test-seams")]
fn directory_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = path.symlink_metadata().ok()?;
    metadata
        .is_dir()
        .then_some((metadata.dev(), metadata.ino()))
}

// Писатель фиксирует границу синхронно с отзывом. Поиск признаков потери
// выполняется без ссылки на писателя и не задерживает обработку Stop.
#[cfg(feature = "test-seams")]
#[derive(PartialEq, Eq, Clone)]
pub(super) struct InputCut {
    path: std::path::PathBuf,
    directory: (u64, u64),
    id: JournalId,
    first: u64,
    pub through: u64,
    acked: u64,
}

#[cfg(feature = "test-seams")]
impl InputCut {
    pub fn verify(&self) -> Option<u64> {
        if directory_identity(&self.path)? != self.directory {
            return None;
        }
        let mut remaining = 2 * 1024 * 1024;
        for (index, item) in std::fs::read_dir(&self.path).ok()?.enumerate() {
            let meta = item.ok()?.metadata().ok()?;
            if index >= 32 || !meta.is_file() || meta.len() > remaining {
                return None;
            }
            remaining -= meta.len();
        }
        if canterlot_journal::is_unlocked(&self.path).ok()? {
            return None;
        }
        let snapshot = Journal::open_read_only(&self.path).ok()?;
        (!snapshot.incomplete()
            && snapshot.id() == self.id
            && snapshot.first_seq() == self.first
            && snapshot.last_seq() == self.through
            && snapshot.acked_seq() == self.acked
            && directory_identity(&self.path)? == self.directory)
            .then_some(self.through)
    }
}

pub(super) struct Sj {
    #[cfg(feature = "test-seams")]
    lineage: Option<InputLineage>,
    journal: Journal,
    journal_id: Uuid,
    ship: Option<Ship>,
    pending: Vec<Vec<u8>>,
    pending_bytes: usize,
    backlog_limit: usize,
    requests: BTreeMap<String, RequestState>,
    closed_reason: Option<String>,
    /// Наибольшее подтверждение хаба, которое ещё не легло в файл ack: запись ack могла
    /// отказать, а хаб второй раз его не пришлёт.
    owed_ack: u64,
    /// Когда должное подтверждение ложится в файл. `None` — писать нечего.
    ack_deadline: Option<Instant>,
    /// Число сегментов на прошлом сбросе: прокрутка требует записать ack.
    segments: usize,
    /// Номер последней записи, которая свидетельствует о прогрессе хода.
    progress_seq: u64,
    #[cfg(test)]
    commits: usize,
    #[cfg(test)]
    acks: usize,
    /// Отказ чтения для отправки, не зависящий от прав на файл: под root они не мешают.
    #[cfg(test)]
    pub fail_reads: bool,
}

impl Sj {
    pub fn create(exec_dir: &Path) -> Result<Sj, SupervisorError> {
        let existing = exec_dir.join("sj").try_exists()?;
        let journal = if existing {
            Journal::open(&exec_dir.join("sj"), JournalOptions::default())?.0
        } else {
            Journal::create(
                &exec_dir.join("sj"),
                JournalId(Uuid::now_v7()),
                JournalOptions::default(),
            )?
        };
        let journal_id = journal.id().0;
        let segments = journal.segment_count();
        let mut sj = Sj {
            #[cfg(feature = "test-seams")]
            lineage: if existing {
                None
            } else {
                directory_identity(&exec_dir.join("sj")).map(|directory| InputLineage {
                    directory,
                    execution: None,
                    last_intent: 0,
                })
            },
            journal,
            journal_id,
            ship: None,
            pending: Vec::new(),
            pending_bytes: 0,
            backlog_limit: BACKLOG_LIMIT,
            requests: BTreeMap::new(),
            closed_reason: None,
            owed_ack: 0,
            ack_deadline: None,
            segments,
            progress_seq: 0,
            #[cfg(test)]
            commits: 0,
            #[cfg(test)]
            acks: 0,
            #[cfg(test)]
            fail_reads: false,
        };
        let mut from = sj.journal.first_seq();
        while from <= sj.last_seq() {
            for record in sj.journal.read_from(from, MAX_EVENT_BATCH_BYTES)? {
                from = record.seq + 1;
                if let Some(body) = RecordBody::decode(record.payload.as_slice())?.body {
                    sj.observe(record.seq, &body);
                }
            }
        }
        sj.prune_terminal_requests();
        Ok(sj)
    }

    fn observe(&mut self, seq: u64, body: &Body) {
        #[cfg(feature = "test-seams")]
        if let Some(lineage) = &mut self.lineage {
            match body {
                Body::JournalOpened(opened) => {
                    lineage.execution = Uuid::parse_str(&opened.execution_id)
                        .ok()
                        .filter(|_| seq == 1)
                        .map(|id| (id, opened.generation));
                }
                Body::TransmissionStarted(_) => lineage.last_intent = seq,
                _ => {}
            }
        }
        if canterlot_proto::is_stream_progress(body) {
            self.progress_seq = seq;
        }
        match body {
            Body::JournalClosed(f) => self.closed_reason = Some(f.reason.clone()),
            Body::RequestOpened(opened) => {
                self.requests
                    .entry(opened.request_id.clone())
                    .or_insert_with(|| RequestState {
                        opened: opened.clone(),
                        opened_seq: seq,
                        transmission: None,
                        terminal: false,
                        terminal_seq: None,
                    });
            }
            Body::DecisionTransmissionStarted(f) => {
                if let Some(request) = self.requests.get_mut(&f.request_id) {
                    request.transmission = Some(f.decision_id.clone());
                }
            }
            Body::DecisionApplied(f) => {
                if let Some(request) = self.requests.get_mut(&f.request_id)
                    && request.transmission.as_deref() == Some(&f.decision_id)
                {
                    request.terminal = true;
                    request.terminal_seq = Some(seq);
                    // Терминальный текст в памяти больше не нужен: решение уже у хаба.
                    request.opened.payload_json = Vec::new();
                }
            }
            // Хаб новые ответы по неподтверждённой передаче не примет, повтор запрещён:
            // запрос закрыт для журнала, как и применённый. Передача сохраняется:
            // повторная команда опознаётся по ней, позднее доказательство дойдёт.
            Body::DecisionUnconfirmed(f) => {
                if let Some(request) = self.requests.get_mut(&f.request_id)
                    && request.transmission.as_deref() == Some(&f.decision_id)
                {
                    request.terminal = true;
                    request.terminal_seq = Some(seq);
                    request.opened.payload_json = Vec::new();
                }
            }
            Body::DecisionNotApplied(f) => {
                if let Some(request) = self.requests.get_mut(&f.request_id)
                    && (f.reason == "request_closed"
                        || request.transmission.as_deref() == Some(&f.decision_id))
                    && !matches!(
                        f.reason.as_str(),
                        "already_transmitted" | "stale_generation" | "invalid_decision"
                    )
                {
                    request.terminal = true;
                    request.terminal_seq = Some(seq);
                    request.opened.payload_json = Vec::new();
                }
            }
            Body::RequestClosed(f) => {
                if let Some(request) = self.requests.get_mut(&f.request_id) {
                    request.terminal = true;
                    request.terminal_seq = Some(seq);
                    request.opened.payload_json = Vec::new();
                }
            }
            _ => {}
        }
    }

    pub fn request(&self, id: &str) -> Option<&RequestState> {
        self.requests.get(id)
    }

    pub fn closed_reason(&self) -> Option<String> {
        self.closed_reason.clone()
    }

    pub fn open_requests(&self) -> Vec<RequestOpened> {
        if self.closed_reason.is_some() {
            return Vec::new();
        }
        self.requests
            .values()
            .filter(|r| !r.terminal)
            .map(|r| r.opened.clone())
            .collect()
    }

    pub fn has_open_requests(&self) -> bool {
        self.closed_reason.is_none() && self.requests.values().any(|r| !r.terminal)
    }

    pub fn journal_id(&self) -> Uuid {
        self.journal_id
    }

    /// Сверка не лечит журнал и не продвигает подтверждения. Снимок
    /// проверяет и признаки потери, которых не видно по курсору писателя.
    #[cfg(feature = "test-seams")]
    pub fn input_cut(
        &self,
        exec_dir: &Path,
        execution: Uuid,
        generation: u64,
        offered_at: u64,
    ) -> Option<InputCut> {
        let lineage = self.lineage.as_ref()?;
        let first = self.journal.first_seq();
        let through = self.last_seq();
        let acked = self.acked_seq();
        if lineage.execution != Some((execution, generation))
            || lineage.last_intent > offered_at
            || through < offered_at
            || i64::try_from(through).is_err()
            || acked > through
            || first == 0
            || first > acked + 1
            || through - (first - 1) > 256
            || self.journal.segment_count() > 16
            || self.journal.needs_reopen()
            || self.journal.is_sealed().is_some()
            || self.journal.truncated_from().is_some()
            || self.closed_reason.is_some()
            || !self.pending.is_empty()
        {
            return None;
        }
        Some(InputCut {
            path: exec_dir.join("sj"),
            directory: lineage.directory,
            id: self.journal.id(),
            first,
            through,
            acked,
        })
    }

    pub fn progress_seq(&self) -> u64 {
        self.progress_seq
    }

    pub fn last_seq(&self) -> u64 {
        self.journal.last_seq()
    }

    #[cfg(test)]
    pub fn first_seq(&self) -> u64 {
        self.journal.first_seq()
    }

    #[cfg(test)]
    pub fn commits(&self) -> usize {
        self.commits
    }

    #[cfg(test)]
    pub fn acks(&self) -> usize {
        self.acks
    }

    #[cfg(test)]
    pub fn syncs(&self) -> u64 {
        self.journal.sync_count()
    }

    pub fn acked_seq(&self) -> u64 {
        self.journal.acked_seq()
    }

    /// Номер следующей записи: журнал переживает перезапуск сопровождения, и ревизия вместе с ним.
    pub fn next_seq(&self) -> u64 {
        self.journal.last_seq() + self.pending.len() as u64 + 1
    }

    pub fn append(&mut self, body: Body) -> Result<u64, SupervisorError> {
        if self.closed_reason.is_some() {
            return Err(SupervisorError::Spec);
        }
        let seq = self.next_seq();
        self.observe(seq, &body);
        let payload = RecordBody { body: Some(body) }.encode_to_vec();
        self.pending_bytes += payload.len();
        self.pending.push(payload);
        Ok(seq)
    }

    /// Очередь записи достигла предела: новые команды не принимаются, пока журнал не
    /// начнёт писать снова.
    pub fn backlog_full(&self) -> bool {
        self.pending_bytes >= self.backlog_limit
    }

    #[cfg(test)]
    pub fn set_backlog_limit(&mut self, limit: usize) {
        self.backlog_limit = limit;
    }

    /// Пишет накопленные записи на диск и недописанное подтверждение. При отказе записи
    /// они остаются в памяти: следующий вызов открывает журнал заново и повторяет запись.
    /// Подтверждение пишется и тогда, когда очередь записей отказывает: оно касается уже
    /// лежащих на диске записей.
    pub fn flush(&mut self) -> Result<(), SupervisorError> {
        let appended = self.append_pending();
        let acked = self.persist_ack();
        let result = appended.and(acked);
        self.segments = self.journal.segment_count();
        result
    }

    /// Сброс в цикле сопровождения: записи ложатся на диск сразу (их ждёт хаб), а файл
    /// `ack` — не чаще [`ACK_PERSIST_INTERVAL`] или при прокрутке сегмента.
    pub fn commit(&mut self) -> Result<(), SupervisorError> {
        self.commit_at(Instant::now())
    }

    fn commit_at(&mut self, now: Instant) -> Result<(), SupervisorError> {
        let appended = self.append_pending();
        let rolled = self.journal.segment_count() != self.segments;
        self.segments = self.journal.segment_count();
        let acked = if rolled || self.ack_deadline.is_some_and(|at| now >= at) {
            self.persist_ack()
        } else {
            Ok(())
        };
        appended.and(acked)
    }

    /// Когда должное подтверждение ляжет на диск: цикл сопровождения просыпается к сроку.
    pub fn ack_deadline(&self) -> Option<Instant> {
        self.ack_deadline
    }

    fn append_pending(&mut self) -> Result<(), SupervisorError> {
        if !self.pending.is_empty() {
            self.heal()?;
            let payloads: Vec<&[u8]> = self.pending.iter().map(Vec::as_slice).collect();
            self.journal.append_batch(&payloads)?;
            self.pending.clear();
            self.pending_bytes = 0;
            #[cfg(test)]
            {
                self.commits += 1;
            }
        }
        Ok(())
    }

    fn persist_ack(&mut self) -> Result<(), SupervisorError> {
        if self.owed_ack <= self.journal.acked_seq() {
            self.ack_deadline = None;
            return Ok(());
        }
        self.heal()?;
        if let Err(error) = self.journal.ack(self.owed_ack) {
            // Подтверждение остаётся должным: следующий сброс повторит запись, даже если
            // новых записей нет.
            self.ack_deadline = Some(Instant::now());
            return Err(error.into());
        }
        self.ack_deadline = None;
        #[cfg(test)]
        {
            self.acks += 1;
        }
        // Компакция идёт до самой ранней ещё нужной записи: хаб подтвердил,
        // а восстановление держится на RequestOpened открытого запроса
        // (и его передаче решения).
        let horizon = self
            .requests
            .values()
            .filter(|request| !request.terminal)
            .map(|request| request.opened_seq)
            .min()
            .unwrap_or_else(|| self.journal.last_seq().saturating_add(1));
        self.journal.compact_up_to(horizon)?;
        self.segments = self.journal.segment_count();
        self.prune_terminal_requests();
        Ok(())
    }

    /// Терминальный запрос ниже подтверждённого номера больше не нужен: его записи уже
    /// у хаба и удаляются компакцией. Открытые запросы остаются для повторного
    /// объявления после рестарта.
    fn prune_terminal_requests(&mut self) {
        let acked = self.journal.acked_seq();
        self.requests.retain(|_, request| {
            !request.terminal || request.terminal_seq.is_some_and(|seq| seq > acked)
        });
    }

    /// Журнал после ошибки I/O отклоняет изменения, пока не открыт заново.
    fn heal(&mut self) -> Result<(), SupervisorError> {
        if !self.journal.needs_reopen() {
            return Ok(());
        }
        #[cfg(feature = "test-seams")]
        {
            self.lineage = None;
        }
        let before = self.journal.last_seq();
        self.journal.reopen()?;
        let after = self.journal.last_seq();
        if after < before {
            // Пропали записи, которые уже были выданы: продолжать с тех же номеров нельзя.
            return Err(JournalError::Corrupted {
                from_seq: after + 1,
            }
            .into());
        }
        // Откат оборванного пакета мог не пройти: тогда его начало уже лежит в журнале.
        let written = usize::try_from(after - before)
            .unwrap_or(usize::MAX)
            .min(self.pending.len());
        let drained: usize = self
            .pending
            .drain(..written)
            .map(|payload| payload.len())
            .sum();
        self.pending_bytes -= drained;
        Ok(())
    }

    /// Намерение встаёт в очередь записи и тогда, когда прежние записи не легли на
    /// диск: запись об исходе, которая пойдёт следом, не должна опережать его в журнале.
    pub fn intent(&mut self, body: Body) -> Result<(), SupervisorError> {
        let earlier = self.flush();
        self.append(body)?;
        let result = earlier.and_then(|()| self.flush());
        // После неоднозначной записи даже следующее предложение не
        // восстанавливает знание об уже переданных командах.
        #[cfg(feature = "test-seams")]
        if result.is_err() {
            self.lineage = None;
        }
        result
    }

    pub fn enable_ship(&mut self, committed: u64) {
        self.ship = Some(Ship {
            next: committed.saturating_add(1),
            inflight: VecDeque::new(),
        });
    }

    pub fn disable_ship(&mut self) {
        self.ship = None;
    }

    pub fn fully_acked(&self) -> bool {
        // Записи, которые ещё не легли на диск, хабу не ушли.
        self.pending.is_empty() && self.journal.acked_seq() >= self.journal.last_seq()
    }

    /// Ack за пределами журнала игнорируется: хаб не может подтвердить ненаписанное.
    pub fn ack(&mut self, up_to: u64) -> Result<(), SupervisorError> {
        if up_to > self.journal.last_seq() {
            return Ok(());
        }
        if let Some(ship) = &mut self.ship {
            while ship.inflight.front().is_some_and(|last| *last <= up_to) {
                ship.inflight.pop_front();
            }
            ship.next = ship.next.max(up_to + 1);
        }
        self.owed_ack = self.owed_ack.max(up_to);
        if self.owed_ack > self.journal.acked_seq() {
            // В остановке последнее подтверждение пишется сразу: выход не ждёт дебаунса.
            let deadline = if self.closed_reason.is_some() {
                Instant::now()
            } else {
                Instant::now() + ACK_PERSIST_INTERVAL
            };
            self.ack_deadline = Some(self.ack_deadline.map_or(deadline, |at| at.min(deadline)));
        }
        Ok(())
    }

    pub fn next_batch(&mut self) -> Result<Option<SjBatch>, SupervisorError> {
        let Some(ship) = &mut self.ship else {
            return Ok(None);
        };
        if ship.inflight.len() >= WINDOW {
            return Ok(None);
        }
        let from = ship.next.max(self.journal.first_seq());
        if from > self.journal.last_seq() {
            return Ok(None);
        }
        let mut batch = JournalRecords {
            journal_id: self.journal_id.to_string(),
            records: Vec::new(),
        };
        #[cfg(test)]
        if self.fail_reads {
            let error = std::io::Error::other("injected read failure");
            return Err(JournalError::Io(error).into());
        }
        for record in self.journal.read_from(from, MAX_EVENT_BATCH_BYTES)? {
            if batch.records.len() == MAX_SJ_BATCH_RECORDS {
                break;
            }
            batch.records.push(JournalRecord {
                seq: record.seq,
                body: Some(RecordBody::decode(record.payload.as_slice())?),
            });
            if check_record_batch(&batch).is_err() && batch.records.len() > 1 {
                batch.records.pop();
                break;
            }
        }
        let Some(last) = batch.records.last().map(|record| record.seq) else {
            return Ok(None);
        };
        ship.next = last + 1;
        ship.inflight.push_back(last);
        Ok(Some(SjBatch {
            journal_id: batch.journal_id,
            records: batch.records,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(id: &str, payload_len: usize) -> Body {
        Body::RequestOpened(RequestOpened {
            request_id: id.into(),
            execution_id: "exec".into(),
            generation: 7,
            kind: "permission".into(),
            payload_json: vec![b'x'; payload_len],
        })
    }

    fn filler(seq: usize) -> Body {
        Body::DecisionUnconfirmed(canterlot_proto::worker::v1::DecisionUnconfirmed {
            request_id: format!("filler-{seq}"),
            decision_id: "d".into(),
            reason: "x".repeat(64 * 1024),
        })
    }

    #[test]
    fn next_seq_keeps_growing_across_a_reopen() {
        let root = tempfile::tempdir().unwrap();
        let mut sj = Sj::create(root.path()).unwrap();
        assert_eq!(sj.next_seq(), sj.append(filler(0)).unwrap());
        assert_eq!(sj.next_seq(), sj.append(filler(1)).unwrap());
        sj.flush().unwrap();
        let last = sj.last_seq();
        drop(sj);
        let reopened = Sj::create(root.path()).unwrap();
        assert_eq!(reopened.next_seq(), last + 1);
    }

    #[test]
    fn compaction_continues_after_requests_and_terminal_payloads_leave_memory() {
        let root = tempfile::tempdir().unwrap();
        let mut sj = Sj::create(root.path()).unwrap();
        // Ранний запрос с тяжёлым текстом, затем закрыт: текст обязан покинуть память.
        sj.append(opened("r1", 64 * 1024)).unwrap();
        sj.flush().unwrap();
        sj.append(Body::RequestClosed(
            canterlot_proto::worker::v1::RequestClosed {
                request_id: "r1".into(),
                reason: "answered".into(),
            },
        ))
        .unwrap();
        sj.flush().unwrap();
        let closed = sj.request("r1").expect("closed request stays known");
        assert!(closed.terminal);
        assert!(
            closed.opened.payload_json.is_empty(),
            "terminal payload must leave memory"
        );
        // Открытый запрос обязан пережить рестарт и повторное объявление.
        // Наполнитель крутит сегменты: записи acknowledged уходят на диск пачками.
        for chunk in 0..2 {
            for index in 0..80 {
                sj.append(filler(chunk * 80 + index)).unwrap();
            }
            sj.flush().unwrap();
        }
        sj.append(opened("r2", 64 * 1024)).unwrap();
        sj.flush().unwrap();
        let last = sj.last_seq();
        assert!(last > 160);
        sj.ack(last).unwrap();
        sj.flush().unwrap();
        // Компакция прошла несмотря на непустую карту запросов.
        assert!(
            sj.first_seq() > 2,
            "acked segments below the open request must be compacted"
        );
        assert!(
            sj.journal.bytes_on_disk() < 6 * 1024 * 1024,
            "journal must stay bounded after the request is closed"
        );
        assert!(
            sj.request("r1").is_none(),
            "a terminal request below the ack leaves memory"
        );
        assert!(
            sj.request("r2").is_some(),
            "an open request stays for re-announcement"
        );
        drop(sj);
        let recovered = Sj::create(root.path()).unwrap();
        let open = recovered.open_requests();
        assert_eq!(open.len(), 1, "only the open request is re-announceable");
        assert_eq!(open[0].request_id, "r2");
        assert_eq!(open[0].payload_json.len(), 64 * 1024);
    }

    /// Неподтверждённая передача закрывает в журнале только свой запрос: повторная
    /// выдача решения опознаётся по сохранённой передаче, позднее доказательство
    /// с тем же решением всё ещё пишется, а журнал больше не держится открытым
    /// запросом, которого хаб новые ответы уже не примет.
    #[test]
    fn an_unconfirmed_decision_closes_only_the_matching_request() {
        use canterlot_proto::worker::v1::{
            DecisionApplied, DecisionTransmissionStarted, DecisionUnconfirmed,
        };
        let root = tempfile::tempdir().unwrap();
        let mut sj = Sj::create(root.path()).unwrap();
        sj.append(opened("r1", 8)).unwrap();
        sj.append(Body::DecisionTransmissionStarted(
            DecisionTransmissionStarted {
                request_id: "r1".into(),
                decision_id: "d1".into(),
                machine_time_ms: 1,
            },
        ))
        .unwrap();
        sj.append(Body::DecisionUnconfirmed(DecisionUnconfirmed {
            request_id: "r1".into(),
            decision_id: "other".into(),
            reason: "undetermined".into(),
        }))
        .unwrap();
        sj.flush().unwrap();
        assert!(
            !sj.request("r1").unwrap().terminal,
            "a mismatched unconfirmed decision must not close the request"
        );
        assert_eq!(
            sj.open_requests()
                .iter()
                .map(|request| request.request_id.as_str())
                .collect::<Vec<_>>(),
            ["r1"]
        );
        sj.append(Body::DecisionUnconfirmed(DecisionUnconfirmed {
            request_id: "r1".into(),
            decision_id: "d1".into(),
            reason: "undetermined".into(),
        }))
        .unwrap();
        sj.flush().unwrap();
        let request = sj.request("r1").expect("unconfirmed request stays known");
        assert!(
            request.terminal,
            "the matched unconfirmed request is closed"
        );
        assert_eq!(
            request.transmission.as_deref(),
            Some("d1"),
            "the transmission stays so a repeated command is already_transmitted"
        );
        assert!(
            request.opened.payload_json.is_empty(),
            "terminal payload must leave memory"
        );
        assert!(!sj.has_open_requests());
        assert!(sj.open_requests().is_empty());
        // Компакция идёт сегментами: наполнитель крутит их до следующего запроса,
        // как в соседнем тесте, иначе сегмент открытого запроса не удаляется.
        for chunk in 0..2 {
            for index in 0..80 {
                sj.append(filler(chunk * 80 + index)).unwrap();
            }
            sj.flush().unwrap();
        }
        // Чужой открытый запрос остаётся открытым и отличимым.
        sj.append(opened("r2", 8)).unwrap();
        sj.flush().unwrap();
        assert_eq!(
            sj.open_requests()
                .iter()
                .map(|request| request.request_id.as_str())
                .collect::<Vec<_>>(),
            ["r2"],
            "only the separate pending request stays open"
        );
        let last = sj.last_seq();
        sj.ack(last).unwrap();
        sj.flush().unwrap();
        assert!(
            sj.request("r1").is_none(),
            "an acked unconfirmed request leaves memory"
        );
        assert!(
            sj.first_seq() > 2,
            "an unconfirmed request no longer pins compaction"
        );
        assert!(sj.request("r2").is_some());
        drop(sj);
        let mut recovered = Sj::create(root.path()).unwrap();
        assert_eq!(
            recovered
                .open_requests()
                .iter()
                .map(|request| request.request_id.as_str())
                .collect::<Vec<_>>(),
            ["r2"],
            "a reopened journal re-announces only the truly open request"
        );
        assert!(
            recovered.request("r1").is_none(),
            "the unconfirmed-only request was pruned, not an applied one"
        );
        // Позднее доказательство того же решения пишется и после чистки журнала.
        let proof_seq = recovered
            .append(Body::DecisionApplied(DecisionApplied {
                request_id: "r1".into(),
                decision_id: "d1".into(),
                proof_kind: "late".into(),
                proof_payload_json: b"{}".to_vec(),
            }))
            .unwrap();
        recovered.flush().unwrap();
        let shipped = recovered.journal.read_from(proof_seq, usize::MAX).unwrap();
        assert!(
            matches!(
                RecordBody::decode(shipped[0].payload.as_slice())
                    .unwrap()
                    .body,
                Some(Body::DecisionApplied(_))
            ),
            "late proof of the same decision still reaches the journal after pruning"
        );
        assert_eq!(
            recovered
                .open_requests()
                .iter()
                .map(|request| request.request_id.as_str())
                .collect::<Vec<_>>(),
            ["r2"],
            "late proof does not resurrect the pruned request"
        );
    }

    fn set_writable(dir: &Path, writable: bool) {
        use std::os::unix::fs::PermissionsExt;
        let mode = if writable { 0o700 } else { 0o500 };
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Хаб подтвердил последний пакет, а замена файла ack отказала (диск полон).
    /// Подтверждение не теряется: следующий сброс очереди, даже пустой, дописывает его,
    /// как только хранилище снова пишет, и сопровождение может выйти.
    #[test]
    fn a_failed_ack_write_is_retried_by_the_next_flush() {
        let root = tempfile::tempdir().unwrap();
        let mut sj = Sj::create(root.path()).unwrap();
        sj.append(Body::PhaseChanged(Default::default())).unwrap();
        sj.flush().unwrap();
        let last = sj.last_seq();
        set_writable(&root.path().join("sj"), false);
        sj.ack(last).unwrap();
        assert!(!sj.fully_acked());
        assert!(sj.flush().is_err(), "the ack is still owed");
        set_writable(&root.path().join("sj"), true);
        sj.flush().unwrap();
        assert!(sj.fully_acked());
        drop(sj);
        assert_eq!(Sj::create(root.path()).unwrap().acked_seq(), last);
    }

    /// Ошибка записи с неудавшимся откатом оставляет оборванные байты записи, номер
    /// которой не выдавался. `heal` открывает журнал заново и не ставит точку обрезки
    /// на этот номер, поэтому следующая запись проходит, а не упирается в `Truncated`.
    #[test]
    fn heal_after_a_failed_rollback_resumes_without_a_truncation_marker() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let mut sj = Sj::create(root.path()).unwrap();
        sj.append(filler(0)).unwrap();
        sj.flush().unwrap();
        assert_eq!(sj.last_seq(), 1);

        let segment = std::fs::read_dir(root.path().join("sj"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "log"))
            .unwrap();
        // Недописанная запись 2, как после ошибки хранилища; откат её не убрал.
        let mut torn = vec![0u8; 5];
        torn[..4].copy_from_slice(&3u32.to_le_bytes());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&segment)
            .unwrap()
            .write_all(&torn)
            .unwrap();
        // Запись и её откат отказывают: журнал требует переоткрытия, байты остаются.
        std::fs::set_permissions(&segment, std::fs::Permissions::from_mode(0o400)).unwrap();
        sj.append(filler(1)).unwrap();
        assert!(sj.flush().is_err(), "the append and its rollback both fail");
        std::fs::set_permissions(&segment, std::fs::Permissions::from_mode(0o600)).unwrap();

        sj.append(filler(2)).unwrap();
        sj.flush().unwrap();
        assert_eq!(sj.journal.truncated_from(), None);
        assert!(!root.path().join("sj").join("truncated").exists());
        assert_eq!(sj.last_seq(), 3);
    }

    /// Подтверждение хаба ложится в файл `ack` не на каждую запись, а по сроку:
    /// после падения хаб повторит хвост, а дубликаты пропустит по номеру записи.
    #[tokio::test(start_paused = true)]
    async fn an_ack_is_checkpointed_at_the_debounce_interval() {
        let root = tempfile::tempdir().unwrap();
        let mut sj = Sj::create(root.path()).unwrap();
        sj.append(Body::PhaseChanged(Default::default())).unwrap();
        sj.flush().unwrap();
        let last = sj.last_seq();
        sj.ack(last).unwrap();
        assert_eq!(sj.acks(), 0, "the ack waits for the interval");
        assert!(!sj.fully_acked());
        sj.commit().unwrap();
        assert_eq!(sj.acks(), 0);
        tokio::time::advance(ACK_PERSIST_INTERVAL).await;
        sj.commit().unwrap();
        assert_eq!(sj.acks(), 1);
        assert!(sj.fully_acked());
    }

    /// Чистая остановка не ждёт срока: последнее подтверждение ложится на диск сразу,
    /// иначе выход откладывается на ACK_PERSIST_INTERVAL.
    #[tokio::test(start_paused = true)]
    async fn a_final_ack_after_close_is_written_without_waiting_for_the_debounce() {
        let root = tempfile::tempdir().unwrap();
        let mut sj = Sj::create(root.path()).unwrap();
        sj.append(Body::PhaseChanged(Default::default())).unwrap();
        sj.flush().unwrap();
        sj.append(Body::JournalClosed(Default::default())).unwrap();
        sj.flush().unwrap();
        let last = sj.last_seq();
        sj.ack(last).unwrap();
        assert_eq!(sj.acks(), 0);
        sj.commit().unwrap();
        assert_eq!(
            sj.acks(),
            1,
            "a draining supervisor writes the final ack at once"
        );
        assert!(sj.fully_acked());
    }

    /// Падение между подтверждением хаба и записью ack: после переоткрытия воркер
    /// повторяет те же записи с теми же номерами и байтами — хаб пропустит их по курсору.
    #[test]
    fn a_replay_from_the_older_ack_repeats_the_same_records() {
        let root = tempfile::tempdir().unwrap();
        let mut sj = Sj::create(root.path()).unwrap();
        sj.append(filler(1)).unwrap();
        sj.append(filler(2)).unwrap();
        sj.flush().unwrap();
        sj.ack(2).unwrap();
        sj.flush().unwrap();
        sj.append(filler(3)).unwrap();
        sj.append(filler(4)).unwrap();
        sj.flush().unwrap();
        sj.ack(4).unwrap();
        assert_eq!(
            sj.journal.acked_seq(),
            2,
            "the newer ack is not on disk yet"
        );
        let recorded: Vec<Vec<u8>> = sj
            .journal
            .read_from(3, usize::MAX)
            .unwrap()
            .into_iter()
            .map(|record| record.payload)
            .collect();
        drop(sj);

        let mut replayed = Sj::create(root.path()).unwrap();
        assert_eq!((replayed.acked_seq(), replayed.last_seq()), (2, 4));
        replayed.enable_ship(2);
        let batch = replayed.next_batch().unwrap().expect("replay batch");
        assert_eq!(
            batch
                .records
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
        let repeated: Vec<Vec<u8>> = batch
            .records
            .iter()
            .map(|record| record.body.clone().expect("record body").encode_to_vec())
            .collect();
        assert_eq!(recorded, repeated, "replay repeats identical records");
    }

    #[test]
    fn burst_shares_commit_but_intent_has_its_own_commit() {
        let root = tempfile::tempdir().unwrap();
        let mut sj = Sj::create(root.path()).unwrap();
        for _ in 0..3 {
            sj.append(Body::PhaseChanged(Default::default())).unwrap();
        }
        assert_eq!(sj.journal.last_seq(), 0);
        sj.flush().unwrap();
        assert_eq!((sj.last_seq(), sj.commits), (3, 1));
        sj.append(Body::PhaseChanged(Default::default())).unwrap();
        sj.intent(Body::TransmissionStarted(Default::default()))
            .unwrap();
        assert_eq!((sj.last_seq(), sj.commits), (5, 3));
        assert!(matches!(
            RecordBody::decode(
                sj.journal.read_from(5, usize::MAX).unwrap()[0]
                    .payload
                    .as_slice()
            )
            .unwrap()
            .body,
            Some(Body::TransmissionStarted(_))
        ));
    }
}
