use super::{DiagnosticAck, DiagnosticBatch, DiagnosticCode, Uuid};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const LIMIT: usize = 128;

#[derive(Clone, Serialize, Deserialize)]
struct Fact {
    origin: Uuid,
    code: i32,
    count: u32,
    observed_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    seq: u64,
    fact: Fact,
    lost: u32,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Outbox {
    pub journal: Uuid,
    pub restore: Uuid,
    seq: u64,
    pub(super) lost: u32,
    facts: VecDeque<Fact>,
    pending: Option<Pending>,
}

impl Outbox {
    pub fn new(journal: Uuid, restore: Uuid) -> Self {
        Self {
            journal,
            restore,
            seq: 0,
            lost: 0,
            facts: VecDeque::new(),
            pending: None,
        }
    }

    pub fn record(&mut self, origin: Uuid, code: DiagnosticCode, count: u32, observed_at_ms: u64) {
        if self.facts.len() >= LIMIT {
            self.lost = self.lost.saturating_add(count);
        } else {
            self.facts.push_back(Fact {
                origin,
                code: code as i32,
                count,
                observed_at_ms,
            });
        }
    }

    pub(super) fn expire(&mut self) -> bool {
        let now = crate::machine::now_ms();
        let expired = |fact: &Fact| now.saturating_sub(fact.observed_at_ms) >= TTL_MS;
        let before = self.facts.len();
        self.facts.retain(|fact| {
            if expired(fact) {
                self.lost = self.lost.saturating_add(fact.count);
                false
            } else {
                true
            }
        });
        // Нельзя выдать следующий номер, пока неизвестно, дошёл ли прежний.
        // Вместо просроченного содержимого отправляем пробел с тем же номером.
        if let Some(pending) = &mut self.pending
            && expired(&pending.fact)
            && pending.fact.code != DiagnosticCode::Gap as i32
        {
            pending.lost = pending.lost.saturating_add(pending.fact.count);
            pending.fact.code = DiagnosticCode::Gap as i32;
            pending.fact.count = 1;
            pending.fact.observed_at_ms = 0;
            return true;
        }
        before != self.facts.len()
    }

    pub fn ack(&mut self, connection: Uuid, ack: &DiagnosticAck) {
        if ack.connection_id == connection.to_string()
            && self.pending.as_ref().is_some_and(|p| p.seq == ack.seq)
        {
            self.seq = ack.seq;
            self.pending = None;
        }
    }

    pub fn prepare(&mut self, connection: Uuid) -> Option<DiagnosticBatch> {
        if self.pending.is_none() {
            if self.facts.is_empty() && self.lost != 0 {
                self.record(connection, DiagnosticCode::Gap, 1, 0);
            }
            self.pending = Some(Pending {
                seq: self.seq.checked_add(1)?,
                fact: self.facts.pop_front()?,
                lost: std::mem::take(&mut self.lost),
            });
        }
        let p = self.pending.as_ref()?;
        Some(DiagnosticBatch {
            connection_id: connection.to_string(),
            origin: if p.fact.code == DiagnosticCode::Gap as i32 {
                connection
            } else {
                p.fact.origin
            }
            .to_string(),
            seq: p.seq,
            code: p.fact.code,
            count: p.fact.count,
            lost: p.lost,
            observed_at_ms: p.fact.observed_at_ms,
        })
    }

    pub fn publish(&self, root: &Path) -> io::Result<()> {
        let temporary = root.join("diagnostics.tmp");
        // Незавершённая публикация после аварии не заменяет последний снимок.
        match fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        fs::rename(temporary, root.join("diagnostics.json"))?;
        File::open(root)?.sync_all()
    }
}

pub(super) fn load(root: &Path) -> io::Result<Option<Outbox>> {
    let file = match File::open(root.join("diagnostics.json")) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let outbox: Outbox = serde_json::from_slice(&bytes)?;
    if outbox.facts.len() > LIMIT
        || outbox
            .pending
            .as_ref()
            .is_some_and(|p| Some(p.seq) != outbox.seq.checked_add(1))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(outbox))
}

pub(super) fn sweep(root: &Path) -> io::Result<()> {
    if let Some(mut outbox) = load(root)?
        && outbox.expire()
    {
        outbox.publish(root)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
