//! Файлы инструкций проекта сессии: `CLAUDE.md`, `AGENTS.md` и
//! `AGENTS.override.md` в рабочем каталоге и во всех каталогах выше него до
//! корня git-репозитория. Без репозитория — только рабочий каталог.
//!
//! Клиент называет файл только непрозрачным идентификатором из списка, путь
//! строит воркер. Каждый кандидат обязан лежать ровно в ожидаемом каталоге:
//! каталог-ссылка в цепочке отказывает (`outside_root`), а не уводит в чужое
//! место. Создавать файл можно только в рабочем каталоге или в корне
//! репозитория; правка идёт через те же проверки и атомарную запись, что и
//! глобальные файлы (см. `owner_instructions`).

use super::owner_instructions::{
    self, CODE_NOT_UTF8, CODE_OUTSIDE_ROOT, CODE_SYMLINK, CODE_TOO_LARGE, DIGEST_ABSENT,
    MAX_OWNER_FILE_BYTES, REASON_SYMLINK, ReadOutcome,
};
use canterlot_proto::worker::v1::ProjectFile;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const NAMES: &[&str] = &["CLAUDE.md", "AGENTS.md", "AGENTS.override.md"];

struct Candidate {
    expected: PathBuf,
    dir: PathBuf,
    file_id: String,
    path: String,
    present: bool,
    can_create: bool,
    size: u64,
    mtime_ms: u64,
    digest: String,
    reason: String,
}

struct View {
    root: PathBuf,
    candidates: Vec<Candidate>,
}

/// Раскрыть `.` и `..` без перехода по ссылкам: цепочку проверяем в том виде,
/// в каком её назвала сессия, а не в раскрытом виде.
fn normalize_absolute(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => out = PathBuf::from("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Корень рабочего дерева git по самому git, а не по случайной записи `.git`.
/// Без git (или при зависании) — `None`, и проект остаётся одним каталогом.
fn git_toplevel(workdir: &Path) -> Option<PathBuf> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    let mut child = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait().ok()? {
            Some(status) => {
                if !status.success() {
                    return None;
                }
                let mut text = String::new();
                child.stdout.take()?.read_to_string(&mut text).ok()?;
                let top = PathBuf::from(text.trim());
                if !top.is_absolute() {
                    return None;
                }
                return std::fs::canonicalize(top).ok();
            }
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn candidate_id(expected: &Path) -> String {
    owner_instructions::content_digest(expected.to_string_lossy().as_bytes())
}

fn view(raw_workdir: &str) -> Result<View, &'static str> {
    if raw_workdir.contains('\0') {
        return Err(CODE_OUTSIDE_ROOT);
    }
    let workdir = normalize_absolute(Path::new(raw_workdir)).ok_or(CODE_OUTSIDE_ROOT)?;
    // Рабочий каталог должен существовать, быть каталогом и не быть ссылкой:
    // иначе цепочка выше увела бы чтение и запись в чужое место.
    let Ok(meta) = std::fs::symlink_metadata(&workdir) else {
        return Err(CODE_OUTSIDE_ROOT);
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(CODE_OUTSIDE_ROOT);
    }
    let Ok(canonical) = std::fs::canonicalize(&workdir) else {
        return Err(CODE_OUTSIDE_ROOT);
    };
    if canonical != workdir {
        return Err(CODE_OUTSIDE_ROOT);
    }
    let root = git_toplevel(&workdir)
        .filter(|root| workdir.starts_with(root))
        .unwrap_or_else(|| workdir.clone());
    let mut dirs = Vec::new();
    let mut dir = workdir.clone();
    loop {
        if dirs.len() >= 64 {
            break;
        }
        dirs.push(dir.clone());
        if dir == root {
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        dir = parent.to_path_buf();
    }
    let mut candidates = Vec::new();
    for dir in dirs {
        let dir_is_real = std::fs::canonicalize(&dir)
            .map(|canonical| canonical == dir)
            .unwrap_or(false);
        let create_here = dir_is_real && (dir == workdir || dir == root);
        for name in NAMES {
            let expected = dir.join(name);
            let Some(relative) = expected.strip_prefix(&root).ok() else {
                continue;
            };
            let Some(path) = relative.to_str() else {
                continue;
            };
            let mut candidate = Candidate {
                file_id: candidate_id(&expected),
                path: path.to_owned(),
                expected: expected.clone(),
                dir: dir.clone(),
                present: false,
                can_create: false,
                size: 0,
                mtime_ms: 0,
                digest: DIGEST_ABSENT.into(),
                reason: String::new(),
            };
            if !dir_is_real {
                candidate.reason = CODE_OUTSIDE_ROOT.into();
            } else {
                match owner_instructions::locate(&expected, &dir, true) {
                    Ok(mut located) => match located.existing.as_mut() {
                        Some(file) => {
                            candidate.present = true;
                            if let Some(meta) = located.meta.as_ref() {
                                candidate.size = meta.len();
                                candidate.mtime_ms = owner_instructions::mtime_ms(meta);
                            }
                            match owner_instructions::existing_digest(file) {
                                Ok(digest) => candidate.digest = digest,
                                // Слишком большой файл не редактируем: хвост потерялся бы.
                                Err(CODE_TOO_LARGE) => candidate.reason = CODE_TOO_LARGE.into(),
                                Err(_) => candidate.reason = "unreadable".into(),
                            }
                        }
                        None => {
                            candidate.can_create = create_here;
                        }
                    },
                    Err(CODE_SYMLINK) => candidate.reason = REASON_SYMLINK.into(),
                    Err(code) => candidate.reason = code.into(),
                }
            }
            candidates.push(candidate);
        }
    }
    Ok(View { root, candidates })
}

fn entry(candidate: &Candidate) -> ProjectFile {
    ProjectFile {
        file_id: candidate.file_id.clone(),
        path: candidate.path.clone(),
        present: candidate.present,
        can_create: candidate.can_create,
        size: candidate.size,
        mtime_ms: candidate.mtime_ms,
        digest: candidate.digest.clone(),
        reason: candidate.reason.clone(),
    }
}

/// Список файлов проекта: корень репозитория и записи в порядке от рабочего
/// каталога вверх. Каждый файл проверяется и читается один раз.
pub fn list(raw_workdir: &str) -> Result<(String, Vec<ProjectFile>), &'static str> {
    let view = view(raw_workdir)?;
    let files = view.candidates.iter().map(entry).collect();
    Ok((view.root.to_string_lossy().into_owned(), files))
}

pub struct ReadResult {
    pub file: Option<ProjectFile>,
    pub content: String,
    pub truncated: bool,
    pub code: &'static str,
}

fn find<'a>(view: &'a View, file_id: &str) -> Result<&'a Candidate, &'static str> {
    view.candidates
        .iter()
        .find(|candidate| candidate.file_id == file_id)
        .ok_or(CODE_OUTSIDE_ROOT)
}

/// Прочитать файл по идентификатору из списка. Ответ строится из одного чтения.
pub fn read(raw_workdir: &str, file_id: &str) -> ReadResult {
    let empty = |code| ReadResult {
        file: None,
        content: String::new(),
        truncated: false,
        code,
    };
    let view = match view(raw_workdir) {
        Ok(view) => view,
        Err(code) => return empty(code),
    };
    let candidate = match find(&view, file_id) {
        Ok(candidate) => candidate,
        Err(code) => return empty(code),
    };
    if candidate.reason == CODE_OUTSIDE_ROOT {
        return ReadResult {
            file: Some(entry(candidate)),
            content: String::new(),
            truncated: false,
            code: CODE_OUTSIDE_ROOT,
        };
    }
    match owner_instructions::read_text(&candidate.expected, &candidate.dir) {
        ReadOutcome::Text {
            text,
            size,
            mtime,
            truncated,
            digest,
        } => ReadResult {
            file: Some(ProjectFile {
                present: true,
                size,
                mtime_ms: mtime,
                digest,
                reason: String::new(),
                ..entry(candidate)
            }),
            content: text,
            truncated,
            code: "",
        },
        ReadOutcome::Symlink => ReadResult {
            content: String::new(),
            truncated: false,
            code: CODE_SYMLINK,
            file: Some(entry(candidate)),
        },
        ReadOutcome::Absent => ReadResult {
            content: String::new(),
            truncated: false,
            code: "",
            file: Some(entry(candidate)),
        },
        ReadOutcome::NotText => ReadResult {
            content: String::new(),
            truncated: false,
            code: CODE_NOT_UTF8,
            file: Some(entry(candidate)),
        },
    }
}

pub struct WriteResult {
    pub file: Option<ProjectFile>,
    pub code: &'static str,
    pub current_digest: String,
}

/// Записать файл по идентификатору из списка.
pub fn write_bytes(
    raw_workdir: &str,
    file_id: &str,
    base_digest: &str,
    content: &[u8],
) -> WriteResult {
    let refused = |code, current_digest| WriteResult {
        file: None,
        code,
        current_digest,
    };
    let view = match view(raw_workdir) {
        Ok(view) => view,
        Err(code) => return refused(code, DIGEST_ABSENT.into()),
    };
    let candidate = match find(&view, file_id) {
        Ok(candidate) => candidate,
        Err(code) => return refused(code, DIGEST_ABSENT.into()),
    };
    let base = entry(candidate);
    if candidate.reason == CODE_OUTSIDE_ROOT {
        return WriteResult {
            file: Some(base),
            code: CODE_OUTSIDE_ROOT,
            current_digest: DIGEST_ABSENT.into(),
        };
    }
    if content.len() > MAX_OWNER_FILE_BYTES {
        return WriteResult {
            file: Some(base),
            code: CODE_TOO_LARGE,
            current_digest: DIGEST_ABSENT.into(),
        };
    }
    if std::str::from_utf8(content).is_err() || content.contains(&0) {
        return WriteResult {
            file: Some(base),
            code: CODE_NOT_UTF8,
            current_digest: DIGEST_ABSENT.into(),
        };
    }
    let outcome = owner_instructions::write_at(
        &candidate.expected,
        &candidate.dir,
        true,
        base_digest,
        content,
        candidate.can_create,
    );
    WriteResult {
        file: Some(ProjectFile {
            present: outcome.ok,
            size: outcome.size,
            mtime_ms: outcome.mtime_ms,
            digest: outcome.digest,
            reason: String::new(),
            ..base
        }),
        code: outcome.code,
        current_digest: outcome.current_digest,
    }
}

pub fn write(raw_workdir: &str, file_id: &str, base_digest: &str, content: &str) -> WriteResult {
    write_bytes(raw_workdir, file_id, base_digest, content.as_bytes())
}
