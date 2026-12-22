//! Runs one configuration of the UCX progress model and prints the numbers (states, time) and any counterexample.
//!
//! Usage: `ucx-progress-model <config> <n_pes> [threads] [trace_dir]`, or `ucx-progress-model list`.

use stateright::{Checker, Expectation, Model};
use std::time::Instant;
use ucx_progress_model::{UcxModel, configs};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 || args[1] == "list" {
        for n in configs::NAMES {
            println!("{n}");
        }
        return;
    }
    let name = &args[1];
    let n: usize = args.get(2).map(|s| s.parse().expect("n_pes")).unwrap_or(2);
    let threads: usize = args
        .get(3)
        .map(|s| s.parse().expect("threads"))
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        });
    let trace_dir = args.get(4).cloned();
    let cfg = configs::by_name(name, n).unwrap_or_else(|| panic!("unknown config {name}"));
    let model = UcxModel::new(cfg.clone());
    let props: Vec<(&'static str, Expectation)> = model
        .properties()
        .iter()
        .map(|p| (p.name, p.expectation.clone()))
        .collect();
    let t0 = Instant::now();
    let checker = model.clone().checker().threads(threads).spawn_bfs().join();
    let secs = t0.elapsed().as_secs_f64();
    println!(
        "RESULT config={} n={} threads={} states={} unique={} max_depth={} secs={:.2}",
        cfg.name,
        n,
        threads,
        checker.state_count(),
        checker.unique_state_count(),
        checker.max_depth(),
        secs
    );
    println!(
        "  bounds: emulated={} bg_progress={} bg_stops_at_begin_shutdown={} oob_rounds={} user_barriers={} program_steps={} tags={}",
        cfg.emulated,
        cfg.bg_progress,
        cfg.bg_stops_at_begin_shutdown,
        cfg.oob_rounds,
        cfg.user_barriers,
        model.progs[0].len(),
        model.ntags
    );
    println!("  fixes: {:?}", cfg.fixes);
    let disc = checker.discoveries();
    let mut failed = false;
    for (pname, exp) in &props {
        let found = disc.get(pname);
        let status = match (exp, found.is_some()) {
            (Expectation::Always, true) | (Expectation::Eventually, true) => {
                failed = true;
                "VIOLATED"
            }
            (Expectation::Always, false) | (Expectation::Eventually, false) => "holds",
            (Expectation::Sometimes, true) => "reached",
            (Expectation::Sometimes, false) => "not reached",
        };
        println!("  [{status}] {pname}");
        if let (Expectation::Always | Expectation::Eventually, Some(path)) = (exp, found) {
            let v = path.clone().into_vec();
            let init = v[0].0.clone();
            let actions: Vec<_> = v.iter().filter_map(|(_, a)| *a).collect();
            let text = model.format_path(&init, &actions);
            println!("    counterexample: {} steps", actions.len());
            if let Some(dir) = &trace_dir {
                let short: String = pname
                    .split(':')
                    .next()
                    .unwrap_or(pname)
                    .replace([' ', '/'], "_");
                let fname = format!("{dir}/{}-n{}-{}.trace.txt", cfg.name, n, short);
                std::fs::write(&fname, &text).expect("write trace");
                println!("    trace: {fname}");
            } else {
                println!("{text}");
            }
        }
    }
    println!(
        "  outcome: {}",
        if failed { "COUNTEREXAMPLE" } else { "PASS" }
    );
}
