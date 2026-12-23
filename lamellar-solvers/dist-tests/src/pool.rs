//! The drivers' rayon pool, built before the world (RAYON-AFF1).
//!
//! When other PEs share the node, `LamellarWorldBuilder::build` pins the PE's main thread to one core of the PE's
//! share, and a thread inherits the CPU mask of the thread that starts it. A rayon pool built after the world would
//! therefore run all its threads on that one core. `main` builds the global pool before the world instead, so its
//! threads keep the cores the launcher gave the process (the world builder confines them to the PE's share of the node
//! when the launcher did not bind the PE). The drivers only check that the pool has the size they were asked for.

/// The variable that sets the pool of subcommand `cmd` (`None`: `all`, whose rayon user is `s2`), or `None` for the
/// subcommands that use no pool of their own.
fn threads_var(cmd: Option<&str>) -> Option<&'static str> {
    match cmd {
        None | Some("all") => Some("S2_RAYON_THREADS"),
        Some("s1-bench" | "s1-oracle") => Some("S1_RAYON_THREADS"),
        Some("s4-bench" | "s4-oracle") => Some("S4_RAYON_THREADS"),
        Some("s2" | "s2-ckpt-rate" | "s2-oracle") => Some("S2_RAYON_THREADS"),
        Some(_) => None,
    }
}

/// The pool size that `var` asks for (default 1).
pub(crate) fn threads(var: &str) -> usize {
    std::env::var(var)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1)
}

/// Builds the global rayon pool of subcommand `cmd`; call before the world is built.
pub(crate) fn build_before_world(cmd: Option<&str>) -> Result<(), String> {
    let Some(var) = threads_var(cmd) else {
        return Ok(());
    };
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads(var))
        .build_global()
        .map_err(|e| format!("rayon pool ({var}): {e}"))
}

/// Checks that the global pool, built by `build_before_world`, has `threads` threads.
pub(crate) fn check(threads: usize) -> Result<(), String> {
    let have = rayon::current_num_threads();
    if have == threads {
        Ok(())
    } else {
        Err(format!(
            "the global rayon pool has {have} threads, not {threads}: build it before the world (RAYON-AFF1)"
        ))
    }
}
