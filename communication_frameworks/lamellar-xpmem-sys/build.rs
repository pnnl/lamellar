use std::{env, path::PathBuf, process::Command};

/// Vendored XPMEM user-space library: a verbatim copy of `lib/libxpmem.c`, `include/xpmem.h` and
/// `include/xpmem_internal.h` from https://github.com/hjelmn/xpmem at commit 8ef21a81de33 (master, 2026-02-18; the
/// last tags, v2.6.2/v2.6.3, are from 2016). Only the user-space library is built; the kernel module is NOT.
/// The library is a single C file, and upstream's configure insists on kernel sources (AC_PATH_KERNEL_SOURCE), so
/// unlike lamellar-ucx-sys this crate compiles it directly with `cc` instead of running autotools.
const XPMEM_COMMIT: &str = "8ef21a81de33397352c9d8973b0d3102c84c139a";

/// Where the headers and library come from.
enum Source {
    Vendored,
    /// `include` directory (may be empty if the header is on the default path) and `lib` directory.
    System {
        include: Option<PathBuf>,
        lib: Option<PathBuf>,
    },
}

fn find_system() -> Source {
    println!("cargo:rerun-if-env-changed=XPMEM_DIR");
    if let Some(dir) = env::var_os("XPMEM_DIR").map(PathBuf::from) {
        let lib = ["lib", "lib64"]
            .iter()
            .map(|l| dir.join(l))
            .find(|l| l.join("libxpmem.so").exists() || l.join("libxpmem.a").exists())
            .unwrap_or_else(|| dir.join("lib"));
        return Source::System {
            include: Some(dir.join("include")),
            lib: Some(lib),
        };
    }
    // pkg-config (the upstream .pc file is named cray-xpmem; some distros ship xpmem.pc)
    for name in ["cray-xpmem", "xpmem"] {
        let query = |flag: &str| {
            Command::new("pkg-config")
                .args([flag, name])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        };
        if let (Some(cflags), Some(libs)) = (query("--cflags"), query("--libs-only-L")) {
            let strip = |s: &str, p: &str| {
                s.split_whitespace()
                    .find_map(|w| w.strip_prefix(p).map(PathBuf::from))
            };
            return Source::System {
                include: strip(&cflags, "-I"),
                lib: strip(&libs, "-L"),
            };
        }
    }
    Source::System {
        include: None,
        lib: None,
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-env-changed=XPMEM_DIR");
    let out_path = PathBuf::from(env::var("OUT_DIR").unwrap());

    let source = if cfg!(feature = "system") || env::var_os("XPMEM_DIR").is_some() {
        find_system()
    } else {
        Source::Vendored
    };

    let mut clang_args = Vec::new();
    match &source {
        Source::Vendored => {
            println!(
                "cargo:warning=building vendored XPMEM user-space library (hjelmn/xpmem {})",
                &XPMEM_COMMIT[..12]
            );
            for f in [
                "xpmem/lib/libxpmem.c",
                "xpmem/include/xpmem.h",
                "xpmem/include/xpmem_internal.h",
            ] {
                println!("cargo:rerun-if-changed={f}");
            }
            cc::Build::new()
                .file("xpmem/lib/libxpmem.c")
                .include("xpmem/include")
                // internal helpers renamed: libfabric (rofisys) also defines a global `xpmem_init`
                .define("xpmem_init", "lamellar_xpmem_init")
                .define("xpmem_ioctl", "lamellar_xpmem_ioctl")
                .pic(true)
                .warnings(false)
                .compile("xpmem");
            clang_args.push("-Ixpmem/include".to_string());
            println!("cargo:root={}", out_path.display());
            println!(
                "cargo:include={}",
                std::fs::canonicalize("xpmem/include").unwrap().display()
            );
        }
        Source::System { include, lib } => {
            if let Some(inc) = include {
                clang_args.push(format!("-I{}", inc.display()));
                println!("cargo:include={}", inc.display());
            }
            if let Some(lib) = lib {
                println!("cargo:rustc-link-search=native={}", lib.display());
                println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib.display());
                println!("cargo:root={}", lib.parent().unwrap_or(lib).display());
            }
            println!("cargo:rustc-link-lib=dylib=xpmem");
        }
    }

    let bindings = bindgen::Builder::default()
        .header("wrapper.h")
        .clang_args(clang_args)
        .allowlist_function("xpmem_.*")
        .allowlist_type("xpmem_.*")
        .allowlist_var("XPMEM_.*")
        .generate()
        .expect("Unable to generate bindings for XPMEM (is xpmem.h reachable? set XPMEM_DIR for a system install)");
    bindings
        .write_to_file(out_path.join("bindings.rs"))
        .expect("Couldn't write bindings!");
}
