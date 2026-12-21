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
}
