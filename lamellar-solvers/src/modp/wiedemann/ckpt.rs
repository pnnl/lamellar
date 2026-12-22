//! Checkpoint / resume of the Wiedemann sequence: the iterate on the crate's [`Checkpointer`] (`write_blocks` /
//! `load_blocks`), the terms in an append-only, CRC-checked log `seq.bin` (design §8 and the BM design note §7).
//!
//! # What is stored
//!
//! - Every PE: its rows of the iterate `X_step` (canonical residues, `u64` blocks), in the checkpointer's step
//!   directory.
//! - The root: the terms `S_0 ..= S_step` in `dir/seq.bin`, appended at each checkpoint (never rewritten); in the
//!   manifest, the step, the number of log records and a CRC-32C over the records' CRCs.
//! - The identity: `p`, `b_u`, `b_v`, the seed, the sampler version, the projection, the target, `stable_steps`, the
//!   log format, and the operator's [`OperatorIdent`](super::OperatorIdent) (for a
//!   [`RankOperator`](super::RankOperator): the partition-independent [`MatrixId`](crate::modp::cert::MatrixId) of
//!   `A`, the preconditioner, the side and its seed). A resumed run must match all of them, and the iterate must
//!   reproduce the last logged term (`U^T X_step = S_step`) before the run continues. The checkpointer refuses
//!   another PE count or layout (`CkptError::LayoutMismatch`): resume on the same layout.
//!
//! # `seq.bin`
//!
//! ```text
//! header   "LSSEQ001", u64 LE p, b_u, w (columns), CRC-32C (u32 LE) of the bytes before it, 4 zero bytes
//! record   step (u64 LE), b_u * w residues (u64 LE), CRC-32C (u32 LE) of the step and the residues
//! ```
//!
//! At each checkpoint the root appends the records not yet logged and fsyncs (when `cfg.sync`), every PE agrees,
//! and only then is the checkpoint written, whose manifest (published last, by `LATEST`) names the record count. A
//! crash can leave records beyond the manifest's step, or a torn last record: on resume the root reads the first
//! `step + 1` records, checks each index and CRC and the manifest's chained CRC, and **truncates the file to them**.
//! Fewer valid records is a lost or corrupted log: the resume is refused (`CkptError::Format("seq.bin")`) on every
//! PE. A run that starts fresh truncates the log to its header.

use super::{
    MinPolyOrRank, ModpOperator, Outcome, SequenceCursor, Start, WiedemannCounts, WiedemannOpts,
    WiedemannStats, finish, sequence_stats,
};
use crate::checkpoint::{
    BlockResume, CheckpointConfig, CheckpointPolicy, Checkpointer, CkptError, Crc32c,
};
use crate::comm::{Comm, ReduceOp, any_failed};
use crate::modp::ModpError;
use crate::modp::field::{PrimeField, Sampler};
use std::convert::Infallible;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"LSSEQ001";
const HEADER: u64 = 40;

/// The root's append-only sequence log.
pub(crate) struct SeqLog {
    file: File,
    bu: usize,
    w: usize,
    /// records on disk
    logged: u64,
    /// CRC-32C over the records' CRCs (LE), in order
    chain: Crc32c,
    sync: bool,
}

fn header(p: u64, bu: usize, w: usize) -> Vec<u8> {
    let mut h = Vec::with_capacity(HEADER as usize);
    h.extend_from_slice(MAGIC);
    h.extend_from_slice(&p.to_le_bytes());
    h.extend_from_slice(&(bu as u64).to_le_bytes());
    h.extend_from_slice(&(w as u64).to_le_bytes());
    let c = Crc32c::of(&h);
    h.extend_from_slice(&c.to_le_bytes());
    h.extend_from_slice(&[0u8; 4]);
    h
}

impl SeqLog {
    fn record_len(bu: usize, w: usize) -> u64 {
        8 + 8 * (bu * w) as u64 + 4
    }

    /// A fresh log: created, or truncated to its header.
    pub(crate) fn create(
        path: &Path,
        p: u64,
        bu: usize,
        w: usize,
        sync: bool,
    ) -> Result<Self, CkptError> {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)
            .map_err(CkptError::Io)?;
        file.write_all(&header(p, bu, w)).map_err(CkptError::Io)?;
        if sync {
            file.sync_all().map_err(CkptError::Io)?;
        }
        Ok(Self {
            file,
            bu,
            w,
            logged: 0,
            chain: Crc32c::new(),
            sync,
        })
    }

    /// Open an existing log to resume with `records` records (`step + 1`): checks the header, each record's index
    /// and CRC and the chained CRC, truncates the file after the last needed record (dropping later or torn
    /// records), and returns the terms.
    pub(crate) fn resume(
        path: &Path,
        p: u64,
        bu: usize,
        w: usize,
        records: u64,
        chain: u32,
        sync: bool,
    ) -> Result<(Self, Vec<u64>), CkptError> {
        const BAD: CkptError = CkptError::Format("seq.bin");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|_| BAD)?;
        let mut h = vec![0u8; HEADER as usize];
        file.read_exact(&mut h).map_err(|_| BAD)?;
        if h != header(p, bu, w) {
            return Err(BAD);
        }
        let rl = Self::record_len(bu, w) as usize;
        let mut terms = Vec::with_capacity(records as usize * bu * w);
        let mut rec = vec![0u8; rl];
        let mut crc_chain = Crc32c::new();
        for i in 0..records {
            file.read_exact(&mut rec).map_err(|_| BAD)?;
            let (body, tail) = rec.split_at(rl - 4);
            let c = Crc32c::of(body);
            if c.to_le_bytes() != tail[..4] || body[..8] != i.to_le_bytes() {
                return Err(BAD);
            }
            crc_chain.update(&c.to_le_bytes());
            terms.extend(
                body[8..]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|b| u64::from_le_bytes(*b)),
            );
        }
        if crc_chain.value() != chain {
            return Err(BAD);
        }
        let end = HEADER + records * rl as u64;
        file.set_len(end).map_err(CkptError::Io)?;
        if sync {
            file.sync_all().map_err(CkptError::Io)?;
        }
        Ok((
            Self {
                file,
                bu,
                w,
                logged: records,
                chain: crc_chain,
                sync,
            },
            terms,
        ))
    }

    /// Append the terms `logged ..= upto` from `terms` (all terms so far, step-major) and fsync.
    pub(crate) fn append(&mut self, terms: &[u64], upto: u64) -> Result<(), CkptError> {
        let tw = self.bu * self.w;
        let mut buf = Vec::new();
        for i in self.logged..=upto {
            let t = terms
                .get(i as usize * tw..(i as usize + 1) * tw)
                .ok_or(CkptError::InvalidArgument("terms shorter than the step"))?;
            let start = buf.len();
            buf.extend_from_slice(&i.to_le_bytes());
            for v in t {
                buf.extend_from_slice(&v.to_le_bytes());
            }
            let c = Crc32c::of(&buf[start..]);
            buf.extend_from_slice(&c.to_le_bytes());
            self.chain.update(&c.to_le_bytes());
        }
        let at = HEADER + self.logged * Self::record_len(self.bu, self.w);
        self.file.seek(SeekFrom::Start(at)).map_err(CkptError::Io)?;
        self.file.write_all(&buf).map_err(CkptError::Io)?;
        if self.sync {
            self.file.sync_all().map_err(CkptError::Io)?;
        }
        self.logged = upto + 1;
        Ok(())
    }

    pub(crate) fn chain(&self) -> u32 {
        self.chain.value()
    }
}

/// The checkpoint state of one Wiedemann run (see the module documentation of `wiedemann::ckpt`: iterate blocks on
/// the checkpointer, terms in the `seq.bin` log).
pub struct WiedemannCheckpoint {
    ck: Checkpointer,
    policy: CheckpointPolicy,
    log_path: PathBuf,
    sync: bool,
}

impl WiedemannCheckpoint {
    /// **Collective.** A checkpointer for `op` and `opts` in `cfg.dir`, writing when `policy` says so. The operator's
    /// identity is computed ([`ModpOperator::ident`]; for a [`RankOperator`](super::RankOperator) the
    /// partition-independent [`MatrixId`](crate::modp::cert::MatrixId) of `A`, its preconditioner, side and
    /// preconditioner seed) and recorded. An operator without one is refused with
    /// `Unsupported("operator identity")` on every PE (every PE has the same operator type, and the default `ident`
    /// makes no collective call). All PEs or none.
    pub fn new<F: PrimeField, Op: ModpOperator<F>, C: Comm + ?Sized>(
        comm: &mut C,
        cfg: CheckpointConfig,
        policy: CheckpointPolicy,
        op: &Op,
        opts: &WiedemannOpts,
    ) -> Result<Self, ModpError<Infallible>> {
        let ident = {
            let mut c: &mut C = comm;
            op.ident(&mut c)?
        };
        let Some(ident) = ident else {
            return Err(ModpError::Unsupported("operator identity"));
        };
        let w = opts.block_right as u64;
        let lr = op.local_range();
        let n = op.global_len();
        let hex: String = ident
            .matrix
            .digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let id = vec![
            ("modp_p".to_string(), op.field().modulus().to_string()),
            ("modp_b_u".to_string(), opts.block_left.to_string()),
            ("modp_b_v".to_string(), opts.block_right.to_string()),
            ("modp_seed".to_string(), opts.seed.to_string()),
            ("modp_sampler".to_string(), Sampler::VERSION.to_string()),
            (
                "modp_projection".to_string(),
                format!("{:?}", opts.projection),
            ),
            ("modp_target".to_string(), format!("{:?}", opts.target)),
            (
                "modp_stable_steps".to_string(),
                opts.stable_steps.to_string(),
            ),
            ("modp_seqlog".to_string(), "v1".to_string()),
            ("modp_matrix".to_string(), hex),
            (
                "modp_matrix_shape".to_string(),
                format!(
                    "{}x{} nnz {}",
                    ident.matrix.nrows, ident.matrix.ncols, ident.matrix.nnz
                ),
            ),
            ("modp_operator".to_string(), ident.params.clone()),
        ];
        let lo = lr.start.saturating_mul(w);
        let len = ((lr.end.saturating_sub(lr.start)) * w) as usize;
        let log_path = cfg.dir.join("seq.bin");
        let sync = cfg.sync;
        let ck = Checkpointer::with_identity(comm, cfg, lo, len, n.saturating_mul(w), id)?;
        Ok(Self {
            ck,
            policy,
            log_path,
            sync,
        })
    }

    /// The underlying checkpointer.
    pub fn checkpointer(&self) -> &Checkpointer {
        &self.ck
    }

    /// The sequence log's path (`dir/seq.bin`, written by the root).
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }
}

fn state_value<T: std::str::FromStr>(state: &[(String, String)], key: &str) -> Option<T> {
    state
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| v.parse::<T>().ok())
}

/// The log opened by the root and the resume point (`(step, applies, terms)`, terms on the root only).
type Opened = (
    Result<Option<SeqLog>, CkptError>,
    Option<(u64, u64, Vec<u64>)>,
);

/// **Collective.** [`super::block_wiedemann`] with library-managed checkpoints: resumes from the latest checkpoint
/// in `ck` if there is one (after checking `U^T X_step = S_step`), writes checkpoints when the policy says so, and
/// returns the result on every PE, with `resumed` set if the run resumed. The counts continue exactly: a resumed
/// run reports those of an uninterrupted run. All PEs or none.
pub fn block_wiedemann_checkpointed<F, Op, C>(
    op: &mut Op,
    comm: &mut C,
    opts: &WiedemannOpts,
    ck: &mut WiedemannCheckpoint,
) -> Result<Outcome<MinPolyOrRank, WiedemannStats>, ModpError<Op::Error>>
where
    F: PrimeField,
    Op: ModpOperator<F>,
    C: Comm,
{
    let f = *op.field();
    let p = f.modulus();
    let (bu, w) = (opts.block_left, opts.block_right);
    let root = comm.rank() == 0;
    let lr = op.local_range();
    // saturating: an inverted range is reported by the agreed check in sequence_stats, not by a panic on one PE
    let nloc = lr.end.saturating_sub(lr.start) as usize;
    let mut buf = vec![0u64; nloc * w];
    let loaded = ck.ck.load_blocks::<u64, C>(comm, &mut buf)?;
    // the root opens the log: resume (read, check, truncate) or fresh (truncate to the header); agreed
    let (log, start): Opened = match &loaded {
        BlockResume::Resumed { state, .. } => {
            let step = state_value::<u64>(state, "modp_step");
            let recs = state_value::<u64>(state, "modp_seq_len");
            let chain = state_value::<u32>(state, "modp_seq_crc");
            // the applications so far (a full run from step 0 applies once per step after the first)
            let applies = state_value::<u64>(state, "modp_applies");
            match (step, recs, chain) {
                (Some(s), Some(r), Some(c)) if r == s + 1 => {
                    let a = applies.unwrap_or(s);
                    if root {
                        match SeqLog::resume(&ck.log_path, p, bu, w, r, c, ck.sync) {
                            Ok((l, t)) => (Ok(Some(l)), Some((s, a, t))),
                            Err(e) => (Err(e), None),
                        }
                    } else {
                        (Ok(None), Some((s, a, Vec::new())))
                    }
                }
                _ => (Err(CkptError::Format("modp checkpoint state")), None),
            }
        }
        BlockResume::Fresh | BlockResume::NoValid { .. } => {
            if root {
                (
                    SeqLog::create(&ck.log_path, p, bu, w, ck.sync).map(Some),
                    None,
                )
            } else {
                (Ok(None), None)
            }
        }
        // load_blocks never remaps (only load_blocks_remap does)
        BlockResume::Remapped { .. } => (Err(CkptError::Format("unexpected remapped load")), None),
    };
    let any = any_failed(comm, log.is_err())?;
    let mut log = log?;
    if any {
        return Err(ModpError::Remote);
    }
    let start = start.map(|(s, applies, terms)| {
        Start::new(
            SequenceCursor::new(s + 1, buf, terms),
            WiedemannCounts {
                steps: s + 1,
                applies,
                early: false,
            },
        )
    });
    let resumed = start.is_some();
    let mut stats = WiedemannStats::default();
    let ckr = &mut ck.ck;
    let policy = ck.policy;
    let seq = sequence_stats(
        op,
        comm,
        opts,
        0..w,
        start,
        |_, comm, st| {
            if !ckr.due(comm, &policy)? {
                return Ok(());
            }
            // the log first (root), agreed, then the checkpoint whose manifest names the records
            let r = match (log.as_mut(), st.terms) {
                (Some(l), Some(t)) => l.append(t, st.step),
                _ => Ok(()),
            };
            let any = any_failed(comm, r.is_err())?;
            r?;
            if any {
                return Err(Box::new(CkptError::Remote));
            }
            // every PE writes the root's chained CRC into the manifest
            let mut c = [log.as_ref().map_or(0, |l| u64::from(l.chain()))];
            comm.allreduce_u64(&mut c, ReduceOp::Sum)?;
            let x = st.iterate();
            let state = vec![
                ("modp_step".to_string(), st.step.to_string()),
                ("modp_seq_len".to_string(), (st.step + 1).to_string()),
                ("modp_seq_crc".to_string(), c[0].to_string()),
                ("modp_applies".to_string(), st.counts().applies.to_string()),
            ];
            ckr.write_blocks(comm, &x, &state, None)?;
            Ok(())
        },
        &mut stats,
    )?;
    let r = finish(&f, comm, opts, seq, &mut stats)?;
    Ok(Outcome::new(r, stats, resumed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comm::SerialComm;
    use crate::modp::ModpFailure;
    use crate::modp::field::Mont64;
    use crate::modp::wiedemann::{
        BmMethod, Preconditioner, RankOperator, RankOperatorOpts, Target, block_wiedemann,
    };
    use crate::sparse::CsrMatrix;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lsseq-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn log_round_trip_torn_tail_and_corruption() {
        let d = dir("log");
        let path = d.join("seq.bin");
        let (p, bu, w) = (97u64, 2usize, 3usize);
        let terms: Vec<u64> = (0..10 * bu * w).map(|i| i as u64 % p).collect();
        let mut l = SeqLog::create(&path, p, bu, w, false).unwrap();
        l.append(&terms, 3).unwrap();
        let c4 = l.chain();
        l.append(&terms, 6).unwrap();
        let c7 = l.chain();
        drop(l);
        let (l, t) = SeqLog::resume(&path, p, bu, w, 7, c7, false).unwrap();
        assert_eq!(t, terms[..7 * bu * w]);
        drop(l);
        // records beyond the manifest (a crash after the append, before LATEST) are dropped
        let (l, t) = SeqLog::resume(&path, p, bu, w, 4, c4, false).unwrap();
        assert_eq!(t, terms[..4 * bu * w]);
        let rl = SeqLog::record_len(bu, w);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), HEADER + 4 * rl);
        drop(l);
        // a torn tail: part of a record after 4 good ones
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&[1, 2, 3, 4, 5]).unwrap();
        }
        let (mut l, t) = SeqLog::resume(&path, p, bu, w, 4, c4, false).unwrap();
        assert_eq!(t, terms[..4 * bu * w]);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), HEADER + 4 * rl);
        // appending continues after the truncation, with the same chain
        l.append(&terms, 6).unwrap();
        assert_eq!(l.chain(), c7);
        drop(l);
        // too few records, a wrong chain, another header, a flipped byte: refused
        assert!(SeqLog::resume(&path, p, bu, w, 8, c7, false).is_err());
        assert!(SeqLog::resume(&path, p, bu, w, 7, c7 ^ 1, false).is_err());
        assert!(SeqLog::resume(&path, p + 2, bu, w, 7, c7, false).is_err());
        let mut b = std::fs::read(&path).unwrap();
        b[(HEADER + rl + 12) as usize] ^= 0x40;
        std::fs::write(&path, &b).unwrap();
        assert!(matches!(
            SeqLog::resume(&path, p, bu, w, 7, c7, false),
            Err(CkptError::Format("seq.bin"))
        ));
        // a missing log
        std::fs::remove_file(&path).unwrap();
        assert!(SeqLog::resume(&path, p, bu, w, 1, 0, false).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn matrix() -> CsrMatrix<i32> {
        let (m, n) = (23usize, 30usize);
        let mut d = vec![vec![0i64; n]; m];
        let mut s = 0x9e37_79b9u64;
        for (i, row) in d.iter_mut().enumerate().take(17) {
            for _ in 0..4 {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                row[(s >> 33) as usize % n] = ((s >> 20) % 7) as i64 - 3;
            }
            row[i] = 1;
        }
        // rows 17.. are combinations of earlier rows: rank 17
        for i in 17..m {
            let (a, b) = (d[i - 17].clone(), d[i - 16].clone());
            for j in 0..n {
                d[i][j] = a[j] - 2 * b[j];
            }
        }
        CsrMatrix::from_dense(&d, n).to_small::<i32>().unwrap()
    }

    #[test]
    fn resume_from_the_log_and_refusals() {
        let f = Mont64::new(4_611_686_018_427_387_847).unwrap();
        let a = matrix();
        let mk = || {
            RankOperator::serial(
                a.clone(),
                f,
                RankOperatorOpts::default()
                    .with_precond(Preconditioner::Diagonal)
                    .with_precond_seed(5)
                    .with_width(3)
                    .with_par(false),
            )
            .unwrap()
        };
        let opts = WiedemannOpts::new(Target::Rank)
            .with_blocks(3, 3)
            .with_seed(2)
            .with_bm(BmMethod::DivideAndConquer { ntt_from: 0 });
        let full = block_wiedemann(&mut mk(), &mut SerialComm, &opts).unwrap();
        let (full, full_counts) = (full.result, full.stats.counts);
        assert!(matches!(full, MinPolyOrRank::Rank { .. }));
        let d = dir("resume");
        let cfg = || CheckpointConfig::new(d.clone(), 0x5eb).with_sync(false);
        let pol = CheckpointPolicy::every_steps(4);
        let run = |max: Option<u64>| {
            let mut op = mk();
            let mut ck = WiedemannCheckpoint::new(&mut SerialComm, cfg(), pol, &op, &opts).unwrap();
            let mut o = opts.clone();
            o.max_steps = max;
            block_wiedemann_checkpointed(&mut op, &mut SerialComm, &o, &mut ck)
        };
        // interrupted, then resumed (twice: a resume of a resume), equal to the uninterrupted run
        assert!(matches!(
            run(Some(9)),
            Err(ModpError::Method(ModpFailure::NotConverged { .. }))
        ));
        assert!(matches!(
            run(Some(15)),
            Err(ModpError::Method(ModpFailure::NotConverged { .. }))
        ));
        let log = d.join("seq.bin");
        // a torn tail and records beyond the manifest are dropped on resume
        {
            let mut fl = OpenOptions::new().append(true).open(&log).unwrap();
            fl.write_all(&[7u8; 50]).unwrap();
        }
        let out = run(None).unwrap();
        assert!(out.resumed);
        assert_eq!(out.result, full);
        // the counts continue exactly across two resumes
        assert_eq!(out.stats.counts, full_counts);
        let _ = std::fs::remove_dir_all(&d);
        let d2 = dir("corrupt");
        let cfg2 = CheckpointConfig::new(d2.clone(), 0x5eb).with_sync(false);
        let mut op = mk();
        let mut ck =
            WiedemannCheckpoint::new(&mut SerialComm, cfg2.clone(), pol, &op, &opts).unwrap();
        let mut o = opts.clone();
        o.max_steps = Some(10);
        assert!(block_wiedemann_checkpointed(&mut op, &mut SerialComm, &o, &mut ck).is_err());
        let lp = ck.log_path().to_path_buf();
        let mut b = std::fs::read(&lp).unwrap();
        let k = b.len() - 30;
        b[k] ^= 1;
        std::fs::write(&lp, &b).unwrap();
        let mut op = mk();
        let mut ck =
            WiedemannCheckpoint::new(&mut SerialComm, cfg2.clone(), pol, &op, &opts).unwrap();
        assert!(matches!(
            block_wiedemann_checkpointed(&mut op, &mut SerialComm, &opts, &mut ck),
            Err(ModpError::Checkpoint(CkptError::Format("seq.bin")))
        ));
        // another matrix (same shape) is refused by the identity
        let mut a2 = a.clone();
        a2.vals[0] += 1;
        let mut op2 = RankOperator::serial(
            a2,
            f,
            RankOperatorOpts::default()
                .with_precond(Preconditioner::Diagonal)
                .with_precond_seed(5)
                .with_width(3)
                .with_par(false),
        )
        .unwrap();
        if let Ok(mut ck) = WiedemannCheckpoint::new(&mut SerialComm, cfg2, pol, &op2, &opts) {
            assert!(
                block_wiedemann_checkpointed(&mut op2, &mut SerialComm, &opts, &mut ck).is_err()
            );
        }
        let _ = std::fs::remove_dir_all(&d2);
    }
}
