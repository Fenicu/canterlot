//! Кэш оптимизированных графов.
//!
//! Пакет кэша — это рядом лежащая папка с оптимизированными графами,
//! таблицей общих инициализаторов (`initializers.json`) и файлом `extra.bin`
//! для тензоров, которые появились при оптимизации. Пути внешних данных в
//! графах переписаны на `weights.bin` (символическая ссылка на веса пакета
//! модели) и `extra.bin`, поэтому при попадании в кэш каждая сессия берёт
//! веса из общих CUDA-буферов, а не загружает свою копию.
//!
//! `cache.json` хранит ключ кэша и sha256 всех файлов пакета. При открытии они
//! сверяются: подменённая карта инициализаторов или граф дают
//! `cache_invalid`, а не другое распознавание. Сам `weights.bin` не хэшируется:
//! это пакет модели, уже проверенный манифестом.
//!
//! Каталог собирается во временной папке рядом и публикуется одним
//! `rename`; при замене старого кэша — обменом `RENAME_EXCHANGE`, так что
//! читатель никогда не видит каталог отсутствующим.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::manifest::{self, Manifest};

pub const CACHE_FORMAT: u32 = 2;
pub const INITIALIZERS_FILE: &str = "initializers.json";
pub const CACHE_MANIFEST_FILE: &str = "cache.json";
pub const EXTRA_FILE: &str = "extra.bin";
pub const WEIGHTS_LINK: &str = "weights.bin";

/// Что получилось при загрузке графов.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheOutcome {
    /// Кэш прочитан, оптимизация не выполнялась.
    Hit,
    /// Графы оптимизированы из исходных и сохранены в кэш.
    Built,
    /// Графы оптимизированы из исходных, но записать кэш не удалось.
    WriteFailed,
    /// Кэш не используется: исходный граф с весами из `weights.bin` не
    /// сериализуется оптимизатором (CPU-путь грузит графы как есть).
    Disabled,
}

/// Ключ кэша: смена любого поля меняет каталог.
#[derive(Debug, Clone, Serialize)]
pub struct CacheKey {
    pub ort_version: String,
    pub ort_lib_sha256: String,
    pub ep: &'static str,
    pub ep_options: String,
    pub compute_capability: String,
    pub manifest_sha256: String,
}

#[derive(Serialize)]
struct CanonicalKey<'a> {
    ort_version: &'a str,
    ort_lib_sha256: &'a str,
    ep: &'a str,
    ep_options: &'a str,
    compute_capability: &'a str,
    manifest_sha256: &'a str,
}

impl CacheKey {
    /// Имя каталога кэша — sha256 от канонического JSON ключа.
    pub fn dir_name(&self) -> String {
        let canonical = CanonicalKey {
            ort_version: &self.ort_version,
            ort_lib_sha256: &self.ort_lib_sha256,
            ep: self.ep,
            ep_options: &self.ep_options,
            compute_capability: &self.compute_capability,
            manifest_sha256: &self.manifest_sha256,
        };
        let json = serde_json::to_vec(&canonical).expect("cache key is serializable");
        manifest::sha256_hex(&json)
    }
}

/// Один инициализатор в таблице кэша.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InitializerRef {
    pub name: String,
    /// `weights.bin` или `extra.bin`.
    pub file: String,
    pub offset: u64,
    pub length: u64,
    pub dtype: String,
    pub shape: Vec<i64>,
}

/// `initializers.json`: какие имена ждёт каждый оптимизированный граф.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedInitializers {
    pub format: u32,
    pub graphs: BTreeMap<String, Vec<InitializerRef>>,
}

impl CachedInitializers {
    pub fn refs(&self, graph: &str) -> Option<&[InitializerRef]> {
        self.graphs.get(graph).map(Vec::as_slice)
    }
}

/// `cache.json`: ключ кэша и sha256 файлов пакета.
///
/// Сверяется при открытии до загрузки весов. Смещение инициализатора,
/// переписанное на другой тензор того же размера, или испорченный `extra.bin`
/// проходят проверку границ, но не проверку отпечатка.
#[derive(Debug, Serialize, Deserialize)]
pub struct CacheManifest {
    pub format: u32,
    /// Имя каталога кэша, то есть sha256 канонического ключа.
    pub key: String,
    /// Имя файла пакета → sha256.
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("cache io: {0}")]
    Io(#[from] std::io::Error),
    #[error("cache layout: {0}")]
    Layout(String),
    #[error("cache onnx: {0}")]
    Onnx(String),
}

/// Найденный и проверенный каталог кэша.
#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub dir: PathBuf,
    pub initializers: CachedInitializers,
}

impl CacheEntry {
    pub fn graph(&self, name: &str) -> Option<PathBuf> {
        self.initializers
            .graphs
            .contains_key(name)
            .then(|| self.dir.join(format!("{name}.onnx")))
    }

    pub fn extra_path(&self) -> PathBuf {
        self.dir.join(EXTRA_FILE)
    }
}

/// Найти готовый каталог кэша для ключа.
pub fn open(
    cache_dir: &Path,
    key: &CacheKey,
    graphs: &[&'static str],
) -> Result<Option<CacheEntry>, CacheError> {
    let dir = cache_dir.join("graphs").join(key.dir_name());
    if !dir.is_dir() {
        return Ok(None);
    }
    let map_path = dir.join(INITIALIZERS_FILE);
    let bytes = match fs::read(&map_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let initializers: CachedInitializers = serde_json::from_slice(&bytes)
        .map_err(|e| CacheError::Layout(format!("{INITIALIZERS_FILE}: {e}")))?;
    if initializers.format != CACHE_FORMAT {
        return Err(CacheError::Layout(format!(
            "cache format {}",
            initializers.format
        )));
    }
    for graph in graphs {
        if !initializers.graphs.contains_key(*graph) {
            return Err(CacheError::Layout(format!("cache has no graph {graph}")));
        }
        if !dir.join(format!("{graph}.onnx")).is_file() {
            return Err(CacheError::Layout(format!("cache has no {graph}.onnx")));
        }
    }
    let mut sizes = BTreeMap::new();
    for graph in &initializers.graphs {
        for item in graph.1 {
            let file = match item.file.as_str() {
                WEIGHTS_LINK | EXTRA_FILE => item.file.as_str(),
                other => {
                    return Err(CacheError::Layout(format!(
                        "initializer {} reads {other}",
                        item.name
                    )));
                }
            };
            if !sizes.contains_key(file) {
                let len = fs::metadata(dir.join(file))?.len();
                sizes.insert(file, len);
            }
            if item.offset + item.length > sizes[file] {
                return Err(CacheError::Layout(format!(
                    "initializer {} exceeds {file}",
                    item.name
                )));
            }
        }
    }
    verify_cache_manifest(&dir, key, graphs)?;
    Ok(Some(CacheEntry { dir, initializers }))
}

/// Каталог для временной сборки кэша рядом с целевым.
pub fn staging_dir(cache_dir: &Path, key: &CacheKey) -> PathBuf {
    cache_dir
        .join("graphs")
        .join(format!(".tmp-{}-{}", std::process::id(), key.dir_name()))
}

/// Опубликовать готовый каталог одним `rename`; старый заменяется обменом.
///
/// `RENAME_EXCHANGE` не оставляет окна, в котором целевого каталога нет:
/// параллельный читатель видит либо старый кэш, либо новый, а сбой до обмена
/// оставляет старый. После обмена старый каталог лежит по пути `tmp` и
/// удаляется. Первая публикация — обычный `rename`.
pub fn publish_atomic(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    let parent = dest.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "cache path has no parent")
    })?;
    fs::create_dir_all(parent)?;
    if fs::symlink_metadata(dest).is_ok() {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            tmp,
            rustix::fs::CWD,
            dest,
            rustix::fs::RenameFlags::EXCHANGE,
        )?;
        let _ = fs::remove_dir_all(tmp);
    } else {
        fs::rename(tmp, dest)?;
    }
    sync_dir(parent);
    Ok(())
}

/// Файлы пакета кэша, отпечатки которых пишутся в `cache.json`.
fn manifest_files(graphs: &[&'static str]) -> Vec<String> {
    let mut files: Vec<String> = graphs.iter().map(|graph| format!("{graph}.onnx")).collect();
    files.push(INITIALIZERS_FILE.to_string());
    files.push(EXTRA_FILE.to_string());
    files
}

fn file_digest(path: &Path) -> Result<String, CacheError> {
    crate::config::file_sha256(path)
        .map_err(|e| CacheError::Layout(format!("{}: {e}", path.display())))
}

/// Записать `cache.json` перед публикацией каталога.
fn write_cache_manifest(
    dir: &Path,
    key: &CacheKey,
    graphs: &[&'static str],
) -> Result<(), CacheError> {
    let mut files = BTreeMap::new();
    for name in manifest_files(graphs) {
        let digest = file_digest(&dir.join(&name))?;
        files.insert(name, digest);
    }
    let manifest = CacheManifest {
        format: CACHE_FORMAT,
        key: key.dir_name(),
        files,
    };
    write_file(
        &dir.join(CACHE_MANIFEST_FILE),
        &serde_json::to_vec_pretty(&manifest).expect("cache manifest is serializable"),
    )?;
    Ok(())
}

/// Сверить отпечатки файлов пакета с `cache.json` до загрузки весов.
fn verify_cache_manifest(
    dir: &Path,
    key: &CacheKey,
    graphs: &[&'static str],
) -> Result<(), CacheError> {
    let path = dir.join(CACHE_MANIFEST_FILE);
    let bytes =
        fs::read(&path).map_err(|e| CacheError::Layout(format!("{CACHE_MANIFEST_FILE}: {e}")))?;
    let manifest: CacheManifest = serde_json::from_slice(&bytes)
        .map_err(|e| CacheError::Layout(format!("{CACHE_MANIFEST_FILE}: {e}")))?;
    if manifest.format != CACHE_FORMAT {
        return Err(CacheError::Layout(format!(
            "{CACHE_MANIFEST_FILE} format {}",
            manifest.format
        )));
    }
    if manifest.key != key.dir_name() {
        return Err(CacheError::Layout(format!(
            "{CACHE_MANIFEST_FILE} belongs to another key"
        )));
    }
    for name in manifest_files(graphs) {
        let expected = manifest.files.get(&name).ok_or_else(|| {
            CacheError::Layout(format!("{CACHE_MANIFEST_FILE} has no digest for {name}"))
        })?;
        let actual = file_digest(&dir.join(&name))?;
        if actual != *expected {
            return Err(CacheError::Layout(format!("{name}: sha256 mismatch")));
        }
    }
    Ok(())
}

fn sync_dir(dir: &Path) {
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}

/// Поставить в каталоге кэша ссылку `weights.bin` на веса пакета модели.
pub fn link_weights(cache_dir: &Path, weights: &Path) -> std::io::Result<()> {
    let link = cache_dir.join(WEIGHTS_LINK);
    match fs::read_link(&link) {
        Ok(target) if target == weights => return Ok(()),
        Ok(_) => fs::remove_file(&link)?,
        Err(_) => {
            if fs::symlink_metadata(&link).is_ok() {
                fs::remove_file(&link)?;
            }
        }
    }
    std::os::unix::fs::symlink(weights, &link)
}

/// Собрать таблицу кэша из оптимизированных графов.
///
/// Каждый внешний тензор оптимизированного графа ищется по sha256 в весах
/// пакета; найденное переводится на `weights.bin`, остальное дописывается в
/// `extra.bin` и переводится на него. Сами графы переписываются на месте.
pub fn build_map(
    manifest: &Manifest,
    model_dir: &Path,
    staging: &Path,
    graphs: &[&'static str],
    key: &CacheKey,
) -> Result<CachedInitializers, CacheError> {
    let source = SourceIndex::load(manifest, model_dir)?;
    let mut extra = ExtraPool::create(&staging.join(EXTRA_FILE))?;
    let mut map_graphs = BTreeMap::new();
    let mut staged = Vec::new();
    for graph in graphs {
        let path = staging.join(format!("{graph}.onnx"));
        if !path.is_file() {
            return Err(CacheError::Layout(format!(
                "optimized graph {graph} was not saved"
            )));
        }
        let bytes = fs::read(&path)?;
        let tensors = onnx::external_tensors(&bytes)?;
        let mut refs = Vec::with_capacity(tensors.len());
        let mut targets = HashMap::new();
        for tensor in tensors {
            let content = read_tensor(model_dir, &path, &tensor)?;
            let sha = manifest::sha256_hex(&content);
            let (file, offset) = match source.find(&sha, &tensor.dtype, &tensor.shape) {
                Some(offset) => (WEIGHTS_LINK.to_string(), offset),
                None => (EXTRA_FILE.to_string(), extra.append(&content)?),
            };
            targets.insert(tensor.name.clone(), (file.clone(), offset));
            refs.push(InitializerRef {
                name: tensor.name,
                file,
                offset,
                length: tensor.length,
                dtype: tensor.dtype,
                shape: tensor.shape,
            });
        }
        let rewritten = onnx::retarget(&bytes, &targets)?;
        // Переписываем только по завершении разбора: при ошибке временный
        // каталог всё равно будет удалён.
        staged.push((path, rewritten));
        map_graphs.insert(graph.to_string(), refs);
    }
    for (path, bytes) in staged {
        write_file(&path, &bytes)?;
    }
    // Боковые файлы внешних данных ORT больше не нужны: все внешние тензоры
    // переписаны на weights.bin и extra.bin.
    for entry in fs::read_dir(staging)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let keep = graphs.iter().any(|g| name == format!("{g}.onnx"))
            || name == INITIALIZERS_FILE
            || name == CACHE_MANIFEST_FILE
            || name == EXTRA_FILE;
        if !keep && entry.file_type()?.is_file() {
            fs::remove_file(entry.path())?;
        }
    }
    let map = CachedInitializers {
        format: CACHE_FORMAT,
        graphs: map_graphs,
    };
    write_file(
        &staging.join(INITIALIZERS_FILE),
        &serde_json::to_vec_pretty(&map).expect("map is serializable"),
    )?;
    write_cache_manifest(staging, key, graphs)?;
    Ok(map)
}

fn write_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn read_tensor(
    model_dir: &Path,
    model: &Path,
    tensor: &onnx::ExternalTensor,
) -> Result<Vec<u8>, CacheError> {
    let base = model.parent().unwrap_or(model_dir);
    let path = if base.join(&tensor.location).is_file() {
        base.join(&tensor.location)
    } else {
        model_dir.join(&tensor.location)
    };
    let mut file = fs::File::open(&path).map_err(|e| {
        CacheError::Layout(format!(
            "{}: cannot read external data {}: {e}",
            tensor.name,
            path.display()
        ))
    })?;
    let len = usize::try_from(tensor.length)
        .map_err(|_| CacheError::Layout(format!("{}: length does not fit", tensor.name)))?;
    let mut buf = vec![0u8; len];
    file.seek(SeekFrom::Start(tensor.offset))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// Индекс содержимого `weights.bin` пакета: sha256 → смещение.
struct SourceIndex {
    by_sha: HashMap<(String, String, Vec<i64>), u64>,
}

impl SourceIndex {
    fn load(manifest: &Manifest, model_dir: &Path) -> Result<SourceIndex, CacheError> {
        let path = model_dir.join(manifest::WEIGHTS_FILE);
        let mut file = fs::File::open(&path)?;
        let mut by_sha = HashMap::with_capacity(manifest.initializers.len());
        // Тензоры идут в файле по возрастанию смещения: читаем один раз.
        let mut order: Vec<_> = manifest.initializers.iter().collect();
        order.sort_by_key(|init| init.offset);
        let mut cursor = 0u64;
        let mut buf = Vec::new();
        for init in order {
            if init.offset < cursor {
                return Err(CacheError::Layout(format!(
                    "initializer {} overlaps",
                    init.name
                )));
            }
            if init.offset > cursor {
                file.seek(SeekFrom::Start(init.offset))?;
                cursor = init.offset;
            }
            let len = usize::try_from(init.length).map_err(|_| {
                CacheError::Layout(format!("initializer {} is too large", init.name))
            })?;
            buf.resize(len, 0);
            file.read_exact(&mut buf)?;
            cursor += init.length;
            let sha = manifest::sha256_hex(&buf);
            by_sha.insert((sha, init.dtype.clone(), init.shape.clone()), init.offset);
        }
        Ok(SourceIndex { by_sha })
    }

    fn find(&self, sha: &str, dtype: &str, shape: &[i64]) -> Option<u64> {
        self.by_sha
            .get(&(sha.to_string(), dtype.to_string(), shape.to_vec()))
            .copied()
    }
}

/// `extra.bin`: тензоры, которых не было в весах пакета.
struct ExtraPool {
    file: fs::File,
    offset: u64,
    by_sha: HashMap<String, u64>,
}

impl ExtraPool {
    fn create(path: &Path) -> std::io::Result<ExtraPool> {
        Ok(ExtraPool {
            file: fs::File::create(path)?,
            offset: 0,
            by_sha: HashMap::new(),
        })
    }

    fn append(&mut self, content: &[u8]) -> Result<u64, CacheError> {
        let sha = manifest::sha256_hex(content);
        if let Some(offset) = self.by_sha.get(&sha) {
            return Ok(*offset);
        }
        let pad = (64 - self.offset % 64) % 64;
        if pad > 0 {
            self.file.write_all(&[0u8; 64][..pad as usize])?;
            self.offset += pad;
        }
        let offset = self.offset;
        self.file.write_all(content)?;
        self.offset += content.len() as u64;
        self.by_sha.insert(sha, offset);
        Ok(offset)
    }
}

/// Разбор ONNX-модели: внешние тензоры и переписывание их путей.
///
/// Нужен только маленький срез protobuf: `ModelProto.graph`,
/// `GraphProto.initializer`, `TensorProto` (имя, тип, размерности,
/// `external_data`). Остальные поля переносятся как есть.
pub mod onnx {
    use std::collections::HashMap;

    #[derive(Debug, Clone)]
    pub struct ExternalTensor {
        pub name: String,
        pub dtype: String,
        pub shape: Vec<i64>,
        pub location: String,
        pub offset: u64,
        pub length: u64,
    }

    #[derive(Debug, Clone)]
    pub(super) enum Value {
        Varint(u64),
        Fixed64([u8; 8]),
        Bytes(Vec<u8>),
        Fixed32([u8; 4]),
    }

    #[derive(Debug, Clone)]
    pub(super) struct Field {
        pub(super) number: u32,
        pub(super) value: Value,
    }

    pub fn external_tensors(model: &[u8]) -> Result<Vec<ExternalTensor>, super::CacheError> {
        let mut out = Vec::new();
        for field in parse(model)? {
            if field.number != 7 {
                continue;
            }
            let Value::Bytes(graph) = field.value else {
                return Err(bad("ModelProto.graph is not a message"));
            };
            for field in parse(&graph)? {
                if field.number != 5 {
                    continue;
                }
                let Value::Bytes(tensor) = field.value else {
                    return Err(bad("GraphProto.initializer is not a message"));
                };
                if let Some(item) = external_tensor(&tensor)? {
                    out.push(item);
                }
            }
        }
        Ok(out)
    }

    fn external_tensor(bytes: &[u8]) -> Result<Option<ExternalTensor>, super::CacheError> {
        let fields = parse(bytes)?;
        let mut name = String::new();
        let mut dtype: Option<u64> = None;
        let mut shape = Vec::new();
        let mut location = None;
        let mut offset = 0;
        let mut length = None;
        for field in fields {
            match (field.number, field.value) {
                (8, Value::Bytes(value)) => name = text(&value)?,
                (2, Value::Varint(value)) => dtype = Some(value),
                (1, Value::Varint(value)) => shape.push(value as i64),
                (1, Value::Bytes(packed)) => {
                    let mut pos = 0;
                    while pos < packed.len() {
                        let (value, used) = varint(&packed, pos)?;
                        pos = used;
                        shape.push(value as i64);
                    }
                }
                (13, Value::Bytes(entry)) => {
                    let (key, value) = string_entry(&entry)?;
                    match key.as_str() {
                        "location" => location = Some(value),
                        "offset" => {
                            offset = value
                                .parse()
                                .map_err(|_| bad("external_data offset is not a number"))?
                        }
                        "length" => {
                            length = Some(
                                value
                                    .parse()
                                    .map_err(|_| bad("external_data length is not a number"))?,
                            )
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        // Тензоры без внешних данных (например, int64-константы графа) не
        // трогаем: их ORT загружает сам.
        let Some(location) = location else {
            return Ok(None);
        };
        let dtype = match dtype {
            Some(1) => super::super::manifest::DTYPE_FLOAT32.to_string(),
            Some(10) => super::super::manifest::DTYPE_FLOAT16.to_string(),
            Some(other) => {
                return Err(bad(&format!(
                    "external initializer {name} has data_type {other}"
                )));
            }
            None => {
                return Err(bad(&format!(
                    "external initializer {name} has no data_type"
                )));
            }
        };
        let length = length.ok_or_else(|| bad(&format!("initializer {name} has no length")))?;
        Ok(Some(ExternalTensor {
            name,
            dtype,
            shape,
            location,
            offset,
            length,
        }))
    }

    /// Заменить `location` и `offset` внешних данных у перечисленных тензоров.
    pub fn retarget(
        model: &[u8],
        targets: &HashMap<String, (String, u64)>,
    ) -> Result<Vec<u8>, super::CacheError> {
        let mut out = Vec::with_capacity(model.len());
        for field in parse(model)? {
            if field.number != 7 {
                out.extend(encode(&[field]));
                continue;
            }
            let Value::Bytes(graph) = field.value else {
                return Err(bad("ModelProto.graph is not a message"));
            };
            let mut graph_out = Vec::with_capacity(graph.len());
            for field in parse(&graph)? {
                if field.number != 5 {
                    graph_out.extend(encode(&[field]));
                    continue;
                }
                let Value::Bytes(tensor) = field.value else {
                    return Err(bad("GraphProto.initializer is not a message"));
                };
                let rewritten = retarget_tensor(&tensor, targets)?;
                graph_out.extend(encode(&[Field {
                    number: 5,
                    value: Value::Bytes(rewritten),
                }]));
            }
            out.extend(encode(&[Field {
                number: 7,
                value: Value::Bytes(graph_out),
            }]));
        }
        Ok(out)
    }

    fn retarget_tensor(
        bytes: &[u8],
        targets: &HashMap<String, (String, u64)>,
    ) -> Result<Vec<u8>, super::CacheError> {
        let fields = parse(bytes)?;
        let name = fields
            .iter()
            .find_map(|field| match (field.number, &field.value) {
                (8, Value::Bytes(value)) => text(value).ok(),
                _ => None,
            })
            .unwrap_or_default();
        let Some((file, offset)) = targets.get(&name) else {
            return Ok(bytes.to_vec());
        };
        let mut out = Vec::with_capacity(bytes.len());
        let mut written = false;
        for field in fields {
            if field.number != 13 {
                out.extend(encode(&[field]));
                continue;
            }
            let Value::Bytes(entry) = field.value else {
                return Err(bad("external_data is not a message"));
            };
            let (key, _) = string_entry(&entry)?;
            if key != "location" && key != "offset" {
                out.extend(encode(&[Field {
                    number: 13,
                    value: Value::Bytes(entry),
                }]));
                continue;
            }
            let value = if key == "location" {
                file.clone()
            } else {
                offset.to_string()
            };
            written = true;
            out.extend(encode(&[Field {
                number: 13,
                value: Value::Bytes(string_entry_bytes(&key, &value)),
            }]));
        }
        if !written {
            return Err(bad(&format!(
                "initializer {name} has no external_data location"
            )));
        }
        Ok(out)
    }

    fn string_entry(bytes: &[u8]) -> Result<(String, String), super::CacheError> {
        let mut key = String::new();
        let mut value = String::new();
        for field in parse(bytes)? {
            match (field.number, field.value) {
                (1, Value::Bytes(raw)) => key = text(&raw)?,
                (2, Value::Bytes(raw)) => value = text(&raw)?,
                _ => {}
            }
        }
        Ok((key, value))
    }

    fn string_entry_bytes(key: &str, value: &str) -> Vec<u8> {
        encode(&[
            Field {
                number: 1,
                value: Value::Bytes(key.as_bytes().to_vec()),
            },
            Field {
                number: 2,
                value: Value::Bytes(value.as_bytes().to_vec()),
            },
        ])
    }

    fn text(bytes: &[u8]) -> Result<String, super::CacheError> {
        String::from_utf8(bytes.to_vec()).map_err(|_| bad("string is not utf-8"))
    }

    fn bad(message: &str) -> super::CacheError {
        super::CacheError::Onnx(message.to_string())
    }

    pub(super) fn parse(bytes: &[u8]) -> Result<Vec<Field>, super::CacheError> {
        let mut fields = Vec::new();
        let mut pos = 0usize;
        while pos < bytes.len() {
            let (key, next) = varint(bytes, pos)?;
            pos = next;
            let number = (key >> 3) as u32;
            let wire = (key & 7) as u8;
            if number == 0 {
                return Err(bad("field number 0"));
            }
            let value = match wire {
                0 => {
                    let (value, next) = varint(bytes, pos)?;
                    pos = next;
                    Value::Varint(value)
                }
                1 => {
                    let end = pos + 8;
                    if end > bytes.len() {
                        return Err(bad("truncated fixed64"));
                    }
                    let mut value = [0u8; 8];
                    value.copy_from_slice(&bytes[pos..end]);
                    pos = end;
                    Value::Fixed64(value)
                }
                2 => {
                    let (len, next) = varint(bytes, pos)?;
                    pos = next;
                    let end = pos
                        .checked_add(len as usize)
                        .filter(|end| *end <= bytes.len())
                        .ok_or_else(|| bad("truncated length-delimited field"))?;
                    let value = Value::Bytes(bytes[pos..end].to_vec());
                    pos = end;
                    value
                }
                5 => {
                    let end = pos + 4;
                    if end > bytes.len() {
                        return Err(bad("truncated fixed32"));
                    }
                    let mut value = [0u8; 4];
                    value.copy_from_slice(&bytes[pos..end]);
                    pos = end;
                    Value::Fixed32(value)
                }
                other => return Err(bad(&format!("unsupported wire type {other}"))),
            };
            fields.push(Field { number, value });
        }
        Ok(fields)
    }

    pub(super) fn encode(fields: &[Field]) -> Vec<u8> {
        let mut out = Vec::new();
        for field in fields {
            match &field.value {
                Value::Varint(value) => {
                    put_varint(&mut out, (field.number as u64) << 3);
                    put_varint(&mut out, *value);
                }
                Value::Fixed64(value) => {
                    put_varint(&mut out, ((field.number as u64) << 3) | 1);
                    out.extend_from_slice(value);
                }
                Value::Bytes(value) => {
                    put_varint(&mut out, ((field.number as u64) << 3) | 2);
                    put_varint(&mut out, value.len() as u64);
                    out.extend_from_slice(value);
                }
                Value::Fixed32(value) => {
                    put_varint(&mut out, ((field.number as u64) << 3) | 5);
                    out.extend_from_slice(value);
                }
            }
        }
        out
    }

    fn varint(bytes: &[u8], mut pos: usize) -> Result<(u64, usize), super::CacheError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = *bytes.get(pos).ok_or_else(|| bad("truncated varint"))?;
            pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok((value, pos));
            }
            shift += 7;
            if shift >= 64 {
                return Err(bad("varint is too long"));
            }
        }
    }

    fn put_varint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }
}

/// Кодирование protobuf для тестовых моделей.
#[cfg(test)]
pub(crate) mod testutil {
    pub fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    }

    pub fn field_varint(number: u32, value: u64) -> Vec<u8> {
        [varint(u64::from(number) << 3), varint(value)].concat()
    }

    pub fn field_bytes(number: u32, value: &[u8]) -> Vec<u8> {
        [
            varint((u64::from(number) << 3) | 2),
            varint(value.len() as u64),
            value.to_vec(),
        ]
        .concat()
    }

    fn value_info(name: &str) -> Vec<u8> {
        let dim = field_varint(1, 1);
        let shape = field_bytes(1, &dim);
        let tensor = [field_varint(1, 1), field_bytes(2, &shape)].concat();
        let ty = field_bytes(1, &tensor);
        [field_bytes(1, name.as_bytes()), field_bytes(2, &ty)].concat()
    }

    /// Маленькая настоящая ONNX-модель: `y = Identity(x)`, вход `[1]` f32.
    pub fn tiny_model() -> Vec<u8> {
        let node = [
            field_bytes(1, b"x"),
            field_bytes(2, b"y"),
            field_bytes(4, b"Identity"),
        ]
        .concat();
        let graph = [
            field_bytes(1, &node),
            field_bytes(2, b"tiny"),
            field_bytes(11, &value_info("x")),
            field_bytes(12, &value_info("y")),
        ]
        .concat();
        let opset = field_varint(2, 17);
        [
            field_varint(1, 8),
            field_bytes(8, &opset),
            field_bytes(7, &graph),
        ]
        .concat()
    }

    /// Модель `y = Identity(w)` с инициализатором `w` во внешнем файле.
    pub fn external_initializer_model() -> Vec<u8> {
        let entry = |key: &str, value: &str| {
            [
                field_bytes(1, key.as_bytes()),
                field_bytes(2, value.as_bytes()),
            ]
            .concat()
        };
        let tensor = [
            field_varint(1, 1),
            field_varint(2, 1),
            field_bytes(8, b"w"),
            field_bytes(13, &entry("location", "w.bin")),
            field_bytes(13, &entry("offset", "0")),
            field_bytes(13, &entry("length", "4")),
        ]
        .concat();
        let node = [
            field_bytes(1, b"w"),
            field_bytes(2, b"y"),
            field_bytes(4, b"Identity"),
        ]
        .concat();
        let graph = [
            field_bytes(1, &node),
            field_bytes(2, b"tiny"),
            field_bytes(5, &tensor),
            field_bytes(12, &value_info("y")),
        ]
        .concat();
        let opset = field_varint(2, 17);
        [
            field_varint(1, 8),
            field_bytes(8, &opset),
            field_bytes(7, &graph),
        ]
        .concat()
    }

    /// Модель с двумя внешними инициализаторами; ORT её не грузит, её читает
    /// только разбор внешних данных.
    pub fn external_model() -> Vec<u8> {
        let entry = |key: &str, value: &str| {
            [
                field_bytes(1, key.as_bytes()),
                field_bytes(2, value.as_bytes()),
            ]
            .concat()
        };
        let tensor = |name: &str, length: u64, location: &str, offset: u64| {
            [
                field_varint(1, 4),
                field_varint(2, 10),
                field_bytes(8, name.as_bytes()),
                field_bytes(13, &entry("location", location)),
                field_bytes(13, &entry("length", &length.to_string())),
                field_bytes(13, &entry("offset", &offset.to_string())),
            ]
            .concat()
        };
        let graph = [
            field_bytes(5, &tensor("w", 8, "w.onnx.data", 0)),
            field_bytes(5, &tensor("b", 8, "w.onnx.data", 8)),
        ]
        .concat();
        [field_varint(1, 8), field_bytes(7, &graph)].concat()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::testutil::{external_model, field_bytes, varint};
    use super::*;

    fn key() -> CacheKey {
        CacheKey {
            ort_version: "1.23.2".into(),
            ort_lib_sha256: "a".repeat(64),
            ep: "CUDAExecutionProvider",
            ep_options: "cudnn_conv_algo_search=HEURISTIC".into(),
            compute_capability: "7.0".into(),
            manifest_sha256: "b".repeat(64),
        }
    }

    #[test]
    fn cache_key_changes_with_each_field() {
        let base = key();
        let mut names = BTreeSet::new();
        names.insert(base.dir_name());
        let variants = [
            CacheKey {
                ort_version: "1.24.0".into(),
                ..key()
            },
            CacheKey {
                ort_lib_sha256: "c".repeat(64),
                ..key()
            },
            CacheKey {
                ep: "CPUExecutionProvider",
                ..key()
            },
            CacheKey {
                ep_options: "cudnn_conv_algo_search=DEFAULT".into(),
                ..key()
            },
            CacheKey {
                compute_capability: "8.6".into(),
                ..key()
            },
            CacheKey {
                manifest_sha256: "d".repeat(64),
                ..key()
            },
        ];
        for variant in variants {
            let name = variant.dir_name();
            assert!(names.insert(name.clone()), "key {name} repeats");
        }
        // Имя каталога — sha256 в hex.
        assert_eq!(base.dir_name().len(), 64);
    }

    #[test]
    fn publish_atomic_never_leaves_partial_dir() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("graphs").join("entry");
        let first = root.path().join("first");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::write(first.join("a"), b"a").unwrap();
        std::fs::write(first.join("b"), b"b").unwrap();
        publish_atomic(&first, &dest).unwrap();
        assert!(dest.join("a").is_file() && dest.join("b").is_file());
        assert!(!first.exists());

        let second = root.path().join("second");
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("c"), b"c").unwrap();
        publish_atomic(&second, &dest).unwrap();
        assert!(dest.join("c").is_file());
        assert!(!dest.join("a").exists());
        let leftovers: Vec<_> = std::fs::read_dir(root.path().join("graphs"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "entry")
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
    }

    #[test]
    fn onnx_retarget_rewrites_external_paths() {
        let model = external_model();
        let tensors = onnx::external_tensors(&model).unwrap();
        assert_eq!(tensors.len(), 2);
        assert_eq!(tensors[0].name, "w");
        assert_eq!(tensors[0].dtype, "float16");
        assert_eq!(tensors[0].shape, vec![4]);
        assert_eq!(tensors[0].location, "w.onnx.data");
        assert_eq!(tensors[1].offset, 8);

        let mut targets = HashMap::new();
        targets.insert("w".to_string(), ("weights.bin".to_string(), 64));
        targets.insert("b".to_string(), (EXTRA_FILE.to_string(), 128));
        let rewritten = onnx::retarget(&model, &targets).unwrap();
        let after = onnx::external_tensors(&rewritten).unwrap();
        assert_eq!(after[0].location, "weights.bin");
        assert_eq!(after[0].offset, 64);
        assert_eq!(after[0].length, 8);
        assert_eq!(after[0].shape, vec![4]);
        assert_eq!(after[1].location, EXTRA_FILE);
        assert_eq!(after[1].offset, 128);
        // Модель без целей не меняется.
        assert_eq!(onnx::retarget(&model, &HashMap::new()).unwrap(), model);
    }

    #[test]
    fn onnx_wire_roundtrip_keeps_unknown_fields() {
        let raw = [
            varint(9 << 3),
            varint(7),
            field_bytes(4, b"payload"),
            varint((2 << 3) | 1),
            vec![1, 2, 3, 4, 5, 6, 7, 8],
            varint((3 << 3) | 5),
            vec![9, 10, 11, 12],
        ]
        .concat();
        let fields = onnx::parse(&raw).unwrap();
        assert_eq!(onnx::encode(&fields), raw);
    }

    #[test]
    fn cache_open_rejects_foreign_map() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("graphs").join(key().dir_name());
        std::fs::create_dir_all(&dir).unwrap();
        for graph in manifest::REQUIRED_GRAPHS {
            std::fs::write(dir.join(format!("{graph}.onnx")), b"x").unwrap();
        }
        std::fs::write(dir.join(EXTRA_FILE), b"x").unwrap();
        let map = CachedInitializers {
            format: CACHE_FORMAT,
            graphs: manifest::REQUIRED_GRAPHS
                .iter()
                .map(|graph| {
                    (
                        graph.to_string(),
                        vec![InitializerRef {
                            name: "w".into(),
                            file: "elsewhere.bin".into(),
                            offset: 0,
                            length: 1,
                            dtype: "float16".into(),
                            shape: vec![1],
                        }],
                    )
                })
                .collect(),
        };
        std::fs::write(
            dir.join(INITIALIZERS_FILE),
            serde_json::to_vec(&map).unwrap(),
        )
        .unwrap();
        let err = open(root.path(), &key(), &manifest::REQUIRED_GRAPHS).unwrap_err();
        assert!(err.to_string().contains("elsewhere.bin"), "{err}");
    }

    /// Собранный кэш с корректным `cache.json`.
    fn valid_cache(root: &Path) -> PathBuf {
        let dir = root.join("graphs").join(key().dir_name());
        std::fs::create_dir_all(&dir).unwrap();
        for graph in manifest::REQUIRED_GRAPHS {
            std::fs::write(dir.join(format!("{graph}.onnx")), format!("graph {graph}")).unwrap();
        }
        std::fs::write(dir.join(EXTRA_FILE), b"extra data 0123456789").unwrap();
        std::fs::write(dir.join(WEIGHTS_LINK), vec![0u8; 64]).unwrap();
        let refs = vec![InitializerRef {
            name: "w".into(),
            file: EXTRA_FILE.into(),
            offset: 0,
            length: 10,
            dtype: "float16".into(),
            shape: vec![5],
        }];
        let map = CachedInitializers {
            format: CACHE_FORMAT,
            graphs: manifest::REQUIRED_GRAPHS
                .iter()
                .map(|graph| (graph.to_string(), refs.clone()))
                .collect(),
        };
        std::fs::write(
            dir.join(INITIALIZERS_FILE),
            serde_json::to_vec_pretty(&map).unwrap(),
        )
        .unwrap();
        write_cache_manifest(&dir, &key(), &manifest::REQUIRED_GRAPHS).unwrap();
        dir
    }

    #[test]
    fn cache_open_accepts_a_consistent_package() {
        let root = tempfile::tempdir().unwrap();
        valid_cache(root.path());
        let entry = open(root.path(), &key(), &manifest::REQUIRED_GRAPHS)
            .unwrap()
            .expect("the package opens");
        assert!(entry.graph("whole").is_some());
    }

    /// Смещение инициализатора переписано на другой тензор того же размера:
    /// границы целы, граф на месте, но веса уже другие.
    #[test]
    fn cache_open_rejects_a_tampered_initializer_map() {
        let root = tempfile::tempdir().unwrap();
        let dir = valid_cache(root.path());
        let mut map: CachedInitializers =
            serde_json::from_slice(&std::fs::read(dir.join(INITIALIZERS_FILE)).unwrap()).unwrap();
        for refs in map.graphs.values_mut() {
            refs[0].offset = 10;
        }
        std::fs::write(
            dir.join(INITIALIZERS_FILE),
            serde_json::to_vec_pretty(&map).unwrap(),
        )
        .unwrap();
        let err = open(root.path(), &key(), &manifest::REQUIRED_GRAPHS).unwrap_err();
        assert!(err.to_string().contains("sha256"), "{err}");
    }

    #[test]
    fn cache_open_rejects_a_tampered_graph() {
        let root = tempfile::tempdir().unwrap();
        let dir = valid_cache(root.path());
        let path = dir.join("whole.onnx");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.push(0);
        std::fs::write(&path, bytes).unwrap();
        let err = open(root.path(), &key(), &manifest::REQUIRED_GRAPHS).unwrap_err();
        assert!(err.to_string().contains("whole.onnx: sha256"), "{err}");
    }

    #[test]
    fn cache_open_rejects_a_tampered_extra_bin() {
        let root = tempfile::tempdir().unwrap();
        let dir = valid_cache(root.path());
        let path = dir.join(EXTRA_FILE);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(&path, bytes).unwrap();
        let err = open(root.path(), &key(), &manifest::REQUIRED_GRAPHS).unwrap_err();
        assert!(err.to_string().contains("extra.bin: sha256"), "{err}");
    }

    /// Без `cache.json` отпечатков нет, и пакету нельзя верить.
    #[test]
    fn cache_open_rejects_a_package_without_digests() {
        let root = tempfile::tempdir().unwrap();
        let dir = valid_cache(root.path());
        std::fs::remove_file(dir.join(CACHE_MANIFEST_FILE)).unwrap();
        let err = open(root.path(), &key(), &manifest::REQUIRED_GRAPHS).unwrap_err();
        assert!(err.to_string().contains(CACHE_MANIFEST_FILE), "{err}");
    }

    /// Сбой обмена оставляет прежний кэш на месте: окна без каталога нет.
    #[test]
    fn failed_exchange_keeps_the_old_cache() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("graphs").join("entry");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("old"), b"old").unwrap();
        let missing = root.path().join("missing");
        let err = publish_atomic(&missing, &dest).unwrap_err();
        assert!(err.raw_os_error().is_some(), "{err}");
        assert!(dest.join("old").is_file(), "the old cache was disturbed");
    }
}
