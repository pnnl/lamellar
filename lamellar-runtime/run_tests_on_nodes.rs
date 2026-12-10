#!/usr/bin/env rust-script
//! ```cargo
//! [dependencies]
//! ```

//! Runs the Lamellar integration tests (`cargo test`) as many small Slurm allocations, one test and backend
//! configuration per allocation, and collects each run's output under a results directory.
//!
//! CAVEAT: this script has only been used on one Slurm cluster. It assumes `salloc` is available, that a
//! compute node can see the build directory (shared file system), and that `cargo` is on the PATH of the node
//! the script runs on. Expect to adapt it (allocation sizes, the number of cores per node, the lists of tests
//! and backends below) before it runs unchanged on another system. Settings that depend on the site are read
//! from the environment, see `site_slurm_args`:
//!   LAMELLAR_SLURM_PARTITION   salloc partition (unset: the cluster default)
//!   LAMELLAR_SLURM_EXCLUDE     nodes to avoid, passed as `--exclude=` (unset: none)
//!   LAMELLAR_TEST_RESULTS_DIR  where results go (default `test_results/nodes`, relative to the working directory)
//!
//! Run it with rust-script from `lamellar-runtime/`: `rust-script run_tests_on_nodes.rs --plan` lists what would run.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const TESTS: &[&str] = &[
    "__add",
    "__and",
    "__div",
    "__mul",
    "__rem",
    "__or",
    "__sub",
    "__xor",
    "fetch_add",
    "fetch_and",
    "fetch_div",
    "fetch_mul",
    "fetch_or",
    "fetch_rem",
    "fetch_sub",
    "fetch_xor",
    "load_store",
    "blocking_get_into_buffer_pe",
    "blocking_get__into_buffer",
    "get_into_buffer_unmanaged_pe",
    "get_into_buffer__unmanaged",
    "get_into_buffer__pe",
    "get_into__buffer",
    "blocking_get_buffer_pe",
    "blocking_get__buffer",
    "get_buffer__pe",
    "get__buffer",
    "blocking_get_pe",
    "__blocking_get",
    "get__pe",
    "__get",
    "put_all_buffer_unmanaged",
    "put_all__buffer",
    "put_all_unmanaged",
    "put__all",
    "put_buffer_unmanaged",
    "put__buffer",
    "put_pe_buffer_unmanaged",
    "put_pe__buffer",
    "put_pe__unmanaged",
    "put__pe",
    "put_unmanaged",
    "__put",
    "swap",
    "compare_exchange",
    // min/max: a `bin:` entry runs one whole test binary (`cargo test --test <name>`); a substring filter such as "_max" would
    // also match every `max__scatter`/`max_all` collective case and take hours
    "bin:network_atomic_ops",
    "bin:max",
    "bin:min",
    "bin:fetch_max",
    "bin:fetch_min",
    "bin:minmax_random",
    // whole binaries whose test names do not contain the binary name (`array_into` cases are
    // `<A>_into_<B>`) or that a substring would otherwise miss or over-match; `progress` is not
    // listed because tests/progress.rs currently has no live tests
    "bin:array_into",
    "bin:alltoall",
    "bin:alltoall_into_buffer",
    "bin:barrier_turn_wait",
    "and__all",
    "and_all_into_buffer",
    "and__at_pe",
    "and_at_pe_into_buffer",
    "and__scatter",
    "and_scatter_into_buffer",
    "__broadcast",
    "broadcast_from_pe_into_buffer",
    "gather__all",
    "gather_all_into_buffer",
    "gather__at_pe",
    "gather_at_pe_into_buffer",
    "max__all",
    "max_all_into_buffer",
    "max__at_pe",
    "max_at_pe_into_buffer",
    "max__scatter",
    "max_scatter_into_buffer",
    "min__all",
    "min_all_into_buffer",
    "min__at_pe",
    "min_at_pe_into_buffer",
    "min__scatter",
    "min_scatter_into_buffer",
    "_or__all",
    "_or_all_into_buffer",
    "_or__at_pe",
    "_or_at_pe_into_buffer",
    "_or__scatter",
    "_or_scatter_into_buffer",
    "prod__all",
    "prod_all_into_buffer",
    "prod__at_pe",
    "prod_at_pe_into_buffer",
    "prod__scatter",
    "prod_scatter_into_buffer",
    "scatter_from__pe",
    "scatter_from_pe_into_buffer",
    "sum__all",
    "sum_all_into_buffer",
    "sum__at_pe",
    "sum_at_pe_into_buffer",
    "sum__scatter",
    "sum_scatter_into_buffer",
    "xor__all",
    "xor_all_into_buffer",
    "xor__at_pe",
    "xor_at_pe_into_buffer",
    "xor__scatter",
    "xor_scatter_into_buffer",
];

const ALL_EXECUTORS: &[&str] = &["lamellar", "tokio", "async_std"];
const ALL_BATCHERS: &[&str] = &["team_am", "simple", "direct", "vec_simple", "vec_team_am"];
const ALL_CMD_QUEUES: &[&str] = &["batched", "geteager", "put", "putslots", "puteager"];
// libfabric-async is deprecated and no longer built.
const ALL_LAMELLAE: &[&str] = &[
    "ucx-basic",
    "ucx",
    "shmem-dist-emu",
    "shmem",
    "libfabric-safe-basic",
    "libfabric-basic",
    "libfabric",
    "rofi_c",
];

static EXCLUSIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const NODES: &str = "1";
const UNIT_TASKS: &str = "4";
const UNIT_CPUS_PER_TASK: &str = "4";

/// Site-specific Slurm settings come from the environment, so nothing about a particular cluster is built in:
///   LAMELLAR_SLURM_PARTITION   passed to salloc as `-p <value>` (unset: the cluster's default partition)
///   LAMELLAR_SLURM_EXCLUDE     passed to salloc as `--exclude=<value>`, a node list to avoid (unset: none)
fn site_slurm_args() -> Vec<String> {
    let mut a = Vec::new();
    if let Ok(p) = env::var("LAMELLAR_SLURM_PARTITION") {
        if !p.is_empty() {
            a.push("-p".to_string());
            a.push(p);
        }
    }
    if let Ok(x) = env::var("LAMELLAR_SLURM_EXCLUDE") {
        if !x.is_empty() {
            a.push(format!("--exclude={x}"));
        }
    }
    a
}

fn results_dir_name() -> String {
    env::var("LAMELLAR_TEST_RESULTS_DIR").unwrap_or_else(|_| "test_results/nodes".to_string())
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let resume = args.iter().any(|a| a == "--resume");
    let skip_build = args.iter().any(|a| a == "--skip-build");

    // --per-X sweeps full list; --X <val> pins a single value; neither = default (no env override)
    let per_executor = args.iter().any(|a| a == "--per-executor");
    let per_batcher = args.iter().any(|a| a == "--per-batcher");
    let per_cmd_queue = args.iter().any(|a| a == "--per-cmd-queue");
    let per_lamellae = args.iter().any(|a| a == "--per-lamellae");

    let executor_pin = arg_value(&args, "--executor");
    let batcher_pin = arg_value(&args, "--batcher");
    let cmd_queue_pin = arg_value(&args, "--cmd-queue");
    let lamellae_pin = arg_value(&args, "--lamellae");
    let test_filter = arg_value(&args, "--test");
    // --exclusive: give each unit a whole node (no packing with other units)
    let exclusive = args.iter().any(|a| a == "--exclusive");
    EXCLUSIVE.store(exclusive, std::sync::atomic::Ordering::Relaxed);

    let max_concurrent_tests = arg_value(&args, "--max-concurrent-tests")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(120);

    // --profile <name>  e.g. "release", "release-dev", "dev"  (default: "release")
    let profile = arg_value(&args, "--profile").unwrap_or_else(|| "release".to_string());

    // --features <feat1,feat2,...>  comma-separated
    let extra_features: Vec<String> = arg_value(&args, "--features")
        .map(|v| v.split(',').map(|f| f.trim().to_string()).collect())
        .unwrap_or_default();

    let executors: Vec<Option<&str>> = if per_executor {
        ALL_EXECUTORS.iter().map(|e| Some(*e)).collect()
    } else if let Some(ref v) = executor_pin {
        vec![Some(v.as_str())]
    } else {
        vec![None]
    };

    let batchers: Vec<Option<&str>> = if per_batcher {
        ALL_BATCHERS.iter().map(|b| Some(*b)).collect()
    } else if let Some(ref v) = batcher_pin {
        vec![Some(v.as_str())]
    } else {
        vec![None]
    };

    let cmd_queues: Vec<Option<&str>> = if per_cmd_queue {
        ALL_CMD_QUEUES.iter().map(|c| Some(*c)).collect()
    } else if let Some(ref v) = cmd_queue_pin {
        vec![Some(v.as_str())]
    } else {
        vec![None]
    };

    let lamellae: Vec<Option<&str>> = if per_lamellae {
        ALL_LAMELLAE.iter().map(|l| Some(*l)).collect()
    } else if let Some(ref v) = lamellae_pin {
        vec![Some(v.as_str())]
    } else {
        vec![None]
    };

    let results_dir_buf = PathBuf::from(results_dir_name());
    let results_dir = results_dir_buf.as_path();
    fs::create_dir_all(results_dir)?;

    if !skip_build {
        build(&profile, &extra_features)?;
    }

    let covering = args.iter().any(|a| a == "--covering");
    let units: Vec<Unit<'_>> = if let Some(log) = arg_value(&args, "--rerun") {
        rerun_units(&log)?
    } else if covering {
        covering_units(&test_filter)
    } else {
        let mut units = Vec::new();
        for test in TESTS {
            if let Some(ref f) = test_filter {
                if *test != f.as_str() {
                    continue;
                }
            }
            for &executor in &executors {
                for &batcher in &batchers {
                    for &cmd_queue in &cmd_queues {
                        for &lamellae in &lamellae {
                            units.push(Unit {
                                test,
                                lamellae,
                                executor,
                                batcher,
                                cmd_queue,
                            });
                        }
                    }
                }
            }
        }
        units
    };
    println!("{} test runs planned", units.len());
    if args.iter().any(|a| a == "--plan") {
        for u in &units {
            println!("{}", suffix_label(u));
        }
        return Ok(());
    }
    run_tests(
        results_dir,
        resume,
        &units,
        &profile,
        &extra_features,
        max_concurrent_tests,
    )?;
    Ok(())
}

fn build(profile: &str, extra_features: &[String]) -> Result<()> {
    println!("building test binaries (profile={})...", profile);
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "--profile", profile]);
    for feat in extra_features {
        cmd.args(["--features", feat]);
    }
    cmd.args(["--examples"]);
    cmd.args(["-j", "32"]);
    // the tests do not build the examples they launch (LAMELLAR_TEST_EXAMPLES_PREBUILT), so they must exist first
    if !cmd.status()?.success() {
        return Err(format!("example build failed").into());
    }
    let mut cmd = Command::new("cargo");
    cmd.args(["test", "--no-run", "--profile", profile]);
    for feat in extra_features {
        cmd.args(["--features", feat]);
    }
    cmd.args(["-j", "132"]);

    if !cmd.status()?.success() {
        return Err(format!("build failed").into());
    }
    Ok(())
}

/// One test run: a test and the backend configuration it runs under (None = leave the variable unset).
#[derive(Clone)]
struct Unit<'a> {
    test: &'static str,
    lamellae: Option<&'a str>,
    executor: Option<&'a str>,
    batcher: Option<&'a str>,
    cmd_queue: Option<&'a str>,
}

/// The single-node backends. They run every test under the default configuration.
const SHMEM_LAMELLAE: &[&str] = &["shmem-dist-emu", "shmem"];
/// The backends that get pairwise coverage of the configuration axes instead of a full sweep.
const NETWORK_LAMELLAE: &[&str] = &[
    "ucx-basic",
    "ucx",
    "libfabric-safe-basic",
    "libfabric-basic",
    "libfabric",
    "rofi_c",
];
const COVERING_EXECUTORS: &[&str] = &["lamellar", "tokio", "smol"];
const COVERING_CMD_QUEUES: &[&str] = &[
    "batched", "get", "geteager", "getslots", "put", "putslots", "puteager",
];

/// Rows of a pairwise covering array over the given factor sizes: every pair of values of any two factors appears in
/// at least one row. Greedy: repeatedly take the full combination that covers the most uncovered pairs.
fn pairwise_rows(levels: &[usize]) -> Vec<Vec<usize>> {
    let n = levels.len();
    let mut combos: Vec<Vec<usize>> = vec![vec![]];
    for &l in levels {
        combos = combos
            .into_iter()
            .flat_map(|c| {
                (0..l).map(move |v| {
                    let mut c = c.clone();
                    c.push(v);
                    c
                })
            })
            .collect();
    }
    let mut uncovered = std::collections::HashSet::new();
    for a in 0..n {
        for b in a + 1..n {
            for va in 0..levels[a] {
                for vb in 0..levels[b] {
                    uncovered.insert((a, va, b, vb));
                }
            }
        }
    }
    let pairs_of = |c: &Vec<usize>| -> Vec<(usize, usize, usize, usize)> {
        let mut v = Vec::new();
        for a in 0..n {
            for b in a + 1..n {
                v.push((a, c[a], b, c[b]));
            }
        }
        v
    };
    let mut rows = Vec::new();
    while !uncovered.is_empty() {
        let best = combos
            .iter()
            .max_by_key(|c| {
                pairs_of(c)
                    .iter()
                    .filter(|p| uncovered.contains(*p))
                    .count()
            })
            .unwrap()
            .clone();
        for p in pairs_of(&best) {
            uncovered.remove(&p);
        }
        rows.push(best);
    }
    rows
}

/// The `--covering` plan: every selected test runs once per single-node backend with the default configuration, and once
/// on a network backend under a configuration taken from a pairwise covering array of (lamellae, executor, batcher,
/// command queue). Consecutive tests take consecutive rows, so across the test list every pair of values of any two
/// axes is exercised, at about 1/3 the cost of the full per-lamellae sweep.
fn covering_units(test_filter: &Option<String>) -> Vec<Unit<'static>> {
    let rows = pairwise_rows(&[
        NETWORK_LAMELLAE.len(),
        COVERING_EXECUTORS.len(),
        ALL_BATCHERS.len(),
        COVERING_CMD_QUEUES.len(),
    ]);
    let mut units = Vec::new();
    let mut next_row = 0usize;
    for test in TESTS {
        if let Some(f) = test_filter {
            if *test != f.as_str() {
                continue;
            }
        }
        for l in SHMEM_LAMELLAE {
            units.push(Unit {
                test,
                lamellae: Some(l),
                executor: None,
                batcher: None,
                cmd_queue: None,
            });
        }
        for _ in 0..rows.len() {
            let r = &rows[next_row % rows.len()];
            next_row += 1;
            let l = NETWORK_LAMELLAE[r[0]];
            units.push(Unit {
                test,
                lamellae: Some(l),
                executor: Some(COVERING_EXECUTORS[r[1]]),
                batcher: Some(ALL_BATCHERS[r[2]]),
                cmd_queue: Some(COVERING_CMD_QUEUES[r[3]]),
            });
            break;
        }
    }
    units
}

/// The units of the `FAIL <label>` lines of an earlier run's log, for `--rerun <log>`. A label is the test name followed by
/// `_l_<lamellae>` and, when the run pinned a configuration, `_<executor>_b_<batcher>_cq_<command queue>`.
fn rerun_units(log: &str) -> Result<Vec<Unit<'static>>> {
    fn leak(s: &str) -> &'static str {
        Box::leak(s.to_string().into_boxed_str())
    }
    let mut units = Vec::new();
    for line in fs::read_to_string(log)?.lines() {
        let Some(rest) = line.strip_prefix("FAIL ") else {
            continue;
        };
        let label = rest.split_whitespace().next().unwrap_or("");
        let Some(at) = label.find("_l_") else {
            return Err(format!("cannot parse label {label}").into());
        };
        let (name, suffix) = (&label[..at], &label[at + 3..]);
        let test = TESTS
            .iter()
            .find(|t| test_label(t) == name)
            .ok_or_else(|| format!("unknown test {name}"))?;
        let lamellae = ALL_LAMELLAE
            .iter()
            .find(|l| suffix == **l || suffix.starts_with(&format!("{l}_")))
            .ok_or_else(|| format!("unknown lamellae in {label}"))?;
        let tail = suffix[lamellae.len()..].trim_start_matches('_');
        if tail.is_empty() {
            units.push(Unit {
                test,
                lamellae: Some(lamellae),
                executor: None,
                batcher: None,
                cmd_queue: None,
            });
        } else {
            let (executor, rest) = tail
                .split_once("_b_")
                .ok_or_else(|| format!("cannot parse {label}"))?;
            let (batcher, cmd_queue) = rest
                .split_once("_cq_")
                .ok_or_else(|| format!("cannot parse {label}"))?;
            units.push(Unit {
                test,
                lamellae: Some(lamellae),
                executor: Some(leak(executor)),
                batcher: Some(leak(batcher)),
                cmd_queue: Some(leak(cmd_queue)),
            });
        }
    }
    Ok(units)
}

struct PendingTest {
    label: String,
    output_path: PathBuf,
    child: Child,
}

/// The name a test goes by in output file names: a `bin:` entry (a whole test binary) without the colon.
fn test_label(test: &str) -> String {
    test.replace(':', "_")
}

fn suffix_label(u: &Unit<'_>) -> String {
    format!(
        "{}{}",
        test_label(u.test),
        suffix(u.lamellae, u.executor, u.batcher, u.cmd_queue)
    )
}

fn suffix(
    lamellae: Option<&str>,
    executor: Option<&str>,
    batcher: Option<&str>,
    cmd_queue: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let Some(l) = lamellae {
        parts.push(format!("l_{}", l));
    }
    if let Some(e) = executor {
        parts.push(e.to_string());
    }
    if let Some(b) = batcher {
        parts.push(format!("b_{}", b));
    }
    if let Some(c) = cmd_queue {
        parts.push(format!("cq_{}", c));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("_{}", parts.join("_"))
    }
}

fn run_tests(
    results_dir: &Path,
    resume: bool,
    units: &[Unit<'_>],
    profile: &str,
    extra_features: &[String],
    max_concurrent_tests: usize,
) -> Result<()> {
    let mut pending: Vec<PendingTest> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for u in units {
        let (test, executor, batcher, cmd_queue, lamellae) =
            (&u.test, u.executor, u.batcher, u.cmd_queue, u.lamellae);
        {
            {
                {
                    {
                        let suf = suffix(lamellae, executor, batcher, cmd_queue);
                        let label = format!("{}{}", test_label(test), suf);
                        let output_path = results_dir.join(format!("{}.out", label));

                        if resume && output_path.exists() {
                            println!("skip {} (output exists)", label);
                            continue;
                        }

                        let out_file = fs::File::create(&output_path)?;
                        let err_file = out_file.try_clone()?;

                        let mut cmd = Command::new("salloc");
                        // One unit needs at most 16 cores (4 PEs x PE=4) and its cases run one at a time, so a whole 64-core
                        // node is mostly idle. Ask for just those cores (4 tasks x 4 cpus: PRRTE needs one slot per PE) and
                        // Slurm packs several units onto a node, each confined to its own cores.
                        cmd.args([
                            "-N",
                            NODES,
                            "-n",
                            UNIT_TASKS,
                            "-c",
                            UNIT_CPUS_PER_TASK,
                            "--time=16:00:00",
                        ]);
                        cmd.args(site_slurm_args());
                        if EXCLUSIVE.load(std::sync::atomic::Ordering::Relaxed) {
                            cmd.arg("--exclusive");
                        }
                        cmd
                            // .args(["cargo", "test", test, "--no-fail-fast", "--profile", profile]);
                            .args(["cargo", "test"]);
                        match test.strip_prefix("bin:") {
                            Some(bin) => cmd.args(["--test", bin]),
                            None => cmd.arg(test),
                        };
                        cmd.args(["--profile", profile]);
                        for feat in extra_features {
                            cmd.args(["--features", feat.as_str()]);
                        }
                        // --no-capture: libtest otherwise buffers each case's stdout/stderr and prints a failure's
                        // detail only when the whole binary finishes, which for these runs is hours later. With the
                        // flag the harness's output (the assert_cmd `Result:` line, and on failure the launcher's
                        // stderr) reaches the .out file as the case ends, so `grep FAILED -A20` on a running job
                        // shows what went wrong. The per-case `test <name> ... ok` lines were streamed already.
                        cmd.args(["--", "--test-threads=2", "--no-capture"]);
                        cmd.stdout(Stdio::from(out_file))
                            .stderr(Stdio::from(err_file));

                        if let Some(e) = executor {
                            cmd.env("LAMELLAR_EXECUTOR", e);
                        }
                        if let Some(b) = batcher {
                            cmd.env("LAMELLAR_BATCHER", b);
                        }
                        if let Some(c) = cmd_queue {
                            cmd.env("LAMELLAR_CMD_QUEUE", c);
                        }
                        if let Some(l) = lamellae {
                            cmd.env("LAMELLAR_BACKEND", l);
                        }
                        cmd.env("LAMELLAR_TEST_PROFILE", profile);
                        // every example was built above (or by the caller, with --skip-build): the tests must not build any
                        cmd.env("LAMELLAR_TEST_EXAMPLES_PREBUILT", "1");

                        let child = cmd.spawn()?;
                        println!("spawned {} -> {}", label, output_path.display());
                        pending.push(PendingTest {
                            label,
                            output_path,
                            child,
                        });

                        while pending.len() >= max_concurrent_tests {
                            if let Some(pos) =
                                pending.iter_mut().position(|p| match p.child.try_wait() {
                                    Ok(Some(_)) => true,
                                    _ => false,
                                })
                            {
                                let mut p = pending.remove(pos);
                                let status = p.child.wait()?;
                                if status.success() {
                                    println!("ok   {}", p.label);
                                } else {
                                    println!("FAIL {} ({})", p.label, status);
                                    failed.push(p.label);
                                }
                            } else {
                                std::thread::sleep(std::time::Duration::from_millis(1000));
                            }
                        }
                    }
                }
            }
        }
    }

    println!("waiting for {} jobs...", pending.len());

    for mut p in pending {
        let status = p.child.wait()?;
        if status.success() {
            println!("ok   {}", p.label);
        } else {
            println!("FAIL {} ({})", p.label, status);
            failed.push(p.label);
        }
    }

    if !failed.is_empty() {
        eprintln!("\nfailed ({}):", failed.len());
        for f in &failed {
            eprintln!("  {}", f);
        }
        return Err(format!("{} tests failed", failed.len()).into());
    }

    println!("\nall tests passed");
    Ok(())
}
