//! Конфигурация `speech.toml`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const DEFAULT_SOCKET: &str = "/run/canterlot-speech/speech.sock";
pub const DEFAULT_CACHE_DIR: &str = "/var/cache/canterlot-speech";
/// Языки пакета ML2 (поле `languages` манифеста): `auto` и 21 язык, `kz` —
/// псевдоним `kk`. Список проверяется при разборе конфигурации, чтобы опечатка
/// не превращалась в молчаливый `auto`.
pub const LANGUAGE_CODES: [&str; 23] = [
    "auto", "ru", "en", "kk", "kz", "ky", "uz", "be", "fr", "es", "ba", "ka", "hy", "ro", "tk",
    "az", "tg", "de", "it", "nl", "pl", "pt", "tt",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_socket")]
    pub socket: PathBuf,
    #[serde(default)]
    pub device: Device,
    #[serde(default = "default_threads")]
    pub threads: u32,
    #[serde(default = "default_idle_unload", with = "humantime_serde")]
    pub idle_unload: Duration,
    #[serde(default = "default_cache_dir")]
    pub cache_dir: PathBuf,
    pub asr: AsrConfig,
    pub vad: ModelFile,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub live: LiveConfig,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Device {
    #[default]
    Auto,
    Gpu,
    Cpu,
}

/// Распознавание: пакет модели, библиотека ONNX Runtime и язык.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsrConfig {
    pub model_dir: PathBuf,
    pub manifest_sha256: String,
    /// Отдельный пакет для CPU; без него используется `model_dir`.
    pub cpu_model_dir: Option<PathBuf>,
    pub cpu_manifest_sha256: Option<String>,
    pub onnxruntime: PathBuf,
    #[serde(default = "default_language")]
    pub language: String,
}

impl AsrConfig {
    /// Код языка для манифеста: `kz` — псевдоним `kk`.
    pub fn language_code(&self) -> &str {
        if self.language == "kz" {
            "kk"
        } else {
            &self.language
        }
    }

    /// Имя каталога модели: `health` в режиме ложного движка.
    pub fn model_name(&self) -> String {
        self.model_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelFile {
    pub path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    #[serde(with = "humantime_serde")]
    pub max_audio: Duration,
    #[serde(with = "humantime_serde")]
    pub lifetime: Duration,
    #[serde(with = "humantime_serde")]
    pub start_deadline: Duration,
    /// Срок общей загрузки движка: первая сборка кэша графов идёт около 50 с,
    /// поэтому срок длиннее обычного старта.
    #[serde(with = "humantime_serde")]
    pub load_deadline: Duration,
    #[serde(with = "humantime_serde")]
    pub idle: Duration,
    #[serde(with = "humantime_serde")]
    pub max_lead: Duration,
    #[serde(with = "humantime_serde")]
    pub queue_wait: Duration,
    #[serde(with = "humantime_serde")]
    pub cancel_grace: Duration,
    #[serde(with = "humantime_serde")]
    pub write_timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub finish_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_audio: Duration::from_secs(600),
            lifetime: Duration::from_secs(660),
            start_deadline: Duration::from_secs(120),
            load_deadline: Duration::from_secs(120),
            idle: Duration::from_secs(15),
            max_lead: Duration::from_secs(5),
            queue_wait: Duration::from_secs(5),
            cancel_grace: Duration::from_secs(2),
            write_timeout: Duration::from_secs(5),
            finish_timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LiveConfig {
    #[serde(with = "humantime_serde")]
    pub pause: Duration,
    #[serde(with = "humantime_serde")]
    pub max_segment: Duration,
    #[serde(with = "humantime_serde")]
    pub forced_window: Duration,
    #[serde(with = "humantime_serde")]
    pub preroll: Duration,
    #[serde(with = "humantime_serde")]
    pub overlap: Duration,
    pub vad_threshold: f32,
    pub vad_neg_threshold: f32,
}

impl Default for LiveConfig {
    fn default() -> Self {
        LiveConfig {
            pause: Duration::from_millis(500),
            max_segment: Duration::from_secs(20),
            forced_window: Duration::from_secs(5),
            preroll: Duration::from_millis(200),
            overlap: Duration::from_millis(300),
            vad_threshold: 0.5,
            vad_neg_threshold: 0.35,
        }
    }
}

fn default_socket() -> PathBuf {
    PathBuf::from(DEFAULT_SOCKET)
}
fn default_cache_dir() -> PathBuf {
    PathBuf::from(DEFAULT_CACHE_DIR)
}
fn default_threads() -> u32 {
    4
}
fn default_idle_unload() -> Duration {
    Duration::from_secs(30 * 60)
}
fn default_language() -> String {
    "auto".to_owned()
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("не удалось прочитать {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("ошибка в {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{0}")]
    Invalid(String),
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        let mut config = Config::parse(&text).map_err(|e| match e {
            ConfigError::Parse { message, .. } => ConfigError::Parse {
                path: path.to_owned(),
                message,
            },
            other => other,
        })?;
        let base = path.parent().unwrap_or(Path::new("."));
        config.asr.model_dir = base.join(&config.asr.model_dir);
        if let Some(dir) = &config.asr.cpu_model_dir {
            config.asr.cpu_model_dir = Some(base.join(dir));
        }
        config.asr.onnxruntime = base.join(&config.asr.onnxruntime);
        config.vad.path = base.join(&config.vad.path);
        Ok(config)
    }

    pub fn parse(text: &str) -> Result<Config, ConfigError> {
        let config: Config = toml::from_str(text).map_err(|e| ConfigError::Parse {
            path: PathBuf::new(),
            message: e.message().to_owned(),
        })?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let bad = |m: &str| Err(ConfigError::Invalid(m.to_owned()));
        for (name, hex) in [
            ("asr.manifest_sha256", &self.asr.manifest_sha256),
            ("vad.sha256", &self.vad.sha256),
        ] {
            if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ConfigError::Invalid(format!(
                    "{name}: нужны 64 шестнадцатеричных символа"
                )));
            }
        }
        if self.asr.cpu_model_dir.is_some() != self.asr.cpu_manifest_sha256.is_some() {
            return bad("asr.cpu_model_dir and asr.cpu_manifest_sha256 must be set together");
        }
        if let Some(hex) = &self.asr.cpu_manifest_sha256
            && (hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return bad("asr.cpu_manifest_sha256: нужны 64 шестнадцатеричных символа");
        }
        if !LANGUAGE_CODES.contains(&self.asr.language.as_str()) {
            return Err(ConfigError::Invalid(format!(
                "asr.language: неизвестный язык {:?}, допустимы: {}",
                self.asr.language,
                LANGUAGE_CODES.join(", ")
            )));
        }
        if self.threads == 0 || self.threads > 256 {
            return bad("threads: от 1 до 256");
        }
        let live = &self.live;
        if !(0.0..=1.0).contains(&live.vad_threshold)
            || !(0.0..=live.vad_threshold).contains(&live.vad_neg_threshold)
        {
            return bad("live: 0 <= vad_neg_threshold <= vad_threshold <= 1");
        }
        if live.pause < std::time::Duration::from_millis(100) {
            return bad("live.pause: не меньше 100ms");
        }
        if live.max_segment < std::time::Duration::from_secs(2)
            || live.forced_window.is_zero()
            || live.forced_window >= live.max_segment
        {
            return bad("live: max_segment не меньше 2s, 0 < forced_window < max_segment");
        }
        if live.overlap >= live.forced_window {
            return bad("live.overlap: меньше forced_window");
        }
        let l = &self.limits;
        if l.max_audio.is_zero() || l.lifetime <= l.max_audio {
            return bad("limits: lifetime больше max_audio, max_audio больше нуля");
        }
        for (name, d) in [
            ("start_deadline", l.start_deadline),
            ("load_deadline", l.load_deadline),
            ("idle", l.idle),
            ("max_lead", l.max_lead),
            ("cancel_grace", l.cancel_grace),
            ("write_timeout", l.write_timeout),
            ("finish_timeout", l.finish_timeout),
        ] {
            if d.is_zero() {
                return Err(ConfigError::Invalid(format!("limits.{name}: больше нуля")));
            }
        }
        Ok(())
    }
}

/// sha256 файла в нижнем регистре.
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Отпечаток файла: устройство, inode, размер и время изменения. Замена файла
/// (rename) или запись в него меняют отпечаток.
pub fn fingerprint(path: &Path) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path)?;
    Ok(format!(
        "{}:{}:{}:{}.{}",
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    ))
}

/// Проверить sha256 VAD и вернуть отпечаток проверенного файла.
pub fn verify_vad(config: &Config) -> Result<String, String> {
    verify_one("vad", &config.vad)?;
    fingerprint(&config.vad.path).map_err(|e| {
        format!(
            "vad: не удалось прочитать {}: {e}",
            config.vad.path.display()
        )
    })
}

/// Сверить VAD с отпечатками, уже проверенными при запуске службы: неизменённый
/// файл не хешируется. Возвращает `true`, если sha256 пришлось пересчитать.
pub fn verify_vad_known(config: &Config, known: &[String]) -> Result<bool, String> {
    if let Ok(current) = fingerprint(&config.vad.path)
        && known.iter().any(|k| k == &current)
    {
        return Ok(false);
    }
    verify_one("vad", &config.vad)?;
    Ok(true)
}

fn verify_one(name: &str, file: &ModelFile) -> Result<(), String> {
    let got = file_sha256(&file.path)
        .map_err(|e| format!("{name}: не удалось прочитать {}: {e}", file.path.display()))?;
    if !got.eq_ignore_ascii_case(&file.sha256) {
        return Err(format!(
            "{name}: sha256 {} не совпадает с конфигурацией",
            file.path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: &str = r#"
[asr]
model_dir = "gigaam-ml2-s320"
manifest_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
onnxruntime = "libonnxruntime.so.1.23.2"
[vad]
path = "v.gguf"
sha256 = "1111111111111111111111111111111111111111111111111111111111111111"
"#;

    #[test]
    fn defaults_match_design() {
        let c = Config::parse(MIN).unwrap();
        assert_eq!(c.socket, PathBuf::from(DEFAULT_SOCKET));
        assert_eq!(c.device, Device::Auto);
        assert_eq!(c.threads, 4);
        assert_eq!(c.idle_unload, Duration::from_secs(30 * 60));
        assert_eq!(c.cache_dir, PathBuf::from(DEFAULT_CACHE_DIR));
        assert_eq!(c.asr.language, "auto");
        assert_eq!(c.asr.model_name(), "gigaam-ml2-s320");
        assert_eq!(c.asr.cpu_model_dir, None);
        assert_eq!(c.asr.cpu_manifest_sha256, None);
        assert_eq!(c.live.pause, Duration::from_millis(500));
        assert_eq!(c.live.max_segment, Duration::from_secs(20));
        assert_eq!(c.live.preroll, Duration::from_millis(200));
        assert_eq!(c.live.overlap, Duration::from_millis(300));
        assert_eq!(c.limits.max_audio, Duration::from_secs(600));
        assert_eq!(c.limits.lifetime, Duration::from_secs(660));
        assert_eq!(c.limits.start_deadline, Duration::from_secs(120));
        assert_eq!(c.limits.load_deadline, Duration::from_secs(120));
    }

    /// `speech.toml`, который пишет точка входа образа compose-сборки: эталон из
    /// `docker/compose/speech` обязан приниматься службой.
    #[test]
    fn compose_speech_toml_is_accepted() {
        let text = include_str!("../../../docker/compose/speech/testdata/speech.toml.golden")
            .replace("@THREADS@", "8")
            .replace("@MANIFEST@", &"0".repeat(64));
        let c = Config::parse(&text).unwrap();
        assert_eq!(c.socket, PathBuf::from(DEFAULT_SOCKET));
        assert_eq!(c.device, Device::Cpu);
        assert_eq!(c.threads, 8);
        assert_eq!(c.idle_unload, Duration::from_secs(30 * 60));
        assert_eq!(c.cache_dir, PathBuf::from(DEFAULT_CACHE_DIR));
        assert_eq!(c.asr.language, "auto");
        assert_eq!(
            c.asr.model_dir,
            PathBuf::from("/var/lib/canterlot-speech/models/gigaam-ml2-int8")
        );
        assert_eq!(c.asr.cpu_model_dir, None);
    }

    #[test]
    fn cpu_package_is_optional_and_paired_with_its_sha() {
        let text = MIN.replace(
            "onnxruntime = \"libonnxruntime.so.1.23.2\"",
            "cpu_model_dir = \"gigaam-int8\"\ncpu_manifest_sha256 = \"2222222222222222222222222222222222222222222222222222222222222222\"\nonnxruntime = \"libonnxruntime.so.1.23.2\"",
        );
        let c = Config::parse(&text).unwrap();
        assert_eq!(c.asr.cpu_model_dir, Some(PathBuf::from("gigaam-int8")));
        assert_eq!(
            c.asr.cpu_manifest_sha256.as_deref(),
            Some("2".repeat(64).as_str())
        );
        let without_sha = MIN.replace(
            "onnxruntime = \"libonnxruntime.so.1.23.2\"",
            "cpu_model_dir = \"gigaam-int8\"\nonnxruntime = \"libonnxruntime.so.1.23.2\"",
        );
        assert!(Config::parse(&without_sha).is_err());
        let without_dir = MIN.replace(
            "onnxruntime = \"libonnxruntime.so.1.23.2\"",
            "cpu_manifest_sha256 = \"2222222222222222222222222222222222222222222222222222222222222222\"\nonnxruntime = \"libonnxruntime.so.1.23.2\"",
        );
        assert!(Config::parse(&without_dir).is_err());
        let bad_sha = text.replace(&"2".repeat(64), "not-a-sha");
        assert!(Config::parse(&bad_sha).is_err());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let text = format!("{MIN}\n[live]\nbogus = 1\n");
        assert!(Config::parse(&text).is_err());
        let text = format!("extra = 1\n{MIN}");
        assert!(Config::parse(&text).is_err());
        let text = format!("{MIN}\n[model]\npath = \"m.gguf\"\n");
        assert!(Config::parse(&text).is_err(), "старая секция [model]");
    }

    #[test]
    fn bad_sha_and_device_are_rejected() {
        assert!(Config::parse(&MIN.replace("0000000000", "zzzzzzzzzz")).is_err());
        assert!(Config::parse(&format!("device = \"tpu\"\n{MIN}")).is_err());
        let c = Config::parse(&format!("device = \"cpu\"\n{MIN}")).unwrap();
        assert_eq!(c.device, Device::Cpu);
    }

    #[test]
    fn config_rejects_unknown_language() {
        // Секция [asr] уже есть: вставляем ключ в неё, а не заводим вторую.
        let text = MIN.replace(
            "onnxruntime = \"libonnxruntime.so.1.23.2\"",
            "onnxruntime = \"libonnxruntime.so.1.23.2\"\nlanguage = \"xx\"",
        );
        assert!(text.contains("language = \"xx\""), "{text}");
        let err = Config::parse(&text).unwrap_err().to_string();
        assert!(err.contains("xx"), "ошибка называет значение: {err}");
        assert!(err.contains("auto"), "ошибка называет допустимые: {err}");
        assert!(err.contains("ru"), "{err}");
    }

    #[test]
    fn config_kz_aliases_kk() {
        let text = MIN.replace(
            "onnxruntime = \"libonnxruntime.so.1.23.2\"",
            "onnxruntime = \"libonnxruntime.so.1.23.2\"\nlanguage = \"kz\"",
        );
        let c = Config::parse(&text).unwrap();
        assert_eq!(c.asr.language, "kz");
        assert_eq!(c.asr.language_code(), "kk");
        let c = Config::parse(MIN).unwrap();
        assert_eq!(c.asr.language_code(), "auto");
    }

    #[test]
    fn load_joins_relative_paths_to_the_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("speech.toml");
        let text = MIN.replace(
            "onnxruntime = \"libonnxruntime.so.1.23.2\"",
            "cpu_model_dir = \"gigaam-int8\"\ncpu_manifest_sha256 = \"2222222222222222222222222222222222222222222222222222222222222222\"\nonnxruntime = \"libonnxruntime.so.1.23.2\"",
        );
        std::fs::write(&cfg_path, text).unwrap();
        let c = Config::load(&cfg_path).unwrap();
        assert_eq!(c.asr.model_dir, dir.path().join("gigaam-ml2-s320"));
        assert_eq!(c.asr.cpu_model_dir, Some(dir.path().join("gigaam-int8")));
        assert_eq!(
            c.asr.onnxruntime,
            dir.path().join("libonnxruntime.so.1.23.2")
        );
        assert_eq!(c.vad.path, dir.path().join("v.gguf"));
    }

    #[test]
    fn verify_vad_refuses_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("v.gguf"), b"vad").unwrap();
        let good_v = file_sha256(&dir.path().join("v.gguf")).unwrap();
        let text = MIN.replace(
            "1111111111111111111111111111111111111111111111111111111111111111",
            &good_v,
        );
        let cfg_path = dir.path().join("speech.toml");
        std::fs::write(&cfg_path, &text).unwrap();
        let c = Config::load(&cfg_path).unwrap();
        let fingerprint = verify_vad(&c).unwrap();
        verify_vad(&c).unwrap();
        assert!(!verify_vad_known(&c, &[fingerprint]).unwrap());
        assert!(verify_vad_known(&c, &[]).unwrap());
        std::fs::write(&cfg_path, text.replace(&good_v, &"0".repeat(64))).unwrap();
        let c = Config::load(&cfg_path).unwrap();
        let err = verify_vad(&c).unwrap_err();
        assert!(err.starts_with("vad:"), "{err}");
    }

    #[test]
    fn known_fingerprint_skips_hash_until_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v.gguf");
        std::fs::write(&v, b"vad").unwrap();
        let text = MIN.replace(
            "1111111111111111111111111111111111111111111111111111111111111111",
            &file_sha256(&v).unwrap(),
        );
        let cfg_path = dir.path().join("speech.toml");
        std::fs::write(&cfg_path, text).unwrap();
        let c = Config::load(&cfg_path).unwrap();
        let known = vec![verify_vad(&c).unwrap()];
        assert!(!verify_vad_known(&c, &known).unwrap());
        assert!(verify_vad_known(&c, &[]).unwrap());
        // Подмена файла переименованием: другой inode, sha256 считается заново.
        let tmp = dir.path().join("v.new");
        std::fs::write(&tmp, b"other").unwrap();
        std::fs::rename(&tmp, &v).unwrap();
        assert!(
            verify_vad_known(&c, &known)
                .unwrap_err()
                .starts_with("vad:")
        );
    }
}
