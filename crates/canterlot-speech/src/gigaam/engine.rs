//! Движок GigaAM-Multilingual-v2: загрузка пакета на CUDA или CPU, полный
//! проход и жадный разбор головы `e2e`.
//!
//! Устройство выбирает `device` из `speech.toml` (спецификация §2):
//! - отсутствующая ONNX Runtime или чужая ABI — фатально (`ort_core_missing`,
//!   `ort_abi`), диктовка недоступна;
//! - сбой CUDA-провайдера или прогрева снимает все GPU-объекты (графы вместе с
//!   общими весами) и, если CPU-путь оставлен, грузит полный проход на CPU;
//! - режим `gpu` ставится только после прогрева на CUDA, а не после создания
//!   сессий.
//!
//! Мел, жадный разбор и детокенизация — в Rust; графы дают только энкодер и
//! голову. Каждый `decode` — свой мел и свой предиктор: остатки окон и
//! состояние RNN-T между сегментами не переносятся.
//!
//! Потоковый проход ([`GigaStream`]) делит с полным те же сессии и общие веса:
//! оба работают на одном рабочем потоке движка, поэтому состояние
//! синхронизируется мьютексом, а не копией графов.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use half::f16;
use ort::session::Session;
use ort::value::Tensor;

use crate::config::{self, AsrConfig, Config, Device};
use crate::engine::{Asr, LoadResult, Loaded, Loader, Mode};
use crate::gigaam::cache::CacheOutcome;
use crate::gigaam::manifest::{self, Manifest, ManifestError};
use crate::gigaam::mel::{BINS, MelFrontend, N_MELS};
use crate::gigaam::rnnt::{self, Joint, Predictor, Token};
use crate::gigaam::sessions::{self, DeviceKind, GraphSet, LoadError, build_graphs, init_runtime};
use crate::gigaam::stream::GigaStream;
use crate::gigaam::vocab::Vocab;
use crate::live::Decoded;
use crate::native;

/// Ширина выхода энкодера.
const ENC_DIM: usize = 1024;
/// Ширина состояния предиктора.
const PRED_DIM: usize = 320;

/// Проверка пакета и VAD при запуске службы.
///
/// Возвращает `model_id` для `health` и отпечатки всех проверенных файлов:
/// движок сверяет их и не пересчитывает sha256 1,7 ГБ на каждой загрузке.
pub fn verified_models(config: &Config) -> Result<(String, Vec<String>), String> {
    let vad = config::verify_vad(config)?;
    let (manifest, payloads) =
        Manifest::load_known(&config.asr.model_dir, &config.asr.manifest_sha256, &[])
            .map_err(|e| e.to_string())?;
    if config.device == Device::Gpu {
        ensure_device(manifest.quantized, DeviceKind::Cuda).map_err(|e| e.to_string())?;
    }
    let mut fingerprints = Vec::with_capacity(payloads.len() + 1);
    fingerprints.push(vad);
    fingerprints.extend(payloads);
    if let (Some(dir), Some(sha)) = (&config.asr.cpu_model_dir, &config.asr.cpu_manifest_sha256) {
        let (_, cpu_payloads) = Manifest::load_known(dir, sha, &[]).map_err(|e| e.to_string())?;
        fingerprints.extend(cpu_payloads);
    }
    Ok((manifest.model_id, fingerprints))
}

pub struct GigaLoader {
    pub config: Config,
    /// Отпечатки файлов, уже проверенных надзирателем (`verified_models`).
    pub verified: Vec<String>,
}

impl Loader for GigaLoader {
    fn load(self: Box<Self>) -> LoadResult {
        match self.try_load() {
            Ok(value) => Ok(value),
            Err(code) => {
                tracing::warn!(kind = "engine_load_failed", code = %code, "GigaAM load failed");
                Err(code)
            }
        }
    }
}

impl GigaLoader {
    fn try_load(self: Box<Self>) -> LoadResult {
        let cfg = self.config;
        let started = Instant::now();
        // VAD грузится до сессий: он не делит видеокарту с энкодером.
        let vad_started = Instant::now();
        config::verify_vad_known(&cfg, &self.verified).map_err(|_| "vad_mismatch".to_owned())?;
        let vad = native::load_vad(&cfg.vad.path).map_err(|code| format!("vad_{code}"))?;
        let vad_frame = vad.frame_samples;
        let vad_ms = elapsed_ms(vad_started);

        let (asr, stream, mut loaded) = GigaAsr::open_with_stream(&cfg, &self.verified)?;
        loaded.parse_ms += vad_ms;
        loaded.load_ms = elapsed_ms(started);
        loaded.vad_frame = vad_frame;
        Ok((
            loaded,
            Box::new(vad.session),
            Box::new(asr),
            stream.map(|s| Box::new(s) as Box<dyn crate::engine::Streamer>),
        ))
    }
}

impl GigaAsr {
    /// Открыть полный проход на устройстве из конфигурации: проверить пакет,
    /// собрать сессии и прогреть выбранное устройство.
    ///
    /// VAD сюда не входит: он нужен службе, а эталонному тесту достаточно
    /// распознавания. Потоковая способность создаётся тоже, но наружу не
    /// отдаётся: эталонному полному проходу она не нужна.
    pub fn open(config: &Config, verified: &[String]) -> Result<(GigaAsr, Loaded), String> {
        let (asr, _stream, loaded) = GigaAsr::open_with_stream(config, verified)?;
        Ok((asr, loaded))
    }

    /// Полный проход и, на GPU, потоковый проход поверх тех же сессий.
    pub fn open_with_stream(
        config: &Config,
        verified: &[String],
    ) -> Result<(GigaAsr, Option<GigaStream>, Loaded), String> {
        let started = Instant::now();
        let asr = &config.asr;

        // Отсутствующая ONNX Runtime не лечится CPU-путём. Пакет выбирается
        // отдельно для каждой попытки: после сбоя CUDA CPU может получить int8.
        let sessions_started = Instant::now();
        let library = asr.onnxruntime.as_path();
        let env = init_runtime(library).map_err(|e| format!("{}: {}", e.code, e.message))?;
        let threads = config.threads;
        let attempt = |kind: DeviceKind| -> Result<Attempt, LoadError> {
            let package = load_package(asr, kind, verified)?;
            let intra = match kind {
                DeviceKind::Cuda => 1,
                DeviceKind::Cpu => threads.max(1),
            };
            let (mut graphs, outcome) = build_graphs(
                &env,
                &package.manifest,
                package.dir.as_path(),
                library,
                &config.cache_dir,
                kind,
                intra,
            )?;
            let warmup_ms = warm_up(
                &mut graphs,
                &package.manifest,
                &package.filterbank,
                &package.language,
                kind,
            )?;
            Ok(Attempt {
                package,
                graphs,
                outcome,
                warmup_ms,
            })
        };
        let (attempt, mode, gpu_error) = try_devices(
            config.device,
            || attempt(DeviceKind::Cuda),
            || attempt(DeviceKind::Cpu),
        )
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
        let sessions_ms = elapsed_ms(sessions_started)
            .saturating_sub(attempt.warmup_ms)
            .saturating_sub(attempt.package.hash_ms)
            .saturating_sub(attempt.package.parse_ms);

        let Attempt {
            package,
            graphs,
            outcome,
            warmup_ms,
        } = attempt;
        let ModelPackage {
            manifest,
            vocab,
            filterbank,
            language,
            hash_ms,
            parse_ms,
            ..
        } = package;
        let vram_mib = if mode == Mode::Gpu {
            vram_used_mib()
        } else {
            None
        };
        let stream_available = graphs.stream().is_some();
        let loaded = Loaded {
            mode,
            stream_available,
            load_ms: elapsed_ms(started),
            hash_ms,
            vad_frame: 0,
            gpu_error: gpu_error.map(str::to_owned),
            parse_ms,
            sessions_ms,
            warmup_ms,
            cache: Some(cache_name(outcome).to_owned()),
            vram_mib,
        };
        let core = Arc::new(Mutex::new(Core {
            graphs,
            vocab,
            mel: MelFrontend::new(filterbank.clone()),
            filterbank,
            language,
            blank: manifest.blank_id,
            max_symbols: manifest.max_symbols,
            frame_ms: manifest.encoder_frame_ms as i64,
        }));
        let stream = if stream_available {
            Some(GigaStream::new(Arc::clone(&core), &manifest)?)
        } else {
            None
        };
        Ok((GigaAsr { core }, stream, loaded))
    }
}

/// Пакет, выбранный для одной попытки устройства.
struct ModelPackage {
    dir: std::path::PathBuf,
    manifest: Manifest,
    vocab: Vocab,
    filterbank: Vec<f32>,
    language: Vec<f32>,
    hash_ms: u32,
    parse_ms: u32,
}

fn load_package(
    asr: &AsrConfig,
    device: DeviceKind,
    verified: &[String],
) -> Result<ModelPackage, LoadError> {
    let cpu = match (&asr.cpu_model_dir, &asr.cpu_manifest_sha256) {
        (Some(dir), Some(sha)) => Some((dir.as_path(), sha.as_str())),
        _ => None,
    };
    let primary = (asr.model_dir.as_path(), asr.manifest_sha256.as_str());
    let (dir, expected_sha) = match device {
        DeviceKind::Cuda => primary,
        DeviceKind::Cpu => cpu.unwrap_or(primary),
    };

    let hash_started = Instant::now();
    let (manifest, _) = Manifest::load_known(dir, expected_sha, verified)
        .map_err(|e| LoadError::new(manifest_code(&e), e.to_string()))?;
    let hash_ms = elapsed_ms(hash_started);
    ensure_device(manifest.quantized, device)?;

    let parse_started = Instant::now();
    let vocab =
        Vocab::load(&dir.join("e2e_vocab.txt")).map_err(|e| LoadError::new("model_invalid", e))?;
    let filterbank = read_filterbank(&dir.join("mel_filterbank.f32"))?;
    let language = language_vector(&manifest, asr)?;
    let parse_ms = elapsed_ms(parse_started);
    Ok(ModelPackage {
        dir: dir.to_path_buf(),
        manifest,
        vocab,
        filterbank,
        language,
        hash_ms,
        parse_ms,
    })
}

fn ensure_device(quantized: bool, device: DeviceKind) -> Result<(), LoadError> {
    if quantized && device == DeviceKind::Cuda {
        return Err(LoadError::new(
            "model_wrong_device",
            "quantized GigaAM package is CPU-only; configure it as [asr].cpu_model_dir",
        ));
    }
    Ok(())
}

/// Всё, что делят полный и потоковый проходы: сессии, словарь и параметры.
pub(crate) struct Core {
    pub(crate) graphs: GraphSet,
    pub(crate) vocab: Vocab,
    pub(crate) mel: MelFrontend,
    pub(crate) filterbank: Vec<f32>,
    pub(crate) language: Vec<f32>,
    pub(crate) blank: u32,
    pub(crate) max_symbols: u32,
    pub(crate) frame_ms: i64,
}

/// Результат удачной попытки устройства.
struct Attempt {
    package: ModelPackage,
    graphs: GraphSet,
    outcome: CacheOutcome,
    warmup_ms: u32,
}

/// Порядок попыток устройств.
///
/// Неудачная CUDA-попытка возвращает `Err` уже без объекта: графы с общими
/// весами уничтожены до того, как начнётся CPU-путь, поэтому видеопамять двух
/// загрузок не складывается и не остаётся занятой после сбоя.
fn try_devices<T>(
    device: Device,
    cuda: impl FnOnce() -> Result<T, LoadError>,
    cpu: impl FnOnce() -> Result<T, LoadError>,
) -> Result<(T, Mode, Option<&'static str>), LoadError> {
    match device {
        Device::Cpu => Ok((cpu()?, Mode::Cpu, None)),
        Device::Gpu => Ok((cuda()?, Mode::Gpu, None)),
        Device::Auto => match cuda() {
            Ok(value) => Ok((value, Mode::Gpu, None)),
            Err(failure) => {
                tracing::warn!(
                    kind = "cuda_unavailable",
                    code = failure.code,
                    error = %failure.message,
                    "CUDA load failed, trying the CPU path"
                );
                let code = failure.code;
                let value = cpu()?;
                Ok((value, Mode::Cpu, Some(code)))
            }
        },
    }
}

/// Прогрев: секунда тишины через `whole`. Только здесь видно, что CUDA
/// действительно считает, — создание сессий ошибок провайдера не ловит.
fn warm_up(
    graphs: &mut GraphSet,
    manifest: &Manifest,
    filterbank: &[f32],
    language: &[f32],
    device: DeviceKind,
) -> Result<u32, LoadError> {
    let started = Instant::now();
    let mut mel = MelFrontend::new(filterbank.to_vec());
    let frames = mel.push(&vec![0i16; manifest.sample_rate as usize]);
    run_whole(graphs.whole_mut(), &frames, language).map_err(|e| {
        let text = e.to_string();
        LoadError::new(
            sessions::error_code(device, &text),
            format!("warm-up: {text}"),
        )
    })?;
    Ok(elapsed_ms(started))
}

fn cache_name(outcome: CacheOutcome) -> &'static str {
    match outcome {
        CacheOutcome::Hit => "hit",
        CacheOutcome::Built => "built",
        CacheOutcome::WriteFailed => "write_failed",
        CacheOutcome::Disabled => "disabled",
    }
}

/// Полный проход: `whole` с `context_frames = 0` и вектором языка.
fn run_whole(
    whole: &mut Session,
    mel: &[[f32; N_MELS]],
    language: &[f32],
) -> Result<(Vec<Vec<f32>>, usize), String> {
    let frames = mel.len();
    if frames == 0 {
        return Ok((Vec::new(), 0));
    }
    if language.len() != manifest::LANGUAGE_SLOTS as usize {
        return Err("language vector must have 32 slots".into());
    }
    // Граф ждёт [1, 64, frames]: сначала частотные бины, внутри — кадры.
    let mut audio: Vec<f16> = Vec::with_capacity(N_MELS * frames);
    for bin in 0..N_MELS {
        for frame in mel {
            audio.push(f16::from_f32(frame[bin]));
        }
    }
    let audio = Tensor::from_array(([1usize, N_MELS, frames], audio.into_boxed_slice()))
        .map_err(|e| format!("audio_signal: {e}"))?;
    let length =
        Tensor::from_array(([1usize], vec![frames as i64])).map_err(|e| format!("length: {e}"))?;
    let context =
        Tensor::from_array(([1usize], vec![0i64])).map_err(|e| format!("context: {e}"))?;
    let language = Tensor::from_array((
        [1usize, manifest::LANGUAGE_SLOTS as usize],
        language.to_vec().into_boxed_slice(),
    ))
    .map_err(|e| format!("language_vector: {e}"))?;
    let outputs = whole
        .run(ort::inputs![
            "audio_signal" => audio,
            "length" => length,
            "context_frames" => context,
            "language_vector" => language
        ])
        .map_err(|e| format!("whole: {e}"))?;
    let (shape, data) = outputs["encoded"]
        .try_extract_tensor::<f16>()
        .map_err(|e| format!("encoded: {e}"))?;
    let valid = outputs["encoded_len"]
        .try_extract_tensor::<i64>()
        .map_err(|e| format!("encoded_len: {e}"))?
        .1
        .first()
        .copied()
        .unwrap_or(0)
        .max(0) as usize;
    let frames = encoded_frames(shape, data)?;
    let valid = valid.min(frames.len());
    Ok((frames, valid))
}

/// Кадры энкодера в естественном порядке `[frames][1024]`.
///
/// Экспорт отдаёт `[1, frames, 1024]`; обратный порядок принимается на случай
/// другой ревизии пакета, как это делает эталон.
pub(crate) fn encoded_frames(shape: &[i64], data: &[f16]) -> Result<Vec<Vec<f32>>, String> {
    let dims: Vec<usize> = shape.iter().map(|d| (*d).max(0) as usize).collect();
    match dims.as_slice() {
        [1, _, ENC_DIM] => Ok(data
            .chunks(ENC_DIM)
            .map(|row| row.iter().map(|value| value.to_f32()).collect())
            .collect()),
        [1, ENC_DIM, frames] => {
            let frames = *frames;
            let mut out = vec![vec![0f32; ENC_DIM]; frames];
            for (frame, row) in out.iter_mut().enumerate() {
                for (dim, slot) in row.iter_mut().enumerate() {
                    *slot = data[dim * frames + frame].to_f32();
                }
            }
            Ok(out)
        }
        other => Err(format!("whole returned {other:?}")),
    }
}

fn read_filterbank(path: &Path) -> Result<Vec<f32>, LoadError> {
    let bytes = std::fs::read(path)
        .map_err(|e| LoadError::new("model_missing", format!("{}: {e}", path.display())))?;
    if bytes.len() != BINS * N_MELS * 4 {
        return Err(LoadError::new(
            "model_invalid",
            "invalid mel filterbank size",
        ));
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect())
}

fn language_vector(manifest: &Manifest, asr: &AsrConfig) -> Result<Vec<f32>, LoadError> {
    let code = asr.language_code();
    let slot = manifest.languages.get(code).ok_or_else(|| {
        LoadError::new(
            "language_unknown",
            format!("language {code} is not in the package"),
        )
    })?;
    let mut vector = vec![0f32; manifest::LANGUAGE_SLOTS as usize];
    vector[*slot as usize] = 1.0;
    Ok(vector)
}

fn manifest_code(error: &ManifestError) -> &'static str {
    match error {
        ManifestError::Sha256 { .. } | ManifestError::Payload { .. } => "model_mismatch",
        ManifestError::Io(_) => "model_missing",
        ManifestError::Parse(_) | ManifestError::Invalid(_) => "model_invalid",
    }
}

fn elapsed_ms(started: Instant) -> u32 {
    started.elapsed().as_millis().min(u32::MAX as u128) as u32
}

/// Занятая память устройства, МиБ. В контейнере это память всего устройства:
/// своего процесса `nvidia-smi` там не называет.
fn vram_used_mib() -> Option<u64> {
    let out = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=memory.used", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

/// Полный проход по сегменту.
pub struct GigaAsr {
    /// Графы держат сессии и общие веса вместе: сессии умирают первыми.
    pub(crate) core: Arc<Mutex<Core>>,
}

impl Asr for GigaAsr {
    fn canceller(&self) -> Arc<dyn Fn() + Send + Sync> {
        // Прогон ORT короткий (полный проход ≤ 0,4 с на 30 с звука), а
        // отменить его из другого потока нечем: живой алгоритм не ждёт дольше
        // `cancel_grace` и убивает движок.
        Arc::new(|| {})
    }

    fn reset_cancel(&mut self) {}

    fn decode(&mut self, pcm: &[i16]) -> Result<Decoded, &'static str> {
        let started = Instant::now();
        let mut core = self
            .core
            .lock()
            .map_err(|_| "inference_failed" as &'static str)?;
        let tokens = core.tokens(pcm).map_err(|_| "inference_failed")?;
        Ok(Decoded {
            text: core.vocab.text(&tokens),
            words: core.vocab.words(&tokens, core.frame_ms),
            decode_ms: elapsed_ms(started),
        })
    }
}

impl GigaAsr {
    /// Полный проход с токенами и кадрами: эталонный тест сравнивает их.
    pub fn tokens(&mut self, pcm: &[i16]) -> Result<Vec<Token>, String> {
        self.core
            .lock()
            .map_err(|_| "engine state is poisoned".to_string())?
            .tokens(pcm)
    }

    /// Текст токенов — для отчётов и эталонной сверки.
    pub fn text(&self, tokens: &[Token]) -> String {
        match self.core.lock() {
            Ok(core) => core.vocab.text(tokens),
            Err(_) => String::new(),
        }
    }
}

impl Core {
    /// Полный проход: мел, `whole`, жадная голова.
    pub(crate) fn tokens(&mut self, pcm: &[i16]) -> Result<Vec<Token>, String> {
        self.mel.reset();
        let mel = self.mel.push(pcm);
        if mel.is_empty() {
            return Ok(Vec::new());
        }
        let (encoded, valid) = run_whole(self.graphs.whole_mut(), &mel, &self.language)?;
        let encoded = &encoded[..valid];
        let shared = Arc::new(Mutex::new(Prediction::default()));
        let (decoder, joint) = self.graphs.head_mut();
        let mut predictor = GigaPredictor {
            decoder,
            shared: Arc::clone(&shared),
            blank: self.blank,
        };
        let mut joint = GigaJoint { joint, shared };
        rnnt::greedy(
            encoded,
            0,
            self.blank,
            self.max_symbols,
            &mut predictor,
            &mut joint,
        )
    }
}

/// Состояние предиктора, общее для двух половин головы.
///
/// `prev` живёт между вызовами жадного разбора: поток продолжает шаг с метки,
/// выданной на прошлом шаге, а готовое предсказание переиспользует, пока оно
/// не израсходовано меткой (как эталон `gigaam_ref.py`).
#[derive(Default)]
pub(crate) struct Prediction {
    pred: Option<Vec<f32>>,
    h: Vec<f32>,
    c: Vec<f32>,
    prev: Option<u32>,
    /// Метка выдана, но предиктор ещё не шагнул с ней: на границе шага
    /// предсказание пересчитывается, а не переиспользуется.
    needs_step: bool,
}

pub(crate) struct GigaPredictor<'a> {
    pub(crate) decoder: &'a mut Session,
    pub(crate) shared: Arc<Mutex<Prediction>>,
    pub(crate) blank: u32,
}

impl GigaPredictor<'_> {
    fn zeros(state: &[f32]) -> Vec<f32> {
        if state.len() == PRED_DIM {
            state.to_vec()
        } else {
            vec![0.0; PRED_DIM]
        }
    }
}

impl Predictor for GigaPredictor<'_> {
    fn step(&mut self, label: Option<u32>) -> Result<(), String> {
        let mut state = self
            .shared
            .lock()
            .map_err(|_| "predictor state is poisoned".to_string())?;
        // Поток начинает шаг без метки: готовое предсказание прошлого шага
        // переиспользуется, если последним действием была пустая метка. После
        // выданного токена предсказание относится к прошлой метке — его надо
        // пересчитать, как это делает эталон.
        if label.is_none() && state.pred.is_some() && !state.needs_step {
            return Ok(());
        }
        let given = label;
        let label = given.or(state.prev).unwrap_or(self.blank);
        let x = Tensor::from_array(([1usize, 1], vec![i64::from(label)]))
            .map_err(|e| format!("labels: {e}"))?;
        let hi = Tensor::from_array((
            [1usize, 1, PRED_DIM],
            Self::zeros(&state.h).into_boxed_slice(),
        ))
        .map_err(|e| format!("hi: {e}"))?;
        let ci = Tensor::from_array((
            [1usize, 1, PRED_DIM],
            Self::zeros(&state.c).into_boxed_slice(),
        ))
        .map_err(|e| format!("ci: {e}"))?;
        let outputs = self
            .decoder
            .run(ort::inputs!["x" => x, "hi" => hi, "ci" => ci])
            .map_err(|e| format!("decoder: {e}"))?;
        let dec = outputs["dec"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("dec: {e}"))?
            .1
            .to_vec();
        let ho = outputs["ho"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("ho: {e}"))?
            .1
            .to_vec();
        let co = outputs["co"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("co: {e}"))?
            .1
            .to_vec();
        state.pred = Some(dec);
        state.h = ho;
        state.c = co;
        state.needs_step = false;
        // Метка, с которой шагнул предиктор, становится предыдущей для
        // следующего вызова; пустая метка в начале потока её не заводит.
        if let Some(given) = given {
            state.prev = Some(given);
        }
        Ok(())
    }

    fn emitted(&mut self, label: u32) {
        if let Ok(mut state) = self.shared.lock() {
            state.prev = Some(label);
            state.needs_step = true;
        }
    }
}

pub(crate) struct GigaJoint<'a> {
    pub(crate) joint: &'a mut Session,
    pub(crate) shared: Arc<Mutex<Prediction>>,
}

impl Joint for GigaJoint<'_> {
    fn logits(&mut self, enc_frames: &[&[f32]]) -> Result<Vec<Vec<f32>>, String> {
        let state = self
            .shared
            .lock()
            .map_err(|_| "predictor state is poisoned".to_string())?;
        let pred = state
            .pred
            .as_ref()
            .ok_or_else(|| "joint before the predictor".to_string())?;
        let frames = enc_frames.len();
        let mut enc = Vec::with_capacity(ENC_DIM * frames);
        for dim in 0..ENC_DIM {
            for frame in enc_frames {
                let value = frame.get(dim).ok_or_else(|| {
                    format!("encoded frame has {} values, need {ENC_DIM}", frame.len())
                })?;
                enc.push(*value);
            }
        }
        let enc = Tensor::from_array(([1usize, ENC_DIM, frames], enc.into_boxed_slice()))
            .map_err(|e| format!("enc: {e}"))?;
        let dec = Tensor::from_array(([1usize, PRED_DIM, 1], pred.clone().into_boxed_slice()))
            .map_err(|e| format!("dec: {e}"))?;
        drop(state);
        let outputs = self
            .joint
            .run(ort::inputs!["enc" => enc, "dec" => dec])
            .map_err(|e| format!("joint: {e}"))?;
        let (shape, data) = outputs["joint"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("joint: {e}"))?;
        let classes = shape
            .last()
            .copied()
            .filter(|classes| *classes > 0)
            .ok_or_else(|| "joint output has no classes".to_string())?
            as usize;
        if data.len() != frames * classes {
            return Err(format!(
                "joint returned {} values for {frames} frames of {classes} classes",
                data.len()
            ));
        }
        Ok(data.chunks(classes).map(<[f32]>::to_vec).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OrderLog(std::sync::Arc<Mutex<Vec<&'static str>>>);

    impl OrderLog {
        fn push(&self, event: &'static str) {
            self.0.lock().unwrap().push(event);
        }
    }

    /// Объект неудачной CUDA-попытки: как графы с загруженными весами.
    struct GpuObjects(OrderLog);

    impl Drop for GpuObjects {
        fn drop(&mut self) {
            self.0.push("gpu_released");
        }
    }

    #[test]
    fn gpu_refuses_quantized_package_and_cpu_accepts_it() {
        let error = ensure_device(true, DeviceKind::Cuda).unwrap_err();
        assert_eq!(error.code, "model_wrong_device");
        assert!(error.message.contains("CPU-only"), "{error}");
        ensure_device(true, DeviceKind::Cpu).unwrap();
        ensure_device(false, DeviceKind::Cuda).unwrap();
    }

    #[test]
    fn cuda_failure_releases_gpu_objects_before_cpu() {
        let log = std::sync::Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let cuda_log = OrderLog(log.clone());
        let cpu_log = OrderLog(log.clone());
        let (value, mode, gpu_error) = try_devices::<String>(
            Device::Auto,
            || {
                cuda_log.push("gpu_uploaded");
                let _objects = GpuObjects(cuda_log);
                // Сбой прогрева: объекты снимаются вместе с выходом из попытки.
                Err(LoadError::new("cuda_ep_failed", "warm-up failed"))
            },
            || {
                cpu_log.push("cpu_started");
                Ok("cpu".to_owned())
            },
        )
        .unwrap();
        assert_eq!(value, "cpu");
        assert_eq!(mode, Mode::Cpu);
        assert_eq!(gpu_error, Some("cuda_ep_failed"));
        let log = log.lock().unwrap();
        let released = log.iter().position(|e| *e == "gpu_released").unwrap();
        let started = log.iter().position(|e| *e == "cpu_started").unwrap();
        assert!(released < started, "{log:?}");
    }

    #[test]
    fn gpu_only_does_not_fall_back_to_cpu() {
        let log = std::sync::Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let cpu_log = OrderLog(log.clone());
        let error = try_devices::<String>(
            Device::Gpu,
            || Err(LoadError::new("cuda_oom", "no memory")),
            || {
                cpu_log.push("cpu_started");
                Ok("cpu".to_owned())
            },
        )
        .unwrap_err();
        assert_eq!(error.code, "cuda_oom");
        assert!(log.lock().unwrap().is_empty(), "CPU path was not tried");
    }

    #[test]
    fn auto_stays_on_gpu_without_cpu_attempt() {
        let log = std::sync::Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let cpu_log = OrderLog(log.clone());
        let (value, mode, gpu_error) = try_devices::<String>(
            Device::Auto,
            || Ok("gpu".to_owned()),
            || {
                cpu_log.push("cpu_started");
                Ok("cpu".to_owned())
            },
        )
        .unwrap();
        assert_eq!(value, "gpu");
        assert_eq!(mode, Mode::Gpu);
        assert_eq!(gpu_error, None);
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn encoded_frames_accept_both_orders() {
        let mut flat: Vec<f16> = Vec::new();
        for frame in 0..2 {
            for dim in 0..ENC_DIM {
                flat.push(f16::from_f32((frame * ENC_DIM + dim) as f32));
            }
        }
        let straight = encoded_frames(&[1, 2, ENC_DIM as i64], &flat).unwrap();
        assert_eq!(straight.len(), 2);
        assert_eq!(straight[1][0], (ENC_DIM) as f32);
        let transposed = encoded_frames(&[1, ENC_DIM as i64, 2], &flat).unwrap();
        assert_eq!(transposed.len(), 2);
        // В обратном порядке данные лежат [dim][frame].
        assert_eq!(transposed[0][1], 2.0);
        assert_eq!(transposed[1][0], 1.0);
        assert!(encoded_frames(&[1, 3, 5], &[]).is_err());
    }
}
