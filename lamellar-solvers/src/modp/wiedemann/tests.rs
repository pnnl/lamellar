//! Serial tests of the Wiedemann route: ranks against an exact oracle (never above it), the adversarial cases of the
//! diagonal preconditioner, minimal polynomials, early termination, resume, and the butterfly network.

use super::operator::{
    blocks, network_serial, partner, remote_partner_runs, stage_crosses, stages,
};
use super::*;
use crate::comm::SerialComm;
use crate::modp::elim::tests::{naive_rank, planted};
use crate::modp::field::{Barrett31, Mont64};
use crate::sparse::CsrMatrix;

const P_BIG: u64 = 4_611_686_018_427_387_847; // 2^62 - 57, prime

fn sm(a: &CsrMatrix<i64>) -> CsrMatrix<i32> {
    a.to_small::<i32>().unwrap()
}

fn dense_of(a: &CsrMatrix<i64>) -> Vec<Vec<i64>> {
    a.to_dense(0)
}

fn wrank<F: PrimeField>(f: F, a: &CsrMatrix<i64>, pre: Preconditioner, seed: u64, b: usize) -> u64 {
    let mut op = RankOperator::serial(
        sm(a),
        f,
        RankOperatorOpts::default()
            .with_precond(pre)
            .with_precond_seed(seed)
            .with_width(b)
            .with_par(false),
    )
    .unwrap();
    let opts = WiedemannOpts::new(Target::Rank)
        .with_blocks(b, b)
        .with_seed(seed ^ 0x55);
    match block_wiedemann(&mut op, &mut SerialComm, &opts) {
        Ok(Outcome {
            result: MinPolyOrRank::Rank { rank, .. },
            ..
        }) => rank,
        Ok(_) => panic!("not a rank"),
        // a singular generator (possible over tiny fields) reads as no information: rank 0 is a valid lower bound
        Err(ModpError::Method(ModpFailure::NotConverged { .. })) => 0,
        Err(e) => panic!("{e}"),
    }
}

fn from_rows(rows: &[&[i64]]) -> CsrMatrix<i64> {
    let d: Vec<Vec<i64>> = rows.iter().map(|r| r.to_vec()).collect();
    {
        let nc = d.first().map_or(0, |r| r.len());
        CsrMatrix::from_dense(&d, nc)
    }
}

#[test]
fn planted_ranks_match_the_oracle() {
    let f = Mont64::new(P_BIG).unwrap();
    for (k, &(m, n, r)) in [
        (12, 20, 7),
        (20, 12, 9),
        (16, 16, 16),
        (30, 25, 0),
        (33, 40, 21),
        (1, 5, 1),
        (5, 1, 1),
    ]
    .iter()
    .enumerate()
    {
        let a = planted(m, n, r, 100 + k as u64, &[], 3 * (m + n));
        let want = naive_rank(&dense_of(&a), P_BIG) as u64;
        for pre in [Preconditioner::Diagonal, Preconditioner::Butterfly] {
            for b in [1, 3, 8] {
                assert_eq!(
                    wrank(f, &a, pre, 7 + b as u64, b),
                    want,
                    "{m}x{n} r={r} {pre:?} b={b}"
                );
            }
        }
    }
}

#[test]
fn torsion_never_above_and_exact_for_good_primes() {
    let a = planted(18, 24, 12, 5, &[(3, 7), (8, 7)], 120);
    for p in [7u64, 11, 101, 65_521] {
        let f = Barrett31::new(p).unwrap();
        let want = naive_rank(&dense_of(&a), p) as u64;
        let mut hits = 0;
        for seed in 0..12 {
            let r = wrank(f, &a, Preconditioner::Diagonal, seed, 4);
            assert!(r <= want, "p={p}: {r} > {want}");
            hits += u64::from(r == want);
        }
        if p >= 101 {
            assert!(hits >= 10, "p={p}: exact in {hits}/12");
        }
    }
}

/// The adversarial cases against `D1 A D2 A^T`: zero first row, equal and dependent leading rows, a nilpotent
/// matrix. A field large enough that the failure probability is negligible: the rank must be exact.
#[test]
fn diagonal_adversarial_cases() {
    let f = Mont64::new(P_BIG).unwrap();
    let cases: Vec<(CsrMatrix<i64>, u64)> = vec![
        (from_rows(&[&[0, 0, 0], &[1, 2, 3], &[4, 5, 6]]), 2),
        (from_rows(&[&[1, 2, 3], &[1, 2, 3], &[0, 1, 1]]), 2),
        (
            from_rows(&[&[1, 2, 3], &[2, 4, 6], &[3, 6, 9], &[0, 0, 1]]),
            2,
        ),
        (from_rows(&[&[0, 0], &[1, 0]]), 1),
        (from_rows(&[&[1, 1], &[1, 1]]), 1),
        (from_rows(&[&[1, 2]]), 1),
        (from_rows(&[&[0, 0, 0], &[0, 0, 0]]), 0),
    ];
    for (a, want) in &cases {
        for pre in [Preconditioner::Diagonal, Preconditioner::Butterfly] {
            for seed in 0..4 {
                assert_eq!(
                    wrank(f, a, pre, seed, 2),
                    *want,
                    "{:?} {pre:?}",
                    a.to_dense(0)
                );
            }
        }
    }
}

/// The F_3 example `[[1,1],[1,1]]`: `A D2 A^T = (d_1 + d_2) J` vanishes when `d_1 + d_2 = 0` (probability 1/2
/// over F_3^*), so the rank can read low; it must never read above 1. The isotropic row `[1 2]` over F_5:
/// `A A^T = 5 = 0` (so `D2` is required); with `D2`, `d_1 + 4 d_2 = 0` iff `d_1 = d_2` (probability 1/4).
#[test]
fn tiny_fields_are_one_sided() {
    let f3 = Barrett31::new(3).unwrap();
    let a = from_rows(&[&[1, 1], &[1, 1]]);
    let mut seen = [0u32; 3];
    for seed in 0..64 {
        let r = wrank(f3, &a, Preconditioner::Diagonal, seed, 1);
        assert!(r <= 1);
        seen[r as usize] += 1;
    }
    assert!(seen[1] > 0, "F_3: never exact in 64 seeds");
    let f5 = Barrett31::new(5).unwrap();
    let a = from_rows(&[&[1, 2]]);
    // without D2 the product vanishes identically
    assert_eq!((1 + 2 * 2) % 5, 0);
    let mut exact = 0;
    for seed in 0..64 {
        let r = wrank(f5, &a, Preconditioner::Diagonal, seed, 1);
        assert!(r <= 1);
        exact += u32::from(r == 1);
    }
    assert!(
        exact > 32,
        "F_5 isotropic row: exact in {exact}/64 (expected about 48)"
    );
}

/// A dense square test operator `B` (serial).
struct DenseOp {
    f: Mont64,
    b: Vec<Vec<u64>>,
}

impl DistOperator for DenseOp {
    fn global_len(&self) -> u64 {
        self.b.len() as u64
    }
    fn local_range(&self) -> Range<u64> {
        0..self.b.len() as u64
    }
}

impl ModpOperator<Mont64> for DenseOp {
    type Error = OperatorError;
    fn field(&self) -> &Mont64 {
        &self.f
    }
    fn apply(&mut self, x: &[u64], y: &mut [u64]) -> Result<(), OperatorError> {
        self.apply_block(1, x, y)
    }
    fn apply_block(&mut self, w: usize, x: &[u64], y: &mut [u64]) -> Result<(), OperatorError> {
        let f = self.f;
        let n = self.b.len();
        for i in 0..n {
            for k in 0..w {
                let mut s = f.zero();
                for j in 0..n {
                    s = f.add(s, f.mul(f.from_u64(self.b[i][j]), x[j * w + k]));
                }
                y[i * w + k] = s;
            }
        }
        Ok(())
    }
}

/// [`DenseOp`] with `apply` only: the default `apply_block` (the column loop).
struct ApplyOnly(DenseOp);

impl DistOperator for ApplyOnly {
    fn global_len(&self) -> u64 {
        self.0.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.0.local_range()
    }
}

impl ModpOperator<Mont64> for ApplyOnly {
    type Error = OperatorError;
    fn field(&self) -> &Mont64 {
        &self.0.f
    }
    fn apply(&mut self, x: &[u64], y: &mut [u64]) -> Result<(), OperatorError> {
        self.0.apply(x, y)
    }
}

#[test]
fn apply_block_default_override_and_apply_via_block_agree() {
    let f = Mont64::new(P_BIG).unwrap();
    let b = companion(&[5, 2, 0, 7], P_BIG);
    let n = b.len();
    let a = planted(9, 13, 5, 3, &[], 30);
    for w in [1usize, 2, 3, 5] {
        let x: Vec<u64> = (0..n * w).map(|i| f.from_u64(i as u64 * 977 + 3)).collect();
        // an override (DenseOp) and the default column loop (ApplyOnly): the same result
        let mut d = DenseOp { f, b: b.clone() };
        assert!(check_apply_block(&mut d, &mut SerialComm, w, &x).unwrap());
        let mut y1 = vec![f.zero(); n * w];
        let mut y2 = vec![f.zero(); n * w];
        d.apply_block(w, &x, &mut y1).unwrap();
        let mut ao = ApplyOnly(DenseOp { f, b: b.clone() });
        ao.apply_block(w, &x, &mut y2).unwrap();
        assert_eq!(y1, y2, "w = {w}");
        // apply through a block of width w
        let mut y3 = vec![f.zero(); n];
        apply_via_block(&mut d, w, &x[..n], &mut y3).unwrap();
        let mut y4 = vec![f.zero(); n];
        d.apply(&x[..n], &mut y4).unwrap();
        assert_eq!(y3, y4);
        // RankOperator: any b, for every width it was built for
        for width in [1usize, 2, 4] {
            for pre in [Preconditioner::Diagonal, Preconditioner::Butterfly] {
                let mut op = RankOperator::serial(
                    sm(&a),
                    f,
                    RankOperatorOpts::default()
                        .with_precond(pre)
                        .with_precond_seed(3)
                        .with_width(width)
                        .with_par(false),
                )
                .unwrap();
                let m = op.global_len() as usize;
                let xr: Vec<u64> = (0..m * w).map(|i| f.from_u64(i as u64 * 31 + 1)).collect();
                assert!(
                    check_apply_block(&mut op, &mut SerialComm, w, &xr).unwrap(),
                    "RankOperator width {width}, b = {w}, {pre:?}"
                );
            }
        }
    }
    // a wrong length is a Shape error (agreed), not a panic
    let mut d = DenseOp { f, b };
    assert!(matches!(
        check_apply_block(&mut d, &mut SerialComm, 2, &[0u64; 3]),
        Err(ModpError::Shape { .. })
    ));
}

fn companion(c: &[u64], p: u64) -> Vec<Vec<u64>> {
    // monic x^d + c_{d-1} x^{d-1} + ... + c_0
    let d = c.len();
    let mut m = vec![vec![0u64; d]; d];
    for i in 1..d {
        m[i][i - 1] = 1;
    }
    for i in 0..d {
        m[i][d - 1] = (p - c[i] % p) % p;
    }
    m
}

fn block_diag(a: &[Vec<Vec<u64>>]) -> Vec<Vec<u64>> {
    let n: usize = a.iter().map(|b| b.len()).sum();
    let mut m = vec![vec![0u64; n]; n];
    let mut o = 0;
    for b in a {
        for (i, r) in b.iter().enumerate() {
            for (j, &v) in r.iter().enumerate() {
                m[o + i][o + j] = v;
            }
        }
        o += b.len();
    }
    m
}

fn pmul(a: &[u64], b: &[u64], p: u64) -> Vec<u64> {
    let mut r = vec![0u64; a.len() + b.len() - 1];
    for (i, &x) in a.iter().enumerate() {
        for (j, &y) in b.iter().enumerate() {
            r[i + j] = ((r[i + j] as u128 + x as u128 * y as u128) % p as u128) as u64;
        }
    }
    r
}

#[test]
fn minimal_polynomials() {
    let p = P_BIG;
    let f = Mont64::new(p).unwrap();
    // f1 = x^3 + 2x + 5, f2 = (x - 1)^2 = x^2 - 2x + 1, f3 = x (nilpotent part), f1 repeated
    let f1 = [5u64, 2, 0];
    let f2 = [1u64, p - 2];
    let b = block_diag(&[
        companion(&f1, p),
        companion(&f2, p),
        vec![vec![0]],
        companion(&f1, p),
    ]);
    let mut want = pmul(&[5, 2, 0, 1], &[1, p - 2, 1], p);
    want = pmul(&want, &[0, 1], p);
    for bs in [1usize, 2, 4] {
        let mut op = DenseOp { f, b: b.clone() };
        let opts = WiedemannOpts::new(Target::MinPoly)
            .with_blocks(bs, bs)
            .with_seed(3);
        let r = block_wiedemann(&mut op, &mut SerialComm, &opts)
            .unwrap()
            .result;
        match r {
            MinPolyOrRank::MinPoly { coeffs, .. } => assert_eq!(coeffs, want, "b = {bs}"),
            _ => panic!(),
        }
    }
}

#[test]
fn early_termination_is_recorded_and_agrees() {
    let f = Mont64::new(P_BIG).unwrap();
    let a = planted(40, 60, 9, 42, &[], 300);
    let mut op = RankOperator::serial(
        sm(&a),
        f,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Diagonal)
            .with_precond_seed(1)
            .with_width(4)
            .with_par(false),
    )
    .unwrap();
    let opts = WiedemannOpts::new(Target::Rank)
        .with_blocks(4, 4)
        .with_stable_steps(4);
    let out = block_wiedemann(&mut op, &mut SerialComm, &opts).unwrap();
    let (r, st) = (out.result, out.stats.counts);
    assert!(st.early);
    assert!(st.steps < opts.full_length(40));
    assert!(matches!(r, MinPolyOrRank::Rank { rank: 9, .. }));
}

#[test]
fn resume_from_a_cursor_gives_the_same_sequence() {
    let f = Mont64::new(P_BIG).unwrap();
    let a = planted(14, 17, 10, 9, &[], 80);
    let opts = WiedemannOpts::new(Target::Rank)
        .with_blocks(3, 3)
        .with_seed(5);
    let mut op = RankOperator::serial(
        sm(&a),
        f,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Butterfly)
            .with_precond_seed(2)
            .with_width(3)
            .with_par(false),
    )
    .unwrap();
    let mut cursor = None;
    let full = sequence(&mut op, &mut SerialComm, &opts, 0..3, None, |_, _, st| {
        if st.step == 6 {
            assert_eq!(
                st.cursor(),
                SequenceCursor::new(7, st.iterate(), st.terms.unwrap_or(&[]).to_vec())
            );
            cursor = Some(Start::new(st.cursor(), st.counts().clone()));
        }
        Ok(())
    })
    .unwrap();
    let full_counts = full.stats.counts.clone();
    let full = full.result.unwrap();
    let c = cursor.unwrap();
    let mut op2 = RankOperator::serial(
        sm(&a),
        f,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Butterfly)
            .with_precond_seed(2)
            .with_width(3)
            .with_par(false),
    )
    .unwrap();
    let resumed = sequence(
        &mut op2,
        &mut SerialComm,
        &opts,
        0..3,
        Some(c.clone()),
        |_, _, _| Ok(()),
    )
    .unwrap();
    assert!(resumed.resumed);
    // the counts continue exactly
    assert_eq!(resumed.stats.counts, full_counts);
    let resumed = resumed.result.unwrap();
    assert_eq!(full, resumed);
    // a corrupted iterate is refused before the run continues
    let mut bad = c;
    bad.cursor.x[0] = (bad.cursor.x[0] + 1) % P_BIG;
    let mut op3 = RankOperator::serial(
        sm(&a),
        f,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Butterfly)
            .with_precond_seed(2)
            .with_width(3)
            .with_par(false),
    )
    .unwrap();
    assert!(matches!(
        sequence(
            &mut op3,
            &mut SerialComm,
            &opts,
            0..3,
            Some(bad),
            |_, _, _| Ok(())
        ),
        Err(ModpError::InvalidInput(_))
    ));
}

#[test]
fn callback_and_operator_errors() {
    let f = Mont64::new(P_BIG).unwrap();
    let a = planted(6, 6, 3, 1, &[], 10);
    let opts = WiedemannOpts::new(Target::Rank).with_blocks(2, 2);
    let mut op = RankOperator::serial(
        sm(&a),
        f,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Diagonal)
            .with_precond_seed(0)
            .with_width(2)
            .with_par(false),
    )
    .unwrap();
    let r = sequence(&mut op, &mut SerialComm, &opts, 0..2, None, |_, _, st| {
        if st.step == 2 {
            Err("stop".into())
        } else {
            Ok(())
        }
    });
    assert!(matches!(r, Err(ModpError::Callback(_))));
    // the operator built for width 2, driven with width 1: any width is accepted (zero-padded columns)
    let mut op = RankOperator::serial(
        sm(&a),
        f,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Diagonal)
            .with_precond_seed(0)
            .with_width(2)
            .with_par(false),
    )
    .unwrap();
    let r = sequence(
        &mut op,
        &mut SerialComm,
        &opts,
        0..1,
        None,
        |_, _, _| Ok(()),
    );
    let mut op1 = RankOperator::serial(
        sm(&a),
        f,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Diagonal)
            .with_precond_seed(0)
            .with_width(1)
            .with_par(false),
    )
    .unwrap();
    let r1 = sequence(&mut op1, &mut SerialComm, &opts, 0..1, None, |_, _, _| {
        Ok(())
    });
    assert_eq!(r.unwrap().result, r1.unwrap().result);
    let opts = WiedemannOpts::new(Target::Rank).with_blocks(0, 2);
    let mut op = RankOperator::serial(
        sm(&planted(3, 3, 1, 1, &[], 2)),
        f,
        RankOperatorOpts::default()
            .with_precond(Preconditioner::Diagonal)
            .with_precond_seed(0)
            .with_width(2)
            .with_par(false),
    )
    .unwrap();
    assert!(matches!(
        block_wiedemann(&mut op, &mut SerialComm, &opts),
        Err(ModpError::InvalidOpts(_))
    ));
}

#[test]
fn butterfly_switch_count_is_eq_5() {
    for m in 1..300u64 {
        let bl = blocks(m);
        assert_eq!(bl.iter().map(|b| 1u64 << b.1).sum::<u64>(), m);
        // count the pairs stage by stage (each pair once, from its lower index)
        let mut pairs = 0u64;
        for s in stages(m) {
            for g in 0..m {
                if let Some((q, lower)) = partner(m, &bl, s, g) {
                    assert!(q < m);
                    assert_eq!(partner(m, &bl, s, q), Some((g, !lower)));
                    pairs += u64::from(lower);
                }
            }
        }
        assert_eq!(pairs, butterfly_switch_count(m), "m = {m}");
        let lg = 64 - (m - 1).leading_zeros() as u64;
        assert!(butterfly_switch_count(m) <= m / 2 * lg + m, "m = {m}");
    }
    assert_eq!(butterfly_switch_count(8), 12);
    // 6 = 2 + 4: (1 * 1) + (2 * 2) level switches, plus S_1 = 2 join switches
    assert_eq!(butterfly_switch_count(6), 7);
}

fn rank_mod(mut a: Vec<Vec<u64>>, p: u64) -> usize {
    let d: Vec<Vec<i64>> = a
        .drain(..)
        .map(|r| r.into_iter().map(|v| v as i64).collect())
        .collect();
    naive_rank(&d, p)
}

/// CEKSTV Thm 6.2: with generic switches, for every set `S` of `r` indices the rows `0..r` of `Bf` restricted to the
/// columns `S` are nonsingular (the network moves any `r` rows to the top). Checked exhaustively for `m <= 11`.
#[test]
fn butterfly_routes_every_subset_to_the_top() {
    let p = 2_147_483_647u64;
    let f = Barrett31::new(p).unwrap();
    for m in 1..=11u64 {
        let smp = Sampler::new(77 + m);
        let n = m as usize;
        let mut x: Vec<u32> = vec![0; n * n];
        for i in 0..n {
            x[i * n + i] = 1;
        }
        network_serial(&f, &smp, m, n, false, &mut x).unwrap();
        let bf: Vec<Vec<u64>> = (0..n)
            .map(|i| (0..n).map(|j| f.to_canonical(x[i * n + j])).collect())
            .collect();
        assert_eq!(rank_mod(bf.clone(), p), n);
        for mask in 1u32..(1 << n) {
            let cols: Vec<usize> = (0..n).filter(|&j| mask >> j & 1 == 1).collect();
            let r = cols.len();
            let sub: Vec<Vec<u64>> = (0..r)
                .map(|i| cols.iter().map(|&j| bf[i][j]).collect())
                .collect();
            assert_eq!(rank_mod(sub, p), r, "m = {m}, S = {cols:?}");
        }
        // the transpose network is the transpose
        let mut xt: Vec<u32> = vec![0; n * n];
        for i in 0..n {
            xt[i * n + i] = 1;
        }
        network_serial(&f, &smp, m, n, true, &mut xt).unwrap();
        for i in 0..n {
            for j in 0..n {
                assert_eq!(xt[i * n + j], x[j * n + i], "m = {m}");
            }
        }
    }
}

#[test]
fn partner_runs_and_crossing_cover_the_remote_partners() {
    for m in [1u64, 5, 6, 13, 64, 100] {
        let bl = blocks(m);
        for np in [1u64, 2, 3, 7] {
            let offs: Vec<u64> = (0..=np).map(|k| k * m / np).collect();
            for s in stages(m) {
                let mut any = false;
                for pe in 0..np as usize {
                    let r = offs[pe]..offs[pe + 1];
                    let runs = remote_partner_runs(m, &bl, s, r.clone());
                    let mut need: Vec<u64> = r
                        .clone()
                        .filter_map(|g| partner(m, &bl, s, g).map(|q| q.0))
                        .filter(|q| !r.contains(q))
                        .collect();
                    need.sort_unstable();
                    need.dedup();
                    any |= !need.is_empty();
                    let got: Vec<u64> = runs.iter().flat_map(|&(a, l)| a..a + l).collect();
                    assert_eq!(got, need, "m={m} np={np} {s:?} pe={pe}");
                }
                if any {
                    assert!(stage_crosses(m, &bl, s, &offs), "m={m} np={np} {s:?}");
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------------- divide and conquer

fn xs(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

fn random_sequence(p: u64, bu: usize, bv: usize, len: usize, seed: u64) -> BlockSequence {
    let mut s = seed | 1;
    BlockSequence {
        p,
        b_u: bu,
        b_v: bv,
        terms: (0..len * bu * bv).map(|_| xs(&mut s) % p).collect(),
    }
}

/// Iterative vs every D&C configuration (leaf sizes, Karatsuba / NTT thresholds, par): bitwise, raw and in Popov
/// form.
fn dc_agrees<F: PrimeField>(f: &F, seq: &BlockSequence, popov_too: bool) {
    let it = matrix_berlekamp_massey(f, seq, BmMethod::Iterative, false).unwrap();
    for ntt in [0usize, 1, 3, usize::MAX] {
        for par in [false, true] {
            let dc =
                matrix_berlekamp_massey(f, seq, BmMethod::DivideAndConquer { ntt_from: ntt }, par)
                    .unwrap();
            assert_eq!(
                dc,
                it,
                "ntt_from {ntt} par {par} b_u {} b_v {} len {}",
                seq.b_u,
                seq.b_v,
                seq.len()
            );
        }
    }
    // NTT column blocks of 1, 3 (not dividing most widths) and b, and forced pieces of B
    let b = seq.b_v.max(1);
    for leaf in [1usize, 2, 5, 32] {
        for (kf, nf, block, pieces) in [
            (2usize, usize::MAX, 0, 0),
            (usize::MAX, 2, 0, 0),
            (4, 8, 0, 0),
            (usize::MAX, 2, 1, 0),
            (usize::MAX, 2, 3, 2),
            (usize::MAX, 2, b, 3),
        ] {
            let cfg = pmat::MulCfg {
                kara_from: kf,
                ntt_from: nf,
                block,
                pieces,
                ..pmat::MulCfg::new(0, leaf == 2)
            };
            let (g, _) = divide_and_conquer(f, seq, &cfg, leaf).unwrap();
            assert_eq!(
                MatrixGenerator::from_polymat(f, &g),
                it,
                "leaf {leaf} kf {kf} nf {nf} block {block} pieces {pieces}"
            );
        }
    }
    if popov_too {
        let pi = it.popov(f);
        let dc = matrix_berlekamp_massey(f, seq, BmMethod::DivideAndConquer { ntt_from: 1 }, true)
            .unwrap();
        assert_eq!(dc.popov(f), pi);
        if let Some(pp) = &pi {
            // the Popov form has the same determinant degree
            assert_eq!(
                pp.det_degree_valuation(f).map(|x| x.0),
                it.det_degree_valuation(f).map(|x| x.0)
            );
        }
    }
}

#[test]
fn dc_equals_iterative_on_random_sequences() {
    let fb = Mont64::new(P_BIG).unwrap();
    let f31 = Barrett31::new(2_147_483_647).unwrap();
    let f61 = crate::modp::field::Mersenne61;
    let f3 = Barrett31::new(3).unwrap();
    let mut seed = 1u64;
    for &(bu, bv) in &[(1, 1), (2, 2), (1, 3), (3, 1), (2, 3), (3, 2), (8, 8)] {
        for len in [0usize, 1, 2, 7, 31, 32, 33, 64, 65, 97] {
            if bu * bv * len > 4000 {
                continue;
            }
            seed += 1;
            dc_agrees(&fb, &random_sequence(P_BIG, bu, bv, len, seed), len < 40);
            dc_agrees(
                &f31,
                &random_sequence(2_147_483_647, bu, bv, len, seed),
                false,
            );
            dc_agrees(
                &f61,
                &random_sequence((1 << 61) - 1, bu, bv, len, seed),
                false,
            );
            dc_agrees(&f3, &random_sequence(3, bu, bv, len, seed), len < 40);
        }
    }
}

#[test]
fn dc_equals_iterative_on_degenerate_sequences() {
    let f = crate::modp::field::Mersenne61;
    let p = (1u64 << 61) - 1;
    for &(bu, bv) in &[(1, 1), (2, 3), (3, 2), (4, 4)] {
        for len in [1usize, 2, 9, 40, 97] {
            let k = bu * bv;
            let mk = |g: &dyn Fn(usize, usize) -> u64| BlockSequence {
                p,
                b_u: bu,
                b_v: bv,
                terms: (0..len * k).map(|x| g(x / k, x % k)).collect(),
            };
            // zero; constant; one nonzero term (first, last); period 3; a rank-one term pattern; p - 1 everywhere
            dc_agrees(&f, &mk(&|_, _| 0), false);
            dc_agrees(&f, &mk(&|_, _| 5), false);
            dc_agrees(&f, &mk(&|t, e| u64::from(t == 0 && e == 0)), false);
            dc_agrees(&f, &mk(&|t, _| u64::from(t + 1 == len)), false);
            dc_agrees(&f, &mk(&|t, e| ((t % 3) * 7 + e) as u64), false);
            dc_agrees(&f, &mk(&|t, e| ((t + 1) * (e / bv + 1)) as u64), false);
            dc_agrees(&f, &mk(&|_, _| p - 1), false);
        }
    }
}

/// A medium sequence with the NTT products in narrow blocks, three primes, `b` not a power of two.
#[test]
fn dc_blocked_products_on_a_medium_sequence() {
    let f = crate::modp::field::Mersenne61;
    let p = (1u64 << 61) - 1;
    for &(bu, bv, len) in &[(5usize, 5usize, 260usize), (6, 4, 190)] {
        let seq = random_sequence(p, bu, bv, len, 77 + len as u64);
        let it = matrix_berlekamp_massey(&f, &seq, BmMethod::Iterative, false).unwrap();
        for block in [1usize, 3, bv, 2 * bv] {
            let cfg = pmat::MulCfg {
                ntt_from: 4,
                block,
                ..pmat::MulCfg::new(0, true)
            };
            let (g, _) = divide_and_conquer(&f, &seq, &cfg, 0).unwrap();
            assert_eq!(MatrixGenerator::from_polymat(&f, &g), it, "block {block}");
        }
    }
}

/// Too small a budget: a clear error on the root, `Remote` on the other PEs, never an allocation failure.
#[test]
fn dc_budget_too_small_is_a_collective_error() {
    let f = Mont64::new(P_BIG).unwrap();
    let seq = random_sequence(P_BIG, 4, 4, 300, 3);
    let e = bm_on(
        &f,
        SeqIn::Ref(&seq),
        BmMethod::DivideAndConquer { ntt_from: 1 },
        false,
        4096,
    )
    .unwrap_err();
    assert!(
        matches!(e, ModpError::Shape { expected: 4096, got, .. } if got > 4096),
        "{e:?}"
    );
    // enough budget: the same generator as without one
    let it = matrix_berlekamp_massey(&f, &seq, BmMethod::Iterative, false).unwrap();
    let ok = bm_on(
        &f,
        SeqIn::Own(seq.clone()),
        BmMethod::DivideAndConquer { ntt_from: 1 },
        true,
        1 << 30,
    )
    .unwrap();
    assert_eq!(ok, it);
    // the BM step of a 3-PE run (the sequence on the root): every PE fails, the root with the reason
    let size = 3;
    let shared = std::sync::Arc::new((
        std::sync::Mutex::new(vec![Vec::new(); size]),
        std::sync::Barrier::new(size),
    ));
    let hs: Vec<_> = (0..size)
        .map(|rank| {
            let shared = shared.clone();
            let seq = (rank == 0).then(|| seq.clone());
            std::thread::spawn(move || {
                let mut comm = ThreadComm { rank, size, shared };
                let opts = WiedemannOpts::new(Target::Rank)
                    .with_blocks(4, 4)
                    .with_bm(BmMethod::DivideAndConquer { ntt_from: 1 })
                    .with_bm_memory(2048);
                let mut st = WiedemannStats::default();
                finish::<_, _, core::convert::Infallible>(&f, &mut comm, &opts, seq, &mut st)
                    .map(|_| ())
            })
        })
        .collect();
    let rs: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(
        matches!(rs[0], Err(ModpError::Shape { expected: 2048, .. })),
        "{:?}",
        rs[0]
    );
    for r in &rs[1..] {
        assert!(matches!(r, Err(ModpError::Remote)), "{r:?}");
    }
}

fn op_sequence<F: PrimeField>(
    f: F,
    a: &CsrMatrix<i64>,
    pre: Preconditioner,
    b: usize,
    stable: usize,
) -> BlockSequence {
    let mut op = RankOperator::serial(
        sm(a),
        f,
        RankOperatorOpts::default()
            .with_precond(pre)
            .with_precond_seed(7)
            .with_width(b)
            .with_par(false),
    )
    .unwrap();
    let opts = WiedemannOpts::new(Target::Rank)
        .with_blocks(b, b)
        .with_seed(11)
        .with_stable_steps(stable);
    sequence(
        &mut op,
        &mut SerialComm,
        &opts,
        0..b,
        None,
        |_, _, _| Ok(()),
    )
    .unwrap()
    .result
    .unwrap()
}

#[test]
fn dc_equals_iterative_on_operator_sequences() {
    let f = Mont64::new(P_BIG).unwrap();
    // (m, n, r): rank 0, full rank, b not dividing N, generic
    for (k, &(m, n, r)) in [
        (10, 14, 0),
        (12, 12, 12),
        (13, 20, 9),
        (30, 22, 17),
        (5, 9, 5),
    ]
    .iter()
    .enumerate()
    {
        let a = planted(m, n, r, 500 + k as u64, &[], 3 * (m + n));
        for pre in [Preconditioner::Diagonal, Preconditioner::Butterfly] {
            for b in [1usize, 2, 3, 4] {
                let seq = op_sequence(f, &a, pre, b, 0);
                dc_agrees(&f, &seq, m <= 13);
                // the same rank reading
                let it = matrix_berlekamp_massey(&f, &seq, BmMethod::Iterative, false).unwrap();
                let dc = matrix_berlekamp_massey(
                    &f,
                    &seq,
                    BmMethod::DivideAndConquer { ntt_from: 0 },
                    true,
                )
                .unwrap();
                assert_eq!(
                    read_result(&f, &it, Target::Rank),
                    read_result(&f, &dc, Target::Rank)
                );
                if let MinPolyOrRank::Rank { rank, .. } = read_result(&f, &dc, Target::Rank) {
                    assert_eq!(rank, r as u64, "m {m} n {n} b {b} {pre:?}");
                }
            }
        }
    }
}

#[test]
fn dc_after_early_termination_and_end_to_end() {
    let f = Mont64::new(P_BIG).unwrap();
    let a = planted(40, 60, 9, 42, &[], 300);
    // early termination: the truncated sequence gives the same generator either way
    let seq = op_sequence(f, &a, Preconditioner::Diagonal, 4, 4);
    assert!(
        (seq.len() as u64)
            < WiedemannOpts::new(Target::Rank)
                .with_blocks(4, 4)
                .full_length(40)
    );
    dc_agrees(&f, &seq, false);
    // block_wiedemann end to end: rank and minimal polynomial identical with both methods
    for stable in [0usize, 4] {
        let mut op = RankOperator::serial(
            sm(&a),
            f,
            RankOperatorOpts::default()
                .with_precond(Preconditioner::Diagonal)
                .with_precond_seed(1)
                .with_width(4)
                .with_par(false),
        )
        .unwrap();
        // the default is divide and conquer; compare with the iterative method explicitly
        assert_eq!(
            WiedemannOpts::new(Target::Rank).bm,
            BmMethod::DivideAndConquer { ntt_from: 0 }
        );
        let mut opts = WiedemannOpts::new(Target::Rank)
            .with_blocks(4, 4)
            .with_stable_steps(stable)
            .with_bm(BmMethod::Iterative);
        let r1 = block_wiedemann(&mut op, &mut SerialComm, &opts)
            .unwrap()
            .result;
        opts.bm = BmMethod::DivideAndConquer { ntt_from: 0 };
        let mut op = RankOperator::serial(
            sm(&a),
            f,
            RankOperatorOpts::default()
                .with_precond(Preconditioner::Diagonal)
                .with_precond_seed(1)
                .with_width(4)
                .with_par(false),
        )
        .unwrap();
        let r2 = block_wiedemann(&mut op, &mut SerialComm, &opts)
            .unwrap()
            .result;
        assert_eq!(r1, r2);
        assert!(matches!(r2, MinPolyOrRank::Rank { rank: 9, .. }));
    }
    let p = P_BIG;
    let b = block_diag(&[
        companion(&[5, 2, 0], p),
        companion(&[1, p - 2], p),
        vec![vec![0]],
    ]);
    for bs in [1usize, 2, 3] {
        let mut opts = WiedemannOpts::new(Target::MinPoly)
            .with_blocks(bs, bs)
            .with_seed(3)
            .with_bm(BmMethod::Iterative);
        let mut op = DenseOp { f, b: b.clone() };
        let r1 = block_wiedemann(&mut op, &mut SerialComm, &opts)
            .unwrap()
            .result;
        opts.bm = BmMethod::DivideAndConquer { ntt_from: 1 };
        let mut op = DenseOp { f, b: b.clone() };
        let r2 = block_wiedemann(&mut op, &mut SerialComm, &opts)
            .unwrap()
            .result;
        assert_eq!(r1, r2, "b = {bs}");
    }
}

/// Benchmarks (not run by default): `BM_BENCH=thresholds` times the product paths; `BM_BENCH=bm` times Iterative vs
/// divide and conquer on random sequences of length `2N/b + 2` (`BM_N`, `BM_B`: comma lists; `BM_IT_MAX`: the
/// largest `N` for the iterative method; `BM_LEAF`: leaf sizes to compare). Run with
/// `cargo test --profile release-dev --features modp --lib -- --ignored --nocapture bench_bm`.
#[test]
#[ignore]
fn bench_bm() {
    use std::time::Instant;
    let f = crate::modp::field::Mersenne61;
    let p = (1u64 << 61) - 1;
    let env_list = |k: &str, d: &str| -> Vec<usize> {
        std::env::var(k)
            .unwrap_or_else(|_| d.to_string())
            .split(',')
            .filter_map(|x| x.trim().parse::<f64>().ok())
            .map(|x| x as usize)
            .collect()
    };
    let mode = std::env::var("BM_BENCH").unwrap_or_default();
    if mode == "thresholds" {
        for b in env_list("BM_B", "8,32") {
            let n = 2 * b;
            for len in [8usize, 16, 24, 32, 48, 64, 96, 128, 192, 256, 512, 1024] {
                let mut s = len as u64 + 1;
                let mut mk = |r: usize, c: usize| {
                    let mut m = pmat::PMat::zeros(r, c, len, f.zero());
                    for x in m.data.iter_mut() {
                        *x = f.from_u64(xs(&mut s));
                    }
                    m
                };
                let (a, bm) = (mk(n, n), mk(n, n));
                let mut line = format!("THRESH b={b} len={len}");
                for (name, kf, nf) in [
                    ("school", usize::MAX, usize::MAX),
                    ("kara", 16, usize::MAX),
                    ("ntt", usize::MAX, 1),
                ] {
                    if name == "school" && len > 512 {
                        continue;
                    }
                    let cfg = pmat::MulCfg {
                        kara_from: kf,
                        ntt_from: nf,
                        ..pmat::MulCfg::new(0, true)
                    };
                    let reps = (2048 / len).max(1);
                    let t0 = Instant::now();
                    for _ in 0..reps {
                        std::hint::black_box(
                            pmat::mul_range(
                                &f,
                                a.view(),
                                bm.view(),
                                0,
                                2 * len - 1,
                                false,
                                1 << 30,
                                &cfg,
                            )
                            .unwrap(),
                        );
                    }
                    line += &format!(" {name}={:.3e}", t0.elapsed().as_secs_f64() / reps as f64);
                }
                println!("{line}");
            }
        }
        return;
    }
    if mode == "ntt" {
        // the NTT path alone: n x n by n x n (b in BM_B), and the b x n middle product of the top level
        for b in env_list("BM_B", "8,32") {
            let n = 2 * b;
            for len in env_list("BM_LEN", "256,1024,4096,16384") {
                let mut s = len as u64 + 7;
                let mut mk = |r: usize, c: usize, l: usize| {
                    let mut m = pmat::PMat::zeros(r, c, l, f.zero());
                    for x in m.data.iter_mut() {
                        *x = f.from_u64(xs(&mut s));
                    }
                    m
                };
                let (a, bm) = (mk(n, n, len), mk(n, n, len));
                let cfg = pmat::MulCfg::new(1, true);
                let reps = (16384 / len).max(1);
                let t0 = Instant::now();
                for _ in 0..reps {
                    std::hint::black_box(
                        pmat::mul_range(
                            &f,
                            a.view(),
                            bm.view(),
                            0,
                            2 * len - 1,
                            false,
                            1 << 30,
                            &cfg,
                        )
                        .unwrap(),
                    );
                }
                let t = t0.elapsed().as_secs_f64() / reps as f64;
                println!("NTT b={b} len={len} secs={t:.4e}{}", trace::take_times());
            }
        }
        return;
    }
    if mode != "bm" {
        return;
    }
    if std::env::var("BM_TRACE").is_ok_and(|v| v == "1") {
        mem_trace_install();
    }
    let it_max = env_list("BM_IT_MAX", "30000")[0];
    let leaves = env_list("BM_LEAF", "32");
    let ntt_from = env_list("BM_NTT_FROM", "0")[0];
    for b in env_list("BM_B", "8,32") {
        for nn in env_list("BM_N", "1e3,1e4") {
            let len = 2 * nn / b + 2;
            let seq = random_sequence(p, b, b, len, nn as u64 ^ b as u64);
            let mut want = None;
            for &leaf in &leaves {
                let mut cfg = pmat::MulCfg::new(ntt_from, true)
                    .with_budget(pmbasis::budget(env_list("BM_MEM", "0")[0] as u64));
                cfg.block = env_list("BM_BLOCK", "0")[0];
                let hwm0 = rss_reset_peak();
                let t0 = Instant::now();
                let (g, _) = divide_and_conquer(&f, &seq, &cfg, leaf).unwrap();
                let t = t0.elapsed().as_secs_f64();
                let mg = MatrixGenerator::from_polymat(&f, &g);
                println!(
                    "BENCH dc N={nn} b={b} L={len} leaf={leaf} ntt_from={} secs={t:.3} hwm_gb={:.3} base_gb={:.3} \
                     digest={:016x}",
                    cfg.ntt_from,
                    rss_kb("VmHWM") as f64 / 1e6,
                    hwm0 as f64 / 1e6,
                    gen_digest(&mg)
                );
                println!("PHASES{}", trace::take_times());
                if let Some(w) = &want {
                    assert_eq!(&mg, w);
                }
                want = Some(mg);
            }
            if nn <= it_max {
                let t0 = Instant::now();
                let it = matrix_berlekamp_massey(&f, &seq, BmMethod::Iterative, false).unwrap();
                let t = t0.elapsed().as_secs_f64();
                println!(
                    "BENCH it N={nn} b={b} L={len} secs={t:.3} equal={}",
                    Some(&it) == want.as_ref()
                );
            }
        }
    }
}

/// FNV-1a of a generator (degree, then the coefficients), for comparing runs.
fn gen_digest(g: &MatrixGenerator) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for v in std::iter::once(g.degree as u64).chain(g.coeffs.iter().copied()) {
        for byte in v.to_le_bytes() {
            h = (h ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

/// A field of `/proc/self/status` in kB (0 if unavailable).
fn rss_kb(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

/// Reset the peak RSS (`VmHWM`) of this process (Linux `clear_refs` 5); returns the current RSS in kB.
fn rss_reset_peak() -> u64 {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    rss_kb("VmRSS")
}

static TRACE_PEAK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TRACE_T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// The bench's memory trace: a sampler thread (RSS every 2 ms) and the phase-mark hook, which prints the RSS now and
/// the largest sampled since the previous mark, for marks of objects of at least `BM_TRACE_MIN` bytes (default
/// 64 MB).
fn mem_trace_install() {
    use std::sync::atomic::Ordering::Relaxed;
    TRACE_T0.get_or_init(std::time::Instant::now);
    std::thread::spawn(|| {
        loop {
            let pages: u64 = std::fs::read_to_string("/proc/self/statm")
                .ok()
                .and_then(|s| s.split_whitespace().nth(1)?.parse().ok())
                .unwrap_or(0);
            TRACE_PEAK.fetch_max(pages * 4096, Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    });
    fn hook(bytes: usize, label: &str) {
        let min: usize = std::env::var("BM_TRACE_MIN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(64 << 20);
        let now = rss_kb("VmRSS") * 1024;
        if bytes < min {
            return;
        }
        let peak = TRACE_PEAK.swap(now, Relaxed).max(now);
        let t = TRACE_T0.get().map_or(0.0, |t| t.elapsed().as_secs_f64());
        println!(
            "TRACE t={t:9.3} rss_gb={:7.3} peak_gb={:7.3} obj_mb={:8.1} {label}",
            now as f64 / 1e9,
            peak as f64 / 1e9,
            bytes as f64 / 1e6
        );
    }
    *trace::HOOK.lock().unwrap() = Some(hook);
}

/// A communicator for `n` threads of one process (tests only): sums through shared slots and a barrier.
struct ThreadComm {
    rank: usize,
    size: usize,
    shared: std::sync::Arc<(std::sync::Mutex<Vec<Vec<u64>>>, std::sync::Barrier)>,
}

impl crate::comm::Comm for ThreadComm {
    fn rank(&self) -> usize {
        self.rank
    }
    fn size(&self) -> usize {
        self.size
    }
    fn allreduce_sum(&mut self, buf: &mut [f64]) -> Result<(), crate::comm::CommError> {
        // a left fold in rank order through the u64 slots, as TeamComm does
        let (slots, bar) = &*self.shared;
        slots
            .lock()
            .map_err(|_| crate::comm::CommError::Runtime("poisoned"))?[self.rank] =
            buf.iter().map(|x| x.to_bits()).collect();
        bar.wait();
        {
            let s = slots
                .lock()
                .map_err(|_| crate::comm::CommError::Runtime("poisoned"))?;
            for (k, b) in buf.iter_mut().enumerate() {
                *b = s
                    .iter()
                    .skip(1)
                    .fold(f64::from_bits(s[0][k]), |a, v| a + f64::from_bits(v[k]));
            }
        }
        bar.wait();
        Ok(())
    }
    fn barrier(&mut self) -> Result<(), crate::comm::CommError> {
        self.shared.1.wait();
        Ok(())
    }
    fn allreduce_u64(
        &mut self,
        buf: &mut [u64],
        op: crate::comm::ReduceOp,
    ) -> Result<(), crate::comm::CommError> {
        let (slots, bar) = &*self.shared;
        slots
            .lock()
            .map_err(|_| crate::comm::CommError::Runtime("poisoned"))?[self.rank] = buf.to_vec();
        bar.wait();
        {
            let s = slots
                .lock()
                .map_err(|_| crate::comm::CommError::Runtime("poisoned"))?;
            for (k, b) in buf.iter_mut().enumerate() {
                *b = s.iter().skip(1).fold(s[0][k], |a, v| op.apply(a, v[k]));
            }
        }
        bar.wait();
        Ok(())
    }
}

/// An operator whose local range is inverted on one PE (the range check must refuse it).
struct BadRange {
    f: Mont64,
    range: Range<u64>,
}

impl DistOperator for BadRange {
    fn global_len(&self) -> u64 {
        8
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

impl ModpOperator<Mont64> for BadRange {
    type Error = OperatorError;
    fn field(&self) -> &Mont64 {
        &self.f
    }
    fn apply(&mut self, x: &[u64], y: &mut [u64]) -> Result<(), OperatorError> {
        y.copy_from_slice(x);
        Ok(())
    }
}

#[test]
fn an_inverted_local_range_on_one_pe_is_reported_on_every_pe() {
    let np = 2;
    let shared = std::sync::Arc::new((
        std::sync::Mutex::new(vec![Vec::new(); np]),
        std::sync::Barrier::new(np),
    ));
    let hs: Vec<_> = (0..np)
        .map(|rank| {
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut comm = ThreadComm {
                    rank,
                    size: np,
                    shared,
                };
                // PE 0 owns 0..4; PE 1 reports the inverted range 6..4
                #[allow(clippy::reversed_empty_ranges)] // the point of the test
                let range = if rank == 0 { 0..4 } else { 6..4 };
                let mut op = BadRange {
                    f: Mont64::new(P_BIG).unwrap(),
                    range,
                };
                let opts = WiedemannOpts::new(Target::Rank).with_blocks(2, 2);
                let r = sequence(&mut op, &mut comm, &opts, 0..2, None, |_, _, _| Ok(()));
                match (rank, r) {
                    (1, Err(ModpError::Shape { what: "layout", .. }))
                    | (0, Err(ModpError::Remote)) => true,
                    (_, r) => panic!("PE {rank}: unexpected {:?}", r.map(|_| ())),
                }
            })
        })
        .collect();
    for h in hs {
        assert!(h.join().unwrap());
    }
}

/// The operator keeps its workspaces across products: one operator applied to a sequence of widths (native, narrower,
/// wider, with a wrong-length call in between) and into dirty outputs gives what a fresh operator gives each time.
#[test]
fn rank_operator_workspaces_reused() {
    let f = Mont64::new(P_BIG).unwrap();
    for (m, n) in [(23usize, 31usize), (31, 23)] {
        let a = planted(m, n, m.min(n) - 3, 11 + m as u64, &[], 3);
        for pre in [Preconditioner::Diagonal, Preconditioner::Butterfly] {
            let mk = || {
                RankOperator::serial(
                    sm(&a),
                    f,
                    RankOperatorOpts::default()
                        .with_precond(pre)
                        .with_precond_seed(9)
                        .with_width(3),
                )
                .unwrap()
            };
            let mut op = mk();
            let nl = op.global_len() as usize;
            for (k, b) in [3usize, 1, 5, 3, 2, 7, 3].into_iter().enumerate() {
                let x: Vec<u64> = (0..nl * b)
                    .map(|i| f.from_u64((i as u64 + 1) * (k as u64 + 7)))
                    .collect();
                let mut y = vec![f.one(); nl * b];
                op.apply_block(b, &x, &mut y).unwrap();
                let mut want = vec![f.zero(); nl * b];
                mk().apply_block(b, &x, &mut want).unwrap();
                assert_eq!(y, want, "{m}x{n} {pre:?} call {k} b = {b}");
                if k == 3 {
                    assert!(op.apply_block(b, &x[1..], &mut y[1..]).is_err());
                }
            }
        }
    }
}
