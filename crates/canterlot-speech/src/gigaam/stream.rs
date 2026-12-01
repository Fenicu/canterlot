//! Потоковый проход GigaAM-ML2 по шагам 320 мс.
//!
//! Шаг — 32 мел-кадра: фронтенд `stream_frontend` превращает их в кадры
//! энкодера, `stream_step` добавляет их к своему состоянию и отдаёт только
//! новые. Состояние (кэши фронтенда и шага, `position`, `cache_valid` и
//! предиктор RNN-T) у каждого потока своё; сессии и общие веса — те же, что у
//! полного прохода, поэтому оба прохода идут на одном рабочем потоке движка.
//!
//! Пакеты звука можно подавать любыми: [`MelFrontend`] держит хвост неполного
//! окна, а неполный шаг ждёт в [`StreamState::pending`] до следующего пакета.
//! Кадры токенов — 40-мс бины эмиссии от начала потока.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use half::f16;
use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Tensor, TensorElementType, ValueType};

use crate::engine::Streamer;
use crate::gigaam::engine::{Core, GigaJoint, GigaPredictor, Prediction, encoded_frames};
use crate::gigaam::manifest::{CacheTensor, DTYPE_FLOAT16, DTYPE_FLOAT32, Manifest};
use crate::gigaam::mel::{MelFrontend, N_MELS};
use crate::gigaam::rnnt::{self, Token};
use crate::gigaam::vocab::Vocab;
use crate::live::Word;

/// Имена входов и выходов потоковых графов (манифест их же и перечисляет).
const FEATURES: &str = "features";
const FEATURE_LENGTHS: &str = "feature_lengths";
const POSITION: &str = "position";
const CACHE_VALID: &str = "cache_valid";
const LANGUAGE_VECTOR: &str = "language_vector";
const PRE_ENCODED: &str = "pre_encoded";
const ENCODED_LENGTHS: &str = "encoded_lengths";
const ENCODED: &str = "encoded";
const NEXT_POSITION: &str = "next_position";
const NEXT_CACHE_VALID: &str = "next_cache_valid";

/// Кэши и размер шага из манифеста.
#[derive(Debug, Clone)]
pub(crate) struct StreamSpec {
    pub step_frames: usize,
    pub frontend_caches: Vec<CacheTensor>,
    pub step_caches: Vec<CacheTensor>,
}

impl StreamSpec {
    pub fn from_manifest(manifest: &Manifest) -> StreamSpec {
        StreamSpec {
            step_frames: manifest.step_mel_frames as usize,
            frontend_caches: manifest.stream_frontend_caches.clone(),
            step_caches: manifest.stream_caches.clone(),
        }
    }
}

/// Тип элемента тензора, как его видит ONNX Runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Element {
    F16,
    F32,
    I64,
    Other,
}

/// Вход или выход графа: имя, тип и форма (отрицательные размеры — динамические).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TensorMeta {
    pub name: String,
    pub dtype: Element,
    pub shape: Vec<i64>,
}

impl TensorMeta {
    #[cfg(test)]
    fn new(name: &str, dtype: Element, shape: &[i64]) -> TensorMeta {
        TensorMeta {
            name: name.to_owned(),
            dtype,
            shape: shape.to_vec(),
        }
    }
}

/// Описание сессии ONNX Runtime в терминах [`TensorMeta`].
fn session_meta(session: &Session) -> (Vec<TensorMeta>, Vec<TensorMeta>) {
    let convert = |outlet: &ort::value::Outlet| {
        let (dtype, shape) = match outlet.dtype() {
            ValueType::Tensor { ty, shape, .. } => {
                let dtype = match ty {
                    TensorElementType::Float16 => Element::F16,
                    TensorElementType::Float32 => Element::F32,
                    TensorElementType::Int64 => Element::I64,
                    _ => Element::Other,
                };
                (dtype, shape.iter().copied().collect())
            }
            _ => (Element::Other, Vec::new()),
        };
        TensorMeta {
            name: outlet.name().to_owned(),
            dtype,
            shape,
        }
    };
    (
        session.inputs().iter().map(convert).collect(),
        session.outputs().iter().map(convert).collect(),
    )
}

fn find<'a>(list: &'a [TensorMeta], name: &str) -> Option<&'a TensorMeta> {
    list.iter().find(|meta| meta.name == name)
}

fn require<'a>(list: &'a [TensorMeta], name: &str) -> Result<&'a TensorMeta, String> {
    find(list, name).ok_or_else(|| format!("cache_invalid: graph has no {name}"))
}

fn element_of(dtype: &str) -> Option<Element> {
    match dtype {
        DTYPE_FLOAT16 => Some(Element::F16),
        DTYPE_FLOAT32 => Some(Element::F32),
        _ => None,
    }
}

/// Сверить кэш манифеста с тензором графа: имя, тип и известные размеры.
fn check_cache(kind: &str, meta: &TensorMeta, cache: &CacheTensor) -> Result<(), String> {
    let want = element_of(&cache.dtype).ok_or_else(|| {
        format!(
            "cache_invalid: {kind} {} has dtype {}",
            cache.name, cache.dtype
        )
    })?;
    if meta.dtype != want {
        return Err(format!(
            "cache_invalid: {kind} {} is {:?} in the graph, {:?} in the manifest",
            cache.name, meta.dtype, want
        ));
    }
    if meta.shape.len() != cache.shape.len() {
        return Err(format!(
            "cache_invalid: {kind} {} has rank {} in the graph, {} in the manifest",
            cache.name,
            meta.shape.len(),
            cache.shape.len()
        ));
    }
    for (graph, manifest) in meta.shape.iter().zip(&cache.shape) {
        if *graph >= 0 && graph != manifest {
            return Err(format!(
                "cache_invalid: {kind} {} has shape {:?} in the graph, {:?} in the manifest",
                cache.name, meta.shape, cache.shape
            ));
        }
    }
    Ok(())
}

/// Проверить потоковые графы против манифеста.
///
/// Число входов и выходов фиксировано форматом пакета: фронтенд получает
/// кадры, их длину и кэши, шаг — ещё позицию, признак годности кэша и вектор
/// языка. Кэши сверяются по имени, типу и форме.
pub(crate) fn validate_stream(
    spec: &StreamSpec,
    frontend_inputs: &[TensorMeta],
    frontend_outputs: &[TensorMeta],
    step_inputs: &[TensorMeta],
    step_outputs: &[TensorMeta],
) -> Result<(), String> {
    for name in [FEATURES, FEATURE_LENGTHS] {
        require(frontend_inputs, name)?;
    }
    for name in [PRE_ENCODED, ENCODED_LENGTHS] {
        require(frontend_outputs, name)?;
    }
    for name in [
        FEATURES,
        FEATURE_LENGTHS,
        POSITION,
        CACHE_VALID,
        LANGUAGE_VECTOR,
    ] {
        require(step_inputs, name)?;
    }
    for name in [ENCODED, ENCODED_LENGTHS, NEXT_POSITION, NEXT_CACHE_VALID] {
        require(step_outputs, name)?;
    }
    let front_count = spec.frontend_caches.len();
    if frontend_inputs.len() != 2 + front_count
        || frontend_outputs.len() != 2 + front_count
        || step_inputs.len() != 5 + spec.step_caches.len()
        || step_outputs.len() != 4 + spec.step_caches.len()
    {
        return Err("cache_invalid: stream graph inputs do not match the manifest caches".into());
    }
    for cache in &spec.frontend_caches {
        check_cache("frontend", require(frontend_inputs, &cache.name)?, cache)?;
        let next = format!("next_{}", cache.name);
        check_cache("frontend", require(frontend_outputs, &next)?, cache)?;
    }
    for cache in &spec.step_caches {
        check_cache("step", require(step_inputs, &cache.name)?, cache)?;
        let next = format!("next_{}", cache.name);
        check_cache("step", require(step_outputs, &next)?, cache)?;
    }
    Ok(())
}

/// Кэш потока: значение ONNX Runtime передаётся на следующем шаге как есть.
struct Cache {
    name: String,
    value: DynValue,
}

impl Cache {
    fn zeros(tensor: &CacheTensor) -> Result<Cache, String> {
        let shape: Vec<usize> = tensor
            .shape
            .iter()
            .map(|dim| {
                usize::try_from(*dim).map_err(|_| format!("cache {}: negative shape", tensor.name))
            })
            .collect::<Result<_, _>>()?;
        let count = shape.iter().product::<usize>();
        let value = match tensor.dtype.as_str() {
            DTYPE_FLOAT16 => Tensor::from_array((shape, vec![f16::ZERO; count].into_boxed_slice()))
                .map_err(|e| format!("cache {}: {e}", tensor.name))?
                .into_dyn(),
            DTYPE_FLOAT32 => Tensor::from_array((shape, vec![0f32; count].into_boxed_slice()))
                .map_err(|e| format!("cache {}: {e}", tensor.name))?
                .into_dyn(),
            other => return Err(format!("cache {}: unsupported dtype {other}", tensor.name)),
        };
        Ok(Cache {
            name: tensor.name.clone(),
            value,
        })
    }

    fn next_name(&self) -> String {
        format!("next_{}", self.name)
    }
}

/// Результат одного шага: токены с кадром от начала шага и число годных кадров.
pub(crate) struct StepOut {
    pub tokens: Vec<Token>,
    pub valid_frames: u32,
}

/// Состояние одного потока внутри графов.
pub(crate) trait StreamSession: Send {
    fn step(&mut self, mel: &[[f32; N_MELS]]) -> Result<StepOut, String>;
}

/// Источник потоковых сессий: настоящие графы или подделка в тестах.
pub(crate) trait StreamBackend: Send {
    fn open(&mut self) -> Result<(MelFrontend, Box<dyn StreamSession>), String>;
}

/// Настоящие потоковые графы поверх общих сессий.
struct RealBackend {
    core: Arc<Mutex<Core>>,
    spec: StreamSpec,
    filterbank: Vec<f32>,
    language: Vec<f32>,
    blank: u32,
}

impl RealBackend {
    fn new(core: Arc<Mutex<Core>>, manifest: &Manifest) -> Result<RealBackend, String> {
        let spec = StreamSpec::from_manifest(manifest);
        let guard = core
            .lock()
            .map_err(|_| "cache_invalid: engine state is poisoned".to_string())?;
        let frontend = guard
            .graphs
            .stream_frontend
            .as_ref()
            .ok_or_else(|| "cache_invalid: no stream_frontend session".to_string())?;
        let step = guard
            .graphs
            .stream_step
            .as_ref()
            .ok_or_else(|| "cache_invalid: no stream_step session".to_string())?;
        let (frontend_inputs, frontend_outputs) = session_meta(frontend);
        let (step_inputs, step_outputs) = session_meta(step);
        validate_stream(
            &spec,
            &frontend_inputs,
            &frontend_outputs,
            &step_inputs,
            &step_outputs,
        )?;
        let backend = RealBackend {
            filterbank: guard.filterbank.clone(),
            language: guard.language.clone(),
            blank: guard.blank,
            core: Arc::clone(&core),
            spec,
        };
        drop(guard);
        Ok(backend)
    }
}

impl StreamBackend for RealBackend {
    fn open(&mut self) -> Result<(MelFrontend, Box<dyn StreamSession>), String> {
        let mut front = Vec::with_capacity(self.spec.frontend_caches.len());
        for tensor in &self.spec.frontend_caches {
            front.push(Cache::zeros(tensor)?);
        }
        let mut step = Vec::with_capacity(self.spec.step_caches.len());
        for tensor in &self.spec.step_caches {
            step.push(Cache::zeros(tensor)?);
        }
        let language = Tensor::from_array((
            [1usize, self.language.len()],
            self.language.clone().into_boxed_slice(),
        ))
        .map_err(|e| format!("language_vector: {e}"))?
        .into_dyn();
        let session = RealSession {
            core: Arc::clone(&self.core),
            spec: self.spec.clone(),
            front,
            step,
            position: 0,
            cache_valid: 0,
            prediction: Arc::new(Mutex::new(Prediction::default())),
            language,
            blank: self.blank,
        };
        Ok((MelFrontend::new(self.filterbank.clone()), Box::new(session)))
    }
}

struct RealSession {
    core: Arc<Mutex<Core>>,
    spec: StreamSpec,
    front: Vec<Cache>,
    step: Vec<Cache>,
    position: i64,
    cache_valid: i64,
    prediction: Arc<Mutex<Prediction>>,
    language: DynValue,
    blank: u32,
}

impl RealSession {
    /// Один шаг: фронтенд, шаг энкодера и жадный разбор новых кадров.
    fn run_step(&mut self, mel: &[[f32; N_MELS]]) -> Result<StepOut, String> {
        if mel.len() != self.spec.step_frames {
            return Err(format!(
                "stream step needs {} mel frames, got {}",
                self.spec.step_frames,
                mel.len()
            ));
        }
        let frames = mel.len();
        let mut core = self
            .core
            .lock()
            .map_err(|_| "engine state is poisoned".to_string())?;
        let blank = core.blank;
        let max_symbols = core.max_symbols;
        let graphs = &mut core.graphs;
        let frontend = graphs
            .stream_frontend
            .as_mut()
            .ok_or_else(|| "stream graphs are missing".to_string())?;
        let step_graph = graphs
            .stream_step
            .as_mut()
            .ok_or_else(|| "stream graphs are missing".to_string())?;

        // Фронтенд ждёт [1, 64, frames]: сначала частотные бины, внутри — кадры.
        let mut features: Vec<f16> = Vec::with_capacity(N_MELS * frames);
        for bin in 0..N_MELS {
            for frame in mel {
                features.push(f16::from_f32(frame[bin]));
            }
        }
        let mut inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> =
            Vec::with_capacity(2 + self.front.len());
        inputs.push((
            Cow::Borrowed(FEATURES),
            Tensor::from_array(([1usize, N_MELS, frames], features.into_boxed_slice()))
                .map_err(|e| format!("features: {e}"))?
                .into(),
        ));
        inputs.push((
            Cow::Borrowed(FEATURE_LENGTHS),
            Tensor::from_array(([1usize], vec![frames as i64]))
                .map_err(|e| format!("feature_lengths: {e}"))?
                .into(),
        ));
        for cache in &self.front {
            inputs.push((
                Cow::Borrowed(cache.name.as_str()),
                SessionInputValue::from(&cache.value),
            ));
        }
        let mut outputs = frontend
            .run(inputs)
            .map_err(|e| format!("stream_frontend: {e}"))?;
        let pre = outputs
            .remove(PRE_ENCODED)
            .ok_or_else(|| "stream_frontend: no pre_encoded".to_string())?;
        let lengths = outputs
            .remove(ENCODED_LENGTHS)
            .ok_or_else(|| "stream_frontend: no encoded_lengths".to_string())?;
        for cache in &mut self.front {
            cache.value = outputs
                .remove(cache.next_name())
                .ok_or_else(|| format!("stream_frontend: no {}", cache.next_name()))?;
        }
        drop(outputs);

        let mut inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> =
            Vec::with_capacity(5 + self.step.len());
        inputs.push((Cow::Borrowed(FEATURES), pre.into()));
        inputs.push((Cow::Borrowed(FEATURE_LENGTHS), lengths.into()));
        inputs.push((
            Cow::Borrowed(POSITION),
            Tensor::from_array(([1usize], vec![self.position]))
                .map_err(|e| format!("position: {e}"))?
                .into(),
        ));
        inputs.push((
            Cow::Borrowed(CACHE_VALID),
            Tensor::from_array(([1usize], vec![self.cache_valid]))
                .map_err(|e| format!("cache_valid: {e}"))?
                .into(),
        ));
        inputs.push((
            Cow::Borrowed(LANGUAGE_VECTOR),
            SessionInputValue::from(&self.language),
        ));
        for cache in &self.step {
            inputs.push((
                Cow::Borrowed(cache.name.as_str()),
                SessionInputValue::from(&cache.value),
            ));
        }
        let mut outputs = step_graph
            .run(inputs)
            .map_err(|e| format!("stream_step: {e}"))?;
        let encoded = outputs
            .remove(ENCODED)
            .ok_or_else(|| "stream_step: no encoded".to_string())?;
        let valid = int64_value(
            &outputs
                .remove(ENCODED_LENGTHS)
                .ok_or_else(|| "stream_step: no encoded_lengths".to_string())?,
        )?;
        let position = int64_value(
            &outputs
                .remove(NEXT_POSITION)
                .ok_or_else(|| "stream_step: no next_position".to_string())?,
        )?;
        let cache_valid = int64_value(
            &outputs
                .remove(NEXT_CACHE_VALID)
                .ok_or_else(|| "stream_step: no next_cache_valid".to_string())?,
        )?;
        for cache in &mut self.step {
            cache.value = outputs
                .remove(cache.next_name())
                .ok_or_else(|| format!("stream_step: no {}", cache.next_name()))?;
        }
        drop(outputs);
        self.position = position;
        self.cache_valid = cache_valid;

        let valid = valid.max(0) as usize;
        let frames = encoded_to_frames(&encoded)?;
        let frames = &frames[..valid.min(frames.len())];
        let shared = Arc::clone(&self.prediction);
        let mut predictor = GigaPredictor {
            decoder: &mut graphs.decoder,
            shared: Arc::clone(&shared),
            blank: self.blank,
        };
        let mut joint = GigaJoint {
            joint: &mut graphs.joint,
            shared,
        };
        let tokens = rnnt::greedy(frames, 0, blank, max_symbols, &mut predictor, &mut joint)?;
        Ok(StepOut {
            tokens,
            valid_frames: valid as u32,
        })
    }
}

impl StreamSession for RealSession {
    fn step(&mut self, mel: &[[f32; N_MELS]]) -> Result<StepOut, String> {
        self.run_step(mel)
    }
}

fn int64_value(value: &DynValue) -> Result<i64, String> {
    let (_, data) = value
        .try_extract_tensor::<i64>()
        .map_err(|e| format!("int64 tensor: {e}"))?;
    Ok(data.first().copied().unwrap_or(0))
}

/// Кадры энкодера из выхода шага в естественном порядке `[frames][1024]`.
fn encoded_to_frames(value: &DynValue) -> Result<Vec<Vec<f32>>, String> {
    match value.dtype() {
        ValueType::Tensor {
            ty: TensorElementType::Float16,
            ..
        } => {
            let (shape, data) = value
                .try_extract_tensor::<f16>()
                .map_err(|e| format!("encoded: {e}"))?;
            encoded_frames(shape, data)
        }
        ValueType::Tensor {
            ty: TensorElementType::Float32,
            ..
        } => {
            let (shape, data) = value
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("encoded: {e}"))?;
            let frames: Vec<Vec<f32>> = data.chunks(1024).map(<[f32]>::to_vec).collect();
            let dims: Vec<usize> = shape.iter().map(|dim| (*dim).max(0) as usize).collect();
            match dims.as_slice() {
                [1, _, 1024] => Ok(frames),
                [1, 1024, count] => {
                    let mut out = vec![vec![0f32; 1024]; *count];
                    for (frame, row) in out.iter_mut().enumerate() {
                        for (dim, slot) in row.iter_mut().enumerate() {
                            *slot = data[dim * count + frame];
                        }
                    }
                    Ok(out)
                }
                other => Err(format!("stream_step returned {other:?}")),
            }
        }
        _ => Err("stream_step encoded is not float".into()),
    }
}

/// Состояние одного открытого потока.
struct StreamState {
    generation: u64,
    mel: Option<MelFrontend>,
    pending: Vec<[f32; N_MELS]>,
    session: Option<Box<dyn StreamSession>>,
    tokens: Vec<Token>,
    frame_offset: u32,
}

/// Потоковое распознавание: открытые потоки и их состояние.
pub struct GigaStream {
    vocab: Vocab,
    frame_ms: i64,
    step_frames: usize,
    backend: Box<dyn StreamBackend>,
    streams: BTreeMap<u64, StreamState>,
    next_id: u64,
}

impl GigaStream {
    /// Поток поверх уже загруженных графов; кэши сверяются с манифестом.
    pub(crate) fn new(core: Arc<Mutex<Core>>, manifest: &Manifest) -> Result<GigaStream, String> {
        let (vocab, frame_ms, step_frames) = {
            let guard = core
                .lock()
                .map_err(|_| "cache_invalid: engine state is poisoned".to_string())?;
            (
                guard.vocab.clone(),
                guard.frame_ms,
                manifest.step_mel_frames as usize,
            )
        };
        let backend = RealBackend::new(Arc::clone(&core), manifest)?;
        Ok(GigaStream {
            vocab,
            frame_ms,
            step_frames,
            backend: Box::new(backend),
            streams: BTreeMap::new(),
            next_id: 1,
        })
    }

    #[cfg(test)]
    fn with_backend(
        backend: Box<dyn StreamBackend>,
        vocab: Vocab,
        frame_ms: i64,
        step_frames: usize,
    ) -> GigaStream {
        GigaStream {
            vocab,
            frame_ms,
            step_frames,
            backend,
            streams: BTreeMap::new(),
            next_id: 1,
        }
    }

    /// Токены потока: эталонный тест сравнивает их с эталоном.
    pub fn tokens(&self, id: u64) -> &[Token] {
        self.streams
            .get(&id)
            .map(|state| state.tokens.as_slice())
            .unwrap_or(&[])
    }

    /// Поколение сегмента, с которым открыт поток.
    pub fn generation(&self, id: u64) -> Option<u64> {
        self.streams.get(&id).map(|state| state.generation)
    }
}

impl Streamer for GigaStream {
    fn open(&mut self, generation: u64) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let state = match self.backend.open() {
            Ok((mel, session)) => StreamState {
                generation,
                mel: Some(mel),
                pending: Vec::new(),
                session: Some(session),
                tokens: Vec::new(),
                frame_offset: 0,
            },
            Err(error) => {
                tracing::warn!(kind = "stream_open_failed", error = %error, "stream state could not be created");
                StreamState {
                    generation,
                    mel: None,
                    pending: Vec::new(),
                    session: None,
                    tokens: Vec::new(),
                    frame_offset: 0,
                }
            }
        };
        self.streams.insert(id, state);
        id
    }

    fn feed(&mut self, id: u64, pcm: &[i16]) -> Result<Vec<Word>, &'static str> {
        let step_frames = self.step_frames;
        let state = self.streams.get_mut(&id).ok_or("stream_unknown")?;
        let (Some(mel), Some(session)) = (state.mel.as_mut(), state.session.as_mut()) else {
            return Err("stream_open_failed");
        };
        let frames = mel.push(pcm);
        state.pending.extend(frames);
        while state.pending.len() >= step_frames {
            let step: Vec<[f32; N_MELS]> = state.pending.drain(..step_frames).collect();
            let out = session.step(&step).map_err(|_| "inference_failed")?;
            for mut token in out.tokens {
                token.frame = token.frame.saturating_add(state.frame_offset);
                state.tokens.push(token);
            }
            state.frame_offset = state.frame_offset.saturating_add(out.valid_frames);
        }
        Ok(self.vocab.words(&state.tokens, self.frame_ms))
    }

    fn close(&mut self, id: u64) {
        self.streams.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gigaam::mel::BINS;

    const STEP_FRAMES: usize = 32;

    /// Подделка шага: один токен на шаг и заданное число годных кадров.
    struct FakeSession {
        valid: Vec<u32>,
        step: usize,
        id: u32,
    }

    impl StreamSession for FakeSession {
        fn step(&mut self, mel: &[[f32; N_MELS]]) -> Result<StepOut, String> {
            assert_eq!(mel.len(), STEP_FRAMES);
            let valid = self.valid.get(self.step).copied().unwrap_or(8);
            self.step += 1;
            Ok(StepOut {
                tokens: vec![Token {
                    id: self.id,
                    frame: 0,
                }],
                valid_frames: valid,
            })
        }
    }

    struct FakeBackend {
        valid: Vec<u32>,
        id: u32,
    }

    impl StreamBackend for FakeBackend {
        fn open(&mut self) -> Result<(MelFrontend, Box<dyn StreamSession>), String> {
            Ok((
                MelFrontend::new(vec![0.0; BINS * N_MELS]),
                Box::new(FakeSession {
                    valid: self.valid.clone(),
                    step: 0,
                    id: self.id,
                }),
            ))
        }
    }

    fn stream(valid: Vec<u32>) -> GigaStream {
        let vocab = Vocab::load(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/gigaam/tiny_vocab.txt"
        )))
        .unwrap();
        // id 2 — «а»: id 1 в словаре это маркер слова без текста.
        GigaStream::with_backend(
            Box::new(FakeBackend { valid, id: 2 }),
            vocab,
            40,
            STEP_FRAMES,
        )
    }

    fn pcm(samples: usize) -> Vec<i16> {
        (0..samples)
            .map(|i| ((i as f32 * 0.05).sin() * 8000.0) as i16)
            .collect()
    }

    #[test]
    fn stream_tokens_are_packetization_invariant() {
        let audio = pcm(32_000);
        let mut reference: Option<Vec<Token>> = None;
        for packet in [1usize, 160, 5_279, 5_280, 16_000] {
            let mut stream = stream(vec![8; 16]);
            let id = stream.open(1);
            for chunk in audio.chunks(packet) {
                stream.feed(id, chunk).unwrap();
            }
            let tokens = stream.tokens(id).to_vec();
            assert!(!tokens.is_empty(), "packet {packet}");
            match &reference {
                None => reference = Some(tokens),
                Some(want) => assert_eq!(&tokens, want, "packet {packet}"),
            }
            stream.close(id);
        }
    }

    #[test]
    fn stream_frames_advance_by_valid_frames() {
        let mut stream = stream(vec![8, 7, 9, 8, 8, 8]);
        let id = stream.open(1);
        stream.feed(id, &pcm(32_000)).unwrap();
        let frames: Vec<u32> = stream.tokens(id).iter().map(|t| t.frame).collect();
        assert_eq!(frames, vec![0, 8, 15, 24, 32, 40]);
    }

    #[test]
    fn stream_keeps_a_partial_step_for_the_next_feed() {
        let mut stream = stream(vec![8; 16]);
        let id = stream.open(1);
        // 5280 отсчётов — ровно первый шаг; ещё 100 мс не дают второго.
        let words = stream.feed(id, &pcm(5_280)).unwrap();
        assert_eq!(stream.tokens(id).len(), 1);
        assert_eq!(words.len(), 1);
        stream.feed(id, &pcm(1_600)).unwrap();
        assert_eq!(stream.tokens(id).len(), 1, "неполный шаг ждёт");
        stream.feed(id, &pcm(3_520)).unwrap();
        assert_eq!(stream.tokens(id).len(), 2);
    }

    #[test]
    fn stream_close_drops_state() {
        let mut stream = stream(vec![8; 4]);
        let id = stream.open(7);
        stream.feed(id, &pcm(5_280)).unwrap();
        assert_eq!(stream.generation(id), Some(7));
        stream.close(id);
        assert!(stream.tokens(id).is_empty());
        assert_eq!(stream.generation(id), None);
        assert_eq!(stream.feed(id, &pcm(100)), Err("stream_unknown"));
    }

    #[test]
    fn stream_rejects_cache_shape_mismatch() {
        let spec = StreamSpec {
            step_frames: STEP_FRAMES,
            frontend_caches: vec![CacheTensor {
                name: "front_0".into(),
                shape: vec![1, 1, 2, 64],
                dtype: DTYPE_FLOAT16.into(),
            }],
            step_caches: vec![],
        };
        let frontend_inputs = [
            TensorMeta::new(FEATURES, Element::F16, &[1, 64, 32]),
            TensorMeta::new(FEATURE_LENGTHS, Element::I64, &[1]),
            TensorMeta::new("front_0", Element::F16, &[1, 1, 2, 32]),
        ];
        let frontend_outputs = [
            TensorMeta::new(PRE_ENCODED, Element::F16, &[1, 8, 1024]),
            TensorMeta::new(ENCODED_LENGTHS, Element::I64, &[1]),
            TensorMeta::new("next_front_0", Element::F16, &[1, 1, 2, 32]),
        ];
        let step_inputs = [
            TensorMeta::new(FEATURES, Element::F16, &[1, 8, 1024]),
            TensorMeta::new(FEATURE_LENGTHS, Element::I64, &[1]),
            TensorMeta::new(POSITION, Element::I64, &[1]),
            TensorMeta::new(CACHE_VALID, Element::I64, &[1]),
            TensorMeta::new(LANGUAGE_VECTOR, Element::F32, &[1, 32]),
        ];
        let step_outputs = [
            TensorMeta::new(ENCODED, Element::F16, &[1, 8, 1024]),
            TensorMeta::new(ENCODED_LENGTHS, Element::I64, &[1]),
            TensorMeta::new(NEXT_POSITION, Element::I64, &[1]),
            TensorMeta::new(NEXT_CACHE_VALID, Element::I64, &[1]),
        ];
        let error = validate_stream(
            &spec,
            &frontend_inputs,
            &frontend_outputs,
            &step_inputs,
            &step_outputs,
        )
        .unwrap_err();
        assert!(error.starts_with("cache_invalid"), "{error}");
        assert!(error.contains("front_0"), "{error}");

        // Не тот тип — тоже ошибка загрузки, а не тихий поток.
        let spec = StreamSpec {
            step_frames: STEP_FRAMES,
            frontend_caches: vec![],
            step_caches: vec![CacheTensor {
                name: "cache_0".into(),
                shape: vec![1, 32, 1024],
                dtype: DTYPE_FLOAT32.into(),
            }],
        };
        let step_inputs = [
            TensorMeta::new(FEATURES, Element::F16, &[1, 8, 1024]),
            TensorMeta::new(FEATURE_LENGTHS, Element::I64, &[1]),
            TensorMeta::new(POSITION, Element::I64, &[1]),
            TensorMeta::new(CACHE_VALID, Element::I64, &[1]),
            TensorMeta::new(LANGUAGE_VECTOR, Element::F32, &[1, 32]),
            TensorMeta::new("cache_0", Element::F16, &[1, 32, 1024]),
        ];
        let step_outputs = [
            TensorMeta::new(ENCODED, Element::F16, &[1, 8, 1024]),
            TensorMeta::new(ENCODED_LENGTHS, Element::I64, &[1]),
            TensorMeta::new(NEXT_POSITION, Element::I64, &[1]),
            TensorMeta::new(NEXT_CACHE_VALID, Element::I64, &[1]),
            TensorMeta::new("next_cache_0", Element::F16, &[1, 32, 1024]),
        ];
        let error = validate_stream(&spec, &[], &[], &step_inputs, &step_outputs).unwrap_err();
        assert!(error.starts_with("cache_invalid"), "{error}");
    }
}
