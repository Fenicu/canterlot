//! Настоящий пакет GigaAM: полный проход сверяется с эталоном.
//!
//! Запускается только вручную, когда заданы `CANTERLOT_SPEECH_MODEL_DIR`
//! (каталог пакета), `CANTERLOT_SPEECH_ORT` (путь к `libonnxruntime.so.1.23.2`)
//! и `CANTERLOT_SPEECH_REFERENCE` (файл `reference.json` из экспорта). Клипы
//! берутся из `CANTERLOT_SPEECH_CLIPS_DIR` или из каталога рядом с эталоном.
//! В `check.sh` тест печатает причину пропуска и не трогает видеокарту.
//!
//! Сверяются токены **и** кадры: по тексту расхождение кадров незаметно, а
//! именно оно ломает время слов.

use std::path::{Path, PathBuf};

use canterlot_speech::config::Config;
use canterlot_speech::engine::Mode;
use canterlot_speech::gigaam::GigaAsr;
use canterlot_speech::gigaam::manifest;
use canterlot_speech::probe::read_wav;

fn var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn skip(reason: &str) {
    eprintln!("skip: {reason}");
}

/// Конфигурация без VAD: полному проходу он не нужен.
fn config(model: &Path, library: &Path, cache: &Path) -> Config {
    let sha = manifest::sha256_hex(&std::fs::read(model.join(manifest::MANIFEST_FILE)).unwrap());
    let device = std::env::var("CANTERLOT_SPEECH_DEVICE").unwrap_or_else(|_| "auto".to_owned());
    let text = format!(
        r#"
device = "{device}"
cache_dir = "{}"
[asr]
model_dir = "{}"
manifest_sha256 = "{sha}"
onnxruntime = "{}"
language = "auto"
[vad]
path = "unused.gguf"
sha256 = "{}"
"#,
        cache.display(),
        model.display(),
        library.display(),
        "0".repeat(64)
    );
    Config::parse(&text).expect("config")
}

#[test]
fn full_pass_matches_reference() {
    let (Some(model), Some(library), Some(reference)) = (
        var("CANTERLOT_SPEECH_MODEL_DIR"),
        var("CANTERLOT_SPEECH_ORT"),
        var("CANTERLOT_SPEECH_REFERENCE"),
    ) else {
        skip(
            "CANTERLOT_SPEECH_MODEL_DIR, CANTERLOT_SPEECH_ORT or CANTERLOT_SPEECH_REFERENCE is not set",
        );
        return;
    };
    let clips = var("CANTERLOT_SPEECH_CLIPS_DIR")
        .or_else(|| reference.parent().map(Path::to_path_buf))
        .expect("clips directory");
    let cases: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&reference).expect("reference.json"))
            .expect("reference.json");
    // Кэш графов можно вынести, чтобы не собирать его на каждом прогоне.
    let configured = var("CANTERLOT_SPEECH_CACHE_DIR");
    let holder = configured
        .is_none()
        .then(|| tempfile::tempdir().expect("cache dir"));
    let cache = match &holder {
        Some(temp) => temp.path().to_path_buf(),
        None => {
            let path = configured.expect("cache dir");
            std::fs::create_dir_all(&path).expect("cache dir");
            path
        }
    };
    let config = config(&model, &library, &cache);
    let (mut asr, loaded) = GigaAsr::open(&config, &[]).expect("engine loads");
    eprintln!(
        "loaded: {:?}, cache {:?}, load {} ms (parse {} + sessions {} + warm-up {})",
        loaded.mode,
        loaded.cache,
        loaded.load_ms,
        loaded.parse_ms,
        loaded.sessions_ms,
        loaded.warmup_ms
    );
    if std::env::var("CANTERLOT_SPEECH_DEVICE").as_deref() != Ok("cpu") {
        assert_eq!(loaded.mode, Mode::Gpu, "CUDA was expected");
    }

    let mut checked = 0;
    let mut total = 0usize;
    let mut shifted = 0usize;
    for case in &cases {
        let clip = case["clip"].as_str().expect("clip");
        let pcm = read_wav(&clips.join(clip)).expect("clip reads");
        let tokens = asr.tokens(&pcm).expect("decode");
        let got: Vec<(u64, u64)> = tokens
            .iter()
            .map(|token| (u64::from(token.id), u64::from(token.frame)))
            .collect();
        let want: Vec<(u64, u64)> = case["full"]["tokens"]
            .as_array()
            .expect("reference tokens")
            .iter()
            .map(|pair| {
                (
                    pair[0].as_u64().expect("token id"),
                    pair[1].as_u64().expect("token frame"),
                )
            })
            .collect();
        assert_eq!(got.len(), want.len(), "{clip}: token count");
        let mut local = 0usize;
        for (index, ((id, frame), (want_id, want_frame))) in got.iter().zip(&want).enumerate() {
            assert_eq!(id, want_id, "{clip}: token {index} id");
            // Кадр — 40-мс бин эмиссии; мел во float32 расходится с эталоном
            // на 5e-6, и у границы округления fp16 один бин уплывает. Больше
            // одного бина — уже ошибка, а не численный шум.
            let delta = frame.abs_diff(*want_frame);
            assert!(
                delta <= 1,
                "{clip}: token {index} frame {frame} differs from {want_frame}"
            );
            local += delta as usize;
        }
        assert!(
            local * 20 <= want.len(),
            "{clip}: {local} shifted frames of {} — systematic drift",
            want.len()
        );
        total += want.len();
        shifted += local;
        let text = asr.text(&tokens);
        assert_eq!(text, case["full"]["text"].as_str().expect("text"), "{clip}");
        checked += 1;
    }
    eprintln!(
        "full pass parity ok {checked}/{}: token ids equal, {shifted} of {total} frames shifted by one bin",
        cases.len()
    );
}
