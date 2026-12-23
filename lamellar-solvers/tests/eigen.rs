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

// ------------------------------------------------------------------------------------------------ block reduction

/// A pencil with a block-diagonal, singular `B` on scattered blocks (row `i` in block `(7 i) mod 12`, 12 blocks of 3
/// rows) and `A = B K B` (so `ker B ⊆ ker A`), integer entries. Returns `(n, A, B, K, labels)`.
fn block_pencil() -> (usize, Vec<f64>, Vec<f64>, Vec<f64>, Vec<u64>) {
    let n = 36;
    let labels: Vec<u64> = (0..n as u64).map(|i| (7 * i) % 12).collect();
    let mut b = vec![0.0; n * n];
    for l in 0..12u64 {
        let rows: Vec<usize> = (0..n).filter(|&i| labels[i] == l).collect();
        // G is 3 x 3 with rank 3, 2 or 1; B_l = G^T G
        let g: [[f64; 3]; 3] = match l % 3 {
            0 => [[2.0, 1.0, 0.0], [0.0, 1.0, 1.0], [1.0, 0.0, 3.0]],
            1 => [[1.0, 2.0, 1.0], [2.0, 4.0, 2.0], [0.0, 1.0, 1.0]],
            _ => [[1.0, 1.0, 2.0], [2.0, 2.0, 4.0], [3.0, 3.0, 6.0]],
        };
        for (p, &i) in rows.iter().enumerate() {
            for (q, &j) in rows.iter().enumerate() {
                b[i * n + j] = (0..3).map(|r| g[r][p] * g[r][q]).sum();
            }
        }
    }
    let mut k = vec![0.0; n * n];
    for i in 0..n {
        k[i * n + i] = 3.0;
        k[i * n + (i + 1) % n] = -1.0;
        k[i * n + (i + n - 1) % n] = -1.0;
    }
    let mm = |x: &[f64], y: &[f64]| -> Vec<f64> {
        let mut z = vec![0.0; n * n];
        for i in 0..n {
            for j in 0..n {
                z[i * n + j] = (0..n).map(|l| x[i * n + l] * y[l * n + j]).sum();
            }
        }
        z
    };
    let a = mm(&mm(&b, &k), &b);
    (n, a, b, k, labels)
}

/// The pencil's eigenvalues on `range(B)` for `A = B K B`: the nonzero eigenvalues of `B^{1/2} K B^{1/2}`, from a
/// dense solve of the whole `B` (independent of the blockwise code).
fn block_pencil_reference(n: usize, b: &[f64], k: &[f64], rank: usize) -> Vec<f64> {
    let (lam, w) = lamellar_solvers::dense::eigh(MatRef::from_slice(n, n, b).unwrap()).unwrap();
    let w = w.into_vec();
    let mut r = vec![0.0; n * n];
    for i in 0..n {
        for j in 0..n {
            r[i * n + j] = (0..n)
                .map(|q| w[i * n + q] * lam[q].max(0.0).sqrt() * w[j * n + q])
                .sum();
        }
    }
    let mut s = vec![0.0; n * n];
    for i in 0..n {
        for j in 0..n {
            let mut v = 0.0;
            for p in 0..n {
                for q in 0..n {
                    v += r[i * n + p] * k[p * n + q] * r[q * n + j];
                }
            }
            s[i * n + j] = v;
        }
    }
    for i in 0..n {
        for j in 0..i {
            let v = 0.5 * (s[i * n + j] + s[j * n + i]);
            s[i * n + j] = v;
            s[j * n + i] = v;
        }
    }
    dense_vals(n, &s)[n - rank..].to_vec()
}

#[test]
fn block_reduction_pencil_against_dense() {
    use lamellar_solvers::eigen::{BlockReduction, Route};
    let (n, a, b, k, labels) = block_pencil();
    let mut opa = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let mut opb = CsrOperator::serial(csr(n, &b), HERM).unwrap();
    // blocks by components and by the explicit map: the same blocks, ranks and M
    let mut r1 = BlockReduction::new(&mut SerialComm, &opb, None, 64, None).unwrap();
    let mut r2 = BlockReduction::new(&mut SerialComm, &opb, Some(&labels), 64, Some(24)).unwrap();
    assert_eq!(r1.blocks(), 12);
    assert_eq!(r1.max_block_size(), 3);
    // blocks numbered by their smallest row: row i < 12 starts block i, whose label is 7 i mod 12
    let want: Vec<u64> = (0..12u64)
        .map(|i| [3, 2, 1][((7 * i) % 12 % 3) as usize])
        .collect();
    assert_eq!(r1.block_ranks(), want);
    assert_eq!(r2.block_ranks(), want);
    assert_eq!(r1.rank(), 24);
    let m1 = r1.reduce(&mut SerialComm, &opa).unwrap();
    let m2 = r2.reduce(&mut SerialComm, &opa).unwrap();
    for i in 0..24 {
        let (c1, v1) = m1.local_row(i);
        let (c2, v2) = m2.local_row(i);
        assert_eq!(c1, c2);
        assert!(v1.iter().zip(v2).all(|(x, y)| x.to_bits() == y.to_bits()));
    }
    assert!(r1.ker_b_ratio().unwrap() <= 1.0, "{:?}", r1.ker_b_ratio());
    // a wrong rank and a map that splits a block are refused
    assert!(matches!(
        BlockReduction::new(&mut SerialComm, &opb, None, 64, Some(25)),
        Err(SolverError::Method(EigenFailure::RankMismatch {
            expected: 25,
            got: 24
        }))
    ));
    let mut split = labels.clone();
    split[0] = 99;
    assert!(matches!(
        BlockReduction::new(&mut SerialComm, &opb, Some(&split), 64, None),
        Err(SolverError::InvalidInput(_))
    ));
    // the reduced route through solve
    let exact = block_pencil_reference(n, &b, &k, 24);
    let nev = 6;
    let lmax = exact[23];
    let eta = 1e-10 * lmax;
    let opts = EigOpts::new(nev, ResidualTol::Absolute(eta))
        .with_kernel(Some(KernelTol::RelativeToMax(1e-9)));
    let out = solve(
        &mut SerialComm,
        &mut Problem::pencil_csr(&mut opa, &mut opb, BKind::Semidefinite),
        &opts,
    )
    .unwrap();
    assert_eq!(out.result.route, Route::ChFsiReduced);
    assert_eq!(out.result.block_ranks.as_deref(), Some(&want[..]));
    assert_eq!(out.result.kernel_dim, Some(0));
    for (j, (v, e)) in out.result.values.iter().zip(&exact).enumerate() {
        assert!((v - e).abs() <= 1e-9 * lmax, "{j}: {v} vs {e}");
        assert!(out.result.residuals[j] <= eta);
    }
    // X^T B X = I
    let x = out.result.x().unwrap().local().as_slice().unwrap().to_vec();
    let mut bx = vec![0.0; n * nev];
    opb.apply_block(nev, &x, &mut bx).unwrap();
    for p in 0..nev {
        for q in 0..nev {
            let g: f64 = (0..n).map(|i| x[i * nev + p] * bx[i * nev + q]).sum();
            let want = if p == q { 1.0 } else { 0.0 };
            assert!((g - want).abs() <= 1e-12, "{p} {q} {g}");
        }
    }
}

#[test]
fn block_reduction_refuses_a_coupled_kernel() {
    use lamellar_solvers::eigen::BlockReduction;
    // A = K couples ker B to range(B): the reduction is not the pencil, and is refused
    let (n, _, b, k, _) = block_pencil();
    let mut opa = CsrOperator::serial(csr(n, &k), HERM).unwrap();
    let mut opb = CsrOperator::serial(csr(n, &b), HERM).unwrap();
    let mut r = BlockReduction::new(&mut SerialComm, &opb, None, 64, None).unwrap();
    assert!(matches!(
        r.reduce(&mut SerialComm, &opa),
        Err(SolverError::Unsupported(_))
    ));
    assert!(r.ker_b_ratio().unwrap() > 1e6);
    let opts = EigOpts::new(4, ResidualTol::Absolute(1e-8));
    assert!(matches!(
        solve(
            &mut SerialComm,
            &mut Problem::pencil_csr(&mut opa, &mut opb, BKind::Semidefinite),
            &opts,
        ),
        Err(SolverError::Unsupported(_))
    ));
}

// ------------------------------------------------------------------------------------------------ LOBPCG

fn lobpcg(nev: usize, tol: f64) -> EigOpts {
    EigOpts::new(nev, ResidualTol::Absolute(tol)).with_method(Method::Lobpcg(LobpcgOpts::new()))
}

#[test]
fn lobpcg_torus_and_complex_against_dense() {
    let a = torus(8, 6);
    let mut op = CsrOperator::serial(csr(48, &a), HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &lobpcg(6, 1e-9),
    )
    .unwrap();
    let exact = dense_vals(48, &a);
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
    assert!(out.result.residuals.iter().all(|&r| r <= 1e-9));
    // complex Hermitian: a phase-twisted torus
    let n = 40;
    let mut h = vec![c64::new(0.0, 0.0); n * n];
    for i in 0..n {
        h[i * n + i] = c64::new(2.5, 0.0);
        let j = (i + 1) % n;
        let w = c64::from_polar(1.0, 0.3);
        h[i * n + j] = -w;
        h[j * n + i] = -w.conj();
    }
    let mut op = CsrOperator::serial(csr(n, &h), HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &lobpcg(5, 1e-9),
    )
    .unwrap();
    let exact = dense_vals(n, &h);
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
}

#[test]
fn lobpcg_fused_against_dense() {
    // LobpcgOpts::fused (fewer all-reduces, different round-off): the same spectra to the same accuracy
    let fused = |nev: usize, tol: f64| {
        EigOpts::new(nev, ResidualTol::Absolute(tol))
            .with_method(Method::Lobpcg(LobpcgOpts::new().with_fused(true)))
    };
    let a = torus(8, 6);
    let mut op = CsrOperator::serial(csr(48, &a), HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &fused(6, 1e-9),
    )
    .unwrap();
    let exact = dense_vals(48, &a);
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
    assert!(out.result.residuals.iter().all(|&r| r <= 1e-9));
    let n = 40;
    let mut h = vec![c64::new(0.0, 0.0); n * n];
    for i in 0..n {
        h[i * n + i] = c64::new(2.5, 0.0);
        let j = (i + 1) % n;
        let w = c64::from_polar(1.0, 0.3);
        h[i * n + j] = -w;
        h[j * n + i] = -w.conj();
    }
    let mut op = CsrOperator::serial(csr(n, &h), HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &fused(5, 1e-9),
    )
    .unwrap();
    let exact = dense_vals(n, &h);
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
    // a pencil: the orth + SVQB fusion applies, the Pythagorean norms do not (B != I)
    let a = torus(7, 6);
    let n = 42;
    let bd: Vec<f64> = (0..n).map(|i| 1.0 + i as f64 / n as f64).collect();
    let mut b = vec![0.0; n * n];
    let mut s = vec![0.0; n * n];
    for i in 0..n {
        b[i * n + i] = bd[i];
        for j in 0..n {
            s[i * n + j] = a[i * n + j] / (bd[i] * bd[j]).sqrt();
        }
    }
    let exact = dense_vals(n, &s);
    let mut opa = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let mut opb = CsrOperator::serial(csr(n, &b), HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::pencil(&mut opa, &mut opb, BKind::Spd),
        &fused(5, 1e-9),
    )
    .unwrap();
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-8, "{v} vs {e}");
    }
}

#[test]
fn lobpcg_spd_pencil_against_dense() {
    // A x = lambda B x with B = diag(1 + i/n): the spectrum of B^{-1/2} A B^{-1/2}
    let a = torus(7, 6);
    let n = 42;
    let bd: Vec<f64> = (0..n).map(|i| 1.0 + i as f64 / n as f64).collect();
    let mut b = vec![0.0; n * n];
    for i in 0..n {
        b[i * n + i] = bd[i];
    }
    let mut s = vec![0.0; n * n];
    for i in 0..n {
        for j in 0..n {
            s[i * n + j] = a[i * n + j] / (bd[i] * bd[j]).sqrt();
        }
    }
    let exact = dense_vals(n, &s);
    let mut opa = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let mut opb = CsrOperator::serial(csr(n, &b), HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::pencil(&mut opa, &mut opb, BKind::Spd),
        &lobpcg(5, 1e-9),
    )
    .unwrap();
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-8, "{v} vs {e}");
    }
}

#[test]
fn lobpcg_semidefinite_pencil_with_block_jacobi() {
    use lamellar_solvers::eigen::BlockJacobi;
    let (n, a, b, k, labels) = block_pencil();
    let exact = block_pencil_reference(n, &b, &k, 24);
    let mut opa = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let mut opb = CsrOperator::serial(csr(n, &b), HERM).unwrap();
    let mut bj = BlockJacobi::new(&opa, Some(&opb), Some(&labels), 64, 1.0).unwrap();
    assert_eq!(bj.blocks(), 12);
    let lmax = exact[23];
    let opts = lobpcg(5, 1e-10 * lmax);
    let out = solve(
        &mut SerialComm,
        &mut Problem::pencil(&mut opa, &mut opb, BKind::Semidefinite).with_precond(&mut bj),
        &opts,
    )
    .unwrap();
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-8 * lmax, "{v} vs {e}");
    }
}

#[test]
fn lobpcg_resume_is_bitwise() {
    let a = torus(10, 7);
    let n = 70;
    let mut op = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let opts = EigOpts::new(6, ResidualTol::Absolute(8e-10))
        .with_method(Method::Lobpcg(LobpcgOpts::new().with_ckpt_every(3)));
    let mut cks: Vec<(EigCursor<f64>, EigCounts)> = Vec::new();
    let base = solve_resumable(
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
    assert!(cks.len() >= 3);
    for (c, k) in cks.iter().skip(1) {
        let o = solve_resumable(
            &mut SerialComm,
            &mut Problem::standard(&mut op),
            &opts,
            Some(Start::new(c.clone(), k.clone())),
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert!(o.stats.counts.bitwise_eq(&base.stats.counts));
        let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&o.result.values), bits(&base.result.values));
        assert_eq!(
            bits(o.result.x().unwrap().local().as_slice().unwrap()),
            bits(base.result.x().unwrap().local().as_slice().unwrap())
        );
    }
}

fn lanczos(nev: usize, tol: f64) -> EigOpts {
    EigOpts::new(nev, ResidualTol::Absolute(tol)).with_method(Method::Lanczos(LanczosOpts::new()))
}

#[test]
fn lanczos_torus_degenerate_and_complex_against_dense() {
    // the 8 x 6 torus has eigenvalues of multiplicity 2 and 4: found by deflation restarts
    let a = torus(8, 6);
    let mut op = CsrOperator::serial(csr(48, &a), HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &lanczos(7, 1e-9),
    )
    .unwrap();
    let exact = dense_vals(48, &a);
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
    assert!(out.result.residuals.iter().all(|&r| r <= 1e-9));
    assert!(out.stats.counts.deflation_restarts >= 1);
    let n = 40;
    let mut h = vec![c64::new(0.0, 0.0); n * n];
    for i in 0..n {
        h[i * n + i] = c64::new(2.5, 0.0);
        let j = (i + 1) % n;
        let w = c64::from_polar(1.0, 0.3);
        h[i * n + j] = -w;
        h[j * n + i] = -w.conj();
    }
    let mut op = CsrOperator::serial(csr(n, &h), HERM).unwrap();
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &lanczos(5, 1e-9),
    )
    .unwrap();
    let exact = dense_vals(n, &h);
    for (v, e) in out.result.values.iter().zip(&exact) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
}

#[test]
fn lanczos_kernel_and_largest() {
    let mut d: Vec<f64> = vec![0.0; 3];
    d.extend((0..57).map(|i| 0.01 + 0.05 * i as f64));
    let n = d.len();
    let a = qdq(&d);
    let mut op = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let lmax = d.iter().copied().fold(0.0, f64::max);
    let tol = 1e-10 * lmax;
    let opts = lanczos(5, tol).with_kernel(Some(KernelTol::Absolute(1e-9 * lmax)));
    let out = solve(&mut SerialComm, &mut Problem::standard(&mut op), &opts).unwrap();
    assert_eq!(out.result.kernel_dim, Some(3));
    let mut sorted = d.clone();
    sorted.sort_by(f64::total_cmp);
    for (v, e) in out.result.values.iter().zip(&sorted) {
        assert!((v - e).abs() <= 1e-9, "{v} vs {e}");
    }
    let out = solve(
        &mut SerialComm,
        &mut Problem::standard(&mut op),
        &lanczos(3, tol).with_which(Which::Largest),
    )
    .unwrap();
    for (k, v) in out.result.values.iter().enumerate() {
        assert!((v - sorted[n - 1 - k]).abs() <= 1e-9);
    }
}

#[test]
fn lanczos_resume_is_bitwise() {
    let a = torus(10, 7);
    let n = 70;
    let mut op = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let opts =
        EigOpts::new(6, ResidualTol::Absolute(8e-10))
            .with_method(Method::Lanczos(LanczosOpts::new().with_mode(
                lamellar_solvers::eigen::EigenMode::ThickRestart { ncv: 16 },
            )));
    let mut cks: Vec<(EigCursor<f64>, EigCounts)> = Vec::new();
    let base = solve_resumable(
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
    assert!(cks.len() >= 3, "{} boundaries", cks.len());
    for (c, k) in cks.iter() {
        let o = solve_resumable(
            &mut SerialComm,
            &mut Problem::standard(&mut op),
            &opts,
            Some(Start::new(c.clone(), k.clone())),
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert!(o.stats.counts.bitwise_eq(&base.stats.counts));
        let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&o.result.values), bits(&base.result.values));
        assert_eq!(
            bits(o.result.x().unwrap().local().as_slice().unwrap()),
            bits(base.result.x().unwrap().local().as_slice().unwrap())
        );
    }
}

#[test]
fn backward_and_absolute_tolerances_agree() {
    // T1 (e): Backward(r) against Absolute(r ||A||) on one standard case, for every method; ||A|| = 8 on the torus
    let a = torus(9, 7);
    let n = 63;
    let mut op = CsrOperator::serial(csr(n, &a), HERM).unwrap();
    let exact = dense_vals(n, &a);
    for m in [
        Method::ChFsi(ChFsiOpts::new()),
        Method::Lobpcg(LobpcgOpts::new()),
        Method::Lanczos(LanczosOpts::new()),
    ] {
        let bw = EigOpts::new(6, ResidualTol::Backward(1e-10)).with_method(m.clone());
        let ab = EigOpts::new(6, ResidualTol::Absolute(8e-10)).with_method(m);
        let ob = solve(&mut SerialComm, &mut Problem::standard(&mut op), &bw).unwrap();
        let oa = solve(&mut SerialComm, &mut Problem::standard(&mut op), &ab).unwrap();
        for ((vb, va), e) in ob.result.values.iter().zip(&oa.result.values).zip(&exact) {
            assert!(
                (vb - e).abs() <= 1e-9 && (va - e).abs() <= 1e-9,
                "{vb} {va} vs {e}"
            );
        }
        let nb = ob.result.norm_est.a;
        assert!(
            ob.result
                .residuals
                .iter()
                .zip(&ob.result.values)
                .all(|(&r, &v)| r <= 1e-10 * (nb + v.abs()))
        );
        assert!(oa.result.residuals.iter().all(|&r| r <= 8e-10));
    }
}

/// `EigCounts::entries` / `from_entries` round-trip bitwise (floats by bits, every route); a missing name reads as 0,
/// an unknown or repeated name is an error.
#[test]
fn eig_counts_entries_round_trip() {
    use lamellar_solvers::eigen::Route;
    for route in [
        None,
        Some(Route::ChFsi),
        Some(Route::ChFsiReduced),
        Some(Route::Lobpcg),
        Some(Route::Lanczos),
    ] {
        let mut c = EigCounts::default();
        c.iterations = 451;
        c.restarts = 9;
        c.products_a = 27_517;
        c.products_b = 3;
        c.precond_applies = 11;
        c.tsqr_calls = 4;
        c.svqb_dropped = 2;
        c.locked = 16;
        c.block = 60;
        c.growths = 1;
        c.degree = u32::MAX;
        c.bounds = (-0.0, f64::MAX);
        c.bound_raises = 5;
        c.reorth = 6;
        c.delta = f64::from_bits(1); // subnormal
        c.deflation_restarts = 7;
        c.max_residual = 1.0e-9;
        c.route = route;
        c.ker_b_ratio = f64::NAN;
        c.eigh_retries = 361;
        let e = c.entries();
        let back = EigCounts::from_entries(e.iter().copied()).unwrap();
        assert!(back.bitwise_eq(&c), "{route:?}");
        assert_eq!(back.entries(), e);
    }
    // a checkpoint written before a counter existed: the missing names read as 0
    let old = EigCounts::from_entries([("iterations", 3u64), ("block", 24)]).unwrap();
    assert_eq!((old.iterations, old.block, old.eigh_retries), (3, 24, 0));
    assert!(old.route.is_none());
    assert!(EigCounts::from_entries([("no_such_counter", 1u64)]).is_err());
    assert!(EigCounts::from_entries([("locked", 1u64), ("locked", 2)]).is_err());
    assert!(EigCounts::from_entries([("degree", u64::from(u32::MAX) + 1)]).is_err());
    assert!(EigCounts::from_entries([("route", 99u64)]).is_err());
    assert!(EigCounts::default().bitwise_eq(&EigCounts::from_entries([]).unwrap()));
}
