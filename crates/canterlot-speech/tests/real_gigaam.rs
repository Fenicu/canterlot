//! Настоящий пакет GigaAM на GPU.
//!
//! Запускается только вручную, когда заданы `CANTERLOT_SPEECH_MODEL_DIR`
//! (каталог пакета) и `CANTERLOT_SPEECH_ORT` (путь к `libonnxruntime.so.1.23.2`).
//! Без них тесты печатают причину пропуска и завершаются: в `check.sh` они не
//! ходят на видеокарту.
//!
//! `CANTERLOT_SPEECH_CACHE_DIR` задаёт каталог кэша графов; по умолчанию —
//! временный каталог теста.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use canterlot_speech::gigaam::cache::CacheOutcome;
use canterlot_speech::gigaam::manifest::{self, Manifest};
use canterlot_speech::gigaam::sessions::{
    DeviceKind, GraphSet, build_graphs, cuda_memory_info, init_runtime, open_session,
};
use canterlot_speech::gigaam::weights::SharedWeights;
use half::f16;

fn model_dir() -> Option<PathBuf> {
    std::env::var_os("CANTERLOT_SPEECH_MODEL_DIR").map(PathBuf::from)
}

fn ort_library() -> Option<PathBuf> {
    std::env::var_os("CANTERLOT_SPEECH_ORT").map(PathBuf::from)
}

fn skip(reason: &str) {
    eprintln!("skip: {reason}");
}

fn load_manifest(dir: &Path) -> Manifest {
    let path = dir.join(manifest::MANIFEST_FILE);
    let sha = manifest::sha256_hex(&std::fs::read(&path).expect("manifest.json"));
    Manifest::load(dir, &sha).expect("manifest loads")
}

/// Синтетический мел из фикстур: `[frames, 64]` fp32.
///
/// Фикстуры вкомпилированы: тестовый бинарник уезжает на другой хост.
fn fixture_mel() -> (Vec<f32>, usize) {
    const META: &[u8] = include_bytes!("fixtures/gigaam/synthetic.json");
    const MEL: &[u8] = include_bytes!("fixtures/gigaam/synthetic.mel.f32");
    let meta: serde_json::Value = serde_json::from_slice(META).expect("synthetic.json");
    let frames = meta["mel_frames"].as_u64().expect("mel_frames") as usize;
    let mel: Vec<f32> = MEL
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect();
    assert_eq!(mel.len(), frames * 64);
    (mel, frames)
}

/// Полный проход по синтетическому мелу: `encoded` числами и `encoded_len`.
fn run_whole(graphs: &mut GraphSet, mel: &[f32], frames: usize) -> (Vec<f16>, i64) {
    let audio = mel
        .iter()
        .map(|value| f16::from_f32(*value))
        .collect::<Vec<_>>();
    let audio = ort::value::Tensor::from_array(([1usize, 64, frames], audio.into_boxed_slice()))
        .expect("audio_signal");
    let length = ort::value::Tensor::from_array(([1usize], vec![frames as i64])).expect("length");
    let context = ort::value::Tensor::from_array(([1usize], vec![0i64])).expect("context_frames");
    let mut language = vec![0f32; 32];
    language[0] = 1.0;
    let language = ort::value::Tensor::from_array(([1usize, 32], language.into_boxed_slice()))
        .expect("language_vector");
    let outputs = graphs
        .whole
        .run(ort::inputs![
            "audio_signal" => audio,
            "length" => length,
            "context_frames" => context,
            "language_vector" => language
        ])
        .expect("whole runs");
    let encoded = outputs["encoded"]
        .try_extract_tensor::<f16>()
        .expect("encoded");
    let values = encoded.1.to_vec();
    let length = outputs["encoded_len"]
        .try_extract_tensor::<i64>()
        .expect("encoded_len")
        .1[0];
    (values, length)
}

/// Процессы, которые держат видеопамять по данным `nvidia-smi`.
///
/// В контейнере `--query-compute-apps` показывает PID хоста, а не PID
/// контейнера, поэтому свой процесс находится как новый среди чужих после
/// первого обращения к CUDA. Дальше его память сэмплируется напрямую.
fn vram_processes() -> std::collections::BTreeMap<u32, u64> {
    let output = std::process::Command::new("nvidia-smi")
        .args([
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ])
        .output();
    let Ok(output) = output else {
        return std::collections::BTreeMap::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(',').map(str::trim);
            let pid = parts.next()?.parse::<u32>().ok()?;
            let used = parts.next()?.parse::<u64>().ok()?;
            Some((pid, used))
        })
        .collect()
}

fn query_used(args: &[&str]) -> u64 {
    let out = std::process::Command::new("nvidia-smi").args(args).output();
    out.ok()
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()?
                .trim()
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

fn gpu_free() -> u64 {
    query_used(&["--query-gpu=memory.free", "--format=csv,noheader,nounits"])
}

/// Найти свой процесс среди чужих: он появился после первого обращения к CUDA.
fn own_process(before: &std::collections::BTreeMap<u32, u64>) -> u32 {
    for _ in 0..50 {
        let current = vram_processes();
        if let Some(pid) = current.keys().find(|pid| !before.contains_key(pid)) {
            return *pid;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("nvidia-smi does not show the test process");
}

/// Пик памяти одного процесса за время наблюдения.
struct VramProbe {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    pid: u32,
    base: u64,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl VramProbe {
    fn start(pid: u32) -> VramProbe {
        let base = vram_processes().get(&pid).copied().unwrap_or(0);
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(base));
        let thread_stop = Arc::clone(&stop);
        let thread_peak = Arc::clone(&peak);
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                let used = vram_processes().get(&pid).copied().unwrap_or(0);
                thread_peak.fetch_max(used, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        VramProbe {
            stop,
            peak,
            pid,
            base,
            handle: Some(handle),
        }
    }

    /// Пик и остаток сверх уровня до загрузки.
    fn finish(mut self) -> (u64, u64) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let end = vram_processes().get(&self.pid).copied().unwrap_or(0);
        (
            self.peak.load(Ordering::Relaxed).saturating_sub(self.base),
            end.saturating_sub(self.base),
        )
    }
}

/// Дождаться, пока процесс отпустит память до `target` МиБ.
fn wait_vram_release(pid: u32, target: u64) {
    for _ in 0..50 {
        let used = vram_processes().get(&pid).copied().unwrap_or(0);
        if used <= target + 64 {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!(
        "warning: process holds {} MiB, target {target} MiB",
        vram_processes().get(&pid).copied().unwrap_or(0)
    );
}

fn cache_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("cache dir")
}

/// Логи `tracing` в stderr: тест запускают вручную на чужом хосте.
fn init_logs() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing_subscriber::filter::LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .try_init();
}

#[test]
fn shared_initializer_survives_session_drop_order() {
    let (Some(dir), Some(library)) = (model_dir(), ort_library()) else {
        skip("CANTERLOT_SPEECH_MODEL_DIR or CANTERLOT_SPEECH_ORT is not set");
        return;
    };
    init_logs();
    let env = match init_runtime(&library) {
        Ok(env) => env,
        Err(e) => {
            panic!("runtime: {e}");
        }
    };
    let manifest = load_manifest(&dir);
    let memory_info = cuda_memory_info(&env, &manifest, &dir).expect("cuda memory info");
    let weights = SharedWeights::upload(&manifest, &dir, &memory_info).expect("shared weights");
    assert!(!weights.for_graph("e2e_decoder").is_empty());
    let graph = manifest.graph("e2e_decoder").expect("decoder");
    let first = open_session(
        &env,
        &dir.join(&graph.file),
        DeviceKind::Cuda,
        Some(&weights),
        None,
        "e2e_decoder",
        1,
    )
    .expect("first decoder");
    let mut second = open_session(
        &env,
        &dir.join(&graph.file),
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
        .expect("decoder runs after the sibling is dropped");
    assert!(outputs["dec"].try_extract_tensor::<f32>().is_ok());
    eprintln!(
        "shared initializer survived: {} tensors, {} MiB",
        weights.count(),
        weights.bytes() / (1 << 20)
    );
}

#[test]
fn real_gigaam_loads_shared_and_cached() {
    let (Some(dir), Some(library)) = (model_dir(), ort_library()) else {
        skip("CANTERLOT_SPEECH_MODEL_DIR or CANTERLOT_SPEECH_ORT is not set");
        return;
    };
    init_logs();
    let env = init_runtime(&library).expect("runtime");
    let started = Instant::now();
    let manifest = load_manifest(&dir);
    let parsed = started.elapsed();
    let (mel, frames) = fixture_mel();
    let cache = match std::env::var_os("CANTERLOT_SPEECH_CACHE_DIR") {
        Some(path) => {
            std::fs::create_dir_all(&path).expect("cache dir");
            None
        }
        None => Some(cache_dir()),
    };
    let cache_root = match &cache {
        Some(temp) => temp.path().to_path_buf(),
        None => PathBuf::from(std::env::var_os("CANTERLOT_SPEECH_CACHE_DIR").expect("cache")),
    };
    let cache_empty = std::fs::read_dir(cache_root.join("graphs"))
        .map(|entries| entries.count() == 0)
        .unwrap_or(true);
    let before = vram_processes();
    // Первое обращение к CUDA создаёт контекст процесса; без него «холодная»
    // и «теплая» загрузки начинались бы с разного уровня.
    let memory_info = cuda_memory_info(&env, &manifest, &dir).expect("cuda memory info");
    drop(memory_info);
    let pid = own_process(&before);
    let context = vram_processes().get(&pid).copied().unwrap_or(0);
    let probe = VramProbe::start(pid);
    let load = Instant::now();
    let (mut first, outcome) = build_graphs(
        &env,
        &manifest,
        &dir,
        &library,
        &cache_root,
        DeviceKind::Cuda,
        1,
    )
    .expect("cold load");
    let cold = load.elapsed();
    let (cold_peak, cold_end) = probe.finish();
    if cache_empty {
        assert_eq!(outcome, CacheOutcome::Built, "an empty cache must build");
    } else {
        assert_eq!(outcome, CacheOutcome::Hit, "an existing cache must be hit");
    }
    let (encoded_cold, len_cold) = run_whole(&mut first, &mel, frames);
    drop(first);
    wait_vram_release(pid, context);

    let probe = VramProbe::start(pid);
    let load = Instant::now();
    let (mut second, outcome) = build_graphs(
        &env,
        &manifest,
        &dir,
        &library,
        &cache_root,
        DeviceKind::Cuda,
        1,
    )
    .expect("cached load");
    let warm = load.elapsed();
    let (warm_peak, warm_end) = probe.finish();
    assert_eq!(outcome, CacheOutcome::Hit, "the cache must be reused");
    let (encoded_warm, len_warm) = run_whole(&mut second, &mel, frames);

    eprintln!(
        "load: parse {parsed:?}, first {outcome:?} {cold:?} (peak +{cold_peak} MiB, end +{cold_end} MiB), second {warm:?} (peak +{warm_peak} MiB, end +{warm_end} MiB), context {context} MiB, encoded_len {len_cold}, free before {} MiB",
        gpu_free()
    );
    assert_eq!(encoded_cold, encoded_warm, "cache changes the output");
    assert_eq!(len_cold, len_warm, "cache changes encoded_len");
    assert!(cold_peak <= 3_050, "first load peak +{cold_peak} MiB");
    assert!(warm_peak <= 3_050, "second load peak +{warm_peak} MiB");
    let spread = cold_end.abs_diff(warm_end);
    assert!(spread <= 64, "loads differ by {spread} MiB");
    eprintln!(
        "process vram: ours {} MiB as host pid {pid}",
        vram_processes().get(&pid).copied().unwrap_or(0)
    );
}
