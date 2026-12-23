//! Local dense kernels: Householder QR, one-sided Jacobi SVD, Hermitian eigensolver, entropies.

use lamellar_solvers::c64;
use lamellar_solvers::dense::{
    DenseError, Mat, MatRef, SvdOpts, UNIT_ROUNDOFF as U, eigh, eigvalsh, gram_smaller, qr, qr_r,
    svd,
};
use lamellar_solvers::entropy::{
    RelEntOpts, SpectrumMethod, block_split, entropy_of_spectrum, relative_entropy, state_spectrum,
    von_neumann,
};
use lamellar_solvers::scalar::Scalar;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        (z >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    }
    fn s<S: Scalar>(&mut self) -> S {
        S::from_parts(self.next(), self.next())
    }
    fn mat<S: Scalar>(&mut self, m: usize, n: usize) -> Mat<S> {
        Mat::from_row_major(m, n, (0..m * n).map(|_| self.s()).collect()).unwrap()
    }
}

fn mul<S: Scalar>(a: &Mat<S>, b: &Mat<S>) -> Mat<S> {
    let (m, k, n) = (a.rows(), a.cols(), b.cols());
    assert_eq!(b.rows(), k);
    let mut c = vec![S::zero(); m * n];
    for i in 0..m {
        for l in 0..k {
            for j in 0..n {
                c[i * n + j] += a.get(i, l) * b.get(l, j);
            }
        }
    }
    Mat::from_row_major(m, n, c).unwrap()
}

fn fro<S: Scalar>(a: &Mat<S>) -> f64 {
    a.as_slice().iter().map(|x| x.abs2()).sum::<f64>().sqrt()
}

fn diff<S: Scalar>(a: &Mat<S>, b: &Mat<S>) -> f64 {
    assert_eq!((a.rows(), a.cols()), (b.rows(), b.cols()));
    a.as_slice()
        .iter()
        .zip(b.as_slice())
        .map(|(x, y)| (*x - *y).abs2())
        .sum::<f64>()
        .sqrt()
}

fn orth_defect<S: Scalar>(q: &Mat<S>) -> f64 {
    diff(&mul(&q.adjoint(), q), &Mat::identity(q.cols()))
}

fn hermitian<S: Scalar>(rng: &mut Rng, d: usize) -> Mat<S> {
    let a: Mat<S> = rng.mat(d, d);
    let mut h = mul(&a, &a.adjoint());
    for i in 0..d {
        let x = h.get(i, i).re();
        h.as_mut_slice()[i * d + i] = S::from_real(x);
    }
    h
}

fn diag_scaled<S: Scalar>(u: &Mat<S>, s: &[f64], v: &Mat<S>) -> Mat<S> {
    let mut us = u.clone();
    let n = s.len();
    for i in 0..us.rows() {
        for (j, &sj) in s.iter().enumerate() {
            let x = us.get(i, j).mul_real(sj);
            us.as_mut_slice()[i * n + j] = x;
        }
    }
    mul(&us, &v.adjoint())
}

fn check_qr<S: Scalar>(m: usize, n: usize, seed: u64) {
    let mut rng = Rng(seed);
    let a: Mat<S> = rng.mat(m, n);
    let (q, r) = qr(a.as_ref()).unwrap();
    let p = m.min(n);
    assert_eq!((q.rows(), q.cols(), r.rows(), r.cols()), (m, p, p, n));
    // the oracle constant (1) is a large-size probabilistic bound; small cases need a few u
    let bound = 2.0 * ((m * n) as f64).sqrt().max(4.0) * U;
    if m > 0 {
        assert!(
            diff(&mul(&q, &r), &a) <= bound * fro(&a),
            "backward {m}x{n}"
        );
        assert!(
            orth_defect(&q) <= bound,
            "orth {m}x{n}: {:e} vs {bound:e}",
            orth_defect(&q)
        );
    }
    for i in 0..p {
        assert_eq!(r.get(i, i).im(), 0.0);
        for j in 0..i {
            assert_eq!(r.get(i, j), S::zero());
        }
    }
    assert_eq!(qr_r(a.as_ref()).unwrap().as_slice(), r.as_slice());
}

#[test]
fn qr_shapes() {
    for &(m, n) in &[(50, 7), (7, 7), (3, 8), (1, 1), (200, 1), (0, 4)] {
        check_qr::<f64>(m, n, 11 + m as u64);
        check_qr::<c64>(m, n, 17 + n as u64);
    }
}

#[test]
fn qr_extreme_scales() {
    for &s in &[1e-300, 1e300, 1e-310] {
        let mut rng = Rng(5);
        let a: Mat<f64> = rng.mat(20, 4);
        let b = Mat::from_row_major(20, 4, a.as_slice().iter().map(|x| x * s).collect()).unwrap();
        let (q, r) = qr(b.as_ref()).unwrap();
        assert!(orth_defect(&q) < 1e-14, "orth at scale {s}");
        assert!(r.as_slice().iter().all(|x| x.is_finite()));
        assert!((r.get(0, 0).abs() / (s * fro_col(&a, 0)) - 1.0).abs() < 1e-12 || s < 1e-300);
    }
}

fn fro_col(a: &Mat<f64>, j: usize) -> f64 {
    (0..a.rows())
        .map(|i| a.get(i, j).powi(2))
        .sum::<f64>()
        .sqrt()
}

fn check_svd<S: Scalar>(a: &Mat<S>, what: &str) -> Vec<f64> {
    let s = svd(a.as_ref(), &SvdOpts::new()).unwrap();
    let (u, v) = (s.u.unwrap(), s.v.unwrap());
    let n = a.cols().max(a.rows());
    let p = a.rows().min(a.cols());
    assert_eq!((u.cols(), v.cols(), s.sigma.len()), (p, p, p));
    assert!(s.sigma.windows(2).all(|w| w[0] >= w[1]), "{what}: order");
    let back = diff(&diag_scaled(&u, &s.sigma, &v), a);
    assert!(
        back <= 50.0 * n as f64 * U * fro(a).max(f64::MIN_POSITIVE),
        "{what}: backward {back:e}"
    );
    assert!(
        orth_defect(&u) <= 10.0 * n as f64 * U,
        "{what}: U orth {:e}",
        orth_defect(&u)
    );
    assert!(orth_defect(&v) <= 10.0 * n as f64 * U, "{what}: V orth");
    s.sigma
}

#[test]
fn svd_random_and_shapes() {
    let mut rng = Rng(23);
    check_svd::<f64>(&rng.mat(30, 6), "real 30x6");
    check_svd::<c64>(&rng.mat(30, 6), "complex 30x6");
    check_svd::<c64>(&rng.mat(5, 9), "complex 5x9");
    check_svd::<f64>(&rng.mat(8, 8), "real 8x8");
}

#[test]
fn svd_ill_conditioned_and_rank_deficient() {
    let mut rng = Rng(29);
    let n = 8;
    // A = Q1 diag(kappa^(-i/(n-1))) Q2^H, kappa = 1e12
    let (q1, _) = qr(rng.mat::<c64>(40, n).as_ref()).unwrap();
    let (q2, _) = qr(rng.mat::<c64>(n, n).as_ref()).unwrap();
    let sig: Vec<f64> = (0..n)
        .map(|i| 1e12f64.powf(-(i as f64) / (n - 1) as f64))
        .collect();
    let a = diag_scaled(&q1, &sig, &q2);
    let got = check_svd(&a, "kappa 1e12");
    for (g, e) in got.iter().zip(&sig) {
        assert!((g - e).abs() <= 1e-14, "sigma {g} vs {e}");
    }
    // exact zero columns: the completion keeps U orthonormal
    let mut b: Mat<f64> = rng.mat(6, 6);
    for i in 0..6 {
        b.as_mut_slice()[i * 6 + 2] = 0.0;
        b.as_mut_slice()[i * 6 + 4] = 0.0;
    }
    let s = check_svd(&b, "two zero columns");
    assert_eq!(&s[4..], &[0.0, 0.0]);
}

/// An `n x n` matrix of exact rank `<= p`: a random `p x n` block (upper trapezoidal if `trap`) with `n - p` exact
/// zero rows (at the bottom if `trap`, else at random positions).
fn zero_rows<S: Scalar>(rng: &mut Rng, n: usize, p: usize, trap: bool) -> Mat<S> {
    let mut a: Mat<S> = Mat::zeros(n, n);
    let mut keep: Vec<usize> = (0..n).collect();
    if !trap {
        // a deterministic shuffle, then the first p rows are the non-zero ones
        for i in (1..n).rev() {
            let j = ((rng.next() + 1.0) * 0.5 * (i + 1) as f64) as usize % (i + 1);
            keep.swap(i, j);
        }
    }
    for (r, &row) in keep[..p].iter().enumerate() {
        for j in 0..n {
            if !trap || j >= r {
                a.as_mut_slice()[row * n + j] = rng.s();
            }
        }
    }
    a
}

/// The SVD of an exactly rank-deficient input: finite, `A = U S V^H` to a few `u ||A||`, `U` and `V` orthonormal,
/// and the `n - rank` trailing singular values at the roundoff level (`check_svd`'s orthogonality bound). Returns
/// (backward / (u ||A||_F), V defect / u).
fn check_rank_deficient<S: Scalar>(a: &Mat<S>, rank: usize, what: &str) -> (f64, f64) {
    let s = svd(a.as_ref(), &SvdOpts::new()).unwrap_or_else(|e| panic!("{what}: {e}"));
    let (u, v) = (s.u.unwrap(), s.v.unwrap());
    assert!(
        s.sigma.iter().all(|x| x.is_finite()),
        "{what}: sigma not finite"
    );
    assert!(
        u.as_slice().iter().all(|x| x.is_finite()),
        "{what}: U not finite"
    );
    assert!(
        v.as_slice().iter().all(|x| x.is_finite()),
        "{what}: V not finite"
    );
    let n = a.cols() as f64;
    let na = fro(a);
    let back = diff(&diag_scaled(&u, &s.sigma, &v), a);
    assert!(
        back <= 4.0 * n * U * na,
        "{what}: backward {:.1} u||A||",
        back / (U * na)
    );
    assert!(
        orth_defect(&v) <= 10.0 * n * U,
        "{what}: V orth {:e}",
        orth_defect(&v)
    );
    assert!(
        orth_defect(&u) <= 10.0 * n * U,
        "{what}: U orth {:e}",
        orth_defect(&u)
    );
    assert!(s.sigma.windows(2).all(|w| w[0] >= w[1]), "{what}: order");
    for &x in &s.sigma[rank..] {
        assert!(x <= 4.0 * n * U * na, "{what}: trailing sigma {x:e}");
    }
    (back / (U * na.max(f64::MIN_POSITIVE)), orth_defect(&v) / U)
}

#[test]
fn svd_exact_zero_rows_probe() {
    // 80 random square inputs with exact zero rows (40 real, 40 complex): the one-sided Jacobi used to rotate the
    // rounding-noise columns until their norms underflowed, then 1/|g| overflowed (inf in U and V, with Ok)
    let mut rng = Rng(37);
    let (mut worst_b, mut worst_v) = (0.0f64, 0.0f64);
    for case in 0..80 {
        let n = 3 + case % 8;
        let p = 1 + (case / 8) % (n - 1);
        let trap = case % 2 == 0;
        let what = format!("case {case}: n {n} rank {p} trap {trap}");
        let (b, v) = if case < 40 {
            check_rank_deficient(&zero_rows::<f64>(&mut rng, n, p, trap), p, &what)
        } else {
            check_rank_deficient(&zero_rows::<c64>(&mut rng, n, p, trap), p, &what)
        };
        worst_b = worst_b.max(b);
        worst_v = worst_v.max(v);
    }
    eprintln!("probe worst: backward {worst_b:.2} u||A||_F, V defect {worst_v:.2} u");
}

#[test]
fn svd_zero_rows_all_zero_rank_one() {
    // zero rows (the R of a wide input padded to square), real and complex
    let mut rng = Rng(41);
    let mut a: Mat<f64> = rng.mat(6, 6);
    for j in 0..6 {
        for i in [1, 4, 5] {
            a.as_mut_slice()[i * 6 + j] = 0.0;
        }
    }
    check_rank_deficient(&a, 3, "real 6x6, 3 zero rows");
    let mut c: Mat<c64> = rng.mat(7, 7);
    for i in 2..7 {
        for j in 0..7 {
            c.as_mut_slice()[i * 7 + j] = c64::new(0.0, 0.0);
        }
    }
    check_rank_deficient(&c, 2, "complex 7x7, 5 zero rows");
    // all zero: exact zeros, U and V the identity
    let z: Mat<f64> = Mat::zeros(4, 4);
    let s = svd(z.as_ref(), &SvdOpts::new()).unwrap();
    assert_eq!(s.sigma, vec![0.0; 4]);
    assert_eq!(orth_defect(&s.u.unwrap()), 0.0);
    assert_eq!(orth_defect(&s.v.unwrap()), 0.0);
    // rank 1 = x y^H, square and tall: one singular value ||x|| ||y||, the rest at the roundoff level
    for (m, n) in [(5, 5), (9, 4), (4, 9)] {
        let x: Mat<c64> = rng.mat(m, 1);
        let y: Mat<c64> = rng.mat(n, 1);
        let r1 = mul(&x, &y.adjoint());
        let what = format!("rank 1 {m}x{n}");
        let s = check_svd(&r1, &what);
        assert!(
            (s[0] - fro(&x) * fro(&y)).abs() <= 8.0 * U * s[0],
            "{what}: sigma_1"
        );
        if m == n {
            check_rank_deficient(&r1, 1, &what);
        }
    }
}

#[test]
fn svd_non_finite() {
    // a NaN or an infinity anywhere in the input, every shape path (square, tall, wide), real and complex
    let mut rng = Rng(43);
    for (m, n) in [(4, 4), (7, 3), (3, 7)] {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut a: Mat<f64> = rng.mat(m, n);
            a.as_mut_slice()[m * n - 2] = bad;
            assert_eq!(
                svd(a.as_ref(), &SvdOpts::new()).unwrap_err(),
                DenseError::NonFinite { what: "svd input" }
            );
            let mut c: Mat<c64> = rng.mat(m, n);
            c.as_mut_slice()[1] = c64::new(0.5, bad);
            assert_eq!(
                svd(c.as_ref(), &SvdOpts::new()).unwrap_err(),
                DenseError::NonFinite { what: "svd input" }
            );
        }
    }
    // finite input whose largest singular value overflows (||A||_2 = 3 f64::MAX): NonFinite, not Ok with inf,
    // with or without the vectors
    let big = Mat::from_row_major(3, 3, vec![f64::MAX; 9]).unwrap();
    for opts in [
        SvdOpts::new(),
        SvdOpts::new().with_compute_u(false).with_compute_v(false),
    ] {
        assert_eq!(
            svd(big.as_ref(), &opts).unwrap_err(),
            DenseError::NonFinite { what: "svd output" }
        );
    }
    // just below the threshold the result is finite and exact: sigma_1 = 3 (f64::MAX / 4)
    let ok = Mat::from_row_major(3, 3, vec![f64::MAX / 4.0; 9]).unwrap();
    assert_eq!(
        svd(ok.as_ref(), &SvdOpts::new()).unwrap().sigma[0],
        3.0 * (f64::MAX / 4.0)
    );
}

#[test]
fn zero_and_subnormal_inputs() {
    // N1: all-zero inputs give exact zeros (no NaN), subnormal maxima are scaled exactly
    let z: Mat<c64> = Mat::zeros(5, 5);
    assert_eq!(eigvalsh(z.as_ref()).unwrap(), vec![0.0; 5]);
    let (ev, zv) = eigh(z.as_ref()).unwrap();
    assert_eq!(ev, vec![0.0; 5]);
    assert!(orth_defect(&zv) == 0.0);
    let s = svd(z.as_ref(), &SvdOpts::new()).unwrap();
    assert_eq!(s.sigma, vec![0.0; 5]);
    assert_eq!(orth_defect(&s.u.unwrap()), 0.0);
    assert_eq!(
        state_spectrum(Mat::<c64>::zeros(3, 7).as_ref(), SpectrumMethod::Gram).unwrap(),
        vec![0.0; 3]
    );
    assert_eq!(von_neumann(z.as_ref()).unwrap(), 0.0);
    let mut h: Mat<f64> = Mat::zeros(3, 3);
    h.as_mut_slice()[0] = 1e-310;
    h.as_mut_slice()[4] = 3e-310;
    h.as_mut_slice()[8] = -2e-310;
    assert_eq!(eigvalsh(h.as_ref()).unwrap(), vec![-2e-310, 1e-310, 3e-310]);
    let sv = svd(h.as_ref(), &SvdOpts::new()).unwrap();
    assert_eq!(sv.sigma, vec![3e-310, 2e-310, 1e-310]);
    // a block whose squares underflow (1e-301): eigenvalues = 1e-301 x those of the unscaled matrix
    let mut rng = Rng(31);
    let h1: Mat<c64> = hermitian(&mut rng, 6);
    let hs = Mat::from_row_major(6, 6, h1.as_slice().iter().map(|x| x * 1e-301).collect()).unwrap();
    let e1 = eigvalsh(h1.as_ref()).unwrap();
    let es = eigvalsh(hs.as_ref()).unwrap();
    for (a, b) in e1.iter().zip(&es) {
        assert!((b / 1e-301 - a).abs() <= 1e-13 * e1[5], "{a} vs {b}");
    }
}

#[test]
fn eigh_random_and_known() {
    let mut rng = Rng(37);
    for d in [1usize, 2, 7, 24] {
        let h: Mat<c64> = hermitian(&mut rng, d);
        let (ev, z) = eigh(h.as_ref()).unwrap();
        let vals = eigvalsh(h.as_ref()).unwrap();
        assert!(
            ev.iter()
                .zip(&vals)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "values-only path bitwise"
        );
        let norm = ev.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let hz = mul(&h, &z);
        let zl = diag_scaled(&z, &ev, &Mat::identity(d));
        assert!(
            diff(&hz, &zl) <= 10.0 * d as f64 * U * norm * (d as f64).sqrt(),
            "residual d={d}"
        );
        assert!(orth_defect(&z) <= 10.0 * d as f64 * U, "orth d={d}");
        assert!(ev.windows(2).all(|w| w[0] <= w[1]));
    }
    // Toeplitz tridiagonal: a + 2 b cos(k pi / (n + 1)), with the upper triangle garbage (not read)
    let n = 12;
    let (a, b) = (0.5, -0.75);
    let mut t: Mat<f64> = Mat::zeros(n, n);
    for i in 0..n {
        t.as_mut_slice()[i * n + i] = a;
        if i > 0 {
            t.as_mut_slice()[i * n + i - 1] = b;
            t.as_mut_slice()[(i - 1) * n + i] = 99.0;
        }
    }
    let mut exact: Vec<f64> = (1..=n)
        .map(|k| a + 2.0 * b * (k as f64 * std::f64::consts::PI / (n + 1) as f64).cos())
        .collect();
    exact.sort_by(f64::total_cmp);
    for (g, e) in eigvalsh(t.as_ref()).unwrap().iter().zip(&exact) {
        assert!((g - e).abs() <= 1e-14, "{g} vs {e}");
    }
    assert!(matches!(
        eigvalsh(Mat::<f64>::zeros(2, 3).as_ref()),
        Err(DenseError::Shape { .. })
    ));
    let mut bad: Mat<f64> = Mat::identity(2);
    bad.as_mut_slice()[2] = f64::NAN;
    assert!(matches!(
        eigvalsh(bad.as_ref()),
        Err(DenseError::NonFinite { .. })
    ));
}

#[test]
fn entropies() {
    let d = 6;
    let mut mixed: Mat<c64> = Mat::identity(d);
    for x in mixed.as_mut_slice() {
        *x = x.mul_real(1.0 / d as f64);
    }
    assert!((von_neumann(mixed.as_ref()).unwrap() - (d as f64).ln()).abs() < 1e-14);
    // a pure state
    let mut rng = Rng(41);
    let psi: Vec<c64> = (0..d).map(|_| rng.s()).collect();
    let nrm: f64 = psi.iter().map(|x| x.norm_sqr()).sum::<f64>().sqrt();
    let mut pure: Mat<c64> = Mat::zeros(d, d);
    for i in 0..d {
        for j in 0..d {
            pure.as_mut_slice()[i * d + j] = psi[i] * psi[j].conj() / (nrm * nrm);
        }
    }
    assert!(von_neumann(pure.as_ref()).unwrap().abs() < 1e-14);
    assert_eq!(entropy_of_spectrum(&[0.5, 0.5, 0.0, -1e-17]), 2f64.ln());
    // commuting diagonal states: D = sum r ln(r / s)
    let r: [f64; 4] = [0.5, 0.3, 0.2, 0.0];
    let s: [f64; 4] = [0.25, 0.25, 0.25, 0.25];
    let dm = |v: &[f64]| {
        let n = v.len();
        let mut m: Mat<f64> = Mat::zeros(n, n);
        for (i, &vi) in v.iter().enumerate() {
            m.as_mut_slice()[i * n + i] = vi;
        }
        m
    };
    let exact: f64 = r
        .iter()
        .zip(&s)
        .filter(|(a, _)| **a > 0.0)
        .map(|(a, b)| a * (a / b).ln())
        .sum();
    let got = relative_entropy(dm(&r).as_ref(), dm(&s).as_ref(), &RelEntOpts::new()).unwrap();
    assert!((got.value - exact).abs() < 1e-15 && got.kernel_weight == 0.0);
    assert!((got.bregman - exact).abs() < 1e-15);
    // support violation: rho has weight on ker sigma
    let got = relative_entropy(dm(&s).as_ref(), dm(&r).as_ref(), &RelEntOpts::new()).unwrap();
    assert!(got.value.is_infinite() && got.bregman.is_infinite() && got.kernel_weight == 0.25);
    // subset of the support is finite; unnormalised Bregman
    let r2 = [1.0, 0.0, 0.0, 0.0];
    let s2 = [0.3, 0.2, 0.0, 0.0];
    let got = relative_entropy(dm(&r2).as_ref(), dm(&s2).as_ref(), &RelEntOpts::new()).unwrap();
    assert!((got.value - (1.0f64 / 0.3).ln()).abs() < 1e-15);
    assert!((got.bregman - (got.value - 1.0 + 0.5)).abs() < 1e-15);
}

#[test]
fn block_split_and_spectra() {
    let mut rng = Rng(43);
    let b0: Mat<c64> = hermitian(&mut rng, 3);
    let tiny =
        Mat::from_row_major(3, 3, b0.as_slice().iter().map(|x| x * 1e-301).collect()).unwrap();
    let empty: Mat<c64> = Mat::zeros(2, 2);
    let r = block_split(&[b0.as_ref(), tiny.as_ref(), empty.as_ref()], &[2, 3, 1]).unwrap();
    assert_eq!(r.s_blocks[2], 0.0);
    // a NaN on a block diagonal (or anywhere in a block) is NonFinite, not p_a = NaN with Ok
    for (i, j) in [(1usize, 1usize), (0, 2)] {
        let mut bad = b0.clone();
        bad.as_mut_slice()[i * 3 + j] = c64::new(f64::NAN, 0.0);
        assert!(matches!(
            block_split(&[bad.as_ref(), empty.as_ref()], &[2, 1]),
            Err(DenseError::NonFinite { .. })
        ));
    }
    assert!(
        (r.s_blocks[1] - r.s_blocks[0]).abs() < 1e-13,
        "scaled block has the same entropy"
    );
    let total = r.h_p + r.s_within + r.a_mean;
    assert_eq!(r.s_total, total);
    assert!(r.s_total.is_finite());
    // spectrum of a state matrix: Gram vs SVD, and the sides agree
    let m: Mat<c64> = rng.mat(9, 4);
    let g = state_spectrum(m.as_ref(), SpectrumMethod::Gram).unwrap();
    let s = state_spectrum(m.as_ref(), SpectrumMethod::Svd).unwrap();
    let t = state_spectrum(m.adjoint().as_ref(), SpectrumMethod::Gram).unwrap();
    for ((a, b), c) in g.iter().zip(&s).zip(&t) {
        assert!((a - b).abs() < 1e-13 && (a - c).abs() < 1e-13);
    }
    let gm = gram_smaller(m.as_ref());
    assert_eq!((gm.rows(), gm.cols()), (4, 4));
    let _ = MatRef::from_slice(1, 1, &[1.0f64]).unwrap();
}

/// The 60 x 60 symmetric matrix of `tests/data/eigh-cluster60.hex` (a Ritz projection with a 40-fold eigenvalue
/// cluster near zero, about 1e-17 to 1e-16 against |H| = 4e-3), on which the QL with 30 sweeps per eigenvalue and the
/// sum-relative deflation test stopped (the first eigenvalue needs about 40).
fn cluster60() -> Mat<f64> {
    load_hex(include_str!("data/eigh-cluster60.hex"))
}

/// A symmetric matrix from its lower triangle in hex bit patterns (the `tests/data/eigh-*.hex` format).
fn load_hex(text: &str) -> Mat<f64> {
    let rows: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
    let n = rows.len();
    let mut a = vec![0.0f64; n * n];
    for (i, row) in rows.iter().enumerate() {
        let xs: Vec<f64> = row
            .split_whitespace()
            .map(|h| f64::from_bits(u64::from_str_radix(h, 16).unwrap()))
            .collect();
        assert_eq!(xs.len(), i + 1);
        for (j, &x) in xs.iter().enumerate() {
            a[i * n + j] = x;
            a[j * n + i] = x;
        }
    }
    Mat::from_row_major(n, n, a).unwrap()
}

/// eigh and eigvalsh agree bitwise; returns (max_k |H z_k - lambda_k z_k| / (u |H|_F), orth defect / u).
fn check_eigh<S: Scalar>(h: &Mat<S>, what: &str) -> (Vec<f64>, f64, f64) {
    let d = h.rows();
    let (ev, z) = eigh(h.as_ref()).unwrap_or_else(|e| panic!("{what}: {e}"));
    let vals = eigvalsh(h.as_ref()).unwrap_or_else(|e| panic!("{what}: {e}"));
    assert!(
        ev.iter()
            .zip(&vals)
            .all(|(a, b)| a.to_bits() == b.to_bits()),
        "{what}: values-only path bitwise"
    );
    assert!(ev.windows(2).all(|w| w[0] <= w[1]), "{what}: ascending");
    // the residual of H / c (c = max |h_ij|, so that nothing under- or overflows at extreme scales)
    let c = h.as_slice().iter().fold(0.0f64, |m, x| m.max(x.abs()));
    let c = if c > 0.0 { c } else { 1.0 };
    let hc = Mat::from_row_major(
        d,
        d,
        h.as_slice().iter().map(|x| x.mul_real(1.0 / c)).collect(),
    )
    .unwrap();
    let hz = mul(&hc, &z);
    let mut res = 0.0f64;
    for (k, &lam) in ev.iter().enumerate() {
        let r: f64 = (0..d)
            .map(|i| (hz.get(i, k) - z.get(i, k).mul_real(lam / c)).abs2())
            .sum::<f64>()
            .sqrt();
        res = res.max(r);
    }
    (ev, res / (U * fro(&hc)), orth_defect(&z) / U)
}

/// Rayleigh-Ritz matrices (d = 120, 103) and Gram matrices of the search directions (d = 60, 49, |H| about 1e-7 and
/// 5e-9, graded) of a block eigensolver, with 23 to 40 eigenvalues at rounding level, on which the QL stopped at 30
/// sweeps per eigenvalue; the first eigenvalue needs up to about 55.
#[test]
fn eigh_ritz_dumps() {
    for (name, text, tiny) in [
        ("ritz120", include_str!("data/eigh-ritz120.hex"), 23usize),
        ("ritz103", include_str!("data/eigh-ritz103.hex"), 40),
        ("pgram60", include_str!("data/eigh-pgram60.hex"), 30),
        ("pgram49", include_str!("data/eigh-pgram49.hex"), 40),
    ] {
        let h = load_hex(text);
        let d = h.rows();
        let (ev, res, orth) = check_eigh(&h, name);
        let norm = ev.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        assert_eq!(
            ev.iter().filter(|x| x.abs() <= 1e-12 * norm).count(),
            tiny,
            "{name}"
        );
        assert!(
            res <= 10.0 * d as f64 && orth <= 10.0 * d as f64,
            "{name}: residual {res} u|H|, orth {orth} u"
        );
        let hc: Mat<c64> = Mat::from_row_major(
            d,
            d,
            h.as_slice().iter().map(|&x| c64::from_real(x)).collect(),
        )
        .unwrap();
        let (evc, resc, orthc) = check_eigh(&hc, name);
        assert!(resc <= 10.0 * d as f64 && orthc <= 10.0 * d as f64);
        for (a, b) in ev.iter().zip(&evc) {
            assert!((a - b).abs() <= 10.0 * d as f64 * U * norm, "{name} c64");
        }
    }
}

#[test]
fn eigh_tiny_cluster() {
    // the recorded failure: |H| about 4e-3, 40 eigenvalues of magnitude at most 3e-15 (39 below 1.3e-16), 20 between
    // 1e-6 and |H|. Residual bounds of 16 u |H|_F (measured: up to 10), far inside the documented 10 d u |H|.
    let h = cluster60();
    let (ev, res, orth) = check_eigh(&h, "cluster60");
    let norm = ev.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    assert_eq!(ev.iter().filter(|x| x.abs() <= 1e-12 * norm).count(), 40);
    assert!(
        res <= 16.0 && orth <= 10.0 * 60.0,
        "cluster60: residual {res} u|H|, orth {orth} u"
    );
    // the same matrix as c64 (real entries): the same values
    let hc: Mat<c64> = Mat::from_row_major(
        60,
        60,
        h.as_slice().iter().map(|&x| c64::from_real(x)).collect(),
    )
    .unwrap();
    let (evc, resc, orthc) = check_eigh(&hc, "cluster60 c64");
    assert!(
        resc <= 16.0 && orthc <= 10.0 * 60.0,
        "cluster60 c64: {resc} {orthc}"
    );
    for (a, b) in ev.iter().zip(&evc) {
        assert!((a - b).abs() <= 60.0 * U * norm);
    }
    // synthetic: rank-r Gram matrices A A^H (d - r exact zeros, computed at rounding level), real and complex,
    // and the same with a 1e-17 cluster added on the null space; also scaled to the extremes
    let mut rng = Rng(91);
    for (d, r) in [(60usize, 20usize), (40, 1), (64, 63), (33, 8)] {
        let a: Mat<f64> = rng.mat(d, r);
        let g = mul(&a, &a.adjoint());
        let (ev, res, orth) = check_eigh(&g, "gram f64");
        let norm = ev[d - 1];
        assert_eq!(ev.iter().filter(|x| x.abs() <= 1e-13 * norm).count(), d - r);
        assert!(
            res <= 16.0 && orth <= 10.0 * d as f64,
            "gram f64 {d} {r}: {res} {orth}"
        );
        let ac: Mat<c64> = rng.mat(d, r);
        let gc = mul(&ac, &ac.adjoint());
        let (_, res, orth) = check_eigh(&gc, "gram c64");
        assert!(
            res <= 16.0 && orth <= 10.0 * d as f64,
            "gram c64 {d} {r}: {res} {orth}"
        );
        for s in [1e-300, 1e290] {
            let gs =
                Mat::from_row_major(d, d, g.as_slice().iter().map(|x| x * s).collect()).unwrap();
            let (_, res, orth) = check_eigh(&gs, "gram scaled");
            assert!(
                res <= 16.0 && orth <= 10.0 * d as f64,
                "gram x {s:e}: {res} {orth}"
            );
        }
    }
    // an all-zero eigenvalue cluster plus tiny noise: B = A A^T + 1e-17 N (N symmetric random)
    let (d, r) = (60usize, 20usize);
    let a: Mat<f64> = rng.mat(d, r);
    let mut g = mul(&a, &a.adjoint());
    for i in 0..d {
        for j in 0..=i {
            let x = 1e-17 * rng.next();
            g.as_mut_slice()[i * d + j] += x;
            if i != j {
                g.as_mut_slice()[j * d + i] += x;
            }
        }
    }
    let (_, res, orth) = check_eigh(&g, "gram + noise");
    assert!(
        res <= 16.0 && orth <= 10.0 * d as f64,
        "gram + noise: {res} {orth}"
    );
}
