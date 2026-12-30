//! В очередь попадает выдержка, а не второй экземпляр отчёта. Состояние и подсказка
//! зависят от фактов хаба, не от слов или маркеров в ответе модели.

use std::fmt::Write as _;

use super::{
    Answer, Detail, HubEvent, SessionSummary, detail_section, duration, footer, short,
    tests_section, truncate_at_boundary,
};

pub(super) const LIMIT: usize = 2048;

fn field(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    format!("{}…", truncate_at_boundary(text, budget - '…'.len_utf8()))
}

/// У длинного ответа оставляем края серий однотипных строк. Выдержка всегда помечена
/// как неполная; здесь нет разбора команд и решений по содержимому отчёта.
fn fold_lists(text: &str) -> String {
    let mut out = String::new();
    let mut run = 0;
    let mut last = "";
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        let repetitive = trimmed.starts_with("Compiling ")
            || trimmed.starts_with("Checking ")
            || trimmed.starts_with("Fresh ")
            || ["- ", "* ", "M ", "A ", "D "].iter().any(|&prefix| {
                trimmed
                    .strip_prefix(prefix)
                    .is_some_and(|path| path.contains('/') && !path.contains(char::is_whitespace))
            });
        if repetitive && !trimmed.contains(['?', '？']) {
            run += 1;
            if run > 1 {
                last = line;
                continue;
            }
        } else {
            if run > 2 {
                out.push_str("…\n");
            }
            out.push_str(last);
            last = "";
            run = 0;
        }
        out.push_str(line);
    }
    if run > 2 {
        out.push_str("…\n");
    }
    out.push_str(last);
    out
}

impl Answer {
    fn excerpt(&self, session: uuid::Uuid, budget: usize) -> String {
        if self.total_bytes <= budget {
            return self.head.clone();
        }
        // Вырезана середина, поэтому offset — начало оригинала, а не длина выдержки.
        let pointer = format!(
            "[truncated, {} bytes; session_inspect(session_id={session}, block_id={}, offset=0); follow next_offset until null]",
            self.total_bytes, self.block_id
        );
        let room = budget.saturating_sub(pointer.len() + 1);
        // left и right в PostgreSQL считают символы, а не байты. Не дублируем
        // пересечение даже тогда, когда после свёртки список занимает пару строк.
        let prefix_len = self.total_bytes.saturating_sub(self.tail.len());
        let (head, tail) = if self.head.len() == self.total_bytes {
            let head = fold_lists(&self.head);
            if head.len() <= room {
                return format!("{pointer}\n{head}");
            }
            (head, None)
        } else {
            let prefix = truncate_at_boundary(&self.head, prefix_len);
            (fold_lists(prefix), Some(fold_lists(&self.tail)))
        };
        let tail = tail.as_ref().unwrap_or(&head);
        let gap = "\n…\n";
        let room = room.saturating_sub(gap.len());
        let start = truncate_at_boundary(&head, room / 2);
        let end = &tail[tail.ceil_char_boundary(tail.len().saturating_sub(room - start.len()))..];
        format!("{pointer}\n{start}{gap}{end}")
    }
}

impl SessionSummary {
    fn notice_facts(&self) -> String {
        let mut out = String::new();
        if let Some((count, next)) = self.alarms {
            let _ = writeln!(
                out,
                "Alarms: {count} armed, next at {}.",
                next.format("%Y-%m-%d %H:%M UTC")
            );
        }
        if let Some(git) = &self.git {
            let _ = write!(
                out,
                "HEAD {}, commits: {}, files: {}, {}",
                short(&git.head_after),
                git.commits.len(),
                git.files.len(),
                if git.dirty { "dirty" } else { "clean" }
            );
            if git.truncated {
                out.push_str(" (partial)");
            }
            if let Some(end) = self.last_unfinished {
                let timing = if self.last_unfinished_git {
                    "includes"
                } else {
                    "before"
                };
                let _ = write!(out, "; {timing} {} turn", end.word());
            }
            out.push('\n');
        }
        if let (Some(turns), Some(ms)) = (self.turns, self.duration_ms) {
            let _ = writeln!(out, "Turns: {turns}, {}.", duration(ms));
        }
        out.push_str(&tests_section(&self.tests));
        out
    }

    /// Обычное событие несёт и факты момента взвода задания; у пачки есть только
    /// удержанный итог. Первую строку узнаёт очистка отправителя в `origin`.
    pub(in crate::session_tools) fn notice(
        &self,
        budget: usize,
        event: Option<&HubEvent>,
    ) -> String {
        let limit = budget.min(LIMIT);
        // Пачка из двадцати целей оставляет чуть больше 700 байт на idle/stopped.
        let tight = limit < 1024;
        let mut out = format!(
            "[canterlot] Session \"{}\" (id {}, {}, model {}) is now {}.\n",
            field(&self.title, if tight { 40 } else { 80 }),
            self.id,
            field(&self.harness, if tight { 24 } else { 32 }),
            field(&self.model, if tight { 32 } else { 64 }),
            self.state
        );
        let next = match self.state.as_str() {
            "idle" => {
                "Next: review; session_send to continue, session_accept only after all work ends."
            }
            "waiting_for_user" => {
                "Next: the owner answers the full request in the app; do not answer for them."
            }
            "quota_paused" => "Next: wait for the quota to reset.",
            _ => footer(&self.state, &self.detail).unwrap_or("Next: session_inspect for details."),
        };
        if let Detail::Waiting { question } = &self.detail {
            if let Some(question) = question {
                // extract_request_summary уже ограничивает превью. У обращения нет блока ответа.
                let _ = writeln!(out, "Question (preview, may be truncated): {question}");
            }
        } else {
            let detail = detail_section(&self.detail);
            out.push_str(&field(&detail, if tight { 80 } else { 256 }));
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        if let Some(end) = self.last_unfinished {
            let _ = writeln!(out, "Last turn: {}.", end.word());
        } else if !self.unfinished.is_empty() {
            let _ = writeln!(out, "Unfinished turns: {}.", self.unfinished.len());
        }
        if event.is_some_and(|e| e.asks_in_text == Some(true)) {
            out.push_str("Question in text; read in full before acting.\n");
        }
        if let Some(count) = event.and_then(|e| e.nudges).or(self.nudges) {
            let exhausted =
                self.nudge_exhausted || event.is_some_and(|e| e.nudge_exhausted == Some(true));
            let suffix = if exhausted { " (exhausted)" } else { "" };
            let reason = event
                .and_then(|e| e.reason.as_deref())
                .map_or(String::new(), |reason| format!(": {reason}"));
            let _ = writeln!(out, "Auto-nudge: {count}{suffix}{reason}.");
        }
        // Факультативные строки не вытесняют ни короткий ответ, ни адрес полного блока.
        let reserve = self
            .answer
            .as_ref()
            .map_or(0, |answer| answer.total_bytes.min(768));
        let available = limit.saturating_sub(next.len() + 32);
        let facts = self.notice_facts();
        if out.len() + facts.len() + reserve <= available {
            out.push_str(&facts);
        }
        if let Some(answer) = &self.answer {
            let label = if self.state == "idle" && self.last_unfinished.is_none() {
                "Answer"
            } else {
                "Last message"
            };
            let _ = writeln!(out, "{label}:");
            let room = limit.saturating_sub(out.len() + next.len() + 1);
            out.push_str(&answer.excerpt(self.id, room));
            out.push('\n');
        } else if self.state == "idle" {
            out.push_str("No answer in this window.\n");
        }
        if let Some(previous) = &self.previous_answer {
            let label = "Before nudges:\n";
            let room = limit.saturating_sub(out.len() + label.len() + next.len() + 1);
            if room >= 256 {
                out.push_str(label);
                out.push_str(&previous.excerpt(self.id, room));
                out.push('\n');
            }
        }
        out.push_str(next);
        out.truncate(out.floor_char_boundary(limit));
        out
    }
}

#[cfg(test)]
mod tests;
