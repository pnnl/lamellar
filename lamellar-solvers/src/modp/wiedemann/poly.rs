//! Polynomials and polynomial matrices over `F_p` (coefficients in the field's representation, low degree first, no
//! trailing zeros), with the exact routines the generator reading needs: determinant degree and x-adic valuation
//! by column reduction, determinant by fraction-free elimination, gcd, and the largest invariant factor.

use crate::modp::field::PrimeField;

pub(crate) type Poly<E> = Vec<E>;

pub(crate) fn trim<F: PrimeField>(f: &F, p: &mut Poly<F::Elem>) {
    while p.last().is_some_and(|&c| f.is_zero(c)) {
        p.pop();
    }
}

/// Degree (`None` for the zero polynomial).
pub(crate) fn deg<E>(p: &Poly<E>) -> Option<usize> {
    p.len().checked_sub(1)
}

pub(crate) fn add<F: PrimeField>(f: &F, a: &Poly<F::Elem>, b: &Poly<F::Elem>) -> Poly<F::Elem> {
    let n = a.len().max(b.len());
    let mut r: Poly<F::Elem> = (0..n)
        .map(|i| {
            let x = a.get(i).copied().unwrap_or(f.zero());
            let y = b.get(i).copied().unwrap_or(f.zero());
            f.add(x, y)
        })
        .collect();
    trim(f, &mut r);
    r
}

pub(crate) fn sub<F: PrimeField>(f: &F, a: &Poly<F::Elem>, b: &Poly<F::Elem>) -> Poly<F::Elem> {
    let n = a.len().max(b.len());
    let mut r: Poly<F::Elem> = (0..n)
        .map(|i| {
            let x = a.get(i).copied().unwrap_or(f.zero());
            let y = b.get(i).copied().unwrap_or(f.zero());
            f.sub(x, y)
        })
        .collect();
    trim(f, &mut r);
    r
}

pub(crate) fn mul<F: PrimeField>(f: &F, a: &Poly<F::Elem>, b: &Poly<F::Elem>) -> Poly<F::Elem> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut r = vec![f.zero(); a.len() + b.len() - 1];
    for (i, &x) in a.iter().enumerate() {
        if f.is_zero(x) {
            continue;
        }
        for (j, &y) in b.iter().enumerate() {
            r[i + j] = f.add(r[i + j], f.mul(x, y));
        }
    }
    trim(f, &mut r);
    r
}

pub(crate) fn scale<F: PrimeField>(f: &F, a: &Poly<F::Elem>, c: F::Elem) -> Poly<F::Elem> {
    let mut r: Poly<F::Elem> = a.iter().map(|&x| f.mul(x, c)).collect();
    trim(f, &mut r);
    r
}

/// `a * x^k`.
pub(crate) fn shift<F: PrimeField>(f: &F, a: &Poly<F::Elem>, k: usize) -> Poly<F::Elem> {
    if a.is_empty() {
        return Vec::new();
    }
    let mut r = vec![f.zero(); k];
    r.extend_from_slice(a);
    r
}

/// Quotient and remainder.
type QuotRem<E> = (Poly<E>, Poly<E>);

/// Quotient and remainder (`b` nonzero).
pub(crate) fn divrem<F: PrimeField>(
    f: &F,
    a: &Poly<F::Elem>,
    b: &Poly<F::Elem>,
) -> Option<QuotRem<F::Elem>> {
    let db = deg(b)?;
    let inv = f.inv(b[db])?;
    let mut r = a.clone();
    if r.len() <= db {
        return Some((Vec::new(), r));
    }
    let mut q = vec![f.zero(); r.len() - db];
    for k in (db..r.len()).rev() {
        let c = f.mul(r[k], inv);
        if f.is_zero(c) {
            continue;
        }
        q[k - db] = c;
        for (t, &bt) in b.iter().enumerate() {
            let idx = k - db + t;
            r[idx] = f.sub(r[idx], f.mul(c, bt));
        }
    }
    trim(f, &mut r);
    trim(f, &mut q);
    Some((q, r))
}

pub(crate) fn monic<F: PrimeField>(f: &F, a: &Poly<F::Elem>) -> Poly<F::Elem> {
    match a.last().and_then(|&c| f.inv(c)) {
        Some(inv) => scale(f, a, inv),
        None => Vec::new(),
    }
}

pub(crate) fn gcd<F: PrimeField>(f: &F, a: &Poly<F::Elem>, b: &Poly<F::Elem>) -> Poly<F::Elem> {
    let (mut x, mut y) = (a.clone(), b.clone());
    while !y.is_empty() {
        let Some((_, r)) = divrem(f, &x, &y) else {
            break;
        };
        x = y;
        y = r;
    }
    monic(f, &x)
}

/// Valuation at x (`None` for zero).
pub(crate) fn val<F: PrimeField>(f: &F, a: &Poly<F::Elem>) -> Option<usize> {
    a.iter().position(|&c| !f.is_zero(c))
}

/// A square polynomial matrix, column-major: `cols[j][i]` is entry `(i, j)`.
pub(crate) type PolyMat<E> = Vec<Vec<Poly<E>>>;

/// A kernel vector of a square constant matrix given by columns (`m[j][i]`), if singular.
fn const_kernel<F: PrimeField>(f: &F, m: &[Vec<F::Elem>]) -> Option<Vec<F::Elem>> {
    let n = m.len();
    // row-reduce the n x n matrix [rows] with columns m[j]; track the combination of columns
    // Solve M c = 0: Gaussian elimination on the columns' coordinates.
    let mut a: Vec<Vec<F::Elem>> = (0..n).map(|i| (0..n).map(|j| m[j][i]).collect()).collect();
    let mut pivcol = vec![usize::MAX; n];
    let mut row = 0;
    let mut piv_of = Vec::new();
    for c in 0..n {
        let Some(p) = (row..n).find(|&r| !f.is_zero(a[r][c])) else {
            continue;
        };
        a.swap(p, row);
        let inv = f.inv(a[row][c])?;
        for x in a[row].iter_mut() {
            *x = f.mul(*x, inv);
        }
        for r in 0..n {
            if r != row && !f.is_zero(a[r][c]) {
                let fct = a[r][c];
                let pr = a[row].clone();
                for (x, y) in a[r].iter_mut().zip(pr) {
                    *x = f.sub(*x, f.mul(fct, y));
                }
            }
        }
        pivcol[c] = row;
        piv_of.push(c);
        row += 1;
    }
    let free = (0..n).find(|&c| pivcol[c] == usize::MAX)?;
    let mut v = vec![f.zero(); n];
    v[free] = f.one();
    for &c in &piv_of {
        v[c] = f.neg(a[pivcol[c]][free]);
    }
    Some(v)
}

/// `deg det F` by column reduction (`None` if `det F = 0`).
pub(crate) fn det_degree<F: PrimeField>(f: &F, m: &PolyMat<F::Elem>) -> Option<usize> {
    let n = m.len();
    if n == 0 {
        return Some(0);
    }
    let mut c = m.clone();
    loop {
        let d: Vec<usize> = c
            .iter()
            .map(|col| col.iter().filter_map(deg).max())
            .collect::<Option<Vec<_>>>()?;
        let lc: Vec<Vec<F::Elem>> = (0..n)
            .map(|j| {
                (0..n)
                    .map(|i| c[j][i].get(d[j]).copied().unwrap_or(f.zero()))
                    .collect()
            })
            .collect();
        let Some(k) = const_kernel(f, &lc) else {
            return Some(d.iter().sum());
        };
        // the column of largest degree among those in the kernel combination (ties: last)
        let js = (0..n)
            .filter(|&j| !f.is_zero(k[j]))
            .max_by_key(|&j| (d[j], j))?;
        let mut newc: Vec<Poly<F::Elem>> = vec![Vec::new(); n];
        for j in 0..n {
            if f.is_zero(k[j]) {
                continue;
            }
            for i in 0..n {
                let t = scale(f, &shift(f, &c[j][i], d[js] - d[j]), k[j]);
                newc[i] = add(f, &newc[i], &t);
            }
        }
        c[js] = newc;
    }
}

/// `v_x(det F)` by column reduction at 0 (`None` if `det F = 0`).
pub(crate) fn det_valuation<F: PrimeField>(f: &F, m: &PolyMat<F::Elem>) -> Option<usize> {
    let n = m.len();
    if n == 0 {
        return Some(0);
    }
    // sum of the column valuations <= v_x(det F) <= deg det F when det F != 0: past the bound, det F = 0
    let bound = det_degree(f, m)?;
    let mut c = m.clone();
    loop {
        let v: Vec<usize> = c
            .iter()
            .map(|col| col.iter().filter_map(|p| val(f, p)).min())
            .collect::<Option<Vec<_>>>()?;
        let tc: Vec<Vec<F::Elem>> = (0..n)
            .map(|j| {
                (0..n)
                    .map(|i| c[j][i].get(v[j]).copied().unwrap_or(f.zero()))
                    .collect()
            })
            .collect();
        if v.iter().sum::<usize>() > bound {
            return None;
        }
        let Some(k) = const_kernel(f, &tc) else {
            return Some(v.iter().sum());
        };
        let js = (0..n)
            .filter(|&j| !f.is_zero(k[j]))
            .max_by_key(|&j| (v[j], j))?;
        let mut newc: Vec<Poly<F::Elem>> = vec![Vec::new(); n];
        for j in 0..n {
            if f.is_zero(k[j]) {
                continue;
            }
            for i in 0..n {
                let t = scale(f, &shift(f, &c[j][i], v[js] - v[j]), k[j]);
                newc[i] = add(f, &newc[i], &t);
            }
        }
        // the x^{v_js} coefficients cancel; strip one power of x where possible is not needed (valuation rises)
        c[js] = newc;
    }
}

/// `det F` by fraction-free (Bareiss) elimination over `F_p[x]` (exact division). Rows/columns as given.
pub(crate) fn det<F: PrimeField>(f: &F, m: &PolyMat<F::Elem>) -> Poly<F::Elem> {
    let n = m.len();
    if n == 0 {
        return vec![f.one()];
    }
    // row-major copy
    let mut a: Vec<Vec<Poly<F::Elem>>> = (0..n)
        .map(|i| (0..n).map(|j| m[j][i].clone()).collect())
        .collect();
    let mut neg = false;
    let mut prev: Poly<F::Elem> = vec![f.one()];
    for k in 0..n {
        if a[k][k].is_empty() {
            let Some(s) = (k + 1..n).find(|&i| !a[i][k].is_empty()) else {
                return Vec::new();
            };
            a.swap(k, s);
            neg = !neg;
        }
        for i in k + 1..n {
            for j in k + 1..n {
                let t = sub(f, &mul(f, &a[i][j], &a[k][k]), &mul(f, &a[i][k], &a[k][j]));
                a[i][j] = divrem(f, &t, &prev).map(|x| x.0).unwrap_or_default();
            }
            a[i][k] = Vec::new();
        }
        prev = a[k][k].clone();
    }
    let d = a[n - 1][n - 1].clone();
    if neg { scale(f, &d, f.neg(f.one())) } else { d }
}

/// The largest invariant factor: `det F / gcd(all (n-1)-minors)`, monic (`None` if `det F = 0`). Exact; cost
/// `n^2` determinants of order `n - 1`.
pub(crate) fn largest_invariant_factor<F: PrimeField>(
    f: &F,
    m: &PolyMat<F::Elem>,
) -> Option<Poly<F::Elem>> {
    let n = m.len();
    let d = det(f, m);
    if d.is_empty() {
        return None;
    }
    if n == 1 {
        return Some(monic(f, &d));
    }
    let mut g: Poly<F::Elem> = Vec::new();
    for ri in 0..n {
        for cj in 0..n {
            let minor: PolyMat<F::Elem> = (0..n)
                .filter(|&j| j != cj)
                .map(|j| {
                    (0..n)
                        .filter(|&i| i != ri)
                        .map(|i| m[j][i].clone())
                        .collect()
                })
                .collect();
            let md = det(f, &minor);
            g = gcd(f, &g, &md);
            if deg(&g) == Some(0) {
                return Some(monic(f, &d));
            }
        }
    }
    let (q, r) = divrem(f, &d, &g)?;
    if !r.is_empty() {
        return None;
    }
    Some(monic(f, &q))
}

/// Column degree and pivot (last row of maximal degree) of a column; `None` for a zero column.
fn col_pivot<E>(col: &[Poly<E>]) -> Option<(usize, usize)> {
    let d = col.iter().filter_map(deg).max()?;
    let i = col.iter().rposition(|p| deg(p) == Some(d))?;
    Some((d, i))
}

/// `col_k -= c x^e col_j` (column-major `m`).
fn col_axpy<F: PrimeField>(
    f: &F,
    m: &mut PolyMat<F::Elem>,
    k: usize,
    j: usize,
    c: F::Elem,
    e: usize,
) {
    let src = m[j].clone();
    for (dst, sp) in m[k].iter_mut().zip(&src) {
        if sp.is_empty() {
            continue;
        }
        let t = scale(f, &shift(f, sp, e), c);
        *dst = sub(f, dst, &t);
    }
}

/// The column Popov form of a nonsingular square polynomial matrix (`None` if singular): the pivot of column `j`
/// (the last row of maximal degree) is in row `j` and monic, and every other entry of row `j` has smaller degree
/// (Neiger 2016 Def. 1.2, transposed, shift 0). Unique for the column module. `O(n^3 d^2)`.
///
/// 1. Weak Popov form by simple transformations (Mulders-Storjohann): while two columns share a pivot row, reduce
///    the one of larger (or equal) degree by the other. Each step lowers that column's degree, or keeps it and
///    moves its pivot to a smaller row, so it terminates; a zero column means `det = 0`.
/// 2. Order the columns by pivot row, make the pivots monic.
/// 3. For each column `k`, while some row `i != k` has `deg m[k][i] >= deg m[i][i]`, take the violation of largest
///    `(degree D, row i)` and set `col_k -= c x^(D - deg m[i][i]) col_i`. The added column has degree `D` in row `i`
///    (cancelled), `< D` below row `i` and `<= D` above it, so the violations of column `k` decrease in the multiset
///    order on `(degree, row)` (termination), and column `k`'s pivot and degree do not change (its pivot row `k`
///    lies below every row of degree `deg col_k`, and `D <= deg col_k`). Columns other than `k` are not touched.
pub(crate) fn popov<F: PrimeField>(f: &F, m: &PolyMat<F::Elem>) -> Option<PolyMat<F::Elem>> {
    let n = m.len();
    let mut c = m.clone();
    for col in c.iter_mut() {
        for e in col.iter_mut() {
            trim(f, e);
        }
    }
    // 1. weak Popov
    loop {
        let piv: Vec<(usize, usize)> = c.iter().map(|col| col_pivot(col)).collect::<Option<_>>()?;
        let mut hit = None;
        'find: for j in 0..n {
            for k in j + 1..n {
                if piv[j].1 == piv[k].1 {
                    hit = Some((j, k));
                    break 'find;
                }
            }
        }
        let Some((a, b)) = hit else { break };
        // reduce the column of larger degree (ties: the later one) by the other
        let (k, j) = if piv[a].0 > piv[b].0 { (a, b) } else { (b, a) };
        let (dk, r) = piv[k];
        let dj = piv[j].0;
        let fct = f.mul(c[k][r][dk], f.inv(c[j][r][dj])?);
        col_axpy(f, &mut c, k, j, fct, dk - dj);
    }
    // 2. pivots on the diagonal, monic
    let piv: Vec<(usize, usize)> = c.iter().map(|col| col_pivot(col)).collect::<Option<_>>()?;
    let mut by_row: Vec<Option<usize>> = vec![None; n];
    for (j, &(_, r)) in piv.iter().enumerate() {
        by_row[r] = Some(j);
    }
    let mut p: PolyMat<F::Elem> = by_row
        .iter()
        .map(|j| j.map(|j| c[j].clone()))
        .collect::<Option<_>>()?;
    for (j, col) in p.iter_mut().enumerate() {
        let d = deg(&col[j])?;
        let inv = f.inv(col[j][d])?;
        for e in col.iter_mut() {
            *e = scale(f, e, inv);
        }
    }
    let delta: Vec<usize> = (0..n).map(|i| deg(&p[i][i]).unwrap_or(0)).collect();
    // 3. row reduction, one column at a time
    for k in 0..n {
        loop {
            let v = (0..n)
                .filter(|&i| i != k)
                .filter_map(|i| deg(&p[k][i]).filter(|&d| d >= delta[i]).map(|d| (d, i)))
                .max();
            let Some((d, i)) = v else { break };
            let fct = p[k][i][d];
            col_axpy(f, &mut p, k, i, fct, d - delta[i]);
        }
    }
    Some(p)
}

/// Is `m` in column Popov form (shift 0)?
#[cfg(test)]
#[allow(clippy::needless_range_loop)]
pub(crate) fn is_popov<F: PrimeField>(f: &F, m: &PolyMat<F::Elem>) -> bool {
    let n = m.len();
    for (j, col) in m.iter().enumerate() {
        match col_pivot(col) {
            Some((d, r)) if r == j && col[j][d] == f.one() => {
                for k in 0..n {
                    if k != j && deg(&m[k][j]).is_some_and(|dk| dk >= d) {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modp::field::Barrett31;

    fn p(f: &Barrett31, c: &[u64]) -> Poly<u32> {
        let mut v: Poly<u32> = c.iter().map(|&x| f.from_u64(x)).collect();
        trim(f, &mut v);
        v
    }

    #[test]
    fn det_routines_agree() {
        let f = Barrett31::new(7).unwrap();
        // F = [[x^2, 1], [x, x^3 + 1]] (columns): det = x^2 (x^3+1) - x = x^5 + x^2 - x
        let m: PolyMat<u32> = vec![
            vec![p(&f, &[0, 0, 1]), p(&f, &[0, 1])],
            vec![p(&f, &[1]), p(&f, &[1, 0, 0, 1])],
        ];
        let d = det(&f, &m);
        assert_eq!(d, p(&f, &[0, 6, 1, 0, 0, 1]));
        assert_eq!(det_degree(&f, &m), Some(5));
        assert_eq!(det_valuation(&f, &m), Some(1));
        // a singular leading matrix: [[x, x], [1, 2]] det = 2x - x = x
        let m: PolyMat<u32> = vec![
            vec![p(&f, &[0, 1]), p(&f, &[1])],
            vec![p(&f, &[0, 1]), p(&f, &[2])],
        ];
        assert_eq!(det(&f, &m), p(&f, &[0, 1]));
        assert_eq!(det_degree(&f, &m), Some(1));
        assert_eq!(det_valuation(&f, &m), Some(1));
        // diag(x^2 (x+1), x) : invariant factors x, x^2(x+1); largest = x^2 (x+1)
        let m: PolyMat<u32> = vec![
            vec![p(&f, &[0, 0, 1, 1]), vec![]],
            vec![vec![], p(&f, &[0, 1])],
        ];
        assert_eq!(largest_invariant_factor(&f, &m), Some(p(&f, &[0, 0, 1, 1])));
        // diag(x+1, x+2): coprime, largest = (x+1)(x+2)
        let m: PolyMat<u32> = vec![vec![p(&f, &[1, 1]), vec![]], vec![vec![], p(&f, &[2, 1])]];
        assert_eq!(largest_invariant_factor(&f, &m), Some(p(&f, &[2, 3, 1])));
        // singular
        let m: PolyMat<u32> = vec![
            vec![p(&f, &[1, 1]), p(&f, &[1, 1])],
            vec![p(&f, &[1]), p(&f, &[1])],
        ];
        assert_eq!(det_degree(&f, &m), None);
        assert_eq!(det_valuation(&f, &m), None);
        assert!(det(&f, &m).is_empty());
    }

    fn rnd(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    fn rand_poly(f: &Barrett31, st: &mut u64, d: usize) -> Poly<u32> {
        let mut v: Poly<u32> = (0..=d).map(|_| f.from_u64(rnd(st))).collect();
        trim(f, &mut v);
        v
    }

    /// `m * u` for column-major matrices.
    fn matmul(f: &Barrett31, m: &PolyMat<u32>, u: &PolyMat<u32>) -> PolyMat<u32> {
        let n = m.len();
        (0..n)
            .map(|j| {
                (0..n)
                    .map(|i| {
                        let mut acc: Poly<u32> = Vec::new();
                        for l in 0..n {
                            acc = add(f, &acc, &mul(f, &m[l][i], &u[j][l]));
                        }
                        acc
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    #[allow(clippy::needless_range_loop)]
    fn popov_is_canonical() {
        let f = Barrett31::new(101).unwrap();
        let mut st = 12345u64;
        for n in 1..=4 {
            for trial in 0..20 {
                let degs: Vec<usize> = (0..n).map(|_| (rnd(&mut st) % 4) as usize).collect();
                let m: PolyMat<u32> = (0..n)
                    .map(|j| (0..n).map(|_| rand_poly(&f, &mut st, degs[j])).collect())
                    .collect();
                let Some(p) = popov(&f, &m) else {
                    assert!(det(&f, &m).is_empty());
                    continue;
                };
                assert!(is_popov(&f, &p), "n {n} trial {trial}");
                assert_eq!(popov(&f, &p).as_ref(), Some(&p));
                // det agrees up to a unit; deg det = sum of the column degrees
                assert_eq!(monic(&f, &det(&f, &p)), monic(&f, &det(&f, &m)));
                let sum: usize = (0..n).map(|i| deg(&p[i][i]).unwrap()).sum();
                assert_eq!(det_degree(&f, &m), Some(sum));
                // a random unimodular U (unit upper triangular times unit lower triangular, times a permutation)
                let mut u: PolyMat<u32> = (0..n)
                    .map(|j| {
                        (0..n)
                            .map(|i| if i == j { vec![f.one()] } else { Vec::new() })
                            .collect()
                    })
                    .collect();
                for j in 0..n {
                    for i in 0..j {
                        u[j][i] = rand_poly(&f, &mut st, 2);
                    }
                }
                let mut l: PolyMat<u32> = (0..n)
                    .map(|j| {
                        (0..n)
                            .map(|i| {
                                if i == j {
                                    vec![f.from_u64(3)]
                                } else {
                                    Vec::new()
                                }
                            })
                            .collect()
                    })
                    .collect();
                for j in 0..n {
                    for i in j + 1..n {
                        l[j][i] = rand_poly(&f, &mut st, 2);
                    }
                }
                let mut mu = matmul(&f, &matmul(&f, &m, &u), &l);
                mu.rotate_left(trial % n);
                assert_eq!(popov(&f, &mu).as_ref(), Some(&p), "n {n} trial {trial}");
            }
        }
    }
}
