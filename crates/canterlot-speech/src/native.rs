//! Silero VAD на transcribe.cpp.
//!
//! Распознавание переехало на GigaAM (см. [`crate::gigaam`]); здесь осталась
//! только детекция речи: модель маленькая, всегда идёт на CPU в один поток и
//! не делит видеокарту с энкодером.

use std::path::Path;

use transcribe_cpp::{Backend, ErrorKind, Model, ModelOptions, VadSession, VadSessionOptions};

use crate::engine::Vad;

/// Сообщения transcribe.cpp: только warn и error, обрезанные, с префиксом `transcribe:`.
struct NativeLog;

const NATIVE_LOG_MAX: usize = 300;

impl log::Log for NativeLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }
    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let text = record.args().to_string();
        let cut: String = text
            .chars()
            .filter(|c| *c != '\n')
            .take(NATIVE_LOG_MAX)
            .collect();
        eprintln!(
            "transcribe: {} {cut}",
            record.level().as_str().to_lowercase()
        );
    }
    fn flush(&self) {}
}

static NATIVE_LOG: NativeLog = NativeLog;

/// Направляет журнал transcribe.cpp и ggml через обработчик выше. Один раз до загрузки.
pub fn init_native_logging() {
    if log::set_logger(&NATIVE_LOG).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
    transcribe_cpp::init_logging();
}

/// Загруженный VAD и размер кадра, который он отдаёт (512 у Silero).
pub struct LoadedVad {
    pub session: NativeVad,
    pub frame_samples: u32,
}

/// Загрузить Silero VAD с диска.
pub fn load_vad(path: &Path) -> Result<LoadedVad, &'static str> {
    let model = Model::load_with(
        path,
        &ModelOptions {
            backend: Backend::Cpu,
            ..Default::default()
        },
    )
    .map_err(|e| code(e.kind()))?;
    let frame_samples = model.vad_info().map_err(|e| code(e.kind()))?.frame_samples as u32;
    let session = model
        .vad_session_with(&VadSessionOptions { n_threads: 1 })
        .map_err(|e| code(e.kind()))?;
    Ok(LoadedVad {
        session: NativeVad { session },
        frame_samples,
    })
}

/// Код ошибки без её текста.
fn code(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::OutOfMemory => "oom",
        ErrorKind::Aborted => "aborted",
        ErrorKind::Busy => "busy",
        _ => "failed",
    }
}

fn to_f32(pcm: &[i16]) -> Vec<f32> {
    pcm.iter().map(|s| *s as f32 / 32768.0).collect()
}

pub struct NativeVad {
    session: VadSession,
}

impl Vad for NativeVad {
    fn reset(&mut self) {
        self.session.stream_reset();
    }
    fn feed(&mut self, pcm: &[i16]) -> Result<Vec<f32>, &'static str> {
        self.session
            .stream_feed(&to_f32(pcm))
            .map(|r| r.probs)
            .map_err(|e| code(e.kind()))
    }
    fn flush(&mut self) -> Result<Vec<f32>, &'static str> {
        self.session
            .stream_flush()
            .map(|r| r.probs)
            .map_err(|e| code(e.kind()))
    }
}
