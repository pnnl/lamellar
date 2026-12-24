//! The parameters `a, b` of the low-dimensional membership `1 / (1 + a x^(2b))`: a least-squares fit to the offset
//! exponential `1` for `x < min_dist`, `exp(-(x - min_dist) / spread)` otherwise, on 300 points of `[0, 3 spread]`
//! (the target of umap-learn's `find_ab_params`, which uses `scipy.optimize.curve_fit` from `(1, 1)`). Here:
//! Levenberg-Marquardt with the analytic Jacobian, to a relative step of `1e-14`; it agrees with scipy's MINPACK
//! result to the latter's tolerance (`~1e-8` relative; runs record both when the baseline's pair is passed in).

/// `(a, b)` for `spread`, `min_dist`.
pub fn find_ab_params(spread: f64, min_dist: f64) -> (f64, f64) {
    let m = 300usize;
    let xs: Vec<f64> = (0..m)
        .map(|i| spread * 3.0 * i as f64 / (m - 1) as f64)
        .collect();
    let ys: Vec<f64> = xs
        .iter()
        .map(|&x| {
            if x < min_dist {
                1.0
            } else {
                (-(x - min_dist) / spread).exp()
            }
        })
        .collect();
    let resid = |a: f64, b: f64| -> f64 {
        xs.iter()
            .zip(&ys)
            .map(|(&x, &y)| {
                let f = 1.0 / (1.0 + a * x.powf(2.0 * b));
                (f - y) * (f - y)
            })
            .sum()
    };
    let (mut a, mut b) = (1.0f64, 1.0f64);
    let mut lam = 1e-3;
    let mut cost = resid(a, b);
    for _ in 0..500 {
        // normal equations J^T J and J^T r
        let (mut jaa, mut jab, mut jbb, mut ga, mut gb) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (&x, &y) in xs.iter().zip(&ys) {
            let p = if x > 0.0 { x.powf(2.0 * b) } else { 0.0 };
            let den = 1.0 + a * p;
            let f = 1.0 / den;
            let r = f - y;
            let da = -p / (den * den);
            let db = if x > 0.0 {
                -a * p * 2.0 * x.ln() / (den * den)
            } else {
                0.0
            };
            jaa += da * da;
            jab += da * db;
            jbb += db * db;
            ga += da * r;
            gb += db * r;
        }
        let mut improved = false;
        for _ in 0..50 {
            let (m11, m22) = (jaa * (1.0 + lam), jbb * (1.0 + lam));
            let det = m11 * m22 - jab * jab;
            if det == 0.0 || !det.is_finite() {
                lam *= 10.0;
                continue;
            }
            let sa = -(m22 * ga - jab * gb) / det;
            let sb = -(m11 * gb - jab * ga) / det;
            let (na, nb) = (a + sa, b + sb);
            let nc = resid(na, nb);
            if nc.is_finite() && nc <= cost {
                let small = sa.abs() <= 1e-14 * a.abs().max(1e-300)
                    && sb.abs() <= 1e-14 * b.abs().max(1e-300);
                a = na;
                b = nb;
                cost = nc;
                lam = (lam * 0.3).max(1e-15);
                improved = true;
                if small {
                    return (a, b);
                }
                break;
            }
            lam *= 10.0;
        }
        if !improved {
            break;
        }
    }
    (a, b)
}

#[cfg(test)]
mod tests {
    #[test]
    fn defaults_near_published() {
        // umap-learn's commonly quoted pair for min_dist 0.1, spread 1: a ~ 1.577, b ~ 0.895
        let (a, b) = super::find_ab_params(1.0, 0.1);
        assert!(
            (a - 1.577).abs() < 2e-3 && (b - 0.895).abs() < 2e-3,
            "{a} {b}"
        );
    }
}
