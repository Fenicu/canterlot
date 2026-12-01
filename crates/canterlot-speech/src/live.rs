//! Живой алгоритм без ввода-вывода (docs/design/dictation.md §2): сегменты по VAD,
//! поток движка на каждый открытый сегмент, окончательный текст и промежуточный хвост.
//! Все границы — абсолютные номера отсчётов 16 кГц от начала диктовки.

use std::collections::{BTreeMap, VecDeque};

use crate::config::LiveConfig;

pub const RATE: u64 = 16_000;

/// Больше секунды звука за один шаг потоку не отдаём: три шага по 320 мс.
pub const MAX_STREAM_FEED: u64 = RATE;

/// Обновления хвоста сливаются: не больше одного на 100 мс звука.
const STREAM_MERGE: u64 = RATE / 10;

fn samples(d: std::time::Duration) -> u64 {
    (d.as_micros() as u64) * RATE / 1_000_000
}

#[derive(Debug, Clone, PartialEq)]
pub struct Params {
    pub pause: u64,
    pub max_segment: u64,
    pub forced_window: u64,
    pub preroll: u64,
    pub overlap: u64,
    pub threshold: f32,
    pub neg_threshold: f32,
}

impl Params {
    pub fn from_config(c: &LiveConfig) -> Params {
        Params {
            pause: samples(c.pause),
            max_segment: samples(c.max_segment),
            forced_window: samples(c.forced_window),
            preroll: samples(c.preroll),
            overlap: samples(c.overlap),
            threshold: c.vad_threshold,
            neg_threshold: c.vad_neg_threshold,
        }
    }
}

/// Задание полного прохода: окончательное распознавание закрытого сегмента.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Commit,
    Final,
}

/// Откуда пришло обновление текста: шаг потока или окончательный проход.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKind {
    Stream,
    Commit,
    Final,
}

impl UpdateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateKind::Stream => "tentative",
            UpdateKind::Commit => "commit",
            UpdateKind::Final => "final",
        }
    }
}

/// Задание движку: распознать `[start, end)`.
pub struct Job {
    pub id: u64,
    pub segment: u64,
    pub generation: u64,
    pub kind: JobKind,
    pub start: u64,
    pub end: u64,
    /// Слова, середина которых раньше этого смещения от `start`, отбрасываются (перекрытие).
    pub drop_ms: i64,
    pub pcm: Vec<i16>,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job")
            .field("id", &self.id)
            .field("segment", &self.segment)
            .field("generation", &self.generation)
            .field("kind", &self.kind)
            .field("start", &self.start)
            .field("end", &self.end)
            .field("drop_ms", &self.drop_ms)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Word {
    pub t0_ms: i64,
    pub t1_ms: i64,
    pub text: String,
}

/// Результат распознавания задания.
#[derive(Clone, Default, PartialEq)]
pub struct Decoded {
    pub text: String,
    pub words: Vec<Word>,
    pub decode_ms: u32,
}

impl std::fmt::Debug for Decoded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Decoded({} chars, {} words, {} ms)",
            self.text.chars().count(),
            self.words.len(),
            self.decode_ms
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateInfo {
    pub kind: UpdateKind,
    pub decode_ms: u32,
    /// Конец последнего слова результата, в отсчётах от начала диктовки.
    pub newest_word_end: Option<u64>,
}

#[derive(Clone, PartialEq)]
pub struct Update {
    pub committed: String,
    pub tentative: String,
    pub info: UpdateInfo,
}

impl std::fmt::Debug for Update {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Update(committed {} chars, tentative {} chars, {:?})",
            self.committed.chars().count(),
            self.tentative.chars().count(),
            self.info
        )
    }
}

/// Запрос движку от живого алгоритма.
pub enum Out {
    /// Открыть поток сегмента `generation` со звука `from` (абсолютный отсчёт).
    StreamOpen {
        generation: u64,
        from: u64,
    },
    /// Отдать потоку `generation` кусок звука, не больше [`MAX_STREAM_FEED`].
    StreamFeed {
        generation: u64,
        pcm: Vec<i16>,
    },
    /// Закрыть поток `generation`: сегмент зафиксирован или диктовка кончилась.
    StreamClose {
        generation: u64,
    },
    Decode(Job),
    Text(Update),
    Final(String),
}

impl std::fmt::Debug for Out {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Out::StreamOpen { generation, from } => {
                write!(f, "StreamOpen({generation}, from {from})")
            }
            Out::StreamFeed { generation, pcm } => {
                write!(f, "StreamFeed({generation}, {} samples)", pcm.len())
            }
            Out::StreamClose { generation } => write!(f, "StreamClose({generation})"),
            Out::Decode(job) => write!(f, "Decode({job:?})"),
            Out::Text(update) => write!(f, "Text({update:?})"),
            Out::Final(text) => write!(f, "Final({} chars)", text.chars().count()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("распознавание не удалось: {0}")]
pub struct DecodeFailed(pub &'static str);

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub segments: u32,
    pub forced_cuts: u32,
    /// Шаги потока: прежнее промежуточное распознавание.
    pub tentatives: u32,
    pub commits: u32,
    /// Поздние результаты, отброшенные по поколению.
    pub stale: u32,
    /// Из них — события потока.
    pub stale_stream_events: u32,
    /// Насколько поток отставал от звука перед запросом шага, мс.
    pub stream_lag_max_ms: u32,
    /// Длительности шагов потока, мс.
    pub tentative_ms: Vec<u32>,
    pub commit_ms: Vec<u32>,
}

#[derive(Debug, Clone, Copy)]
struct InFlight {
    id: u64,
    segment: u64,
    kind: JobKind,
    start: u64,
    drop_ms: i64,
}

/// Открытый поток сегмента. Один на сегмент: слова принадлежат только ему.
struct Stream {
    generation: u64,
    /// Идентификатор потока в движке; до `StreamOpened` его нет.
    id: Option<u64>,
    /// Абсолютный отсчёт начала потока: с него начнётся и окончательное задание.
    start: u64,
    drop_ms: i64,
    /// Докуда поток уже получил звук (абсолютный отсчёт).
    fed: u64,
    /// Шаг в полёте: следующий шлём только после ответа, чтобы окончательное
    /// задание не ждало за очередью шагов.
    inflight: bool,
}

pub struct Live {
    p: Params,
    frame: u64,
    tentative_enabled: bool,
    audio: Vec<i16>,
    base: u64,
    total: u64,
    probs: Vec<f32>,
    scan: usize,
    seg: u64,
    seg_start: u64,
    seg_forced: bool,
    speech: bool,
    silence_from: Option<u64>,
    next_job: u64,
    busy: Option<InFlight>,
    queue: VecDeque<Job>,
    stream: Option<Stream>,
    committed: String,
    /// Хвосты закрытых сегментов, ждущих окончательного распознавания: по порядку.
    held_tent: BTreeMap<u64, String>,
    /// Хвост открытого сегмента из его потока.
    open_text: String,
    last_emitted: (String, String),
    /// Раньше этого отсчёта новый шаг потока не показываем: слияние обновлений.
    text_gate: u64,
    pending_info: Option<UpdateInfo>,
    out: Vec<Out>,
    finishing: bool,
    final_sent: bool,
    stats: Stats,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live")
            .field("total", &self.total)
            .field("segment", &self.seg)
            .field("seg_start", &self.seg_start)
            .field("speech", &self.speech)
            .finish_non_exhaustive()
    }
}

impl Live {
    /// `frame` — отсчётов на одну вероятность VAD (512 у Silero).
    pub fn new(p: Params, frame: u64) -> Live {
        assert!(frame > 0);
        Live {
            p,
            frame,
            tentative_enabled: true,
            audio: Vec::new(),
            base: 0,
            total: 0,
            probs: Vec::new(),
            scan: 0,
            seg: 0,
            seg_start: 0,
            seg_forced: false,
            speech: false,
            silence_from: None,
            next_job: 1,
            busy: None,
            queue: VecDeque::new(),
            stream: None,
            committed: String::new(),
            held_tent: BTreeMap::new(),
            open_text: String::new(),
            last_emitted: (String::new(), String::new()),
            text_gate: 0,
            pending_info: None,
            out: Vec::new(),
            finishing: false,
            final_sent: false,
            stats: Stats::default(),
        }
    }

    /// Режим CPU: без потока и промежуточного хвоста.
    pub fn set_tentative(&mut self, enabled: bool) {
        self.tentative_enabled = enabled;
        if !enabled {
            self.pending_info = None;
            self.open_text.clear();
        }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn vad_frames(&self) -> usize {
        self.probs.len()
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub fn stats_mut(&mut self) -> &mut Stats {
        &mut self.stats
    }

    pub fn is_final_sent(&self) -> bool {
        self.final_sent
    }

    /// Отсчёты, которые надо отдать VAD, начиная с `from`.
    pub fn audio_from(&self, from: u64) -> &[i16] {
        let from = from.max(self.base);
        &self.audio[(from - self.base) as usize..]
    }

    /// Самый ранний отсчёт, который ещё хранится.
    pub fn retained_from(&self) -> u64 {
        self.base
    }

    pub fn push_audio(&mut self, pcm: &[i16]) -> Vec<Out> {
        if self.finishing {
            return Vec::new();
        }
        self.audio.extend_from_slice(pcm);
        self.total += pcm.len() as u64;
        self.flush_pending();
        self.dispatch();
        self.take()
    }

    pub fn on_vad(&mut self, probs: &[f32]) -> Vec<Out> {
        self.probs.extend_from_slice(probs);
        self.scan_frames();
        self.flush_pending();
        self.dispatch();
        self.take()
    }

    /// Звука больше не будет (VAD уже сброшен и разобран).
    pub fn finish(&mut self) -> Vec<Out> {
        if self.finishing {
            return Vec::new();
        }
        self.finishing = true;
        self.flush_pending();
        if let Some(s) = self.stream.take() {
            self.held_tent
                .insert(self.seg, std::mem::take(&mut self.open_text));
            self.out.push(Out::StreamClose {
                generation: s.generation,
            });
        }
        let from = self.decode_from();
        if self.speech && self.total > from {
            let job = self.make_job(JobKind::Final, from, self.total);
            self.queue.push_back(job);
            self.stats.segments += 1;
        }
        self.seg += 1;
        self.speech = false;
        self.dispatch();
        self.take()
    }

    pub fn on_decoded(
        &mut self,
        id: u64,
        result: Result<Decoded, DecodeFailed>,
    ) -> Result<Vec<Out>, DecodeFailed> {
        let Some(flight) = self.busy else {
            return Ok(Vec::new());
        };
        if flight.id != id {
            return Ok(Vec::new());
        }
        self.busy = None;
        let decoded = result?;
        let (text, newest) = kept_text(&decoded, flight.drop_ms);
        let newest_end = newest.map(|ms| flight.start + ms.max(0) as u64 * RATE / 1000);
        self.stats.commits += 1;
        self.stats.commit_ms.push(decoded.decode_ms);
        append_text(&mut self.committed, &text);
        self.held_tent.remove(&flight.segment);
        let kind = match flight.kind {
            JobKind::Commit => UpdateKind::Commit,
            JobKind::Final => UpdateKind::Final,
        };
        self.push_text(UpdateInfo {
            kind,
            decode_ms: decoded.decode_ms,
            newest_word_end: newest_end,
        });
        self.dispatch();
        Ok(self.take())
    }

    /// Движок открыл поток поколения: теперь можно отдавать ему звук.
    pub fn on_stream_opened(&mut self, generation: u64, id: u64) -> Vec<Out> {
        match &mut self.stream {
            Some(s) if s.generation == generation => s.id = Some(id),
            _ => {
                // Поток уже закрыт живым алгоритмом: закрываем и его в движке,
                // иначе состояние сегмента останется там до конца диктовки.
                self.count_stale();
                self.out.push(Out::StreamClose { generation });
                return self.take();
            }
        }
        self.dispatch();
        self.take()
    }

    /// Движок прислал все слова потока с его начала.
    pub fn on_streamed(&mut self, generation: u64, words: Vec<Word>) -> Vec<Out> {
        let open = matches!(&self.stream, Some(s) if s.generation == generation);
        if !open {
            self.count_stale();
            return self.take();
        }
        let Some(s) = &mut self.stream else {
            return self.take();
        };
        s.inflight = false;
        let (text, newest) = stream_text(&words, s.drop_ms);
        let start = s.start;
        if !self.finishing {
            self.open_text = text;
            let newest_end = newest.map(|ms| start + ms.max(0) as u64 * RATE / 1000);
            self.merge_text(UpdateInfo {
                kind: UpdateKind::Stream,
                decode_ms: 0,
                newest_word_end: newest_end,
            });
        }
        self.dispatch();
        self.take()
    }

    /// Поток сегмента сломался: хвост больше не показываем, сегмент ждёт
    /// окончательного прохода. Поздняя ошибка закрытого потока — stale.
    pub fn on_stream_failed(&mut self, generation: u64) -> Vec<Out> {
        let open = matches!(&self.stream, Some(s) if s.generation == generation);
        if !open {
            self.count_stale();
            return self.take();
        }
        let s = self.stream.take().expect("поток только что проверен");
        self.open_text.clear();
        // Хвост сегмента больше не показываем; окончательный проход его заменит.
        self.push_text(UpdateInfo {
            kind: UpdateKind::Stream,
            decode_ms: 0,
            newest_word_end: None,
        });
        // Закрываем поток в движке: состояние сегмента там больше не нужно.
        self.out.push(Out::StreamClose {
            generation: s.generation,
        });
        self.dispatch();
        self.take()
    }

    fn count_stale(&mut self) {
        self.stats.stale += 1;
        self.stats.stale_stream_events += 1;
    }

    fn take(&mut self) -> Vec<Out> {
        std::mem::take(&mut self.out)
    }

    /// Поколение открытого сегмента: поток и окончательное задание несут его же.
    fn generation(&self) -> u64 {
        self.seg + 1
    }

    fn decode_from(&self) -> u64 {
        if self.seg_forced {
            self.seg_start.saturating_sub(self.p.overlap).max(self.base)
        } else {
            self.seg_start
        }
    }

    fn make_job(&mut self, kind: JobKind, from: u64, to: u64) -> Job {
        let id = self.next_job;
        self.next_job += 1;
        let lo = (from.max(self.base) - self.base) as usize;
        let hi = ((to - self.base) as usize).min(self.audio.len());
        Job {
            id,
            segment: self.seg,
            generation: self.generation(),
            kind,
            start: from,
            end: to,
            drop_ms: ((self.seg_start.saturating_sub(from)) * 1000 / RATE) as i64,
            pcm: self.audio[lo..hi].to_vec(),
        }
    }

    /// Поток открывается вместе с речью: с того же звука, что возьмёт окончательное
    /// задание, — с начала сегмента или с перекрытия после принудительного разреза.
    fn open_stream(&mut self) {
        if !self.tentative_enabled || self.stream.is_some() || self.finishing {
            return;
        }
        let from = self.decode_from();
        let generation = self.generation();
        self.stream = Some(Stream {
            generation,
            id: None,
            start: from,
            drop_ms: ((self.seg_start.saturating_sub(from)) * 1000 / RATE) as i64,
            fed: from.max(self.base),
            inflight: false,
        });
        self.out.push(Out::StreamOpen { generation, from });
    }

    /// Один шаг потока: не больше [`MAX_STREAM_FEED`] и только после прошлого ответа.
    fn pump_stream(&mut self) {
        let Some(s) = &mut self.stream else {
            return;
        };
        if s.id.is_none() || s.inflight {
            return;
        }
        let from = s.fed.max(self.base);
        if self.total <= from {
            return;
        }
        let end = self.total.min(from + MAX_STREAM_FEED);
        let lo = (from - self.base) as usize;
        let hi = (end - self.base) as usize;
        let pcm = self.audio[lo..hi].to_vec();
        s.fed = end;
        s.inflight = true;
        let generation = s.generation;
        let lag_ms = ((self.total - from) * 1000 / RATE) as u32;
        self.stats.stream_lag_max_ms = self.stats.stream_lag_max_ms.max(lag_ms);
        self.out.push(Out::StreamFeed { generation, pcm });
    }

    fn scan_frames(&mut self) {
        while self.scan < self.probs.len() {
            let i = self.scan;
            self.scan += 1;
            let fs = i as u64 * self.frame;
            let fe = fs + self.frame;
            if fe <= self.seg_start {
                continue;
            }
            let p = self.probs[i];
            if !self.speech {
                if p >= self.p.threshold {
                    self.speech = true;
                    self.seg_start = self.seg_start.max(fs.saturating_sub(self.p.preroll));
                    self.silence_from = None;
                    self.open_stream();
                } else {
                    let start = fe.saturating_sub(self.p.preroll);
                    if start > self.seg_start {
                        self.seg_start = start;
                        self.seg_forced = false;
                        self.trim();
                    }
                }
                continue;
            }
            if p >= self.p.threshold {
                self.silence_from = None;
            } else if p < self.p.neg_threshold {
                let s = *self.silence_from.get_or_insert(fs);
                if fe - s >= self.p.pause {
                    self.cut(s + self.p.pause / 2, false);
                    continue;
                }
            }
            if fe - self.seg_start >= self.p.max_segment {
                let c = self.forced_point(i);
                self.cut(c, true);
            }
        }
    }

    /// Середина кадра с наименьшей вероятностью речи в последних `forced_window`.
    fn forced_point(&self, last: usize) -> u64 {
        let end = (last as u64 + 1) * self.frame;
        let from = end
            .saturating_sub(self.p.forced_window)
            .max(self.seg_start + 1);
        let first = from.div_ceil(self.frame) as usize;
        let mut best = last;
        for i in first..=last {
            if self.probs[i] < self.probs[best] {
                best = i;
            }
        }
        best as u64 * self.frame + self.frame / 2
    }

    fn cut(&mut self, c: u64, forced: bool) {
        let c = c.min(self.total);
        let from = self.decode_from();
        if let Some(s) = self.stream.take() {
            // Хвост закрытого сегмента остаётся на экране, пока не придёт окончательное.
            self.held_tent
                .insert(self.seg, std::mem::take(&mut self.open_text));
            self.out.push(Out::StreamClose {
                generation: s.generation,
            });
        }
        let job = self.make_job(JobKind::Commit, from, c);
        self.queue.push_back(job);
        self.stats.segments += 1;
        if forced {
            self.stats.forced_cuts += 1;
        }
        self.seg += 1;
        self.seg_start = c;
        self.seg_forced = forced;
        self.speech = false;
        self.silence_from = None;
        self.scan = (c / self.frame) as usize;
        self.trim();
    }

    fn trim(&mut self) {
        let keep = self.decode_from().min(self.total);
        if keep > self.base {
            self.audio.drain(..(keep - self.base) as usize);
            self.base = keep;
        }
    }

    fn dispatch(&mut self) {
        if self.final_sent {
            return;
        }
        // Окончательное задание идёт первым: поток ждёт своего ответа и не копит шаги.
        if self.busy.is_none()
            && let Some(job) = self.queue.pop_front()
        {
            let out = self.start(job);
            self.out.push(out);
        }
        if !self.finishing {
            self.pump_stream();
        }
        if self.finishing && self.busy.is_none() && self.queue.is_empty() {
            self.final_sent = true;
            self.out.push(Out::Final(self.committed.clone()));
        }
    }

    fn start(&mut self, job: Job) -> Out {
        self.busy = Some(InFlight {
            id: job.id,
            segment: job.segment,
            kind: job.kind,
            start: job.start,
            drop_ms: job.drop_ms,
        });
        Out::Decode(job)
    }

    /// Шаг потока: обновление сливается с соседними до одного на 100 мс звука.
    fn merge_text(&mut self, info: UpdateInfo) {
        if self.total < self.text_gate {
            self.pending_info = Some(info);
            return;
        }
        self.push_text(info);
        self.text_gate = self.total + STREAM_MERGE;
    }

    /// Окончательное обновление показываем сразу: оно и так редкое.
    fn push_text(&mut self, info: UpdateInfo) {
        self.pending_info = None;
        let mut tentative = String::new();
        for t in self.held_tent.values() {
            append_text(&mut tentative, t);
        }
        append_text(&mut tentative, &self.open_text);
        if self.last_emitted.0 == self.committed && self.last_emitted.1 == tentative {
            return;
        }
        self.last_emitted = (self.committed.clone(), tentative.clone());
        self.out.push(Out::Text(Update {
            committed: self.committed.clone(),
            tentative,
            info,
        }));
    }

    fn flush_pending(&mut self) {
        if self.pending_info.is_some()
            && self.total >= self.text_gate
            && let Some(info) = self.pending_info.take()
        {
            self.push_text(info);
        }
    }
}

/// Текст результата без слов из перекрытия и конец последнего оставшегося слова (мс от начала задания).
fn kept_text(d: &Decoded, drop_ms: i64) -> (String, Option<i64>) {
    if drop_ms <= 0 || d.words.is_empty() {
        let newest = d.words.iter().map(|w| w.t1_ms).max();
        return (d.text.trim().to_owned(), newest);
    }
    stream_text(&d.words, drop_ms)
}

/// То же правило для слов потока: слова из перекрытия отбрасываются по середине.
fn stream_text(words: &[Word], drop_ms: i64) -> (String, Option<i64>) {
    let mut text = String::new();
    let mut newest = None;
    for w in words
        .iter()
        .filter(|w| drop_ms <= 0 || (w.t0_ms + w.t1_ms) / 2 >= drop_ms)
    {
        append_text(&mut text, &w.text);
        newest = Some(newest.map_or(w.t1_ms, |n: i64| n.max(w.t1_ms)));
    }
    (text, newest)
}

fn append_text(to: &mut String, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !to.is_empty() {
        to.push(' ');
    }
    to.push_str(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: u64 = 512;
    const MS: u64 = RATE / 1000;

    fn params() -> Params {
        Params::from_config(&LiveConfig::default())
    }

    /// Ложный VAD: речь в заданных интервалах (мс), вероятность 0.9, иначе 0.05.
    struct Script {
        speech: Vec<(u64, u64)>,
        dips: Vec<(u64, f32)>,
    }

    impl Script {
        fn prob(&self, frame: usize) -> f32 {
            let mid_ms = (frame as u64 * FRAME + FRAME / 2) / MS;
            for (at, p) in &self.dips {
                if mid_ms / 32 == at / 32 {
                    return *p;
                }
            }
            if self.speech.iter().any(|(a, b)| mid_ms >= *a && mid_ms < *b) {
                0.9
            } else {
                0.05
            }
        }
    }

    /// Слово «настоящего» движка на абсолютной сетке времени клипа.
    #[derive(Clone)]
    struct AbsWord {
        start_ms: u64,
        end_ms: u64,
        text: String,
    }

    /// Сетка слов каждые 400 мс по 200 мс, как у прежнего ложного движка.
    fn grid(up_to_ms: u64) -> Vec<AbsWord> {
        let mut words = Vec::new();
        let mut t = 0;
        while t + 200 <= up_to_ms {
            words.push(AbsWord {
                start_ms: t,
                end_ms: t + 200,
                text: format!("w{t}"),
            });
            t += 400;
        }
        words
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Trace {
        Open(u64),
        Feed(u64),
        Close(u64),
        Decode(JobKind),
    }

    /// Работа «движка» в порядке запросов: один рабочий поток на всё.
    enum Pending {
        Opened {
            generation: u64,
            from: u64,
        },
        /// Слова считаются в момент запроса, как в настоящем движке.
        Streamed {
            generation: u64,
            words: Vec<Word>,
        },
        Decode(Job),
    }

    /// Выполненное задание: звук в проверках не нужен.
    #[derive(Debug, Clone, Copy)]
    struct DoneJob {
        kind: JobKind,
        start: u64,
        drop_ms: i64,
    }

    struct FakeStream {
        start: u64,
        fed: u64,
    }

    struct Harness {
        live: Live,
        script: Script,
        words: Vec<AbsWord>,
        /// Задержка выдачи слова потоком, мс: слово видно, когда поток получил его конец и задержку.
        delay_ms: u64,
        loud: bool,
        pending: VecDeque<Pending>,
        streams: BTreeMap<u64, FakeStream>,
        by_gen: BTreeMap<u64, u64>,
        next_stream_id: u64,
        done: Vec<DoneJob>,
        texts: Vec<Update>,
        finals: Vec<String>,
        trace: Vec<Trace>,
    }

    impl Harness {
        fn new(script: Script) -> Harness {
            Harness::with_words(script, grid(300_000), 0)
        }

        fn with_words(script: Script, words: Vec<AbsWord>, delay_ms: u64) -> Harness {
            Harness {
                live: Live::new(params(), FRAME),
                script,
                words,
                delay_ms,
                loud: false,
                pending: VecDeque::new(),
                streams: BTreeMap::new(),
                by_gen: BTreeMap::new(),
                next_stream_id: 1,
                done: Vec::new(),
                texts: Vec::new(),
                finals: Vec::new(),
                trace: Vec::new(),
            }
        }

        fn chunk(&self) -> Vec<i16> {
            vec![if self.loud { 5000 } else { 0 }; 1600]
        }

        fn take(&mut self, out: Vec<Out>) {
            for o in out {
                match o {
                    Out::StreamOpen { generation, from } => {
                        self.trace.push(Trace::Open(generation));
                        self.pending.push_back(Pending::Opened { generation, from });
                    }
                    Out::StreamFeed { generation, pcm } => {
                        self.trace.push(Trace::Feed(pcm.len() as u64));
                        let id = *self.by_gen.get(&generation).expect("поток открыт");
                        let st = self.streams.get_mut(&id).expect("поток жив");
                        st.fed += pcm.len() as u64;
                        let words = self.stream_words(id);
                        self.pending
                            .push_back(Pending::Streamed { generation, words });
                    }
                    Out::StreamClose { generation } => {
                        self.trace.push(Trace::Close(generation));
                        if let Some(id) = self.by_gen.remove(&generation) {
                            self.streams.remove(&id);
                        }
                    }
                    Out::Decode(job) => {
                        self.trace.push(Trace::Decode(job.kind));
                        self.pending.push_back(Pending::Decode(job));
                    }
                    Out::Text(u) => self.texts.push(u),
                    Out::Final(t) => self.finals.push(t),
                }
            }
        }

        /// Выполняет самый старый запрос движка; возвращает задание, если это распознавание.
        fn step(&mut self) -> Option<Job> {
            let p = self.pending.pop_front()?;
            match p {
                Pending::Opened { generation, from } => {
                    let id = self.next_stream_id;
                    self.next_stream_id += 1;
                    self.streams.insert(
                        id,
                        FakeStream {
                            start: from,
                            fed: 0,
                        },
                    );
                    self.by_gen.insert(generation, id);
                    let out = self.live.on_stream_opened(generation, id);
                    self.take(out);
                    None
                }
                Pending::Streamed { generation, words } => {
                    let out = self.live.on_streamed(generation, words);
                    self.take(out);
                    None
                }
                Pending::Decode(job) => {
                    let d = self.fake_decode(&job);
                    let out = self.live.on_decoded(job.id, Ok(d)).unwrap();
                    self.take(out);
                    self.done.push(DoneJob {
                        kind: job.kind,
                        start: job.start,
                        drop_ms: job.drop_ms,
                    });
                    Some(job)
                }
            }
        }

        fn drain(&mut self) {
            while !self.pending.is_empty() {
                self.step();
            }
        }

        /// Все слова потока с его начала: только дописывается.
        fn stream_words(&self, id: u64) -> Vec<Word> {
            let Some(st) = self.streams.get(&id) else {
                return Vec::new();
            };
            let start_ms = st.start * 1000 / RATE;
            let fed_ms = (st.start + st.fed) * 1000 / RATE;
            self.words
                .iter()
                .filter(|w| w.start_ms >= start_ms && w.end_ms + self.delay_ms <= fed_ms)
                .map(|w| Word {
                    t0_ms: w.start_ms as i64 - start_ms as i64,
                    t1_ms: w.end_ms as i64 - start_ms as i64,
                    text: w.text.clone(),
                })
                .collect()
        }

        fn fake_decode(&self, job: &Job) -> Decoded {
            let start = job.start * 1000 / RATE;
            let end = job.end * 1000 / RATE;
            let words: Vec<Word> = self
                .words
                .iter()
                .filter(|w| w.start_ms >= start && w.end_ms <= end)
                .map(|w| Word {
                    t0_ms: w.start_ms as i64 - start as i64,
                    t1_ms: w.end_ms as i64 - start as i64,
                    text: w.text.clone(),
                })
                .collect();
            Decoded {
                text: words
                    .iter()
                    .map(|w| w.text.clone())
                    .collect::<Vec<_>>()
                    .join(" "),
                words,
                decode_ms: 7,
            }
        }

        /// Подаёт звук и VAD кусками по 100 мс до `ms`, но движок не двигает.
        fn pump_to(&mut self, ms: u64) {
            while self.live.total() < ms * MS {
                let chunk = self.chunk();
                let out = self.live.push_audio(&chunk);
                self.take(out);
                let frames = (self.live.total() / FRAME) as usize;
                let have = self.live.vad_frames();
                let probs: Vec<f32> = (have..frames).map(|i| self.script.prob(i)).collect();
                let out = self.live.on_vad(&probs);
                self.take(out);
            }
        }

        /// То же, но после каждого куска звука движок успевает ответить.
        fn feed_to(&mut self, ms: u64) {
            let mut at = 0;
            while at < ms {
                at += 100;
                self.pump_to(at);
                self.drain();
            }
        }

        fn feeds(&self) -> Vec<u64> {
            self.trace
                .iter()
                .filter_map(|t| match t {
                    Trace::Feed(n) => Some(*n),
                    _ => None,
                })
                .collect()
        }

        fn pending_job(&self) -> Option<&Job> {
            self.pending.iter().find_map(|p| match p {
                Pending::Decode(job) => Some(job),
                _ => None,
            })
        }

        fn last_text(&self) -> &Update {
            self.texts.last().expect("ни одного обновления текста")
        }
    }

    #[test]
    fn cut_at_pause_commits_segment_and_keeps_the_rest() {
        let mut h = Harness::new(Script {
            speech: vec![(1000, 3000), (4000, 5000)],
            dips: vec![],
        });
        h.live.set_tentative(false);
        h.pump_to(3400);
        assert!(h.pending_job().is_none(), "пауза короче 500 мс не режет");
        h.pump_to(3700);
        assert_eq!(h.pending_job().map(|j| j.kind), Some(JobKind::Commit));
        let first = h.step().unwrap();
        // Начало речи по границе кадра VAD (32 мс) минус 200 мс.
        assert!(
            first.start >= 760 * MS && first.start <= 800 * MS,
            "{first:?}"
        );
        assert!(first.end > 3000 * MS && first.end < 3500 * MS, "{first:?}");
        h.pump_to(6000);
        let second = h.step().unwrap();
        assert_eq!(second.kind, JobKind::Commit);
        assert!(second.start >= first.end, "сегменты не пересекаются");
        assert!(second.start >= 3760 * MS && second.start <= 3800 * MS);
        assert_eq!(second.drop_ms, 0);
        h.drain();
        let out = h.live.finish();
        h.take(out);
        h.drain();
        assert_eq!(h.finals.len(), 1);
        let words: Vec<&str> = h.finals[0].split(' ').collect();
        assert!(
            words.contains(&"w800") && words.contains(&"w4000"),
            "{words:?}"
        );
    }

    #[test]
    fn forced_cut_at_max_segment_overlaps_and_drops_repeated_words() {
        let mut h = Harness::new(Script {
            speech: vec![(0, 30_000)],
            dips: vec![(17_000, 0.4)],
        });
        h.live.set_tentative(false);
        h.pump_to(19_900);
        assert!(h.pending_job().is_none());
        h.pump_to(20_100);
        assert_eq!(h.pending_job().map(|j| j.kind), Some(JobKind::Commit));
        let cut = h.pending_job().unwrap().end;
        assert!(
            cut / MS >= 16_990 && cut / MS <= 17_040,
            "разрез у самого тихого кадра, а не на 20 с: {}",
            cut / MS
        );
        h.drain();
        h.feed_to(30_000);
        let out = h.live.finish();
        h.take(out);
        h.drain();
        let last = h.done.last().unwrap();
        assert_eq!(last.kind, JobKind::Final);
        assert_eq!(last.start, cut - params().overlap, "перекрытие 300 мс");
        assert_eq!(last.drop_ms, 300);
        let text = &h.finals[0];
        let words: Vec<&str> = text.split(' ').collect();
        let mut unique = words.clone();
        unique.dedup();
        assert_eq!(words, unique, "слова на стыке не повторяются: {text}");
        assert!(text.contains("w16800") && text.contains("w17200"), "{text}");
        assert_eq!(h.live.stats().forced_cuts, 1);
    }

    #[test]
    fn tentative_grows_from_segment_stream() {
        let mut h = Harness::new(Script {
            speech: vec![(1000, 6000)],
            dips: vec![],
        });
        h.feed_to(2000);
        let first = h.last_text().tentative.clone();
        assert!(!first.is_empty(), "{:?}", h.texts);
        h.feed_to(3200);
        let second = h.last_text().tentative.clone();
        assert!(
            second.starts_with(&first) && second.len() > first.len(),
            "хвост только дописывается: {first:?} → {second:?}"
        );
        assert!(h.done.is_empty(), "хвост не распознаётся полным проходом");
        assert!(h.feeds().iter().all(|n| *n <= MAX_STREAM_FEED));
        assert!(h.last_text().committed.is_empty());
    }

    #[test]
    fn word_emitted_after_cut_is_not_duplicated() {
        // Поток отстаёт на 400 мс: последнее слово сегмента он ещё не выдал,
        // когда сегмент закрылся, и оно приходит только в окончательном тексте.
        let mut h = Harness::with_words(
            Script {
                speech: vec![(0, 2000), (2600, 5000)],
                dips: vec![],
            },
            grid(10_000),
            400,
        );
        h.feed_to(5000);
        let out = h.live.finish();
        h.take(out);
        h.drain();
        let text = &h.finals[0];
        let words: Vec<&str> = text.split(' ').collect();
        let mut unique = words.clone();
        unique.dedup();
        assert_eq!(words, unique, "ни одного повтора: {text}");
        assert_eq!(words.len(), 13, "все слова звука ровно по разу: {text}");
    }

    #[test]
    fn multi_piece_word_spanning_forced_cut_appears_once() {
        // Длинное слово пересекает принудительный разрез: первый проход его не
        // вмещает, второй берёт с перекрытием и оставляет по правилу середины.
        let mut words = grid(22_000);
        words.retain(|w| w.start_ms != 16_800 && w.start_ms != 17_200);
        words.push(AbsWord {
            start_ms: 16_800,
            end_ms: 17_400,
            text: "длинное".into(),
        });
        words.sort_by_key(|w| w.start_ms);
        let mut h = Harness::with_words(
            Script {
                speech: vec![(0, 22_000)],
                dips: vec![(17_000, 0.4)],
            },
            words,
            0,
        );
        h.feed_to(21_000);
        let out = h.live.finish();
        h.take(out);
        h.drain();
        let text = &h.finals[0];
        assert_eq!(
            text.split(' ').filter(|w| *w == "длинное").count(),
            1,
            "{text}"
        );
        assert_eq!(h.live.stats().forced_cuts, 1);
    }

    #[test]
    fn commit_before_stream_catches_up_replaces_tentative() {
        let mut h = Harness::with_words(
            Script {
                speech: vec![(0, 2000), (3000, 6000)],
                dips: vec![],
            },
            grid(10_000),
            400,
        );
        h.pump_to(1000);
        h.drain();
        assert!(!h.last_text().tentative.is_empty());
        h.pump_to(2700);
        // Доставляем шаги потока, пока окончательное не станет первым.
        while h
            .pending
            .front()
            .is_some_and(|p| !matches!(p, Pending::Decode(_)))
        {
            h.step();
        }
        assert!(matches!(h.pending.front(), Some(Pending::Decode(_))));
        let mid = h.last_text().clone();
        assert!(mid.committed.is_empty(), "{mid:?}");
        assert!(!mid.tentative.is_empty(), "хвост закрытого сегмента виден");
        let commit = h.step().unwrap();
        assert_eq!(commit.kind, JobKind::Commit);
        let after = h.last_text().clone();
        assert!(after.committed.contains("w1600"), "{after:?}");
        assert!(after.tentative.is_empty(), "хвост заменён окончательным");
    }

    #[test]
    fn late_event_of_old_generation_is_discarded() {
        let mut h = Harness::new(Script {
            speech: vec![(0, 2000), (2600, 5000)],
            dips: vec![],
        });
        h.feed_to(3500);
        let before = h.last_text().clone();
        let stale = h.live.stats().stale_stream_events;
        let late = vec![Word {
            t0_ms: 0,
            t1_ms: 500,
            text: "лишнее".into(),
        }];
        let out = h.live.on_streamed(1, late);
        assert!(
            out.iter().all(|o| !matches!(o, Out::Text(_))),
            "позднее событие не меняет текст"
        );
        assert_eq!(h.live.stats().stale_stream_events, stale + 1);
        assert_eq!(h.last_text(), &before);
    }

    #[test]
    fn backlog_is_fed_in_bounded_requests_with_commit_between() {
        let mut h = Harness::new(Script {
            speech: vec![(0, 12_000)],
            dips: vec![],
        });
        // Движок ещё ничего не видел: звук копится.
        h.pump_to(10_000);
        assert!(h.feeds().is_empty(), "пока поток не открыт, шагов нет");
        h.drain();
        let feeds = h.feeds();
        assert_eq!(feeds.len(), 10, "{feeds:?}");
        assert!(feeds.iter().all(|n| *n <= MAX_STREAM_FEED), "{feeds:?}");
        assert!(
            feeds.contains(&MAX_STREAM_FEED),
            "хвост ушёл кусками: {feeds:?}"
        );

        // Разрез приходит, пока шаг потока в полёте: новый шаг не уходит,
        // пока не выполнено окончательное задание.
        h.pump_to(12_600);
        let cut_at = h
            .trace
            .iter()
            .position(|t| *t == Trace::Decode(JobKind::Commit))
            .expect("окончательное задание");
        assert!(
            !h.trace[cut_at + 1..]
                .iter()
                .any(|t| matches!(t, Trace::Feed(_))),
            "после окончательного задания новых шагов нет: {:?}",
            h.trace
        );
        h.drain();
        assert!(h.finals.is_empty());
    }

    #[test]
    fn finish_discards_queued_stream_work() {
        let mut h = Harness::new(Script {
            speech: vec![(0, 6000)],
            dips: vec![],
        });
        h.pump_to(1000);
        h.step();
        assert!(
            h.pending
                .iter()
                .any(|p| matches!(p, Pending::Streamed { .. }))
        );
        h.pump_to(6000);
        let feeds_before = h.feeds().len();
        let out = h.live.finish();
        h.take(out);
        assert_eq!(h.feeds().len(), feeds_before, "после finish шагов нет");
        h.drain();
        assert_eq!(h.finals.len(), 1);
        let words: Vec<&str> = h.finals[0].split(' ').collect();
        assert_eq!(words.len(), 15, "весь звук в итоге: {}", h.finals[0]);
    }

    #[test]
    fn finish_flushes_open_segment_to_the_last_sample() {
        let mut h = Harness::new(Script {
            speech: vec![(500, 4000)],
            dips: vec![],
        });
        h.live.set_tentative(false);
        h.feed_to(4000);
        assert!(h.pending_job().is_none());
        let out = h.live.finish();
        h.take(out);
        assert_eq!(h.pending_job().map(|j| j.kind), Some(JobKind::Final));
        assert_eq!(h.pending_job().unwrap().end, 4000 * MS);
        assert!(h.finals.is_empty());
        h.drain();
        assert_eq!(h.finals.len(), 1);
        assert!(h.finals[0].ends_with("w3600"), "{}", h.finals[0]);
        assert!(
            h.live.push_audio(&[0; 1600]).is_empty(),
            "после finish звук не принимается"
        );
    }

    #[test]
    fn finish_without_speech_is_empty_final() {
        let mut h = Harness::new(Script {
            speech: vec![],
            dips: vec![],
        });
        h.feed_to(3000);
        assert!(h.live.retained_from() > 2000 * MS, "тишина не копится");
        let out = h.live.finish();
        h.take(out);
        h.drain();
        assert!(h.done.is_empty());
        assert_eq!(h.finals, vec![String::new()]);
    }

    #[test]
    fn finish_waits_for_queued_commits_in_order() {
        let mut h = Harness::new(Script {
            speech: vec![(0, 1000), (1700, 2500)],
            dips: vec![],
        });
        h.live.set_tentative(false);
        h.pump_to(2500);
        let out = h.live.finish();
        h.take(out);
        assert_eq!(h.pending_job().map(|j| j.kind), Some(JobKind::Commit));
        h.step();
        assert_eq!(h.pending_job().map(|j| j.kind), Some(JobKind::Final));
        h.step();
        h.drain();
        assert_eq!(h.finals.len(), 1);
        assert!(h.finals[0].starts_with("w0"));
        assert!(h.finals[0].contains("w1600"));
    }

    #[test]
    fn cpu_mode_commits_only() {
        let mut h = Harness::new(Script {
            speech: vec![(0, 3000), (4000, 9000)],
            dips: vec![],
        });
        h.live.set_tentative(false);
        h.feed_to(10_000);
        h.drain();
        assert_eq!(h.live.stats().tentatives, 0);
        assert_eq!(h.live.stats().commits, 2);
        assert!(h.texts.iter().all(|t| t.tentative.is_empty()));
        assert!(
            !h.trace.iter().any(|t| matches!(t, Trace::Open(_))),
            "в режиме CPU потока нет: {:?}",
            h.trace
        );
    }

    #[test]
    fn three_minutes_continuous_speech() {
        let mut h = Harness::new(Script {
            speech: vec![(0, 180_000)],
            dips: vec![],
        });
        h.loud = true;
        h.feed_to(180_000);
        let out = h.live.finish();
        h.take(out);
        h.drain();
        assert_eq!(h.live.stats().forced_cuts, 9, "разрез каждые 20 с");
        assert_eq!(h.finals.len(), 1);
        let words: Vec<&str> = h.finals[0].split(' ').collect();
        let expected = grid(180_000).len();
        assert_eq!(words.len(), expected, "ни слова не потеряно и не повторено");
        let mut unique = words.clone();
        unique.dedup();
        assert_eq!(words, unique, "слово не повторяется на стыке");
        assert!(
            h.live.total() - h.live.retained_from() < 30 * RATE,
            "звук не копится: {} отсчётов",
            h.live.total() - h.live.retained_from()
        );
        assert!(h.live.retained_from() > 0);
    }

    #[test]
    fn decode_failure_is_an_error() {
        let mut h = Harness::new(Script {
            speech: vec![(0, 3000)],
            dips: vec![],
        });
        h.live.set_tentative(false);
        h.pump_to(3600);
        let job = h.pending.pop_front().and_then(|p| match p {
            Pending::Decode(job) => Some(job),
            _ => None,
        });
        let job = job.expect("окончательное задание");
        assert_eq!(
            h.live
                .on_decoded(job.id, Err(DecodeFailed("failed")))
                .unwrap_err(),
            DecodeFailed("failed")
        );
    }

    #[test]
    fn debug_output_has_no_text() {
        let d = Decoded {
            text: "секрет".into(),
            words: vec![],
            decode_ms: 1,
        };
        assert!(!format!("{d:?}").contains("секрет"));
        let u = Update {
            committed: "секрет".into(),
            tentative: "тайна".into(),
            info: UpdateInfo {
                kind: UpdateKind::Commit,
                decode_ms: 1,
                newest_word_end: None,
            },
        };
        let s = format!("{u:?}");
        assert!(!s.contains("секрет") && !s.contains("тайна"));
        assert!(!format!("{:?}", Out::Final("секрет".into())).contains("секрет"));
        assert!(
            !format!(
                "{:?}",
                Out::StreamFeed {
                    generation: 1,
                    pcm: vec![7; 10]
                }
            )
            .contains('7')
        );
    }
}
