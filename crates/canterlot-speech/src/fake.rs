//! Ложный движок для тестов (скрытый флаг `--fake-engine`): VAD по энергии, текст —
//! длительность звука. Настройка строкой вида
//! `load=200,decode=50,stall,cpu,fail_load,exit_on_feed=2,stream_delay=400`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::engine::{Asr, LoadResult, Loaded, Loader, Mode, Streamer, Vad};
use crate::live::{Decoded, Word};

pub const FRAME: usize = 512;
/// Шаг ложного потока: 320 мс, как у настоящего движка.
pub const STREAM_STEP: usize = 5_120;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FakeSpec {
    pub load_ms: u64,
    pub decode_ms: u64,
    /// Распознавание висит и не слушает отмену (нативный прогон, который не вернулся).
    pub stall: bool,
    pub cpu: bool,
    /// Включить ложный поток и на CPU: настоящий int8-пакет имеет живой хвост.
    pub cpu_stream: bool,
    pub fail_load: bool,
    pub fail_decode: bool,
    /// Обработчик atexit, который роняет процесс, как деструкторы ggml-cuda после
    /// остановки рантайма CUDA: выход движка обязан их не запускать.
    pub atexit_abort: bool,
    /// Выйти из процесса на N-м поданном звуке: так проверяется смерть движка.
    pub exit_on_feed: Option<u64>,
    /// Задержка ложного потока перед ответом на шаг, мс.
    pub stream_delay_ms: u64,
    /// Номер шага ложного потока, на котором он отвечает ошибкой.
    pub stream_fail_at: Option<u64>,
    /// Задержка подтверждения открытия потока, мс: проверяется отмена
    /// с ещё не подтверждённым потоком.
    pub stream_open_delay_ms: u64,
    /// Загрузка висит и не возвращается: проверяется срок общей загрузки.
    pub hang_load: bool,
}

impl FakeSpec {
    pub fn parse(s: &str) -> Result<FakeSpec, String> {
        let mut spec = FakeSpec::default();
        for part in s.split(',').filter(|p| !p.is_empty()) {
            match part.split_once('=') {
                Some(("load", v)) => spec.load_ms = v.parse().map_err(|_| part.to_owned())?,
                Some(("decode", v)) => spec.decode_ms = v.parse().map_err(|_| part.to_owned())?,
                Some(("exit_on_feed", v)) => {
                    spec.exit_on_feed = Some(v.parse().map_err(|_| part.to_owned())?)
                }
                Some(("stream_delay", v)) => {
                    spec.stream_delay_ms = v.parse().map_err(|_| part.to_owned())?
                }
                Some(("stream_fail_at", v)) => {
                    spec.stream_fail_at = Some(v.parse().map_err(|_| part.to_owned())?)
                }
                Some(("stream_open_delay", v)) => {
                    spec.stream_open_delay_ms = v.parse().map_err(|_| part.to_owned())?
                }
                None if part == "stall" => spec.stall = true,
                None if part == "cpu" => spec.cpu = true,
                None if part == "cpu_stream" => spec.cpu_stream = true,
                None if part == "fail_load" => spec.fail_load = true,
                None if part == "hang_load" => spec.hang_load = true,
                None if part == "fail_decode" => spec.fail_decode = true,
                None if part == "atexit_abort" => spec.atexit_abort = true,
                _ => return Err(format!("неизвестная настройка ложного движка: {part}")),
            }
        }
        Ok(spec)
    }
}

pub struct FakeLoader(pub FakeSpec);

impl Loader for FakeLoader {
    fn load(self: Box<Self>) -> LoadResult {
        let spec = self.0;
        if spec.hang_load {
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        std::thread::sleep(Duration::from_millis(spec.load_ms));
        if spec.fail_load {
            return Err("load_failed".into());
        }
        if spec.atexit_abort {
            // SAFETY: регистрация обработчика без состояния.
            unsafe { libc::atexit(abort_at_exit) };
        }
        let loaded = Loaded {
            mode: if spec.cpu { Mode::Cpu } else { Mode::Gpu },
            stream_available: !spec.cpu || spec.cpu_stream,
            load_ms: spec.load_ms as u32,
            hash_ms: 0,
            vad_frame: FRAME as u32,
            gpu_error: None,
            parse_ms: 0,
            sessions_ms: 0,
            warmup_ms: 0,
            cache: None,
            vram_mib: None,
        };
        let stream = if spec.cpu && !spec.cpu_stream {
            None
        } else {
            Some(Box::new(FakeStream::new(spec.clone())) as Box<dyn Streamer>)
        };
        Ok((
            loaded,
            Box::new(EnergyVad {
                exit_on_feed: spec.exit_on_feed,
                ..EnergyVad::default()
            }),
            Box::new(FakeAsr {
                spec,
                cancel: Arc::new(AtomicBool::new(false)),
            }),
            stream,
        ))
    }
}

extern "C" fn abort_at_exit() {
    std::process::abort();
}

/// Кадр — речь, если средняя амплитуда больше 1000.
#[derive(Default)]
pub struct EnergyVad {
    rest: Vec<i16>,
    feeds: u64,
    exit_on_feed: Option<u64>,
}

impl Vad for EnergyVad {
    fn reset(&mut self) {
        self.rest.clear();
    }
    fn feed(&mut self, pcm: &[i16]) -> Result<Vec<f32>, &'static str> {
        self.feeds += 1;
        if self.exit_on_feed == Some(self.feeds) {
            // Смерть движка посреди диктовки: надзиратель должен увидеть
            // закрытый stdout, а не зависший запрос.
            std::process::exit(1);
        }
        self.rest.extend_from_slice(pcm);
        let whole = self.rest.len() / FRAME * FRAME;
        let probs = self.rest[..whole]
            .chunks(FRAME)
            .map(|f| {
                let mean = f.iter().map(|s| (*s as i64).abs()).sum::<i64>() / FRAME as i64;
                if mean > 1000 { 0.9 } else { 0.05 }
            })
            .collect();
        self.rest.drain(..whole);
        Ok(probs)
    }
    fn flush(&mut self) -> Result<Vec<f32>, &'static str> {
        if self.rest.is_empty() {
            return Ok(Vec::new());
        }
        let missing = FRAME - self.rest.len();
        self.feed(&vec![0; missing])
    }
}

struct FakeAsr {
    spec: FakeSpec,
    cancel: Arc<AtomicBool>,
}

impl Asr for FakeAsr {
    fn canceller(&self) -> Arc<dyn Fn() + Send + Sync> {
        let flag = self.cancel.clone();
        Arc::new(move || flag.store(true, Ordering::SeqCst))
    }

    fn reset_cancel(&mut self) {
        self.cancel.store(false, Ordering::SeqCst);
    }

    fn decode(&mut self, pcm: &[i16]) -> Result<Decoded, &'static str> {
        let started = Instant::now();
        if self.spec.stall {
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        while started.elapsed() < Duration::from_millis(self.spec.decode_ms) {
            if self.cancel.load(Ordering::SeqCst) {
                return Err("aborted");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.spec.fail_decode {
            return Err("failed");
        }
        let ms = (pcm.len() / 16) as i64;
        let text = format!("s{ms}");
        Ok(Decoded {
            words: vec![Word {
                t0_ms: 0,
                t1_ms: ms,
                text: text.clone(),
            }],
            text,
            decode_ms: started.elapsed().as_millis() as u32,
        })
    }
}

/// Ложный поток: одно слово на каждый громкий шаг 320 мс, с задержкой ответа.
struct FakeStream {
    spec: FakeSpec,
    next_id: u64,
    streams: BTreeMap<u64, FakeState>,
}

struct FakeState {
    /// Поколение сегмента: ложному потоку оно не нужно, но протокол его несёт.
    _generation: u64,
    rest: Vec<i16>,
    words: Vec<Word>,
    steps: u64,
    feeds: u64,
}

impl FakeStream {
    fn new(spec: FakeSpec) -> FakeStream {
        FakeStream {
            spec,
            next_id: 1,
            streams: BTreeMap::new(),
        }
    }
}

impl Streamer for FakeStream {
    fn open(&mut self, generation: u64) -> u64 {
        eprintln!("transcribe: fake_stream_opening");
        if self.spec.stream_open_delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(self.spec.stream_open_delay_ms));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.streams.insert(
            id,
            FakeState {
                _generation: generation,
                rest: Vec::new(),
                words: Vec::new(),
                steps: 0,
                feeds: 0,
            },
        );
        eprintln!(
            "transcribe: fake_stream_opened id={id} open={}",
            self.streams.len()
        );
        id
    }

    fn feed(&mut self, id: u64, pcm: &[i16]) -> Result<Vec<Word>, &'static str> {
        let delay = self.spec.stream_delay_ms;
        let fail_at = self.spec.stream_fail_at;
        let state = self.streams.get_mut(&id).ok_or("stream_unknown")?;
        state.feeds += 1;
        if fail_at == Some(state.feeds) {
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
            return Err("stream_failed");
        }
        state.rest.extend_from_slice(pcm);
        let mut emitted = false;
        while state.rest.len() >= STREAM_STEP {
            let step: Vec<i16> = state.rest.drain(..STREAM_STEP).collect();
            let mean = step.iter().map(|s| (*s as i64).abs()).sum::<i64>() / STREAM_STEP as i64;
            let t0 = (state.steps * 320) as i64;
            state.steps += 1;
            if mean > 1000 {
                state.words.push(Word {
                    t0_ms: t0,
                    t1_ms: t0 + 320,
                    text: format!("s{t0}"),
                });
                emitted = true;
            }
        }
        if emitted && delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        Ok(state.words.clone())
    }

    fn close(&mut self, id: u64) {
        self.streams.remove(&id);
        eprintln!(
            "transcribe: fake_stream_closed id={id} open={}",
            self.streams.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_parses() {
        let s = FakeSpec::parse("load=200,decode=50,stall,cpu").unwrap();
        assert_eq!(s.load_ms, 200);
        assert_eq!(s.decode_ms, 50);
        assert!(s.stall && s.cpu && !s.fail_load);
        let s = FakeSpec::parse("exit_on_feed=2,stream_delay=400").unwrap();
        assert_eq!(s.exit_on_feed, Some(2));
        assert_eq!(s.stream_delay_ms, 400);
        assert!(FakeSpec::parse("bogus").is_err());
    }

    #[test]
    fn fake_stream_emits_words_per_loud_step() {
        let mut stream = FakeStream::new(FakeSpec::default());
        let id = stream.open(3);
        // Шаг считается по 5120 отсчётам от начала потока.
        assert!(stream.feed(id, &[0; 5_120]).unwrap().is_empty());
        assert_eq!(stream.feed(id, &[5_000; 5_120]).unwrap().len(), 1);
        assert_eq!(stream.feed(id, &[0; 5_120]).unwrap().len(), 1);
        assert_eq!(stream.feed(id, &[5_000; 5_120]).unwrap().len(), 2);
        stream.close(id);
        assert_eq!(stream.feed(id, &[0; 10]), Err("stream_unknown"));
    }

    #[test]
    fn energy_vad_scores_whole_frames_across_feeds() {
        let mut v = EnergyVad::default();
        assert!(v.feed(&[5000; 300]).unwrap().is_empty());
        assert_eq!(v.feed(&[5000; 300]).unwrap(), vec![0.9]);
        assert_eq!(v.feed(&[0; 512]).unwrap(), vec![0.05]);
        assert_eq!(v.flush().unwrap().len(), 1);
    }
}
