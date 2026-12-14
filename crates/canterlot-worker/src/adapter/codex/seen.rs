//! Запись «какие инструкции видел тред». Codex 0.172.0 применяет
//! `developerInstructions` только на `thread/start`: `thread/resume` и `thread/fork`
//! поле игнорируют, поэтому смена пресета доходит до модели блоком в ходе. Блок,
//! не успевший уйти до конца исполнения, иначе терялся бы вместе с памятью адаптера:
//! следующее исполнение сверяет инструкции хаба с этой записью и повторяет блок.
//!
//! Запись лежит рядом с общим домом canterlot (`<home>-threads/<thread>.json`) и
//! хранит только режим, id пресета, версию и признак подсказки DIL; текст и
//! название пресета на диск не попадают. Битая запись считается отсутствующей
//! и перезаписывается следующей.

use crate::adapter::{InstructionMode, InstructionSpec};
use std::{
    ffi::OsString,
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// Что видел тред: то же сравнение, что `InstructionSpec::same_effect`, плюс
/// подсказка DIL и ревизия инструкции подсказки следующего сообщения. Старые
/// записи без полей читаются как «не видел» и получают подсказку блоком один раз
/// при возобновлении.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Seen {
    pub mode: InstructionMode,
    pub preset_id: Option<Uuid>,
    pub revision: u64,
    #[serde(default)]
    pub dil_seen: bool,
    #[serde(default)]
    pub inline_revision: u64,
}

impl Seen {
    pub fn of(spec: &InstructionSpec) -> Self {
        Self::of_guidance(spec, false, 0)
    }

    pub fn of_dil(spec: &InstructionSpec, dil_hint: bool) -> Self {
        Self::of_guidance(spec, dil_hint, 0)
    }

    pub fn of_guidance(spec: &InstructionSpec, dil_hint: bool, inline_revision: u64) -> Self {
        Self {
            mode: spec.mode,
            preset_id: spec.preset_id,
            revision: spec.revision,
            dil_seen: dil_hint,
            inline_revision,
        }
    }

    pub fn matches(&self, spec: &InstructionSpec) -> bool {
        self.matches_guidance(spec, false, 0)
    }

    pub fn matches_dil(&self, spec: &InstructionSpec, dil_hint: bool) -> bool {
        self.matches_guidance(spec, dil_hint, 0)
    }

    pub fn matches_guidance(
        &self,
        spec: &InstructionSpec,
        dil_hint: bool,
        inline_revision: u64,
    ) -> bool {
        *self == Self::of_guidance(spec, dil_hint, inline_revision)
    }

    /// Совпадают пресет и DIL, без учёта ревизии подсказки. Блок в ходе умеет
    /// доставить только их: сама подсказка в него не входит и не подтверждается.
    pub fn matches_preset_and_dil(&self, spec: &InstructionSpec, dil_hint: bool) -> bool {
        self.mode == spec.mode
            && self.preset_id == spec.preset_id
            && self.revision == spec.revision
            && self.dil_seen == dil_hint
    }
}

/// Итог `SeenStore::forget`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Forgotten {
    /// Убрано файлов.
    pub removed: u32,
    /// Id не годится в имя файла или имя занято каталогом: не тронуто.
    pub skipped: u32,
    /// Не удалось убрать: ошибка файловой системы или подменённый каталог записей.
    pub failed: u32,
}

/// Каталог записей одного воркера.
#[derive(Clone, Debug)]
pub struct SeenStore {
    dir: PathBuf,
}

impl SeenStore {
    /// Записи рядом с общим домом canterlot: `<home>-threads`.
    pub fn beside_home(home: &Path) -> Option<Self> {
        let mut name: OsString = home.file_name()?.to_os_string();
        name.push("-threads");
        Some(Self {
            dir: home.with_file_name(name),
        })
    }

    /// Каталог записей воркера без запуска исполнения: `home_dir` из `[codex]` или
    /// `<data_dir>/codex-home`, как их выбирает `CodexHome::resolve`. Относительный путь адаптер
    /// не использует (дом отклонён), поэтому и записей там быть не может.
    pub fn for_worker(
        config: Option<&crate::config::CodexConfig>,
        data_dir: &Path,
    ) -> Option<Self> {
        let home = config
            .and_then(|config| config.home_dir.clone())
            .unwrap_or_else(|| data_dir.join("codex-home"));
        home.is_absolute()
            .then(|| Self::beside_home(&home))
            .flatten()
    }

    /// Убирает записи названных тредов: только файлы с точным именем `<id>.json` внутри
    /// каталога записей. Идемпотентно: нет файла или каталога — не ошибка. Id, не годный в имя
    /// файла (разделитель, `..`, пусто), пропускается и не доходит до файловой системы.
    /// Ссылка с таким именем снимается сама, цель за пределами каталога не затрагивается;
    /// каталог записей, подменённый ссылкой, не обходится вовсе.
    pub fn forget(&self, thread_ids: &[String]) -> Forgotten {
        let mut done = Forgotten::default();
        let valid: Vec<&String> = thread_ids
            .iter()
            .filter(|id| {
                let ok = valid_thread_id(id);
                if !ok {
                    done.skipped += 1;
                }
                ok
            })
            .collect();
        let lost = u32::try_from(valid.len()).unwrap_or(u32::MAX);
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return done,
            _ => {
                done.failed += lost;
                return done;
            }
        }
        for id in valid {
            let Some(path) = self.path(id) else {
                done.skipped += 1;
                continue;
            };
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => done.skipped += 1,
                Ok(_) => match std::fs::remove_file(&path) {
                    Ok(()) => done.removed += 1,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => done.failed += 1,
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => done.failed += 1,
            }
        }
        done
    }

    fn path(&self, thread_id: &str) -> Option<PathBuf> {
        valid_thread_id(thread_id).then(|| self.dir.join(format!("{thread_id}.json")))
    }

    /// Запись треда; нет, битая или чужое имя — `None`.
    pub fn read(&self, thread_id: &str) -> Option<Seen> {
        let path = self.path(thread_id)?;
        let text = std::fs::read(path).ok()?;
        serde_json::from_slice(&text).ok()
    }

    /// Атомарно: временный файл `0600`, fsync, rename, fsync каталога.
    pub fn write(&self, thread_id: &str, seen: &Seen) -> io::Result<()> {
        let Some(path) = self.path(thread_id) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "thread id is not a file name",
            ));
        };
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let body = serde_json::to_vec(seen).map_err(io::Error::other)?;
        let temporary = self
            .dir
            .join(format!(".{thread_id}.{}.tmp", Uuid::now_v7().simple()));
        let written = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&body)?;
            file.sync_all()?;
            std::fs::rename(&temporary, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written?;
        File::open(&self.dir)?.sync_all()
    }
}

/// Имя файла из id треда: Codex даёт UUID, всё остальное не пишется.
fn valid_thread_id(thread_id: &str) -> bool {
    !thread_id.is_empty()
        && thread_id.len() <= 128
        && thread_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn seen() -> Seen {
        Seen {
            mode: InstructionMode::Owner,
            preset_id: None,
            revision: 1,
            dil_seen: false,
            inline_revision: 0,
        }
    }

    fn store(root: &Path) -> SeenStore {
        SeenStore::beside_home(&root.join("codex-home")).expect("store beside home")
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn records_without_the_hint_field_count_as_not_seen() {
        let spec = InstructionSpec {
            mode: InstructionMode::Clean,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        };
        let old: Seen =
            serde_json::from_str(r#"{"mode":"clean","preset_id":null,"revision":0}"#).unwrap();
        assert!(!old.dil_seen);
        assert_eq!(old.inline_revision, 0, "an old record saw no inline hint");
        assert!(old.matches_dil(&spec, false));
        assert!(
            !old.matches_dil(&spec, true),
            "a thread recorded before the hint gets it once on resume"
        );
        assert!(Seen::of_dil(&spec, true).matches_dil(&spec, true));
        assert!(!Seen::of_dil(&spec, true).matches_dil(&spec, false));
    }

    #[test]
    fn preset_and_dil_match_ignores_the_inline_revision() {
        let spec = InstructionSpec {
            mode: InstructionMode::Preset,
            text: String::new(),
            preset_id: None,
            revision: 3,
            title: String::new(),
        };
        let mut record = Seen::of_guidance(&spec, true, 5);
        assert!(record.matches_preset_and_dil(&spec, true));
        assert!(!record.matches_preset_and_dil(&spec, false));
        record.inline_revision = 6;
        assert!(
            record.matches_preset_and_dil(&spec, true),
            "inline is not part of this check"
        );
        assert!(!record.matches_guidance(&spec, true, 5));
        assert!(record.matches_guidance(&spec, true, 6));
    }

    #[test]
    fn store_roundtrips_the_hint_flag() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        let record = Seen {
            mode: InstructionMode::Preset,
            preset_id: None,
            revision: 2,
            dil_seen: true,
            inline_revision: 3,
        };
        store.write("thread-hint", &record).unwrap();
        assert_eq!(store.read("thread-hint"), Some(record));
    }

    #[test]
    fn forget_removes_exactly_the_named_records() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        for id in ["thread-a", "thread-b", "thread-keep"] {
            store.write(id, &seen()).unwrap();
        }
        let done = store.forget(&ids(&["thread-a", "thread-b"]));
        assert_eq!((done.removed, done.skipped, done.failed), (2, 0, 0));
        assert!(store.read("thread-a").is_none());
        assert!(store.read("thread-b").is_none());
        assert!(store.read("thread-keep").is_some(), "other records stay");
    }

    #[test]
    fn forget_ignores_missing_records_and_a_missing_directory() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        let done = store.forget(&ids(&["never-written"]));
        assert_eq!((done.removed, done.skipped, done.failed), (0, 0, 0));
        store.write("thread-a", &seen()).unwrap();
        let done = store.forget(&ids(&["thread-a", "thread-a", "thread-b"]));
        // Повтор того же id и отсутствующий файл идемпотентны.
        assert_eq!((done.removed, done.failed), (1, 0));
    }

    #[test]
    fn forget_skips_ids_that_are_not_plain_file_names() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        store.write("thread-a", &seen()).unwrap();
        // Файл рядом с каталогом записей и в его родителе: до них добраться нельзя.
        let outside = root.path().join("codex-home-threads").join("..");
        let victim = root.path().join("victim.json");
        std::fs::write(&victim, b"{}").unwrap();
        let hostile = ids(&[
            "../victim",
            "a/b",
            "thread-a/../../victim",
            "..",
            ".",
            "",
            "a\\b",
            "thread a",
            "/etc/passwd",
        ]);
        let done = store.forget(&hostile);
        assert_eq!((done.removed, done.failed), (0, 0));
        assert_eq!(usize::try_from(done.skipped).unwrap(), hostile.len());
        assert!(victim.exists(), "{outside:?} is untouched");
        assert!(store.read("thread-a").is_some());
    }

    #[test]
    fn forget_never_follows_a_symlink_out_of_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        store.write("thread-a", &seen()).unwrap();
        let target = root.path().join("target.json");
        std::fs::write(&target, b"{}").unwrap();
        let dir = root.path().join("codex-home-threads");
        symlink(&target, dir.join("thread-link.json")).unwrap();
        let done = store.forget(&ids(&["thread-link"]));
        assert_eq!(done.failed, 0);
        assert!(target.exists(), "the link target outside is never touched");
        assert!(
            std::fs::symlink_metadata(dir.join("thread-link.json")).is_err(),
            "only the link itself is unlinked"
        );

        // Каталог записей, подменённый ссылкой, не обходится вовсе.
        let moved = root.path().join("elsewhere");
        std::fs::rename(&dir, &moved).unwrap();
        symlink(&moved, &dir).unwrap();
        let done = store.forget(&ids(&["thread-a"]));
        assert_eq!((done.removed, done.failed), (0, 1));
        assert!(moved.join("thread-a.json").exists());
    }

    #[test]
    fn forget_leaves_a_directory_with_a_record_name_alone() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        store.write("thread-a", &seen()).unwrap();
        let dir = root.path().join("codex-home-threads");
        std::fs::create_dir(dir.join("thread-dir.json")).unwrap();
        let done = store.forget(&ids(&["thread-dir"]));
        assert_eq!((done.removed, done.skipped, done.failed), (0, 1, 0));
        assert!(dir.join("thread-dir.json").is_dir());
    }
}
