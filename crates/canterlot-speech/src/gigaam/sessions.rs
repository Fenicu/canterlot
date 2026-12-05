//! Сессии ONNX Runtime для графов GigaAM.
//!
//! Графы GPU-пути строятся с общими весами из [`SharedWeights`] и полной
//! оптимизацией; готовые оптимизированные графы складываются в кэш. Загрузка
//! из кэша идёт с выключенной оптимизацией. CPU-путь грузит полный проход и
//! голову. Квантованный CPU-пакет дополнительно загружает потоковые графы:
//! int8 укладывает их шаг в бюджет живого хвоста.
//!
//! Ошибки загрузки названы кодами, чтобы движок мог отличить отсутствующую
//! библиотеку от нехватки видеопамяти и повторить загрузку на CPU. Битый или
//! чужой кэш загрузку не валит: он попадает в журнал как `cache_invalid`, а
//! графы собираются из исходных.

use std::path::Path;

use ort::environment::Environment;
use ort::ep::{self, ArenaExtendStrategy, cuda::ConvAlgorithmSearch};
use ort::memory::{AllocationDevice, Allocator, AllocatorType, MemoryInfo, MemoryType};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;

use super::cache::{self, CacheEntry, CacheOutcome};
use super::manifest::{self, Manifest};
use super::weights::{self, SharedWeights};

/// На чём строить сессии.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Cuda,
    Cpu,
}

impl DeviceKind {
    pub fn ep(self) -> &'static str {
        match self {
            DeviceKind::Cuda => "CUDAExecutionProvider",
            DeviceKind::Cpu => "CPUExecutionProvider",
        }
    }
}

/// Графы CPU-пути: полный проход и голова.
const CPU_GRAPHS: [&str; 3] = ["whole", "e2e_decoder", "e2e_joint"];

fn graphs_for(device: DeviceKind, quantized: bool) -> &'static [&'static str] {
    match device {
        DeviceKind::Cuda => &manifest::REQUIRED_GRAPHS,
        DeviceKind::Cpu if quantized => &manifest::REQUIRED_GRAPHS,
        DeviceKind::Cpu => &CPU_GRAPHS,
    }
}

/// Опции CUDA, которые входят в ключ кэша и в наблюдаемость.
pub const CUDA_EP_OPTIONS: &str =
    "cudnn_conv_algo_search=HEURISTIC;arena_extend_strategy=kSameAsRequested;intra_op_threads=1";

/// Опции провайдера: на CUDA — свои, на CPU — только число потоков.
pub fn ep_options(device: DeviceKind, threads: u32) -> String {
    match device {
        DeviceKind::Cuda => CUDA_EP_OPTIONS.to_owned(),
        DeviceKind::Cpu => format!("intra_op_threads={}", threads.max(1)),
    }
}

/// Сбой загрузки с именованным кодом.
#[derive(Debug, Clone)]
pub struct LoadError {
    pub code: &'static str,
    pub message: String,
}

impl LoadError {
    pub fn new(code: &'static str, message: impl Into<String>) -> LoadError {
        LoadError {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for LoadError {}

/// Загруженные графы: единственный владелец сессий и их общих весов.
///
/// Поля закрыты, а наружу отдаются только заимствования. Так сессию нельзя
/// отделить от весов, чьи CUDA-буферы она читает, и освободить веса раньше
/// сессии: порядок полей задаёт порядок освобождения — сессии, значения,
/// буферы, Runtime.
pub struct GraphSet {
    whole: Session,
    decoder: Session,
    joint: Session,
    /// Потоковые графы есть на GPU и на CPU с int8-пакетом.
    stream_frontend: Option<Session>,
    stream_step: Option<Session>,
    /// Общие веса: держатся ровно столько же, сколько сессии, и умирают после
    /// них. Наружу не отдаются: буферы весов читают все сессии набора.
    #[allow(dead_code, reason = "владение: сессии не должны пережить свои веса")]
    weights: Option<SharedWeights>,
    cache: Option<CacheEntry>,
}

impl GraphSet {
    /// Сессия полного прохода.
    pub fn whole(&self) -> &Session {
        &self.whole
    }

    /// Сессия полного прохода для запуска вывода.
    pub fn whole_mut(&mut self) -> &mut Session {
        &mut self.whole
    }

    /// Сессии предиктора и головы: их запускает жадный разбор.
    pub fn head_mut(&mut self) -> (&mut Session, &mut Session) {
        (&mut self.decoder, &mut self.joint)
    }

    /// Пара потоковых графов, если пакет и устройство их загрузили.
    pub fn stream(&self) -> Option<(&Session, &Session)> {
        match (&self.stream_frontend, &self.stream_step) {
            (Some(frontend), Some(step)) => Some((frontend, step)),
            _ => None,
        }
    }

    /// Пара потоковых графов для запуска вывода.
    pub fn stream_mut(&mut self) -> Option<(&mut Session, &mut Session)> {
        match (&mut self.stream_frontend, &mut self.stream_step) {
            (Some(frontend), Some(step)) => Some((frontend, step)),
            _ => None,
        }
    }

    /// Каталог кэша, из которого загружены графы.
    pub fn cache_dir(&self) -> Option<&Path> {
        self.cache.as_ref().map(|entry| entry.dir.as_path())
    }
}

/// Создать окружение ONNX Runtime из указанной библиотеки.
pub fn init_runtime(library: &Path) -> Result<Environment, LoadError> {
    let builder = ort::init_from(library).map_err(|e| {
        let code = match e {
            ort::LoadDynamicError::Dlopen { .. } | ort::LoadDynamicError::MissingApi { .. } => {
                "ort_core_missing"
            }
            _ => "ort_abi",
        };
        LoadError::new(code, e.to_string())
    })?;
    builder
        .build()
        .map_err(|e| LoadError::new("ort_abi", format!("environment: {e}")))
}

/// Ключ кэша по текущему окружению.
pub fn cache_key(
    manifest: &Manifest,
    library: &Path,
    device: DeviceKind,
    threads: u32,
) -> Result<cache::CacheKey, LoadError> {
    let version = weights::runtime_version(library)
        .ok_or_else(|| LoadError::new("ort_abi", "ONNX Runtime reports no version"))?;
    let sha = crate::config::file_sha256(library)
        .map_err(|e| LoadError::new("ort_core_missing", format!("{}: {e}", library.display())))?;
    Ok(cache::CacheKey {
        ort_version: version,
        ort_lib_sha256: sha,
        ep: device.ep(),
        ep_options: ep_options(device, threads),
        compute_capability: compute_capability(),
        manifest_sha256: manifest.sha256.clone(),
    })
}

/// Вычислительная способность первой видеокарты, например `7.0`.
pub fn compute_capability() -> String {
    let output = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=compute_cap", "--format=csv,noheader"])
        .output();
    match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .unwrap_or("unknown")
            .to_string(),
        _ => "unknown".to_string(),
    }
}

/// Построить графы и, на GPU, кэш оптимизированных графов.
pub fn build_graphs(
    env: &Environment,
    manifest: &Manifest,
    dir: &Path,
    library: &Path,
    cache_dir: &Path,
    device: DeviceKind,
    threads: u32,
) -> Result<(GraphSet, CacheOutcome), LoadError> {
    // CPU-путь идёт без кэша графов: оптимизатор ONNX Runtime не умеет
    // сериализовать граф, чьи большие тензоры лежат во внешнем `weights.bin`
    // («Protobuf serialization failed»), а делить веса на CPU незачем.
    if device == DeviceKind::Cpu {
        let build = GraphBuild {
            env,
            manifest,
            dir,
            weights: None,
            optimized: None,
            device,
            threads,
        };
        let sessions = build.create(graphs_for(device, manifest.quantized))?;
        return Ok((assemble(sessions, None, None), CacheOutcome::Disabled));
    }
    let key = cache_key(manifest, library, device, threads)?;
    if let Some(graphs) = load_cache(env, manifest, dir, &key, cache_dir, device, threads)? {
        return Ok((graphs, CacheOutcome::Hit));
    }
    build_and_publish(env, manifest, dir, cache_dir, &key, device, threads)
}

/// Всё общее для создания сессий одного набора графов.
struct GraphBuild<'a> {
    env: &'a Environment,
    manifest: &'a Manifest,
    dir: &'a Path,
    weights: Option<&'a SharedWeights>,
    optimized: Option<&'a Path>,
    device: DeviceKind,
    threads: u32,
}

impl GraphBuild<'_> {
    /// Создать сессии в порядке `graphs`.
    ///
    /// Сессии создаются по одной: замер T3 показал, что два потока (полный
    /// проход отдельно от потоковых графов) дают не выигрыш, а +0,8 с к
    /// загрузке из кэша, и видеопамяти не экономят.
    fn create(&self, graphs: &[&'static str]) -> Result<Vec<(&'static str, Session)>, LoadError> {
        let mut sessions = Vec::with_capacity(graphs.len());
        for graph in graphs {
            let path = self.dir.join(
                &self
                    .manifest
                    .graph(graph)
                    .expect("manifest is validated")
                    .file,
            );
            let target = self
                .optimized
                .map(|staging| staging.join(format!("{graph}.onnx")));
            let started = std::time::Instant::now();
            let session = open_session(
                self.env,
                path.as_path(),
                self.device,
                self.weights,
                target.as_deref(),
                graph,
                self.threads,
            )?;
            tracing::info!("session {graph}: {:?}", started.elapsed());
            sessions.push((*graph, session));
        }
        Ok(sessions)
    }
}

fn load_cache(
    env: &Environment,
    manifest: &Manifest,
    dir: &Path,
    key: &cache::CacheKey,
    cache_dir: &Path,
    device: DeviceKind,
    threads: u32,
) -> Result<Option<GraphSet>, LoadError> {
    let graphs = graphs_for(device, manifest.quantized);
    let entry = match cache::open(cache_dir, key, graphs) {
        Ok(Some(entry)) => entry,
        Ok(None) => return Ok(None),
        Err(e) => {
            tracing::warn!("cache_invalid: {e}");
            return Ok(None);
        }
    };
    // Ссылка на веса пакета могла пропасть при копировании каталога.
    if let Err(e) = cache::link_weights(&entry.dir, &dir.join(manifest::WEIGHTS_FILE)) {
        tracing::warn!("cache_invalid: weights link: {e}");
        return Ok(None);
    }
    let shared = match device {
        DeviceKind::Cuda => match cuda_memory_info(env, manifest, dir).and_then(|memory_info| {
            SharedWeights::upload_cached(dir, &entry, &memory_info)
                .map_err(|e| LoadError::new("cuda_ep_failed", format!("shared weights: {e}")))
        }) {
            Ok(weights) => Some(weights),
            Err(e) => {
                tracing::warn!("cache_invalid: shared weights: {e}");
                return Ok(None);
            }
        },
        DeviceKind::Cpu => None,
    };
    let created = {
        let build = GraphBuild {
            env,
            manifest,
            dir: &entry.dir,
            weights: shared.as_ref(),
            optimized: None,
            device,
            threads,
        };
        build.create(graphs)
    };
    match created {
        Ok(sessions) => {
            if let Some(weights) = &shared {
                tracing::info!(
                    "graph cache hit: {}, {} shared tensors, {} MiB",
                    entry.dir.display(),
                    weights.count(),
                    weights.bytes() / (1 << 20)
                );
            } else {
                tracing::info!("graph cache hit: {}", entry.dir.display());
            }
            Ok(Some(assemble(sessions, shared, Some(entry))))
        }
        Err(e) => {
            tracing::warn!("cache_invalid: {e}");
            Ok(None)
        }
    }
}

fn build_and_publish(
    env: &Environment,
    manifest: &Manifest,
    dir: &Path,
    cache_dir: &Path,
    key: &cache::CacheKey,
    device: DeviceKind,
    threads: u32,
) -> Result<(GraphSet, CacheOutcome), LoadError> {
    let dest = cache_path(cache_dir, key);
    let staging = cache::staging_dir(cache_dir, key);
    let _ = std::fs::remove_dir_all(&staging);
    let prepared = std::fs::create_dir_all(&staging)
        .and_then(|()| cache::link_weights(&staging, &dir.join(manifest::WEIGHTS_FILE)));
    let staging_ok = match prepared {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("cache_write_failed: {}: {e}", staging.display());
            false
        }
    };
    let shared = upload_weights(env, manifest, dir, device)?;
    let created = create_sessions(&staging, staging_ok, |optimized| {
        GraphBuild {
            env,
            manifest,
            dir,
            weights: shared.as_ref(),
            optimized,
            device,
            threads,
        }
        .create(graphs_for(device, manifest.quantized))
    })?;
    if !created.saved {
        return Ok((
            assemble(created.sessions, shared, None),
            CacheOutcome::WriteFailed,
        ));
    }
    let sessions = created.sessions;
    let outcome = match cache::build_map(
        manifest,
        dir,
        &staging,
        graphs_for(device, manifest.quantized),
        key,
    ) {
        Ok(_) => match cache::publish_atomic(&staging, &dest) {
            Ok(()) => CacheOutcome::Built,
            Err(e) => {
                tracing::warn!("cache_write_failed: publish {}: {e}", dest.display());
                CacheOutcome::WriteFailed
            }
        },
        Err(e) => {
            tracing::warn!("cache_write_failed: {}: {e}", staging.display());
            CacheOutcome::WriteFailed
        }
    };
    if outcome == CacheOutcome::WriteFailed {
        let _ = std::fs::remove_dir_all(&staging);
    }
    // Сессии с полной оптимизацией для потоковых графов ORT 1.23.2 отдают
    // неверную раскладку (Mul на conv_module), а сохранённый граф с картой
    // инициализаторов работает. Поэтому холодная загрузка сразу читает
    // опубликованный кэш так же, как попадание в него: первый и последующие
    // прогоны идут по одному и тому же графу.
    drop(sessions);
    drop(shared);
    if outcome == CacheOutcome::Built
        && let Some(graphs) = load_cache(env, manifest, dir, key, cache_dir, device, threads)?
    {
        return Ok((graphs, outcome));
    }
    if outcome == CacheOutcome::Built {
        tracing::warn!("cache_invalid: published graphs did not load, using the source graphs");
    }
    // Кэш не записался или не прочитался: источник без оптимизации — он верен
    // для потока, хотя и грузится дольше.
    let shared = upload_weights(env, manifest, dir, device)?;
    let sessions = GraphBuild {
        env,
        manifest,
        dir,
        weights: shared.as_ref(),
        optimized: None,
        device,
        threads,
    }
    .create(graphs_for(device, manifest.quantized))?;
    let outcome = if outcome == CacheOutcome::Built {
        CacheOutcome::WriteFailed
    } else {
        outcome
    };
    Ok((assemble(sessions, shared, None), outcome))
}

/// Результат создания сессий.
#[derive(Debug)]
struct Created<S> {
    sessions: Vec<(&'static str, S)>,
    /// Сессии созданы с сохранением оптимизированных графов.
    saved: bool,
}

/// Создать сессии, откатываясь от сохранения оптимизированных графов.
///
/// `staging_ok` — удалось ли подготовить каталог кэша. Если сохранение
/// оптимизированного графа сорвалось (например, кончилось место), временный
/// каталог удаляется, и сессии строятся из исходных графов без сохранения:
/// движок получает рабочие сессии и `WriteFailed`, а не отказ загрузки и не
/// принудительный CPU-путь.
fn create_sessions<S>(
    staging: &Path,
    staging_ok: bool,
    create: impl Fn(Option<&Path>) -> Result<Vec<(&'static str, S)>, LoadError>,
) -> Result<Created<S>, LoadError> {
    match create(staging_ok.then_some(staging)) {
        Ok(sessions) => Ok(Created {
            sessions,
            saved: staging_ok,
        }),
        Err(failure) if staging_ok => {
            tracing::warn!(
                kind = "cache_write_failed",
                path = %staging.display(),
                error = %failure,
                "saving an optimized graph failed, building from the source graphs"
            );
            let _ = std::fs::remove_dir_all(staging);
            let sessions = create(None)?;
            Ok(Created {
                sessions,
                saved: false,
            })
        }
        Err(failure) => Err(failure),
    }
}

/// Общие веса для сессий: на GPU загружаются один раз, на CPU их нет.
fn upload_weights(
    env: &Environment,
    manifest: &Manifest,
    dir: &Path,
    device: DeviceKind,
) -> Result<Option<SharedWeights>, LoadError> {
    match device {
        DeviceKind::Cuda => {
            let memory_info = cuda_memory_info(env, manifest, dir)?;
            Ok(Some(
                SharedWeights::upload(manifest, dir, &memory_info).map_err(|e| {
                    LoadError::new("cuda_ep_failed", format!("shared weights: {e}"))
                })?,
            ))
        }
        DeviceKind::Cpu => Ok(None),
    }
}

/// Запись о памяти CUDA-аллокатора сессии.
///
/// ONNX Runtime сравнивает её с записью тензора при добавлении инициализатора
/// и не делит тензоры между разными устройствами, поэтому берём её у
/// CUDA-провайдера, а не собираем вручную.
pub fn cuda_memory_info(
    env: &Environment,
    manifest: &Manifest,
    dir: &Path,
) -> Result<MemoryInfo<'static>, LoadError> {
    let path = dir.join(
        &manifest
            .graph("e2e_decoder")
            .expect("manifest is validated")
            .file,
    );
    let bootstrap = open_session(env, &path, DeviceKind::Cuda, None, None, "e2e_decoder", 1)?;
    let wanted = MemoryInfo::new(
        AllocationDevice::CUDA,
        0,
        AllocatorType::Device,
        MemoryType::Default,
    )
    .map_err(|e| LoadError::new("cuda_ep_failed", format!("memory info: {e}")))?;
    let allocator = Allocator::new(&bootstrap, wanted)
        .map_err(|e| LoadError::new("cuda_ep_failed", format!("allocator: {e}")))?;
    let info = allocator.memory_info().to_owned();
    drop(allocator);
    drop(bootstrap);
    Ok(info)
}

/// Собрать набор из созданных сессий.
fn assemble(
    sessions: Vec<(&'static str, Session)>,
    weights: Option<SharedWeights>,
    cache: Option<CacheEntry>,
) -> GraphSet {
    let mut slots: [Option<Session>; 5] = [None, None, None, None, None];
    for (name, session) in sessions {
        let index = manifest::REQUIRED_GRAPHS
            .iter()
            .position(|graph| *graph == name)
            .expect("graph names come from the manifest constants");
        slots[index] = Some(session);
    }
    let [whole, frontend, step, decoder, joint] = slots;
    GraphSet {
        whole: whole.expect("whole is always built"),
        decoder: decoder.expect("decoder is always built"),
        joint: joint.expect("joint is always built"),
        stream_frontend: frontend,
        stream_step: step,
        weights,
        cache,
    }
}

/// Создать одну сессию графа с общими весами (или без них).
///
/// Наружу не отдаётся: сессия читает CUDA-буферы весов, поэтому её можно
/// создавать только внутри набора, который держит веса живыми.
fn open_session(
    env: &Environment,
    path: &Path,
    device: DeviceKind,
    weights: Option<&SharedWeights>,
    optimized: Option<&Path>,
    graph: &str,
    threads: u32,
) -> Result<Session, LoadError> {
    let mut builder = Session::builder(env).map_err(|e| wrap(device, graph, e))?;
    let level = match optimized {
        Some(_) => GraphOptimizationLevel::All,
        // На CPU потоковые графы требуют полной оптимизации: без неё ORT
        // падает вокруг self_attn, а Level1 делает шаг слишком медленным.
        None if device == DeviceKind::Cpu && graph.starts_with("stream_") => {
            GraphOptimizationLevel::All
        }
        None => GraphOptimizationLevel::Disable,
    };
    builder = builder
        .with_optimization_level(level)
        .map_err(|e| wrap(device, graph, e))?;
    // Один поток на время создания: так быстрее готовится граф, а тяжёлая
    // работа всё равно на видеокарте. На CPU потоков столько, сколько задано
    // в конфигурации: там же идёт и вывод.
    builder = builder
        .with_intra_threads(match device {
            DeviceKind::Cuda => 1,
            DeviceKind::Cpu => threads.max(1) as usize,
        })
        .map_err(|e| wrap(device, graph, e))?;
    builder = match device {
        DeviceKind::Cuda => builder.with_execution_providers([ep::CUDA::default()
            .with_conv_algorithm_search(ConvAlgorithmSearch::Heuristic)
            .with_arena_extend_strategy(ArenaExtendStrategy::SameAsRequested)
            .build()]),
        DeviceKind::Cpu => builder.with_execution_providers([ep::CPU::default().build()]),
    }
    .map_err(|e| wrap(device, graph, e))?;
    if let Some(weights) = weights {
        for (name, value) in weights.for_graph(graph) {
            builder = builder
                .with_initializer(name.clone(), value)
                .map_err(|e| wrap(device, graph, e))?;
        }
    }
    if let Some(path) = optimized {
        builder = builder
            .with_optimized_model_path(path)
            .map_err(|e| wrap(device, graph, e))?;
    }
    builder
        .commit_from_file(path)
        .map_err(|e| wrap(device, graph, e))
}

fn wrap(device: DeviceKind, graph: &str, error: impl std::fmt::Display) -> LoadError {
    let text = error.to_string();
    LoadError::new(error_code(device, &text), format!("{graph}: {text}"))
}

/// Нехватка памяти отличается от прочих сбоев провайдера.
pub fn error_code(device: DeviceKind, message: &str) -> &'static str {
    let text = message.to_ascii_lowercase();
    if text.contains("out of memory")
        || text.contains("cuda failure 2")
        || text.contains("cudaerrormemoryallocation")
        || text.contains("cublas_status_alloc_failed")
        || text.contains("cudnn_status_alloc_failed")
    {
        return "cuda_oom";
    }
    match device {
        DeviceKind::Cuda => "cuda_ep_failed",
        DeviceKind::Cpu => "graph_failed",
    }
}

/// Каталог кэша конкретного ключа.
pub fn cache_path(cache_dir: &Path, key: &cache::CacheKey) -> std::path::PathBuf {
    cache_dir.join("graphs").join(key.dir_name())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::gigaam::cache::testutil::tiny_model;

    /// Синтетический пакет: пять одинаковых Identity-графов.
    fn package() -> (tempfile::TempDir, Manifest) {
        let dir = tempfile::tempdir().unwrap();
        let graph = tiny_model();
        let mut files = serde_json::Map::new();
        let mut graphs = serde_json::Map::new();
        for name in manifest::REQUIRED_GRAPHS {
            let file = format!("{name}.onnx");
            std::fs::write(dir.path().join(&file), &graph).unwrap();
            files.insert(
                file.clone(),
                serde_json::Value::String(manifest::sha256_hex(&graph)),
            );
            graphs.insert(
                name.to_string(),
                serde_json::json!({"file": file, "inputs": ["x"], "outputs": ["y"]}),
            );
        }
        let weights = vec![0u8; 64];
        std::fs::write(dir.path().join(manifest::WEIGHTS_FILE), &weights).unwrap();
        files.insert(
            manifest::WEIGHTS_FILE.to_string(),
            serde_json::Value::String(manifest::sha256_hex(&weights)),
        );
        let json = serde_json::json!({
            "format": 1,
            "model_id": "test",
            "source": {"checkpoint_sha256": "0".repeat(64), "gigaam_commit": "test"},
            "sample_rate": 16000,
            "mel": {"n_fft": 320, "win": 320, "hop": 160, "n_mels": 64, "floor": 1e-9},
            "chunk_ms": 320,
            "step_mel_frames": 32,
            "encoder_frame_ms": 40,
            "first_step_samples": 5280,
            "step_samples": 5120,
            "vocab_size": 4,
            "blank_id": 4,
            "max_symbols": 3,
            "languages": {"auto": 0, "ru": 1},
            "graphs": graphs,
            "initializers": [],
            "stream_frontend_caches": [],
            "stream_caches": [],
            "files": files,
        });
        let bytes = serde_json::to_vec(&json).unwrap();
        std::fs::write(dir.path().join(manifest::MANIFEST_FILE), &bytes).unwrap();
        let manifest = Manifest::load(dir.path(), &manifest::sha256_hex(&bytes)).unwrap();
        (dir, manifest)
    }

    fn ort_library() -> Option<std::path::PathBuf> {
        let path = std::env::var_os("CANTERLOT_SPEECH_ORT")?;
        Some(std::path::PathBuf::from(path))
    }

    fn identity_output(graphs: &mut GraphSet) -> Vec<f32> {
        let value = ort::value::Tensor::from_array(([1usize], vec![2.5f32])).unwrap();
        let outputs = graphs.whole_mut().run(ort::inputs!["x" => value]).unwrap();
        let tensor = outputs["y"].try_extract_tensor::<f32>().unwrap();
        tensor.1.to_vec()
    }

    /// Каталог, в который нельзя писать: права 0o500, а под root — путь под
    /// обычным файлом.
    fn unwritable(root: &Path) -> std::path::PathBuf {
        if unsafe { libc::geteuid() } == 0 {
            let file = root.join("not-a-dir");
            std::fs::write(&file, b"x").unwrap();
            file.join("cache")
        } else {
            let dir = root.join("read-only");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            dir
        }
    }

    #[test]
    fn cpu_loads_stream_graphs_only_for_quantized_package() {
        assert_eq!(graphs_for(DeviceKind::Cpu, false), CPU_GRAPHS);
        assert_eq!(graphs_for(DeviceKind::Cpu, true), manifest::REQUIRED_GRAPHS);
        assert_eq!(
            graphs_for(DeviceKind::Cuda, false),
            manifest::REQUIRED_GRAPHS
        );
    }

    #[test]
    fn initializer_overrides_the_model_copy() {
        let Some(library) = ort_library() else {
            eprintln!("skip: CANTERLOT_SPEECH_ORT is not set, no ONNX Runtime");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiny.onnx");
        std::fs::write(
            &path,
            crate::gigaam::cache::testutil::external_initializer_model(),
        )
        .unwrap();
        std::fs::write(dir.path().join("w.bin"), 1.0f32.to_le_bytes()).unwrap();
        let env = init_runtime(&library).unwrap();
        let value = std::sync::Arc::new(
            ort::value::Tensor::from_array(([1usize], vec![2.0f32]))
                .unwrap()
                .into_dyn(),
        );
        let mut session = Session::builder(&env)
            .unwrap()
            .with_optimization_level(GraphOptimizationLevel::Disable)
            .unwrap()
            .with_initializer("w", value)
            .unwrap()
            .commit_from_file(&path)
            .unwrap();
        let inputs: Vec<(
            std::borrow::Cow<'_, str>,
            ort::session::SessionInputValue<'_>,
        )> = Vec::new();
        let outputs = session.run(inputs).unwrap();
        let y = outputs["y"].try_extract_tensor::<f32>().unwrap().1.to_vec();
        assert_eq!(
            y,
            vec![2.0],
            "the model copy won over the added initializer"
        );
    }

    #[test]
    fn unwritable_cache_dir_gives_write_failed() {
        let Some(library) = ort_library() else {
            eprintln!(
                "skip: CANTERLOT_SPEECH_ORT is not set, no ONNX Runtime for the CPU cache test"
            );
            return;
        };
        let (model, manifest) = package();
        let env = init_runtime(&library).unwrap();
        let root = tempfile::tempdir().unwrap();
        let cache = unwritable(root.path());
        let (mut graphs, outcome) = build_graphs(
            &env,
            &manifest,
            model.path(),
            &library,
            &cache,
            DeviceKind::Cpu,
            1,
        )
        .unwrap();
        assert_eq!(outcome, CacheOutcome::WriteFailed);
        assert_eq!(identity_output(&mut graphs), vec![2.5]);
        let _ = std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o700));
    }

    #[test]
    fn cache_is_built_then_hit() {
        let Some(library) = ort_library() else {
            eprintln!("skip: CANTERLOT_SPEECH_ORT is not set, no ONNX Runtime for the cache test");
            return;
        };
        let (model, manifest) = package();
        let env = init_runtime(&library).unwrap();
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let (mut first, outcome) = build_graphs(
            &env,
            &manifest,
            model.path(),
            &library,
            &cache,
            DeviceKind::Cpu,
            1,
        )
        .unwrap();
        assert_eq!(outcome, CacheOutcome::Built);
        let output = identity_output(&mut first);
        drop(first);
        let (mut second, outcome) = build_graphs(
            &env,
            &manifest,
            model.path(),
            &library,
            &cache,
            DeviceKind::Cpu,
            1,
        )
        .unwrap();
        assert_eq!(outcome, CacheOutcome::Hit);
        assert_eq!(identity_output(&mut second), output);
        let entry = second
            .cache_dir()
            .expect("hit has a cache dir")
            .to_path_buf();
        assert!(entry.join(super::super::cache::INITIALIZERS_FILE).is_file());
        assert!(entry.join(manifest::WEIGHTS_FILE).exists());
    }

    /// Сбой сохранения оптимизированного графа: каталог кэша убирается, а
    /// сессии собираются из исходных графов, без второго шанса на запись.
    #[test]
    fn failed_graph_save_retries_from_the_source_graphs() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("whole.onnx"), b"half saved").unwrap();
        let calls = std::cell::RefCell::new(Vec::new());
        let created = create_sessions::<u8>(&staging, true, |optimized| {
            calls
                .borrow_mut()
                .push(optimized.map(std::path::Path::to_path_buf));
            match optimized {
                Some(_) => Err(LoadError::new("graph_failed", "No space left on device")),
                None => Ok(vec![("whole", 1u8), ("decoder", 2u8)]),
            }
        })
        .unwrap();
        assert!(!created.saved, "the cache write must be reported as failed");
        assert_eq!(created.sessions, vec![("whole", 1u8), ("decoder", 2u8)]);
        assert!(!staging.exists(), "staging survived the rollback");
        let calls = calls.into_inner();
        assert_eq!(calls.len(), 2, "one failed save and one plain retry");
        assert_eq!(calls[0].as_deref(), Some(staging.as_path()));
        assert!(calls[1].is_none(), "the retry must not save graphs");
    }

    /// Без подготовленного каталога кэша сбой создания сессии — настоящий
    /// сбой загрузки, повторять его с другими опциями нечем.
    #[test]
    fn graph_failure_without_staging_is_fatal() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        let calls = std::cell::Cell::new(0);
        let error = create_sessions::<u8>(&staging, false, |optimized| {
            calls.set(calls.get() + 1);
            assert!(optimized.is_none(), "nothing may be saved without staging");
            Err(LoadError::new("cuda_oom", "out of memory"))
        })
        .unwrap_err();
        assert_eq!(error.code, "cuda_oom");
        assert_eq!(calls.get(), 1, "a failure without staging is not retried");
    }

    /// T1: значения, добавленные в сессию, живут, пока живы веса, а соседняя
    /// сессия переживает удаление первой.
    #[test]
    fn shared_initializer_survives_session_drop_order() {
        let (Some(dir), Some(library)) = (
            std::env::var_os("CANTERLOT_SPEECH_MODEL_DIR").map(std::path::PathBuf::from),
            ort_library(),
        ) else {
            eprintln!(
                "skip: CANTERLOT_SPEECH_MODEL_DIR or CANTERLOT_SPEECH_ORT is not set, no real model"
            );
            return;
        };
        let env = init_runtime(&library).unwrap();
        let bytes = std::fs::read(dir.join(manifest::MANIFEST_FILE)).unwrap();
        let manifest = Manifest::load(&dir, &manifest::sha256_hex(&bytes)).unwrap();
        let memory_info = cuda_memory_info(&env, &manifest, &dir).unwrap();
        let weights = SharedWeights::upload(&manifest, &dir, &memory_info).unwrap();
        assert!(!weights.for_graph("e2e_decoder").is_empty());
        let graph = manifest.graph("e2e_decoder").unwrap();
        let path = dir.join(&graph.file);
        let first = open_session(
            &env,
            &path,
            DeviceKind::Cuda,
            Some(&weights),
            None,
            "e2e_decoder",
            1,
        )
        .expect("first decoder");
        let mut second = open_session(
            &env,
            &path,
            DeviceKind::Cuda,
            Some(&weights),
            None,
            "e2e_decoder",
            1,
        )
        .expect("second decoder");
        drop(first);
        let labels = ort::value::Tensor::from_array(([1usize, 1], vec![0i64])).expect("labels");
        let hidden =
            ort::value::Tensor::from_array(([1usize, 1, 320], vec![0f32; 320].into_boxed_slice()))
                .expect("hidden");
        let cell =
            ort::value::Tensor::from_array(([1usize, 1, 320], vec![0f32; 320].into_boxed_slice()))
                .expect("cell");
        let outputs = second
            .run(ort::inputs!["x" => labels, "hi" => hidden, "ci" => cell])
            .expect("the decoder runs after its sibling is dropped");
        assert!(outputs["dec"].try_extract_tensor::<f32>().is_ok());
    }
}
