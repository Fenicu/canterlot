//! Из какой задачи на месте идёт процесс: этим пользуется `jobs.sock`, чтобы `job_run` сессии
//! не подавал задачи владельца в обход проверки исполнений. Оболочку попытки запускает сам
//! воркер, поэтому её потомки не происходят ни от одного сопровождения.
//!
//! Признак один: предок в дереве процессов — `job-shim` с каталогом попытки этого воркера.
//! Хранитель дерева ([`super::shim::keep`]) держит `PR_SET_CHILD_SUBREAPER` и живёт, пока живы
//! потомки, поэтому уход в свою сессию, двойной запуск, снятое окружение, отмена задачи и
//! убитая оболочка родства не рвут, а чужие аргументы потомок не меняет.
//!
//! Это не граница прав: процесс под тем же uid, убивший хранителя или запущенный через
//! `systemd-run --user`, отсюда уже не виден.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    path::{Component, Path},
};

use super::state::{SHIM_ARG, canonical_job_id, jobs_root};
use crate::containment::stat;

#[derive(Debug, PartialEq, Eq)]
pub enum Origin {
    /// Среди предков нет задач на месте (или это задачи, которые разрешены).
    Clear,
    /// Процесс идёт из задачи на месте с этим идентификатором.
    Job(String),
    /// Родство прочесть нельзя: отказ безопаснее.
    Unknown,
}

/// Происхождение процесса `pid` относительно задач на месте из `data_dir`. Задачи, для которых
/// `allowed` отвечает «да», не считаются; чужая задача где угодно в цепочке решает отказ.
pub fn job_origin(data_dir: &Path, pid: u32, allowed: impl Fn(&str) -> bool) -> Origin {
    let root = jobs_root(data_dir);
    let mut current = pid;
    let mut seen = HashSet::new();
    while current > 1 && seen.insert(current) {
        let Ok(info) = stat(current) else {
            return Origin::Unknown;
        };
        if let Some(job_id) = shim_job(current, &root)
            && !allowed(&job_id)
        {
            return Origin::Job(job_id);
        }
        current = info.parent;
    }
    Origin::Clear
}

/// Идентификатор задачи, если `pid` — хранитель или оболочка (`job-shim <каталог>`) из `root`.
fn shim_job(pid: u32, root: &Path) -> Option<String> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut args = cmdline.split(|byte| *byte == 0).skip(1);
    if args.next()? != SHIM_ARG.as_bytes() {
        return None;
    }
    let dir = Path::new(OsStr::from_bytes(args.next()?));
    match dir.strip_prefix(root).ok()?.components().next()? {
        Component::Normal(name) => canonical_job_id(name.to_str()?),
        _ => None,
    }
}
