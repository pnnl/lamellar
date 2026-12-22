//! Serial tests of the eigensolvers (`eigen`) and of `CsrOperator`.

use lamellar_solvers::c64;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::dense::{MatRef, eigvalsh};
use lamellar_solvers::eigen::{
    BKind, ChFsiOpts, EigCounts, EigCursor, EigOpts, EigenFailure, KernelTol, LanczosOpts,
    LobpcgOpts, Method, Problem, ResidualTol, UpperBound, Which, solve, solve_resumable,
};
use lamellar_solvers::error::SolverError;
use lamellar_solvers::linear::{LinearOperator, OpProps, check_apply_block};
use lamellar_solvers::outcome::Start;
use lamellar_solvers::scalar::Scalar;
use lamellar_solvers::sparse::{CsrMatrix, CsrOperator};

const HERM: OpProps = OpProps::GENERAL.with_hermitian(true);

/// A dense row-major matrix as CSR (zeros dropped).
fn csr<S: Scalar>(n: usize, a: &[S]) -> CsrMatrix<S> {
    let mut m = CsrMatrix {
        nrows: n,
        ncols: n,
        indptr: vec![0],
        indices: Vec::new(),
        vals: Vec::new(),
    };
    for i in 0..n {
        for j in 0..n {
            let v = a[i * n + j];
            if v.abs2() != 0.0 {
                m.indices.push(j as u32);
                m.vals.push(v);
            }
        }
        m.indptr.push(m.indices.len() as u64);
    }
    m
}

/// The 2D periodic grid Laplacian (`l1 x l2`), dense.
fn torus(l1: usize, l2: usize) -> Vec<f64> {
    let n = l1 * l2;
    let mut a = vec![0.0; n * n];
    for i in 0..l1 {
        for j in 0..l2 {
            let r = i * l2 + j;
            a[r * n + r] += 4.0;
            for (di, dj) in [(1, 0), (l1 - 1, 0), (0, 1), (0, l2 - 1)] {
                let c = ((i + di) % l1) * l2 + (j + dj) % l2;
                a[r * n + c] -= 1.0;
            }
        }
    }
    a
}

/// `Q D Q^T` for a deterministic orthogonal `Q` (products of Givens rotations) and the given `D`.
fn qdq(d: &[f64]) -> Vec<f64> {
    let n = d.len();
    let mut q = vec![0.0; n * n];
    for i in 0..n {
        q[i * n + i] = 1.0;
    }
    for s in 0..3 * n {
        let (i, j) = (s % n, (s * 7 + 3) % n);
        if i == j {
            continue;
        }
        let th = 0.3 + 0.1 * (s as f64).sin();
        let (c, sn) = (th.cos(), th.sin());
        for r in 0..n {
            let (a, b) = (q[r * n + i], q[r * n + j]);
            q[r * n + i] = c * a - sn * b;
            q[r * n + j] = sn * a + c * b;
        }
    }
    let mut a = vec![0.0; n * n];
    for i in 0..n {
        for j in 0..n {
            let mut s = 0.0;
            for k in 0..n {
                s += q[i * n + k] * d[k] * q[j * n + k];
            }
            a[i * n + j] = s;
        }
    }
    // exactly symmetric
    for i in 0..n {
        for j in 0..i {
            let v = 0.5 * (a[i * n + j] + a[j * n + i]);
            a[i * n + j] = v;
            a[j * n + i] = v;
        }
    }
    a
}

fn dense_vals<S: Scalar>(n: usize, a: &[S]) -> Vec<f64> {
    eigvalsh(MatRef::from_slice(n, n, a).unwrap()).unwrap()
}

fn chfsi(nev: usize, tol: f64) -> EigOpts {
    EigOpts::new(nev, ResidualTol::Absolute(tol)).with_method(Method::ChFsi(ChFsiOpts::new()))
}

#[test]
fn csr_operator_block_equals_column_loop() {
    let a = torus(6, 5);
    let mut op = CsrOperator::serial(csr(30, &a), HERM).unwrap();
    let x: Vec<f64> = (0..30 * 4).map(|i| ((i * 37) % 11) as f64 - 5.0).collect();
    assert!(check_apply_block(&mut op, &mut SerialComm, 4, &x).unwrap());
    let mut d = vec![0.0; 30];
    op.diagonal(&mut d).unwrap();
    assert!(d.iter().all(|&v| v == 4.0));
    assert_eq!(op.local_abs_row_sum_max(), 8.0);
    let op2 = CsrOperator::serial(csr(30, &a), HERM).unwrap();
    assert_eq!(op.ident(), op2.ident());
    // malformed input is an error, not a panic
    let mut bad = csr(30, &a);
    bad.vals[0] = f64::NAN;
    assert!(CsrOperator::serial(bad, HERM).is_err());
}

#[test]
fn chfsi_torus_against_dense() {
    let a = torus(8, 6);
    let n = 48;
    let exact = dense_vals(n, &a);
    let mut op = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let tol = 1e-10 * 8.0;
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &chfsi(7, tol),
    )
    .unwrap();
    let r = &out.result;
    for (v, e) in r.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
    assert!(r.residuals.iter().all(|&x| x <= tol));
    let x = r.x().unwrap();
    assert_eq!(x.cols(), 7);
    // orthonormal
    let xs = x.local().as_slice().unwrap();
    for i in 0..7 {
        for j in 0..7 {
            let s: f64 = (0..n).map(|r| xs[r * 7 + i] * xs[r * 7 + j]).sum();
            let want = if i == j { 1.0 } else { 0.0 };
            assert!((s - want).abs() < 1e-12);
        }
    }
}

#[test]
fn chfsi_kernel_cluster_and_largest() {
    // kernel of 5, a cluster of 3 at 1e-3, then a spread
    let mut d: Vec<f64> = vec![0.0; 5];
    d.extend([1e-3, 1e-3 + 1e-12, 1e-3 + 2e-12]);
    d.extend((0..52).map(|i| 0.01 + 0.05 * i as f64));
    let n = d.len();
    let a = qdq(&d);
    let mut op = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let lmax = d.iter().copied().fold(0.0, f64::max);
    let tol = 1e-10 * lmax;
    let opts = chfsi(8, tol).with_kernel(Some(KernelTol::Absolute(1e-9 * lmax)));
    let out = solve(&mut SerialComm, &mut Problem::standard(&mut op), &opts).unwrap();
    assert_eq!(out.result.kernel_dim, Some(5));
    let mut sorted = d.clone();
    sorted.sort_by(f64::total_cmp);
    for (v, e) in out.result.values.iter().zip(&sorted) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
    // the largest three, descending
    let opts = chfsi(3, tol).with_which(Which::Largest);
    let out = solve(&mut SerialComm, &mut Problem::standard(&mut op), &opts).unwrap();
    for (k, v) in out.result.values.iter().enumerate() {
        assert!((v - sorted[n - 1 - k]).abs() <= 1e-9);
    }
    // Largest with a kernel count is refused
    let bad = chfsi(3, tol)
        .with_which(Which::Largest)
        .with_kernel(Some(KernelTol::Absolute(0.0)));
    assert!(matches!(
        solve(&mut SerialComm, &mut Problem::standard(&mut op), &bad),
        Err(SolverError::InvalidOpts(_))
    ));
}

#[test]
fn chfsi_complex_hermitian() {
    let n = 40;
    let re = qdq(&(0..n).map(|i| (i / 2) as f64 * 0.1).collect::<Vec<_>>());
    let mut a = vec![c64::new(0.0, 0.0); n * n];
    for i in 0..n {
        for j in 0..n {
            // a unitary diagonal similarity keeps the spectrum
            let ph = (i as f64 - j as f64) * 0.37;
            a[i * n + j] = c64::new(ph.cos(), ph.sin()) * re[i * n + j];
        }
    }
    let exact = dense_vals(n, &a);
    let mut op = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let tol = 1e-10 * 2.0;
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &chfsi(6, tol),
    )
    .unwrap();
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
}

#[test]
fn chfsi_zero_operator_and_wrong_bound() {
    let n = 30;
    let z = CsrMatrix::<f64> {
        nrows: n,
        ncols: n,
        indptr: vec![0; n + 1],
        indices: Vec::new(),
        vals: Vec::new(),
    };
    let mut op = CsrOperator::serial(z, HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &chfsi(3, 1e-12),
    )
    .unwrap();
    assert!(out.result.values.iter().all(|&v| v == 0.0));
    // a bound below lambda_max is raised and the run converges
    let a = torus(8, 6);
    let mut op = CsrOperator::serial(csr(48, &a), HERM).unwrap();
    let opts = EigOpts::new(5, ResidualTol::Absolute(8e-10)).with_method(Method::ChFsi(
        ChFsiOpts::new().with_upper(UpperBound::Given(3.0)),
    ));
    let out = solve(&mut SerialComm, &mut Problem::standard(&mut op), &opts).unwrap();
    assert!(out.stats.counts.bound_raises >= 1);
    let exact = dense_vals(48, &a);
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-9);
    }
}

#[test]
fn chfsi_growth_and_block_too_small() {
    // a kernel of 20 with nev = 15 and block 16: the kernel fills the block, which grows until it holds it
    let mut d: Vec<f64> = vec![0.0; 20];
    d.extend((0..50).map(|i| 0.1 + 0.02 * i as f64));
    let n = d.len();
    let a = qdq(&d);
    let mut op = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let opts = chfsi(15, 1e-10)
        .with_block(16)
        .with_kernel(Some(KernelTol::Absolute(1e-9)));
    let out = solve(&mut SerialComm, &mut Problem::standard(&mut op), &opts).unwrap();
    assert!(out.stats.counts.growths >= 1);
    // the count is over the returned values, all of which lie in the kernel here
    assert_eq!(out.result.kernel_dim, Some(15));
    assert!(out.result.values.iter().all(|v| v.abs() <= 1e-9));
    let no = opts.clone().with_grow(false);
    assert!(matches!(
        solve(&mut SerialComm, &mut Problem::standard(&mut op), &no),
        Err(SolverError::Method(EigenFailure::BlockTooSmall { .. }))
    ));
}

#[test]
fn chfsi_resume_is_bitwise() {
    let a = torus(10, 7);
    let n = 70;
    let mut op = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let opts = chfsi(6, 8e-10).with_method(Method::ChFsi(ChFsiOpts::new().with_degree(6)));
    let mut cks: Vec<(EigCursor<f64>, EigCounts)> = Vec::new();
    let full = solve_resumable(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &opts,
        None,
        |_, _, s| {
            cks.push((s.cursor().clone(), s.counts().clone()));
            Ok(())
        },
    )
    .unwrap();
    assert!(cks.len() >= 2, "too few boundaries: {}", cks.len());
    for (c, k) in cks {
        // the cursor survives its own serialisation
        let c2 = EigCursor::from_entries(&c.entries(), c.state.clone()).unwrap();
        let res = solve_resumable(
            &mut SerialComm,
            &mut Problem::standard(&mut op),
            &opts,
            Some(Start::new(c2, k)),
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert!(res.resumed);
        let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&res.result.values), bits(&full.result.values));
        assert_eq!(bits(&res.result.residuals), bits(&full.result.residuals));
        assert!(res.stats.counts.bitwise_eq(&full.stats.counts));
        assert_eq!(
            bits(res.result.x().unwrap().local().as_slice().unwrap()),
            bits(full.result.x().unwrap().local().as_slice().unwrap())
        );
    }
}

#[cfg(feature = "rayon")]
#[test]
fn chfsi_bitwise_across_threads() {
    let a = torus(64, 40);
    let n = 64 * 40;
    let run = |par: bool, threads: usize| {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        pool.install(|| {
            let mut op = CsrOperator::serial(csr_sparse_torus(64, 40), HERM)
                .unwrap()
                .with_par(par);
            let o = chfsi(5, 8e-10).with_par(par);
            solve(&mut SerialComm, &mut Problem::standard(&mut op), &o).unwrap()
        })
    };
    let _ = (a, n);
    let base = run(false, 1);
    for (par, t) in [(true, 1), (true, 2), (true, 4), (true, 8)] {
        let o = run(par, t);
        let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&o.result.values), bits(&base.result.values));
        assert_eq!(
            bits(o.result.x().unwrap().local().as_slice().unwrap()),
            bits(base.result.x().unwrap().local().as_slice().unwrap())
        );
    }
}

/// The torus Laplacian built sparsely (for sizes where the dense form is too big).
fn csr_sparse_torus(l1: usize, l2: usize) -> CsrMatrix<f64> {
    let n = l1 * l2;
    let mut m = CsrMatrix {
        nrows: n,
        ncols: n,
        indptr: vec![0],
        indices: Vec::new(),
        vals: Vec::new(),
    };
    for i in 0..l1 {
        for j in 0..l2 {
            let mut e: Vec<(u32, f64)> = vec![((i * l2 + j) as u32, 4.0)];
            for (di, dj) in [(1, 0), (l1 - 1, 0), (0, 1), (0, l2 - 1)] {
                e.push(((((i + di) % l1) * l2 + (j + dj) % l2) as u32, -1.0));
            }
            e.sort_by_key(|x| x.0);
            for (c, v) in e {
                m.indices.push(c);
                m.vals.push(v);
            }
            m.indptr.push(m.indices.len() as u64);
        }
    }
    m
}

#[test]
fn chfsi_sparse_torus_over_row_chunks() {
    // n = 4608 spans several row chunks of the block kernels; the spectrum is known in closed form
    let (l1, l2) = (72, 64);
    let mut op = CsrOperator::serial(csr_sparse_torus(l1, l2), HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &chfsi(6, 1e-9),
    )
    .unwrap();
    let tp = 2.0 * std::f64::consts::PI;
    let mut exact: Vec<f64> = (0..l1)
        .flat_map(|a| {
            (0..l2).map(move |b| {
                4.0 - 2.0 * (tp * a as f64 / l1 as f64).cos()
                    - 2.0 * (tp * b as f64 / l2 as f64).cos()
            })
        })
        .collect();
    exact.sort_by(f64::total_cmp);
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-8, "{v} vs {e}");
    }
}

#[test]
fn options_are_validated() {
    let mut op = CsrOperator::serial(csr(48, &torus(8, 6)), HERM).unwrap();
    let mut p = Problem::standard(&mut op);
    for o in [
        EigOpts::new(0, ResidualTol::Absolute(1.0)),
        EigOpts::new(3, ResidualTol::Absolute(-1.0)),
        EigOpts::new(3, ResidualTol::Absolute(1.0)).with_block(3),
        EigOpts::new(3, ResidualTol::Absolute(1.0)).with_lock_frac(1.0),
        EigOpts::new(3, ResidualTol::Absolute(1.0))
            .with_method(Method::Lobpcg(LobpcgOpts::new().with_svqb_drop(0.0))),
        EigOpts::new(3, ResidualTol::Absolute(1.0))
            .with_method(Method::Lobpcg(LobpcgOpts::new().with_ckpt_every(0))),
        EigOpts::new(3, ResidualTol::Absolute(1.0))
            .with_method(Method::ChFsi(ChFsiOpts::new().with_degree(0))),
    ] {
        assert!(matches!(
            solve(&mut SerialComm, &mut p, &o),
            Err(SolverError::InvalidOpts(_))
        ));
    }
    // Lanczos on a pencil and Largest on a semidefinite B
    let mut a = CsrOperator::serial(csr(48, &torus(8, 6)), HERM).unwrap();
    let mut b = CsrOperator::serial(csr(48, &torus(8, 6)), HERM).unwrap();
    let o = EigOpts::new(3, ResidualTol::Absolute(1.0))
        .with_method(Method::Lanczos(LanczosOpts::new()));
    assert!(matches!(
        solve(
            &mut SerialComm,
            &mut Problem::pencil(&mut a, &mut b, BKind::Spd),
            &o
        ),
        Err(SolverError::Unsupported(_))
    ));
    let o = EigOpts::new(3, ResidualTol::Absolute(1.0))
        .with_which(Which::Largest)
        .with_method(Method::Lobpcg(LobpcgOpts::new()));
    assert!(matches!(
        solve(
            &mut SerialComm,
            &mut Problem::pencil(&mut a, &mut b, BKind::Semidefinite),
            &o
        ),
        Err(SolverError::InvalidOpts(_))
    ));
}
