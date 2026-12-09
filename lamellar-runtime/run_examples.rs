#!/usr/bin/env rust-script
//! ```cargo
//! [dependencies]
//! cmd_lib = "2.0.0"
//! chrono = "0.4"
//! clap = { version = "4", features = ["derive"] }
//! rand = "0.9"
//! rand_chacha = "0.9"
//! serde = { version = "1", features = ["derive"] }
//! serde_json = "1"
//! ```

// Runs the Lamellar examples across lamellae, executors, batchers and command-queue settings, submitting the
// work as Slurm allocations (`salloc`) and collecting every example's output under a results directory. It
// mirrors the scheduling logic of the original shell example runner and is meant to be run with rust-script from `lamellar-runtime/`.
//
// CAVEAT: this script has only been used on one Slurm cluster. It assumes `salloc`/`srun` are available, that
// compute nodes can see the build directory (shared file system), and a node layout like that cluster's. Expect to
// adapt it before it runs unchanged on another system. Site-specific settings come from the environment:
//   LAMELLAR_SLURM_PARTITION   salloc partition, passed as `-p <value>` (unset: the cluster's default)
//   LAMELLAR_SLURM_EXCLUDE     nodes to avoid, passed as `--exclude=<value>` (unset: none)
//   LAMELLAR_RESULTS_DIR       base directory for results (default `lamellar_results` in the working directory)
use clap::{Parser, ValueEnum};
use cmd_lib::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, BufRead, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use rand::{Rng, SeedableRng, seq::SliceRandom};
use rand_chacha::ChaCha8Rng;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Site-specific Slurm settings come from the environment, so nothing about a particular cluster is built in.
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

// ---------------------------------------------------------------------------
// Config enums — parsed directly from the CLI via `ValueEnum`.
// `#[value(name = ...)]` keeps the exact snake_case strings used in file tags.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, ValueEnum, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
enum Executor {
    Lamellar,
    Tokio,
    #[value(name = "smol", alias = "async_std")]
    Smol,
    #[value(name = "single_thread")]
    SingleThread,
}

#[derive(Clone, Debug, ValueEnum, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
enum Batcher {
    #[value(name = "team_am")]
    TeamAm,
    Simple,
    Direct,
    #[value(name = "vec_simple")]
    VecSimple,
    #[value(name = "vec_team_am")]
    VecTeamAm,
}

#[derive(Clone, Debug, ValueEnum, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
enum CommandQueue {
    Batched,
    Get,
    #[value(name = "geteager")]
    GetEager,
    #[value(name = "getslots")]
    GetSlots,
    Put,
    #[value(name = "putslots")]
    PutSlots,
    #[value(name = "puteager")]
    PutEager,
}

#[derive(Clone, Debug, ValueEnum, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
enum Lamellae {
    #[value(name = "libfabric-safe-basic")]
    LibfabricSafeBasic,
    #[value(name = "libfabric-basic")]
    LibfabricBasic,
    Libfabric,
    #[value(name = "ucx-basic")]
    UcxBasic,
    Ucx,
    #[value(name = "rofi_c", alias = "rofi-c")]
    RofiC,
    Local,
    #[value(name = "shmem-dist-emu")]
    ShmemDistEmu,
    Shmem,
}

#[derive(Clone, Debug, ValueEnum, Serialize, Deserialize)]
enum Coverage {
    T1,
    T2,
}

/// Blanket helper: derive the canonical string straight from `ValueEnum`,
/// replacing the four hand-written `as_str` impls.
trait AsString: ValueEnum {
    fn as_string(&self) -> String {
        self.to_possible_value().unwrap().get_name().to_string()
    }
}
impl AsString for Executor {}
impl AsString for Batcher {}
impl AsString for CommandQueue {}
impl AsString for Lamellae {}
impl AsString for Coverage {}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(value)?)?;
    Ok(())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let data = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&data)?)
}

/// Best-effort append of a launcher diagnostic line to a result file; logs a
/// warning to stdout instead of failing if the append itself fails.
fn append_diag(path: &Path, context: &str, msg: &str) {
    let result = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(f, "{}", msg)
    })();
    if let Err(e) = result {
        println!(
            "warning: failed to write launcher diagnostics for {}: {}",
            context, e
        );
    }
}

const GB: usize = 1024 * 1024 * 1024;
const MAX_THREADS: u32 = 64;
// Bandwidth examples get split across this many independent 2-node
// allocations instead of one, so they run in parallel salloc jobs.
const BANDWIDTH_SHARDS: usize = 4;
const MIN_TIMEOUT_SECONDS: u64 = 30;
const MAX_TIMEOUT_SECONDS: u64 = 15 * 60;

const LAMELLAR_WORLD_TIME_MARKER: &str = "[LAMELLAR_MAIN] world build time:";
const APPLICATION_TIME_MARKER: &str = "[LAMELLAR_MAIN] application time:";

/// Build a t=2 covering array. Retries with successive seeds until it hits
/// the v_max1 * v_max2 lower bound (or `max_tries` runs out).
pub fn covering_array_t2(levels: &[usize], seed: u64, max_tries: u64) -> Vec<Vec<usize>> {
    assert!(levels.len() >= 2);

    // Sort columns by level, descending, so the seed step hits the lower bound.
    let mut perm: Vec<usize> = (0..levels.len()).collect();
    perm.sort_by(|&a, &b| levels[b].cmp(&levels[a]));

    // Column 0 is always the node-config dimension (see `gen_configs`), and
    // node count is the scarcest/most expensive resource this array
    // schedules. The seed step below pairs perm[0]/perm[1] via a full cross
    // product, which gives an exactly even row count per value of those two
    // columns; every later column only gets filled in by the greedy
    // horizontal/vertical steps, which carry no balance guarantee. Column 0
    // usually has few levels, so pure level-descending order stranded it
    // outside the seed and let those unbalanced later steps decide how many
    // rows land on each node count (observed skew: 16-node config running
    // noticeably more/fewer tests than the others). Force it into the seed
    // pair so every node count gets the same number of rows.
    if let Some(pos) = perm.iter().position(|&c| c == 0) {
        if pos > 1 {
            let node_col = perm.remove(pos);
            perm.insert(1, node_col);
        }
    }
    let sorted: Vec<usize> = perm.iter().map(|&i| levels[i]).collect();
    let target = sorted[0] * sorted[1];

    let mut best: Vec<Vec<usize>> = Vec::new();
    for t in 0..max_tries {
        let ca = build(&sorted, seed.wrapping_add(t));
        if ca.len() == target {
            best = ca;
            break;
        }
        if best.is_empty() || ca.len() < best.len() {
            best = ca;
        }
    }

    // Un-permute back to original column order.
    best.into_iter()
        .map(|row| {
            let mut out = vec![0; row.len()];
            for (new, &orig) in perm.iter().enumerate() {
                out[orig] = row[new];
            }
            out
        })
        .collect()
}

fn build(levels: &[usize], seed: u64) -> Vec<Vec<usize>> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let k = levels.len();

    // Seed: all pairs of the first two columns.
    let mut rows: Vec<Vec<usize>> = (0..levels[0])
        .flat_map(|a| (0..levels[1]).map(move |b| vec![a, b]))
        .collect();
    rows.shuffle(&mut rng);

    for p in 2..k {
        // Track uncovered (prior_col, prior_val, new_val) triples.
        let mut uncovered: HashSet<(usize, usize, usize)> = (0..p)
            .flat_map(|c| {
                (0..levels[c]).flat_map(move |cv| (0..levels[p]).map(move |nv| (c, cv, nv)))
            })
            .collect();

        // Horizontal: assign new column in each existing row greedily.
        for row in rows.iter_mut() {
            let best = (0..levels[p])
                .max_by_key(|&nv| {
                    (0..p)
                        .filter(|&c| uncovered.contains(&(c, row[c], nv)))
                        .count()
                })
                .unwrap();
            row.push(best);
            for c in 0..p {
                uncovered.remove(&(c, row[c], best));
            }
        }

        // Vertical: add rows for whatever's left.
        while !uncovered.is_empty() {
            let mut new_row = vec![usize::MAX; p + 1];
            let &(sc, sv, snv) = uncovered.iter().next().unwrap();
            new_row[sc] = sv;
            new_row[p] = snv;

            let mut pairs: Vec<_> = uncovered.iter().cloned().collect();
            pairs.sort();
            pairs.shuffle(&mut rng);
            for (c, cv, nv) in pairs {
                if nv == new_row[p] && (new_row[c] == usize::MAX || new_row[c] == cv) {
                    new_row[c] = cv;
                    uncovered.remove(&(c, cv, nv));
                }
            }
            for (col, v) in new_row.iter_mut().enumerate() {
                if *v == usize::MAX {
                    *v = rng.random_range(0..levels[col]);
                }
            }
            rows.push(new_row);
        }
    }
    rows
}

pub fn covering_array_t1(levels: &[usize]) -> Vec<Vec<usize>> {
    let n = *levels.iter().max().unwrap();
    (0..n)
        .map(|i| levels.iter().map(|&v| i % v).collect())
        .collect()
}

// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct GlobalParams {
    lamellae: Vec<Lamellae>,
    executor: Vec<Executor>,
    batcher: Vec<Batcher>,
    command_queue: Vec<CommandQueue>,
}

/// If the user passed nothing for a dimension, fall back to all variants.
fn defaulted<T: ValueEnum + Clone>(input: &[T]) -> Vec<T> {
    if input.is_empty() {
        T::value_variants().to_vec()
    } else {
        input.to_vec()
    }
}

impl GlobalParams {
    fn new(args: &CliArgs) -> Self {
        Self {
            lamellae: defaulted(&args.lamellae),
            executor: defaulted(&args.executor),
            batcher: defaulted(&args.batcher),
            command_queue: defaulted(&args.command_queue),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct NodeConfig {
    nodes: u32,
    pes_per_node: u32,
    threads_per_pe: u32,
    heap_size: usize,
    time: u64,
    // Per-example process kill-timeout ceiling in seconds, passed to
    // base_time_out_for_config's .min() instead of the global
    // MAX_TIMEOUT_SECONDS, so a config (e.g. bandwidth examples) can cap
    // individual runs tighter than the default 30 minutes.
    max_timeout_secs: u64,
    // Distinguishes otherwise-identical NodeConfigs (e.g. the 4 bandwidth
    // shards) so they get separate BTreeMap entries, separate result dirs,
    // and separate salloc allocations instead of collapsing into one.
    shard: usize,
}

impl NodeConfig {
    fn total_pes(&self, lamellae: &Lamellae) -> u32 {
        match lamellae {
            Lamellae::Local => 1,
            _ => self.nodes * self.pes_per_node,
        }
    }

    // Shard 0 keeps the pre-existing dirname/job-name format so resuming an
    // old run (and every non-bandwidth NodeConfig, which is always shard 0)
    // is unaffected; only shard>0 (the extra bandwidth shards) gets a suffix.
    fn dirname(&self) -> String {
        if self.shard == 0 {
            format!(
                "n{}_p{}_t{}",
                self.nodes, self.pes_per_node, self.threads_per_pe
            )
        } else {
            format!(
                "n{}_p{}_t{}_s{}",
                self.nodes, self.pes_per_node, self.threads_per_pe, self.shard
            )
        }
    }
}

#[derive(Clone, Debug)]
struct Examples {
    results_dir: PathBuf,
    version_dir: String,
    output_dir: PathBuf,
    run_plan: RunPlan,
    allocation_groups: BTreeMap<String, Vec<ExampleAllocationGroup>>,
}

impl Examples {
    fn resolve_root_dir(args: &CliArgs) -> Result<PathBuf> {
        let cwd = env::current_dir()?;
        if cwd.join("examples").is_dir() {
            return Ok(cwd);
        }

        if let Some(parent) = args.target_dir.parent() {
            if parent.join("examples").is_dir() {
                return Ok(parent.to_path_buf());
            }
        }

        Err(format!(
            "could not locate repository root containing examples/ (cwd={}, target_dir={})",
            cwd.display(),
            args.target_dir.display()
        )
        .into())
    }

    fn new(
        args: &CliArgs,
        params: GlobalParams,
        node_configs: Vec<NodeConfig>,
        bw_configs: Vec<NodeConfig>,
    ) -> Result<Self> {
        let root_dir = Self::resolve_root_dir(args)?;
        let src_dir = root_dir.join("examples");
        let target_dir = args.target_dir.clone();
        let results_dir = root_dir.join(&args.results_dir);
        let version_dir = args.version_dir.clone();
        let versioned_results_dir = results_dir.join(&version_dir);
        let output_dir = args
            .output_dir_base
            .clone()
            .expect("output_dir_base should be set in validate");
        let plan_path = Self::run_plan_path(&results_dir, &version_dir);
        let run_plan = if args.resume {
            if plan_path.exists() {
                RunPlan::read_from(&plan_path)?
            } else {
                return Err(format!(
                    "resume requested but run plan not found: {}",
                    plan_path.display()
                )
                .into());
            }
        } else {
            let base_seed = args.seed.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("system time before UNIX_EPOCH")
                    .as_nanos() as u64
            });
            RunPlan::from_runtime_args(args, &params, base_seed)
        };
        let base_args = run_plan.args.clone();
        let base_params = GlobalParams::new(&base_args);
        let mut next_seed = base_args.seed.ok_or("run plan missing seed")?;

        let mut allocation_groups = BTreeMap::new();

        let sub_dirs = Self::get_sub_dirs(&src_dir)?;
        for sub_dir in &sub_dirs {
            let sub_dir_name = sub_dir
                .file_name()
                .ok_or_else(|| format!("invalid examples subdirectory: {}", sub_dir.display()))?
                .to_str()
                .ok_or_else(|| {
                    format!(
                        "examples subdirectory name is not valid UTF-8: {}",
                        sub_dir.display()
                    )
                })?;

            // The "bandwidths" group uses a dedicated node config; everything
            // else fans out across all node configs.
            let configs: &[NodeConfig] = if sub_dir_name == "bandwidths" {
                &bw_configs
            } else {
                &node_configs
            };

            let example_names = ExampleAllocationGroup::example_names_in_dir(sub_dir)?;
            if example_names.is_empty() {
                // covering_array_t1/build divide/index by each column's level
                // count, so a zero-example subdirectory would panic the whole
                // process rather than just skipping this one group.
                println!(
                    "Skipping {}: no example .rs files found in {}",
                    sub_dir_name,
                    sub_dir.display()
                );
                continue;
            }
            let grouped_configs = if args.resume {
                let mut merged: BTreeMap<NodeConfig, BTreeMap<String, Vec<RunConfig>>> =
                    BTreeMap::new();
                let mut missing_configs: Vec<NodeConfig> = Vec::new();

                for config in configs {
                    let payload_path = versioned_results_dir
                        .join(sub_dir_name)
                        .join(config.dirname())
                        .join("worker_payload.json");

                    if !payload_path.exists() {
                        missing_configs.push(config.clone());
                        continue;
                    }

                    let payload = WorkerPayload::read_from(&payload_path)?;
                    let grouped = Self::gen_configs_from_payload(&example_names, &payload, config)?;

                    for (node_cfg, by_example) in grouped {
                        let entry = merged.entry(node_cfg).or_default();
                        for (example_name, mut run_list) in by_example {
                            entry.entry(example_name).or_default().append(&mut run_list);
                        }
                    }
                }

                // Any node config with no worker_payload.json on disk was
                // never planned in a prior run (e.g. the launcher was
                // interrupted before reaching it) — backfill it with a fresh
                // covering array instead of silently dropping it.
                if !missing_configs.is_empty() {
                    let grouped = Self::gen_configs(
                        &example_names,
                        &missing_configs,
                        &base_params,
                        &base_args.coverage,
                        next_seed,
                    );
                    next_seed = next_seed.wrapping_add(1);
                    for (node_cfg, by_example) in grouped {
                        merged.entry(node_cfg).or_default().extend(by_example);
                    }
                }

                merged
            } else {
                let grouped = Self::gen_configs(
                    &example_names,
                    configs,
                    &base_params,
                    &base_args.coverage,
                    next_seed,
                );
                next_seed = next_seed.wrapping_add(1);
                grouped
            };

            let mut allocations = Vec::new();

            for (node_config, example_configs) in grouped_configs {
                allocations.push(ExampleAllocationGroup::new(
                    sub_dir_name,
                    &target_dir,
                    &base_args.profile,
                    &versioned_results_dir,
                    node_config,
                    example_configs,
                )?);
            }

            allocation_groups.insert(sub_dir_name.to_string(), allocations);
        }

        Ok(Self {
            results_dir,
            version_dir,
            output_dir,
            run_plan,
            allocation_groups,
        })
    }

    fn gen_configs(
        names: &[String],
        node_configs: &[NodeConfig],
        params: &GlobalParams,
        coverage: &Coverage,
        seed: u64,
    ) -> BTreeMap<NodeConfig, BTreeMap<String, Vec<RunConfig>>> {
        fn allows_multi_node(lamellae: &Lamellae) -> bool {
            !matches!(
                lamellae,
                Lamellae::Local | Lamellae::ShmemDistEmu | Lamellae::Shmem
            )
        }

        // Examples whose logic assumes more than one PE will exist (e.g. they
        // build a subteam that references a specific non-zero PE id). The
        // `Local` lamellae always forces num_pes=1 (see NodeConfig::total_pes),
        // so pairing one of these examples with `Local` is a combination that
        // can never pass -- substitute a different lamellae for that row
        // instead, same as the multi-node substitution above.
        const NEEDS_MULTI_PE: &[&str] = &[
            "am_local_memregions",
            "stress_test",
            "onnode_suballoc",
            "am_latency",
            "put_latency",
            "serde_rdma_pingpong",
            "rdma_get",
            "rdma_put",
            "random_team",
        ];
        let allowed_non_local: Vec<Lamellae> = params
            .lamellae
            .iter()
            .cloned()
            .filter(|l| !matches!(l, Lamellae::Local))
            .collect();

        // Configs that are identical except for `shard` (e.g. the bandwidth
        // shards) aren't a genuine covering-array dimension — they're the
        // same work, just replicated so it can run in parallel across
        // multiple allocations. Treating them as a real column multiplies
        // the array size by shard count instead of splitting it, so size the
        // array as if there were only one config and round-robin the
        // resulting rows across the shards afterward instead.
        let shards_only = node_configs.len() > 1
            && node_configs.iter().all(|c| {
                c.nodes == node_configs[0].nodes
                    && c.pes_per_node == node_configs[0].pes_per_node
                    && c.threads_per_pe == node_configs[0].threads_per_pe
                    && c.heap_size == node_configs[0].heap_size
                    && c.time == node_configs[0].time
            });

        let levels = [
            if shards_only { 1 } else { node_configs.len() },
            names.len(),
            params.lamellae.len(),
            params.executor.len(),
            params.batcher.len(),
            params.command_queue.len(),
        ];

        let mut ca = match coverage {
            Coverage::T1 => covering_array_t1(&levels),
            Coverage::T2 => covering_array_t2(&levels, seed, 100),
        };

        // Rows are equal-length, so lexicographic Vec ordering matches the
        // old hand-rolled `.cmp().then()...` chain.
        ca.sort();

        // Rows that pair a multi-node config with Local/Shmem describe a
        // combination that can never run. Rather than dropping such a row
        // (which would also throw away the node_config/name/executor/batcher/
        // command_queue pairs it was carrying, silently breaking the t=2
        // coverage guarantee for those columns), substitute a lamellae value
        // that is actually valid for a multi-node run and keep the row.
        let allowed_lamellae: Vec<Lamellae> = params
            .lamellae
            .iter()
            .cloned()
            .filter(allows_multi_node)
            .collect();

        let mut configs: BTreeMap<NodeConfig, BTreeMap<String, Vec<RunConfig>>> = BTreeMap::new();

        for (i, row) in ca.into_iter().enumerate() {
            let node_cfg = if shards_only {
                node_configs[i % node_configs.len()].clone()
            } else {
                node_configs[row[0]].clone()
            };
            let name = names[row[1]].clone();
            let mut lamellae = params.lamellae[row[2]].clone();
            if !allows_multi_node(&lamellae) && node_cfg.nodes != 1 {
                if allowed_lamellae.is_empty() {
                    // No lamellae variant supports multi-node runs; the row
                    // genuinely can't be executed.
                    continue;
                }
                lamellae = allowed_lamellae[row[2] % allowed_lamellae.len()].clone();
            }
            if matches!(lamellae, Lamellae::Local) && NEEDS_MULTI_PE.contains(&name.as_str()) {
                if allowed_non_local.is_empty() {
                    // No lamellae variant besides Local is configured; the
                    // row genuinely can't be executed.
                    continue;
                }
                lamellae = allowed_non_local[row[2] % allowed_non_local.len()].clone();
            }
            let run_config = RunConfig {
                lamellae,
                executor: params.executor[row[3]].clone(),
                batcher: params.batcher[row[4]].clone(),
                command_queue: params.command_queue[row[5]].clone(),
                seed,
            };
            // The lamellae substitution above can map two distinct CA rows
            // onto the same RunConfig for a given (node_cfg, name). Since
            // completion is tracked in a RunConfig-keyed map, a duplicate
            // here would make total_configs overcount and `is_complete()`
            // unreachable, so drop repeats rather than pushing them.
            let run_list = configs
                .entry(node_cfg)
                .or_default()
                .entry(name)
                .or_default();
            if !run_list.contains(&run_config) {
                run_list.push(run_config);
            }
        }
        configs
    }

    fn gen_configs_from_payload(
        names: &[String],
        payload: &WorkerPayload,
        default_node_config: &NodeConfig,
    ) -> Result<BTreeMap<NodeConfig, BTreeMap<String, Vec<RunConfig>>>> {
        let name_set: HashSet<&str> = names.iter().map(String::as_str).collect();

        let node_cfg = NodeConfig {
            nodes: payload.nodes,
            pes_per_node: payload.pes_per_node,
            threads_per_pe: payload.threads_per_pe,
            heap_size: default_node_config.heap_size,
            time: default_node_config.time,
            max_timeout_secs: default_node_config.max_timeout_secs,
            shard: default_node_config.shard,
        };

        let mut configs: BTreeMap<NodeConfig, BTreeMap<String, Vec<RunConfig>>> = BTreeMap::new();
        for example in &payload.ca_examples {
            if !name_set.contains(example.name.as_str()) {
                return Err(format!("payload referenced unknown example {}", example.name).into());
            }

            for run_config in &example.run_configs {
                configs
                    .entry(node_cfg.clone())
                    .or_default()
                    .entry(example.name.clone())
                    .or_default()
                    .push(run_config.clone());
            }
        }

        Ok(configs)
    }

    fn run_plan_path(results_dir: &Path, version_dir: &str) -> PathBuf {
        results_dir.join(version_dir).join("run_plan.json")
    }

    fn get_sub_dirs(examples_dir: &Path) -> Result<Vec<PathBuf>> {
        let mut sub_dirs = Vec::new();
        for entry in fs::read_dir(examples_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                sub_dirs.push(entry.path());
            }
        }
        sub_dirs.sort();
        Ok(sub_dirs)
    }

    fn prep_directories(&self, resume: bool, no_archive: bool) -> Result<()> {
        let results_name = self
            .results_dir
            .file_name()
            .ok_or("results_dir must have a terminal path component")?;
        let output_results_dir = self.output_dir.join(results_name);

        if resume {
            fs::create_dir_all(self.results_dir.join(&self.version_dir))?;
            self.sync_group_dirs_and_plans()?;
            return Ok(());
        }

        if output_results_dir.exists() {
            if no_archive {
                Self::remove_existing_path(&output_results_dir)?;
            } else {
                let timestamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
                let archived_real = self.output_dir.join(format!(
                    "{}_{}",
                    results_name.to_string_lossy(),
                    timestamp
                ));
                fs::rename(&output_results_dir, &archived_real)?;

                let archived_root = env::current_dir()?
                    .join("archived_results")
                    .join(&self.version_dir);
                fs::create_dir_all(&archived_root)?;
                let archived_link = archived_root.join(&timestamp);
                Self::remove_existing_path(&archived_link)?;
                let archived_version_dir = archived_real.join(&self.version_dir);
                std::os::unix::fs::symlink(&archived_version_dir, &archived_link)?;
            }
        }

        fs::create_dir_all(&output_results_dir)?;
        Self::remove_existing_path(&self.results_dir)?;
        if let Some(parent) = self.results_dir.parent() {
            fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(&output_results_dir, &self.results_dir)?;

        // Keep a versioned subdirectory available under the active results path.
        fs::create_dir_all(self.results_dir.join(&self.version_dir))?;

        self.sync_group_dirs_and_plans()?;

        Ok(())
    }

    fn sync_group_dirs_and_plans(&self) -> Result<()> {
        for groups in self.allocation_groups.values() {
            for group in groups {
                group.prep_directories()?;
            }
        }
        self.run_plan
            .write_to(&Self::run_plan_path(&self.results_dir, &self.version_dir))?;
        Ok(())
    }

    fn remove_existing_path(path: &Path) -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_dir() => fs::remove_dir_all(path)?,
            Ok(_) => fs::remove_file(path)?, // regular file or symlink
            Err(_) => {}                     // didn't exist
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct ExampleAllocationGroup {
    name: String,
    results_dir: PathBuf,
    node_config: NodeConfig,
    ca_examples: Vec<WorkerCaExample>,
    examples: Vec<ExampleConfig>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WorkerPayload {
    args: CliArgs,
    group_name: String,
    nodes: u32,
    pes_per_node: u32,
    threads_per_pe: u32,
    #[serde(default)]
    shard: usize,
    ca_examples: Vec<WorkerCaExample>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WorkerConfigTime {
    example: String,
    config: String,
    completion_time: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct WorkerStatus {
    total_configs: usize,
    completed_configs: Vec<WorkerConfigTime>,
    failed_examples: Vec<String>,
}

impl WorkerStatus {
    fn write_to(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }

    fn is_complete(&self) -> bool {
        self.failed_examples.is_empty() && self.completed_configs.len() >= self.total_configs
    }

    fn read_from(path: &Path) -> Result<Self> {
        read_json(path)
    }
}

#[derive(Debug)]
struct WorkerTarget {
    label: String,
    status_path: PathBuf,
    child: Option<std::process::Child>,
    // Configs this group was planned to run, so a missing/unreadable
    // worker_status.json still contributes its full config count to the
    // launcher summary's total (as failures) instead of silently shrinking
    // the denominator and understating how many configs actually failed.
    planned_configs: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WorkerCaExample {
    name: String,
    run_configs: Vec<RunConfig>,
}

impl WorkerPayload {
    fn from_group(args: &CliArgs, group: &ExampleAllocationGroup) -> Self {
        let mut payload_args = args.clone();
        payload_args.clear_archive = false;
        payload_args.resume = false;
        payload_args.worker_payload = None;
        Self {
            args: payload_args,
            group_name: group.name.clone(),
            nodes: group.node_config.nodes,
            pes_per_node: group.node_config.pes_per_node,
            threads_per_pe: group.node_config.threads_per_pe,
            shard: group.node_config.shard,
            ca_examples: group.ca_examples.clone(),
        }
    }

    fn write_to(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }

    fn read_from(path: &Path) -> Result<Self> {
        read_json(path)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RunPlan {
    args: CliArgs,
}

impl RunPlan {
    fn from_runtime_args(args: &CliArgs, params: &GlobalParams, seed: u64) -> Self {
        let mut normalized = args.clone();
        normalized.seed = Some(seed);
        normalized.resume = false;
        normalized.clear_archive = false;
        normalized.lamellae = params.lamellae.clone();
        normalized.executor = params.executor.clone();
        normalized.batcher = params.batcher.clone();
        normalized.command_queue = params.command_queue.clone();
        Self { args: normalized }
    }

    fn write_to(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }

    fn read_from(path: &Path) -> Result<Self> {
        let plan: RunPlan = read_json(path)?;
        if plan.args.seed.is_none() {
            return Err(format!("run plan missing seed in {}", path.display()).into());
        }
        Ok(plan)
    }
}

impl ExampleAllocationGroup {
    fn runner_script_path() -> Result<PathBuf> {
        let script_path = env::current_dir()?.join("run_examples.rs");
        if script_path.exists() {
            return Ok(script_path);
        }
        Err(format!(
            "could not find launcher script at {}",
            script_path.display()
        )
        .into())
    }

    fn resolve_example_bin(target_dir: &Path, profile: &str, name: &str) -> PathBuf {
        target_dir.join(profile).join("examples").join(name)
    }

    fn new(
        name: &str,
        target_dir: &Path,
        profile: &str,
        results_dir: &Path,
        node_config: NodeConfig,
        configs: BTreeMap<String, Vec<RunConfig>>,
    ) -> Result<Self> {
        let allocation_results_dir = results_dir.join(name).join(node_config.dirname());
        let node_config_for_examples = node_config.clone();
        let mut ca_examples = Vec::new();

        let examples = configs
            .into_iter()
            .map(|(name, run_configs)| {
                ca_examples.push(WorkerCaExample {
                    name: name.clone(),
                    run_configs: run_configs.clone(),
                });
                ExampleConfig::new(
                    &name,
                    Self::resolve_example_bin(target_dir, profile, &name),
                    allocation_results_dir.join(&name),
                    node_config_for_examples.clone(),
                    run_configs,
                )
            })
            .collect();

        Ok(Self {
            name: name.to_string(),
            results_dir: allocation_results_dir,
            node_config,
            ca_examples,
            examples,
        })
    }

    fn prep_directories(&self) -> Result<()> {
        fs::create_dir_all(&self.results_dir)?;
        for example in &self.examples {
            fs::create_dir_all(&example.results_path)?;
        }
        Ok(())
    }

    fn example_names_in_dir(dir: &Path) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Some(stem) = name.strip_suffix(".rs") {
                        names.push(stem.to_string());
                    }
                }
            }
        }
        names.sort();
        Ok(names)
    }

    fn slurm_job_name(&self) -> String {
        format!("lamellar_{}_{}", self.name, self.node_config.dirname())
    }

    fn allocate_and_spawn_worker(&self) -> Result<std::process::Child> {
        let working_dir = self.results_dir.clone();
        let nodes = self.node_config.nodes;
        // salloc's `--time` treats a bare integer as minutes.
        let time = self.node_config.time;
        let script_path = Self::runner_script_path()?;
        let payload_path = self.results_dir.join("worker_payload.json");

        let alloc_dir_name = self
            .results_dir
            .file_name()
            .ok_or("allocation results_dir must have a terminal path component")?;
        let group_dir = self
            .results_dir
            .parent()
            .ok_or("allocation results_dir must have a parent group dir")?;
        let salloc_log_path = group_dir.join(format!("{}.log", alloc_dir_name.to_string_lossy()));
        let stdout_file = fs::File::create(&salloc_log_path).map_err(|e| {
            format!(
                "failed to create salloc log {}: {}",
                salloc_log_path.display(),
                e
            )
        })?;
        let stderr_file = stdout_file.try_clone().map_err(|e| {
            format!(
                "failed to clone salloc log handle {}: {}",
                salloc_log_path.display(),
                e
            )
        })?;

        let child = Command::new("salloc")
            .current_dir(&working_dir)
            .args(site_slurm_args())
            .arg("--exclusive")
            .arg("--job-name")
            .arg(self.slurm_job_name())
            .arg("-N")
            .arg(nodes.to_string())
            .arg("--time")
            .arg(time.to_string())
            .arg(&script_path)
            .arg("--worker-payload")
            .arg(&payload_path)
            .stdout(stdout_file)
            .stderr(stderr_file)
            .spawn()
            .map_err(|e| {
                format!(
                    "salloc failed to spawn for {}: {}",
                    self.results_dir.display(),
                    e
                )
            })?;
        Ok(child)
    }

    fn spawn_worker_without_allocation(&self) -> Result<std::process::Child> {
        let working_dir = self.results_dir.clone();
        let script_path = Self::runner_script_path()?;
        let payload_path = self.results_dir.join("worker_payload.json");
        let child = Command::new(&script_path)
            .current_dir(&working_dir)
            .arg("--worker-payload")
            .arg(&payload_path)
            .spawn()
            .map_err(|e| {
                format!(
                    "failed to spawn local worker for payload {}: {}",
                    payload_path.display(),
                    e
                )
            })?;
        Ok(child)
    }

    fn write_dummy_results(&self) -> Result<()> {
        for example in &self.examples {
            example.write_dummy_results()?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct RunConfig {
    lamellae: Lamellae,
    executor: Executor,
    batcher: Batcher,
    command_queue: CommandQueue,
    seed: u64,
}

impl RunConfig {
    fn file_tag(&self) -> String {
        format!(
            "lamellae-{}_executor-{}_batcher-{}_command_queue-{}",
            self.lamellae.as_string(),
            self.executor.as_string(),
            self.batcher.as_string(),
            self.command_queue.as_string(),
        )
    }
}

#[derive(Clone, Debug)]
struct ExampleConfig {
    name: String,
    bin_path: PathBuf,
    results_path: PathBuf,
    node_config: NodeConfig,
    run_configs: Vec<RunConfig>,
    run_results: BTreeMap<RunConfig, Vec<Option<f64>>>,
}

impl ExampleConfig {
    fn new(
        name: &str,
        bin_path: PathBuf,
        results_path: PathBuf,
        node_config: NodeConfig,
        run_configs: Vec<RunConfig>,
    ) -> Self {
        let run_results = run_configs
            .iter()
            .map(|rc| (rc.clone(), Vec::new()))
            .collect::<BTreeMap<_, _>>();
        Self {
            name: name.to_string(),
            bin_path,
            node_config,
            results_path,
            run_configs,
            run_results,
        }
    }

    fn file_name(&self, run_config: &RunConfig) -> String {
        format!("{}__{}.txt", self.name, run_config.file_tag())
    }
    fn file_path(&self, run_config: &RunConfig) -> PathBuf {
        self.results_path.join(self.file_name(run_config))
    }

    fn parse_duration_seconds(raw: &str) -> Option<f64> {
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }

        // Most outputs are in seconds (e.g. "1.23s"), but some examples emit
        // sub-second units like "24.0ms". Normalize everything to seconds.
        let (num, scale) = if let Some(v) = s.strip_suffix("ms") {
            (v.trim(), 1e-3)
        } else if let Some(v) = s.strip_suffix("us") {
            (v.trim(), 1e-6)
        } else if let Some(v) = s.strip_suffix("µs") {
            (v.trim(), 1e-6)
        } else if let Some(v) = s.strip_suffix("ns") {
            (v.trim(), 1e-9)
        } else if let Some(v) = s.strip_suffix('s') {
            (v.trim(), 1.0)
        } else {
            (s, 1.0)
        };

        num.parse::<f64>().ok().map(|v| v * scale)
    }

    fn get_time_if_finished(&self, run_config: &RunConfig, marker: &str) -> Option<f64> {
        let file = self.file_path(run_config);
        if let Ok(file) = fs::File::open(file) {
            let reader = std::io::BufReader::new(file);
            for line in reader.lines().map_while(|line| line.ok()) {
                if let Some((_, execution_time)) = line.split_once(marker) {
                    if let Some(val) = Self::parse_duration_seconds(execution_time) {
                        return Some(val);
                    }
                }
            }
        }
        None
    }

    fn execute(&mut self) -> Result<()> {
        for run_config in self.run_configs.clone() {
            if let Some(world_time) =
                self.get_time_if_finished(&run_config, LAMELLAR_WORLD_TIME_MARKER)
            {
                if let Some(completion_time) =
                    self.get_time_if_finished(&run_config, APPLICATION_TIME_MARKER)
                {
                    println!(
                        "Example {} with config {} already completed in {} seconds, world time: {}.",
                        self.name,
                        run_config.file_tag(),
                        completion_time,
                        world_time
                    );
                    self.run_results
                        .entry(run_config.clone())
                        .or_default()
                        .push(Some(completion_time));
                    continue;
                }
            }
            self.execute_config(&run_config);
        }
        Ok(())
    }

    // All run_configs on `self` share the same node_config (an Example is scoped
    // to one allocation), so falling back to any other run_config's observed
    // time is still a same-node-count estimate when this exact config has no
    // history yet.
    fn expected_time_for_config(&self, run_config: &RunConfig) -> Option<f64> {
        self.run_results
            .get(run_config)
            .and_then(|times| {
                times
                    .iter()
                    .filter_map(|&t| t)
                    .max_by(|a, b| a.partial_cmp(b).unwrap())
            })
            .or_else(|| {
                self.run_results
                    .values()
                    .flat_map(|times| times.iter().filter_map(|&t| t))
                    .max_by(|a, b| a.partial_cmp(b).unwrap())
            })
    }

    fn base_time_out_for_config(&self, run_config: &RunConfig) -> u64 {
        let max_timeout = self.node_config.max_timeout_secs;
        let base = match self.expected_time_for_config(run_config) {
            Some(expected_secs) => {
                let expected_secs = expected_secs.ceil() as u64;
                if expected_secs <= MIN_TIMEOUT_SECONDS {
                    MIN_TIMEOUT_SECONDS
                } else {
                    (expected_secs * 2).min(max_timeout)
                }
            }
            None => 600u64.max(MIN_TIMEOUT_SECONDS).min(max_timeout),
        };
        // am_group_bw_get sweeps 27 transfer sizes of 262144 AMs each. With the batched command queue every AM costs
        // about 24 us (1 us with the other queues), so a run takes 160 s or more, but the estimate above comes from the
        // fast configs in its group and kills the slow ones at 30 s. Give it the whole per-config ceiling.
        let base = if self.name == "am_group_bw_get" {
            max_timeout
        } else {
            base
        };
        match run_config.executor {
            Executor::SingleThread => (base * 10).min(max_timeout),
            // The estimate for a config with no history is the slowest of the other configs in its group, i.e. other
            // executors. Tokio is far slower than they are on the many-small-AM stress tests at 16 PEs (stress_test:
            // 176 s against 5 s, known and not yet explained), so that estimate killed it at the 30 s floor.
            Executor::Tokio => (base * 20).min(max_timeout),
            _ => base,
        }
    }

    fn wait_with_timeout(&self, mut child: FunChildren, timeout_seconds: u64) -> CmdResult {
        let pids = child.pids();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let res = child.wait_with_output().map(|_| ());
            let _ = tx.send(res);
        });
        match rx.recv_timeout(Duration::from_secs(timeout_seconds)) {
            Ok(res) => res,
            Err(err) => {
                for pid in &pids {
                    let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
                }
                Err(std::io::Error::new(
                    ErrorKind::Other,
                    format!("error {:?} killed (pids: {:?})", err, pids),
                ))
            }
        }
    }

    fn execute_config(&mut self, run_config: &RunConfig) {
        let bin_path = &self.bin_path;
        let result_file = self.result_file_for(run_config);
        let mut attempt = 0;
        let heap_size = self.node_config.heap_size;
        let executor = run_config.executor.as_string();
        let batcher = run_config.batcher.as_string();
        let cq = run_config.command_queue.as_string();
        let lamellae = run_config.lamellae.as_string();
        let threads_per_pe = self.node_config.threads_per_pe;
        let num_pes = self.node_config.total_pes(&run_config.lamellae);
        // placement is the runtime's default: unbound PEs in blocks of `ppn` per node, pinned by the runtime itself (no --map-by / --bind-to)
        let (nodes, ppn) = match &run_config.lamellae {
            Lamellae::Local => (1, 1),
            _ => (self.node_config.nodes, self.node_config.pes_per_node),
        };
        let mut timeout_seconds = self.base_time_out_for_config(run_config);

        let context = format!("{} ({})", self.name, run_config.file_tag());

        if !bin_path.exists() {
            let diag = format!(
                "[LAUNCHER] missing example binary for {} [{}]: {} (expected target/<profile>/examples/<example>)",
                self.name,
                run_config.file_tag(),
                bin_path.display()
            );
            append_diag(&result_file, &context, &diag);
            println!(
                "Example {} with config {} skipped: missing binary {}",
                self.name,
                run_config.file_tag(),
                bin_path.display()
            );
            self.run_results
                .entry(run_config.clone())
                .or_default()
                .push(None);
            return;
        }

        while attempt < 2 {
            let deadlock_warning_seconds = timeout_seconds - 10;
            let kill_timeout_seconds = timeout_seconds + 10;
            let timer = std::time::Instant::now();
            let output_file = result_file.to_string_lossy().to_string();
            let run_result = if threads_per_pe == MAX_THREADS {
                match spawn_with_output! {
                    UCX_TLS=dc_mlx5 LAMELLAR_ROFI_PROVIDER="verbs" RUST_LIB_BACKTRACE=1 LAMELLAR_HEAP_MODE=static LAMELLAR_HEAP_SIZE=$heap_size LAMELLAR_EXECUTOR=$executor LAMELLAR_BATCHER=$batcher LAMELLAR_CMD_QUEUE=$cq LAMELLAR_BACKEND=$lamellae LAMELLAR_DEADLOCK_WARNING_TIMEOUT=$deadlock_warning_seconds  $bin_path -- --nodes $nodes --pes $num_pes --pes-per-node $ppn --threads-per-pe $threads_per_pe --timeout $timeout_seconds --time > $output_file 2>&1;
                } {
                    Ok(child) => self.wait_with_timeout(child, kill_timeout_seconds),
                    Err(e) => Err(e),
                }
            } else {
                match spawn_with_output! {
                    UCX_TLS=dc_mlx5 LAMELLAR_ROFI_PROVIDER="verbs" RUST_LIB_BACKTRACE=1 LAMELLAR_HEAP_MODE=static LAMELLAR_HEAP_SIZE=$heap_size LAMELLAR_EXECUTOR=$executor LAMELLAR_BATCHER=$batcher LAMELLAR_CMD_QUEUE=$cq LAMELLAR_BACKEND=$lamellae LAMELLAR_DEADLOCK_WARNING_TIMEOUT=$deadlock_warning_seconds  $bin_path -- --nodes $nodes --pes $num_pes --pes-per-node $ppn --threads-per-pe $threads_per_pe --timeout $timeout_seconds --time > $output_file 2>&1;
                } {
                    Ok(child) => self.wait_with_timeout(child, kill_timeout_seconds),
                    Err(e) => Err(e),
                }
            };
            let elapsed = timer.elapsed().as_secs();
            let finish_timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
            if let Some(world_time) =
                self.get_time_if_finished(run_config, LAMELLAR_WORLD_TIME_MARKER)
            {
                if let Some(completion_time) =
                    self.get_time_if_finished(run_config, APPLICATION_TIME_MARKER)
                {
                    println!(
                        "Example {} with config {} completed in {} seconds (world time: {}) at {}.",
                        self.name,
                        run_config.file_tag(),
                        completion_time,
                        world_time,
                        finish_timestamp
                    );
                    self.run_results
                        .entry(run_config.clone())
                        .or_default()
                        .push(Some(completion_time));
                    return;
                }
            }

            // Outcomes an example documents as expected are passes: the example reports that the backend does not support
            // what it exercises (UNSUPPORTED), or it is `network_atomic_unsupported` panicking with the documented message on
            // a UCX backend (no 8-bit atomics there).
            if let Ok(text) = fs::read_to_string(&result_file) {
                let unsupported = matches!(run_result, Ok(())) && text.contains(": UNSUPPORTED (");
                let documented_panic = self.name == "network_atomic_unsupported"
                    && matches!(run_config.lamellae, Lamellae::Ucx | Lamellae::UcxBasic)
                    && text.contains("has no native NIC atomic");
                if unsupported || documented_panic {
                    println!(
                        "Example {} with config {} ended as documented ({}) at {}.",
                        self.name,
                        run_config.file_tag(),
                        if unsupported {
                            "unsupported on this backend"
                        } else {
                            "expected panic"
                        },
                        finish_timestamp
                    );
                    self.run_results
                        .entry(run_config.clone())
                        .or_default()
                        .push(Some(elapsed as f64));
                    return;
                }
            }

            // Always persist a launcher-side failure reason so attempt files are informative
            // even when the underlying command produced no stdout/stderr.
            let launcher_diag = match &run_result {
                Ok(()) => format!(
                    "[LAUNCHER] markers missing after process exit for {} [{}] attempt {} (elapsed={}s, timeout={}s, finished={})",
                    self.name,
                    run_config.file_tag(),
                    attempt + 1,
                    elapsed,
                    timeout_seconds,
                    finish_timestamp
                ),
                Err(e) => format!(
                    "[LAUNCHER] execution error for {} [{}] attempt {} (elapsed={}s, timeout={}s, finished={}): {}",
                    self.name,
                    run_config.file_tag(),
                    attempt + 1,
                    elapsed,
                    timeout_seconds,
                    finish_timestamp,
                    e
                ),
            };
            append_diag(&result_file, &context, &launcher_diag);

            println!(
                "Example {} with config {} failed to complete in {} seconds at {}. Attempt {}/2.",
                self.name,
                run_config.file_tag(),
                elapsed,
                finish_timestamp,
                attempt + 1
            );
            attempt += 1;
            timeout_seconds = std::cmp::min(timeout_seconds * 2, 900);
            std::thread::sleep(std::time::Duration::from_secs(5));
            //ensure that any leftover processes are killed before retrying
            let _ = run_fun! {
                srun pkill -9 $bin_path 2>&1;
            };
            std::thread::sleep(std::time::Duration::from_secs(5));
            if let Err(e) = fs::rename(
                &result_file,
                &result_file.with_extension(format!("attempt{}", attempt)),
            ) {
                println!(
                    "warning: failed to archive attempt output for {} ({}): {}",
                    self.name,
                    run_config.file_tag(),
                    e
                );
            }
        }
        println!(
            "Example {} with config {} failed to complete after 2 attempts.",
            self.name,
            run_config.file_tag()
        );
        self.run_results
            .entry(run_config.clone())
            .or_default()
            .push(None);
    }

    fn result_file_for(&self, run_config: &RunConfig) -> PathBuf {
        self.file_path(run_config)
    }

    fn write_dummy_results(&self) -> Result<()> {
        for run_config in &self.run_configs {
            let path = self.result_file_for(run_config);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let content = format!(
                "{} 0.0\n{} 0.0\n",
                LAMELLAR_WORLD_TIME_MARKER, APPLICATION_TIME_MARKER
            );
            fs::write(path, content)?;
        }
        Ok(())
    }

    fn failed_entries(&self) -> Vec<String> {
        let mut failed = Vec::new();
        for (run_config, times) in &self.run_results {
            if times.iter().any(|t| t.is_none()) {
                failed.push(format!("{} [{}]", self.name, run_config.file_tag()));
            }
        }
        failed
    }

    fn completed_entries(&self) -> Vec<WorkerConfigTime> {
        let mut completed = Vec::new();
        for (run_config, times) in &self.run_results {
            if let Some(completion_time) = times
                .iter()
                .filter_map(|&t| t)
                .max_by(|a, b| a.partial_cmp(b).unwrap())
            {
                completed.push(WorkerConfigTime {
                    example: self.name.clone(),
                    config: run_config.file_tag(),
                    completion_time,
                });
            }
        }
        completed
    }
}

#[derive(Clone, Debug, Parser, Serialize, Deserialize)]
#[command(name = "run_examples copy.rs", about = "Submit Lamellar example jobs")]
struct CliArgs {
    #[serde(default)]
    #[arg(long)]
    report: bool,

    #[arg(long)]
    resume: bool,

    #[arg(long)]
    clear_archive: bool,

    #[arg(long)]
    no_archive: bool,

    #[arg(long)]
    dry_run: bool,

    #[arg(long, value_name = "PATH")]
    worker_payload: Option<PathBuf>,

    #[arg(long, value_delimiter = ',')]
    lamellae: Vec<Lamellae>,

    #[arg(long, value_delimiter = ',')]
    executor: Vec<Executor>,

    #[arg(long, value_delimiter = ',')]
    batcher: Vec<Batcher>,

    #[arg(long, value_delimiter = ',')]
    command_queue: Vec<CommandQueue>,

    #[arg(long, value_name = "PROFILE", default_value = "release-dev")]
    profile: String,

    #[arg(long, value_name = "DIR", default_value = "target")]
    target_dir: PathBuf,

    #[arg(long, value_name = "DIR")]
    output_dir_base: Option<PathBuf>,

    #[arg(long, value_name = "DIRNAME", default_value = "examples_results")]
    results_dir: String,

    /// Name of the results subdirectory; default: `v<version>` read from the `[package]` table of ./Cargo.toml
    #[arg(long, value_name = "VERSION", default_value = "")]
    version_dir: String,

    #[arg(long, value_name = "N", default_value_t = 8usize)]
    queue_limit: usize,

    #[arg(long, value_name = "SECS", default_value_t = 5u64)]
    queue_sleep_secs: u64,

    #[arg(long, value_name = "SECS", default_value_t = 2u64)]
    post_submit_sleep_secs: u64,

    #[arg(long)]
    seed: Option<u64>,

    #[arg(long, value_name = "COVERAGE", default_value = "t1")]
    coverage: Coverage,
}

/// The `version` of the `[package]` table of `./Cargo.toml` (the driver runs from the crate directory).
fn cargo_package_version() -> Result<String> {
    let manifest = env::current_dir()?.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).map_err(|e| {
        format!(
            "cannot read {} to find the version: {e}",
            manifest.display()
        )
    })?;
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = line.strip_prefix("version") {
                if let Some(value) = rest.trim_start().strip_prefix('=') {
                    let version = value.trim().trim_matches('"');
                    if !version.is_empty() {
                        return Ok(version.to_string());
                    }
                }
            }
        }
    }
    Err(format!(
        "no `version` in the [package] table of {}",
        manifest.display()
    )
    .into())
}

impl CliArgs {
    fn validate(mut self) -> Result<Self> {
        if !self.target_dir.is_absolute() {
            self.target_dir = env::current_dir()?.join(&self.target_dir);
        }
        if !self.resume && !self.target_dir.exists() {
            return Err(format!("target_dir does not exist: {}", self.target_dir.display()).into());
        }

        let output_dir = self.output_dir_base.get_or_insert_with(|| {
            PathBuf::from(
                env::var("LAMELLAR_RESULTS_DIR").unwrap_or_else(|_| "lamellar_results".into()),
            )
        });
        if !output_dir.is_absolute() {
            *output_dir = env::current_dir()?.join(&*output_dir);
        }

        if self.results_dir.trim().is_empty() {
            return Err("results_dir cannot be empty".into());
        }
        if self.version_dir.trim().is_empty() {
            self.version_dir = format!("v{}", cargo_package_version()?);
        }
        if self.queue_limit == 0 {
            return Err("queue_limit must be > 0".into());
        }
        if self.queue_sleep_secs == 0 {
            return Err("queue_sleep_secs must be > 0".into());
        }
        if self.post_submit_sleep_secs == 0 {
            return Err("post_submit_sleep_secs must be > 0".into());
        }
        Ok(self)
    }
}

fn ask_for_confirmation(prompt: &str) -> Result<bool> {
    print!("{} [y/N]: ", prompt);
    io::stdout().flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let normalized = input.trim().to_ascii_lowercase();
    Ok(matches!(normalized.as_str(), "y" | "yes"))
}

fn clear_archive_with_confirm(args: &CliArgs) -> Result<()> {
    let archived_root = env::current_dir()?.join("archived_results");
    let results_root = env::current_dir()?.join(&args.results_dir);
    let results_name = results_root
        .file_name()
        .ok_or("results_dir must have a terminal path component")?
        .to_string_lossy()
        .to_string();
    let output_dir = args
        .output_dir_base
        .as_ref()
        .ok_or("output_dir_base should be set in validate")?;

    if !archived_root.exists() {
        println!("No archive to clear at {}", archived_root.display());
        return Ok(());
    }

    println!("Archive root: {}", archived_root.display());
    if !ask_for_confirmation("Clear archived results and linked archive targets?")? {
        println!("Archive clear cancelled.");
        return Ok(());
    }

    for entry in fs::read_dir(&archived_root)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;

        if meta.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(&path) {
                let resolved = if target.is_absolute() {
                    target
                } else {
                    archived_root.join(target)
                };
                Examples::remove_existing_path(&resolved)?;
            }
            fs::remove_file(&path)?;
        } else if meta.file_type().is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }

    for entry in fs::read_dir(output_dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        if name
            .to_string_lossy()
            .starts_with(&format!("{}_", results_name))
        {
            Examples::remove_existing_path(&path)?;
        }
    }

    println!("Archive cleared.");
    Ok(())
}

fn main() -> Result<()> {
    let parsed = CliArgs::parse();

    if let Some(payload_path) = parsed.worker_payload.as_ref() {
        println!(
            "Running in worker mode with payload: {}",
            payload_path.display()
        );
        worker_from_payload(payload_path)?;
        return Ok(());
    }

    let args = parsed.validate()?;

    if args.report {
        print_run_report(&args)?;
        return Ok(());
    }

    if args.clear_archive {
        clear_archive_with_confirm(&args)?;
        return Ok(());
    }

    if env::vars().any(|(k, _)| k.contains("SLURM")) {
        return Err("SLURM worker mode requires --worker-payload".into());
    }
    launcher(&args)
}

fn default_configs() -> (Vec<NodeConfig>, Vec<NodeConfig>) {
    let node_configs = vec![
        NodeConfig {
            nodes: 1,
            pes_per_node: 8,
            threads_per_pe: 8,
            heap_size: 8 * GB,
            time: 180,
            max_timeout_secs: MAX_TIMEOUT_SECONDS,
            shard: 0,
        },
        NodeConfig {
            nodes: 2,
            pes_per_node: 4,
            threads_per_pe: 16,
            heap_size: 8 * GB,
            time: 180,
            max_timeout_secs: MAX_TIMEOUT_SECONDS,
            shard: 0,
        },
        NodeConfig {
            nodes: 8,
            pes_per_node: 2,
            threads_per_pe: 32,
            heap_size: 8 * GB,
            time: 180,
            max_timeout_secs: MAX_TIMEOUT_SECONDS,
            shard: 0,
        },
        NodeConfig {
            nodes: 16,
            pes_per_node: 1,
            threads_per_pe: 64,
            heap_size: 8 * GB,
            time: 180,
            max_timeout_secs: MAX_TIMEOUT_SECONDS,
            shard: 0,
        },
    ];
    // 4 identical-shape 2-node configs, distinguished only by `shard`, so the
    // covering-array node-column balancing (see covering_array_t2's comment)
    // spreads bandwidth examples evenly across 4 separate allocations.
    // max_timeout_secs is capped at 600s (vs the default 30 min) since
    // bandwidth examples that hang shouldn't be allowed to eat the whole
    // allocation's wall-clock budget.
    let bw_configs = (0..BANDWIDTH_SHARDS)
        .map(|shard| NodeConfig {
            nodes: 2,
            pes_per_node: 1,
            threads_per_pe: 4,
            heap_size: 8 * GB,
            time: 180,
            max_timeout_secs: 600,
            shard,
        })
        .collect();
    (node_configs, bw_configs)
}

fn push_unfinished(
    unfinished_entries: &mut Vec<String>,
    label: &str,
    planned: impl IntoIterator<Item = String>,
) {
    let mut planned_sorted: Vec<_> = planned.into_iter().collect();
    planned_sorted.sort();
    for entry in planned_sorted {
        unfinished_entries.push(format!("{}: {}", label, entry));
    }
}

fn print_run_report(args: &CliArgs) -> Result<()> {
    let root_dir = Examples::resolve_root_dir(args)?;
    let results_dir = root_dir.join(&args.results_dir);
    let plan_path = Examples::run_plan_path(&results_dir, &args.version_dir);
    let _run_plan = RunPlan::read_from(&plan_path)?;
    let versioned_results_dir = results_dir.join(&args.version_dir);

    let mut total_tasks = 0usize;
    let mut succeeded_tasks = 0usize;
    let mut failed_entries = Vec::new();
    let mut unfinished_entries = Vec::new();

    for group_entry in fs::read_dir(&versioned_results_dir)? {
        let group_entry = group_entry?;
        if !group_entry.file_type()?.is_dir() {
            continue;
        }

        let group_name = group_entry.file_name().to_string_lossy().to_string();
        let group_dir = group_entry.path();
        for alloc_entry in fs::read_dir(&group_dir)? {
            let alloc_entry = alloc_entry?;
            if !alloc_entry.file_type()?.is_dir() {
                continue;
            }

            let alloc_dir = alloc_entry.path();
            let payload_path = alloc_dir.join("worker_payload.json");
            if !payload_path.exists() {
                continue;
            }

            let payload = match WorkerPayload::read_from(&payload_path) {
                Ok(payload) => payload,
                Err(e) => {
                    failed_entries.push(format!(
                        "{}: failed to read payload {}: {}",
                        group_name,
                        payload_path.display(),
                        e
                    ));
                    continue;
                }
            };

            let label = format!(
                "{} n{}_p{}_t{}{}",
                payload.group_name,
                payload.nodes,
                payload.pes_per_node,
                payload.threads_per_pe,
                if payload.shard == 0 {
                    String::new()
                } else {
                    format!("_s{}", payload.shard)
                }
            );
            let planned_entries: HashSet<String> = payload
                .ca_examples
                .iter()
                .flat_map(|example| {
                    example.run_configs.iter().map(move |run_config| {
                        format!("{} [{}]", example.name, run_config.file_tag())
                    })
                })
                .collect();
            let planned_tasks = planned_entries.len();

            let status_path = alloc_dir.join("worker_status.json");
            if !status_path.exists() {
                total_tasks += planned_tasks;
                push_unfinished(&mut unfinished_entries, &label, planned_entries);
                continue;
            }

            match WorkerStatus::read_from(&status_path) {
                Ok(status) => {
                    let reported_total = if status.total_configs > 0 {
                        status.total_configs
                    } else {
                        planned_tasks
                    };
                    total_tasks += reported_total;

                    let succeeded_set: HashSet<String> = status
                        .completed_configs
                        .iter()
                        .map(|completed| format!("{} [{}]", completed.example, completed.config))
                        .collect();
                    let failed_set: HashSet<String> =
                        status.failed_examples.iter().cloned().collect();

                    let succeeded = planned_entries
                        .iter()
                        .filter(|entry| succeeded_set.contains(*entry))
                        .count();
                    succeeded_tasks += succeeded;

                    for failed in status.failed_examples {
                        failed_entries.push(format!("{}: {}", label, failed));
                    }

                    let unfinished = planned_entries
                        .iter()
                        .filter(|entry| {
                            !succeeded_set.contains(*entry) && !failed_set.contains(*entry)
                        })
                        .cloned();
                    push_unfinished(&mut unfinished_entries, &label, unfinished);
                }
                Err(e) => {
                    failed_entries.push(format!(
                        "{}: failed to read worker status {}: {}",
                        label,
                        status_path.display(),
                        e
                    ));
                    total_tasks += planned_tasks;
                    push_unfinished(&mut unfinished_entries, &label, planned_entries);
                }
            }
        }
    }

    let failed_tasks = failed_entries.len();
    let unfinished_tasks = unfinished_entries.len();

    println!("Run report from {}", plan_path.display());
    println!("Total tasks: {}", total_tasks);
    println!("Succeeded tasks: {}", succeeded_tasks);
    println!("Failed tasks: {}", failed_tasks);
    println!("Unfinished tasks: {}", unfinished_tasks);

    if !failed_entries.is_empty() {
        println!("Failed entries:");
        for entry in &failed_entries {
            println!("  {}", entry);
        }
    }

    if !unfinished_entries.is_empty() {
        println!("Unfinished entries:");
        for entry in &unfinished_entries {
            println!("  {}", entry);
        }
    }

    Ok(())
}

// The launcher and worker run on different nodes sharing a parallel/network
// filesystem, so a worker process exiting (salloc returning) doesn't
// guarantee the launcher's view of the filesystem already reflects the
// worker_status.json it just wrote — metadata can lag briefly behind the
// exit. Poll for a bit before concluding the status file is truly missing.
fn wait_for_status_file(status_path: &Path, timeout_secs: u64, poll_ms: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        if status_path.exists() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(poll_ms));
    }
}

fn summarize_worker_statuses(worker_targets: &[WorkerTarget]) -> (usize, Vec<String>) {
    let mut total_configs = 0usize;
    let mut failed_examples = Vec::new();

    for worker in worker_targets {
        if !wait_for_status_file(&worker.status_path, 10, 200) {
            // Status file never showed up: count every planned config as
            // failed rather than dropping them from total_configs, which
            // would otherwise understate how many configs actually failed.
            total_configs += worker.planned_configs;
            failed_examples.push(format!(
                "{}: missing worker status {}",
                worker.label,
                worker.status_path.display()
            ));
            continue;
        }

        match WorkerStatus::read_from(&worker.status_path) {
            Ok(worker_status) => {
                total_configs += worker_status.total_configs;
                for failed in worker_status.failed_examples {
                    failed_examples.push(format!("{}: {}", worker.label, failed));
                }
            }
            Err(e) => {
                total_configs += worker.planned_configs;
                failed_examples.push(format!(
                    "{}: failed to read worker status {}: {}",
                    worker.label,
                    worker.status_path.display(),
                    e
                ));
            }
        }
    }

    (total_configs, failed_examples)
}

/// True if a SLURM job with this name is currently queued or running for the
/// invoking user. Used on `--resume` so a group whose worker_status.json is
/// missing/incomplete isn't blindly resubmitted while its previous `salloc`
/// allocation is still alive — resubmitting in that case would spawn a
/// second worker writing into the same results directory concurrently.
fn slurm_job_is_active(job_name: &str) -> bool {
    Command::new("squeue")
        .arg("--noheader")
        .arg("--me")
        .arg("--name")
        .arg(job_name)
        .output()
        .map(|out| out.status.success() && !out.stdout.is_empty())
        .unwrap_or(false)
}

fn count_missing_binary_failures(failed_examples: &[String]) -> usize {
    failed_examples
        .iter()
        .filter(|entry| entry.contains("missing example binary"))
        .count()
}

fn pending_workers(worker_targets: &mut [WorkerTarget]) -> (usize, Vec<(String, String)>) {
    let mut count = 0;
    let mut statuses = Vec::new();
    for worker in worker_targets.iter_mut() {
        let still_running = if let Some(child) = worker.child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) => {
                    statuses.push((worker.label.clone(), "finished".to_string()));
                    false // exited
                }
                _ => {
                    statuses.push((worker.label.clone(), "running".to_string()));
                    true // still running or error
                }
            }
        } else {
            statuses.push((
                worker.label.clone(),
                format!("no child, path exists: {}", worker.status_path.exists()),
            ));
            !worker.status_path.exists()
        };
        if still_running {
            count += 1;
        }
    }
    (count, statuses)
}

fn wait_for_submission_slot(
    worker_targets: &mut [WorkerTarget],
    queue_limit: usize,
    poll_secs: u64,
) {
    let sleep_secs = poll_secs.max(1);
    let mut last_notice: Option<std::time::Instant> = None;
    loop {
        let (pending, statuses) = pending_workers(worker_targets);
        if pending < queue_limit {
            break;
        }
        let should_print = match last_notice {
            None => true,
            Some(last) => last.elapsed() >= Duration::from_secs(60),
        };
        if should_print {
            println!(
                "Queue limit reached (limit={}, active={}), statuses {:?} waiting...",
                queue_limit, pending, statuses
            );
            last_notice = Some(std::time::Instant::now());
        }
        thread::sleep(Duration::from_secs(sleep_secs));
    }
}

fn launcher(args: &CliArgs) -> Result<()> {
    let params = GlobalParams::new(args);
    let (node_configs, bw_configs) = default_configs();

    let examples = Examples::new(args, params, node_configs, bw_configs)?;
    // Always carry forward the resolved run plan args (seed + fully-defaulted
    // lamellae/executor/batcher/command_queue lists), not the raw CLI args.
    // The worker rebuilds the covering array from these args, so if the seed
    // doesn't match what was actually used to build `examples` here, the
    // worker's array silently diverges from the one that was planned/reported.
    let mut launch_args = examples.run_plan.args.clone();
    launch_args.resume = args.resume;

    examples.prep_directories(args.resume, launch_args.no_archive)?;
    let queue_limit = if args.resume {
        examples.run_plan.args.queue_limit
    } else {
        launch_args.queue_limit
    };
    let mut summary_targets: Vec<WorkerTarget> = Vec::new();
    let mut submission_targets: Vec<WorkerTarget> = Vec::new();

    // If submission fails partway through, kill/reap whatever was already
    // spawned instead of dropping the Child handles and leaving those
    // `salloc`/local-worker processes (and any allocation they hold) running
    // untracked by this invocation.
    let submit_result: Result<()> = (|| {
        for groups in examples.allocation_groups.values() {
            for group in groups {
                let label = format!("{} {}", group.name, group.node_config.dirname());
                let payload_path = group.results_dir.join("worker_payload.json");
                let status_path = group.results_dir.join("worker_status.json");
                let planned_configs: usize = group
                    .ca_examples
                    .iter()
                    .map(|example| example.run_configs.len())
                    .sum();
                let summary_target = WorkerTarget {
                    label: label.clone(),
                    status_path: status_path.clone(),
                    child: None,
                    planned_configs,
                };

                if args.resume {
                    if let Ok(worker_status) = WorkerStatus::read_from(&status_path) {
                        if worker_status.is_complete() {
                            println!(
                                "Skipping allocation {}: already completed {} configs.",
                                label, worker_status.total_configs
                            );
                            summary_targets.push(summary_target);
                            continue;
                        }
                    }
                    if !launch_args.dry_run && slurm_job_is_active(&group.slurm_job_name()) {
                        println!(
                            "Skipping allocation {}: a SLURM job named {} is still queued/running.",
                            label,
                            group.slurm_job_name()
                        );
                        summary_targets.push(summary_target);
                        continue;
                    }
                }

                summary_targets.push(summary_target);
                let payload = WorkerPayload::from_group(&launch_args, group);
                let _ = fs::remove_file(&status_path);
                payload.write_to(&payload_path)?;
                if launch_args.dry_run {
                    let child = group.spawn_worker_without_allocation()?;
                    submission_targets.push(WorkerTarget {
                        label,
                        status_path,
                        child: Some(child),
                        planned_configs,
                    });
                } else {
                    wait_for_submission_slot(
                        &mut submission_targets,
                        queue_limit,
                        launch_args.queue_sleep_secs,
                    );
                    let child = group.allocate_and_spawn_worker()?;
                    submission_targets.push(WorkerTarget {
                        label,
                        status_path,
                        child: Some(child),
                        planned_configs,
                    });
                    thread::sleep(Duration::from_secs(launch_args.post_submit_sleep_secs));
                }
            }
        }
        Ok(())
    })();

    if let Err(e) = submit_result {
        for worker in &mut submission_targets {
            if let Some(child) = worker.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(_)) => {}
                    _ => {
                        eprintln!(
                            "Submission failed; killing in-flight worker {}",
                            worker.label
                        );
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
            }
        }
        return Err(e);
    }

    let total_workers = summary_targets.len();
    let mut process_failures = Vec::new();

    if launch_args.dry_run {
        for worker in &mut submission_targets {
            if let Some(child) = worker.child.as_mut() {
                let status = child.wait()?;
                if !status.success() {
                    process_failures
                        .push(format!("{}: worker exited with {}", worker.label, status));
                }
            }
        }
    } else {
        let mut timer = std::time::Instant::now();
        loop {
            let (pending, statuses) = pending_workers(&mut submission_targets);
            if pending == 0 {
                break;
            }
            if timer.elapsed().as_secs() > 60 {
                println!(
                    "Waiting for {} workers to finish statuses {:?}...",
                    pending, statuses
                );
                timer = std::time::Instant::now();
            }

            thread::sleep(Duration::from_secs(launch_args.queue_sleep_secs.max(1)));
        }

        for worker in &mut submission_targets {
            if let Some(child) = worker.child.as_mut() {
                match child.wait() {
                    Ok(status) if !status.success() => {
                        // The worker process returns a non-zero exit status
                        // whenever it recorded any per-config failures in
                        // worker_status.json (see worker_from_payload), so a
                        // non-zero salloc exit here is usually just that
                        // same failure surfacing at the process level.
                        // summarize_worker_statuses will already report
                        // those per-config failures individually — only
                        // report this as its own failure when the status
                        // file doesn't already explain the non-zero exit,
                        // otherwise every such worker's failures get counted
                        // twice.
                        let already_explained = WorkerStatus::read_from(&worker.status_path)
                            .map(|s| !s.failed_examples.is_empty())
                            .unwrap_or(false);
                        if !already_explained {
                            process_failures
                                .push(format!("{}: salloc exited with {}", worker.label, status));
                        }
                    }
                    Err(e) => {
                        process_failures
                            .push(format!("{}: salloc wait error: {}", worker.label, e));
                    }
                    _ => {}
                }
            }
        }
    }

    let (total_configs, mut failed_examples) = summarize_worker_statuses(&summary_targets);
    failed_examples.extend(process_failures);

    let failed_count = failed_examples.len();
    let succeeded_count = total_configs.saturating_sub(failed_count);
    let missing_binary_count = count_missing_binary_failures(&failed_examples);
    println!(
        "Launcher summary: workers={}, configs={}, succeeded={}, failed={}, missing_binaries={}",
        total_workers, total_configs, succeeded_count, failed_count, missing_binary_count
    );

    if !failed_examples.is_empty() {
        eprintln!("Failed examples:");
        for failed in &failed_examples {
            eprintln!("  {}", failed);
        }
        return Err(format!("{} example configurations failed", failed_examples.len()).into());
    }

    Ok(())
}

fn worker_from_payload(payload_path: &Path) -> Result<()> {
    let payload = WorkerPayload::read_from(payload_path)?;
    let args = payload.args.validate()?;

    // Build the allocation group straight from payload.ca_examples rather
    // than re-scanning examples/ and regenerating a covering array. The
    // worker may start long after the launcher planned this payload (queued
    // behind a slow `salloc`); if the example directory changed in the
    // meantime, regenerating would silently execute a different set of
    // configs than what was planned and reported in run_plan.json.
    let root_dir = Examples::resolve_root_dir(&args)?;
    let versioned_results_dir = root_dir.join(&args.results_dir).join(&args.version_dir);

    let (node_configs, bw_configs) = default_configs();
    let candidate_configs: &[NodeConfig] = if payload.group_name == "bandwidths" {
        &bw_configs
    } else {
        &node_configs
    };
    let node_config = candidate_configs
        .iter()
        .find(|c| {
            c.nodes == payload.nodes
                && c.pes_per_node == payload.pes_per_node
                && c.threads_per_pe == payload.threads_per_pe
                && c.shard == payload.shard
        })
        .cloned()
        .ok_or_else(|| {
            format!(
                "no default NodeConfig matches payload {} n{}_p{}_t{}_s{}",
                payload.group_name,
                payload.nodes,
                payload.pes_per_node,
                payload.threads_per_pe,
                payload.shard
            )
        })?;

    let mut configs: BTreeMap<String, Vec<RunConfig>> = BTreeMap::new();
    for example in &payload.ca_examples {
        configs
            .entry(example.name.clone())
            .or_default()
            .extend(example.run_configs.iter().cloned());
    }

    let mut group = ExampleAllocationGroup::new(
        &payload.group_name,
        &args.target_dir,
        &args.profile,
        &versioned_results_dir,
        node_config,
        configs,
    )?;

    group.prep_directories()?;
    let status_path = group.results_dir.join("worker_status.json");
    let mut worker_status = WorkerStatus {
        total_configs: group.examples.iter().map(|ex| ex.run_configs.len()).sum(),
        completed_configs: Vec::new(),
        failed_examples: Vec::new(),
    };

    if args.dry_run {
        group.write_dummy_results()?;
    } else {
        for example in &mut group.examples {
            if let Err(e) = example.execute() {
                worker_status
                    .failed_examples
                    .push(format!("{} [execution error: {}]", example.name, e));
                worker_status.write_to(&status_path)?;
                continue;
            }
            worker_status
                .completed_configs
                .extend(example.completed_entries());
            worker_status
                .failed_examples
                .extend(example.failed_entries());
            // Written after every example (not just once at the end of the
            // loop) so a worker that's killed partway through a group
            // (salloc --time expiry, a later hung example, etc.) still leaves
            // a status file reflecting the examples that genuinely finished,
            // instead of the report treating all of them as unfinished.
            worker_status.write_to(&status_path)?;
        }
    }

    worker_status.write_to(&status_path)?;
    if !worker_status.failed_examples.is_empty() {
        return Err(format!(
            "{} example configurations failed in worker payload {}",
            worker_status.failed_examples.len(),
            payload_path.display()
        )
        .into());
    }
    Ok(())
}
