use std::collections::HashSet;
use std::sync::Mutex;

static BUILT: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Cargo builds example binaries at `target/<profile>/examples/<bin>`, and this
/// test binary under the same `<profile>` dir for a given `cargo test --profile
/// <profile>` invocation: at `<profile>/deps/<bin>` in cargo's older build-dir
/// layout, at `<profile>/build/<package>/<hash>/out/<bin>` in the layout cargo
/// 1.100 uses by default. Walking up from our own exe path to the nearest `deps`
/// or `build` directory recovers that profile name with no env var required.
pub fn profile() -> String {
    // A runner that built everything itself can say which profile that was (and must, if the build dir is laid out
    // some other way).
    if let Some(p) = std::env::var_os("LAMELLAR_TEST_PROFILE") {
        return p.to_string_lossy().into_owned();
    }
    let exe = std::env::current_exe().expect("failed to get current exe path");
    exe.ancestors()
        .skip(1)
        .find(|p| {
            matches!(
                p.file_name().and_then(|n| n.to_str()),
                Some("deps" | "build")
            )
        })
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("release")
        .to_string()
}

/// Where cargo puts the example `name` for the current profile: `<target dir>/<profile>/examples/<name>`, with the
/// target dir taken from `CARGO_TARGET_DIR` (as cargo does) and `./target` otherwise. The tests run from the crate root.
pub fn example_path(name: &str) -> String {
    let target = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "./target".to_string());
    format!("{target}/{}/examples/{name}", profile())
}

/// This crate's own `[features]` (Cargo.toml), kept in sync by hand — a test
/// binary is a target of this same package, so `cfg!(feature = "..")` here
/// reflects exactly the `--features`/`--no-default-features` the outer
/// `cargo test` was invoked with.
macro_rules! feature_list {
    ($($name:literal),* $(,)?) => {{
        let mut v = Vec::new();
        $(if cfg!(feature = $name) { v.push($name); })*
        v
    }};
}

fn active_features() -> Vec<&'static str> {
    feature_list![
        "enable-lamellar-main",
        "enable-lamellar-main-srun",
        "with-salloc",
        "enable-stats",
        "enable-rofi-c",
        "rofi-pmix",
        "rofi-shared",
        "rofi-cxi",
        "enable-libfabric-safe-basic",
        "enable-libfabric-basic",
        "enable-ucx-basic",
        "enable-ucx",
        "enable-libfabric",
        "tokio-executor",
        "disable-runtime-warnings",
        "runtime-warnings-panic",
        "slurm-test",
        "enable-on-node-shmem",
        "with-pmi1",
        "with-pmi2",
        "with-pmix",
        "vendored-deps",
        "vendored-pmi",
        "vendored-libevent",
        "vendored-pmix",
        "enable-prof",
    ]
}

/// Builds the named example under the current profile, once per test-binary
/// process. `cargo test` never builds `[[example]]` targets on its own, so
/// tests that shell out to a prebuilt example binary need this first. The
/// example is built with exactly this test binary's own active feature set,
/// so backend/config choices (e.g. rofi vs libfabric) stay consistent.
pub fn ensure_example_built(name: &str) {
    {
        let mut guard = BUILT.lock().unwrap();
        let set = guard.get_or_insert_with(HashSet::new);
        if !set.insert(name.to_string()) {
            return;
        }
    }

    // Many test processes run at once from one shared target directory (see run_tests_on_nodes.rs); cargo's lock
    // does not protect that reliably, and two builds writing the same artifacts leave one of them without its
    // `.rlib`. A runner that has already built every example sets this, and then nothing is built from in here.
    if std::env::var_os("LAMELLAR_TEST_EXAMPLES_PREBUILT").is_some() {
        let built = std::path::PathBuf::from(example_path(name));
        match built.exists().then_some(()) {
            Some(_) => return,
            None => panic!(
                "LAMELLAR_TEST_EXAMPLES_PREBUILT is set but example `{name}` has not been built for profile `{}`",
                profile()
            ),
        }
    }

    println!("building example `{name}` for profile `{}`", profile());
    let mut cmd = std::process::Command::new(env!("CARGO"));
    // --test <this test's own crate name> keeps this in the same dev-dependency
    // feature-unification graph that `cargo test` itself uses, without pulling
    // in every other test binary the way plain --tests would. Without it,
    // `cargo test` and this `cargo build --example` invocation resolve shared
    // deps' features differently, and alternating between the two thrashes the
    // target dir cache.
    cmd.arg("build")
        .arg("--example")
        .arg(name)
        .arg("--test")
        .arg(env!("CARGO_CRATE_NAME"));
    match profile().as_str() {
        "debug" => {}
        "release" => {
            cmd.arg("--release");
        }
        other => {
            cmd.arg("--profile").arg(other);
        }
    }

    cmd.arg("--no-default-features");
    let features = active_features();
    if !features.is_empty() {
        cmd.arg("--features").arg(features.join(","));
    }

    println!("running: {cmd:?}");

    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("failed to run cargo build for example `{name}`: {e}"));
    assert!(status.success(), "failed to build example `{name}`");
}
