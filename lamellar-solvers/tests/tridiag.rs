//! Accuracy of the tridiagonal eigensolver against the targets of `linalg::tridiag` (10 n u |T|_2), on Toeplitz
//! matrices with known spectra, Wilkinson matrices, graded and badly scaled matrices, clustered and random ones, and
//! matrices with zeros on the off-diagonal; plus faer as a dense reference on random matrices.

mod common;
use common::Rng;
use lamellar_solvers::linalg::tridiag::{ImplicitQl, SymTridiagEigen, eigh};

const U: f64 = f64::EPSILON / 2.0;

/// |T|_2 bound: max row sum of |T| (>= the 2-norm for symmetric T).
fn norm_bound(d: &[f64], e: &[f64]) -> f64 {
    let n = d.len();
    (0..n)
        .map(|i| {
            d[i].abs()
                + if i > 0 { e[i - 1].abs() } else { 0.0 }
                + if i + 1 < n { e[i].abs() } else { 0.0 }
        })
        .fold(0.0, f64::max)
}

/// Checks orthogonality, residual, ascending order; returns (orth, residual) relative errors.
fn check(d: &[f64], e: &[f64]) -> (Vec<f64>, Vec<f64>) {
    let n = d.len();
    let (v, z) = eigh(d, e).unwrap();
    let tn = norm_bound(d, e).max(f64::MIN_POSITIVE);
    let tol = 10.0 * n as f64 * U;
    for w in v.windows(2) {
        assert!(w[0] <= w[1], "ascending");
    }
    let mut orth = 0.0f64;
    for a in 0..n {
        for b in 0..n {
            let s: f64 = (0..n).map(|i| z[i + n * a] * z[i + n * b]).sum();
            orth = orth.max((s - if a == b { 1.0 } else { 0.0 }).abs());
        }
    }
    assert!(orth <= tol, "orthogonality {orth:e} > {tol:e} (n = {n})");
    let mut res2 = 0.0f64;
    for k in 0..n {
        for i in 0..n {
            // scaled by 1 / |T| so the residual itself cannot overflow at extreme scales
            let mut tu = (d[i] / tn) * z[i + n * k];
            if i > 0 {
                tu += (e[i - 1] / tn) * z[i - 1 + n * k];
            }
            if i + 1 < n {
                tu += (e[i] / tn) * z[i + 1 + n * k];
            }
            let r = tu - (v[k] / tn) * z[i + n * k];
            res2 += r * r;
        }
    }
    let res = res2.sqrt();
    assert!(res <= tol, "relative residual {res:e} > {tol:e} (n = {n})");
    assert!(
        v.iter().chain(&z).all(|x| x.is_finite()),
        "non-finite output (n = {n})"
    );
    (v, z)
}

#[test]
fn toeplitz_known_spectrum() {
    for &n in &[1usize, 2, 3, 10, 64, 128] {
        let (a, b) = (0.3, -1.7);
        let d = vec![a; n];
        let e = vec![b; n.saturating_sub(1)];
        let (v, _) = check(&d, &e);
        let mut exact: Vec<f64> = (1..=n)
            .map(|k| a + 2.0 * b * (k as f64 * std::f64::consts::PI / (n + 1) as f64).cos())
            .collect();
        exact.sort_by(f64::total_cmp);
        let tn = norm_bound(&d, &e);
        for (x, y) in v.iter().zip(&exact) {
            assert!(
                (x - y).abs() <= 10.0 * n as f64 * U * tn,
                "n = {n}: {x} vs {y}"
            );
        }
    }
}

#[test]
fn wilkinson_w_plus() {
    // W_{2k+1}^+: diag |k - i|, off 1; nearly equal pairs of eigenvalues
    for &n in &[21usize, 41, 101] {
        let k = (n / 2) as f64;
        let d: Vec<f64> = (0..n).map(|i| (k - i as f64).abs()).collect();
        let e = vec![1.0; n - 1];
        let (v, _) = check(&d, &e);
        if n == 21 {
            // the two largest agree to about 1e-13 (Wilkinson, The Algebraic Eigenvalue Problem)
            assert!((v[20] - 10.746_194_182_903_4).abs() < 1e-12, "{}", v[20]);
            assert!((v[20] - v[19]).abs() < 1e-12);
        }
    }
}

#[test]
fn graded_and_badly_scaled() {
    let n = 30;
    // graded: entries from 1 down to about 1e-29
    let d: Vec<f64> = (0..n).map(|i: i32| 10f64.powi(-i)).collect();
    let e: Vec<f64> = (0..n - 1).map(|i: i32| 10f64.powi(-i) * 0.5).collect();
    check(&d, &e);
    // the same scaled near overflow and near underflow (pre-scaling by a power of two)
    for s in [1e150, 1e-150, 1e300, 1e-300] {
        let ds: Vec<f64> = d.iter().map(|x| x * s).collect();
        let es: Vec<f64> = e.iter().map(|x| x * s).collect();
        let (v, _) = check(&ds, &es);
        let (v1, _) = eigh(&d, &e).unwrap();
        for (a, b) in v.iter().zip(&v1) {
            assert!((a / s - b).abs() <= 10.0 * n as f64 * U, "scale {s:e}");
        }
    }
}

#[test]
fn zeros_and_clusters() {
    // zeros on the off-diagonal: decoupled blocks
    let d = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
    let e = [1.0, 0.0, 1e-3, 0.0, 2.0];
    check(&d, &e);
    // clustered: eigenvalues within 1e-10 of each other
    let mut r = Rng(7);
    for n in [5, 16, 50] {
        let d: Vec<f64> = (0..n).map(|_| 1.0 + 1e-10 * r.f()).collect();
        let e: Vec<f64> = (0..n - 1).map(|_| 1e-10 * r.f()).collect();
        check(&d, &e);
    }
    // all zero
    check(&[0.0; 4], &[0.0; 3]);
}

#[test]
fn random_against_faer() {
    let mut r = Rng(11);
    for n in [2usize, 7, 30, 128] {
        let d: Vec<f64> = (0..n).map(|_| r.f() * 10.0).collect();
        let e: Vec<f64> = (0..n - 1).map(|_| r.f() * 3.0).collect();
        let (v, _) = check(&d, &e);
        let m = faer::Mat::<f64>::from_fn(n, n, |i, j| {
            if i == j {
                d[i]
            } else if i + 1 == j {
                e[i]
            } else if j + 1 == i {
                e[j]
            } else {
                0.0
            }
        });
        let fv = m.self_adjoint_eigenvalues(faer::Side::Lower).unwrap();
        let tn = norm_bound(&d, &e);
        for (a, b) in v.iter().zip(&fv) {
            assert!(
                (a - b).abs() <= 20.0 * n as f64 * U * tn,
                "n = {n}: {a} vs {b}"
            );
        }
    }
}

#[test]
fn deterministic() {
    let mut r = Rng(3);
    let d: Vec<f64> = (0..40).map(|_| r.f()).collect();
    let e: Vec<f64> = (0..39).map(|_| r.f()).collect();
    let (v1, z1) = eigh(&d, &e).unwrap();
    let mut q = ImplicitQl::new();
    let mut v2 = vec![0.0; 40];
    let mut z2 = vec![0.0; 1600];
    q.eigen(&d, &e, &mut v2, &mut z2).unwrap();
    assert_eq!(
        v1.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
        v2.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
    );
    assert_eq!(
        z1.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
        z2.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
    );
}

/// Clusters at rounding level of |T| (the case the norm-wise deflation floor exists for), graded matrices in both
/// directions, and tiny off-diagonals.
#[test]
fn tiny_clusters_and_grading() {
    let mut r = Rng(23);
    // 40-fold cluster at about 1e-17 next to 20 eigenvalues of order 1, the cluster first, last and interleaved
    for layout in 0..3 {
        let n = 60;
        let big = |i: usize| match layout {
            0 => i >= 40,
            1 => i < 20,
            _ => i.is_multiple_of(3),
        };
        let d: Vec<f64> = (0..n)
            .map(|i| if big(i) { 1.0 + r.f() } else { 1e-17 * r.f() })
            .collect();
        let e: Vec<f64> = (0..n - 1)
            .map(|i| {
                if big(i) && big(i + 1) {
                    0.5 * r.f()
                } else {
                    1e-17 * r.f()
                }
            })
            .collect();
        let (v, _) = check(&d, &e);
        let tiny = v.iter().filter(|x| x.abs() <= 1e-15).count();
        assert!(
            tiny >= 35,
            "layout {layout}: {tiny} eigenvalues at rounding level"
        );
        // and an exactly zero cluster with rounding-level couplings
        let d0: Vec<f64> = (0..n).map(|i| if big(i) { d[i] } else { 0.0 }).collect();
        check(&d0, &e);
    }
    // graded both ways, with off-diagonals at and below rounding level of the neighbours
    let n = 40;
    for k in [0.5, 1e-8, 1e-16, 1e-17, 1e-40] {
        let d: Vec<f64> = (0..n).map(|i: i32| 10f64.powi(-i)).collect();
        let e: Vec<f64> = (0..n - 1).map(|i: i32| k * 10f64.powi(-i)).collect();
        check(&d, &e);
        let dr: Vec<f64> = d.iter().rev().copied().collect();
        let er: Vec<f64> = e.iter().rev().copied().collect();
        check(&dr, &er);
    }
    // tiny off-diagonals against O(1) diagonals: decouple at once
    let d: Vec<f64> = (0..20).map(|i| i as f64).collect();
    for k in [1e-17, 1e-200, 1e-310] {
        let e = vec![k; 19];
        let (v, _) = check(&d, &e);
        for (i, x) in v.iter().enumerate() {
            assert!((x - i as f64).abs() <= 1e-15 * 20.0, "{x} vs {i}");
        }
    }
}
