//! TSQR and tall SVD over simulated PEs (threads with a PE-order fold, the same contract as `TeamComm`).

use lamellar_solvers::SolverError;
use lamellar_solvers::c64;
use lamellar_solvers::comm::{Comm, CommError, ReduceOp, SerialComm};
use lamellar_solvers::dense::{DenseError, Mat, MatMut, MatRef, SvdOpts, UNIT_ROUNDOFF as U};
use lamellar_solvers::scalar::Scalar;
use lamellar_solvers::tsqr::{
    DistTallMat, RANK_RTOL, RankTol, TallRef, TallSvdOpts, TsqrError, TsqrFailure, TsqrOpts,
    tall_svd, tsqr, tsqr_inplace, tsqr_r,
};
use std::sync::{Arc, Barrier, Mutex};

struct Shared {
    barrier: Barrier,
    slots: Mutex<Vec<Vec<f64>>>,
    slots_u: Mutex<Vec<Vec<u64>>>,
}

struct SimComm {
    me: usize,
    np: usize,
    sh: Arc<Shared>,
}

impl Comm for SimComm {
    fn rank(&self) -> usize {
        self.me
    }
    fn size(&self) -> usize {
        self.np
    }
    fn allreduce_sum(&mut self, buf: &mut [f64]) -> Result<(), CommError> {
        self.sh.slots.lock().unwrap()[self.me] = buf.to_vec();
        self.sh.barrier.wait();
        {
            let s = self.sh.slots.lock().unwrap();
            let mut acc = s[0].clone();
            for p in &s[1..] {
                assert_eq!(p.len(), acc.len(), "allreduce lengths differ");
                for (a, b) in acc.iter_mut().zip(p) {
                    *a += *b;
                }
            }
            buf.copy_from_slice(&acc);
        }
        self.sh.barrier.wait();
        Ok(())
    }
    fn allreduce_u64(&mut self, buf: &mut [u64], op: ReduceOp) -> Result<(), CommError> {
        self.sh.slots_u.lock().unwrap()[self.me] = buf.to_vec();
        self.sh.barrier.wait();
        {
            let s = self.sh.slots_u.lock().unwrap();
            let mut acc = s[0].clone();
            for p in &s[1..] {
                for (a, b) in acc.iter_mut().zip(p) {
                    *a = match op {
                        ReduceOp::Sum => a.wrapping_add(*b),
                        ReduceOp::Max => (*a).max(*b),
                        _ => *a | *b,
                    };
                }
            }
            buf.copy_from_slice(&acc);
        }
        self.sh.barrier.wait();
        Ok(())
    }
    fn barrier(&mut self) -> Result<(), CommError> {
        self.sh.barrier.wait();
        Ok(())
    }
}

/// Run `f(comm)` on `np` simulated PEs; results in PE order.
fn sim<T: Send + 'static>(
    np: usize,
    f: impl Fn(&mut SimComm) -> T + Send + Sync + 'static,
) -> Vec<T> {
    let sh = Arc::new(Shared {
        barrier: Barrier::new(np),
        slots: Mutex::new(vec![Vec::new(); np]),
        slots_u: Mutex::new(vec![Vec::new(); np]),
    });
    let f = Arc::new(f);
    let hs: Vec<_> = (0..np)
        .map(|me| {
            let (sh, f) = (sh.clone(), f.clone());
            std::thread::spawn(move || f(&mut SimComm { me, np, sh }))
        })
        .collect();
    hs.into_iter().map(|h| h.join().unwrap()).collect()
}

fn rand_mat<S: Scalar>(m: usize, n: usize, seed: u64) -> Vec<S> {
    let mut x = seed;
    let mut next = || {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64 - 0.5
    };
    (0..m * n).map(|_| S::from_parts(next(), next())).collect()
}

/// Offsets of `np` blocks: even, or the given ones.
fn even(m: usize, np: usize) -> Vec<usize> {
    (0..=np).map(|p| p * m / np).collect()
}

fn local<S: Scalar>(a: &[S], n: usize, off: &[usize], me: usize) -> DistTallMat<S> {
    let (lo, hi) = (off[me], off[me + 1]);
    DistTallMat::from_local(
        *off.last().unwrap() as u64,
        lo as u64..hi as u64,
        n,
        a[lo * n..hi * n].to_vec(),
    )
    .unwrap()
}

fn gram<S: Scalar>(a: &[S], m: usize, n: usize) -> Vec<S> {
    let mut g = vec![S::zero(); n * n];
    for k in 0..m {
        for i in 0..n {
            for j in 0..n {
                g[i * n + j] += a[k * n + i].conj() * a[k * n + j];
            }
        }
    }
    g
}

fn fro<S: Scalar>(x: &[S]) -> f64 {
    x.iter().map(|v| v.abs2()).sum::<f64>().sqrt()
}

/// One TSQR over `off`; checks R identical on every PE, the R^H R = A^H A bound, Q's backward error and
/// orthogonality, apply_qh(A) = R, tsqr_inplace = form_q bitwise, tsqr_r = R bitwise. Returns R.
fn run_case<S: Scalar>(m: usize, n: usize, off: Vec<usize>, chunk: usize, seed: u64) -> Mat<S> {
    run_with(rand_mat::<S>(m, n, seed), m, n, off, chunk)
}

/// A random `m x n` matrix of rank `r` (a product of `m x r` and `r x n` random factors).
fn low_rank<S: Scalar>(m: usize, n: usize, r: usize, seed: u64) -> Vec<S> {
    let (x, y) = (rand_mat::<S>(m, r, seed), rand_mat::<S>(r, n, seed + 1));
    let mut a = vec![S::zero(); m * n];
    for i in 0..m {
        for l in 0..r {
            for j in 0..n {
                a[i * n + j] += x[i * r + l] * y[l * n + j];
            }
        }
    }
    a
}

fn run_with<S: Scalar>(a: Vec<S>, m: usize, n: usize, off: Vec<usize>, chunk: usize) -> Mat<S> {
    let np = off.len() - 1;
    let a = Arc::new(a);
    let (a2, off2) = (a.clone(), off.clone());
    let res = sim(np, move |c| {
        let opts = TsqrOpts::new().with_chunk_rows(chunk);
        let mine = local(&a2, n, &off2, c.rank());
        let f = tsqr(c, mine.clone(), &opts).unwrap().result;
        let q = f.form_q().unwrap();
        let qh = f.apply_qh(c, mine.local()).unwrap();
        let mut inpl = mine.clone();
        let r2 = tsqr_inplace(c, &mut inpl, &opts).unwrap().result;
        let r3 = tsqr_r(c, mine.as_tall_ref(), &opts).unwrap().result;
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            r2.as_slice(),
            f.r().as_slice()
        ));
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            r3.as_slice(),
            f.r().as_slice()
        ));
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            inpl.local_mut().as_mut_slice(),
            &q.clone().into_local()
        ));
        (f.r().clone(), q.into_local(), qh)
    });
    let r0 = res[0].0.clone();
    for (r, _, qh) in &res {
        assert!(
            lamellar_solvers::scalar::slices_bits_eq(r.as_slice(), r0.as_slice()),
            "R differs between PEs"
        );
        assert!(
            lamellar_solvers::scalar::slices_bits_eq(qh.as_slice(), res[0].2.as_slice()),
            "Q^H A differs"
        );
    }
    let q: Vec<S> = res.iter().flat_map(|(_, q, _)| q.iter().copied()).collect();
    let eta = ((m * n) as f64).sqrt() * U;
    let na = fro(&a);
    // R^H R vs A^H A
    let rr = gram(r0.as_slice(), n, n);
    let ga = gram(&a, m, n);
    let e: Vec<S> = rr.iter().zip(&ga).map(|(x, y)| *x - *y).collect();
    assert!(
        fro(&e) <= (2.0 * eta + 2.0 * (n + 1) as f64 * U) * na * na,
        "R gram {np} PEs"
    );
    // A - Q R and Q^H Q - I
    let mut res_qr = 0.0;
    for k in 0..m {
        for j in 0..n {
            let mut s = S::zero();
            for l in 0..n {
                s += q[k * n + l] * r0.get(l, j);
            }
            res_qr += (s - a[k * n + j]).abs2();
        }
    }
    assert!(
        res_qr.sqrt() <= eta * na,
        "A - QR {:e} > {:e}",
        res_qr.sqrt(),
        eta * na
    );
    let mut qq = gram(&q, m, n);
    for i in 0..n {
        qq[i * n + i] -= S::one();
    }
    assert!(fro(&qq) <= eta, "Q orth {:e}", fro(&qq));
    let d: Vec<S> = res[0]
        .2
        .as_slice()
        .iter()
        .zip(r0.as_slice())
        .map(|(x, y)| *x - *y)
        .collect();
    assert!(fro(&d) <= 4.0 * eta * na, "Q^H A - R");
    r0
}

/// `RankTol::Roundoff` is numpy's `matrix_rank` threshold `max(m, n) eps sigma_1` with `eps = 2^-52`: a 4096 x 4
/// matrix with one nonzero per column and sigma = [1, 0.25, 1.5 2^-41, 0.5 2^-41] has rank 2 (threshold 2^-40;
/// with the unit roundoff it would be 2^-41 and the rank 3).
#[test]
fn rank_roundoff_matches_numpy() {
    let (m, n) = (4096usize, 4usize);
    let sig = [1.0, 0.25, 1.5 * 2f64.powi(-41), 0.5 * 2f64.powi(-41)];
    let mut a = vec![0.0f64; m * n];
    for (j, &s) in sig.iter().enumerate() {
        a[(7 + 100 * j) * n + j] = s;
    }
    let a = Arc::new(a);
    let s = sim(2, move |c| {
        tall_svd(c, local(&a, n, &even(m, 2), c.rank()), &TallSvdOpts::new())
            .unwrap()
            .result
    });
    for (x, y) in s[0].sigma.iter().zip(&sig) {
        assert!((x - y).abs() <= 1e-15 * y, "{x} {y}");
    }
    assert_eq!(s[0].rank(RankTol::Roundoff).unwrap(), 2);
}

#[test]
fn tsqr_splits_real_and_complex() {
    let (m, n) = (900, 6);
    for np in [1usize, 2, 3, 4, 5, 8] {
        run_case::<f64>(m, n, even(m, np), 64, 3);
        run_case::<c64>(m, n, even(m, np), 64, 5);
    }
    // uneven: blocks shorter than n, an empty PE, a single-row PE
    let off = vec![0, 3, 3, 400, 405, 899, 900];
    run_case::<f64>(900, 6, off.clone(), 64, 7);
    run_case::<c64>(900, 6, off.clone(), 2048, 9);
    // rank-deficient, with short PEs and short last leaves (225 = 3 * 74 + 3 rows per PE): the padding rows of a
    // short node must not enter a reflector, or the thin Q loses its orthogonality
    for (o, chunk) in [
        (off, 64),
        (vec![0, 3, 450, 455, 899, 900], 2048),
        (even(900, 4), 74),
    ] {
        run_with(low_rank::<f64>(900, 6, 3, 13), 900, 6, o.clone(), chunk);
        run_with(low_rank::<c64>(900, 6, 2, 15), 900, 6, o, chunk);
    }
    // more columns than rows globally (m = 5 < n = 8): R is 5 x 8, R^H R = A^H A, identical on every PE
    let a = Arc::new(rand_mat::<c64>(5, 8, 11));
    let a2 = a.clone();
    let rs = sim(3, move |c| {
        let f = tsqr(c, local(&a2, 8, &[0, 2, 2, 5], c.rank()), &TsqrOpts::new())
            .unwrap()
            .result;
        f.r().clone()
    });
    assert_eq!((rs[0].rows(), rs[0].cols()), (5, 8));
    let e: Vec<c64> = gram(rs[0].as_slice(), 5, 8)
        .iter()
        .zip(&gram(&a, 5, 8))
        .map(|(x, y)| *x - *y)
        .collect();
    assert!(fro(&e) <= 1e-14 * fro(&a).powi(2));
    assert!(
        rs.iter()
            .all(|r| lamellar_solvers::scalar::slices_bits_eq(r.as_slice(), rs[0].as_slice()))
    );
}

#[test]
fn tier2_agreement_across_pe_counts() {
    let (m, n) = (1200, 5);
    let a = rand_mat::<c64>(m, n, 13);
    let base = run_case::<c64>(m, n, even(m, 1), 128, 13);
    let s1 = singular(&base);
    let ea = (((m * n) as f64).sqrt() + 50.0 * n as f64) * U * fro(&a);
    for np in [4usize, 7] {
        let r = run_case::<c64>(m, n, even(m, np), 128, 13);
        for (x, y) in singular(&r).iter().zip(&s1) {
            assert!((x - y).abs() <= 2.0 * ea, "sigma at {np} PEs");
        }
    }
}

fn singular<S: Scalar>(r: &Mat<S>) -> Vec<f64> {
    lamellar_solvers::dense::svd(r.as_ref(), &SvdOpts::new().with_compute_u(false))
        .unwrap()
        .sigma
}

#[cfg(feature = "rayon")]
#[test]
fn bitwise_across_threads_and_par() {
    let (m, n) = (5000, 7);
    let a = Arc::new(rand_mat::<c64>(m, n, 17));
    let mut ref_bits: Option<(Vec<c64>, Vec<c64>)> = None;
    for (threads, par) in [(1usize, false), (1, true), (3, true), (8, true)] {
        let a2 = a.clone();
        let out = sim(3, move |c| {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            pool.install(|| {
                let opts = TsqrOpts::new().with_chunk_rows(100).with_par(par);
                let f = tsqr(c, local(&a2, n, &even(m, 3), c.rank()), &opts)
                    .unwrap()
                    .result;
                (f.r().as_slice().to_vec(), f.form_q().unwrap().into_local())
            })
        });
        let r = out[0].0.clone();
        let q: Vec<c64> = out.iter().flat_map(|o| o.1.iter().copied()).collect();
        match &ref_bits {
            None => ref_bits = Some((r, q)),
            Some((r0, q0)) => {
                assert!(
                    lamellar_solvers::scalar::slices_bits_eq(&r, r0),
                    "R: {threads} threads par {par}"
                );
                assert!(
                    lamellar_solvers::scalar::slices_bits_eq(&q, q0),
                    "Q: {threads} threads par {par}"
                );
            }
        }
    }
}

#[test]
fn tall_svd_rank_null_space() {
    // rank 3 of 6: A = X W with small integers
    let (m, n, r) = (400, 6, 3);
    let x = rand_mat::<f64>(m, r, 19);
    let w = rand_mat::<f64>(r, n, 23);
    let mut a = vec![0.0f64; m * n];
    for i in 0..m {
        for j in 0..n {
            for k in 0..r {
                a[i * n + j] += (x[i * r + k] * 8.0).round() * (w[k * n + j] * 8.0).round();
            }
        }
    }
    let a = Arc::new(a);
    let a2 = a.clone();
    let out = sim(4, move |c| {
        let opts = TallSvdOpts::new()
            .with_svd(SvdOpts::new().with_compute_u(true))
            .with_keep_r(true)
            .with_tsqr(TsqrOpts::new().with_chunk_rows(64));
        let s = tall_svd(c, local(&a2, n, &even(m, 4), c.rank()), &opts)
            .unwrap()
            .result;
        let u = s.u.clone().unwrap().into_local();
        (s, u)
    });
    let s = &out[0].0;
    // the reference relative cutoff is exactly 1e-11
    assert_eq!(RANK_RTOL.to_bits(), 1e-11f64.to_bits());
    assert_eq!(s.rank(RankTol::Relative(RANK_RTOL)).unwrap(), 3);
    assert_eq!(s.rank(RankTol::Roundoff).unwrap(), 3);
    // invalid tolerances are errors, not rank 0 or n
    for t in [
        RankTol::Relative(f64::NAN),
        RankTol::Relative(-1.0),
        RankTol::Absolute(f64::INFINITY),
        RankTol::Absolute(-0.5),
    ] {
        assert!(t.validate().is_err());
        assert!(
            matches!(s.rank(t), Err(DenseError::InvalidOpts(_))),
            "{t:?}"
        );
        assert!(s.null_space(t).is_err());
    }
    // Absolute(0) is a valid tolerance (it counts every nonzero sigma, rounding noise included)
    assert!(s.rank(RankTol::Absolute(0.0)).unwrap() >= 3);
    assert_eq!(s.global_rows, m as u64);
    let ns = s.null_space(RankTol::Relative(RANK_RTOL)).unwrap().unwrap();
    assert_eq!((ns.rows(), ns.cols()), (n, 3));
    // A N = 0 to rounding
    let mut an = 0.0f64;
    for i in 0..m {
        for j in 0..3 {
            let v: f64 = (0..n).map(|k| a[i * n + k] * ns.get(k, j)).sum();
            an += v * v;
        }
    }
    assert!(an.sqrt() <= 1e-11 * fro(&a));
    // U orthonormal and A = U S V^H
    let u: Vec<f64> = out.iter().flat_map(|o| o.1.iter().copied()).collect();
    let mut uu = gram(&u, m, n);
    for i in 0..n {
        uu[i * n + i] -= 1.0;
    }
    assert!(fro(&uu) <= 1e-13, "U orth {:e}", fro(&uu));
    let v = s.v.as_ref().unwrap();
    let mut res = 0.0;
    for i in 0..m {
        for j in 0..n {
            let x: f64 = (0..n)
                .map(|k| u[i * n + k] * s.sigma[k] * v.get(j, k))
                .sum();
            res += (x - a[i * n + j]).powi(2);
        }
    }
    assert!(res.sqrt() <= 1e-13 * fro(&a));
    for o in &out {
        assert!(
            o.0.sigma
                .iter()
                .zip(&s.sigma)
                .all(|(x, y)| x.to_bits() == y.to_bits())
        );
    }
}

#[test]
fn errors_are_agreed() {
    // NaN on PE 1: Method(NonFinite) there, Remote elsewhere
    let out = sim(3, |c| {
        let me = c.rank();
        let mut d = vec![1.0f64; 10 * 2];
        if me == 1 {
            d[3] = f64::NAN;
        }
        let a = DistTallMat::from_local(30, (me * 10) as u64..(me * 10 + 10) as u64, 2, d).unwrap();
        tsqr(c, a, &TsqrOpts::new()).map(|_| ())
    });
    assert!(matches!(out[0], Err(SolverError::Remote)));
    assert!(matches!(
        out[1],
        Err(SolverError::Method(TsqrFailure::NonFinite { .. }))
    ));
    assert!(matches!(out[2], Err(SolverError::Remote)));
    // the gather limit: Unsupported on every PE
    let out = sim(2, |c| {
        let me = c.rank() as u64;
        let a = DistTallMat::from_local(40, me * 20..me * 20 + 20, 2, vec![1.0f64; 40]).unwrap();
        tsqr(c, a, &TsqrOpts::new().with_gather_max_words(5)).map(|_| ())
    });
    assert!(
        out.iter()
            .all(|r| matches!(r, Err(SolverError::Unsupported(_))))
    );
    // a wrong layout: Shape on the PE whose range is wrong
    let out: Vec<Result<(), TsqrError>> = sim(2, |c| {
        let r = if c.rank() == 0 { 0..10 } else { 12..20 };
        let a = DistTallMat::from_local(20, r.clone(), 1, vec![1.0f64; (r.end - r.start) as usize])
            .unwrap();
        tsqr(c, a, &TsqrOpts::new()).map(|_| ())
    });
    assert!(matches!(
        out[1],
        Err(SolverError::Shape { what: "layout", .. })
    ));
    // invalid options
    assert!(TsqrOpts::new().with_gather_max_words(0).validate().is_err());
    // par is off by default (turn it on inside pool.install)
    assert!(!TsqrOpts::new().par && !TsqrOpts::default().par);
    assert!(TsqrOpts::new().with_par(true).par);
    assert!(SvdOpts::new().with_max_sweeps(0).validate().is_err());
}

/// The collective constructors, the `rows` accessor, `with_compute_u` and `From<DenseError>` (additive API).
#[test]
fn from_local_rows_and_conveniences() {
    let (m, n) = (600usize, 5usize);
    let off = vec![0, 3, 3, 503, 600];
    let a = Arc::new(rand_mat::<f64>(m, n, 21));
    let a2 = a.clone();
    let out = sim(4, move |c| {
        let me = c.rank();
        let (lo, hi) = (off[me], off[me + 1]);
        let blk = a2[lo * n..hi * n].to_vec();
        let d = DistTallMat::from_local_rows(c, n, blk.clone()).unwrap();
        assert_eq!(
            (d.global_rows(), d.rows()),
            (m as u64, lo as u64..hi as u64)
        );
        let t = TallRef::from_local_rows(c, n, &blk).unwrap();
        let r_borrowed = tsqr_r(c, t, &TsqrOpts::new()).unwrap().result;
        let f = tsqr(c, d, &TsqrOpts::new()).unwrap().result;
        assert_eq!(f.rows(), lo as u64..hi as u64);
        let r_ref = tsqr(c, local(&a2, n, &off, me), &TsqrOpts::new())
            .unwrap()
            .result
            .r()
            .clone();
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            f.r().as_slice(),
            r_ref.as_slice()
        ));
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            r_borrowed.as_slice(),
            r_ref.as_slice()
        ));
        // a length that is not a multiple of cols on PE 2 only: Shape there, Remote elsewhere
        let bad = if me == 2 {
            vec![0.0; 7]
        } else {
            vec![0.0; 2 * n]
        };
        let e = DistTallMat::from_local_rows(c, n, bad).unwrap_err();
        if me == 2 {
            assert!(matches!(e, SolverError::Shape { .. }), "{e:?}");
        } else {
            assert!(matches!(e, SolverError::Remote), "{e:?}");
        }
        // with_compute_u, and `?` on a dense error inside a TsqrError function
        let opts = TallSvdOpts::new().with_compute_u(true);
        let s = tall_svd(c, local(&a2, n, &off, me), &opts).unwrap().result;
        assert_eq!(s.u.as_ref().map(|u| u.rows()), Some(lo as u64..hi as u64));
        fn conv() -> Result<(), TsqrError> {
            Mat::<f64>::from_row_major(2, 2, vec![0.0; 3])?;
            Ok(())
        }
        assert!(matches!(
            conv(),
            Err(SolverError::Method(TsqrFailure::Dense(
                DenseError::Shape { .. }
            )))
        ));
    });
    assert_eq!(out.len(), 4);
}

#[test]
fn serial_comm_and_views() {
    let a = rand_mat::<c64>(50, 3, 29);
    let t = TallRef::new(50, 0..50, 3, &a).unwrap();
    let r = tsqr_r(&mut SerialComm, t, &TsqrOpts::new()).unwrap().result;
    let full = DistTallMat::from_local(50, 0..50, 3, a.clone()).unwrap();
    let f = tsqr(&mut SerialComm, full.clone(), &TsqrOpts::new()).unwrap();
    assert_eq!(f.stats.counts.pes, 1);
    assert!(lamellar_solvers::scalar::slices_bits_eq(
        r.as_slice(),
        f.result.r().as_slice()
    ));
    let c = Mat::<c64>::identity(3);
    let mut out = vec![c64::new(0.0, 0.0); 150];
    f.result.apply_q(c.as_ref(), &mut out).unwrap();
    assert!(lamellar_solvers::scalar::slices_bits_eq(
        &out,
        &f.result.form_q().unwrap().into_local()
    ));
    let _ = MatRef::from_slice(1, 1, &[1.0f64]);
    // all-zero matrix: R = 0, sigma = 0, rank 0
    let z = DistTallMat::from_local(20, 0..20, 4, vec![0.0f64; 80]).unwrap();
    let s = tall_svd(&mut SerialComm, z, &TallSvdOpts::new())
        .unwrap()
        .result;
    assert_eq!(s.sigma, vec![0.0; 4]);
    assert_eq!(s.rank(RankTol::Relative(RANK_RTOL)).unwrap(), 0);
}

/// `local()` -> `MatRef`, `local_mut()` -> `MatMut` (row-major, contiguous), and the raw slices of both.
#[test]
fn local_views_and_raw_slices() {
    let a: Vec<f64> = (0..12).map(f64::from).collect();
    let mut d = DistTallMat::from_local(10, 2..6, 3, a.clone()).unwrap();
    // the shared view is contiguous: as_slice is the block itself, element (i, j) at i * cols + j
    let v = d.local();
    assert_eq!((v.rows(), v.cols()), (4, 3));
    assert_eq!(v.as_slice(), Some(&a[..]));
    assert_eq!(v.get(2, 1), a[2 * 3 + 1]);
    // the mutable view: same shape and layout
    let mut m = d.local_mut();
    assert_eq!((m.rows(), m.cols()), (4, 3));
    assert_eq!(m.get(3, 2), 11.0);
    m.set(0, 1, -1.0);
    m.row_mut(1)[2] = -5.0;
    m.as_mut_slice()[3 * 3] = -9.0;
    assert_eq!(m.as_ref().get(1, 2), -5.0);
    assert_eq!(m.to_mat().as_slice(), m.as_slice());
    let raw = m.into_mut_slice();
    assert_eq!((raw[1], raw[5], raw[9]), (-1.0, -5.0, -9.0));
    assert_eq!(d.local().row(3), &[-9.0, 10.0, 11.0]);
    assert_eq!(d.rows(), 2..6);
    // a strided view has no single slice; a one-row view does
    let s = MatRef::new(2, 2, 3, &a[..5]).unwrap();
    assert!(s.as_slice().is_none());
    assert_eq!(
        MatRef::new(1, 2, 3, &a[..2]).unwrap().as_slice(),
        Some(&a[..2])
    );
    // MatMut::from_slice checks the length; Mat::as_mut views the owned data
    let mut buf = vec![0.0f64; 6];
    assert!(MatMut::from_slice(2, 2, &mut buf).is_err());
    MatMut::from_slice(2, 3, &mut buf).unwrap().set(1, 0, 4.0);
    assert_eq!(buf[3], 4.0);
    let mut o = Mat::<f64>::zeros(2, 2);
    o.as_mut().set(1, 1, 7.0);
    assert_eq!(o.get(1, 1), 7.0);
}

/// Wide input (`m < n` globally) pins the economy convention, `p = min(m, n)` everywhere (LAPACK, numpy
/// `mode='reduced'` / `full_matrices=False`): `R` `p x n`, `Q` `local_rows x p` (`tsqr_inplace` sets `cols = p`),
/// `apply_q` / `apply_qh` on `p`-row matrices, `tall_svd` `p` values, `U` `local_rows x p`, `V` `n x p`; the local
/// dense `qr` / `svd` give the same shapes.
#[test]
fn wide_input_convention() {
    let (m, n) = (3usize, 5usize);
    let p = m.min(n);
    let a = Arc::new(rand_mat::<f64>(m, n, 41));
    // 3 rows over 4 PEs: one empty PE and a short one
    let off = vec![0usize, 1, 1, 3, 3];
    let (a2, off2) = (a.clone(), off.clone());
    let out = sim(4, move |c| {
        let me = c.rank();
        let lr = off2[me + 1] - off2[me];
        let opts = TsqrOpts::new();
        let mine = local(&a2, n, &off2, me);
        let f = tsqr(c, mine.clone(), &opts).unwrap().result;
        assert_eq!((f.cols(), f.q_cols()), (n, p));
        let q = f.form_q().unwrap();
        assert_eq!((q.cols(), q.local_rows()), (p, lr));
        // form_q_into wants local_rows * p
        let mut buf = vec![0.0f64; lr * n + 1];
        assert!(f.form_q_into(&mut buf).is_err());
        let mut buf = vec![0.0f64; lr * p];
        f.form_q_into(&mut buf).unwrap();
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            &buf,
            q.local().as_slice().unwrap()
        ));
        // apply_q takes p x k; apply_q(I_p) = Q; apply_qh(A) = R (p x n)
        let id = Mat::<f64>::identity(p);
        let mut aq = vec![0.0f64; lr * p];
        f.apply_q(id.as_ref(), &mut aq).unwrap();
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            &aq,
            q.local().as_slice().unwrap()
        ));
        assert!(
            f.apply_q(Mat::<f64>::identity(n).as_ref(), &mut aq)
                .is_err()
        );
        let qh = f.apply_qh(c, mine.local()).unwrap();
        assert_eq!((qh.rows(), qh.cols()), (p, n));
        let mut inpl = mine.clone();
        let r2 = tsqr_inplace(c, &mut inpl, &opts).unwrap().result;
        let r3 = tsqr_r(c, mine.as_tall_ref(), &opts).unwrap().result;
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            r2.as_slice(),
            f.r().as_slice()
        ));
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            r3.as_slice(),
            f.r().as_slice()
        ));
        assert_eq!(inpl.cols(), p);
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            inpl.local().as_slice().unwrap(),
            q.local().as_slice().unwrap()
        ));
        let o = TallSvdOpts::new().with_compute_u(true).with_keep_r(true);
        let s = tall_svd(c, mine, &o).unwrap().result;
        (f.r().clone(), q.into_local(), s, qh)
    });
    let r = &out[0].0;
    // R: p x n upper trapezoidal, R^H R = A^H A
    assert_eq!((r.rows(), r.cols()), (p, n));
    assert!((0..p).all(|i| (0..i).all(|j| r.get(i, j) == 0.0)));
    let e: Vec<f64> = gram(r.as_slice(), p, n)
        .iter()
        .zip(&gram(&a, m, n))
        .map(|(x, y)| x - y)
        .collect();
    assert!(fro(&e) <= 1e-14 * fro(&a).powi(2));
    // Q: m x p orthonormal, A = Q R, Q^H A = R
    let q: Vec<f64> = out.iter().flat_map(|o| o.1.iter().copied()).collect();
    assert_eq!(q.len(), m * p);
    let mut qq = gram(&q, m, p);
    for i in 0..p {
        qq[i * p + i] -= 1.0;
    }
    assert!(fro(&qq) <= 1e-14, "Q orth {:e}", fro(&qq));
    let mut res = 0.0f64;
    for i in 0..m {
        for j in 0..n {
            let x: f64 = (0..p).map(|l| q[i * p + l] * r.get(l, j)).sum();
            res += (x - a[i * n + j]).powi(2);
        }
    }
    assert!(res.sqrt() <= 1e-14 * fro(&a));
    let d: Vec<f64> = out[0]
        .3
        .as_slice()
        .iter()
        .zip(r.as_slice())
        .map(|(x, y)| x - y)
        .collect();
    assert!(fro(&d) <= 1e-14 * fro(&a));
    // the local dense kernels: the same economy shapes
    let am = MatRef::from_slice(m, n, &a).unwrap();
    let (dq, dr) = lamellar_solvers::dense::qr(am).unwrap();
    assert_eq!((dq.rows(), dq.cols(), dr.rows(), dr.cols()), (m, p, p, n));
    let ds = lamellar_solvers::dense::svd(am, &SvdOpts::new()).unwrap();
    assert_eq!(ds.sigma.len(), p);
    // tall_svd: p values (equal to the dense SVD's), V n x p, U m x p, R p x n
    let s = &out[0].2;
    assert_eq!(s.sigma.len(), p);
    assert_eq!(s.cols(), n);
    let s1 = s.sigma[0];
    assert!((0..p).all(|i| (s.sigma[i] - ds.sigma[i]).abs() <= 1e-14 * s1));
    assert!(lamellar_solvers::scalar::slices_bits_eq(
        s.r.as_ref().unwrap().as_slice(),
        r.as_slice()
    ));
    let v = s.v.as_ref().unwrap();
    assert_eq!((v.rows(), v.cols()), (n, p));
    let u: Vec<f64> = out
        .iter()
        .flat_map(|o| {
            let ub = o.2.u().unwrap();
            assert_eq!(ub.cols(), p);
            ub.to_mat().into_vec()
        })
        .collect();
    assert_eq!(u.len(), m * p);
    let mut uu = gram(&u, m, p);
    for i in 0..p {
        uu[i * p + i] -= 1.0;
    }
    assert!(fro(&uu) <= 1e-14, "U orth {:e}", fro(&uu));
    let mut vv = gram(v.as_slice(), n, p);
    for i in 0..p {
        vv[i * p + i] -= 1.0;
    }
    assert!(fro(&vv) <= 1e-14, "V orth {:e}", fro(&vv));
    let mut res = 0.0f64;
    for i in 0..m {
        for j in 0..n {
            let x: f64 = (0..p)
                .map(|k| u[i * p + k] * s.sigma[k] * v.get(j, k))
                .sum();
            res += (x - a[i * n + j]).powi(2);
        }
    }
    assert!(res.sqrt() <= 1e-14 * fro(&a));
    // replicated results are bitwise identical on every PE
    for o in &out {
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            o.0.as_slice(),
            r.as_slice()
        ));
        assert!(
            o.2.sigma
                .iter()
                .zip(&s.sigma)
                .all(|(x, y)| x.to_bits() == y.to_bits())
        );
    }
}

/// `null_space` on wide input spans the whole null space (`n - rank` columns, beyond the economy `V`): full-rank
/// wide (rank m) and rank-deficient wide (rank < m), real and complex, with and without `V`.
#[test]
fn wide_null_space() {
    fn check<S: Scalar>(a: Vec<S>, m: usize, n: usize, rank: usize) {
        let a = Arc::new(a);
        let a2 = a.clone();
        let off = vec![0usize, 2, 2, m];
        let out = sim(3, move |c| {
            let me = c.rank();
            let s = tall_svd(c, local(&a2, n, &off, me), &TallSvdOpts::new())
                .unwrap()
                .result;
            let s2 = tall_svd(
                c,
                local(&a2, n, &off, me),
                &TallSvdOpts::new().with_svd(SvdOpts::new().with_compute_v(false)),
            )
            .unwrap()
            .result;
            assert!(s2.null_space(RankTol::Roundoff).unwrap().is_none());
            s
        });
        let s = &out[0];
        assert_eq!(s.sigma.len(), m.min(n));
        assert_eq!(s.rank(RankTol::Relative(RANK_RTOL)).unwrap(), rank);
        assert_eq!(s.rank(RankTol::Roundoff).unwrap(), rank);
        let ns = s.null_space(RankTol::Relative(RANK_RTOL)).unwrap().unwrap();
        assert_eq!((ns.rows(), ns.cols()), (n, n - rank));
        // orthonormal, A N = 0, and orthogonal to the kept columns of V
        let k = n - rank;
        let mut nn = gram(ns.as_slice(), n, k);
        for i in 0..k {
            nn[i * k + i] -= S::one();
        }
        assert!(fro(&nn) <= 1e-13, "N orth {:e}", fro(&nn));
        let mut an = vec![S::zero(); m * k];
        for i in 0..m {
            for j in 0..k {
                an[i * k + j] = (0..n).fold(S::zero(), |t, l| t + a[i * n + l] * ns.get(l, j));
            }
        }
        assert!(fro(&an) <= 1e-13 * fro(&a), "A N {:e}", fro(&an));
        let v = s.v.as_ref().unwrap();
        let mut vn = 0.0f64;
        for i in 0..rank {
            for j in 0..k {
                let x = (0..n).fold(S::zero(), |t, l| t + v.get(l, i).conj() * ns.get(l, j));
                vn += x.abs2();
            }
        }
        assert!(vn.sqrt() <= 1e-13);
        // the same bits on every PE
        for o in &out {
            let o = o.null_space(RankTol::Relative(RANK_RTOL)).unwrap().unwrap();
            assert!(lamellar_solvers::scalar::slices_bits_eq(
                o.as_slice(),
                ns.as_slice()
            ));
        }
    }
    check(rand_mat::<f64>(4, 7, 61), 4, 7, 4);
    check(low_rank::<f64>(5, 8, 2, 63), 5, 8, 2);
    check(rand_mat::<c64>(3, 6, 65), 3, 6, 3);
    check(low_rank::<c64>(4, 9, 3, 67), 4, 9, 3);
}

/// `TallSvd::u()` views this PE's rows of U without a copy, `into_u()` moves them out as a `Mat`, and
/// `DistTallMat::into_mat` is the same move for any block.
#[test]
fn tall_svd_u_accessors() {
    let (m, n) = (300usize, 4usize);
    let off = vec![0usize, 120, 120, 300];
    let a = Arc::new(rand_mat::<c64>(m, n, 53));
    let a2 = a.clone();
    let out = sim(3, move |c| {
        let me = c.rank();
        let (lo, hi) = (off[me], off[me + 1]);
        let o = TallSvdOpts::new().with_compute_u(true);
        let s = tall_svd(c, local(&a2, n, &off, me), &o).unwrap().result;
        let field = s.u.as_ref().unwrap().local().to_mat();
        let view = s.u().unwrap();
        assert_eq!((view.rows(), view.cols()), (hi - lo, n));
        // a view of the stored block itself: the same memory, no copy
        let stored = s.u.as_ref().unwrap().local().as_slice().unwrap().as_ptr();
        assert_eq!(view.as_slice().unwrap().as_ptr(), stored);
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            view.as_slice().unwrap(),
            field.as_slice()
        ));
        let sigma = s.sigma.clone();
        let owned = s.into_u().unwrap();
        // moved, not copied
        assert_eq!(owned.as_slice().as_ptr(), stored);
        assert_eq!((owned.rows(), owned.cols()), (hi - lo, n));
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            owned.as_slice(),
            field.as_slice()
        ));
        // without compute_u there is no U
        let s2 = tall_svd(c, local(&a2, n, &off, me), &TallSvdOpts::new())
            .unwrap()
            .result;
        assert!(s2.u().is_none());
        assert!(
            s2.sigma
                .iter()
                .zip(&sigma)
                .all(|(x, y)| x.to_bits() == y.to_bits())
        );
        assert!(s2.into_u().is_none());
        // DistTallMat::into_mat: the block moves into a Mat
        let d = local(&a2, n, &off, me);
        let p0 = d.local().as_slice().unwrap().as_ptr();
        let dm = d.into_mat();
        assert_eq!((dm.rows(), dm.cols()), (hi - lo, n));
        assert_eq!(dm.as_slice().as_ptr(), p0);
        assert!(lamellar_solvers::scalar::slices_bits_eq(
            dm.as_slice(),
            &a2[lo * n..hi * n]
        ));
        owned
    });
    // the blocks stack to an orthonormal U
    let u: Vec<c64> = out
        .iter()
        .flat_map(|b| b.as_slice().iter().copied())
        .collect();
    let mut uu = gram(&u, m, n);
    for i in 0..n {
        uu[i * n + i] -= c64::new(1.0, 0.0);
    }
    assert!(fro(&uu) <= 1e-13, "U orth {:e}", fro(&uu));
}
