//! Настоящий CPU-пакет int8: живой поток есть, окончательный текст совпадает с fp32.
//!
//! Ручной запуск требует `CANTERLOT_SPEECH_MODEL_DIR` (fp32),
//! `CANTERLOT_SPEECH_CPU_MODEL_DIR` (int8), `CANTERLOT_SPEECH_ORT` и
//! `CANTERLOT_SPEECH_CLIPS_DIR` с клипами `par_*.wav`. Без этих входов тест
//! печатает причину пропуска; `check.sh` настоящие модели не загружает.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use canterlot_speech::config::Config;
use canterlot_speech::engine::{Mode, Streamer};
use canterlot_speech::gigaam::GigaAsr;
use canterlot_speech::gigaam::manifest;
use canterlot_speech::probe::read_wav;

const CHILD: &str = "CANTERLOT_SPEECH_INT8_TEST_CHILD";
const OUTPUT: &str = "CANTERLOT_SPEECH_INT8_TEST_OUTPUT";

fn var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn sha(model: &Path) -> String {
    manifest::sha256_hex(&std::fs::read(model.join(manifest::MANIFEST_FILE)).unwrap())
}

fn config(model: &Path, cpu_model: Option<&Path>, library: &Path, cache: &Path) -> Config {
    let cpu = cpu_model
        .map(|dir| {
            format!(
                "cpu_model_dir = \"{}\"\ncpu_manifest_sha256 = \"{}\"\n",
                dir.display(),
                sha(dir)
            )
        })
        .unwrap_or_default();
    let text = format!(
        r#"
device = "cpu"
threads = 8
cache_dir = "{}"
[asr]
model_dir = "{}"
manifest_sha256 = "{}"
{}onnxruntime = "{}"
language = "auto"
[vad]
path = "unused.gguf"
sha256 = "{}"
"#,
        cache.display(),
        model.display(),
        sha(model),
        cpu,
        library.display(),
        "0".repeat(64)
    );
    Config::parse(&text).expect("config")
}

fn clips(dir: &Path) -> Vec<PathBuf> {
    let mut clips: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("clips directory")
        .map(|entry| entry.expect("clip entry").path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("par_") && name.ends_with(".wav"))
        })
        .collect();
    clips.sort();
    clips
}

fn inputs() -> Option<(PathBuf, PathBuf, PathBuf, Vec<PathBuf>)> {
    let (Some(model), Some(cpu_model), Some(library), Some(clips_dir)) = (
        var("CANTERLOT_SPEECH_MODEL_DIR"),
        var("CANTERLOT_SPEECH_CPU_MODEL_DIR"),
        var("CANTERLOT_SPEECH_ORT"),
        var("CANTERLOT_SPEECH_CLIPS_DIR"),
    ) else {
        eprintln!(
            "skip: CANTERLOT_SPEECH_MODEL_DIR, CANTERLOT_SPEECH_CPU_MODEL_DIR, CANTERLOT_SPEECH_ORT or CANTERLOT_SPEECH_CLIPS_DIR is not set"
        );
        return None;
    };
    let clips = clips(&clips_dir);
    if clips.is_empty() {
        eprintln!("skip: no par_*.wav clips");
        return None;
    }
    Some((model, cpu_model, library, clips))
}

fn comparable_text(text: &str) -> String {
    text.chars()
        .filter(|ch| ch.is_alphanumeric() || ch.is_whitespace() || matches!(ch, '-' | '\''))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn word_distance(want: &str, got: &str) -> (usize, usize) {
    let want = comparable_text(want);
    let got = comparable_text(got);
    let want: Vec<&str> = want.split_whitespace().collect();
    let got: Vec<&str> = got.split_whitespace().collect();
    let mut previous: Vec<usize> = (0..=got.len()).collect();
    for (i, left) in want.iter().enumerate() {
        let mut current = vec![i + 1];
        for (j, right) in got.iter().enumerate() {
            current.push(
                (previous[j + 1] + 1)
                    .min(current[j] + 1)
                    .min(previous[j] + usize::from(left != right)),
            );
        }
        previous = current;
    }
    (previous[got.len()], want.len())
}

#[test]
fn int8_cpu_stream_matches_fp32_final_text() {
    if inputs().is_none() {
        return;
    }
    // ONNX Runtime разрешает одно окружение на процесс: fp32 и int8 грузятся
    // в отдельных запусках этого же тестового бинарника.
    let dir = tempfile::tempdir().expect("comparison dir");
    let output = dir.path().join("fp32.json");
    for mode in ["fp32", "int8"] {
        let result = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "int8_cpu_child", "--nocapture"])
            .env(CHILD, mode)
            .env(OUTPUT, &output)
            .output()
            .expect("child test runs");
        assert!(
            result.status.success(),
            "{mode} child failed:\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn int8_cpu_child() {
    let Ok(mode) = std::env::var(CHILD) else {
        eprintln!("skip: child helper is run by int8_cpu_stream_matches_fp32_final_text");
        return;
    };
    let Some((model, cpu_model, library, clips)) = inputs() else {
        return;
    };
    let output = PathBuf::from(std::env::var_os(OUTPUT).expect("comparison output"));
    let cache = tempfile::tempdir().expect("cache");

    if mode == "fp32" {
        // Старое поведение без cpu_model_dir: полный fp32-проход без потока.
        let fp32_config = config(&model, None, &library, cache.path());
        let (mut fp32, stream, loaded) =
            GigaAsr::open_with_stream(&fp32_config, &[]).expect("fp32 engine loads");
        assert_eq!(loaded.mode, Mode::Cpu);
        assert!(!loaded.stream_available);
        assert!(stream.is_none(), "fp32 CPU must remain streamless");
        let mut expected = BTreeMap::new();
        for clip in &clips {
            let pcm = read_wav(clip).expect("clip reads");
            let tokens = fp32.tokens(&pcm).expect("fp32 decode");
            expected.insert(
                clip.file_name().unwrap().to_string_lossy().into_owned(),
                fp32.text(&tokens),
            );
        }
        std::fs::write(&output, serde_json::to_vec(&expected).unwrap()).expect("fp32 results");
        return;
    }
    assert_eq!(mode, "int8");
    let expected: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(&output).expect("fp32 results")).unwrap();
    let int8_config = config(&model, Some(&cpu_model), &library, cache.path());
    let (mut int8, stream, loaded) =
        GigaAsr::open_with_stream(&int8_config, &[]).expect("int8 engine loads");
    assert_eq!(loaded.mode, Mode::Cpu);
    assert!(loaded.stream_available);
    let mut stream = stream.expect("int8 CPU has streaming graphs");
    let mut edits = 0usize;
    let mut total_words = 0usize;

    for (index, clip) in clips.iter().enumerate() {
        let pcm = read_wav(clip).expect("clip reads");
        let tokens = int8.tokens(&pcm).expect("int8 decode");
        let got = int8.text(&tokens);
        let name = clip.file_name().unwrap().to_string_lossy();
        let want = expected.get(name.as_ref()).expect("fp32 text");
        // Квантование может изменить пунктуацию и запись числа (360 ↔
        // «триста шестьдесят»), поэтому сравниваем слова, а не кадры и байты.
        let (distance, count) = word_distance(want, &got);
        edits += distance;
        total_words += count;
        if distance != 0 {
            eprintln!("{name}: {distance} normalized text edits from fp32");
        }

        let id = stream.open(index as u64 + 1);
        let mut previous = Vec::new();
        let mut updates = 0usize;
        for packet in pcm.chunks(1_600) {
            let words = stream.feed(id, packet).expect("int8 stream feed");
            if !words.is_empty() && words != previous {
                updates += 1;
                previous = words;
            }
        }
        stream.close(id);
        assert!(updates > 0, "{name}: no tentative updates");
        eprintln!("{name}: tentative updates {updates}");
    }
    assert!(
        edits <= 2 && edits * 50 <= total_words,
        "int8 text drift is {edits} edits in {total_words} fp32 words"
    );
    eprintln!("text parity: {edits} normalized edits in {total_words} fp32 words");
}
