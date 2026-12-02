//! `lamellar-openshmem-install`: build and install `libshmem` (the `lamellar-openshmem` library) next to the wrappers.
//!
//! `cargo install lamellar-openshmem-tools` only installs these binaries. The library, header, `shmem.pc` and CMake
//! package come from `cargo cinstall` (cargo-c), which cannot run as part of `cargo install`. This tool does that step:
//!
//! ```text
//! lamellar-openshmem-install [--prefix DIR] [--features LIST] [--version VER | --path DIR] [--release|--profile P] [--dry-run]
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
pub const LIBRARY_VERSION: &str = "0.1.0";

#[derive(Debug, PartialEq)]
pub struct Options {
    pub prefix: Option<PathBuf>,
    pub features: Option<String>,
    pub version: String,
    pub path: Option<PathBuf>,
    pub profile: String,
    pub dry_run: bool,
    pub extra: Vec<String>,
}

pub const USAGE: &str = "usage: lamellar-openshmem-install [--prefix DIR] [--features LIST] [--version VER | --path DIR]\n\
                         \x20                    [--release | --profile NAME] [--dry-run] [-- <cargo cinstall args>]\n\
                         \n\
                         Builds and installs libshmem, shmem.h, shmem.pc and the CMake package (needs cargo-c:\n\
                         `cargo install cargo-c`). Default prefix: where this tool is installed.";

pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Options, String> {
    let mut o = Options {
        prefix: None,
        features: None,
        version: LIBRARY_VERSION.to_string(),
        path: None,
        profile: "release".to_string(),
        dry_run: false,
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
            "--release" => o.profile = "release".to_string(),
            "--dry-run" => o.dry_run = true,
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

/// `<prefix>/bin/lamellar-openshmem-install` -> `<prefix>`.
pub fn default_prefix(exe: &Path) -> Option<PathBuf> {
    exe.parent()?.parent().map(Path::to_path_buf)
}

/// The directory holding `Cargo.toml` of `lamellar-openshmem` `version` in the `cargo metadata` JSON of the scratch package.
pub fn find_source_dir(metadata: &str, version: &str) -> Option<PathBuf> {
    let needle = format!("lamellar-openshmem-{}/Cargo.toml\"", version.trim_start_matches('='));
    let end = metadata.find(&needle)? + needle.len() - "/Cargo.toml\"".len();
    let start = metadata[..end].rfind('"')? + 1;
    Some(PathBuf::from(&metadata[start..end]))
}

/// The arguments of `cargo cinstall` for these options.
pub fn cinstall_args(o: &Options, manifest: &Path, prefix: &Path, target_dir: &Path) -> Vec<String> {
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
    let out = cmd.output().map_err(|e| format!("cannot run {what}: {e}"))?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(format!("{what} failed:\n{}", String::from_utf8_lossy(&out.stderr)))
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
        Command::new(&cargo).args(["fetch", "--manifest-path"]).arg(&manifest),
        "cargo fetch",
    )?;
    let out = run(
        Command::new(&cargo)
            .args(["metadata", "--format-version", "1", "--manifest-path"])
            .arg(&manifest),
        "cargo metadata",
    )?;
    find_source_dir(&String::from_utf8_lossy(&out.stdout), version)
        .ok_or_else(|| format!("lamellar-openshmem {version} was not found in the resolved packages"))
}

pub fn main() -> i32 {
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

fn install(o: &Options) -> Result<(), String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    if Command::new(&cargo).args(["cinstall", "--help"]).output().map_or(false, |x| x.status.success()) == false {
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
    let work = env::temp_dir().join(format!("lamellar-openshmem-install-{}", std::process::id()));
    let result = (|| {
        let source = match &o.path {
            Some(p) => p.clone(),
            None if o.dry_run => PathBuf::from(format!("<lamellar-openshmem {} from crates.io>", o.version)),
            None => fetch_from_registry(&o.version, &work.join("scratch"))?,
        };
        let args = cinstall_args(o, &source.join("Cargo.toml"), &prefix, &work.join("target"));
        if o.dry_run {
            println!("{cargo} {}", args.join(" "));
            return Ok(());
        }
        eprintln!("lamellar-openshmem-install: {cargo} {}", args.join(" "));
        let status = Command::new(&cargo).args(&args).status().map_err(|e| e.to_string())?;
        if status.success() {
            eprintln!("lamellar-openshmem-install: installed libshmem under {}", prefix.display());
            Ok(())
        } else {
            Err(format!("cargo cinstall exited with {status}"))
        }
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

    #[test]
    fn parses_options_and_passes_the_rest_through() {
        let o = parse_args(s(&["--prefix", "/p", "--features", "ucx,shmem", "--dry-run", "--", "--locked"])).unwrap();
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
    fn default_prefix_is_two_levels_above_the_binary() {
        assert_eq!(default_prefix(Path::new("/opt/shmem/bin/lamellar-openshmem-install")), Some(PathBuf::from("/opt/shmem")));
    }

    #[test]
    fn finds_the_source_dir_in_metadata() {
        let json = r#"{"packages":[{"name":"x","manifest_path":"/a/b/Cargo.toml"},{"name":"lamellar-openshmem","manifest_path":"/h/.cargo/registry/src/idx/lamellar-openshmem-0.1.0/Cargo.toml"}]}"#;
        assert_eq!(
            find_source_dir(json, "0.1.0"),
            Some(PathBuf::from("/h/.cargo/registry/src/idx/lamellar-openshmem-0.1.0"))
        );
        assert_eq!(find_source_dir(json, "0.2.0"), None);
    }

    #[test]
    fn cinstall_command_line() {
        let o = parse_args(s(&["--features", "ucx", "--", "--locked"])).unwrap();
        let v = cinstall_args(&o, Path::new("/s/Cargo.toml"), Path::new("/p"), Path::new("/t"));
        assert_eq!(
            v,
            s(&["cinstall", "--release", "--manifest-path", "/s/Cargo.toml", "--prefix", "/p", "--target-dir", "/t", "--features", "ucx", "--locked"])
        );
    }
}
