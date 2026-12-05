//! Ресурсы контейнера из cgroup v2. Отсутствующий файл означает возврат к `/proc`,
//! а не нулевой предел: так же ведут себя частично смонтированные cgroup.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, thiserror::Error)]
pub enum CgroupError {
    #[error("cgroup I/O failed")]
    Io(#[from] io::Error),
    #[error("invalid cgroup metrics")]
    Invalid,
}

#[derive(Clone, Debug)]
pub struct Cgroup {
    root: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuQuota {
    pub quota_usec: u64,
    pub period_usec: u64,
}

impl CpuQuota {
    pub fn cpus(self) -> f64 {
        self.quota_usec as f64 / self.period_usec as f64
    }

    pub fn reported_cores(self) -> u32 {
        self.cpus().ceil().clamp(1.0, u32::MAX as f64) as u32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryUsage {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

fn read(path: PathBuf) -> Result<Option<String>, CgroupError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl Cgroup {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// `None` означает `max` или отсутствующий `cpu.max`: ограничение неизвестно.
    pub fn cpu_quota(&self) -> Result<Option<CpuQuota>, CgroupError> {
        let Some(text) = read(self.root.join("cpu.max"))? else {
            return Ok(None);
        };
        let mut parts = text.split_whitespace();
        let quota = parts.next().ok_or(CgroupError::Invalid)?;
        if quota == "max" {
            return Ok(None);
        }
        let quota_usec = quota.parse().map_err(|_| CgroupError::Invalid)?;
        let period_usec = parts
            .next()
            .ok_or(CgroupError::Invalid)?
            .parse()
            .map_err(|_| CgroupError::Invalid)?;
        if quota_usec == 0 || period_usec == 0 || parts.next().is_some() {
            return Err(CgroupError::Invalid);
        }
        Ok(Some(CpuQuota {
            quota_usec,
            period_usec,
        }))
    }

    pub fn cpu_usage_usec(&self) -> Result<Option<u64>, CgroupError> {
        let Some(text) = read(self.root.join("cpu.stat"))? else {
            return Ok(None);
        };
        text.lines()
            .find_map(|line| line.strip_prefix("usage_usec "))
            .map(|value| value.trim().parse().map_err(|_| CgroupError::Invalid))
            .transpose()
    }

    /// Оба файла нужны вместе. `memory.max=max` возвращает чтение `/proc`.
    pub fn memory(&self) -> Result<Option<MemoryUsage>, CgroupError> {
        let Some(max) = read(self.root.join("memory.max"))? else {
            return Ok(None);
        };
        let Some(current) = read(self.root.join("memory.current"))? else {
            return Ok(None);
        };
        if max.trim() == "max" {
            return Ok(None);
        }
        let total_bytes = max.trim().parse().map_err(|_| CgroupError::Invalid)?;
        let used: u64 = current.trim().parse().map_err(|_| CgroupError::Invalid)?;
        Ok(Some(MemoryUsage {
            total_bytes,
            available_bytes: total_bytes.saturating_sub(used),
        }))
    }
}

/// Число процессоров для умолчаний очереди: квота cgroup, а без неё CPU из `/proc`.
pub fn cpu_count(cgroup_root: &Path, proc_root: &Path) -> Option<f64> {
    if let Some(quota) = Cgroup::new(cgroup_root.to_owned())
        .cpu_quota()
        .ok()
        .flatten()
    {
        return Some(quota.cpus());
    }
    let stat = fs::read_to_string(proc_root.join("stat")).ok()?;
    let cores = stat
        .lines()
        .filter(|line| {
            line.strip_prefix("cpu")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        })
        .count()
        .max(1);
    Some(cores as f64)
}

/// Доля занятой квоты, а не доля всех процессоров хоста.
pub fn cpu_utilisation_per_mille(delta_usec: u64, elapsed: Duration, cpus: f64) -> u32 {
    let elapsed_usec = elapsed.as_secs_f64() * 1_000_000.0;
    if elapsed_usec == 0.0 || !cpus.is_finite() || cpus <= 0.0 {
        return 0;
    }
    (delta_usec as f64 / elapsed_usec / cpus * 1000.0)
        .round()
        .clamp(0.0, 1000.0) as u32
}
