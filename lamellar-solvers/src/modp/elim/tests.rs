//! Exact oracles (planted rank and torsion, simplicial complexes, graph incidence) and the elimination tests.

use super::*;
use crate::modp::field::{Barrett31, Mersenne61, Mont64, P61, PrimeField, Sampler};
use crate::modp::spmm::SpmmModp;

/// Naive dense rank mod p (independent of the library's elimination code).
pub(crate) fn naive_rank(d: &[Vec<i64>], p: u64) -> usize {
    let mut a: Vec<Vec<u64>> = d
        .iter()
        .map(|r| r.iter().map(|&x| x.rem_euclid(p as i64) as u64).collect())
        .collect();
    let (n, c) = (a.len(), a.first().map_or(0, |r| r.len()));
    let mm = |x: u64, y: u64| (x as u128 * y as u128 % p as u128) as u64;
    let pw = |mut b: u64, mut e: u64| {
        let mut r = 1u64;
        while e > 0 {
            if e & 1 == 1 {
                r = mm(r, b);
            }
            b = mm(b, b);
            e >>= 1;
        }
        r
    };
    let mut rank = 0;
    for col in 0..c {
        let Some(piv) = (rank..n).find(|&r| a[r][col] != 0) else {
            continue;
        };
        a.swap(piv, rank);
        let inv = pw(a[rank][col], p - 2);
        for r in 0..n {
            if r != rank && a[r][col] != 0 {
                let fct = mm(a[r][col], inv);
                for j in col..c {
                    let t = mm(fct, a[rank][j]);
                    a[r][j] = (a[r][j] + p - t) % p;
                }
            }
        }
        rank += 1;
    }
    rank
}

/// `A = P diag(d) Q` with `P`, `Q` products of seeded sparse unit-triangular elementary operations (determinant 1
/// over Z), `d` = 1 on the first `r` positions except the `torsion` entries `(k, q)` (d_k = q), 0 elsewhere. The
/// integer rank is `r`; mod `q` it drops by the number of torsion entries with that `q`.
pub(crate) fn planted(
    nrows: usize,
    ncols: usize,
    r: usize,
    seed: u64,
    torsion: &[(usize, i64)],
    ops: usize,
) -> CsrMatrix<i64> {
    let s = Sampler::new(seed);
    let mut a = vec![vec![0i64; ncols]; nrows];
    // spread the diagonal over random positions so the structure is not trivially triangular
    for (k, row) in a.iter_mut().enumerate().take(r.min(ncols)) {
        row[k] = torsion.iter().find(|t| t.0 == k).map_or(1, |t| t.1);
    }
    for t in 0..ops {
        // row op: row_i += c * row_j
        let i = (s.raw(1, t as u64, 0) % nrows as u64) as usize;
        let j = (s.raw(1, t as u64, 1) % nrows as u64) as usize;
        let c = if s.raw(1, t as u64, 2) & 1 == 1 {
            1
        } else {
            -1
        };
        if i != j {
            let rj = a[j].clone();
            for (x, y) in a[i].iter_mut().zip(rj) {
                *x += c * y;
            }
        }
        // column op
        let i = (s.raw(2, t as u64, 0) % ncols as u64) as usize;
        let j = (s.raw(2, t as u64, 1) % ncols as u64) as usize;
        let c = if s.raw(2, t as u64, 2) & 1 == 1 {
            1
        } else {
            -1
        };
        if i != j {
            for row in a.iter_mut() {
                row[i] += c * row[j];
            }
        }
    }
    // a random row and column permutation
    let mut rp: Vec<usize> = (0..nrows).collect();
    rp.sort_by_key(|&i| s.raw(3, i as u64, 0));
    let mut cp: Vec<usize> = (0..ncols).collect();
    cp.sort_by_key(|&j| s.raw(4, j as u64, 0));
    let d: Vec<Vec<i64>> = rp
        .iter()
        .map(|&i| cp.iter().map(|&j| a[i][j]).collect())
        .collect();
    CsrMatrix::from_dense(&d, ncols)
}

/// Boundary matrix `d_k` (k-faces -> (k-1)-faces) of a simplicial complex given by its k-faces and (k-1)-faces
/// (sorted vertex lists): rows are (k-1)-faces, columns k-faces.
pub(crate) fn boundary(lower: &[Vec<u32>], upper: &[Vec<u32>]) -> CsrMatrix<i64> {
    let mut t = Vec::new();
    for (j, s) in upper.iter().enumerate() {
        for k in 0..s.len() {
            let mut f = s.clone();
            f.remove(k);
            if let Some(i) = lower.iter().position(|x| *x == f) {
                t.push((i as u32, j as u32, if k % 2 == 0 { 1i64 } else { -1 }));
            }
        }
    }
    CsrMatrix::from_triplets(lower.len(), upper.len(), t, |a, b| a + b, |a| a == 0)
        .unwrap_or_default()
}

/// All k-subsets of 0..n.
pub(crate) fn subsets(n: u32, k: usize) -> Vec<Vec<u32>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    fn rec(n: u32, k: usize, start: u32, cur: &mut Vec<u32>, out: &mut Vec<Vec<u32>>) {
        if cur.len() == k {
            out.push(cur.clone());
            return;
        }
        for v in start..n {
            cur.push(v);
            rec(n, k, v + 1, cur, out);
            cur.pop();
        }
    }
    rec(n, k, 0, &mut cur, &mut out);
    out
}

/// The 6-vertex real projective plane: its vertices, edges and triangles.
#[allow(clippy::type_complexity)]
pub(crate) fn rp2() -> (Vec<Vec<u32>>, Vec<Vec<u32>>, Vec<Vec<u32>>) {
    let tri: Vec<Vec<u32>> = [
        [1, 2, 4],
        [1, 2, 6],
        [1, 3, 5],
        [1, 3, 6],
        [1, 4, 5],
        [2, 3, 4],
        [2, 3, 5],
        [2, 5, 6],
        [3, 4, 6],
        [4, 5, 6],
    ]
    .iter()
    .map(|t| t.iter().map(|v| v - 1).collect())
    .collect();
    (subsets(6, 1), subsets(6, 2), tri)
}

fn check_all_routes<F: PrimeField>(f: F, a: &CsrMatrix<i64>, want: u64)
where
    F::Elem: ModpValue<F>,
{
    let af = a.to_field(&f);
    assert_eq!(rank(&af, &f).unwrap(), want, "rank, p = {}", f.modulus());
    assert_eq!(incremental_echelon(&af, &f).unwrap().rank as u64, want);
    if let Ok(s) = a.to_small::<i32>() {
        assert_eq!(rank(&s, &f).unwrap(), want);
    }
    for dedup in [false, true] {
        for pivot in [
            PivotRule::LightColumn,
            PivotRule::Markowitz { candidates: 7 },
        ] {
            for (small, max) in [(0u64, 0u64), (50, 0), (1 << 20, 1 << 20)] {
                let o = StructuredOpts {
                    dedup,
                    pivot,
                    dense_small: small,
                    dense_max: max,
                    track_indices: true,
                    par: dedup,
                    ..Default::default()
                };
                let rep = structured_rank(&af, &f, &o, &mut OwnDense::default()).unwrap();
                assert_eq!(rep.rank, want, "structured {dedup} {pivot:?} {small}");
                // the pivots are a nonsingular submatrix
                let piv = rep.pivots.unwrap();
                let d = a.to_dense(0);
                let sub: Vec<Vec<i64>> = piv
                    .iter()
                    .map(|&(r, _)| {
                        piv.iter()
                            .map(|&(_, c)| d[r as usize][c as usize])
                            .collect()
                    })
                    .collect();
                assert_eq!(naive_rank(&sub, f.modulus()) as u64, want, "pivot block");
            }
        }
    }
    let o = StructuredOpts {
        fill_limit: 1,
        dense_small: 0,
        dense_max: 0,
        ..Default::default()
    };
    assert_eq!(
        structured_rank(&af, &f, &o, &mut OwnDense::default())
            .unwrap()
            .rank,
        want
    );
}

#[test]
fn planted_rank_all_routes() {
    for seed in 1..12u64 {
        let (m, n) = (30 + seed as usize, 45 - seed as usize);
        let r = (seed as usize * 3) % m.min(n);
        let a = planted(m, n, r, seed, &[], 60);
        assert_eq!(naive_rank(&a.to_dense(0), P61), r);
        check_all_routes(Mont64::new(P61).unwrap(), &a, r as u64);
        check_all_routes(Mersenne61, &a, r as u64);
        check_all_routes(Barrett31::new(5).unwrap(), &a, r as u64);
    }
}

#[test]
fn planted_torsion() {
    let a = planted(40, 40, 30, 7, &[(3, 7), (11, 7), (5, 3)], 80);
    for p in [P61, 101, 5] {
        assert_eq!(naive_rank(&a.to_dense(0), p), 30, "p {p}");
    }
    assert_eq!(naive_rank(&a.to_dense(0), 7), 28);
    assert_eq!(naive_rank(&a.to_dense(0), 3), 29);
    check_all_routes(Barrett31::new(7).unwrap(), &a, 28);
    check_all_routes(Barrett31::new(3).unwrap(), &a, 29);
    check_all_routes(Mont64::new(P61).unwrap(), &a, 30);
}

#[test]
fn complexes() {
    // the boundary of the 5-simplex (a 4-sphere): ranks of d_k are C(5, k) for k = 1..5 over every field
    let faces: Vec<Vec<Vec<u32>>> = (1..=6).map(|k| subsets(6, k)).collect();
    let want = [5u64, 10, 10, 5, 1];
    for k in 1..=5 {
        let d = boundary(&faces[k - 1], &faces[k]);
        // delta^2 = 0
        if k >= 2 {
            let d0 = boundary(&faces[k - 2], &faces[k - 1]);
            let f = Mersenne61;
            let x: Vec<u64> = (0..d.ncols as u64)
                .map(|i| Sampler::new(1).elem(&f, 0, i, 0))
                .collect();
            let mut y = vec![0u64; d.nrows];
            d.to_field(&f).spmm(&f, 1, &x, &mut y, false).unwrap();
            let mut z = vec![0u64; d0.nrows];
            d0.to_field(&f).spmm(&f, 1, &y, &mut z, false).unwrap();
            assert!(z.iter().all(|&v| v == 0));
        }
        if k <= 4 {
            // the sphere has no 5-face (the 6-vertex top simplex is not part of the boundary)
            check_all_routes(Barrett31::new(2_147_483_647).unwrap(), &d, want[k - 1]);
            check_all_routes(Mont64::new(3).unwrap(), &d, want[k - 1]);
        }
    }
    // RP^2: H_1 = Z/2, so rank d_2 is 9 mod 2 and 10 mod odd primes; rank d_1 = 5
    let (v, e, t) = rp2();
    for edge in &e {
        assert_eq!(
            t.iter()
                .filter(|tr| edge.iter().all(|x| tr.contains(x)))
                .count(),
            2
        );
    }
    let d1 = boundary(&v, &e);
    let d2 = boundary(&e, &t);
    assert_eq!(naive_rank(&d2.to_dense(0), 2), 9);
    assert_eq!(naive_rank(&d2.to_dense(0), 3), 10);
    check_all_routes(Mont64::new(P61).unwrap(), &d2, 10);
    check_all_routes(Barrett31::new(3).unwrap(), &d2, 10);
    check_all_routes(Mont64::new(P61).unwrap(), &d1, 5);
    // graph incidence: rank = vertices - components over every field
    let s = Sampler::new(3);
    let nv = 50u32;
    let edges: Vec<Vec<u32>> = (0..60)
        .map(|i| {
            let a = (s.raw(0, i, 0) % 25) as u32; // two components: 0..25 and 25..50
            let b = (s.raw(0, i, 1) % 25) as u32;
            let off = if i % 2 == 0 { 0 } else { 25 };
            let (x, y) = (a.min(b) + off, a.max(b) + off);
            vec![x, if x == y { y + 1 } else { y }]
        })
        .collect();
    let mut edges = edges;
    edges.sort();
    edges.dedup();
    let verts = (0..nv).map(|v| vec![v]).collect::<Vec<_>>();
    let inc = boundary(&verts, &edges);
    let r = naive_rank(&inc.to_dense(0), P61) as u64;
    check_all_routes(Barrett31::new(5).unwrap(), &inc, r);
    check_all_routes(Mersenne61, &inc, r);
}

#[test]
fn echelon_pivots_reference_rule() {
    // the reference rule: sparsest rows first, lightest column, ties by index
    let a = CsrMatrix::from_dense(
        &[
            vec![1i64, 1, 0],
            vec![0, 0, 5],
            vec![2, 2, 0],
            vec![1, 0, 1],
        ],
        3,
    );
    let f = Mont64::new(P61).unwrap();
    let e = incremental_echelon(&a.to_small::<i32>().unwrap(), &f).unwrap();
    assert_eq!(e.rank, 3);
    // row 1 (one entry) first, pivot col 2; then rows 0, 2, 3 (two entries each) in order
    assert_eq!(e.pivot_rows, vec![1, 0, 3]);
    assert_eq!(e.pivot_cols, vec![2, 1, 0]);
    // [[1,1],[1,4]] has rank 1 mod 3 and 2 mod 2^61 - 1
    let b = CsrMatrix::from_dense(&[vec![1i64, 1], vec![1, 4]], 2);
    assert_eq!(
        incremental_echelon(&b.to_small::<i32>().unwrap(), &Barrett31::new(3).unwrap())
            .unwrap()
            .rank,
        1
    );
    assert_eq!(
        incremental_echelon(&b.to_small::<i32>().unwrap(), &f)
            .unwrap()
            .rank,
        2
    );
}

#[test]
fn kernels_both_routes() {
    for seed in 1..6u64 {
        let a = planted(25, 33, 11 + seed as usize, seed, &[], 40);
        for p in [P61, 7] {
            let f = Mont64::new(p).unwrap();
            let KernelResult {
                rank: r1,
                rank_cert: lb1,
                kernel_cert: k1,
            } = kernel_certificate(
                &a.to_small::<i32>().unwrap(),
                &f,
                KernelRoute::DenseRref,
                false,
            )
            .unwrap();
            let KernelResult {
                rank: r2,
                rank_cert: lb2,
                kernel_cert: k2,
            } = kernel_certificate(
                &a.to_small::<i32>().unwrap(),
                &f,
                KernelRoute::IncrementalEchelon,
                true,
            )
            .unwrap();
            assert_eq!(r1, r2);
            assert_eq!(k1, k2, "the RREF kernel basis is canonical");
            for c in [&lb1, &lb2, &k1] {
                let v = crate::modp::cert::verify(&a, c).unwrap();
                assert!(!v.lower_p.is_empty() || !v.upper_p.is_empty());
            }
            let Certificate::KernelModp { vectors, .. } = &k1 else {
                panic!()
            };
            assert_eq!(vectors.len() as u64, 33 - r1);
        }
    }
}

#[test]
fn rank_certificate_verifies() {
    let a = planted(60, 50, 37, 9, &[], 120);
    let f = Mersenne61;
    let s: CsrMatrix<i32> = a.to_small().unwrap();
    let (r, c) = rank_certificate(&s, &f, &StructuredOpts::default()).unwrap();
    assert_eq!(r, 37);
    let v = crate::modp::cert::verify(&a, &c).unwrap();
    assert_eq!(v.lower_q, Some(37));
    assert_eq!(v.lower_p, vec![(P61, 37)]);
}
