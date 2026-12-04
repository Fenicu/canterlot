//! Манифест пакета `gigaam-ml2-s320`: разбор, проверка целостности и таблица
//! общих весов.
//!
//! Манифест не хеширует сам себя: `manifest_sha256` из `speech.toml` закрывает
//! его, а `files` — каждый файл полезной нагрузки. Проверка файлов идёт через
//! отпечатки `config::fingerprint`, чтобы не пересчитывать 1,5 ГБ на каждой
//! загрузке.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config;

pub const MANIFEST_FILE: &str = "manifest.json";
pub const FORMAT: u32 = 1;
/// Графы, без которых движок не работает: полный проход и поток.
pub const REQUIRED_GRAPHS: [&str; 5] = [
    "whole",
    "stream_frontend",
    "stream_step",
    "e2e_decoder",
    "e2e_joint",
];
/// Имя файла общих весов в каталоге пакета.
pub const WEIGHTS_FILE: &str = "weights.bin";
/// Ширина вектора языка, которую ждут графы.
pub const LANGUAGE_SLOTS: u32 = 32;

/// Типы тензоров, которые встречаются в пакете (как в манифесте).
pub const DTYPE_FLOAT16: &str = "float16";
pub const DTYPE_FLOAT32: &str = "float";

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub model_id: String,
    /// Динамическое int8-квантование энкодеров; такой пакет предназначен только для CPU.
    #[serde(default)]
    pub quantized: bool,
    pub source: Source,
    pub sample_rate: u32,
    pub mel: MelSpec,
    pub chunk_ms: u32,
    pub step_mel_frames: u32,
    pub encoder_frame_ms: u32,
    pub first_step_samples: u32,
    pub step_samples: u32,
    pub vocab_size: u32,
    pub blank_id: u32,
    pub max_symbols: u32,
    pub languages: BTreeMap<String, u32>,
    pub graphs: BTreeMap<String, Graph>,
    #[serde(default)]
    pub initializers: Vec<Initializer>,
    #[serde(default)]
    pub stream_frontend_caches: Vec<CacheTensor>,
    #[serde(default)]
    pub stream_caches: Vec<CacheTensor>,
    pub files: BTreeMap<String, String>,
    /// sha256 самого манифеста, сверенный при загрузке; из JSON не читается.
    #[serde(skip)]
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Source {
    pub checkpoint_sha256: String,
    pub gigaam_commit: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MelSpec {
    pub n_fft: u32,
    pub win: u32,
    pub hop: u32,
    pub n_mels: u32,
    pub floor: f32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Graph {
    pub file: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}

/// Один уникальный тензор `weights.bin` и его локальные имена в графах.
#[derive(Debug, Clone, Deserialize)]
pub struct Initializer {
    pub name: String,
    pub offset: u64,
    pub length: u64,
    pub dtype: String,
    pub shape: Vec<i64>,
    pub graphs: Vec<String>,
    pub names: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CacheTensor {
    pub name: String,
    pub shape: Vec<i64>,
    pub dtype: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("manifest: {0}")]
    Io(#[from] std::io::Error),
    #[error("manifest sha256 is {got}, expected {expected}")]
    Sha256 { expected: String, got: String },
    #[error("manifest json: {0}")]
    Parse(String),
    #[error("manifest field: {0}")]
    Invalid(String),
    #[error("payload {file}: sha256 differs from the manifest")]
    Payload { file: String },
}

impl Manifest {
    /// Прочитать манифест и проверить каждый файл полезной нагрузки.
    pub fn load(dir: &Path, expected_sha256: &str) -> Result<Manifest, ManifestError> {
        Self::load_known(dir, expected_sha256, &[]).map(|(manifest, _)| manifest)
    }

    /// То же, но файлы с уже известным отпечатком не хешируются. Возвращает
    /// манифест и отпечатки всех файлов полезной нагрузки в порядке `files`.
    pub fn load_known(
        dir: &Path,
        expected_sha256: &str,
        known: &[String],
    ) -> Result<(Manifest, Vec<String>), ManifestError> {
        let expected = normalize_sha(expected_sha256).ok_or_else(|| {
            ManifestError::Invalid("manifest_sha256 must be 64 hex digits".into())
        })?;
        let path = dir.join(MANIFEST_FILE);
        let bytes = std::fs::read(&path)?;
        let got = sha256_hex(&bytes);
        if got != expected {
            return Err(ManifestError::Sha256 { expected, got });
        }
        let mut manifest: Manifest =
            serde_json::from_slice(&bytes).map_err(|e| ManifestError::Parse(e.to_string()))?;
        manifest.sha256 = expected;
        manifest.validate(dir)?;
        let fingerprints = manifest.verify_payload(dir, known)?;
        Ok((manifest, fingerprints))
    }

    fn validate(&self, dir: &Path) -> Result<(), ManifestError> {
        let invalid = |message: String| Err(ManifestError::Invalid(message));
        if self.format != FORMAT {
            return invalid(format!("format {} is not supported", self.format));
        }
        if self.sample_rate != 16_000 {
            return invalid(format!("sample_rate {} is not 16000", self.sample_rate));
        }
        if self.step_mel_frames == 0 || self.encoder_frame_ms == 0 {
            return invalid("step_mel_frames and encoder_frame_ms must be positive".into());
        }
        if self.first_step_samples == 0 || self.step_samples == 0 {
            return invalid("first_step_samples and step_samples must be positive".into());
        }
        if self.blank_id != self.vocab_size {
            return invalid(format!(
                "blank_id {} differs from vocab_size {}",
                self.blank_id, self.vocab_size
            ));
        }
        if self.max_symbols == 0 {
            return invalid("max_symbols must be positive".into());
        }
        if self.languages.get("auto") != Some(&0) {
            return invalid("languages must map \"auto\" to slot 0".into());
        }
        for (name, slot) in &self.languages {
            if *slot >= LANGUAGE_SLOTS {
                return invalid(format!(
                    "language {name} uses slot {slot}, slots are 0..{LANGUAGE_SLOTS}"
                ));
            }
        }
        for graph in REQUIRED_GRAPHS {
            if !self.graphs.contains_key(graph) {
                return invalid(format!("graph {graph} is missing"));
            }
        }
        for (name, graph) in &self.graphs {
            if graph.inputs.is_empty() || graph.outputs.is_empty() {
                return invalid(format!("graph {name} has no inputs or outputs"));
            }
            if !self.files.contains_key(&graph.file) {
                return invalid(format!("graph {name}: {} is not in files", graph.file));
            }
            safe_relative(&graph.file)
                .ok_or_else(|| ManifestError::Invalid(format!("graph {name}: unsafe file name")))?;
        }
        for tensor in self
            .stream_frontend_caches
            .iter()
            .chain(&self.stream_caches)
        {
            check_tensor("cache", tensor)?;
        }
        let weights = self
            .files
            .get(WEIGHTS_FILE)
            .ok_or_else(|| ManifestError::Invalid(format!("files has no {WEIGHTS_FILE}")))?;
        if normalize_sha(weights).is_none() {
            return invalid(format!("files.{WEIGHTS_FILE} is not a sha256"));
        }
        let weights_len = std::fs::metadata(dir.join(WEIGHTS_FILE))
            .map(|m| m.len())
            .unwrap_or(0);
        let mut seen = BTreeSet::new();
        for init in &self.initializers {
            if !seen.insert(init.name.as_str()) {
                return invalid(format!("initializer {} is listed twice", init.name));
            }
            check_shape(
                "initializer",
                &init.name,
                &init.shape,
                init.length,
                &init.dtype,
            )?;
            if init.offset % 64 != 0 {
                return invalid(format!(
                    "initializer {} offset is not 64-byte aligned",
                    init.name
                ));
            }
            if weights_len != 0 && init.offset + init.length > weights_len {
                return invalid(format!(
                    "initializer {} ends at {}, {WEIGHTS_FILE} is {weights_len} bytes",
                    init.name,
                    init.offset + init.length
                ));
            }
            if init.graphs.is_empty() {
                return invalid(format!("initializer {} names no graph", init.name));
            }
            for graph in &init.graphs {
                if !self.graphs.contains_key(graph) {
                    return invalid(format!(
                        "initializer {} belongs to unknown graph {graph}",
                        init.name
                    ));
                }
                match init.names.get(graph) {
                    Some(local) if !local.is_empty() => {}
                    _ => {
                        return invalid(format!(
                            "initializer {} has no local name in graph {graph}",
                            init.name
                        ));
                    }
                }
            }
            for graph in init.names.keys() {
                if !init.graphs.contains(graph) {
                    return invalid(format!(
                        "initializer {} has a local name in graph {graph} that it does not belong to",
                        init.name
                    ));
                }
            }
        }
        for file in self.files.keys() {
            safe_relative(file)
                .ok_or_else(|| ManifestError::Invalid(format!("unsafe payload name {file}")))?;
        }
        Ok(())
    }

    fn verify_payload(&self, dir: &Path, known: &[String]) -> Result<Vec<String>, ManifestError> {
        let mut fingerprints = Vec::with_capacity(self.files.len());
        for (file, expected) in &self.files {
            let path = dir.join(file);
            let fingerprint = config::fingerprint(&path)?;
            if !known.iter().any(|k| k == &fingerprint) {
                let got = config::file_sha256(&path)?;
                let expected = normalize_sha(expected).ok_or_else(|| {
                    ManifestError::Invalid(format!("files.{file} is not a sha256"))
                })?;
                if got != expected {
                    return Err(ManifestError::Payload { file: file.clone() });
                }
            }
            fingerprints.push(fingerprint);
        }
        Ok(fingerprints)
    }

    /// Путь файла полезной нагрузки внутри каталога пакета.
    pub fn payload(&self, dir: &Path, file: &str) -> PathBuf {
        dir.join(file)
    }

    /// Уникальные тензоры `weights.bin`, которые нужны графу.
    pub fn initializers_for<'a>(&'a self, graph: &'a str) -> impl Iterator<Item = &'a Initializer> {
        self.initializers
            .iter()
            .filter(move |init| init.graphs.iter().any(|g| g == graph))
    }

    /// Локальное имя тензора в графе.
    pub fn local_name<'a>(&'a self, init: &'a Initializer, graph: &str) -> Option<&'a str> {
        init.names.get(graph).map(String::as_str)
    }

    pub fn graph(&self, name: &str) -> Option<&Graph> {
        self.graphs.get(name)
    }
}

/// Размер элемента типа из манифеста.
pub fn element_size(dtype: &str) -> Option<u64> {
    match dtype {
        DTYPE_FLOAT16 => Some(2),
        DTYPE_FLOAT32 => Some(4),
        _ => None,
    }
}

fn check_tensor(kind: &str, tensor: &CacheTensor) -> Result<(), ManifestError> {
    check_shape(kind, &tensor.name, &tensor.shape, 0, &tensor.dtype)
}

fn check_shape(
    kind: &str,
    name: &str,
    shape: &[i64],
    length: u64,
    dtype: &str,
) -> Result<(), ManifestError> {
    let element = element_size(dtype).ok_or_else(|| {
        ManifestError::Invalid(format!("{kind} {name}: unsupported dtype {dtype}"))
    })?;
    if shape.is_empty() {
        return Err(ManifestError::Invalid(format!(
            "{kind} {name}: empty shape"
        )));
    }
    let mut count: u64 = 1;
    for dim in shape {
        let dim = u64::try_from(*dim)
            .map_err(|_| ManifestError::Invalid(format!("{kind} {name}: negative dimension")))?;
        count = count
            .checked_mul(dim)
            .ok_or_else(|| ManifestError::Invalid(format!("{kind} {name}: shape overflows")))?;
    }
    if length != 0 && count * element != length {
        return Err(ManifestError::Invalid(format!(
            "{kind} {name}: shape needs {} bytes, length is {length}",
            count * element
        )));
    }
    Ok(())
}

fn safe_relative(file: &str) -> Option<()> {
    let path = Path::new(file);
    if path.is_absolute() || file.is_empty() {
        return None;
    }
    for part in path.components() {
        match part {
            std::path::Component::Normal(_) => {}
            _ => return None,
        }
    }
    Some(())
}

fn normalize_sha(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(value)
    } else {
        None
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Синтетический пакет: пять одинаковых «графов» и один тензор весов.
    struct Package {
        dir: tempfile::TempDir,
        sha: String,
    }

    fn package() -> Package {
        let dir = tempfile::tempdir().unwrap();
        let graph = b"onnx".to_vec();
        let mut files = BTreeMap::new();
        let mut graphs = serde_json::Map::new();
        for name in REQUIRED_GRAPHS {
            let file = format!("{name}.onnx");
            std::fs::write(dir.path().join(&file), &graph).unwrap();
            files.insert(file.clone(), sha256_hex(&graph));
            graphs.insert(
                name.to_string(),
                serde_json::json!({
                    "file": file,
                    "inputs": ["x"],
                    "outputs": ["y"],
                }),
            );
        }
        let weights = vec![0u8; 8];
        std::fs::write(dir.path().join(WEIGHTS_FILE), &weights).unwrap();
        files.insert(WEIGHTS_FILE.to_string(), sha256_hex(&weights));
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
            "initializers": [{
                "name": "w",
                "offset": 0,
                "length": 8,
                "dtype": "float16",
                "shape": [4],
                "graphs": ["whole"],
                "names": {"whole": "w"},
            }],
            "stream_frontend_caches": [],
            "stream_caches": [],
            "files": files,
        });
        let bytes = serde_json::to_vec(&json).unwrap();
        std::fs::write(dir.path().join(MANIFEST_FILE), &bytes).unwrap();
        let sha = sha256_hex(&bytes);
        Package { dir, sha }
    }

    #[test]
    fn manifest_accepts_package() {
        let p = package();
        let manifest = Manifest::load(p.dir.path(), &p.sha).unwrap();
        assert_eq!(manifest.model_id, "test");
        assert_eq!(manifest.sha256, p.sha);
        assert_eq!(manifest.initializers_for("whole").count(), 1);
        assert_eq!(
            manifest.local_name(&manifest.initializers[0], "whole"),
            Some("w")
        );
    }

    #[test]
    fn manifest_reads_quantized_cpu_flag() {
        let p = package();
        let manifest = Manifest::load(p.dir.path(), &p.sha).unwrap();
        assert!(!manifest.quantized, "старый пакет остаётся fp32");
        let path = p.dir.path().join(MANIFEST_FILE);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json["quantized"] = serde_json::Value::Bool(true);
        let bytes = serde_json::to_vec(&json).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let manifest = Manifest::load(p.dir.path(), &sha256_hex(&bytes)).unwrap();
        assert!(manifest.quantized);
    }

    #[test]
    fn manifest_rejects_wrong_sha() {
        let p = package();
        let err = Manifest::load(p.dir.path(), &"0".repeat(64)).unwrap_err();
        assert!(matches!(err, ManifestError::Sha256 { .. }), "{err}");
    }

    #[test]
    fn manifest_rejects_tampered_payload() {
        let p = package();
        let mut weights = std::fs::read(p.dir.path().join(WEIGHTS_FILE)).unwrap();
        weights[0] ^= 0xff;
        std::fs::write(p.dir.path().join(WEIGHTS_FILE), &weights).unwrap();
        let err = Manifest::load(p.dir.path(), &p.sha).unwrap_err();
        assert!(matches!(err, ManifestError::Payload { .. }), "{err}");
    }

    #[test]
    fn manifest_known_fingerprint_skips_hashing() {
        let p = package();
        let (_, fingerprints) = Manifest::load_known(p.dir.path(), &p.sha, &[]).unwrap();
        assert_eq!(fingerprints.len(), REQUIRED_GRAPHS.len() + 1);
        // Второй раз файлы уже известны надзирателю: хеши не пересчитываются.
        let (manifest, again) = Manifest::load_known(p.dir.path(), &p.sha, &fingerprints).unwrap();
        assert_eq!(again, fingerprints);
        assert_eq!(manifest.model_id, "test");
    }
}
