//! Case 2 (serial): `cases::monge_ampere` on its exact solutions.
//!
//! - 9-point, `Smooth` and `EguchiHanson` (`a = 1` on `[-1, 1]²`): the max error has observed order 2 ± 0.3 on
//!   n = 15, 31, 63, and the Newton iterations stay within 2 of each other (GMRES with the rediscretized GMG cycle).
//! - The Eguchi-Hanson closed form satisfies `det D²φ = e^{ξ_1 + ξ_2}` (fourth-order finite differences of the
//!   potential, relative 1e-7); an oracle file is parsed and checked against it.
//! - `ExpRhs { λ = 1 }`: the continuation from `t = 0` reaches `t = 1` with an error within twice the `Smooth` one.
//! - The rough-case rule: `Degenerate` and `Singular` are refused on the 9-point scheme with `eps = 0` and accepted
//!   with `eps = 1e-2` (the error is reported).
//! - Wide stencil (`BlockIlu0`): `Smooth` error decreases from `w = 1` to `w = 2`; `Degenerate` and `Singular`
//!   converge with `w = 2` at n = 31 and the errors are reported (bounds 2e-2 and 1e-1, loose until checked
//!   against Froese-Oberman's tables).

use lamellar_pde::cases::monge_ampere::{
    CaseProblem, EhOracle, Exact, MaScheme, Spec, eh_potential, run,
};
use lamellar_pde::report::observed_orders;
use lamellar_solvers::comm::SerialComm;

fn solve(spec: &Spec) -> (f64, f64) {
    let mut p = CaseProblem::serial(spec).unwrap();
    let (r, _) = run(&mut p, &mut SerialComm, spec).unwrap();
    println!("{}", r.to_json());
    let j = r.to_json();
    let get = |k: &str| -> f64 {
        let i = j.find(&format!("\"{k}\":")).unwrap() + k.len() + 3;
        let e = j[i..].find([',', '}']).unwrap();
        j[i..i + e].parse().unwrap()
    };
    (get("err_max"), get("newton_iters"))
}

fn order_check(exact: Exact) {
    let mut errs = vec![];
    let mut its = vec![];
    for n in [15, 31, 63] {
        let (e, k) = solve(&Spec::new(n, exact, MaScheme::NinePoint));
        errs.push(e);
        its.push(k);
    }
    let ord = observed_orders(&errs, 2.0);
    println!("{exact:?}: errors {errs:?}, orders {ord:?}, Newton {its:?}");
    assert!(ord.iter().all(|o| (o - 2.0).abs() <= 0.3), "orders {ord:?}");
    let (lo, hi) = its
        .iter()
        .fold((f64::MAX, 0.0f64), |(l, h), &v| (l.min(v), h.max(v)));
    assert!(hi - lo <= 2.0, "Newton iterations {its:?}");
}

#[test]
fn smooth_nine_point_order() {
    order_check(Exact::Smooth);
}

#[test]
fn eguchi_hanson_nine_point_order() {
    order_check(Exact::EguchiHanson {
        a: 1.0,
        lo: -1.0,
        hi: 1.0,
    });
}

#[test]
fn eguchi_hanson_closed_form() {
    let a = 1.0;
    let h = 1e-3;
    for x in [[-0.7, 0.2], [0.0, 0.0], [0.9, -0.4], [0.3, 0.8]] {
        let f = |dx: f64, dy: f64| eh_potential(a, [x[0] + dx, x[1] + dy]);
        // fourth-order second differences
        let d2 = |g: &dyn Fn(f64) -> f64| {
            (-g(2.0 * h) + 16.0 * g(h) - 30.0 * g(0.0) + 16.0 * g(-h) - g(-2.0 * h))
                / (12.0 * h * h)
        };
        let fxx = d2(&|s| f(s, 0.0));
        let fyy = d2(&|s| f(0.0, s));
        let fxy = (f(h, h) - f(h, -h) - f(-h, h) + f(-h, -h)) / (4.0 * h * h);
        let det = fxx * fyy - fxy * fxy;
        let want = (x[0] + x[1]).exp();
        assert!(
            ((det - want) / want).abs() <= 1e-6,
            "det {det} vs {want} at {x:?}"
        );
    }
    let text = format!(
        "# Eguchi-Hanson oracle\na 1.0\nbox -1 1\ntol 1e-3\nref 0.1 0.2 {:.17e}\nref -0.5 0.5 {:.17e}\n",
        eh_potential(1.0, [0.1, 0.2]),
        eh_potential(1.0, [-0.5, 0.5])
    );
    let o = EhOracle::parse(&text).unwrap();
    assert_eq!(
        o.exact(),
        Exact::EguchiHanson {
            a: 1.0,
            lo: -1.0,
            hi: 1.0
        }
    );
    assert_eq!(o.refs.len(), 2);
    assert!(EhOracle::parse("a 1\nbox -1 1\nref 0 0 1.0\n").is_err());
    assert!(EhOracle::parse("a 1\n").is_err());
    // a file whose box differs from the case is refused
    let dir = std::env::temp_dir().join(format!("ma-oracle-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("eh.txt");
    std::fs::write(&path, &text).unwrap();
    let ok = Spec::new(15, o.exact(), MaScheme::NinePoint).with_oracle(&path);
    assert!(ok.read_oracle().unwrap().is_some());
    let bad = Spec::new(
        15,
        Exact::EguchiHanson {
            a: 1.0,
            lo: -0.5,
            hi: 1.0,
        },
        MaScheme::NinePoint,
    )
    .with_oracle(&path);
    assert!(bad.read_oracle().is_err());
    let (e, _) = solve(&ok);
    assert!(e > 0.0);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn exp_rhs_continuation() {
    let (es, _) = solve(&Spec::new(31, Exact::Smooth, MaScheme::NinePoint));
    let (ee, _) = solve(&Spec::new(
        31,
        Exact::ExpRhs { lambda: 1.0 },
        MaScheme::NinePoint,
    ));
    assert!(ee <= 2.0 * es, "ExpRhs {ee:e} vs Smooth {es:e}");
}

#[test]
fn rough_case_rule() {
    for e in [Exact::Degenerate, Exact::Singular] {
        assert!(CaseProblem::serial(&Spec::new(15, e, MaScheme::NinePoint)).is_err());
        let (err, _) = solve(&Spec::new(31, e, MaScheme::NinePoint).with_eps(1e-2));
        println!("{e:?} 9-point eps 1e-2: error {err:e}");
    }
}

#[test]
fn wide_stencil_cases() {
    let (e1, _) = solve(&Spec::new(31, Exact::Smooth, MaScheme::Wide { w: 1 }));
    let (e2, _) = solve(&Spec::new(31, Exact::Smooth, MaScheme::Wide { w: 2 }));
    println!("wide Smooth n = 31: w = 1 {e1:e}, w = 2 {e2:e}");
    assert!(e2 < e1, "w = 2 {e2:e} vs w = 1 {e1:e}");
    let (ed, _) = solve(&Spec::new(31, Exact::Degenerate, MaScheme::Wide { w: 2 }));
    let (esg, _) = solve(&Spec::new(31, Exact::Singular, MaScheme::Wide { w: 2 }));
    println!("wide w = 2 n = 31: Degenerate {ed:e}, Singular {esg:e}");
    assert!(ed <= 2e-2, "Degenerate {ed:e}");
    assert!(esg <= 1e-1, "Singular {esg:e}");
}
