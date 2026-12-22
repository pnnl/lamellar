//! Verification reports ([`CaseReport`]: named values and checks against stated bounds) and the distributed norms
//! they use.

#![forbid(unsafe_code)]

use lamellar_solvers::Scalar;
use lamellar_solvers::comm::{Comm, CommError};

/// One check: `value <= bound`, with the reason for the bound.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Check {
    /// what is checked
    pub name: String,
    /// the measured value
    pub value: f64,
    /// the bound
    pub bound: f64,
    /// why the bound is what it is (method order, conditioning, tolerance)
    pub why: String,
}

impl Check {
    /// `value <= bound` (a NaN fails).
    pub fn passed(&self) -> bool {
        self.value <= self.bound
    }
}

/// The report of a case run: values and checks, printable as one JSON object.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct CaseReport {
    /// the case name
    pub case: String,
    /// named values
    pub values: Vec<(String, f64)>,
    /// checks
    pub checks: Vec<Check>,
}

impl CaseReport {
    /// An empty report of `case`.
    pub fn new(case: &str) -> Self {
        Self {
            case: case.to_string(),
            ..Self::default()
        }
    }
    /// Record a value.
    pub fn value(&mut self, name: &str, v: f64) -> &mut Self {
        self.values.push((name.to_string(), v));
        self
    }
    /// Record a check `value <= bound`.
    pub fn check(&mut self, name: &str, value: f64, bound: f64, why: &str) -> &mut Self {
        self.checks.push(Check {
            name: name.to_string(),
            value,
            bound,
            why: why.to_string(),
        });
        self
    }
    /// Every check passed.
    pub fn passed(&self) -> bool {
        self.checks.iter().all(Check::passed)
    }
    /// One JSON object (values as numbers, non-finite as strings).
    pub fn to_json(&self) -> String {
        let num = |v: f64| {
            if v.is_finite() {
                format!("{v:e}")
            } else {
                format!("\"{v}\"")
            }
        };
        let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let vals: Vec<String> = self
            .values
            .iter()
            .map(|(k, v)| format!("\"{}\":{}", esc(k), num(*v)))
            .collect();
        let checks: Vec<String> = self
            .checks
            .iter()
            .map(|c| {
                format!(
                    "{{\"name\":\"{}\",\"value\":{},\"bound\":{},\"pass\":{},\"why\":\"{}\"}}",
                    esc(&c.name),
                    num(c.value),
                    num(c.bound),
                    c.passed(),
                    esc(&c.why)
                )
            })
            .collect();
        format!(
            "{{\"case\":\"{}\",\"values\":{{{}}},\"checks\":[{}],\"pass\":{}}}",
            esc(&self.case),
            vals.join(","),
            checks.join(","),
            self.passed()
        )
    }
}

/// **Collective.** `(|a - b|, |b|)` over the team (one all-reduce of two words).
pub fn diff_norms<S: Scalar, C: Comm + ?Sized>(
    comm: &mut C,
    a: &[S],
    b: &[S],
) -> Result<(f64, f64), CommError> {
    let mut v = [0.0f64; 2];
    for (x, y) in a.iter().zip(b) {
        v[0] += (*x - *y).abs2();
        v[1] += y.abs2();
    }
    comm.allreduce_sum(&mut v)?;
    Ok((v[0].sqrt(), v[1].sqrt()))
}

/// **Collective.** `|a - b| / |b|`.
pub fn rel_diff<S: Scalar, C: Comm + ?Sized>(
    comm: &mut C,
    a: &[S],
    b: &[S],
) -> Result<f64, CommError> {
    let (d, n) = diff_norms(comm, a, b)?;
    Ok(d / n)
}

/// Observed convergence order from errors at successive refinements by `ratio` (`log(e_k / e_{k+1}) / log(ratio)`).
pub fn observed_orders(errs: &[f64], ratio: f64) -> Vec<f64> {
    errs.windows(2)
        .map(|w| (w[0] / w[1]).ln() / ratio.ln())
        .collect()
}
