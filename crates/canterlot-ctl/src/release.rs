use std::{
    collections::BTreeMap,
    fmt::Write as FmtWrite,
    fs,
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use flate2::read::GzDecoder;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use crate::{cli::Version, error::CtlError};

/// Источник релизов: две базовые ссылки и репозиторий, из которого берутся теги.
#[derive(Clone, Debug)]
pub struct ReleaseSource {
    pub api_base: Url,
    pub download_base: Url,
    pub repo: String,
}

impl Default for ReleaseSource {
    fn default() -> Self {
        Self {
            api_base: Url::parse("https://api.github.com/").expect("fixed url"),
            download_base: Url::parse("https://github.com/").expect("fixed url"),
            repo: "Fenicu/canterlot".into(),
        }
    }
}

impl ReleaseSource {
    fn latest_url(&self) -> Result<Url, CtlError> {
        Ok(self
            .api_base
            .join(&format!("repos/{}/releases/latest", self.repo))?)
    }

    fn asset_url(&self, tag: &str, name: &str) -> Result<Url, CtlError> {
        Ok(self
            .download_base
            .join(&format!("{}/releases/download/{}/{}", self.repo, tag, name))?)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Assets {
    pub hub: String,
    pub worker: String,
    pub web: String,
    pub csp: String,
    pub ctl: String,
    pub install: String,
    pub sums: String,
}

impl Assets {
    pub fn names(&self) -> [&str; 7] {
        [
            &self.hub,
            &self.worker,
            &self.web,
            &self.csp,
            &self.ctl,
            &self.install,
            &self.sums,
        ]
    }
}

pub fn asset_names(v: &Version) -> Assets {
    let x = v.as_str();
    Assets {
        hub: format!("canterlot-hub-{x}-x86_64-linux-gnu.tar.gz"),
        worker: format!("canterlot-worker-{x}-x86_64-linux-gnu.tar.gz"),
        web: format!("canterlot-web-{x}.tar.gz"),
        csp: format!("canterlot-csp-{x}.txt"),
        ctl: format!("canterlot-{x}-x86_64-linux.tar.gz"),
        install: "install.sh".into(),
        sums: "SHA256SUMS".into(),
    }
}

#[derive(Clone, Debug)]
pub struct Staged {
    pub version: Version,
    pub dir: PathBuf,
    pub files: BTreeMap<String, PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayloadKind {
    File,
    Directory,
}

/// Один элемент выпуска: путь относительно корня дерева, тип, права, размер и хеш.
/// Запись в операции хранит этот манифест как доказательство установленного выпуска.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct PayloadEntry {
    pub path: String,
    pub kind: PayloadKind,
    pub mode: u32,
    pub size: u64,
    pub sha256: Option<String>,
}

/// Доказательство подготовки выпуска: выбранная версия, архивы и установленное дерево.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReleaseEvidence {
    pub version: String,
    pub hub_archive_sha256: String,
    pub web_archive_sha256: String,
    pub csp_source_sha256: String,
    pub csp: PayloadEntry,
    pub hub: Vec<PayloadEntry>,
    pub web: Vec<PayloadEntry>,
}

#[derive(Deserialize)]
struct Latest {
    tag_name: String,
}

pub async fn resolve(src: &ReleaseSource, want: Option<&Version>) -> Result<Version, CtlError> {
    if let Some(version) = want {
        return Ok(version.clone());
    }
    let client = crate::tls::client();
    let body = download(&client, src.latest_url()?, MAX_JSON_BYTES).await?;
    let latest: Latest = serde_json::from_slice(&body)?;
    let tag = latest
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&latest.tag_name);
    Version::parse(tag)
}

/// Потолок тела ответа API: список релизов вместе с заметками заметно меньше.
const MAX_JSON_BYTES: usize = 1024 * 1024;

/// Потолок файла выпуска: самый большой архив с запасом меньше этого.
pub const MAX_ASSET_BYTES: usize = 256 * 1024 * 1024;

/// Тело ответа целиком, но не больше `max_bytes`; потолок задаёт вызывающий.
/// Читается частями, поэтому заведомо большой ответ не занимает память целиком.
pub async fn download(
    client: &reqwest::Client,
    url: Url,
    max_bytes: usize,
) -> Result<Vec<u8>, CtlError> {
    let mut response = client.get(url.clone()).send().await?.error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > max_bytes {
            return Err(CtlError::BodyTooLarge(format!(
                "{url} exceeds {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Имя актива должно быть обычным именем файла: каталоги и `..` отсюда не проходят.
fn safe_name(name: &str) -> Result<&str, CtlError> {
    let path = Path::new(name);
    if name.is_empty()
        || matches!(name, "." | "..")
        || path.components().count() != 1
        || path.file_name().and_then(|part| part.to_str()) != Some(name)
    {
        return Err(CtlError::UnsafeArchive(name.into()));
    }
    Ok(name)
}

pub async fn fetch(
    src: &ReleaseSource,
    v: &Version,
    assets: &[&str],
    into: &Path,
) -> Result<Staged, CtlError> {
    fs::create_dir_all(into)?;
    let dir = into.join(format!(".stage-{}", Uuid::now_v7()));
    fs::create_dir(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    let client = crate::tls::client();
    // Все файлы берутся из одного заранее разрешённого тега, даже если «последний» изменился.
    let tag = format!("v{}", v.as_str());
    let mut files = BTreeMap::new();
    for &name in assets {
        let name = safe_name(name)?;
        let url = src.asset_url(&tag, name)?;
        let bytes = download(&client, url, MAX_ASSET_BYTES).await?;
        let path = dir.join(name);
        fs::write(&path, &bytes)?;
        files.insert(name.to_string(), path);
    }
    // SHA256SUMS не может содержать собственную контрольную сумму.
    let check: Vec<&str> = assets
        .iter()
        .copied()
        .filter(|name| *name != "SHA256SUMS")
        .collect();
    verify_files(&dir, &dir.join("SHA256SUMS"), &check)?;
    Ok(Staged {
        version: v.clone(),
        dir,
        files,
    })
}

/// Версия каталога выпуска: строка `version=` в `RELEASE` (формат `ключ=значение`, как его
/// пишет build-release.sh), иначе имя единственного архива хаба в каталоге.
pub fn dir_version(dir: &Path) -> Result<Version, CtlError> {
    match fs::read_to_string(dir.join("RELEASE")) {
        Ok(text) => {
            for line in text.lines() {
                if let Some((key, value)) = line.split_once('=')
                    && key.trim() == "version"
                {
                    return Version::parse(value.trim().trim_matches('"'));
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        // Машине воркера нужен только его архив: версия читается и из его имени.
        if let Some(rest) = name
            .strip_prefix("canterlot-hub-")
            .or_else(|| name.strip_prefix("canterlot-worker-"))
            && let Some(version) = rest.strip_suffix("-x86_64-linux-gnu.tar.gz")
        {
            let version = Version::parse(version)?;
            if !found.contains(&version) {
                found.push(version);
            }
        }
    }
    match found.as_slice() {
        [one] => Ok(one.clone()),
        _ => Err(CtlError::AssetMissing("version".into())),
    }
}

pub fn from_dir(dir: &Path, assets: &[&str]) -> Result<Staged, CtlError> {
    let check: Vec<&str> = assets
        .iter()
        .copied()
        .filter(|name| *name != "SHA256SUMS")
        .collect();
    verify_files(dir, &dir.join("SHA256SUMS"), &check)?;
    let mut files = BTreeMap::new();
    for &name in assets {
        let name = safe_name(name)?;
        let path = dir.join(name);
        if !path.is_file() {
            return Err(CtlError::AssetMissing(name.into()));
        }
        files.insert(name.to_string(), path);
    }
    Ok(Staged {
        version: dir_version(dir)?,
        dir: dir.to_path_buf(),
        files,
    })
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Для имени должна быть ровно одна подходящая строка с совпадающим хэшем.
/// Две строки на один файл — уже подмена: последняя не выигрывает у первой.
pub fn verify(sums: &str, name: &str, bytes: &[u8]) -> Result<(), CtlError> {
    let name = safe_name(name)?;
    let mut found: Option<&str> = None;
    for line in sums.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let hash = parts.next().unwrap_or_default();
        let raw = parts.next().unwrap_or_default().trim();
        let file = raw.strip_prefix('*').unwrap_or(raw);
        if file != name || hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        if found.is_some() {
            return Err(CtlError::ChecksumDuplicate(name.into()));
        }
        found = Some(hash);
    }
    let want = found.ok_or_else(|| CtlError::ChecksumMissing(name.into()))?;
    let got = hex(&Sha256::digest(bytes));
    if got != want.to_ascii_lowercase() {
        return Err(CtlError::ChecksumMismatch(name.into()));
    }
    Ok(())
}

/// Сверяет набор файлов каталога с одним `SHA256SUMS`; отсутствующий файл — ошибка актива.
fn verify_files(dir: &Path, sums: &Path, names: &[&str]) -> Result<(), CtlError> {
    let text = match fs::read_to_string(sums) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(CtlError::ChecksumMissing(sums.display().to_string()));
        }
        Err(err) => return Err(err.into()),
    };
    for &name in names {
        let name = safe_name(name)?;
        let bytes = match fs::read(dir.join(name)) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(CtlError::AssetMissing(name.into()));
            }
            Err(err) => return Err(err.into()),
        };
        verify(&text, name, &bytes)?;
    }
    Ok(())
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn absolute(path: &Path) -> Result<PathBuf, CtlError> {
    if path.is_absolute() {
        return Ok(normalize(path));
    }
    Ok(normalize(&std::env::current_dir()?.join(path)))
}

fn unsafe_path(path: &Path) -> bool {
    path.as_os_str().is_empty()
        || path.components().any(|part| {
            matches!(
                part,
                Component::RootDir | Component::ParentDir | Component::Prefix(_)
            )
        })
}

/// Распаковывает архив, не допуская выход за `dest` через пути или символические ссылки.
pub fn extract_tar_gz(archive: &Path, dest: &Path) -> Result<(), CtlError> {
    fs::create_dir_all(dest)?;
    let root = absolute(dest)?;
    let file = fs::File::open(archive)?;
    let mut archive = tar::Archive::new(GzDecoder::new(file));
    let entries = archive.entries()?;
    for entry in entries {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if unsafe_path(&path) {
            return Err(CtlError::UnsafeArchive(path.display().to_string()));
        }
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            let link = entry.link_name()?.ok_or_else(|| {
                CtlError::UnsafeArchive(format!("link without target: {}", path.display()))
            })?;
            if unsafe_path(&link) {
                return Err(CtlError::UnsafeArchive(format!(
                    "link {} -> {}",
                    path.display(),
                    link.display()
                )));
            }
            let base = path.parent().unwrap_or_else(|| Path::new(""));
            if !normalize(&root.join(base).join(&link)).starts_with(&root) {
                return Err(CtlError::UnsafeArchive(format!(
                    "link {} -> {}",
                    path.display(),
                    link.display()
                )));
            }
        }
        entry
            .unpack_in(&root)
            .map_err(|err| CtlError::UnsafeArchive(err.to_string()))?;
    }
    Ok(())
}

/// Сверяет уже распакованное дерево с выбранным архивом без перехода по ссылкам.
/// Оставлено для проверок, которым нужен точный манифест; adopt использует
/// `inspect_archive` и `scan_tree` отдельно, чтобы проверить всё до первой записи.
pub fn verify_tree(archive: &Path, dest: &Path) -> Result<u64, CtlError> {
    let expected = inspect_archive(archive)?;
    let actual = scan_tree(dest)
        .map_err(|err| payload_conflict(archive, dest, Path::new("."), &err.to_string()))?;
    if let Some(diff) = manifest_difference(&expected, &actual) {
        return Err(payload_conflict(archive, dest, Path::new("."), &diff));
    }
    Ok(expected
        .iter()
        .filter(|entry| entry.kind == PayloadKind::File)
        .count() as u64)
}

/// Манифест архива выпуска. В payload допускаются только обычные файлы и каталоги:
/// ссылки, специальные файлы, пустые файлы, дубли путей и выход за корень — отказ.
pub fn inspect_archive(archive: &Path) -> Result<Vec<PayloadEntry>, CtlError> {
    let file = fs::File::open(archive)?;
    let mut tar = tar::Archive::new(GzDecoder::new(file));
    let mut found: BTreeMap<String, PayloadEntry> = BTreeMap::new();
    for entry in tar.entries()? {
        let mut entry = entry?;
        let raw = entry.path()?.into_owned();
        if unsafe_path(&raw) {
            return Err(CtlError::UnsafeArchive(format!(
                "release payload path {} leaves its root",
                raw.display()
            )));
        }
        let path = normalize(&raw);
        let Some(text) = path.to_str() else {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "release payload path {} is not UTF-8",
                path.display()
            )));
        };
        if text.is_empty() {
            continue;
        }
        let kind = entry.header().entry_type();
        if !kind.is_dir() && !kind.is_file() {
            return Err(CtlError::UnsafeArchive(format!(
                "release payload entry {text} is not a regular file or directory"
            )));
        }
        let raw_mode = entry.header().mode()?;
        if !safe_mode(raw_mode) {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "release payload entry {text} has unsafe mode {:04o}",
                raw_mode & 0o7777
            )));
        }
        let mode = raw_mode & 0o777;
        let item = if kind.is_dir() {
            PayloadEntry {
                path: text.into(),
                kind: PayloadKind::Directory,
                mode,
                size: 0,
                sha256: None,
            }
        } else if kind.is_file() {
            let declared = entry.header().size()?;
            if declared == 0 {
                return Err(CtlError::ReleasePayloadInvalid(format!(
                    "release payload file {text} is empty"
                )));
            }
            let (size, sha256) = hash_reader(&mut entry)?;
            if size != declared {
                return Err(CtlError::ReleasePayloadInvalid(format!(
                    "release payload file {text} is truncated: {size} of {declared} bytes"
                )));
            }
            PayloadEntry {
                path: text.into(),
                kind: PayloadKind::File,
                mode,
                size,
                sha256: Some(sha256),
            }
        } else {
            return Err(CtlError::UnsafeArchive(format!(
                "release payload entry {text} is not a regular file or directory"
            )));
        };
        if found.insert(item.path.clone(), item).is_some() {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "release payload repeats {text}"
            )));
        }
    }
    Ok(found.into_values().collect())
}

/// Манифест уже установленного дерева. Ссылки, специальные файлы, жёсткие ссылки и
/// пустые файлы здесь тоже не принимаются: сверять и хранить их как выпуск нельзя.
pub fn scan_tree(root: &Path) -> Result<Vec<PayloadEntry>, CtlError> {
    refuse_symlink_components(root, "release directory")?;
    let meta = fs::symlink_metadata(root)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} is not a plain directory",
            root.display()
        )));
    }
    let mut found = Vec::new();
    scan_dir(root, root, &mut found)?;
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

fn scan_dir(root: &Path, dir: &Path, found: &mut Vec<PayloadEntry>) -> Result<(), CtlError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .map_err(|_| CtlError::ReleasePayloadInvalid(path.display().to_string()))?;
        let Some(text) = rel.to_str() else {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "release path {} is not UTF-8",
                rel.display()
            )));
        };
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "release path {text} is a symbolic link"
            )));
        }
        let meta = fs::symlink_metadata(&path)?;
        let raw_mode = meta.permissions().mode();
        if !safe_mode(raw_mode) {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "release path {text} has unsafe mode {:04o}",
                raw_mode & 0o7777
            )));
        }
        let mode = raw_mode & 0o777;
        if kind.is_dir() {
            found.push(PayloadEntry {
                path: text.into(),
                kind: PayloadKind::Directory,
                mode,
                size: 0,
                sha256: None,
            });
            scan_dir(root, &path, found)?;
        } else if kind.is_file() {
            let (size, sha256) = hash_file_nofollow(&path)?;
            if size == 0 {
                return Err(CtlError::ReleasePayloadInvalid(format!(
                    "release file {text} is empty"
                )));
            }
            found.push(PayloadEntry {
                path: text.into(),
                kind: PayloadKind::File,
                mode,
                size,
                sha256: Some(sha256),
            });
        } else {
            return Err(CtlError::ReleasePayloadInvalid(format!(
                "release path {text} is not a regular file or directory"
            )));
        }
    }
    Ok(())
}

/// Один установленный файл как элемент манифеста: без ссылок, жёстких ссылок и пустых
/// файлов. Используется для CSP, который лежит рядом с деревом выпуска.
pub fn inspect_file(path: &Path) -> Result<PayloadEntry, CtlError> {
    refuse_symlink_components(path, "release file")?;
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.nlink() != 1 {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} has multiple hard links",
            path.display()
        )));
    }
    let raw_mode = meta.permissions().mode();
    if !safe_mode(raw_mode) {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} has unsafe mode {:04o}",
            path.display(),
            raw_mode & 0o7777
        )));
    }
    let (size, sha256) = hash_file_nofollow(path)?;
    if size == 0 {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} is empty",
            path.display()
        )));
    }
    Ok(PayloadEntry {
        path: path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("csp.txt")
            .into(),
        kind: PayloadKind::File,
        mode: raw_mode & 0o777,
        size,
        sha256: Some(sha256),
    })
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// SHA-256 выбранного файла выпуска; читается потоком, без загрузки целиком.
pub fn sha256_file(path: &Path) -> Result<String, CtlError> {
    let mut file = fs::File::open(path)?;
    let (size, sha256) = hash_reader(&mut file)?;
    if size == 0 {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "release file {} is empty",
            path.display()
        )));
    }
    Ok(sha256)
}

/// Первое расхождение двух манифестов словами. Для точных проверок (hub bin и
/// записанное доказательство) лишний файл — тоже расхождение.
pub fn manifest_difference(expected: &[PayloadEntry], actual: &[PayloadEntry]) -> Option<String> {
    let actual: BTreeMap<&str, &PayloadEntry> = actual
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let expected_paths: BTreeMap<&str, &PayloadEntry> = expected
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    for entry in expected {
        match actual.get(entry.path.as_str()) {
            None => return Some(format!("{} is missing", entry.path)),
            Some(got) if *got != entry => {
                return Some(format!(
                    "{} differs (kind, mode, size or content)",
                    entry.path
                ));
            }
            Some(_) => {}
        }
    }
    for entry in actual.values() {
        if !expected_paths.contains_key(entry.path.as_str()) {
            return Some(format!("{} is not part of the release", entry.path));
        }
    }
    None
}

fn payload_conflict(archive: &Path, dest: &Path, rel: &Path, detail: &str) -> CtlError {
    let name = archive
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("release archive");
    CtlError::ReleasePayloadConflict(format!(
        "{} in {} is not the file from {name}: {detail}. The release payload was left unchanged; run `sudo canterlot adopt abort` if an operation is in progress, then retry with a genuinely distinct target version and a verified bundle",
        rel.display(),
        dest.display()
    ))
}

fn refuse_symlink_components(path: &Path, label: &str) -> Result<(), CtlError> {
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(CtlError::ReleasePayloadInvalid(format!(
                    "{label} {} has a symbolic link at {}",
                    path.display(),
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn safe_mode(mode: u32) -> bool {
    mode & 0o7000 == 0 && mode & 0o002 == 0
}

fn hash_reader(reader: &mut impl Read) -> Result<(u64, String), CtlError> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((total, hex(&hasher.finalize())))
}

fn hash_file_nofollow(path: &Path) -> Result<(u64, String), CtlError> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.nlink() != 1 {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} has multiple hard links",
            path.display()
        )));
    }
    let (size, sha256) = hash_reader(&mut file)?;
    if size != meta.len() {
        return Err(CtlError::ReleasePayloadInvalid(format!(
            "{} changed while it was read",
            path.display()
        )));
    }
    Ok((size, sha256))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    #[test]
    fn asset_names_follow_release_contract() {
        let v = Version::parse("1.2.3").unwrap();
        let a = asset_names(&v);
        assert_eq!(a.hub, "canterlot-hub-1.2.3-x86_64-linux-gnu.tar.gz");
        assert_eq!(a.worker, "canterlot-worker-1.2.3-x86_64-linux-gnu.tar.gz");
        assert_eq!(a.web, "canterlot-web-1.2.3.tar.gz");
        assert_eq!(a.csp, "canterlot-csp-1.2.3.txt");
        assert_eq!(a.ctl, "canterlot-1.2.3-x86_64-linux.tar.gz");
        assert_eq!(a.install, "install.sh");
        assert_eq!(a.sums, "SHA256SUMS");
    }

    #[test]
    fn dir_version_reads_key_value_release_and_falls_back_to_hub_archive() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path()
                .join("canterlot-hub-1.4.0-x86_64-linux-gnu.tar.gz"),
            b"",
        )
        .unwrap();
        assert_eq!(dir_version(dir.path()).unwrap().as_str(), "1.4.0");
        fs::write(
            dir.path().join("RELEASE"),
            "sha=0123456789ab\nversion=1.4.0\nsource=0000000000000000000000000000000000000000\n",
        )
        .unwrap();
        assert_eq!(dir_version(dir.path()).unwrap().as_str(), "1.4.0");
        fs::write(dir.path().join("RELEASE"), "sha=0123456789ab\n").unwrap();
        assert_eq!(dir_version(dir.path()).unwrap().as_str(), "1.4.0");
    }

    #[test]
    fn hex_of_known_bytes() {
        assert_eq!(hex(b"\x00\xff"), "00ff");
    }

    fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        tar_gz_mode(files, 0o644)
    }

    fn tar_gz_mode(files: &[(&str, &[u8])], mode: u32) -> Vec<u8> {
        use flate2::{Compression, write::GzEncoder};
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(mode);
            header.set_cksum();
            builder.append_data(&mut header, name, *data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn inspect_archive_rejects_setuid_payload_files() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir
            .path()
            .join("canterlot-hub-1.2.3-x86_64-linux-gnu.tar.gz");
        fs::write(&archive, tar_gz_mode(&[("canterlot-hub", b"hub")], 0o4755)).unwrap();
        let err = inspect_archive(&archive).unwrap_err();
        assert!(err.to_string().contains("unsafe mode"), "{err}");
    }

    #[test]
    fn scan_tree_rejects_setuid_installed_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canterlot-hub");
        fs::write(&file, b"hub").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o4755)).unwrap();
        let err = scan_tree(dir.path()).unwrap_err();
        assert!(err.to_string().contains("unsafe mode"), "{err}");
    }

    #[test]
    fn verify_tree_refuses_a_symlinked_entry_instead_of_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("canterlot-web-1.2.3.tar.gz");
        fs::write(&archive_path, tar_gz(&[("200.html", b"same")])).unwrap();
        let dest = dir.path().join("web");
        fs::create_dir(&dest).unwrap();
        let outside = dir.path().join("outside.html");
        fs::write(&outside, b"same").unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("200.html")).unwrap();

        let err = verify_tree(&archive_path, &dest).unwrap_err();
        assert!(
            err.to_string().contains("release_payload_conflict"),
            "{err}"
        );
    }

    #[test]
    fn verify_tree_refuses_a_symlinked_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("canterlot-web-1.2.3.tar.gz");
        fs::write(
            &archive_path,
            tar_gz(&[("_app/version.json", b"{\"version\":\"same\"}\n")]),
        )
        .unwrap();
        let dest = dir.path().join("web");
        fs::create_dir(&dest).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("version.json"), b"{\"version\":\"same\"}\n").unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("_app")).unwrap();

        let err = verify_tree(&archive_path, &dest).unwrap_err();
        assert!(
            err.to_string().contains("release_payload_conflict"),
            "{err}"
        );
    }
}
