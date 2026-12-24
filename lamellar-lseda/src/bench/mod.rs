//! Run records: stage timers, peak resident memory (VmHWM) and the [`RunRecord`] JSON written by every run.
//!
//! A record states what a timing depends on: the Lamellar commit (`LSEDA_LAMELLAR_COMMIT` at run time, else at
//! build time), the backend (`LAMELLAR_BACKEND`), the PE layout and threads, the dataset and its SHA-256, the
//! parameters, the initialization and its determinism tier, per-stage seconds (maximum over the PEs), the peak RSS
//! of every PE, communication counters and metrics.

use crate::collective::{gather_f64, gather_u64};
use crate::error::{LsedaError, io_err};
use lamellar_solvers::comm::Comm;
use serde::Serialize;
use std::path::Path;
use std::time::Instant;

/// This process's peak resident set (VmHWM) in bytes; 0 if unavailable.
pub fn peak_rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find(|l| l.starts_with("VmHWM:")).and_then(|l| {
                l.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
            })
        })
        .map_or(0, |kb| kb * 1024)
}

/// This process's current resident set (VmRSS) in bytes; 0 if unavailable.
pub fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find(|l| l.starts_with("VmRSS:")).and_then(|l| {
                l.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
            })
        })
        .map_or(0, |kb| kb * 1024)
}

/// The Lamellar commit of the build: `LSEDA_LAMELLAR_COMMIT` at run time, else at build time, else `unknown`.
pub fn lamellar_commit() -> String {
    std::env::var("LSEDA_LAMELLAR_COMMIT")
        .ok()
        .or_else(|| option_env!("LSEDA_LAMELLAR_COMMIT").map(String::from))
        .unwrap_or_else(|| "unknown".into())
}

/// One stage: seconds on this PE and over the PEs.
#[derive(Clone, Debug, Serialize)]
pub struct Stage {
    /// name
    pub name: String,
    /// seconds, maximum over the PEs
    pub seconds_max: f64,
    /// seconds, minimum over the PEs
    pub seconds_min: f64,
    /// peak RSS after the stage, maximum over the PEs (bytes)
    pub rss_peak_max: u64,
}

/// Named stage timer (local; [`StageTimer::finish`] is collective).
#[derive(Debug)]
pub struct StageTimer {
    t: Instant,
    local: Vec<(String, f64, u64)>,
}

impl Default for StageTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl StageTimer {
    /// Start.
    pub fn new() -> Self {
        Self {
            t: Instant::now(),
            local: Vec::new(),
        }
    }

    /// Close the current stage under `name` and start the next.
    pub fn stage(&mut self, name: &str) -> f64 {
        let s = self.t.elapsed().as_secs_f64();
        self.local.push((name.to_string(), s, peak_rss_bytes()));
        self.t = Instant::now();
        s
    }

    /// Record a stage measured elsewhere (seconds on this PE).
    pub fn add(&mut self, name: &str, seconds: f64) {
        self.local
            .push((name.to_string(), seconds, peak_rss_bytes()));
    }

    /// **Collective** (every PE has the same stage names in the same order). Stages with their max / min seconds.
    pub fn finish<C: Comm + ?Sized>(&self, comm: &mut C) -> Result<Vec<Stage>, LsedaError> {
        let mut out = Vec::with_capacity(self.local.len());
        for (name, s, rss) in &self.local {
            let all = gather_f64(comm, *s)?;
            let rs = gather_u64(comm, *rss)?;
            out.push(Stage {
                name: name.clone(),
                seconds_max: all.iter().copied().fold(f64::MIN, f64::max),
                seconds_min: all.iter().copied().fold(f64::MAX, f64::min),
                rss_peak_max: rs.iter().copied().max().unwrap_or(0),
            });
        }
        Ok(out)
    }
}

/// A dataset as recorded.
#[derive(Clone, Debug, Default, Serialize)]
pub struct DatasetInfo {
    /// name
    pub name: String,
    /// path as given (data are never stored in a repository)
    pub path: String,
    /// SHA-256 of the file (or of the generator description for synthetic data)
    pub sha256: String,
    /// rows
    pub n: u64,
    /// features (0 when only a kNN graph is read)
    pub d: u64,
}

/// The record of one run (written by PE 0).
#[derive(Clone, Debug, Default, Serialize)]
pub struct RunRecord {
    /// record format
    pub format: u32,
    /// lamellar-lseda version
    pub lseda_version: String,
    /// Lamellar commit of the build
    pub lamellar_commit: String,
    /// backend (`LAMELLAR_BACKEND`, `shmem` / `local` when unset)
    pub backend: String,
    /// PEs
    pub pes: usize,
    /// rayon threads per PE (the kernels' threads)
    pub threads_per_pe: usize,
    /// Lamellar worker threads per PE
    pub lamellar_threads: usize,
    /// cores per PE of the allocation (`SLURM_CPUS_PER_TASK`; 0 when unknown); the shape is
    /// `pes x cpus_per_pe` with `lamellar_threads` Lamellar and `threads_per_pe` rayon threads, and
    /// `oversubscribed` says whether the two together exceed the cores (`LAMELLAR_THREADS` counts the main
    /// thread, which waits while the rayon pool runs, so the check is `max(lamellar_threads, 1) - 1 +
    /// threads_per_pe > cpus_per_pe`)
    pub cpus_per_pe: usize,
    /// see `cpus_per_pe`
    pub oversubscribed: bool,
    /// host of PE 0 and the Slurm job, when known
    pub host: String,
    /// Slurm job id, when known
    pub job: String,
    /// dataset
    pub dataset: DatasetInfo,
    /// what ran (`umap-from-knn`, ...)
    pub task: String,
    /// parameters
    pub params: serde_json::Value,
    /// initialization (`random(seed)`, `given(path)`)
    pub init: String,
    /// determinism tier of the result (T1 = bitwise across thread counts at fixed P; nondeterministic modes say so)
    pub determinism: String,
    /// stages
    pub stages: Vec<Stage>,
    /// peak RSS of every PE at the end (bytes, VmHWM)
    pub peak_rss_per_pe: Vec<u64>,
    /// stage-specific numbers (layout statistics, communication counters, agreement checks)
    pub extra: serde_json::Value,
    /// quality metrics
    pub metrics: serde_json::Value,
    /// digests of outputs (hex), for determinism checks
    pub digests: serde_json::Value,
}

impl RunRecord {
    /// A record with the environment filled in (`pes`, `threads`, commit, backend, host, job).
    pub fn new(task: &str, pes: usize, threads_per_pe: usize) -> Self {
        Self {
            format: 1,
            lseda_version: env!("CARGO_PKG_VERSION").into(),
            lamellar_commit: lamellar_commit(),
            backend: std::env::var("LAMELLAR_BACKEND").unwrap_or_else(|_| "default".into()),
            pes,
            threads_per_pe,
            lamellar_threads: std::env::var("LAMELLAR_THREADS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            cpus_per_pe: std::env::var("SLURM_CPUS_PER_TASK")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            host: std::env::var("SLURMD_NODENAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_default(),
            job: std::env::var("SLURM_JOB_ID").unwrap_or_default(),
            task: task.into(),
            ..Default::default()
        }
        .with_shape_check()
    }

    fn with_shape_check(mut self) -> Self {
        let workers = self.lamellar_threads.max(1) - 1;
        self.oversubscribed =
            self.cpus_per_pe > 0 && workers + self.threads_per_pe > self.cpus_per_pe;
        self
    }

    /// Write as pretty JSON.
    pub fn write(&self, path: &Path) -> Result<(), LsedaError> {
        let s =
            serde_json::to_string_pretty(self).map_err(|e| LsedaError::Format(e.to_string()))?;
        std::fs::write(path, s).map_err(|e| io_err(path, e))
    }
}

/// FNV-1a over the bit patterns of f32 values (an output digest for determinism checks).
pub fn digest_f32(v: &[f32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for x in v {
        for b in x.to_bits().to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// FNV-1a over u32 values.
pub fn digest_u32(v: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for x in v {
        for b in x.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}
