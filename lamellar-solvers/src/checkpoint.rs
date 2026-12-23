//! Checkpoint/restart of a block-distributed vector, a [`Cursor`] and [`KrylovCounts`], plus an opaque application
//! blob.
//!
//! # Contract
//!
//! - **Collective.** [`Checkpointer::new`] / [`Checkpointer::with_identity`], [`Checkpointer::due`],
//!   [`Checkpointer::write`] / [`Checkpointer::write_blocks`] and [`Checkpointer::load`] / [`Checkpointer::load_blocks`]
//!   are called by every PE or by none, in the same order. Every error is agreed collectively: either
//!   every PE succeeds, or every PE returns an error (the PE where it happened returns the specific error; the others
//!   return the same kind where it carries no data, else [`CkptError::Remote`]).
//! - **Shared directory.** `dir` must be the same path on every PE and on a file system shared by all of them;
//!   [`Checkpointer::new`] checks that every PE sees a file the root wrote. `ident` must be the same on every PE
//!   (checked too). The library creates `dir` (root only) and touches only the names it owns: `LATEST`,
//!   `LATEST.tmp`, `step-NNNNNN/`, `.step-NNNNNN.tmp/` and `.probe-*`. The other PEs open `dir` before they use a
//!   name the root has just created (close-to-open revalidation on NFS: a client must not resolve the name from a
//!   lookup it cached before the root removed or renamed it).
//! - **Numbering.** A checkpoint number is not reused: the next write gets a number after every `step-*` and
//!   `.step-*.tmp` name present when the checkpointer was created, also after a resume (an interrupted write leaves
//!   `.step-N.tmp`, or `step-N` without `LATEST`, beyond the checkpoint that `LATEST` names).
//! - **Atomicity.** The protocol relies on `rename` being atomic within one directory (POSIX) and on the ordering the
//!   collective agreements give; readers read only at resume time. Directories are fsynced after every rename (unless
//!   [`CheckpointConfig::sync`] is off, for tests on tmpfs).
//! - **Refusal.** A checkpoint is resumed only if it has the same `ident`, PE count, global length and this PE's block
//!   (`lo`, `len`), the same options that determine the step sequence (`m`, `tol`, evolution, reorthogonalization,
//!   estimate, `breakdown_rtol`, `out_rtol`, `bisect_iters`), the same `VCHUNK`, the same output times (length and a
//!   64-bit hash of their bit patterns), a known format and correct CRC-32C checksums and lengths of every file.
//! - **Redistribution.** [`Checkpointer::load_blocks_remap`] / [`Checkpointer::load_remap`] resume a checkpoint
//!   written by another PE count or decomposition: every manifest records each PE's region (by default its
//!   [`Contiguous`] block; a grid layout records boxes through [`Checkpointer::with_regions`]), and each new PE
//!   copies the runs of the old blocks that its region needs ([`RegionMap::plan`]). The values are copied exactly;
//!   the continued run then differs from an uninterrupted one only through the PE-count-dependent reductions (tier 2).
//! - **Time runs.** [`Checkpointer::for_time`], [`Checkpointer::write_time`], [`Checkpointer::load_time`] and
//!   [`Checkpointer::load_time_remap`] are the same protocol for [`Integrator::run_resumable`](crate::time::Integrator::run_resumable)
//!   (state: [`TimeCounts::to_state`](crate::time::TimeCounts::to_state); result: [`TimeResume`]).
//!
//! # Slots
//!
//! - [`Slots::Two`] (default): the new checkpoint is complete and published before the old one is removed; a crash at
//!   any point leaves a valid checkpoint (the old or the new one). Needs space for two.
//! - [`Slots::One`]: `LATEST` and the old checkpoint are removed first, then the new one is written. A crash during
//!   the write leaves no valid checkpoint; [`Checkpointer::load`] then returns [`Resume::NoValid`] and the run starts
//!   again from `t = 0`.
//!
//! # On-disk layout of checkpoint `N`
//!
//! ```text
//! LATEST              one line "step-NNNNNN": the pointer, always written last (LATEST.tmp, fsync, rename, fsync dir)
//! step-NNNNNN/
//!   manifest          text, "key = value" lines: format, ident, np, n_global, vchunk, the options, times_len and
//!                     times_hash, region_kind, region_words and regions (every PE's region words, hex, in rank
//!                     order), the cursor and the deterministic statistics (floats as hex bit patterns), the
//!                     timings (decimal), app_len and app_crc32c; the last line is the CRC-32C of the lines before it
//!   app.bin           the application blob (root), opaque to the library
//!   pe00000.bin ...   one per PE: magic "LSCKPE01", then u64 LE: np, me, lo, len, n_global, element tag (1 = c64,
//!                     re and im as f64 LE; for write_blocks also 2 = f64, 3 = u64, 4 = i64, 5 = u32, 6 = i32, LE);
//!                     the data; the CRC-32C (u32 LE) of everything before it
//! ```
//!
//! # Write protocol
//!
//! 1. Root: remove stale `.step-*.tmp` and `LATEST.tmp`. [`Slots::One`] only: remove `LATEST`, fsync `dir`, remove the
//!    old `step-*`. Agreement.
//! 2. Root creates `.step-N.tmp/`. Agreement.
//! 3. Every PE writes its block (through an 8 MiB buffer; no second copy of `psi`) and fsyncs it; root writes
//!    `manifest` and `app.bin`. Agreement: every block is on disk.
//! 4. Root renames `.step-N.tmp` to `step-N`, fsyncs `dir`, writes and fsyncs `LATEST.tmp`, renames it to `LATEST`,
//!    fsyncs `dir`, and ([`Slots::Two`]) removes older `step-*`. Agreement: `LATEST` is published before any PE goes
//!    on.

#![forbid(unsafe_code)]

use crate::comm::{
    Comm, CommError, allgather_u64, any_failed, any_of, broadcast_u64, check_agreement,
};
use crate::krylov::{
    Cursor, ErrorEstimate, Evolution, KrylovCounts, KrylovOpts, KrylovStats, Reorth, StepEnd,
};
use crate::outcome::Start;
use crate::{VCHUNK, c64};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

mod time;
pub use time::TimeResume;

/// Checkpoint slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Slots {
    /// The new checkpoint is complete before the old one is removed (needs space for two). The default.
    #[default]
    Two,
    /// `LATEST` and the old checkpoint are removed first; a crash during the write leaves no valid checkpoint.
    One,
}

/// Where the root stops in [`Checkpointer::write`], to test the protocol: the files are left as a crash at that
/// point would leave them, and every PE returns [`CkptError::InjectedCrash`]. Not for production use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CrashPoint {
    /// [`Slots::One`]: after `LATEST` was removed, before the old step is removed
    OneAfterLatestRemoved,
    /// [`Slots::One`]: after the old step was removed, before the new one is written
    OneAfterOldRemoved,
    /// after every block was written, before `.step-N.tmp` is renamed
    AfterBlocks,
    /// after the rename to `step-N`, before `LATEST.tmp` is written
    AfterDirRename,
    /// after `LATEST.tmp` was written, before it is renamed to `LATEST`
    AfterLatestTmp,
    /// after `LATEST` was renamed, before the older steps are removed
    AfterLatestRename,
}

/// Where and how to checkpoint. Build with [`CheckpointConfig::new`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
#[must_use]
pub struct CheckpointConfig {
    /// The directory (the same path on every PE, on a shared file system). Owned by the application; the library
    /// creates it and touches only the names listed in the [module documentation](self).
    pub dir: PathBuf,
    /// Slot mode (default [`Slots::Two`]).
    pub slots: Slots,
    /// Problem identity chosen by the application (for example a hash of its parameters); the same on every PE. A
    /// checkpoint with another `ident` is refused.
    pub ident: u64,
    /// fsync files and directories (default true; false only for tests on tmpfs).
    pub sync: bool,
    /// Testing hook, see [`CrashPoint`] (default none).
    pub crash_at: Option<CrashPoint>,
    /// Read every block file back (length, header and CRC-32C) and re-parse the manifest before the new checkpoint is
    /// published, so that with [`Slots::Two`] the previous checkpoint is removed only after the new one is verified
    /// complete (default false).
    pub verify: bool,
}

impl CheckpointConfig {
    /// `Slots::Two`, `sync = true`, no crash point.
    pub fn new(dir: impl Into<PathBuf>, ident: u64) -> Self {
        Self {
            dir: dir.into(),
            slots: Slots::Two,
            ident,
            sync: true,
            crash_at: None,
            verify: false,
        }
    }
    /// Set [`Self::slots`].
    pub fn with_slots(mut self, s: Slots) -> Self {
        self.slots = s;
        self
    }
    /// Set [`Self::sync`].
    pub fn with_sync(mut self, s: bool) -> Self {
        self.sync = s;
        self
    }
    /// Set [`Self::verify`].
    pub fn with_verify(mut self, v: bool) -> Self {
        self.verify = v;
        self
    }
    /// Set [`Self::crash_at`] (testing only).
    pub fn with_crash_point(mut self, c: CrashPoint) -> Self {
        self.crash_at = Some(c);
        self
    }
}

/// When to write. A checkpoint is due after a step if either condition holds.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
#[non_exhaustive]
#[must_use]
pub struct CheckpointPolicy {
    /// at least this many seconds since the last write (or since [`Checkpointer::new`]), by the root's clock
    pub every_s: Option<f64>,
    /// every this many calls of [`Checkpointer::due`]
    pub every_steps: Option<usize>,
}

impl CheckpointPolicy {
    /// Every `s` seconds (root's clock).
    pub fn every_seconds(s: f64) -> Self {
        Self {
            every_s: Some(s),
            every_steps: None,
        }
    }
    /// Every `k` steps.
    pub fn every_steps(k: usize) -> Self {
        Self {
            every_s: None,
            every_steps: Some(k),
        }
    }
}

/// The result of [`Checkpointer::load`].
#[derive(Debug)]
#[non_exhaustive]
pub enum Resume {
    /// No checkpoint: start at `t = 0`.
    Fresh,
    /// No `LATEST` but leftover step directories: an interrupted [`Slots::One`] write. Start at `t = 0`.
    NoValid {
        /// the leftover names (listed on the root; empty on the other PEs)
        leftovers: Vec<String>,
    },
    /// Resumed: `psi` holds this PE's block at `start.cursor.t`.
    Resumed {
        /// where the run stands and the deterministic counters at that point (exact): pass it as the `start` of
        /// [`Evolver::evolve_resumable`](crate::krylov::Evolver::evolve_resumable)
        start: Start<Cursor, KrylovCounts>,
        /// the application blob (on the root; empty on the other PEs)
        app_state: Vec<u8>,
        /// the checkpoint number
        step: u64,
    },
    /// Resumed from a checkpoint of another PE count or decomposition ([`Checkpointer::load_remap`]): `psi` holds
    /// this PE's block, copied exactly; the continued run agrees with an uninterrupted one to tier 2 (the
    /// reductions depend on the PE count).
    Remapped {
        /// as for [`Resume::Resumed`]
        start: Start<Cursor, KrylovCounts>,
        /// the application blob (on the root; empty on the other PEs)
        app_state: Vec<u8>,
        /// the checkpoint number
        step: u64,
        /// the PE count of the writing run
        from_np: usize,
    },
}

/// Errors of the checkpoint module.
#[derive(Debug)]
#[non_exhaustive]
pub enum CkptError {
    /// An I/O error on this PE.
    Io(std::io::Error),
    /// The checkpoint is of another problem (`ident`), or PEs passed different `ident`s.
    OtherProblem,
    /// Another PE count, global length or block layout.
    LayoutMismatch,
    /// Options that determine the step sequence differ (or `VCHUNK`).
    OptsMismatch,
    /// The output times differ.
    TimesMismatch,
    /// An unknown or malformed file.
    Format(&'static str),
    /// A CRC or length check failed.
    Checksum,
    /// The directory is not shared by every PE (the visibility check of [`Checkpointer::new`] failed).
    NotShared,
    /// `psi` or `app_state` does not fit the checkpointer (programmer error).
    InvalidArgument(&'static str),
    /// The communicator failed.
    Comm(CommError),
    /// An error on another PE.
    Remote,
    /// The [`CrashPoint`] testing hook stopped the write.
    InjectedCrash,
}

impl std::fmt::Display for CkptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CkptError::Io(e) => write!(f, "checkpoint I/O: {e}"),
            CkptError::OtherProblem => write!(f, "the checkpoint is of another problem (ident)"),
            CkptError::LayoutMismatch => {
                write!(
                    f,
                    "the checkpoint was written with another PE count or block layout"
                )
            }
            CkptError::OptsMismatch => {
                write!(f, "the checkpoint was written with other Krylov options")
            }
            CkptError::TimesMismatch => {
                write!(f, "the checkpoint was written with other output times")
            }
            CkptError::Format(s) => write!(f, "checkpoint format: {s}"),
            CkptError::Checksum => write!(f, "checkpoint checksum or length mismatch"),
            CkptError::NotShared => write!(f, "the checkpoint directory is not shared by every PE"),
            CkptError::InvalidArgument(s) => write!(f, "invalid argument: {s}"),
            CkptError::Comm(e) => write!(f, "communicator: {e}"),
            CkptError::Remote => write!(f, "checkpoint error on another PE"),
            CkptError::InjectedCrash => write!(f, "injected crash (testing hook)"),
        }
    }
}

impl std::error::Error for CkptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CkptError::Io(e) => Some(e),
            CkptError::Comm(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for CkptError {
    fn from(e: std::io::Error) -> Self {
        CkptError::Io(e)
    }
}

impl From<CommError> for CkptError {
    fn from(e: CommError) -> Self {
        CkptError::Comm(e)
    }
}

/// The error kinds agreed between PEs, in priority order.
const KINDS: usize = 11;

fn kind(e: &CkptError) -> usize {
    match e {
        CkptError::Io(_) => 0,
        CkptError::OtherProblem => 1,
        CkptError::LayoutMismatch => 2,
        CkptError::OptsMismatch => 3,
        CkptError::TimesMismatch => 4,
        CkptError::Format(_) => 5,
        CkptError::Checksum => 6,
        CkptError::NotShared => 7,
        CkptError::InvalidArgument(_) => 8,
        CkptError::InjectedCrash => 9,
        _ => 10,
    }
}

fn of_kind(k: usize) -> CkptError {
    match k {
        1 => CkptError::OtherProblem,
        2 => CkptError::LayoutMismatch,
        3 => CkptError::OptsMismatch,
        4 => CkptError::TimesMismatch,
        5 => CkptError::Format("on another PE"),
        6 => CkptError::Checksum,
        7 => CkptError::NotShared,
        9 => CkptError::InjectedCrash,
        _ => CkptError::Remote,
    }
}

/// **Collective:** agree on a phase's result. One all-reduce, which also orders the phases between PEs.
fn agree<T, C: Comm + ?Sized>(comm: &mut C, r: Result<T, CkptError>) -> Result<T, CkptError> {
    let mut flags = [false; KINDS];
    if let Err(e) = &r {
        flags[kind(e)] = true;
    }
    let any = any_of(comm, &flags)?;
    match r {
        Err(e) => Err(e),
        Ok(v) => match any.iter().position(|&x| x) {
            Some(k) => Err(of_kind(k)),
            None => Ok(v),
        },
    }
}

// ---------------------------------------------------------------- checksums and hashes

const fn crc32c_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0x82F6_3B78 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC32C: [u32; 256] = crc32c_table();

/// Running CRC-32C (Castagnoli, reflected, as in iSCSI and ext4).
#[derive(Clone, Copy, Debug)]
pub struct Crc32c(u32);

impl Default for Crc32c {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32c {
    /// A fresh checksum.
    pub fn new() -> Self {
        Self(!0)
    }
    /// Add bytes.
    pub fn update(&mut self, data: &[u8]) {
        let mut c = self.0;
        for &b in data {
            c = CRC32C[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
        }
        self.0 = c;
    }
    /// The checksum of the bytes so far.
    pub fn value(&self) -> u32 {
        !self.0
    }
    /// The checksum of `data`.
    pub fn of(data: &[u8]) -> u32 {
        let mut c = Self::new();
        c.update(data);
        c.value()
    }
}

/// FNV-1a, 64 bits.
fn fnv1a(h: u64, bytes: &[u8]) -> u64 {
    let mut h = h;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

const FNV0: u64 = 0xcbf2_9ce4_8422_2325;

/// The 64-bit hash of the output times recorded in a checkpoint: FNV-1a over the length and the bit patterns (LE).
pub fn times_hash(times: &[f64]) -> u64 {
    let mut h = fnv1a(FNV0, &(times.len() as u64).to_le_bytes());
    for t in times {
        h = fnv1a(h, &t.to_bits().to_le_bytes());
    }
    h
}

// ---------------------------------------------------------------- block elements

mod sealed {
    pub trait Sealed {}
    /// The scalar element types (the components of an array element).
    pub trait Base {}
}

/// An element type of a checkpointed block ([`Checkpointer::write_blocks`]): stored little-endian, with a tag in
/// the manifest (`block_tag`) and the per-PE header so that a block of another type is refused. Sealed: implemented
/// for the scalars `c64`, `f64`, `u32`, `u64`, `i32` and `i64`, and for arrays `[T; K]` of them (`1 <= K < 2^16`,
/// one grid point carrying `K` fields, e.g. `(u, v)` of a second-order run).
///
/// **Tag encoding** (a format constant): the low 32 bits are the scalar's tag (`c64` 1, `f64` 2, `u64` 3, `i64` 4,
/// `u32` 5, `i32` 6); the high 32 bits are `K - 1`. A scalar is `K = 1`, so a manifest written before arrays existed
/// reads as `K = 1`, and `[T; 1]` is the same format as `T`. An array element is its `K` components in order, each
/// little-endian; the regions count points (elements), so an array block redistributes like a scalar one.
pub trait BlockElem: Copy + sealed::Sealed {
    /// the scalar tag of the per-PE header
    const TAG: u64;
    /// bytes per element
    const SIZE: usize;
    /// append the little-endian bytes
    fn put(&self, out: &mut Vec<u8>);
    /// read from exactly `SIZE` little-endian bytes
    fn get(b: &[u8]) -> Self;
}

fn le8(b: &[u8]) -> [u8; 8] {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    a
}

fn le4(b: &[u8]) -> [u8; 4] {
    let mut a = [0u8; 4];
    a.copy_from_slice(&b[..4]);
    a
}

macro_rules! block_elem {
    ($t:ty, $tag:expr, $size:expr, $arr:ident) => {
        impl sealed::Sealed for $t {}
        impl BlockElem for $t {
            const TAG: u64 = $tag;
            const SIZE: usize = $size;
            fn put(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
            fn get(b: &[u8]) -> Self {
                <$t>::from_le_bytes($arr(b))
            }
        }
    };
}

block_elem!(f64, 2, 8, le8);
impl sealed::Base for f64 {}
impl sealed::Base for u64 {}
impl sealed::Base for i64 {}
impl sealed::Base for u32 {}
impl sealed::Base for i32 {}
impl sealed::Base for c64 {}

impl<T: BlockElem + sealed::Base, const K: usize> sealed::Sealed for [T; K] {}
impl<T: BlockElem + sealed::Base, const K: usize> BlockElem for [T; K] {
    const TAG: u64 = {
        assert!(
            K >= 1 && K < (1 << 16),
            "an array element has 1 to 65535 components"
        );
        T::TAG | (((K - 1) as u64) << 32)
    };
    const SIZE: usize = K * T::SIZE;
    fn put(&self, out: &mut Vec<u8>) {
        for x in self {
            x.put(out);
        }
    }
    fn get(b: &[u8]) -> Self {
        std::array::from_fn(|k| T::get(&b[k * T::SIZE..(k + 1) * T::SIZE]))
    }
}
block_elem!(u64, 3, 8, le8);
block_elem!(i64, 4, 8, le8);
block_elem!(u32, 5, 4, le4);
block_elem!(i32, 6, 4, le4);

impl sealed::Sealed for c64 {}
impl BlockElem for c64 {
    const TAG: u64 = SCALAR_C64;
    const SIZE: usize = 16;
    fn put(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.re.to_le_bytes());
        out.extend_from_slice(&self.im.to_le_bytes());
    }
    fn get(b: &[u8]) -> Self {
        c64::new(f64::from_le_bytes(le8(b)), f64::from_le_bytes(le8(&b[8..])))
    }
}

// ---------------------------------------------------------------- the manifest

const FORMAT: &str = "lamellar-solvers-ckpt-1";
const PE_MAGIC: &[u8; 8] = b"LSCKPE01";
const PE_HEADER: u64 = 8 + 6 * 8;
const SCALAR_C64: u64 = 1;
const IO_BUF: usize = 1 << 23;

/// Keys the library writes itself; caller entries must not use them.
const RESERVED: &[&str] = &[
    "format",
    "ident",
    "np",
    "n_global",
    "vchunk",
    "block_tag",
    "step",
    "app_len",
    "app_crc32c",
    "crc32c",
    "region_kind",
    "region_words",
    "regions",
];

fn hex(x: f64) -> String {
    format!("{:016x}", x.to_bits())
}

fn opts_lines(o: &KrylovOpts, times: &[f64]) -> Vec<(String, String)> {
    let ev = match o.evolution {
        Evolution::Unitary => "unitary".to_string(),
        Evolution::Diffusive => "diffusive".to_string(),
    };
    let re = match o.reorth {
        Reorth::Full2 => "full2".to_string(),
        Reorth::Adaptive { eta } => format!("adaptive:{}", hex(eta)),
    };
    let es = match o.estimate {
        ErrorEstimate::Leading => "leading".to_string(),
        ErrorEstimate::Guarded => "guarded".to_string(),
    };
    vec![
        ("m".into(), o.m.to_string()),
        ("tol".into(), hex(o.tol)),
        ("evolution".into(), ev),
        ("reorth".into(), re),
        ("estimate".into(), es),
        ("breakdown_rtol".into(), hex(o.breakdown_rtol)),
        ("out_rtol".into(), hex(o.out_rtol)),
        ("bisect_iters".into(), o.bisect_iters.to_string()),
        ("times_len".into(), times.len().to_string()),
        ("times_hash".into(), format!("{:016x}", times_hash(times))),
    ]
}

/// What a checkpoint must match: the library's fields plus the caller's identity entries. An identity entry whose
/// key starts with `times_` reports [`CkptError::TimesMismatch`], any other [`CkptError::OptsMismatch`].
#[derive(Clone, Debug)]
struct Identity {
    ident: u64,
    np: usize,
    n_global: u64,
    entries: Vec<(String, String)>,
}

impl Identity {
    fn hash(&self) -> u64 {
        let mut h = fnv1a(FNV0, &self.ident.to_le_bytes());
        h = fnv1a(h, &(self.np as u64).to_le_bytes());
        h = fnv1a(h, &self.n_global.to_le_bytes());
        for (k, v) in &self.entries {
            h = fnv1a(h, k.as_bytes());
            h = fnv1a(h, b"\0");
            h = fnv1a(h, v.as_bytes());
            h = fnv1a(h, b"\0");
        }
        h
    }
}

/// Entries must be single-line `key = value` pairs with keys not owned by the library.
fn check_entries<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), CkptError> {
    for (k, v) in entries {
        let bad = |s: &str| s.contains('\n') || s.contains('\r');
        if k.is_empty()
            || k.contains(" = ")
            || k.contains(' ')
            || bad(k)
            || bad(v)
            || RESERVED.contains(&k)
        {
            return Err(CkptError::InvalidArgument(
                "manifest entries need single-line values and non-reserved keys without spaces",
            ));
        }
    }
    Ok(())
}

fn manifest_text(
    id: &Identity,
    regions: &Regions,
    step: u64,
    tag: u64,
    state: &[(String, String)],
    app: &[u8],
) -> String {
    let mut s = String::new();
    let mut kv = |k: &str, v: &str| {
        s.push_str(k);
        s.push_str(" = ");
        s.push_str(v);
        s.push('\n');
    };
    kv("format", FORMAT);
    kv("ident", &format!("{:016x}", id.ident));
    kv("np", &id.np.to_string());
    kv("n_global", &id.n_global.to_string());
    kv("vchunk", &VCHUNK.to_string());
    kv("block_tag", &tag.to_string());
    for (k, v) in &id.entries {
        kv(k, v);
    }
    kv("region_kind", &regions.kind);
    kv("region_words", &regions.k.to_string());
    kv(
        "regions",
        &regions
            .words
            .iter()
            .map(|w| format!("{w:x}"))
            .collect::<Vec<_>>()
            .join(","),
    );
    kv("step", &step.to_string());
    for (k, v) in state {
        kv(k, v);
    }
    kv("app_len", &app.len().to_string());
    kv("app_crc32c", &format!("{:08x}", Crc32c::of(app)));
    let crc = Crc32c::of(s.as_bytes());
    s.push_str(&format!("crc32c = {crc:08x}\n"));
    s
}

/// The state entries of the Krylov wrappers: the cursor and the statistics.
fn krylov_state(cur: &Cursor, stats: &KrylovStats) -> Vec<(String, String)> {
    let (st, tm) = (&stats.counts, &stats.timings);
    vec![
        ("cursor_t".into(), hex(cur.t)),
        ("cursor_ti".into(), cur.ti.to_string()),
        ("builds".into(), st.builds.to_string()),
        ("matvecs".into(), st.matvecs.to_string()),
        ("breakdowns".into(), st.breakdowns.to_string()),
        ("second_passes".into(), st.second_passes.to_string()),
        ("max_err".into(), hex(st.max_err)),
        (
            "norm0".into(),
            st.norm0.map_or_else(|| "none".to_string(), hex),
        ),
        ("max_norm_drift".into(), hex(st.max_norm_drift)),
        (
            "steps".into(),
            st.steps
                .iter()
                .map(|x| hex(*x))
                .collect::<Vec<_>>()
                .join(","),
        ),
        // this PE's timings, informational (written by the root, never read back)
        ("t_matvec".into(), format!("{:e}", tm.matvec)),
        ("t_orth".into(), format!("{:e}", tm.orth)),
        ("t_allreduce".into(), format!("{:e}", tm.allreduce)),
        ("t_eigen".into(), format!("{:e}", tm.eigen)),
        ("t_combine".into(), format!("{:e}", tm.combine)),
    ]
}

/// Key = value entries (a parsed manifest's, or the state entries returned by a load).
struct Entries {
    kv: Vec<(String, String)>,
}

impl Entries {
    fn parse_manifest(text: &str) -> Result<Self, CkptError> {
        // the checksum line is the last line
        let body_end = text
            .trim_end_matches('\n')
            .rfind('\n')
            .map(|i| i + 1)
            .filter(|&i| text[i..].starts_with("crc32c = "))
            .ok_or(CkptError::Format("manifest without checksum"))?;
        let (body, tail) = text.split_at(body_end);
        let want = tail
            .trim()
            .strip_prefix("crc32c = ")
            .and_then(|h| u32::from_str_radix(h.trim(), 16).ok())
            .ok_or(CkptError::Format("manifest checksum line"))?;
        if Crc32c::of(body.as_bytes()) != want {
            return Err(CkptError::Checksum);
        }
        let mut kv = Vec::new();
        for line in body.lines() {
            let (k, v) = line
                .split_once(" = ")
                .ok_or(CkptError::Format("manifest line"))?;
            kv.push((k.to_string(), v.to_string()));
        }
        Ok(Self { kv })
    }
    fn get(&self, k: &str) -> Result<&str, CkptError> {
        self.kv
            .iter()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.as_str())
            .ok_or(CkptError::Format("manifest key missing"))
    }
    fn u64(&self, k: &str) -> Result<u64, CkptError> {
        self.get(k)?
            .parse()
            .map_err(|_| CkptError::Format("manifest integer"))
    }
    fn hex64(&self, k: &str) -> Result<u64, CkptError> {
        u64::from_str_radix(self.get(k)?, 16).map_err(|_| CkptError::Format("manifest hex"))
    }
    fn f64(&self, k: &str) -> Result<f64, CkptError> {
        Ok(f64::from_bits(self.hex64(k)?))
    }
    /// Check the identity, in the order format, ident, layout, `VCHUNK`, entries, element type.
    fn check(&self, id: &Identity, tag: u64) -> Result<(), CkptError> {
        if self.get("format")? != FORMAT {
            return Err(CkptError::Format("unknown checkpoint format"));
        }
        if self.hex64("ident")? != id.ident {
            return Err(CkptError::OtherProblem);
        }
        if self.u64("np")? != id.np as u64 || self.u64("n_global")? != id.n_global {
            return Err(CkptError::LayoutMismatch);
        }
        if self.u64("vchunk")? != VCHUNK as u64 {
            return Err(CkptError::OptsMismatch);
        }
        for (k, v) in &id.entries {
            if self.get(k).ok() != Some(v.as_str()) {
                return Err(if k.starts_with("times_") {
                    CkptError::TimesMismatch
                } else {
                    CkptError::OptsMismatch
                });
            }
        }
        if self.u64("block_tag")? != tag {
            return Err(CkptError::Format("block element type"));
        }
        Ok(())
    }

    /// [`Self::check`] for a redistributing load: the PE count and the `skip` entries may differ.
    fn check_remap(&self, id: &Identity, tag: u64, skip: &[String]) -> Result<(), CkptError> {
        if self.get("format")? != FORMAT {
            return Err(CkptError::Format("unknown checkpoint format"));
        }
        if self.hex64("ident")? != id.ident {
            return Err(CkptError::OtherProblem);
        }
        if self.u64("n_global")? != id.n_global {
            return Err(CkptError::LayoutMismatch);
        }
        if self.u64("vchunk")? != VCHUNK as u64 {
            return Err(CkptError::OptsMismatch);
        }
        for (k, v) in &id.entries {
            if skip.iter().any(|s| s == k) {
                continue;
            }
            if self.get(k).ok() != Some(v.as_str()) {
                return Err(if k.starts_with("times_") {
                    CkptError::TimesMismatch
                } else {
                    CkptError::OptsMismatch
                });
            }
        }
        if self.u64("block_tag")? != tag {
            return Err(CkptError::Format("block element type"));
        }
        Ok(())
    }

    /// The caller's state entries: everything that is neither library-owned nor identity.
    fn state(&self, id: &Identity) -> Vec<(String, String)> {
        self.kv
            .iter()
            .filter(|(k, _)| {
                !RESERVED.contains(&k.as_str()) && !id.entries.iter().any(|(a, _)| a == k)
            })
            .cloned()
            .collect()
    }

    fn cursor_counts(&self) -> Result<(Cursor, KrylovCounts), CkptError> {
        let cursor = Cursor {
            t: self.f64("cursor_t")?,
            ti: self.u64("cursor_ti")? as usize,
        };
        let steps_s = self.get("steps")?;
        let steps = if steps_s.is_empty() {
            Vec::new()
        } else {
            steps_s
                .split(',')
                .map(|h| u64::from_str_radix(h, 16).map(f64::from_bits))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| CkptError::Format("manifest steps"))?
        };
        let norm0 = match self.get("norm0")? {
            "none" => None,
            h => Some(f64::from_bits(
                u64::from_str_radix(h, 16).map_err(|_| CkptError::Format("manifest hex"))?,
            )),
        };
        let st = KrylovCounts {
            builds: self.u64("builds")?,
            matvecs: self.u64("matvecs")?,
            breakdowns: self.u64("breakdowns")?,
            second_passes: self.u64("second_passes")?,
            max_err: self.f64("max_err")?,
            steps,
            norm0,
            max_norm_drift: self.f64("max_norm_drift")?,
        };
        Ok((cursor, st))
    }
}

// ---------------------------------------------------------------- file helpers

fn step_name(n: u64) -> String {
    format!("step-{n:06}")
}

fn tmp_name(n: u64) -> String {
    format!(".step-{n:06}.tmp")
}

fn pe_name(me: usize) -> String {
    format!("pe{me:05}.bin")
}

fn sync_dir(dir: &Path, on: bool) -> std::io::Result<()> {
    if on {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Open `dir` and close it: on NFS this fetches its attributes (close-to-open), so this client revalidates the
/// lookups it cached in `dir` (another client may have removed and re-created, or renamed, a name in it since).
/// Advisory: an error here shows up in the access that follows.
fn revalidate_dir(dir: &Path) {
    let _ = File::open(dir);
}

fn write_file(path: &Path, data: &[u8], sync: bool) -> std::io::Result<()> {
    let mut f = File::create(path)?;
    f.write_all(data)?;
    if sync {
        f.sync_all()?;
    }
    Ok(())
}

/// Names in `dir` (empty if it cannot be read).
fn list(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .map(|r| {
            let mut v: Vec<String> = r
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        })
        .unwrap_or_default()
}

fn parse_step(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("step-").or_else(|| {
        name.strip_prefix(".step-")
            .and_then(|s| s.strip_suffix(".tmp"))
    })?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// A writer that checksums what it writes.
struct CrcWriter<W: Write> {
    inner: W,
    crc: Crc32c,
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.crc.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

// ---------------------------------------------------------------- the checkpointer

/// Parsed manifest state of one PE's read: entries, block length, block CRC.
type ManifestRead = (Vec<(String, String)>, u64, u32);

/// The result of [`Checkpointer::load_blocks`].
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum BlockResume {
    /// No checkpoint.
    Fresh,
    /// No `LATEST` but leftover step directories (an interrupted [`Slots::One`] write).
    NoValid {
        /// the leftover names (listed on the root; empty on the other PEs)
        leftovers: Vec<String>,
    },
    /// Resumed: the output slice holds this PE's block.
    Resumed {
        /// the caller's state entries, as written
        state: Vec<(String, String)>,
        /// the application blob (on the root; empty on the other PEs)
        app_state: Vec<u8>,
        /// the checkpoint number
        step: u64,
    },
    /// Resumed from a checkpoint of another PE count or decomposition ([`Checkpointer::load_blocks_remap`]): the
    /// output slice holds this PE's block, copied exactly out of the old blocks.
    Remapped {
        /// the caller's state entries, as written
        state: Vec<(String, String)>,
        /// the application blob (on the root; empty on the other PEs)
        app_state: Vec<u8>,
        /// the checkpoint number
        step: u64,
        /// the PE count of the writing run
        from_np: usize,
    },
}

/// Writes and loads checkpoints of one run. See the [module documentation](self).
#[derive(Debug)]
pub struct Checkpointer {
    cfg: CheckpointConfig,
    id: Identity,
    me: usize,
    lo: u64,
    len: usize,
    next: u64,
    due_calls: usize,
    last_write: Instant,
    /// seconds spent in the last write (this PE)
    last_write_s: f64,
    /// every PE's region (written to the manifest for a redistributing load)
    regions: Regions,
}

/// Every PE's region of a checkpoint: `k` words per PE in rank order, of a [`RegionMap`] kind.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Regions {
    kind: String,
    k: usize,
    words: Vec<u64>,
}

impl Regions {
    /// **Collective**: gather `map`'s regions (the word count is agreed first).
    fn gather<C: Comm + ?Sized, M: RegionMap + ?Sized>(
        comm: &mut C,
        map: &M,
    ) -> Result<Self, CkptError> {
        let mine = map.region();
        let kind = map.kind();
        let bad = kind.is_empty()
            || kind.contains(['\n', '\r', ' ', ','])
            || mine.is_empty()
            || mine.len() > 64;
        agree(
            comm,
            if bad {
                Err(CkptError::InvalidArgument("a region kind or word count"))
            } else {
                Ok(())
            },
        )?;
        let k = broadcast_u64(comm, 0, mine.len() as u64)? as usize;
        let differs = any_failed(comm, mine.len() != k)?;
        if differs {
            return Err(CkptError::InvalidArgument(
                "PEs passed regions of different word counts",
            ));
        }
        let words = allgather_u64(comm, &mine)?;
        Ok(Self { kind, k, words })
    }
}

/// The regions of a block-distributed vector, for a redistributing load ([`Checkpointer::load_blocks_remap`]): each
/// PE's region as words (written to every checkpoint's manifest), and the copy plan of this PE's block out of the
/// old blocks. [`Contiguous`] (a contiguous partition of a globally numbered vector) is the library's; a grid layout
/// gives boxes.
pub trait RegionMap {
    /// The kind of region (one word, recorded; a redistributing load needs the same kind), e.g. `contiguous`.
    fn kind(&self) -> String;
    /// This PE's region as words (the same number on every PE, at most 64).
    fn region(&self) -> Vec<u64>;
    /// Identity entries that describe the decomposition (they may differ between the writing and the reading
    /// layout; every other identity entry must match). Default none.
    fn decomposition_keys(&self) -> Vec<String> {
        Vec::new()
    }
    /// The pieces of this PE's block in the old blocks, given every old PE's region (in rank order). They must
    /// cover this PE's block exactly once (checked by the load). Local.
    fn plan(&self, old: &[&[u64]]) -> Result<Vec<Piece>, &'static str>;
}

/// A run of `len` consecutive elements: old PE `old_pe`'s block from `old_offset` to this PE's block from
/// `new_offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Piece {
    /// the old PE whose block holds the run
    pub old_pe: usize,
    /// the run's first element in the old block
    pub old_offset: u64,
    /// the run's first element in this PE's block
    pub new_offset: u64,
    /// the number of elements
    pub len: u64,
}

impl Piece {
    /// A piece.
    pub fn new(old_pe: usize, old_offset: u64, new_offset: u64, len: u64) -> Self {
        Self {
            old_pe,
            old_offset,
            new_offset,
            len,
        }
    }
}

/// A contiguous block `lo .. lo + len` of a globally numbered vector (region words `[lo, len]`, kind
/// `contiguous`): the default region of every checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contiguous {
    /// the first global index
    pub lo: u64,
    /// the length
    pub len: u64,
}

impl Contiguous {
    /// This PE's block of an operator.
    pub fn of<O: crate::layout::DistOperator + ?Sized>(op: &O) -> Self {
        let r = op.local_range();
        Self {
            lo: r.start,
            len: r.end.saturating_sub(r.start),
        }
    }
}

impl RegionMap for Contiguous {
    fn kind(&self) -> String {
        "contiguous".into()
    }
    fn region(&self) -> Vec<u64> {
        vec![self.lo, self.len]
    }
    fn plan(&self, old: &[&[u64]]) -> Result<Vec<Piece>, &'static str> {
        let (lo, hi) = (self.lo, self.lo + self.len);
        let mut out = Vec::new();
        for (q, r) in old.iter().enumerate() {
            let [olo, olen] = r[..] else {
                return Err("contiguous regions have 2 words");
            };
            let (a, b) = (lo.max(olo), hi.min(olo + olen));
            if a < b {
                out.push(Piece::new(q, a - olo, a - lo, b - a));
            }
        }
        Ok(out)
    }
}

impl Checkpointer {
    /// **Collective** (every PE calls it or none). For a Krylov run: `lo` is the global index of this PE's first
    /// element and `len` its local length; `n_global` the global length; `opts` and `times` those of the run (they are
    /// recorded and checked on resume). Creates the directory on the root, checks that every PE sees it and passes the
    /// same identity. Only the offsets identify the layout: for an operator whose numbering depends on more (a grid's
    /// decomposition) use [`Self::for_operator`], which adds the operator's identity entries, or, for a grid,
    /// [`Self::for_region_map`], which also records its regions so that a resume may change the decomposition.
    ///
    /// In 0.2 `new` will take the operator (`&dyn DistOperator`) instead of `lo`, `len` and `n_global`.
    #[allow(clippy::too_many_arguments)]
    pub fn new<C: Comm + ?Sized>(
        comm: &mut C,
        cfg: CheckpointConfig,
        lo: u64,
        len: usize,
        n_global: u64,
        opts: &KrylovOpts,
        times: &[f64],
    ) -> Result<Self, CkptError> {
        let entries = opts_lines(opts, times);
        Self::with_identity(comm, cfg, lo, len, n_global, entries)
    }

    /// **Collective** (every PE calls it or none). [`Self::new`] with the layout taken from the operator
    /// ([`DistOperator`](crate::layout::DistOperator): `lo = local_range().start`, `len = local_len()`,
    /// `n_global = global_len()`) and the operator's
    /// [`identity_entries`](crate::layout::DistOperator::identity_entries) added to the identity (a grid operator's
    /// dimensions and decomposition: a resume under another decomposition of the same grid is refused with
    /// [`CkptError::OptsMismatch`] even where the block offsets coincide).
    pub fn for_operator<C: Comm + ?Sized, O: crate::layout::DistOperator + ?Sized>(
        comm: &mut C,
        cfg: CheckpointConfig,
        op: &O,
        opts: &KrylovOpts,
        times: &[f64],
    ) -> Result<Self, CkptError> {
        let lo = op.local_range().start;
        let extra = op.identity_entries();
        Self::new_with_entries(
            comm,
            cfg,
            lo,
            op.local_len(),
            op.global_len(),
            opts,
            times,
            extra,
        )
    }

    /// **Collective** (every PE calls it or none). [`Self::new`] with the caller's `extra` identity entries (a
    /// grid's dimensions and decomposition, a case specification), which a resumed checkpoint must match as well.
    /// The keys must not collide with the library's (`m`, `tol`, ..., `times_*`); prefix them (`grid_`, `case_`).
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_entries<C: Comm + ?Sized>(
        comm: &mut C,
        cfg: CheckpointConfig,
        lo: u64,
        len: usize,
        n_global: u64,
        opts: &KrylovOpts,
        times: &[f64],
        extra: Vec<(String, String)>,
    ) -> Result<Self, CkptError> {
        let mut entries = opts_lines(opts, times);
        entries.extend(extra);
        Self::with_identity(comm, cfg, lo, len, n_global, entries)
    }

    /// **Collective** (every PE calls it or none). The element-generic form for [`Self::write_blocks`]: `lo`, `len`
    /// and `n_global` count elements of the block type; `identity` holds the caller's `key = value` entries that a
    /// resumed checkpoint must match exactly (keys starting with `times_` report [`CkptError::TimesMismatch`], others
    /// [`CkptError::OptsMismatch`]). The argument checks are agreed before any file operation.
    pub fn with_identity<C: Comm + ?Sized>(
        comm: &mut C,
        cfg: CheckpointConfig,
        lo: u64,
        len: usize,
        n_global: u64,
        identity: Vec<(String, String)>,
    ) -> Result<Self, CkptError> {
        let map = Contiguous {
            lo,
            len: len as u64,
        };
        Self::open(comm, cfg, lo, len, n_global, identity, &map)
    }

    /// **Collective** (every PE calls it or none). [`Self::for_operator`] with `op`'s own regions recorded
    /// (as [`Self::with_regions`] would), in one construction: a grid layout's checkpoints then load on another PE
    /// count or decomposition ([`Self::load_remap`], [`Self::load_blocks_remap`]). The default for grid operators
    /// (pass the operator's layout). The regions are gathered once instead of the default [`Contiguous`] blocks'
    /// gather followed by `with_regions`'.
    pub fn for_region_map<C, O>(
        comm: &mut C,
        cfg: CheckpointConfig,
        op: &O,
        opts: &KrylovOpts,
        times: &[f64],
    ) -> Result<Self, CkptError>
    where
        C: Comm + ?Sized,
        O: crate::layout::DistOperator + RegionMap + ?Sized,
    {
        let mut entries = opts_lines(opts, times);
        entries.extend(op.identity_entries());
        let lo = op.local_range().start;
        Self::open(comm, cfg, lo, op.local_len(), op.global_len(), entries, op)
    }

    /// The constructors' common part: the identity checks, the directory, and `map`'s regions.
    #[allow(clippy::too_many_arguments)]
    fn open<C: Comm + ?Sized, M: RegionMap + ?Sized>(
        comm: &mut C,
        cfg: CheckpointConfig,
        lo: u64,
        len: usize,
        n_global: u64,
        identity: Vec<(String, String)>,
        map: &M,
    ) -> Result<Self, CkptError> {
        let (me, np) = (comm.rank(), comm.size());
        let id = Identity {
            ident: cfg.ident,
            np,
            n_global,
            entries: identity,
        };
        let local = check_entries(id.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))).and(
            if lo.checked_add(len as u64).is_some_and(|hi| hi <= n_global) {
                Ok(())
            } else {
                Err(CkptError::InvalidArgument("block outside the global range"))
            },
        );
        agree(comm, local)?;
        // every PE passes the same identity (ident checked separately for a clearer error)
        match check_agreement(comm, &[cfg.ident, id.hash()]) {
            Ok(()) => {}
            Err(CommError::Disagreement { index: 0 }) => return Err(CkptError::OtherProblem),
            Err(CommError::Disagreement { .. }) => {
                return Err(CkptError::InvalidArgument(
                    "PEs passed different layouts, options or times",
                ));
            }
            Err(e) => return Err(CkptError::Comm(e)),
        }
        // root: create the directory and a probe file; its name and contents carry a nonce
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ ((std::process::id() as u64) << 32)
            ^ id.hash();
        let nonce = broadcast_u64(comm, 0, nonce)?;
        let probe = cfg.dir.join(format!(".probe-{nonce:016x}"));
        let r = if me == 0 {
            (|| -> Result<u64, CkptError> {
                fs::create_dir_all(&cfg.dir)?;
                write_file(&probe, format!("{nonce:016x}\n").as_bytes(), cfg.sync)?;
                sync_dir(&cfg.dir, cfg.sync)?;
                // the next checkpoint number: after every step directory present
                let next = list(&cfg.dir)
                    .iter()
                    .filter_map(|n| parse_step(n))
                    .max()
                    .map_or(1, |n| n + 1);
                Ok(next)
            })()
        } else {
            Ok(0)
        };
        let next_root = agree(comm, r)?;
        let next = broadcast_u64(comm, 0, next_root)?;
        let seen = fs::read_to_string(&probe)
            .map(|s| s.trim() == format!("{nonce:016x}"))
            .unwrap_or(false);
        let r = agree(
            comm,
            if seen {
                Ok(())
            } else {
                Err(CkptError::NotShared)
            },
        );
        if me == 0 {
            let _ = fs::remove_file(&probe);
        }
        r?;
        // the regions: contiguous blocks by default (replaced by `with_regions`), or the caller's map
        let regions = Regions::gather(comm, map)?;
        Ok(Self {
            cfg,
            id,
            me,
            lo,
            len,
            next,
            due_calls: 0,
            last_write: Instant::now(),
            last_write_s: 0.0,
            regions,
        })
    }

    /// **Collective** (every PE calls it or none): record `map`'s regions in the checkpoints written from now on
    /// (instead of the default [`Contiguous`] blocks), so that [`Self::load_blocks_remap`] with a map of the same
    /// kind can redistribute them. One agreement and one all-reduce.
    pub fn with_regions<C: Comm + ?Sized>(
        mut self,
        comm: &mut C,
        map: &dyn RegionMap,
    ) -> Result<Self, CkptError> {
        self.regions = Regions::gather(comm, map)?;
        Ok(self)
    }

    /// The configuration.
    pub fn config(&self) -> &CheckpointConfig {
        &self.cfg
    }

    /// Seconds this PE spent in the last write.
    pub fn last_write_seconds(&self) -> f64 {
        self.last_write_s
    }

    /// The number the next checkpoint will get.
    pub fn next_step(&self) -> u64 {
        self.next
    }

    /// **Collective** (every PE calls it or none): is a checkpoint due after this step? Call once per step; the
    /// answer is the same on every PE (the root's clock decides `every_s`, broadcast by one all-reduce).
    pub fn due<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        policy: &CheckpointPolicy,
    ) -> Result<bool, CkptError> {
        self.due_calls += 1;
        let by_steps = policy
            .every_steps
            .is_some_and(|k| k > 0 && self.due_calls.is_multiple_of(k));
        let by_time = match policy.every_s {
            Some(s) => {
                let mine = comm.rank() == 0 && self.last_write.elapsed().as_secs_f64() >= s;
                any_failed(comm, mine)?
            }
            None => false,
        };
        Ok(by_steps || by_time)
    }

    fn crash(&self, here: CrashPoint) -> bool {
        self.cfg.crash_at == Some(here)
    }

    /// **Collective** (every PE calls it or none): write checkpoint `next_step()` of a Krylov run at `at` and publish
    /// it. `app_state` is written by the root (other PEs pass `None`; a blob passed elsewhere is ignored). See the
    /// protocol in the [module documentation](self).
    pub fn write<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        at: &StepEnd<'_>,
        app_state: Option<&[u8]>,
    ) -> Result<(), CkptError> {
        let state = krylov_state(&at.cursor, at.stats);
        self.write_blocks(comm, at.psi, &state, app_state)
    }

    /// **Collective** (every PE calls it or none): write checkpoint `next_step()` of this PE's `block` of elements of
    /// type `T`, the caller's `state` entries (`key = value`, single line, keys not reserved by the library; written
    /// by the root) and the root's `app_state`, and publish it, with the same protocol, slot modes and checksums as
    /// [`Self::write`]. All argument checks are agreed before any file operation.
    pub fn write_blocks<T: BlockElem, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        block: &[T],
        state: &[(String, String)],
        app_state: Option<&[u8]>,
    ) -> Result<(), CkptError> {
        self.write_blocks_multi(comm, &[block], state, app_state)
    }

    /// **Collective** (every PE calls it or none): [`Self::write_blocks`] of a block given as several slices, written
    /// in order into this PE's one block file (no gather copy). The file is the same as for their concatenation, so
    /// [`Self::load_blocks`] and [`Self::load_blocks_multi`] read it either way. The total length must be this PE's
    /// `len`.
    pub fn write_blocks_multi<T: BlockElem, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        parts: &[&[T]],
        state: &[(String, String)],
        app_state: Option<&[u8]>,
    ) -> Result<(), CkptError> {
        let t0 = Instant::now();
        let total: usize = parts.iter().map(|p| p.len()).sum();
        let n = self.next;
        let root = self.me == 0;
        let dir = self.cfg.dir.clone();
        let sync = self.cfg.sync;
        let tmp = dir.join(tmp_name(n));
        let name = step_name(n);
        let local = check_entries(state.iter().map(|(k, v)| (k.as_str(), v.as_str()))).and(
            if total == self.len {
                Ok(())
            } else {
                Err(CkptError::InvalidArgument(
                    "block length differs from the checkpointer's",
                ))
            },
        );
        agree(comm, local)?;
        // 1. housekeeping (and the One-slot invalidation)
        let r = if root {
            (|| -> Result<(), CkptError> {
                for e in list(&dir) {
                    if (e.starts_with(".step-") && e.ends_with(".tmp")) || e == "LATEST.tmp" {
                        let p = dir.join(&e);
                        if p.is_dir() {
                            fs::remove_dir_all(&p)?;
                        } else {
                            fs::remove_file(&p)?;
                        }
                    }
                }
                if self.cfg.slots == Slots::One {
                    match fs::remove_file(dir.join("LATEST")) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                    sync_dir(&dir, sync)?;
                    if self.crash(CrashPoint::OneAfterLatestRemoved) {
                        return Err(CkptError::InjectedCrash);
                    }
                    for e in list(&dir) {
                        if parse_step(&e).is_some() && e.starts_with("step-") {
                            fs::remove_dir_all(dir.join(&e))?;
                        }
                    }
                    sync_dir(&dir, sync)?;
                    if self.crash(CrashPoint::OneAfterOldRemoved) {
                        return Err(CkptError::InjectedCrash);
                    }
                }
                fs::create_dir(&tmp)?;
                Ok(())
            })()
        } else {
            Ok(())
        };
        agree(comm, r)?;
        // 2. every block, and the root's manifest and blob (the other PEs first revalidate `dir`: on a shared file
        //    system they may have cached `.step-N.tmp` as the directory an interrupted run created under this name)
        if !root {
            revalidate_dir(&dir);
        }
        let mut r = self.write_block(&tmp, parts, sync);
        if self.cfg.verify && r.is_ok() {
            r = self.verify_block::<T>(&tmp, self.me, self.id.np);
        }
        if root && r.is_ok() {
            let app = app_state.unwrap_or(&[]);
            let text = manifest_text(&self.id, &self.regions, n, T::TAG, state, app);
            r = write_file(&tmp.join("app.bin"), app, sync)
                .and_then(|_| write_file(&tmp.join("manifest"), text.as_bytes(), sync))
                .and_then(|_| sync_dir(&tmp, sync))
                .map_err(CkptError::from);
            if self.cfg.verify && r.is_ok() {
                r = (|| -> Result<(), CkptError> {
                    let back = fs::read_to_string(tmp.join("manifest"))?;
                    let man = Entries::parse_manifest(&back)?;
                    man.check(&self.id, T::TAG)?;
                    let app_back = fs::read(tmp.join("app.bin"))?;
                    if app_back != app {
                        return Err(CkptError::Checksum);
                    }
                    Ok(())
                })();
            }
        }
        agree(comm, r)?;
        // 3. publish (root)
        let r = if root {
            (|| -> Result<(), CkptError> {
                if self.crash(CrashPoint::AfterBlocks) {
                    return Err(CkptError::InjectedCrash);
                }
                fs::rename(&tmp, dir.join(&name))?;
                sync_dir(&dir, sync)?;
                if self.crash(CrashPoint::AfterDirRename) {
                    return Err(CkptError::InjectedCrash);
                }
                let lt = dir.join("LATEST.tmp");
                write_file(&lt, format!("{name}\n").as_bytes(), sync)?;
                if self.crash(CrashPoint::AfterLatestTmp) {
                    return Err(CkptError::InjectedCrash);
                }
                fs::rename(&lt, dir.join("LATEST"))?;
                sync_dir(&dir, sync)?;
                if self.crash(CrashPoint::AfterLatestRename) {
                    return Err(CkptError::InjectedCrash);
                }
                if self.cfg.slots == Slots::Two {
                    for e in list(&dir) {
                        if e.starts_with("step-") && parse_step(&e).is_some() && e != name {
                            fs::remove_dir_all(dir.join(&e))?;
                        }
                    }
                    sync_dir(&dir, sync)?;
                }
                Ok(())
            })()
        } else {
            Ok(())
        };
        agree(comm, r)?;
        self.next = n + 1;
        self.last_write = Instant::now();
        self.last_write_s = t0.elapsed().as_secs_f64();
        Ok(())
    }

    fn write_block<T: BlockElem>(
        &self,
        tmp: &Path,
        parts: &[&[T]],
        sync: bool,
    ) -> Result<(), CkptError> {
        let f = File::create(tmp.join(pe_name(self.me)))?;
        let mut w = CrcWriter {
            inner: BufWriter::with_capacity(IO_BUF, f),
            crc: Crc32c::new(),
        };
        w.write_all(PE_MAGIC)?;
        for x in [
            self.id.np as u64,
            self.me as u64,
            self.lo,
            self.len as u64,
            self.id.n_global,
            T::TAG,
        ] {
            w.write_all(&x.to_le_bytes())?;
        }
        let mut bytes = Vec::with_capacity(T::SIZE * 4096);
        for block in parts {
            for chunk in block.chunks(4096) {
                bytes.clear();
                chunk.iter().for_each(|x| x.put(&mut bytes));
                w.write_all(&bytes)?;
            }
        }
        let crc = w.crc.value();
        let mut bw = w.inner;
        bw.write_all(&crc.to_le_bytes())?;
        let f = bw.into_inner().map_err(|e| CkptError::Io(e.into_error()))?;
        if sync {
            f.sync_all()?;
        }
        Ok(())
    }

    fn read_block<T: BlockElem>(&self, d: &Path, out: &mut [&mut [T]]) -> Result<(), CkptError> {
        let path = d.join(pe_name(self.me));
        let f = File::open(&path)?;
        let flen = f.metadata()?.len();
        let mut r = BufReader::with_capacity(IO_BUF, f);
        let mut crc = Crc32c::new();
        let mut head = [0u8; PE_HEADER as usize];
        r.read_exact(&mut head)?;
        crc.update(&head);
        if &head[..8] != PE_MAGIC {
            return Err(CkptError::Format("PE block magic"));
        }
        let word = |i: usize| u64::from_le_bytes(le8(&head[8 + 8 * i..]));
        if word(5) != T::TAG {
            return Err(CkptError::Format("PE block element type"));
        }
        if (word(0), word(1), word(2), word(3), word(4))
            != (
                self.id.np as u64,
                self.me as u64,
                self.lo,
                self.len as u64,
                self.id.n_global,
            )
        {
            return Err(CkptError::LayoutMismatch);
        }
        if flen != PE_HEADER + (T::SIZE * self.len) as u64 + 4 {
            return Err(CkptError::Checksum);
        }
        let mut buf = vec![0u8; T::SIZE * 4096];
        for part in out.iter_mut() {
            for chunk in part.chunks_mut(4096) {
                let b = &mut buf[..T::SIZE * chunk.len()];
                r.read_exact(b)?;
                crc.update(b);
                for (z, e) in chunk.iter_mut().zip(b.chunks_exact(T::SIZE)) {
                    *z = T::get(e);
                }
            }
        }
        let mut tail = [0u8; 4];
        r.read_exact(&mut tail)?;
        if u32::from_le_bytes(tail) != crc.value() {
            return Err(CkptError::Checksum);
        }
        Ok(())
    }

    /// **Collective**: the latest checkpoint number (`Ok(n)`), or the early answer `Fresh` / `NoValid` (`Err`).
    fn find_latest<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
    ) -> Result<Result<u64, BlockResume>, CkptError> {
        let dir = self.cfg.dir.clone();
        // every PE revalidates `dir` (this run may be on other nodes than the one that wrote the checkpoint)
        revalidate_dir(&dir);
        // root reads LATEST; 0 = fresh, 1 = no valid, 2 = found (code, step)
        let r = if self.me == 0 {
            match fs::read_to_string(dir.join("LATEST")) {
                Ok(s) => match parse_step(s.trim()) {
                    Some(n) if s.trim().starts_with("step-") => Ok((2u64, n)),
                    _ => Err(CkptError::Format("LATEST")),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let left = list(&dir).iter().any(|n| parse_step(n).is_some());
                    Ok((if left { 1 } else { 0 }, 0))
                }
                Err(e) => Err(e.into()),
            }
        } else {
            Ok((0, 0))
        };
        let (code, n) = agree(comm, r)?;
        let code = broadcast_u64(comm, 0, code)?;
        let n = broadcast_u64(comm, 0, n)?;
        match code {
            0 => return Ok(Err(BlockResume::Fresh)),
            1 => {
                let leftovers = if self.me == 0 {
                    list(&dir)
                        .into_iter()
                        .filter(|n| parse_step(n).is_some())
                        .collect()
                } else {
                    Vec::new()
                };
                return Ok(Err(BlockResume::NoValid { leftovers }));
            }
            _ => {}
        }
        Ok(Ok(n))
    }

    /// **Collective** (every PE calls it or none): load the latest checkpoint of a Krylov run into `psi` if there is
    /// one (`psi.len()` must be this PE's `len`). Every PE gets the same variant: `Fresh`, `NoValid`, `Resumed`, or an
    /// error.
    pub fn load<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        psi: &mut [c64],
    ) -> Result<Resume, CkptError> {
        match self.load_blocks(comm, psi)? {
            BlockResume::Fresh => Ok(Resume::Fresh),
            BlockResume::NoValid { leftovers } => Ok(Resume::NoValid { leftovers }),
            BlockResume::Resumed {
                state,
                app_state,
                step,
            } => {
                // every PE parses the same manifest, so every PE gets the same result
                let (cursor, counts) = Entries { kv: state }.cursor_counts()?;
                Ok(Resume::Resumed {
                    start: Start::new(cursor, counts),
                    app_state,
                    step,
                })
            }
            BlockResume::Remapped { .. } => Err(CkptError::Format("unexpected remapped load")),
        }
    }

    /// **Collective** (every PE calls it or none): load the latest checkpoint written by [`Self::write_blocks`] with
    /// the same element type into `out` (this PE's `len` elements), with every check of [`Self::load`].
    pub fn load_blocks<T: BlockElem, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        out: &mut [T],
    ) -> Result<BlockResume, CkptError> {
        let dir = self.cfg.dir.clone();
        agree(
            comm,
            if out.len() == self.len {
                Ok(())
            } else {
                Err(CkptError::InvalidArgument(
                    "block length differs from the checkpointer's",
                ))
            },
        )?;
        let n = match self.find_latest(comm)? {
            Ok(n) => n,
            Err(early) => return Ok(early),
        };
        let d = dir.join(step_name(n));
        // every PE: the manifest (identity, checksum), then its own block
        let r = (|| -> Result<ManifestRead, CkptError> {
            let text = fs::read_to_string(d.join("manifest"))?;
            let man = Entries::parse_manifest(&text)?;
            man.check(&self.id, T::TAG)?;
            if man.u64("step")? != n {
                return Err(CkptError::Format("step number"));
            }
            let app_len = man.u64("app_len")?;
            let app_crc = u32::from_str_radix(man.get("app_crc32c")?, 16)
                .map_err(|_| CkptError::Format("manifest hex"))?;
            self.read_block(&d, &mut [out])?;
            Ok((man.state(&self.id), app_len, app_crc))
        })();
        let (state, app_len, app_crc) = agree(comm, r)?;
        let r = if self.me == 0 {
            (|| -> Result<Vec<u8>, CkptError> {
                let app = fs::read(d.join("app.bin"))?;
                if app.len() as u64 != app_len || Crc32c::of(&app) != app_crc {
                    return Err(CkptError::Checksum);
                }
                Ok(app)
            })()
        } else {
            Ok(Vec::new())
        };
        let app_state = agree(comm, r)?;
        // after the loaded checkpoint and after every name present at creation: an interrupted write may have left
        // `.step-(n+1).tmp` or `step-(n+1)`, which must not be written again under the same name
        self.next = self.next.max(n + 1);
        Ok(BlockResume::Resumed {
            state,
            app_state,
            step: n,
        })
    }

    /// **Collective** (every PE calls it or none): [`Self::load`] that also resumes a checkpoint written by another
    /// PE count or decomposition, redistributed by `map` (the [`Contiguous`] blocks of the operator for a globally
    /// numbered vector; for that, the checkpoint must have been written with the same kind of regions). Under the
    /// same PE count and regions it is [`Self::load`] (bitwise path, `Resumed`); otherwise `Remapped`.
    pub fn load_remap<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        map: &dyn RegionMap,
        psi: &mut [c64],
    ) -> Result<Resume, CkptError> {
        let r = self.load_blocks_remap(comm, map, psi)?;
        let parse = |state: Vec<(String, String)>| Entries { kv: state }.cursor_counts();
        Ok(match r {
            BlockResume::Fresh => Resume::Fresh,
            BlockResume::NoValid { leftovers } => Resume::NoValid { leftovers },
            BlockResume::Resumed {
                state,
                app_state,
                step,
            } => {
                let (cursor, counts) = parse(state)?;
                Resume::Resumed {
                    start: Start::new(cursor, counts),
                    app_state,
                    step,
                }
            }
            BlockResume::Remapped {
                state,
                app_state,
                step,
                from_np,
            } => {
                let (cursor, counts) = parse(state)?;
                Resume::Remapped {
                    start: Start::new(cursor, counts),
                    app_state,
                    step,
                    from_np,
                }
            }
        })
    }

    /// **Collective** (every PE calls it or none): [`Self::load_blocks`], redistributing a checkpoint of another PE
    /// count or decomposition through `map` (design: each PE reads the runs of the old blocks that its region
    /// needs, through a bounded buffer).
    ///
    /// - The identity must match except the PE count and `map`'s
    ///   [`decomposition_keys`](RegionMap::decomposition_keys); the recorded region kind must be `map`'s
    ///   ([`CkptError::LayoutMismatch`] otherwise).
    /// - Same PE count, regions and decomposition entries: the [`Self::load_blocks`] path (`Resumed`, every check of
    ///   it). Otherwise `Remapped`: the values are copied exactly; every old block file is checksummed in full by
    ///   one new PE (old PE `q` by new PE `q mod P`) and every piece read is bounds-checked against the old block's
    ///   header; `map`'s plan must cover this PE's block exactly once.
    pub fn load_blocks_remap<T: BlockElem, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        map: &dyn RegionMap,
        out: &mut [T],
    ) -> Result<BlockResume, CkptError> {
        self.load_blocks_multi(comm, map, &mut [out])
    }

    /// **Collective** (every PE calls it or none): [`Self::load_blocks_remap`] into a block given as several slices
    /// (their concatenation is this PE's block, in order), as written by [`Self::write_blocks_multi`] or
    /// [`Self::write_blocks`].
    pub fn load_blocks_multi<T: BlockElem, C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        map: &dyn RegionMap,
        out: &mut [&mut [T]],
    ) -> Result<BlockResume, CkptError> {
        let total: usize = out.iter().map(|p| p.len()).sum();
        agree(
            comm,
            if total == self.len {
                Ok(())
            } else {
                Err(CkptError::InvalidArgument(
                    "block length differs from the checkpointer's",
                ))
            },
        )?;
        let n = match self.find_latest(comm)? {
            Ok(n) => n,
            Err(early) => return Ok(early),
        };
        let d = self.cfg.dir.join(step_name(n));
        let np = comm.size();
        let skip = map.decomposition_keys();
        type Head = (
            Vec<(String, String)>,
            u64,
            u32,
            usize,
            usize,
            Vec<u64>,
            bool,
        );
        let r = (|| -> Result<Head, CkptError> {
            let text = fs::read_to_string(d.join("manifest"))?;
            let man = Entries::parse_manifest(&text)?;
            man.check_remap(&self.id, T::TAG, &skip)?;
            if man.u64("step")? != n {
                return Err(CkptError::Format("step number"));
            }
            let old_np = man.u64("np")? as usize;
            if man.get("region_kind")? != map.kind() {
                return Err(CkptError::LayoutMismatch);
            }
            let k = man.u64("region_words")? as usize;
            let words = man
                .get("regions")?
                .split(',')
                .map(|h| u64::from_str_radix(h, 16))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| CkptError::Format("manifest regions"))?;
            if old_np == 0 || k == 0 || words.len() != old_np * k {
                return Err(CkptError::Format("manifest regions"));
            }
            let app_len = man.u64("app_len")?;
            let app_crc = u32::from_str_radix(man.get("app_crc32c")?, 16)
                .map_err(|_| CkptError::Format("manifest hex"))?;
            let same_entries = skip.iter().all(|key| {
                let mine = self
                    .id
                    .entries
                    .iter()
                    .find(|(a, _)| a == key)
                    .map(|(_, v)| v.as_str());
                man.get(key).ok() == mine
            });
            let same = old_np == np
                && same_entries
                && man.get("region_kind")? == self.regions.kind
                && k == self.regions.k
                && words == self.regions.words;
            Ok((
                man.state(&self.id),
                app_len,
                app_crc,
                old_np,
                k,
                words,
                same,
            ))
        })();
        let (state, app_len, app_crc, old_np, k, words, same) = agree(comm, r)?;
        if same {
            agree(comm, self.read_block(&d, out))?;
        } else {
            let r = (|| -> Result<(), CkptError> {
                let old: Vec<&[u64]> = words.chunks_exact(k).collect();
                let mut plan = map.plan(&old).map_err(CkptError::InvalidArgument)?;
                plan.sort_by_key(|p| p.new_offset);
                let mut at = 0u64;
                for p in &plan {
                    if p.new_offset != at || p.old_pe >= old_np || p.len == 0 {
                        return Err(CkptError::InvalidArgument(
                            "the region plan does not cover this PE's block exactly once",
                        ));
                    }
                    at += p.len;
                }
                if at != total as u64 {
                    return Err(CkptError::InvalidArgument(
                        "the region plan does not cover this PE's block exactly once",
                    ));
                }
                plan.sort_by_key(|p| (p.old_pe, p.old_offset));
                self.read_pieces(&d, old_np, &plan, out)?;
                for q in (comm.rank()..old_np).step_by(np.max(1)) {
                    self.verify_block::<T>(&d, q, old_np)?;
                }
                Ok(())
            })();
            agree(comm, r)?;
        }
        let r = if self.me == 0 {
            (|| -> Result<Vec<u8>, CkptError> {
                let app = fs::read(d.join("app.bin"))?;
                if app.len() as u64 != app_len || Crc32c::of(&app) != app_crc {
                    return Err(CkptError::Checksum);
                }
                Ok(app)
            })()
        } else {
            Ok(Vec::new())
        };
        let app_state = agree(comm, r)?;
        // after the loaded checkpoint and after every name present at creation (as in `load_blocks`)
        self.next = self.next.max(n + 1);
        Ok(if same {
            BlockResume::Resumed {
                state,
                app_state,
                step: n,
            }
        } else {
            BlockResume::Remapped {
                state,
                app_state,
                step: n,
                from_np: old_np,
            }
        })
    }

    /// The header of old block `q` (of `old_np`): its length, after the format checks.
    fn old_header<T: BlockElem>(
        &self,
        r: &mut impl Read,
        crc: Option<&mut Crc32c>,
        q: usize,
        old_np: usize,
        flen: u64,
    ) -> Result<u64, CkptError> {
        let mut head = [0u8; PE_HEADER as usize];
        r.read_exact(&mut head)?;
        if let Some(c) = crc {
            c.update(&head);
        }
        if &head[..8] != PE_MAGIC {
            return Err(CkptError::Format("PE block magic"));
        }
        let word = |i: usize| u64::from_le_bytes(le8(&head[8 + 8 * i..]));
        if word(5) != T::TAG {
            return Err(CkptError::Format("PE block element type"));
        }
        if (word(0), word(1), word(4)) != (old_np as u64, q as u64, self.id.n_global) {
            return Err(CkptError::LayoutMismatch);
        }
        let len = word(3);
        if flen != PE_HEADER + T::SIZE as u64 * len + 4 {
            return Err(CkptError::Checksum);
        }
        Ok(len)
    }

    /// Copy the planned runs (sorted by old PE) out of the old blocks.
    fn read_pieces<T: BlockElem>(
        &self,
        d: &Path,
        old_np: usize,
        plan: &[Piece],
        out: &mut [&mut [T]],
    ) -> Result<(), CkptError> {
        let mut starts = Vec::with_capacity(out.len() + 1);
        let mut at = 0usize;
        for p in out.iter() {
            starts.push(at);
            at += p.len();
        }
        starts.push(at);
        use std::io::{Seek, SeekFrom};
        let mut buf = vec![0u8; T::SIZE * 4096];
        let mut i = 0;
        while i < plan.len() {
            let q = plan[i].old_pe;
            let f = File::open(d.join(pe_name(q)))?;
            let flen = f.metadata()?.len();
            let mut r = BufReader::with_capacity(IO_BUF.min(1 << 20), f);
            let len_q = self.old_header::<T>(&mut r, None, q, old_np, flen)?;
            while i < plan.len() && plan[i].old_pe == q {
                let p = plan[i];
                if p.old_offset.checked_add(p.len).is_none_or(|e| e > len_q) {
                    return Err(CkptError::InvalidArgument(
                        "a region piece outside the old block",
                    ));
                }
                r.seek(SeekFrom::Start(PE_HEADER + p.old_offset * T::SIZE as u64))?;
                // the run [new_offset, new_offset + len) of the concatenated block, part by part
                let (lo, hi) = (p.new_offset as usize, (p.new_offset + p.len) as usize);
                let mut k = starts.partition_point(|&s| s <= lo).saturating_sub(1);
                let mut pos = lo;
                while pos < hi {
                    while k + 1 < starts.len() && starts[k + 1] <= pos {
                        k += 1;
                    }
                    if k >= out.len() {
                        return Err(CkptError::InvalidArgument(
                            "a region piece outside this PE's block",
                        ));
                    }
                    let end = hi.min(starts[k + 1]);
                    let dst = &mut out[k][pos - starts[k]..end - starts[k]];
                    for chunk in dst.chunks_mut(4096) {
                        let b = &mut buf[..T::SIZE * chunk.len()];
                        r.read_exact(b)?;
                        for (z, e) in chunk.iter_mut().zip(b.chunks_exact(T::SIZE)) {
                            *z = T::get(e);
                        }
                    }
                    pos = end;
                }
                i += 1;
            }
        }
        Ok(())
    }

    /// Checksum old block `q` in full.
    fn verify_block<T: BlockElem>(
        &self,
        d: &Path,
        q: usize,
        old_np: usize,
    ) -> Result<(), CkptError> {
        let f = File::open(d.join(pe_name(q)))?;
        let flen = f.metadata()?.len();
        let mut r = BufReader::with_capacity(IO_BUF, f);
        let mut crc = Crc32c::new();
        let len = self.old_header::<T>(&mut r, Some(&mut crc), q, old_np, flen)?;
        let mut left = T::SIZE as u64 * len;
        let mut buf = vec![0u8; 1 << 16];
        while left > 0 {
            let m = left.min(buf.len() as u64) as usize;
            r.read_exact(&mut buf[..m])?;
            crc.update(&buf[..m]);
            left -= m as u64;
        }
        let mut tail = [0u8; 4];
        r.read_exact(&mut tail)?;
        if u32::from_le_bytes(tail) != crc.value() {
            return Err(CkptError::Checksum);
        }
        Ok(())
    }

    /// Bytes one Krylov checkpoint needs on disk over all PEs (blocks of `c64`, a manifest estimate, plus `app_len`
    /// bytes of blob), for the application's space check. [`Slots::Two`] needs up to twice this during a write.
    pub fn bytes_per_checkpoint(&self, app_len: u64, steps_so_far: usize) -> u64 {
        let blocks = self.id.np as u64 * (PE_HEADER + 4) + 16 * self.id.n_global;
        let manifest = 2048 + 17 * steps_so_far as u64;
        blocks + manifest + app_len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_known_values() {
        // the standard check value of CRC-32C
        assert_eq!(Crc32c::of(b"123456789"), 0xE306_9283);
        assert_eq!(Crc32c::of(b""), 0);
        let mut c = Crc32c::new();
        c.update(b"1234");
        c.update(b"56789");
        assert_eq!(c.value(), 0xE306_9283);
    }

    #[test]
    fn names() {
        assert_eq!(parse_step("step-000012"), Some(12));
        assert_eq!(parse_step(".step-000003.tmp"), Some(3));
        assert_eq!(parse_step("step-"), None);
        assert_eq!(parse_step("step-12x"), None);
        assert_eq!(parse_step("LATEST"), None);
    }

    /// An operator whose numbering depends on a decomposition (as a grid's does), with the same offsets.
    struct Blocked(&'static str);
    impl crate::layout::DistOperator for Blocked {
        fn global_len(&self) -> u64 {
            8
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            0..8
        }
        fn identity_entries(&self) -> Vec<(String, String)> {
            vec![("grid_pes".into(), self.0.into())]
        }
    }

    /// `for_operator` records the operator's identity entries: a checkpoint of one decomposition is refused
    /// (`OptsMismatch`) under another with the same offsets, and resumed under the same one.
    #[test]
    fn for_operator_records_the_decomposition() {
        use crate::comm::SerialComm;
        let dir = std::env::temp_dir().join(format!("lsckpt-ident-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let opts = KrylovOpts::new(20, 1e-10);
        let open = |pes: &'static str| {
            let cfg = CheckpointConfig::new(&dir, 7).with_sync(false);
            Checkpointer::for_operator(&mut SerialComm, cfg, &Blocked(pes), &opts, &[1.0]).unwrap()
        };
        let block: Vec<c64> = (0..8).map(|i| c64::new(i as f64, 0.0)).collect();
        open("2,1,1")
            .write_blocks(&mut SerialComm, &block, &[], None)
            .unwrap();
        let mut out = vec![c64::new(0.0, 0.0); 8];
        let r = open("1,2,1").load_blocks(&mut SerialComm, &mut out);
        assert!(matches!(r, Err(CkptError::OptsMismatch)), "{r:?}");
        let r = open("2,1,1").load_blocks(&mut SerialComm, &mut out);
        assert!(matches!(r, Ok(BlockResume::Resumed { .. })), "{r:?}");
        assert_eq!(out, block);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A region map that numbers the 8 elements forward (`[0]`) or backward (`[1]`), as two decompositions would.
    struct Order(u64);
    impl RegionMap for Order {
        fn kind(&self) -> String {
            "order".into()
        }
        fn region(&self) -> Vec<u64> {
            vec![self.0]
        }
        fn plan(&self, old: &[&[u64]]) -> Result<Vec<Piece>, &'static str> {
            if old[0][0] == self.0 {
                return Ok(vec![Piece::new(0, 0, 0, 8)]);
            }
            Ok((0..8).map(|i| Piece::new(0, 7 - i, i, 1)).collect())
        }
    }

    /// A redistributing load: the same regions take the bitwise path (`Resumed`); other regions copy the planned
    /// pieces (`Remapped`), and a plan that does not cover the block, or another region kind, is refused.
    #[test]
    fn remapped_load_follows_the_plan() {
        use crate::comm::SerialComm;
        let dir = std::env::temp_dir().join(format!("lsckpt-remap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = || {
            let cfg = CheckpointConfig::new(&dir, 9).with_sync(false);
            Checkpointer::with_identity(&mut SerialComm, cfg, 0, 8, 8, vec![]).unwrap()
        };
        let block: Vec<f64> = (0..8).map(|i| i as f64).collect();
        let mut w = open().with_regions(&mut SerialComm, &Order(0)).unwrap();
        let st = vec![("k".to_string(), "v".to_string())];
        w.write_blocks(&mut SerialComm, &block, &st, Some(b"blob"))
            .unwrap();
        let mut out = vec![0.0f64; 8];
        let r = open()
            .with_regions(&mut SerialComm, &Order(0))
            .unwrap()
            .load_blocks_remap(&mut SerialComm, &Order(0), &mut out)
            .unwrap();
        assert!(matches!(r, BlockResume::Resumed { .. }), "{r:?}");
        assert_eq!(out, block);
        let r = open()
            .load_blocks_remap(&mut SerialComm, &Order(1), &mut out)
            .unwrap();
        match r {
            BlockResume::Remapped {
                state,
                app_state,
                from_np,
                ..
            } => {
                assert_eq!(state, st);
                assert_eq!(app_state, b"blob");
                assert_eq!(from_np, 1);
            }
            r => panic!("{r:?}"),
        }
        let rev: Vec<f64> = block.iter().rev().copied().collect();
        assert_eq!(out, rev);
        // a plan with a hole, and another kind
        struct Hole;
        impl RegionMap for Hole {
            fn kind(&self) -> String {
                "order".into()
            }
            fn region(&self) -> Vec<u64> {
                vec![2]
            }
            fn plan(&self, _: &[&[u64]]) -> Result<Vec<Piece>, &'static str> {
                Ok(vec![Piece::new(0, 0, 0, 7)])
            }
        }
        let r = open().load_blocks_remap(&mut SerialComm, &Hole, &mut out);
        assert!(matches!(r, Err(CkptError::InvalidArgument(_))), "{r:?}");
        let r = open().load_blocks_remap(&mut SerialComm, &Contiguous { lo: 0, len: 8 }, &mut out);
        assert!(matches!(r, Err(CkptError::LayoutMismatch)), "{r:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn times_hash_bits() {
        assert_ne!(
            times_hash(&[0.0, 1.0]),
            times_hash(&[0.0, 1.0 + f64::EPSILON])
        );
        assert_ne!(times_hash(&[0.0]), times_hash(&[-0.0]));
        assert_eq!(times_hash(&[0.5, 2.0]), times_hash(&[0.5, 2.0]));
    }
}
