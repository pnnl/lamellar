//! The checkpoint protocol (serial): round trip, kill/resume of a Krylov run bitwise, every refusal (ident, layout,
//! options, times, format, checksums, element type), "kills" at every rename point in both slot modes (the
//! `CrashPoint` hook leaves the files as a crash there would), stale-file cleanup, and the generic `write_blocks`.

mod common;
use common::*;
use lamellar_solvers::c64;
use lamellar_solvers::checkpoint::*;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::krylov::*;
use std::path::PathBuf;

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lsckpt-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn cfg(d: &PathBuf, slots: Slots) -> CheckpointConfig {
    CheckpointConfig::new(d, 42)
        .with_slots(slots)
        .with_sync(false)
}

const TIMES: [f64; 6] = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0];

fn opts() -> KrylovOpts {
    KrylovOpts::new(8, 1e-10)
}

/// A full run writing a checkpoint after every step with blob = number of outputs so far; returns the outputs.
fn full_run(dir: Option<&PathBuf>, slots: Slots) -> Vec<(u64, Vec<(u64, u64)>)> {
    let n = 50;
    let mut psi = unit(n, 10);
    let mut ck = dir.map(|d| {
        Checkpointer::new(
            &mut SerialComm,
            cfg(d, slots),
            0,
            n,
            n as u64,
            &opts(),
            &TIMES,
        )
        .unwrap()
    });
    let mut outs = Vec::new();
    let outs_cell = std::cell::RefCell::new(&mut outs);
    let _ = Evolver::new(opts())
        .unwrap()
        .evolve_resumable(
            &mut Chain { n, j: 1.0, mu: 0.0 },
            &mut SerialComm,
            &mut psi,
            &TIMES,
            None,
            |_, _, t, x| {
                outs_cell.borrow_mut().push((t.to_bits(), bits(x)));
                Ok(())
            },
            |_, c, s| {
                if let Some(ck) = ck.as_mut() {
                    let blob = (outs_cell.borrow().len() as u64).to_le_bytes();
                    ck.write(c, &s, Some(&blob))?;
                }
                Ok(())
            },
        )
        .unwrap();
    outs
}

/// Outputs as (index, bit patterns of the state).
type Outs = Vec<(u64, Vec<(u64, u64)>)>;

/// Resume from the directory and finish; returns (resumed?, outputs after the cursor, blob count).
fn resume(dir: &PathBuf, slots: Slots) -> (Resume, Outs) {
    let n = 50;
    let mut ck = Checkpointer::new(
        &mut SerialComm,
        cfg(dir, slots),
        0,
        n,
        n as u64,
        &opts(),
        &TIMES,
    )
    .unwrap();
    let mut psi = unit(n, 10);
    let res = ck.load(&mut SerialComm, &mut psi).unwrap();
    let start = match &res {
        Resume::Resumed { start, .. } => Some(start.clone()),
        _ => {
            psi = unit(n, 10);
            None
        }
    };
    let mut outs = Vec::new();
    let _ = Evolver::new(opts())
        .unwrap()
        .evolve_resumable(
            &mut Chain { n, j: 1.0, mu: 0.0 },
            &mut SerialComm,
            &mut psi,
            &TIMES,
            start,
            |_, _, t, x| {
                outs.push((t.to_bits(), bits(x)));
                Ok(())
            },
            |_, _, _| Ok(()),
        )
        .unwrap();
    (res, outs)
}

#[test]
fn kill_and_resume_bitwise() {
    let reference = full_run(None, Slots::Two);
    for slots in [Slots::Two, Slots::One] {
        let d = tmpdir(&format!("resume-{slots:?}"));
        let all = full_run(Some(&d), slots);
        assert_eq!(all, reference);
        // the last checkpoint is after the last step: resuming finishes with no more outputs
        let (res, more) = resume(&d, slots);
        let Resume::Resumed {
            app_state, step, ..
        } = res
        else {
            panic!("{res:?}")
        };
        assert!(step >= 1);
        assert_eq!(
            u64::from_le_bytes(app_state.try_into().unwrap()) as usize,
            reference.len()
        );
        assert!(more.is_empty());
        // exactly one step directory remains
        let steps: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("step-"))
            .collect();
        assert_eq!(steps.len(), 1, "{steps:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// Write checkpoints at steps 1..=k of a run, the k-th with a crash point; then load and continue.
fn crash_case(slots: Slots, at: CrashPoint) -> (Resume, bool) {
    let d = tmpdir(&format!("crash-{slots:?}-{at:?}"));
    let reference = full_run(None, slots);
    let n = 50;
    let mut ck = Checkpointer::new(
        &mut SerialComm,
        cfg(&d, slots),
        0,
        n,
        n as u64,
        &opts(),
        &TIMES,
    )
    .unwrap();
    let mut ck_crash = None;
    let mut psi = unit(n, 10);
    let mut step = 0;
    let mut nout = 0usize;
    let r = Evolver::new(opts()).unwrap().evolve_resumable(
        &mut Chain { n, j: 1.0, mu: 0.0 },
        &mut SerialComm,
        &mut psi,
        &TIMES,
        None,
        |_, _, _, _| {
            nout += 1;
            Ok(())
        },
        |_, c, s| {
            step += 1;
            if step < 2 {
                ck.write(c, &s, Some(&[1u8]))?;
            } else {
                // the second checkpoint crashes
                let mut k2 = Checkpointer::new(
                    c,
                    cfg(&d, slots).with_crash_point(at),
                    0,
                    n,
                    n as u64,
                    &opts(),
                    &TIMES,
                )?;
                let r = k2.write(c, &s, Some(&[2u8]));
                ck_crash = Some(r.is_err());
                return Err(Box::new(std::io::Error::other("killed")));
            }
            Ok(())
        },
    );
    assert!(r.is_err());
    assert_eq!(ck_crash, Some(true), "the crash point fired");
    // resume and finish: outputs after the resume point equal the uninterrupted run's
    let (res, more) = resume(&d, slots);
    let tail_ok =
        reference.ends_with(&more) && (matches!(res, Resume::Resumed { .. }) || more == reference);
    let _ = std::fs::remove_dir_all(&d);
    (res, tail_ok)
}

#[test]
fn crash_points_two_slots_always_leave_a_checkpoint() {
    for at in [
        CrashPoint::AfterBlocks,
        CrashPoint::AfterDirRename,
        CrashPoint::AfterLatestTmp,
        CrashPoint::AfterLatestRename,
    ] {
        let (res, ok) = crash_case(Slots::Two, at);
        let Resume::Resumed { app_state, .. } = &res else {
            panic!("{at:?}: {res:?}")
        };
        // before LATEST is renamed the old checkpoint (blob 1) is current; after, the new one (blob 2)
        let want = if at == CrashPoint::AfterLatestRename {
            2
        } else {
            1
        };
        assert_eq!(app_state, &vec![want], "{at:?}");
        assert!(ok, "{at:?}: bitwise continuation");
    }
}

#[test]
fn crash_points_one_slot() {
    for at in [
        CrashPoint::OneAfterLatestRemoved,
        CrashPoint::OneAfterOldRemoved,
        CrashPoint::AfterBlocks,
        CrashPoint::AfterDirRename,
        CrashPoint::AfterLatestTmp,
    ] {
        let (res, ok) = crash_case(Slots::One, at);
        assert!(
            matches!(res, Resume::NoValid { .. })
                || (at == CrashPoint::OneAfterOldRemoved && matches!(res, Resume::Fresh)),
            "{at:?}: {res:?}"
        );
        assert!(ok, "{at:?}: restart from t = 0 reproduces the run");
    }
    let (res, ok) = crash_case(Slots::One, CrashPoint::AfterLatestRename);
    assert!(matches!(res, Resume::Resumed { ref app_state, .. } if app_state == &vec![2u8]));
    assert!(ok);
}

/// A crash at every point of a write, then a resumed run that writes again (the case the resume helper above does
/// not reach: it continues without checkpoints). The resumed write must succeed, must not reuse the crashed write's
/// number (a crash between the two renames leaves `step-N` without `LATEST`; another client may still resolve
/// `.step-N.tmp` to the removed directory), and must be what the next load returns.
#[test]
fn resumed_run_writes_after_every_crash_point() {
    let points = |slots| match slots {
        Slots::Two => vec![
            CrashPoint::AfterBlocks,
            CrashPoint::AfterDirRename,
            CrashPoint::AfterLatestTmp,
            CrashPoint::AfterLatestRename,
        ],
        Slots::One => vec![
            CrashPoint::OneAfterLatestRemoved,
            CrashPoint::OneAfterOldRemoved,
            CrashPoint::AfterBlocks,
            CrashPoint::AfterDirRename,
            CrashPoint::AfterLatestTmp,
            CrashPoint::AfterLatestRename,
        ],
    };
    for slots in [Slots::Two, Slots::One] {
        for at in points(slots) {
            let d = tmpdir(&format!("rewrite-{slots:?}-{at:?}"));
            let mk = |c: CheckpointConfig| {
                Checkpointer::with_identity(&mut SerialComm, c, 0, 4, 4, Vec::new()).unwrap()
            };
            let mut out = [0u64; 4];
            mk(cfg(&d, slots))
                .write_blocks(&mut SerialComm, &[1u64; 4], &[], None)
                .unwrap();
            let mut k = mk(cfg(&d, slots).with_crash_point(at));
            let crashed = k.next_step();
            assert!(matches!(
                k.write_blocks(&mut SerialComm, &[2u64; 4], &[], None),
                Err(CkptError::InjectedCrash)
            ));
            let mut k = mk(cfg(&d, slots));
            k.load_blocks(&mut SerialComm, &mut out).unwrap();
            // (Slots::One may legitimately find nothing and start again from 1)
            if slots == Slots::Two {
                assert!(
                    k.next_step() > crashed,
                    "{slots:?} {at:?}: resumed write reuses {crashed}"
                );
            }
            k.write_blocks(&mut SerialComm, &[3u64; 4], &[], None)
                .unwrap_or_else(|e| panic!("{slots:?} {at:?}: resumed write: {e}"));
            let r = mk(cfg(&d, slots))
                .load_blocks(&mut SerialComm, &mut out)
                .unwrap();
            assert!(matches!(r, BlockResume::Resumed { .. }), "{slots:?} {at:?}");
            assert_eq!(out, [3u64; 4], "{slots:?} {at:?}");
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}

#[test]
fn stale_tmp_is_cleaned_and_numbering_continues() {
    let d = tmpdir("stale");
    std::fs::create_dir_all(d.join(".step-000007.tmp")).unwrap();
    std::fs::write(d.join("LATEST.tmp"), "junk").unwrap();
    let all = full_run(Some(&d), Slots::Two);
    assert!(!all.is_empty());
    let names: Vec<_> = std::fs::read_dir(&d)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n.ends_with(".tmp")), "{names:?}");
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("step-0000") && n.as_str() > "step-000007"),
        "{names:?}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn refusals() {
    let d = tmpdir("refuse");
    full_run(Some(&d), Slots::Two);
    let n = 50usize;
    let load = |c: CheckpointConfig, lo: u64, len: usize, ng: u64, o: KrylovOpts, t: &[f64]| {
        let mut ck = Checkpointer::new(&mut SerialComm, c, lo, len, ng, &o, t).unwrap();
        let mut psi = vec![c64::new(0.0, 0.0); len];
        ck.load(&mut SerialComm, &mut psi)
    };
    let c = || cfg(&d, Slots::Two);
    assert!(matches!(
        load(
            CheckpointConfig::new(&d, 43).with_sync(false),
            0,
            n,
            n as u64,
            opts(),
            &TIMES
        ),
        Err(CkptError::OtherProblem)
    ));
    assert!(matches!(
        load(c(), 0, n + 1, n as u64 + 1, opts(), &TIMES),
        Err(CkptError::LayoutMismatch)
    ));
    assert!(matches!(
        load(c(), 0, n, n as u64, KrylovOpts::new(9, 1e-10), &TIMES),
        Err(CkptError::OptsMismatch)
    ));
    assert!(matches!(
        load(
            c(),
            0,
            n,
            n as u64,
            opts().with_reorth(Reorth::Adaptive { eta: 0.7 }),
            &TIMES
        ),
        Err(CkptError::OptsMismatch)
    ));
    assert!(matches!(
        load(c(), 0, n, n as u64, opts(), &[0.0, 1.0, 2.0, 3.0, 4.0, 5.5]),
        Err(CkptError::TimesMismatch)
    ));
    // `par` does not change results and is not checked
    assert!(matches!(
        load(c(), 0, n, n as u64, opts().with_par(false), &TIMES),
        Ok(Resume::Resumed { .. })
    ));
    // corrupt the PE block, the manifest, the blob
    let latest = std::fs::read_to_string(d.join("LATEST")).unwrap();
    let sd = d.join(latest.trim());
    let pe = sd.join("pe00000.bin");
    let mut b = std::fs::read(&pe).unwrap();
    b[100] ^= 1;
    std::fs::write(&pe, &b).unwrap();
    assert!(matches!(
        load(c(), 0, n, n as u64, opts(), &TIMES),
        Err(CkptError::Checksum)
    ));
    b[100] ^= 1;
    std::fs::write(&pe, &b[..b.len() - 1]).unwrap();
    assert!(matches!(
        load(c(), 0, n, n as u64, opts(), &TIMES),
        Err(CkptError::Checksum)
    ));
    std::fs::write(&pe, &b).unwrap();
    let app = sd.join("app.bin");
    let a = std::fs::read(&app).unwrap();
    std::fs::write(&app, [&a[..], &[0]].concat()).unwrap();
    assert!(matches!(
        load(c(), 0, n, n as u64, opts(), &TIMES),
        Err(CkptError::Checksum)
    ));
    std::fs::write(&app, &a).unwrap();
    let man = sd.join("manifest");
    let m = std::fs::read_to_string(&man).unwrap();
    std::fs::write(&man, m.replace("builds = ", "builds = 1")).unwrap();
    assert!(matches!(
        load(c(), 0, n, n as u64, opts(), &TIMES),
        Err(CkptError::Checksum)
    ));
    // without the checksum line
    std::fs::write(
        &man,
        m.lines()
            .filter(|l| !l.starts_with("crc32c"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let r = load(c(), 0, n, n as u64, opts(), &TIMES);
    assert!(matches!(r, Err(CkptError::Format(_))), "{r:?}");
    // an unknown format with a valid checksum
    let body: String = m
        .lines()
        .filter(|l| !l.starts_with("crc32c"))
        .map(|l| format!("{l}\n"))
        .collect();
    let body = body.replace("lamellar-solvers-ckpt-1", "lamellar-solvers-ckpt-9");
    std::fs::write(
        &man,
        format!("{body}crc32c = {:08x}\n", Crc32c::of(body.as_bytes())),
    )
    .unwrap();
    assert!(matches!(
        load(c(), 0, n, n as u64, opts(), &TIMES),
        Err(CkptError::Format(_))
    ));
    std::fs::write(&man, &m).unwrap();
    assert!(matches!(
        load(c(), 0, n, n as u64, opts(), &TIMES),
        Ok(Resume::Resumed { .. })
    ));
    // wrong psi length at load: an argument error
    let mut ck = Checkpointer::new(&mut SerialComm, c(), 0, n, n as u64, &opts(), &TIMES).unwrap();
    assert!(matches!(
        ck.load(&mut SerialComm, &mut [c64::new(0.0, 0.0); 3]),
        Err(CkptError::InvalidArgument(_))
    ));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn generic_blocks_u64_keep_one() {
    let d = tmpdir("blocks");
    let id = vec![("field".to_string(), "p=2305843009213693951".to_string())];
    let mut ck =
        Checkpointer::with_identity(&mut SerialComm, cfg(&d, Slots::One), 0, 5, 5, id.clone())
            .unwrap();
    let mut out = [0u64; 5];
    assert_eq!(
        ck.load_blocks(&mut SerialComm, &mut out).unwrap(),
        BlockResume::Fresh
    );
    let data = [1u64, u64::MAX, 3, 4, 5];
    let state = vec![("iteration".to_string(), "17".to_string())];
    ck.write_blocks(&mut SerialComm, &data, &state, Some(b"blob"))
        .unwrap();
    ck.write_blocks(&mut SerialComm, &data, &state, Some(b"blob2"))
        .unwrap();
    let mut ck2 =
        Checkpointer::with_identity(&mut SerialComm, cfg(&d, Slots::One), 0, 5, 5, id.clone())
            .unwrap();
    match ck2.load_blocks(&mut SerialComm, &mut out).unwrap() {
        BlockResume::Resumed {
            state: s,
            app_state,
            step,
        } => {
            assert_eq!(s, state);
            assert_eq!(app_state, b"blob2");
            assert_eq!(step, 2);
        }
        r => panic!("{r:?}"),
    }
    assert_eq!(out, data);
    // another element type is refused
    let mut f = [0.0f64; 5];
    assert!(matches!(
        ck2.load_blocks(&mut SerialComm, &mut f),
        Err(CkptError::Format(_))
    ));
    // another identity is refused
    let mut ck3 = Checkpointer::with_identity(
        &mut SerialComm,
        cfg(&d, Slots::One),
        0,
        5,
        5,
        vec![("field".into(), "p=7".into())],
    )
    .unwrap();
    assert!(matches!(
        ck3.load_blocks(&mut SerialComm, &mut out),
        Err(CkptError::OptsMismatch)
    ));
    // reserved or malformed keys are refused before any file operation
    assert!(matches!(
        ck2.write_blocks(&mut SerialComm, &data, &[("step".into(), "1".into())], None),
        Err(CkptError::InvalidArgument(_))
    ));
    assert!(matches!(
        ck2.write_blocks(&mut SerialComm, &data, &[("a".into(), "x\ny".into())], None),
        Err(CkptError::InvalidArgument(_))
    ));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn due_policy() {
    let d = tmpdir("due");
    let mut ck = Checkpointer::new(
        &mut SerialComm,
        cfg(&d, Slots::Two),
        0,
        1,
        1,
        &opts(),
        &TIMES,
    )
    .unwrap();
    let p = CheckpointPolicy::every_steps(3);
    let v: Vec<bool> = (0..6)
        .map(|_| ck.due(&mut SerialComm, &p).unwrap())
        .collect();
    assert_eq!(v, [false, false, true, false, false, true]);
    assert!(
        ck.due(&mut SerialComm, &CheckpointPolicy::every_seconds(0.0))
            .unwrap()
    );
    assert!(
        !ck.due(&mut SerialComm, &CheckpointPolicy::every_seconds(1e9))
            .unwrap()
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// A block of a globally numbered vector that is its own region map (the role a grid layout plays).
struct Mapped {
    lo: u64,
    len: u64,
    n: u64,
}

impl lamellar_solvers::layout::DistOperator for Mapped {
    fn global_len(&self) -> u64 {
        self.n
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        self.lo..self.lo + self.len
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        vec![("map_n".into(), self.n.to_string())]
    }
}

impl RegionMap for Mapped {
    fn kind(&self) -> String {
        "mapped".into()
    }
    fn region(&self) -> Vec<u64> {
        vec![self.lo, self.len]
    }
    fn plan(&self, old: &[&[u64]]) -> Result<Vec<Piece>, &'static str> {
        Contiguous {
            lo: self.lo,
            len: self.len,
        }
        .plan(old)
    }
}

/// A serial communicator that counts its collective calls.
#[derive(Default)]
struct Counting(usize);

impl lamellar_solvers::comm::Comm for Counting {
    fn rank(&self) -> usize {
        0
    }
    fn size(&self) -> usize {
        1
    }
    fn allreduce_sum(&mut self, buf: &mut [f64]) -> Result<(), lamellar_solvers::comm::CommError> {
        self.0 += 1;
        SerialComm.allreduce_sum(buf)
    }
    fn barrier(&mut self) -> Result<(), lamellar_solvers::comm::CommError> {
        self.0 += 1;
        Ok(())
    }
    fn allreduce_u64(
        &mut self,
        buf: &mut [u64],
        op: lamellar_solvers::comm::ReduceOp,
    ) -> Result<(), lamellar_solvers::comm::CommError> {
        self.0 += 1;
        SerialComm.allreduce_u64(buf, op)
    }
}

/// `for_region_map` records the map's regions in one construction: fewer collectives than `for_operator` followed by
/// `with_regions` (exactly the default regions' gather fewer), the same manifest, and a redistributing load of it.
#[test]
fn for_region_map_folds_the_region_gathers() {
    let op = Mapped {
        lo: 0,
        len: 12,
        n: 12,
    };
    let block: Vec<f64> = (0..12).map(|i| f64::from(i) * 0.5).collect();
    let (d1, d2) = (tmpdir("frm-two"), tmpdir("frm-one"));
    let mut c = Counting::default();
    let mut two =
        Checkpointer::for_operator(&mut c, cfg(&d1, Slots::One), &op, &opts(), &TIMES).unwrap();
    let n_for_operator = c.0;
    two = two.with_regions(&mut c, &op).unwrap();
    let n_two = c.0;
    let mut c = Counting::default();
    let mut one =
        Checkpointer::for_region_map(&mut c, cfg(&d2, Slots::One), &op, &opts(), &TIMES).unwrap();
    let n_one = c.0;
    assert_eq!(n_one, n_for_operator, "for_region_map gathers once");
    assert!(n_one < n_two, "{n_one} collectives, {n_two} before");
    two.write_blocks(&mut SerialComm, &block, &[], None)
        .unwrap();
    one.write_blocks(&mut SerialComm, &block, &[], None)
        .unwrap();
    let manifest = |d: &PathBuf| {
        let step = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.join("manifest").is_file())
            .unwrap();
        std::fs::read_to_string(step.join("manifest")).unwrap()
    };
    assert_eq!(manifest(&d1), manifest(&d2));
    let mut back = vec![0.0f64; 12];
    let got =
        Checkpointer::for_region_map(&mut SerialComm, cfg(&d2, Slots::One), &op, &opts(), &TIMES)
            .unwrap()
            .load_blocks_remap(&mut SerialComm, &op, &mut back)
            .unwrap();
    assert!(matches!(got, BlockResume::Resumed { .. }), "{got:?}");
    assert_eq!(bits_f64(&back), bits_f64(&block));
    let _ = std::fs::remove_dir_all(&d1);
    let _ = std::fs::remove_dir_all(&d2);
}

fn bits_f64(x: &[f64]) -> Vec<u64> {
    x.iter().map(|v| v.to_bits()).collect()
}

/// Array elements: `[f64; 1]` is the same format as `f64` (a block written as `f64` loads as `[f64; 1]`, as a
/// manifest from before arrays would), `[f64; 2]` round-trips exactly, and a block of another width is refused.
#[test]
fn array_block_elements() {
    let d = tmpdir("arr");
    let cfgd = || cfg(&d, Slots::One);
    let n = 6usize;
    let open =
        || Checkpointer::with_identity(&mut SerialComm, cfgd(), 0, n, n as u64, vec![]).unwrap();
    let x: Vec<f64> = (0..n).map(|i| i as f64 * 0.25 - 1.0).collect();
    open().write_blocks(&mut SerialComm, &x, &[], None).unwrap();
    let mut one = vec![[0.0f64; 1]; n];
    assert!(matches!(
        open().load_blocks(&mut SerialComm, &mut one).unwrap(),
        BlockResume::Resumed { .. }
    ));
    assert!(
        one.iter()
            .zip(&x)
            .all(|(a, b)| a[0].to_bits() == b.to_bits())
    );
    let mut two = vec![[0.0f64; 2]; n];
    let got = open().load_blocks(&mut SerialComm, &mut two);
    assert!(matches!(got, Err(CkptError::Format(_))), "{got:?}");
    let pairs: Vec<[f64; 2]> = x.iter().map(|&v| [v, -2.0 * v]).collect();
    open()
        .write_blocks(&mut SerialComm, &pairs, &[], None)
        .unwrap();
    assert!(matches!(
        open().load_blocks(&mut SerialComm, &mut two).unwrap(),
        BlockResume::Resumed { .. }
    ));
    assert!(
        two.iter()
            .zip(&pairs)
            .all(|(a, b)| a[0].to_bits() == b[0].to_bits() && a[1].to_bits() == b[1].to_bits())
    );
    let mut scalar = vec![0.0f64; n];
    assert!(matches!(
        open().load_blocks(&mut SerialComm, &mut scalar),
        Err(CkptError::Format(_))
    ));
    let _ = std::fs::remove_dir_all(&d);
}
