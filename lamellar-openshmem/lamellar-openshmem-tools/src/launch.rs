//! The launcher (`oshrun`, `shmemrun`).
//!
//! ```text
//! oshrun [-np N] [-N|--nodes M] [--pes-per-node P] prog [args...]
//! ```
//!
//! `N = M * P` when both `--nodes` and `--pes-per-node` are given; an inconsistent combination is rejected.
//!
//! Where the PEs start:
//! * **Inside a Slurm allocation** (`SLURM_JOB_ID` set): `srun` for the single-node backends (`shmem`, `shmem-dist-emu`,
//!   `local`), and `srun --mpi=pmix` or PRRTE's `prterun` for the others.
//! * **Outside one:** the single-node backends are started directly as N local processes; other backends use `prterun`.
//!   That is the PRRTE bundled at `<prefix>/prrte` (next to `<prefix>/bin/oshrun`) when the library was installed with
//!   one, otherwise a `prterun` on `PATH`. Set `SHMEM_REQUIRE_ALLOCATION=1` to refuse to run outside an allocation instead (useful where
//!   programs must only run on compute nodes).
//!
//! Environment: `LAMELLAR_BACKEND` (backend), `OSHRUN_LAUNCHER` (`srun-pmix` or `prterun`), `OSHRUN_BIND` (bind each PE to its own
//! cores from the launcher; PEs are launched unbound by default), `SHMEM_PROGRESS_THREAD`.

use std::env;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

const USAGE: &str = "usage: oshrun [-np N] [--nodes M] [--pes-per-node P] prog [args]";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opts {
    pub n: usize,
    pub nodes: Option<usize>,
    pub ppn: Option<usize>,
    pub prog: Vec<OsString>,
}

fn number(flag: &str, v: Option<&OsString>) -> Result<usize, String> {
    let v = v.ok_or_else(|| format!("oshrun: {flag} needs a value"))?;
    let s = v.to_string_lossy();
    match s.parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!(
            "oshrun: {flag} needs a positive integer, got '{s}'"
        )),
    }
}

/// Parse the launcher's own options, which end at the first argument that is not one of them.
pub fn parse(args: &[OsString]) -> Result<Opts, String> {
    let (mut n, mut np_set, mut nodes, mut ppn) = (1usize, false, None, None);
    let mut i = 0;
    while i < args.len() {
        match args[i].to_string_lossy().as_ref() {
            f @ ("-np" | "-n" | "--np") => {
                n = number(f, args.get(i + 1))?;
                np_set = true;
                i += 2;
            }
            f @ ("-N" | "--nodes") => {
                nodes = Some(number(f, args.get(i + 1))?);
                i += 2;
            }
            f @ ("--pes-per-node" | "-ppn") => {
                ppn = Some(number(f, args.get(i + 1))?);
                i += 2;
            }
            _ => break,
        }
    }
    let prog: Vec<OsString> = args[i..].to_vec();
    if prog.is_empty() {
        return Err(USAGE.to_string());
    }
    if let (Some(m), Some(p)) = (nodes, ppn) {
        if !np_set {
            n = m * p;
        } else if n != m * p {
            return Err(format!(
                "oshrun: inconsistent --nodes {m} / -np {n} / --pes-per-node {p} (expected np == nodes * pes-per-node)"
            ));
        }
    }
    Ok(Opts {
        n,
        nodes,
        ppn,
        prog,
    })
}

pub fn is_single_node(backend: &str) -> bool {
    matches!(backend, "shmem-dist-emu" | "shmem" | "local")
}

fn env_nonempty(k: &str) -> Option<String> {
    env::var(k).ok().filter(|v| !v.is_empty())
}

/// A boolean environment variable, with the runtime's rule (`lamellar::env_var::env_flag`): `1`/`true`/`on`/`yes` are on,
/// `0`/`false`/`off`/`no`/empty/unset are off, anything else is an error. This crate does not depend on the runtime, so the
/// rule is repeated here.
fn env_flag(name: &str) -> bool {
    match env::var(name) {
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => true,
            "0" | "false" | "off" | "no" | "" => false,
            _ => {
                eprintln!(
                    "oshrun: {name} must be one of 1/true/on/yes or 0/false/off/no, got {v:?}"
                );
                std::process::exit(2);
            }
        },
        Err(_) => false,
    }
}

fn in_path(prog: &str) -> bool {
    env::var_os("PATH")
        .map(|p| env::split_paths(&p).any(|d| d.join(prog).is_file()))
        .unwrap_or(false)
}

/// The PRRTE installed next to this launcher (`<prefix>/prrte`, with `<prefix>/bin/oshrun`), if there is one.
/// `tools/build-static.sh` installs it; it is built from the same PMIx as the library, which a `prterun` found on
/// `PATH` is not guaranteed to be.
fn bundled_prrte() -> Option<PathBuf> {
    let dir = env::current_exe().ok()?.parent()?.parent()?.join("prrte");
    dir.join("bin").join("prterun").is_file().then_some(dir)
}

/// The `prterun` to run and the arguments that go before the job's own: the bundled one with `--prefix` pointing at its
/// tree, otherwise a `prterun` found on `PATH`, otherwise none.
fn prterun() -> Option<(OsString, Vec<OsString>)> {
    if let Some(dir) = bundled_prrte() {
        return Some((
            dir.join("bin").join("prterun").into(),
            vec!["--prefix".into(), dir.into()],
        ));
    }
    in_path("prterun").then(|| ("prterun".into(), Vec::new()))
}

/// Point PMIx and PRRTE at the bundled tree (`<prefix>/prrte/share/{pmix,prte}`). The PRRTE and PMIx build bakes in the directory it
/// was built in, which is gone once the install finishes; they then cannot find their help files and print "Sorry! You were
/// supposed to get help about ..." instead of the real message. `--prefix` does not relocate that lookup, so `PMIX_PREFIX` and
/// `PRTE_PREFIX` are set too (PMIx reaches the ranks through the environment). The same helper silences PMIx's "no compression library" notice, which is expected
/// for the bundled build. Values the user already set win.
fn relocate_bundled_pmix(c: &mut Command) {
    if let Some(dir) = bundled_prrte() {
        if env::var_os("PMIX_PREFIX").is_none() {
            c.env("PMIX_PREFIX", &dir);
        }
        if env::var_os("PRTE_PREFIX").is_none() {
            c.env("PRTE_PREFIX", &dir);
        }
        // The vendored PMIx is built without zlib on purpose (no -lz dependency), which PMIx otherwise announces on every launch.
        if env::var_os("PMIX_MCA_pcompress_base_silence_warning").is_none() {
            c.env("PMIX_MCA_pcompress_base_silence_warning", "1");
        }
    }
}

/// Launch-environment settings the runtime needs from an external launcher (see `lamellar::launch_env`: only the
/// self-launching `#[lamellar::main]` path sets them itself). `is_set` reports whether the user already chose a value.
/// * `UCX_MEM_EVENTS=no` for libfabric and ROFI: UCX installs memory hooks at load time that conflict with libfabric's MR
///   cache, and the runtime refuses to start when they are active (a library built with both UCX and libfabric has them).
/// * `FI_OFI_RXM_USE_SRX=1` for libfabric: without a shared receive queue every PE keeps a private receive queue per
///   connection, which grows with the number of PEs.
pub fn fabric_env(
    backend: &str,
    is_set: impl Fn(&str) -> bool,
) -> Vec<(&'static str, &'static str)> {
    let libfabric = backend.starts_with("libfabric");
    let rofi = matches!(backend, "rofi" | "rofi_c" | "rofi-c");
    let mut v = Vec::new();
    if (libfabric || rofi) && !is_set("UCX_MEM_EVENTS") {
        v.push(("UCX_MEM_EVENTS", "no"));
    }
    if libfabric && !is_set("FI_OFI_RXM_USE_SRX") {
        v.push(("FI_OFI_RXM_USE_SRX", "1"));
    }
    v
}

fn apply_fabric_env(c: &mut Command, backend: &str) {
    for (k, v) in fabric_env(backend, |n| env::var_os(n).is_some()) {
        c.env(k, v);
    }
}

/// An id that differs between launches (so sequential runs never share shared-memory segments).
fn unique_job_id(slurm_job_id: Option<&str>) -> u64 {
    let base = slurm_job_id
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    (base
        .wrapping_mul(7)
        .wrapping_add(std::process::id() as u64)
        .wrapping_add(nanos)
        % 60000)
        + 1000
}

fn exec(mut cmd: Command, what: &str) -> i32 {
    let err = cmd.exec();
    eprintln!("oshrun: cannot run {what}: {err}");
    127
}

/// Start `n` copies of the program directly, one environment per PE.
fn spawn_local(o: &Opts, backend: &str) -> i32 {
    let job = unique_job_id(None);
    let mut children = Vec::new();
    for pe in 0..o.n {
        let mut c = Command::new(&o.prog[0]);
        c.args(&o.prog[1..])
            .env("LAMELLAR_BACKEND", backend)
            .env("LAMELLAR_NUM_PES", o.n.to_string())
            .env("LAMELLAR_JOB_ID", job.to_string())
            .env("LAMELLAR_PE_ID", pe.to_string());
        match c.spawn() {
            Ok(ch) => children.push(ch),
            Err(e) => {
                eprintln!("oshrun: cannot run {}: {e}", o.prog[0].to_string_lossy());
                for mut ch in children {
                    let _ = ch.kill();
                }
                return 127;
            }
        }
    }
    let mut rc = 0;
    for mut ch in children {
        match ch.wait() {
            Ok(st) if !st.success() => rc = st.code().unwrap_or(1),
            Err(_) => rc = 1,
            _ => {}
        }
    }
    rc
}

/// Cores to give each PE under `srun` when `OSHRUN_BIND` binds them: the same as under `prterun`.
fn srun_cores_per_pe() -> usize {
    prterun_cores_per_pe()
}

/// The binding the launcher applies to each PE: `None` (the default, same as `hpc_launch`) launches PEs unbound and lets the
/// runtime pin its threads; `OSHRUN_BIND=<policy>` (for example `core`) binds each PE to its own cores from the launcher.
fn bind_policy() -> Option<String> {
    env_nonempty("OSHRUN_BIND").filter(|b| b != "none")
}

/// `srun` binding flags. Unbound (default): `--cpu-bind=none`, so every task keeps the whole node and the runtime pins its own
/// threads. With `OSHRUN_BIND` set: one core set per PE. Slurm ignores the `SRUN_CPUS_PER_TASK` and `SRUN_CPU_BIND` environment
/// variables on some systems, so they are passed as flags.
fn srun_binding_args(c: &mut Command) {
    if bind_policy().is_none() {
        c.arg("--cpu-bind=none");
        return;
    }
    c.arg(format!("--cpus-per-task={}", srun_cores_per_pe()))
        .arg("--cpu-bind=cores");
}

/// Cores each PE needs by default: one per executor thread (the shim's default `single_thread` executor runs one, a
/// work-stealing executor runs `LAMELLAR_THREADS`), plus one for the optional progress thread.
fn prterun_cores_per_pe() -> usize {
    let threads = match env_nonempty("LAMELLAR_EXECUTOR").as_deref() {
        None | Some("single_thread") => 1,
        Some(_) => env_nonempty("LAMELLAR_THREADS")
            .and_then(|t| t.parse::<usize>().ok())
            .filter(|t| *t >= 1)
            .unwrap_or(1),
    };
    threads + usize::from(env_flag("SHMEM_PROGRESS_THREAD"))
}

pub fn main() -> i32 {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let o = match parse(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let backend = env_nonempty("LAMELLAR_BACKEND").unwrap_or_default();
    let single = is_single_node(&backend);
    if backend == "local" && o.n != 1 {
        eprintln!("oshrun: backend local supports one PE");
        return 2;
    }
    if single && o.nodes.map_or(false, |m| m != 1) {
        eprintln!(
            "oshrun: backend '{backend}' is single-node; use libfabric/ucx/rofi for --nodes {}",
            o.nodes.unwrap_or(1)
        );
        return 2;
    }

    let slurm_job = env_nonempty("SLURM_JOB_ID");
    let Some(slurm_job) = slurm_job else {
        if env_flag("SHMEM_REQUIRE_ALLOCATION") {
            let host = Command::new("hostname")
                .output()
                .ok()
                .map(|r| String::from_utf8_lossy(&r.stdout).trim().to_string())
                .unwrap_or_default();
            eprintln!(
                "oshrun: refusing to run on {host}: not inside a Slurm allocation (SHMEM_REQUIRE_ALLOCATION=1).\n  \
                 For example: salloc -N1 -t 30 oshrun -np 4 ./a.out"
            );
            return 2;
        }
        if single {
            return spawn_local(&o, &backend);
        }
        let Some((prog, pre)) = prterun() else {
            eprintln!(
                "oshrun: no launcher found (backend '{backend}' needs prterun or a Slurm allocation)"
            );
            return 1;
        };
        let mut c = Command::new(prog);
        relocate_bundled_pmix(&mut c);
        apply_fabric_env(&mut c, &backend);
        c.args(pre)
            .args([
                "-n",
                &o.n.to_string(),
                "--map-by",
                ":oversubscribe",
                "--bind-to",
            ])
            .arg(bind_policy().unwrap_or_else(|| "none".into()))
            .args(&o.prog);
        return exec(c, "prterun");
    };

    // Inside an allocation: srun places the tasks on the allocated nodes.
    if !in_path("srun") {
        eprintln!("oshrun: SLURM_JOB_ID is set but srun was not found");
        return 1;
    }
    // `OSHRUN_LAUNCHER` picks the launcher for every backend: `srun` (the default for the single-node backends, which need no
    // launcher services), `srun-pmix` or `prterun` (the default for the network backends).
    let requested = env_nonempty("OSHRUN_LAUNCHER");
    if single && requested.as_deref().map_or(true, |l| l == "srun") {
        let mut c = Command::new("srun");
        c.args([
            "--nodes=1",
            &format!("--ntasks={}", o.n),
            "--kill-on-bad-exit=1",
        ]);
        srun_binding_args(&mut c);
        c.args([
            "bash",
            "-c",
            "LAMELLAR_PE_ID=$SLURM_PROCID exec \"$@\"",
            "oshrun-task",
        ])
        .args(&o.prog)
        .env("LAMELLAR_BACKEND", &backend)
        .env("LAMELLAR_NUM_PES", o.n.to_string())
        .env(
            "LAMELLAR_JOB_ID",
            unique_job_id(Some(&slurm_job)).to_string(),
        );
        return exec(c, "srun");
    }

    let launcher = requested.unwrap_or_else(|| {
        let pmix = Command::new("srun")
            .arg("--mpi=list")
            .output()
            .map(|r| {
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&r.stdout),
                    String::from_utf8_lossy(&r.stderr)
                );
                text.split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|w| w == "pmix")
            })
            .unwrap_or(false);
        if pmix {
            "srun-pmix".into()
        } else if prterun().is_some() {
            "prterun".into()
        } else {
            String::new()
        }
    });
    match launcher.as_str() {
        "srun" | "srun-pmix" => {
            let mut c = Command::new("srun");
            c.arg("--mpi=pmix");
            if let Some(m) = o.nodes {
                c.arg(format!("--nodes={m}"));
            }
            if let Some(p) = o.ppn {
                c.arg(format!("--ntasks-per-node={p}"));
            }
            c.arg(format!("--ntasks={}", o.n))
                .arg("--kill-on-bad-exit=1");
            srun_binding_args(&mut c);
            apply_fabric_env(&mut c, &backend);
            c.args(&o.prog);
            exec(c, "srun")
        }
        "prterun" => {
            let have_nodelist = env_nonempty("SLURM_JOB_NODELIST").is_some()
                || env_nonempty("SLURM_NODELIST").is_some();
            if have_nodelist {
                // Default: PEs are launched unbound (like hpc_launch) and the runtime pins their threads. With OSHRUN_BIND set,
                // give every PE its own cores instead: prterun's default binds per NUMA domain, so co-located PEs would
                // share a small set of cores. PE=<k> reserves k cores per PE.
                let bound = bind_policy();
                let pe = match &bound {
                    Some(_) => format!(":PE={}", prterun_cores_per_pe()),
                    None => String::new(),
                };
                let mapby = match o.ppn {
                    Some(p) => format!("ppr:{p}:node{pe}"),
                    None => format!("slot{pe}"),
                };
                let bind = bound.unwrap_or_else(|| "none".into());
                let Some((prog, pre)) = prterun() else {
                    eprintln!(
                        "oshrun: no prterun found (neither bundled next to oshrun nor on PATH)"
                    );
                    return 1;
                };
                let mut c = Command::new(prog);
                relocate_bundled_pmix(&mut c);
                apply_fabric_env(&mut c, &backend);
                c.args(pre)
                    .args([
                        "-n",
                        &o.n.to_string(),
                        "--map-by",
                        &mapby,
                        "--bind-to",
                        &bind,
                    ])
                    .args(&o.prog);
                return exec(c, "prterun");
            }
            // Only a job id is known (no node list): run prterun as one srun task on a compute node, which forks
            // the ranks locally. Single node only.
            if o.nodes.map_or(false, |m| m != 1) {
                eprintln!(
                    "oshrun: multi-node needs the allocation environment; run under salloc: salloc -N{} oshrun -np {} ...",
                    o.nodes.unwrap_or(1),
                    o.n
                );
                return 2;
            }
            let cpus = env_nonempty("SLURM_CPUS_ON_NODE").unwrap_or_else(|| "1".into());
            let bind = bind_policy().unwrap_or_else(|| "none".into());
            let Some((prog, pre)) = prterun() else {
                eprintln!("oshrun: no prterun found (neither bundled next to oshrun nor on PATH)");
                return 1;
            };
            let mut c = Command::new("srun");
            relocate_bundled_pmix(&mut c);
            apply_fabric_env(&mut c, &backend);
            c.args([
                "--nodes=1",
                "--ntasks=1",
                &format!("--cpus-per-task={cpus}"),
            ])
            .arg(prog)
            .args(pre)
            .args([
                "-n",
                &o.n.to_string(),
                "--map-by",
                ":oversubscribe",
                "--bind-to",
                &bind,
            ])
            .args(&o.prog);
            exec(c, "srun")
        }
        "" => {
            eprintln!("oshrun: no PMI(x) launcher available for backend '{backend}'");
            1
        }
        other => {
            eprintln!("oshrun: unknown OSHRUN_LAUNCHER '{other}'");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    #[test]
    fn plain_program() {
        let o = parse(&v(&["./a.out", "x"])).unwrap();
        assert_eq!((o.n, o.nodes, o.ppn), (1, None, None));
        assert_eq!(o.prog, v(&["./a.out", "x"]));
    }

    #[test]
    fn np_flags_and_options_end_at_the_program() {
        let o = parse(&v(&["-np", "4", "./a.out", "-np", "9"])).unwrap();
        assert_eq!(o.n, 4);
        assert_eq!(o.prog, v(&["./a.out", "-np", "9"]));
    }

    #[test]
    fn nodes_times_pes_per_node_sets_np() {
        let o = parse(&v(&["-N", "2", "--pes-per-node", "8", "p"])).unwrap();
        assert_eq!((o.n, o.nodes, o.ppn), (16, Some(2), Some(8)));
    }

    #[test]
    fn inconsistent_counts_are_rejected() {
        let e = parse(&v(&["-np", "5", "-N", "2", "-ppn", "8", "p"])).unwrap_err();
        assert!(e.contains("inconsistent"), "{e}");
        assert!(parse(&v(&["-np", "16", "-N", "2", "-ppn", "8", "p"])).is_ok());
    }

    #[test]
    fn missing_program_or_value_is_an_error() {
        assert_eq!(parse(&v(&[])).unwrap_err(), USAGE);
        assert_eq!(parse(&v(&["-np", "4"])).unwrap_err(), USAGE);
        assert!(parse(&v(&["-np"])).unwrap_err().contains("needs a value"));
        assert!(
            parse(&v(&["-np", "x", "p"]))
                .unwrap_err()
                .contains("positive integer")
        );
        assert!(
            parse(&v(&["-np", "0", "p"]))
                .unwrap_err()
                .contains("positive integer")
        );
    }

    #[test]
    fn fabric_env_for_the_network_backends() {
        let none = |_: &str| false;
        assert_eq!(
            fabric_env("libfabric", none),
            vec![("UCX_MEM_EVENTS", "no"), ("FI_OFI_RXM_USE_SRX", "1")]
        );
        assert_eq!(fabric_env("libfabric-safe-basic", none).len(), 2);
        assert_eq!(fabric_env("rofi_c", none), vec![("UCX_MEM_EVENTS", "no")]);
        assert!(fabric_env("ucx", none).is_empty());
        assert!(fabric_env("shmem", none).is_empty());
        // a value the user already set is left alone
        assert_eq!(
            fabric_env("libfabric", |n| n == "UCX_MEM_EVENTS"),
            vec![("FI_OFI_RXM_USE_SRX", "1")]
        );
    }

    #[test]
    fn single_node_backends() {
        for b in ["shmem-dist-emu", "shmem", "local"] {
            assert!(is_single_node(b), "{b}");
        }
        for b in [
            "",
            "ucx-basic",
            "ucx",
            "libfabric-safe-basic",
            "libfabric",
            "rofi",
        ] {
            assert!(!is_single_node(b), "{b}");
        }
    }

    #[test]
    fn job_id_range() {
        let id = unique_job_id(Some("174883"));
        assert!((1000..61000).contains(&id));
    }
}
