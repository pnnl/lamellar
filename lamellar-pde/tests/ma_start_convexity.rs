//! The BFO start, the convexity measure and the tabulated oracle cases (serial).
//!
//! - `initial_guess_with(Laplace)` is bitwise `initial_guess`.
//! - The BFO start stops after its second solve on `u = a |x|² / 2` (the Laplace start is a fixed point) and stays
//!   exact; on `u = exp(|x|² / 2)` it converges (change below `tol`), its residual is below `1e-3` (f up to 22), it is convex, and
//!   Newton from it takes at most as many steps as from the Laplace start. Invalid options are refused.
//! - `convexity`: `u = a |x|² / 2` has no non-convex point and smallest eigenvalue `a`; `u = x² - y²` is non-convex
//!   everywhere with smallest eigenvalue `-2`; `MongeAmpereWide::convexity` equals it (9-point Hessian).
//! - `run` reports `nonconvex_nodes` and `min_hess_eig`, with the `convex` check for Eguchi-Hanson only.
//! - `EhTable`: a small table (non-square box, `gb`) parses, its grid, `f`, boundary and node array are read by node,
//!   a read off the lattice is NaN, and malformed tables are refused; a 9-point solve of a table converges.

use lamellar_pde::bc::FnData;
use lamellar_pde::cases::monge_ampere::{CaseProblem, EhTable, Exact, MaScheme, Spec, run};
use lamellar_pde::disc::monge_ampere::{FnRhs, GuessStart, MaRhs, MongeAmpere9, MongeAmpereWide};
use lamellar_pde::grid::{Boundary, Grid};
use lamellar_pde::mg::GmgOpts;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::LinearOpts;
use lamellar_solvers::linear::mg::MgOpts;
use lamellar_solvers::nonlinear::{NewtonOpts, NonlinearProblem, newton_krylov};

fn grid(n: u64) -> Grid<2> {
    Grid::<2>::cube(n, -1.0, 1.0, Boundary::Dirichlet).unwrap()
}

fn lin() -> LinearOpts {
    LinearOpts::new(1e-12, 300)
}

fn smooth(x: [f64; 2]) -> f64 {
    (0.5 * (x[0] * x[0] + x[1] * x[1])).exp()
}

fn smooth_det(x: [f64; 2]) -> f64 {
    let r2 = x[0] * x[0] + x[1] * x[1];
    (1.0 + r2) * r2.exp()
}

#[test]
fn laplace_start_is_initial_guess() {
    let mut p =
        MongeAmpere9::serial(grid(31), FnRhs(smooth_det), FnData(|x, _| smooth(x))).unwrap();
    let n = p.coords().len();
    let (mut a, mut b) = (vec![0.0; n], vec![0.0; n]);
    let it = p
        .initial_guess(&mut SerialComm, &mut a, &GmgOpts::default(), &lin())
        .unwrap();
    let st = p
        .initial_guess_with(
            &mut SerialComm,
            &mut b,
            &GmgOpts::default(),
            &lin(),
            GuessStart::Laplace,
        )
        .unwrap();
    assert_eq!(st.solves, 1);
    assert_eq!(st.pcg_iters, it);
    assert!(a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()));
}

#[test]
fn bfo_start() {
    // a radial quadratic: the Laplace start is exact and a fixed point
    let a = 1.7;
    let u = move |x: [f64; 2]| 0.5 * a * (x[0] * x[0] + x[1] * x[1]);
    let mut p =
        MongeAmpere9::serial(grid(31), FnRhs(move |_| a * a), FnData(move |x, _| u(x))).unwrap();
    let mut v = vec![0.0; p.coords().len()];
    let st = p
        .initial_guess_with(
            &mut SerialComm,
            &mut v,
            &GmgOpts::default(),
            &lin(),
            GuessStart::BFO,
        )
        .unwrap();
    assert_eq!(st.solves, 2, "{st:?}");
    let e = p
        .coords()
        .iter()
        .zip(&v)
        .fold(0.0f64, |m, (&x, v)| m.max((u(x) - v).abs()));
    assert!(e <= 1e-10, "BFO start error {e:e}");
    // a general case: the iteration converges to a convex near-solution of the 9-point equations
    let newton_from = |start: GuessStart| {
        let mut p =
            MongeAmpere9::serial(grid(31), FnRhs(smooth_det), FnData(|x, _| smooth(x))).unwrap();
        let mut v = vec![0.0; p.coords().len()];
        let st = p
            .initial_guess_with(&mut SerialComm, &mut v, &GmgOpts::default(), &lin(), start)
            .unwrap();
        let mut f = vec![0.0; v.len()];
        let Ok(()) = p.residual(&v, &mut f);
        let r0 = f.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let c = p.convexity(&mut SerialComm, &v).unwrap();
        let go = GmgOpts::default();
        let o = newton_krylov(
            &mut p,
            &mut SerialComm,
            &mut v,
            &NewtonOpts::new(0.0, 30).with_atol(1e-10),
            |p| {
                p.gmg(&go, MgOpts::default())
                    .map_err(|_| lamellar_solvers::SolverError::InvalidInput("gmg"))
            },
            None,
            |_, _, _| Ok(()),
        )
        .unwrap();
        (st, r0, c, o.result.iters)
    };
    let (st, r0, c, k_bfo) = newton_from(GuessStart::BFO);
    assert!(st.solves > 2 && st.last_change < 1e-6, "{st:?}");
    assert!(r0 < 1e-3, "BFO residual {r0:e}");
    assert!(c.is_convex(), "{c:?}");
    let (_, _, _, k_lap) = newton_from(GuessStart::Laplace);
    assert!(
        k_bfo <= k_lap,
        "Newton from BFO {k_bfo}, from Laplace {k_lap}"
    );
    // invalid options
    let mut v = vec![0.0; p.coords().len()];
    let bad = GuessStart::Bfo {
        tol: 0.0,
        max_solves: 10,
    };
    assert!(
        p.initial_guess_with(&mut SerialComm, &mut v, &GmgOpts::default(), &lin(), bad)
            .is_err()
    );
}

#[test]
fn convexity_measure() {
    let a = 1.7;
    let mut p = MongeAmpere9::serial(
        grid(15),
        FnRhs(move |_| a * a),
        FnData(move |x: [f64; 2], _| 0.5 * a * (x[0] * x[0] + x[1] * x[1])),
    )
    .unwrap();
    let q: Vec<f64> = p
        .coords()
        .iter()
        .map(|x| 0.5 * a * (x[0] * x[0] + x[1] * x[1]))
        .collect();
    let c = p.convexity(&mut SerialComm, &q).unwrap();
    assert_eq!((c.nonconvex, c.points), (0, 225));
    assert!((c.min_eig - a).abs() < 1e-10, "{c:?}");
    let saddle = |x: [f64; 2]| x[0] * x[0] - x[1] * x[1];
    let s: Vec<f64> = p.coords().iter().map(|&x| saddle(x)).collect();
    let mut ps =
        MongeAmpere9::serial(grid(15), FnRhs(|_| 1.0), FnData(move |x, _| saddle(x))).unwrap();
    let cs = ps.convexity(&mut SerialComm, &s).unwrap();
    assert_eq!(cs.nonconvex, 225);
    assert!((cs.min_eig + 2.0).abs() < 1e-10, "{cs:?}");
    // the wide stencil's measure is the same 9-point Hessian
    let sm: Vec<f64> = p.coords().iter().map(|&x| smooth(x)).collect();
    let mut p9 =
        MongeAmpere9::serial(grid(15), FnRhs(smooth_det), FnData(|x, _| smooth(x))).unwrap();
    let mut pw =
        MongeAmpereWide::serial(grid(15), 2, FnRhs(smooth_det), FnData(|x, _| smooth(x))).unwrap();
    let (c9, cw) = (
        p9.convexity(&mut SerialComm, &sm).unwrap(),
        pw.convexity(&mut SerialComm, &sm).unwrap(),
    );
    assert_eq!(c9.nonconvex, cw.nonconvex);
    assert!(
        (c9.min_eig - cw.min_eig).abs() <= 1e-12 * c9.min_eig.abs(),
        "{c9:?} {cw:?}"
    );
}

#[test]
fn run_reports_convexity() {
    let j = |spec: Spec| {
        let mut p = CaseProblem::serial(&spec).unwrap();
        run(&mut p, &mut SerialComm, &spec).unwrap().0
    };
    let r = j(Spec::new(15, Exact::Smooth, MaScheme::NinePoint));
    assert!(
        r.values
            .iter()
            .any(|(k, v)| k == "nonconvex_nodes" && *v == 0.0)
    );
    assert!(
        r.values
            .iter()
            .any(|(k, v)| k == "min_hess_eig" && *v > 0.0)
    );
    assert!(!r.checks.iter().any(|c| c.name == "convex"));
    let eh = Exact::EguchiHanson {
        a: 1.0,
        lo: -1.0,
        hi: 1.0,
    };
    assert!(eh.convexity_required() && !Exact::Smooth.convexity_required());
    let r = j(Spec::new(15, eh, MaScheme::NinePoint));
    assert!(r.checks.iter().any(|c| c.name == "convex" && c.passed()));
    let r = j(Spec::new(15, eh, MaScheme::Wide { w: 1 }));
    assert!(r.checks.iter().any(|c| c.name == "convex"));
}

/// A table of `u = a |x - c|² / 2` (`f = a²`) on a non-square box at `N`, with `gb` at `K`.
fn table_text(n: usize, k: usize) -> (String, impl Fn([f64; 2]) -> f64) {
    let (a, c) = (1.3, [0.4, -0.2]);
    let u = move |x: [f64; 2]| 0.5 * a * ((x[0] - c[0]).powi(2) + (x[1] - c[1]).powi(2));
    let bx = [0.0, 2.0, -1.0, 0.5];
    let (h1, h2) = ((bx[1] - bx[0]) / n as f64, (bx[3] - bx[2]) / n as f64);
    let mut s = format!(
        "box {} {} {} {}\nintervals {n}\natol 1e-11\ng",
        bx[0], bx[1], bx[2], bx[3]
    );
    for i in 0..=n {
        for j in 0..=n {
            s += &format!(" {:?}", u([bx[0] + i as f64 * h1, bx[2] + j as f64 * h2]));
        }
    }
    s += "\nf";
    for _ in 0..(n + 1) * (n + 1) {
        s += &format!(" {:?}", a * a);
    }
    let m = k * n;
    let pt = |i: usize, j: usize| {
        u([
            bx[0] + i as f64 * h1 / k as f64,
            bx[2] + j as f64 * h2 / k as f64,
        ])
    };
    s += &format!("\ngb {k}");
    for i in [0, m] {
        for j in 0..=m {
            s += &format!(" {:?}", pt(i, j));
        }
    }
    for j in [0, m] {
        for i in 1..m {
            s += &format!(" {:?}", pt(i, j));
        }
    }
    s.push('\n');
    (s, u)
}

#[test]
fn eh_table() {
    let (text, u) = table_text(8, 6);
    let t = EhTable::parse(&text).unwrap();
    assert_eq!(t.intervals, 8);
    assert!(t.convexity_required());
    let g = t.grid().unwrap();
    assert_eq!(g.n, [7, 7]);
    assert!((g.h(0) - 0.25).abs() < 1e-15 && (g.h(1) - 0.1875).abs() < 1e-15);
    let f = t.rhs();
    assert_eq!(f.f([0.25, -0.8125], 0.0, [0.0; 2], 0.0), 1.3 * 1.3);
    assert!(f.f([0.3, -0.8125], 0.0, [0.0; 2], 0.0).is_nan());
    let bd = t.boundary();
    use lamellar_pde::bc::BoundaryData;
    let x = [0.0, -1.0 + 0.1875 / 2.0];
    assert!((BoundaryData::<f64, 2>::value(&bd, x, 0.0) - u(x)).abs() < 1e-15);
    assert!(BoundaryData::<f64, 2>::value(&bd, [0.0, -0.99], 0.0).is_nan());
    let nodes = t.nodes(&[7.0; 49]);
    assert_eq!(nodes.len(), 81);
    assert_eq!((nodes[9 + 1], nodes[0]), (7.0, t.g[0]));
    // malformed tables
    assert!(EhTable::parse("box 0 1 0 1\nintervals 7\natol 1\n").is_err());
    assert!(EhTable::parse(&text.replace("atol 1e-11", "")).is_err());
    assert!(EhTable::parse(&text.replace("box 0 2", "box 2 0")).is_err());
    assert!(EhTable::parse(&format!("{text} extra")).is_err());
    // a 9-point solve from the BFO start reaches the exact quadratic
    let mut p = MongeAmpere9::serial(g, t.rhs(), t.boundary()).unwrap();
    let mut v = vec![0.0; p.coords().len()];
    p.initial_guess_with(
        &mut SerialComm,
        &mut v,
        &GmgOpts::default(),
        &lin(),
        GuessStart::BFO,
    )
    .unwrap();
    let go = GmgOpts::default();
    let _ = newton_krylov(
        &mut p,
        &mut SerialComm,
        &mut v,
        &NewtonOpts::new(0.0, 30).with_atol(t.atol),
        |p| {
            p.gmg(&go, MgOpts::default())
                .map_err(|_| lamellar_solvers::SolverError::InvalidInput("gmg"))
        },
        None,
        |_, _, _| Ok(()),
    )
    .unwrap();
    let e = p
        .coords()
        .iter()
        .zip(&v)
        .fold(0.0f64, |m, (&x, v)| m.max((u(x) - v).abs()));
    assert!(e < 1e-9, "table solve error {e:e}");
    assert!(p.convexity(&mut SerialComm, &v).unwrap().is_convex());
}
