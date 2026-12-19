//! `lamellar-openshmem-install`: build and install `libshmem` (the `lamellar-openshmem` library) next to the wrappers.
//!
//! `cargo install lamellar-openshmem-tools` only installs these binaries. The library, header, `shmem.pc` and CMake
//! package come from `cargo cinstall` (cargo-c), which cannot run as part of `cargo install`. This tool does that step:
//!
//! ```text
//! lamellar-openshmem-install [--prefix DIR] [--features LIST] [--version VER | --path DIR] [--release|--profile P] [--target-dir DIR] [--prrte | --no-prrte] [--dry-run]
//!               [-- <extra cargo cinstall arguments>]
//! ```
//!
//! The default prefix is the one this binary was installed into (`<prefix>/bin/lamellar-openshmem-install`). Without `--path` it
//! downloads `lamellar-openshmem` from crates.io (version [`LIBRARY_VERSION`] unless `--version` is given) by resolving a
//! scratch package that depends on it, then runs `cargo cinstall --manifest-path <that source>`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The `lamellar-openshmem` version these wrappers install by default.
pub const LIBRARY_VERSION: &str = "0.2.1";

#[derive(Debug, PartialEq)]
pub struct Options {
    pub prefix: Option<PathBuf>,
    pub features: Option<String>,
    pub version: String,
    pub path: Option<PathBuf>,
    pub profile: String,
    pub target_dir: Option<PathBuf>,
    /// `Some(true)` = `--prrte`, `Some(false)` = `--no-prrte`, `None` = decide from the machine.
    pub prrte: Option<bool>,
    pub dry_run: bool,
    /// `--list-features`: print the features of the library and exit.
    pub list_features: bool,
    pub extra: Vec<String>,
}

pub const USAGE: &str = "usage: lamellar-openshmem-install [--prefix DIR] [--features LIST] [--version VER | --path DIR]\n\
                         \x20                    [--release | --profile NAME] [--target-dir DIR] [--prrte | --no-prrte] [--dry-run] [--list-features]\n\
                         \x20                    [-- <cargo cinstall args>]\n\
                         \n\
                         Builds and installs libshmem, shmem.h, shmem.pc and the CMake package (needs cargo-c:\n\
                         `cargo install cargo-c`). Default prefix: where this tool is installed.\n\
                         --list-features prints the features that --features accepts (read from the library's Cargo.toml, for the\n\
                         --version or --path given) and exits.";

pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Options, String> {
    let mut o = Options {
        prefix: None,
        features: None,
        version: LIBRARY_VERSION.to_string(),
        path: None,
        profile: "release".to_string(),
        target_dir: None,
        prrte: None,
        dry_run: false,
        list_features: false,
        extra: Vec::new(),
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--prefix" => o.prefix = Some(PathBuf::from(value("--prefix")?)),
            "--features" => o.features = Some(value("--features")?),
            "--version" => o.version = value("--version")?,
            "--path" => o.path = Some(PathBuf::from(value("--path")?)),
            "--profile" => o.profile = value("--profile")?,
            "--target-dir" => o.target_dir = Some(PathBuf::from(value("--target-dir")?)),
            "--release" => o.profile = "release".to_string(),
            "--prrte" => o.prrte = Some(true),
            "--no-prrte" => o.prrte = Some(false),
            "--dry-run" => o.dry_run = true,
            "--list-features" => o.list_features = true,
            "--" => {
                o.extra = it.by_ref().collect();
                break;
            }
            "-h" | "--help" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }
    Ok(o)
}

/// Whether `features` (a comma or space separated list) selects at least one backend that runs across nodes (UCX,
/// libfabric or ROFI). With none of those the library only has the single-node backends (`shmem`, `shmem-dist-emu`).
pub fn has_distributed_backend(features: Option<&str>) -> bool {
    features.is_some_and(|f| {
        f.split(|c: char| c == ',' || c.is_whitespace()).any(|x| {
            ["ucx", "libfabric", "rofi"]
                .iter()
                .any(|b| x == *b || x.starts_with(&format!("{b}-")))
        })
    })
}

/// The helper scripts (in the library's `tools/`) that must run after `cargo cinstall` for these features: the shared
/// libfabric and UCX builds are not installed by cargo-c, but `libshmem.so` finds them next to itself (`$ORIGIN`).
pub fn copy_scripts(features: Option<&str>) -> Vec<&'static str> {
    let list: Vec<&str> = features
        .map(|f| f.split(|c: char| c == ',' || c.is_whitespace()).collect())
        .unwrap_or_default();
    let mut v = Vec::new();
    if list.iter().any(|x| *x == "libfabric-shared") {
        v.push("copy-libfabric.sh");
    }
    if list.iter().any(|x| *x == "ucx-shared") {
        v.push("copy-ucx.sh");
    }
    v
}

/// The directories under `target` that hold `release/build`, most specific first: cargo-c builds for an explicit
/// target triple (`<target>/<triple>/release/build` holds the libraries), while `<target>/release/build` only holds the
/// build scripts compiled for the host.
fn build_roots(target: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = std::fs::read_dir(target)
        .map(|d| {
            d.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.join("release/build").is_dir())
                .collect()
        })
        .unwrap_or_default();
    roots.sort();
    if target.join("release/build").is_dir() {
        roots.push(target.to_path_buf());
    }
    roots
}

/// The directory `cargo cinstall` put `libshmem.so` in (`lib` or `lib64`).
fn lib_dir(prefix: &Path) -> Option<PathBuf> {
    ["lib64", "lib"]
        .iter()
        .map(|d| prefix.join(d))
        .find(|d| d.join("libshmem.so").exists())
}

/// One entry of the `[features]` table of the library's `Cargo.toml`.
#[derive(Debug, PartialEq)]
pub struct Feature {
    pub name: String,
    /// What the feature switches on (other features, `dep:` entries, `crate/feature` entries).
    pub enables: Vec<String>,
    /// The comment lines directly above it in the manifest.
    pub doc: Vec<String>,
}

/// The features of a `Cargo.toml`, in file order, each with the comment block directly above it (a blank line ends a block).
pub fn parse_features(manifest: &str) -> Vec<Feature> {
    fn items(array: &str) -> Vec<String> {
        let inner = array
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[');
        inner
            .split(',')
            .map(|x| x.trim().trim_matches('"').to_string())
            .filter(|x| !x.is_empty())
            .collect()
    }
    let mut out = Vec::new();
    let mut in_features = false;
    let mut doc: Vec<String> = Vec::new();
    let mut open: Option<(String, String, Vec<String>)> = None; // an array that continues on the next lines
    for line in manifest.lines() {
        let t = line.trim();
        if let Some((name, text, d)) = open.as_mut() {
            let code = t.split('#').next().unwrap_or("").trim(); // an array element may carry a trailing comment
            text.push_str(code);
            if code.contains(']') {
                out.push(Feature {
                    name: name.clone(),
                    enables: items(text),
                    doc: std::mem::take(d),
                });
                open = None;
            }
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            in_features = t == "[features]";
            doc.clear();
            continue;
        }
        if !in_features {
            continue;
        }
        if let Some(comment) = t.strip_prefix('#') {
            doc.push(comment.trim().to_string());
        } else if t.is_empty() {
            doc.clear();
        } else if let Some((name, rhs)) = t.split_once('=') {
            let (name, rhs) = (
                name.trim().to_string(),
                rhs.split('#').next().unwrap_or("").trim(),
            );
            if rhs.starts_with('[') {
                if rhs.contains(']') {
                    out.push(Feature {
                        name,
                        enables: items(rhs),
                        doc: std::mem::take(&mut doc),
                    });
                } else {
                    open = Some((name, rhs.to_string(), std::mem::take(&mut doc)));
                }
            } else {
                doc.clear();
            }
        }
    }
    out
}

/// A one-line description of a known feature, for manifests that carry no comments (cargo strips them from the published
/// `Cargo.toml`). `None` for a feature this tool does not know.
pub fn describe_feature(name: &str) -> Option<&'static str> {
    Some(match name {
        "ucx" => "both UCX backends (LAMELLAR_BACKEND=ucx-basic or ucx, the optimized one)",
        "ucx-shared" => {
            "ucx with UCX built as shared libraries, which the installer copies next to libshmem.so"
        }
        "libfabric" => {
            "all three libfabric backends (LAMELLAR_BACKEND=libfabric, the optimized and recommended one, or the deprecated libfabric-safe-basic and libfabric-basic); \
                        static libfabric, so only libshmem.a links (use libfabric-shared for libshmem.so)"
        }
        "libfabric-shared" => {
            "libfabric with libfabric as libfabric.so, which the libshmem.so library needs; the installer copies it next to libshmem.so"
        }
        "rofi" => "the ROFI backend on libfabric/verbs with PMIx (LAMELLAR_BACKEND=rofi_c)",
        "capi" => "needed by `cargo cinstall` (cargo-c); builds nothing extra",
        _ => return None,
    })
}

/// The text `--list-features` prints for a library manifest.
pub fn format_features(manifest: &str, origin: &str) -> String {
    let version = manifest
        .lines()
        .skip_while(|l| l.trim() != "[package]")
        .find_map(|l| {
            l.trim()
                .strip_prefix("version")
                .and_then(|r| r.split('"').nth(1))
        })
        .unwrap_or("?");
    let mut text = format!(
        "Features of lamellar-openshmem {version} ({origin}).\n\
         Give them to --features as a comma separated list. A transport feature builds every backend of that transport, and\n\
         LAMELLAR_BACKEND picks one of the built ones at run time. Without any feature only the single-node\n\
         backends `shmem-dist-emu` and `shmem` are built; they need no network libraries and no launcher service.\n\n"
    );
    for f in parse_features(manifest) {
        if f.name == "default" {
            text.push_str(&format!(
                "  default = {}\n\n",
                if f.enables.is_empty() {
                    "(none)".to_string()
                } else {
                    f.enables.join(", ")
                }
            ));
            continue;
        }
        text.push_str(&format!("  {}\n", f.name));
        if !f.enables.is_empty() {
            text.push_str(&format!("      enables: {}\n", f.enables.join(", ")));
        }
        for d in &f.doc {
            text.push_str(&format!("      {d}\n"));
        }
        if f.doc.is_empty() {
            if let Some(d) = describe_feature(&f.name) {
                text.push_str(&format!("      {d}\n"));
            }
        }
        text.push('\n');
    }
    text
}

/// Create the installer's private work directory and return its path.
///
/// The directory is created exclusively (`mkdir`, not `create_dir_all`) with mode 0700, so it cannot be a directory
/// someone else made first: `create_dir_all` accepts a pre-existing directory of any owner and mode, and on a
/// shared login node another user who pre-created `/tmp/lamellar-openshmem-install-<pid>` could then swap the
/// fetched source tree, or the `prterun` built from it that `oshrun` later executes (review finding LCH-1). The
/// name carries the pid plus a random component, and the parent is `$XDG_CACHE_HOME/lamellar-openshmem` when that
/// variable is set (a per-user directory by convention), else the system temporary directory. If the exclusive
/// create fails because the name exists, a fresh name is tried; any other error is reported.
fn private_work_dir() -> Result<PathBuf, String> {
    private_work_dir_in(&work_dir_parent(env::var_os("XDG_CACHE_HOME"))?)
}

/// The parent of the private work directory for the given `$XDG_CACHE_HOME` value: `<cache>/lamellar-openshmem`
/// (created 0700 if missing) for an absolute path, else the system temporary directory. The value is a parameter so
/// the tests need not set the process environment (which raced with tests on other threads).
fn work_dir_parent(xdg_cache_home: Option<std::ffi::OsString>) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    Ok(match xdg_cache_home.map(PathBuf::from) {
        Some(cache) if cache.is_absolute() => {
            let p = cache.join("lamellar-openshmem");
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&p)
                .map_err(|e| format!("cannot create {}: {e}", p.display()))?;
            p
        }
        _ => env::temp_dir(),
    })
}

/// Create a fresh private (0700, exclusively created) work directory under `parent`.
fn private_work_dir_in(parent: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let pid = std::process::id();
    for attempt in 0u32.. {
        // A cheap nonce: the pid alone is guessable, which is what let the directory be pre-created.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
            ^ attempt.wrapping_mul(0x9E37_79B9);
        let dir = parent.join(format!("lamellar-openshmem-install-{pid}-{nonce:08x}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 16 => continue,
            Err(e) => {
                return Err(format!(
                    "cannot create a private work directory {}: {e}",
                    dir.display()
                ));
            }
        }
    }
    unreachable!("the retry loop returns or errors within 16 attempts")
}

/// `--list-features`: read the manifest of the library the install would build and print its features.
fn list_features(o: &Options) -> Result<(), String> {
    let work = private_work_dir()?;
    let result = (|| {
        let (source, origin) = match &o.path {
            Some(p) => (p.clone(), p.display().to_string()),
            None => (
                fetch_from_registry(&o.version, &work.join("scratch"))?,
                format!("{} from crates.io", o.version),
            ),
        };
        let manifest = std::fs::read_to_string(source.join("Cargo.toml"))
            .map_err(|e| format!("cannot read the library's Cargo.toml: {e}"))?;
        print!("{}", format_features(&manifest, &origin));
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

/// Whether to build PRRTE (`prterun`) into `<prefix>/prrte`. The network backends start through PMIx: a Slurm with a PMIx
/// plugin (`srun --mpi=list` shows `pmix`) or a `prterun` on `PATH` is enough, otherwise `oshrun` has nothing to launch
/// with, so PRRTE is built and installed next to it (`oshrun` prefers `<prefix>/prrte/bin/prterun`).
pub fn needs_prrte(o: &Options, srun_has_pmix: bool, prterun_on_path: bool) -> bool {
    match o.prrte {
        Some(v) => v,
        None => {
            has_distributed_backend(o.features.as_deref()) && !srun_has_pmix && !prterun_on_path
        }
    }
}

fn srun_has_pmix() -> bool {
    Command::new("srun")
        .arg("--mpi=list")
        .output()
        .map(|x| {
            String::from_utf8_lossy(&x.stdout)
                .to_lowercase()
                .contains("pmix")
                || String::from_utf8_lossy(&x.stderr)
                    .to_lowercase()
                    .contains("pmix")
        })
        .unwrap_or(false)
}

fn prterun_on_path() -> bool {
    env::var_os("PATH").is_some_and(|p| env::split_paths(&p).any(|d| d.join("prterun").is_file()))
}

/// The newest build-script output directory `release/build/<krate>-*/out` (or `<krate>/*/out`) that contains `marker`.
fn newest_out_dir(build: &Path, krate: &str, marker: &str) -> Option<PathBuf> {
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(build).ok()?.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().to_string();
        let mut outs = Vec::new();
        if name.starts_with(&format!("{krate}-")) {
            outs.push(entry.path().join("out"));
        } else if name == krate {
            outs.extend(
                std::fs::read_dir(entry.path())
                    .ok()?
                    .filter_map(Result::ok)
                    .map(|e| e.path().join("out")),
            );
        }
        for out in outs {
            if let Ok(t) = out.join(marker).metadata().and_then(|m| m.modified()) {
                found.push((t, out));
            }
        }
    }
    found.sort();
    found.pop().map(|(_, p)| p)
}

/// Build the vendored PRRTE (against the vendored PMIx) through a scratch package and install `bin/`, `share/` and
/// PMIx's help files into `<prefix>/prrte`, where `oshrun` looks first. An autotools build that takes several minutes.
fn install_prrte(prefix: &Path, work: &Path) -> Result<(), String> {
    let dir = work.join("prrte");
    std::fs::create_dir_all(dir.join("src")).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").map_err(|e| e.to_string())?;
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"prrte-build\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\n\
         prrte-sys = { version = \"0.1.3\", features = [\"prrte-src\", \"vendored-libevent\", \"vendored-pmix\"] }\n\n[workspace]\n",
    )
    .map_err(|e| e.to_string())?;
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let target = dir.join("target");
    eprintln!("lamellar-openshmem-install: building PRRTE (several minutes)");
    let status = Command::new(&cargo)
        .args(["build", "--release", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("the PRRTE build exited with {status}"));
    }
    let build = target.join("release/build");
    let prrte = newest_out_dir(&build, "prrte-sys", "bin/prterun")
        .ok_or_else(|| format!("no prterun found under {}", build.display()))?;
    let dest = prefix.join("prrte");
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    for sub in ["bin", "share"] {
        run(
            Command::new("cp").arg("-a").arg(prrte.join(sub)).arg(&dest),
            "cp",
        )?;
    }
    // prterun embeds PMIx's help text; `prterun --prefix <dir>` makes PMIx look in <dir>/share/pmix
    if let Some(pmix) = newest_out_dir(&build, "pmix-sys", "share/pmix/help-cli.txt") {
        run(
            Command::new("cp")
                .arg("-a")
                .arg(pmix.join("share/pmix"))
                .arg(dest.join("share")),
            "cp",
        )?;
    } else {
        eprintln!(
            "lamellar-openshmem-install: warning: no PMIx help files found; PMIx messages will not be readable"
        );
    }
    eprintln!(
        "lamellar-openshmem-install: installed prterun under {}",
        dest.display()
    );
    Ok(())
}

pub const NO_DISTRIBUTED_BACKEND_WARNING: &str = "warning: building without a distributed backend. libshmem will only run on a single \
node (the shmem backends). Pass --features with a network backend (ucx, ucx-shared, libfabric, libfabric-shared, \
rofi) to run across nodes.";

/// `<prefix>/bin/lamellar-openshmem-install` -> `<prefix>`.
pub fn default_prefix(exe: &Path) -> Option<PathBuf> {
    exe.parent()?.parent().map(Path::to_path_buf)
}

/// The directory holding `Cargo.toml` of `lamellar-openshmem` `version` in the `cargo metadata` JSON of the scratch package.
pub fn find_source_dir(metadata: &str, version: &str) -> Option<PathBuf> {
    let needle = format!(
        "lamellar-openshmem-{}/Cargo.toml\"",
        version.trim_start_matches('=')
    );
    let end = metadata.find(&needle)? + needle.len() - "/Cargo.toml\"".len();
    let start = metadata[..end].rfind('"')? + 1;
    Some(PathBuf::from(&metadata[start..end]))
}

/// The arguments of `cargo cinstall` for these options.
pub fn cinstall_args(
    o: &Options,
    manifest: &Path,
    prefix: &Path,
    target_dir: &Path,
) -> Vec<String> {
    let mut v = vec!["cinstall".to_string()];
    if o.profile == "release" {
        v.push("--release".into());
    } else {
        v.extend(["--profile".into(), o.profile.clone()]);
    }
    v.extend(["--manifest-path".into(), manifest.display().to_string()]);
    v.extend(["--prefix".into(), prefix.display().to_string()]);
    v.extend(["--target-dir".into(), target_dir.display().to_string()]);
    if let Some(f) = &o.features {
        v.extend(["--features".into(), f.clone()]);
    }
    v.extend(o.extra.iter().cloned());
    v
}

fn run(cmd: &mut Command, what: &str) -> Result<std::process::Output, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run {what}: {e}"))?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(format!(
            "{what} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// Download `lamellar-openshmem` `version` through a scratch package and return its source directory.
fn fetch_from_registry(version: &str, scratch: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(scratch.join("src")).map_err(|e| e.to_string())?;
    std::fs::write(scratch.join("src/lib.rs"), "").map_err(|e| e.to_string())?;
    std::fs::write(
        scratch.join("Cargo.toml"),
        format!(
            "[package]\nname = \"lamellar-openshmem-install-scratch\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nlamellar-openshmem = \"={version}\"\n\n[workspace]\n"
        ),
    )
    .map_err(|e| e.to_string())?;
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let manifest = scratch.join("Cargo.toml");
    run(
        Command::new(&cargo)
            .args(["fetch", "--manifest-path"])
            .arg(&manifest),
        "cargo fetch",
    )?;
    let out = run(
        Command::new(&cargo)
            .args(["metadata", "--format-version", "1", "--manifest-path"])
            .arg(&manifest),
        "cargo metadata",
    )?;
    find_source_dir(&String::from_utf8_lossy(&out.stdout), version).ok_or_else(|| {
        format!("lamellar-openshmem {version} was not found in the resolved packages")
    })
}

pub fn main() -> i32 {
    if env::args()
        .skip(1)
        .take_while(|a| a != "--")
        .any(|a| a == "-h" || a == "--help")
    {
        println!("{USAGE}");
        return 0;
    }
    let opts = match parse_args(env::args().skip(1)) {
        Ok(o) => o,
        Err(m) => {
            eprintln!("{m}");
            return 2;
        }
    };
    match install(&opts) {
        Ok(()) => 0,
        Err(m) => {
            eprintln!("lamellar-openshmem-install: {m}");
            1
        }
    }
}

/// The oldest Rust that can build the library (its `rust-version`, which is `lamellar`'s).
pub const MIN_RUST: (u32, u32) = (1, 95);

/// `(major, minor)` of `rustc --version` output such as `rustc 1.91.1 (ed61e7d7e 2025-11-07)`.
pub fn parse_rustc_version(text: &str) -> Option<(u32, u32)> {
    let v = text.split_whitespace().nth(1)?;
    let mut parts = v.split(|c: char| c == '.' || c == '-');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Whether some directory that holds libclang (which bindgen needs to build libfabric's bindings) can be found.
fn libclang_present() -> bool {
    let has = |dir: &Path| {
        std::fs::read_dir(dir).map_or(false, |d| {
            d.filter_map(Result::ok).any(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with("libclang") && n.contains(".so")
            })
        })
    };
    if let Some(dir) = env::var_os("LIBCLANG_PATH") {
        return has(Path::new(&dir));
    }
    let mut dirs: Vec<PathBuf> = [
        "/usr/lib64",
        "/usr/lib",
        "/usr/lib/x86_64-linux-gnu",
        "/usr/local/lib",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    for base in ["/usr/lib", "/usr/lib64"] {
        if let Ok(d) = std::fs::read_dir(base) {
            for e in d.filter_map(Result::ok) {
                if e.file_name().to_string_lossy().starts_with("llvm") {
                    dirs.push(e.path().join("lib"));
                }
            }
        }
    }
    dirs.iter().any(|d| has(d))
}

fn install(o: &Options) -> Result<(), String> {
    if o.list_features {
        return list_features(o);
    }
    if !has_distributed_backend(o.features.as_deref()) {
        eprintln!("lamellar-openshmem-install: {NO_DISTRIBUTED_BACKEND_WARNING}");
    }
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    if let Some(found) = Command::new(&rustc)
        .arg("--version")
        .output()
        .ok()
        .and_then(|x| parse_rustc_version(&String::from_utf8_lossy(&x.stdout)))
    {
        if found < MIN_RUST {
            return Err(format!(
                "the library needs Rust {}.{} or newer and this is {}.{}; update it (`rustup update`) or choose a newer toolchain, then run this again",
                MIN_RUST.0, MIN_RUST.1, found.0, found.1
            ));
        }
    }
    if o.features
        .as_deref()
        .map_or(false, |f| f.contains("libfabric") || f.contains("rofi"))
        && !libclang_present()
    {
        eprintln!(
            "lamellar-openshmem-install: warning: libclang was not found. Building libfabric's bindings needs it (bindgen): install your \
             distribution's libclang package, or set LIBCLANG_PATH to the directory that holds libclang.so"
        );
    }
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    if Command::new(&cargo)
        .args(["cinstall", "--help"])
        .output()
        .map_or(false, |x| x.status.success())
        == false
    {
        return Err("cargo-c is not installed; run `cargo install cargo-c` first (it needs OpenSSL 3 headers, or add \
                    `--features vendored-openssl`)"
            .into());
    }
    let prefix = match &o.prefix {
        Some(p) => p.clone(),
        None => env::current_exe()
            .ok()
            .and_then(|e| default_prefix(&e))
            .ok_or("cannot work out the default prefix; pass --prefix")?,
    };
    let work = private_work_dir()?;
    let target_dir = o.target_dir.clone().unwrap_or_else(|| work.join("target"));
    let result = (|| {
        let source = match &o.path {
            Some(p) => p.clone(),
            None if o.dry_run => {
                PathBuf::from(format!("<lamellar-openshmem {} from crates.io>", o.version))
            }
            None => fetch_from_registry(&o.version, &work.join("scratch"))?,
        };
        let args = cinstall_args(o, &source.join("Cargo.toml"), &prefix, &target_dir);
        if o.dry_run {
            println!("{cargo} {}", args.join(" "));
            return Ok(());
        }
        eprintln!("lamellar-openshmem-install: {cargo} {}", args.join(" "));
        let status = Command::new(&cargo)
            .args(&args)
            .status()
            .map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("cargo cinstall exited with {status}"));
        }
        let scripts = copy_scripts(o.features.as_deref());
        if !scripts.is_empty() {
            let roots = build_roots(&target_dir);
            let dest = lib_dir(&prefix).ok_or("cannot find libshmem.so under the prefix")?;
            for script in scripts {
                eprintln!("lamellar-openshmem-install: {script} -> {}", dest.display());
                // the script exits nonzero for a build directory without the library, so try each candidate
                let mut done = false;
                for root in &roots {
                    let status = Command::new("bash")
                        .arg(source.join("tools").join(script))
                        .arg(root)
                        .arg(&dest)
                        .status()
                        .map_err(|e| e.to_string())?;
                    if status.success() {
                        done = true;
                        break;
                    }
                }
                if !done {
                    return Err(format!(
                        "{script} found no library under {}",
                        target_dir.display()
                    ));
                }
            }
        }
        if needs_prrte(o, srun_has_pmix(), prterun_on_path()) {
            install_prrte(&prefix, &work)?;
        }
        eprintln!(
            "lamellar-openshmem-install: installed libshmem under {}",
            prefix.display()
        );
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }
    /// LCH-1 / S-3: the work directory is ours alone (0700, created exclusively), and two calls never share one.
    #[test]
    fn private_work_dir_is_exclusive_and_0700() {
        use std::os::unix::fs::PermissionsExt;
        let a = private_work_dir().expect("first work dir");
        let b = private_work_dir_in(a.parent().expect("work dir has a parent"))
            .expect("second work dir");
        assert_ne!(a, b, "two work directories in one process must not collide");
        for d in [&a, &b] {
            let meta = std::fs::metadata(d).expect("work dir exists");
            assert!(meta.is_dir());
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o700,
                "{} must be private to the user",
                d.display()
            );
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// With `$XDG_CACHE_HOME` set (to an absolute path), the work directory goes under it rather than the shared
    /// temporary directory. The value is passed in, not set in the environment: a `set_var` here raced with the
    /// other tests' work directories (T-21 b).
    #[test]
    fn private_work_dir_prefers_xdg_cache_home() {
        use std::os::unix::fs::PermissionsExt;
        let base = env::temp_dir().join(format!(
            "lamellar-openshmem-xdg-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("test base dir");
        let parent = work_dir_parent(Some(base.clone().into_os_string()))
            .expect("parent under the cache dir");
        assert_eq!(parent, base.join("lamellar-openshmem"));
        let mode = std::fs::metadata(&parent)
            .expect("parent exists")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        let dir = private_work_dir_in(&parent).expect("work dir under XDG_CACHE_HOME");
        assert!(
            dir.starts_with(&parent),
            "{} is not under {}",
            dir.display(),
            parent.display()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Unset, empty or relative `$XDG_CACHE_HOME` values fall back to the system temporary directory.
    #[test]
    fn work_dir_parent_falls_back_to_temp_dir() {
        for v in [None, Some(""), Some("relative/cache")] {
            let parent = work_dir_parent(v.map(Into::into)).expect("parent");
            assert_eq!(parent, env::temp_dir(), "XDG_CACHE_HOME={v:?}");
        }
    }

    #[test]
    fn parses_options_and_passes_the_rest_through() {
        let o = parse_args(s(&[
            "--prefix",
            "/p",
            "--features",
            "ucx,shmem",
            "--dry-run",
            "--",
            "--locked",
        ]))
        .unwrap();
        assert_eq!(o.prefix, Some(PathBuf::from("/p")));
        assert_eq!(o.features.as_deref(), Some("ucx,shmem"));
        assert!(o.dry_run);
        assert_eq!(o.extra, s(&["--locked"]));
        assert_eq!(o.version, LIBRARY_VERSION);
    }

    #[test]
    fn rejects_unknown_arguments_and_missing_values() {
        assert!(parse_args(s(&["--bogus"])).is_err());
        assert!(parse_args(s(&["--prefix"])).is_err());
    }

    #[test]
    fn distributed_backend_detection() {
        assert!(!has_distributed_backend(None));
        assert!(!has_distributed_backend(Some("")));
        assert!(!has_distributed_backend(Some("shmem")));
        assert!(has_distributed_backend(Some("ucx")));
        assert!(has_distributed_backend(Some("shmem,libfabric-shared")));
        assert!(has_distributed_backend(Some("libfabric-shared ucx")));
        assert!(has_distributed_backend(Some("rofi")));
        assert!(!has_distributed_backend(Some("capi")));
    }

    #[test]
    fn shared_backends_need_the_copy_scripts() {
        assert!(copy_scripts(None).is_empty());
        assert!(copy_scripts(Some("ucx,shmem")).is_empty());
        assert_eq!(
            copy_scripts(Some("libfabric-shared")),
            vec!["copy-libfabric.sh"]
        );
        assert!(copy_scripts(Some("libfabric")).is_empty()); // the static build has no shared library to copy
        assert_eq!(
            copy_scripts(Some("ucx-shared,libfabric-shared")),
            vec!["copy-libfabric.sh", "copy-ucx.sh"]
        );
    }

    #[test]
    fn prrte_is_built_only_for_network_backends_without_a_launcher() {
        let o = |f: Option<&str>, p: Option<bool>| Options {
            features: f.map(String::from),
            prrte: p,
            ..parse_args(Vec::new()).unwrap()
        };
        assert!(needs_prrte(&o(Some("ucx"), None), false, false));
        assert!(!needs_prrte(&o(Some("ucx"), None), true, false)); // Slurm has PMIx
        assert!(!needs_prrte(&o(Some("ucx"), None), false, true)); // prterun on PATH
        assert!(!needs_prrte(&o(Some("shmem"), None), false, false)); // single node
        assert!(!needs_prrte(&o(None, None), false, false));
        assert!(needs_prrte(&o(Some("shmem"), Some(true)), true, true)); // --prrte forces it
        assert!(!needs_prrte(&o(Some("ucx"), Some(false)), false, false)); // --no-prrte skips it
    }

    #[test]
    fn features_are_read_with_their_comments_and_multiline_arrays() {
        let manifest = "[package]\nname = \"x\"\nversion = \"1.2.3\"\n\n[dependencies]\nfoo = \"1\"\n\n[features]\ndefault = []\n# Backend A.\n# More about A.\na = [\"dep:foo\", \"foo/bar\"]\n\nb = [\n    \"a\",\n    \"foo/baz\", # trailing\n]\nnot-a-list = true\n\n[profile.release]\nlto = true\n";
        let f = parse_features(manifest);
        assert_eq!(f.len(), 3);
        assert_eq!(
            f[0],
            Feature {
                name: "default".into(),
                enables: vec![],
                doc: vec![]
            }
        );
        assert_eq!(f[1].name, "a");
        assert_eq!(f[1].enables, vec!["dep:foo", "foo/bar"]);
        assert_eq!(f[1].doc, vec!["Backend A.", "More about A."]);
        assert_eq!(f[2].name, "b");
        assert_eq!(f[2].enables, vec!["a", "foo/baz"]);
        assert!(f[2].doc.is_empty(), "a blank line ends a comment block");
        let text = format_features(manifest, "from the test");
        assert!(text.starts_with("Features of lamellar-openshmem 1.2.3 (from the test)."));
        assert!(
            text.contains("default = (none)")
                && text.contains("enables: dep:foo, foo/bar")
                && text.contains("More about A.")
        );
    }

    #[test]
    fn known_features_are_described_when_the_manifest_has_no_comments() {
        let text = format_features(
            "[package]\nversion = \"0.2.0\"\n[features]\nucx = [\"lamellar/enable-ucx\"]\nmystery = []\n",
            "t",
        );
        assert!(text.contains("both UCX backends"));
        assert!(
            text.contains("  mystery\n\n"),
            "an unknown feature is listed without a description"
        );
        assert!(
            describe_feature("libfabric-shared").is_some() && describe_feature("nope").is_none()
        );
    }

    #[test]
    fn rustc_versions_are_read_and_compared() {
        assert_eq!(
            parse_rustc_version("rustc 1.91.1 (ed61e7d7e 2025-11-07)"),
            Some((1, 91))
        );
        assert_eq!(
            parse_rustc_version("rustc 1.100.0-nightly (abc 2026-01-01)"),
            Some((1, 100))
        );
        assert_eq!(parse_rustc_version("garbage"), None);
        assert!(parse_rustc_version("rustc 1.94.0 (x)").unwrap() < MIN_RUST);
        assert!(parse_rustc_version("rustc 1.95.0 (x)").unwrap() >= MIN_RUST);
        assert!(
            parse_rustc_version("rustc 1.100.0 (x)").unwrap() >= MIN_RUST,
            "1.100 is newer than 1.95, not older"
        );
    }

    #[test]
    fn list_features_is_a_flag() {
        assert!(parse_args(s(&["--list-features"])).unwrap().list_features);
        assert!(!parse_args(Vec::new()).unwrap().list_features);
    }

    #[test]
    fn default_prefix_is_two_levels_above_the_binary() {
        assert_eq!(
            default_prefix(Path::new("/opt/shmem/bin/lamellar-openshmem-install")),
            Some(PathBuf::from("/opt/shmem"))
        );
    }

    #[test]
    fn finds_the_source_dir_in_metadata() {
        let json = r#"{"packages":[{"name":"x","manifest_path":"/a/b/Cargo.toml"},{"name":"lamellar-openshmem","manifest_path":"/h/.cargo/registry/src/idx/lamellar-openshmem-0.1.0/Cargo.toml"}]}"#;
        assert_eq!(
            find_source_dir(json, "0.1.0"),
            Some(PathBuf::from(
                "/h/.cargo/registry/src/idx/lamellar-openshmem-0.1.0"
            ))
        );
        assert_eq!(find_source_dir(json, "0.2.0"), None);
    }

    #[test]
    fn cinstall_command_line() {
        let o = parse_args(s(&["--features", "ucx", "--", "--locked"])).unwrap();
        let v = cinstall_args(
            &o,
            Path::new("/s/Cargo.toml"),
            Path::new("/p"),
            Path::new("/t"),
        );
        assert_eq!(
            v,
            s(&[
                "cinstall",
                "--release",
                "--manifest-path",
                "/s/Cargo.toml",
                "--prefix",
                "/p",
                "--target-dir",
                "/t",
                "--features",
                "ucx",
                "--locked"
            ])
        );
    }
}
