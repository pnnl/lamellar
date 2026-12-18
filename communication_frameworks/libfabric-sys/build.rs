extern crate libfabric_src;

fn main() {
    let out_path = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());

    let artifacts = libfabric_src::Build::new().build();

    // tested: the vendored libfabric 1.22, and 2.3 through 2.8 (items that differ between releases are probed below)
    check_api_version(
        "libfabric",
        &artifacts.include_dir().join("rdma/fabric.h"),
        "FI_MAJOR_VERSION",
        "FI_MINOR_VERSION",
        "1.22 and 2.3 to 2.8",
        |major, minor| (major == 1 && minor == 22) || (major == 2 && (3..=8).contains(&minor)),
    );

    // Generate the rust bindings
    let mut builder = bindgen::Builder::default().wrap_unsafe_ops(true);
    for func in [
        "memcpy", "memmove", "memset", "memcmp", "bcmp", "strlen", "malloc", "realloc", "calloc",
        "free",
    ] {
        builder = builder.blocklist_function(func);
    }
    let bindings = builder
        // .clang_arg(format!("-I{}", ofi_include_path.to_str().unwrap()))
        // .header(out_path.to_str().unwrap().to_owned() + "/fabric_sys.h")
        // .blocklist_function("qgcvt")
        // .blocklist_function("qgcvt_r")
        // .blocklist_function("qfcvt")
        // .blocklist_function("qfcvt_r")
        // .blocklist_function("qecvt")
        // .blocklist_function("qecvt_r")
        // .blocklist_function("strtold")
        .header(artifacts.generated_header().to_str().unwrap())
        .clang_arg(format!("-I{}", artifacts.include_dir().to_str().unwrap()))
        .generate()
        .expect("Unable to generate bindings");

    // Write them to the respective file
    bindings
        .write_to_file(out_path.join("bindings.rs"))
        .expect("Couldn't write bindings!");

    emit_api_cfgs(&out_path.join("bindings.rs"));

    // // Link with the libfabric and libinlined libraries to access their symbols.
    // println!("cargo::rustc-link-search={}", ofi_lib_path.display());
    // println!("cargo::rustc-link-search={}", out_path.display());

    // println!("cargo::rustc-link-lib=fabric");
    println!("cargo::rerun-if-changed={}", "build.rs");
    // Exposed to dependents as DEP_OFI_MAJOR (this crate has `links = "ofi"`), so lamellar-libfabric can gate on API changes.
    let fabric_h = artifacts.include_dir().join("rdma/fabric.h");
    if let Some(major) = header_define(&fabric_h, "FI_MAJOR_VERSION") {
        println!("cargo::metadata=major={}", major);
        // The full version of the libfabric that was bound (DEP_OFI_VERSION), for the bundled ROFI build, whose configure
        // would otherwise ask pkg-config and read whichever libfabric that finds instead of this one.
        if let (Some(minor), Some(revision)) = (
            header_define(&fabric_h, "FI_MINOR_VERSION"),
            header_define(&fabric_h, "FI_REVISION_VERSION"),
        ) {
            println!("cargo::metadata=version={}.{}.{}", major, minor, revision);
        }
    }
    println!(
        "cargo::metadata=root={}",
        artifacts
            .lib_dir()
            .parent()
            .unwrap_or(artifacts.lib_dir())
            .display()
    );
    // The directory holding libfabric (lib or lib64) and whether it is linked shared; rofi-sys links the same way.
    println!("cargo::metadata=lib_dir={}", artifacts.lib_dir().display());
    println!(
        "cargo::metadata=shared={}",
        if artifacts.shared() { 1 } else { 0 }
    );
    println!("cargo::rustc-link-search={}", artifacts.lib_dir().display());
    if artifacts.shared() {
        println!("cargo::rustc-link-lib=dylib=fabric");
    } else {
        println!("cargo::rustc-link-lib=static=fabric");
    }
    // The libraries libfabric itself uses. A static libfabric.a records no dependencies, so its providers' libraries
    // (rdma-core's librdmacm and libibverbs for verbs) and its helpers (libatomic, libnuma, libuuid) have to be named
    // at the final link. A shared libfabric.so carries them as its own NEEDED entries, so naming them again only makes
    // the link fail on a host that lacks one of them: a Slingshot system libfabric with the CXI provider and no
    // rdma-core has no libibverbs.so or librdmacm.so to link against. They are therefore named for a static link only,
    // in the same order as before so the static link is unchanged. rt, pthread and dl stay on every link: libfabric.a
    // calls shm_open, dlopen and the pthread API, and every glibc host provides them (Rust's std links them too).
    let static_only = !artifacts.shared();
    println!("cargo::rustc-link-lib=rt");
    if static_only {
        println!("cargo::rustc-link-lib=rdmacm");
        println!("cargo::rustc-link-lib=ibverbs");
        println!("cargo::rustc-link-lib=atomic");
    }
    println!("cargo::rustc-link-lib=pthread");
    println!("cargo::rustc-link-lib=dl");
    if static_only {
        println!("cargo::rustc-link-lib=numa");
        println!("cargo::rustc-link-lib=uuid");
    }
    // Which providers configure builds depends on the build host's development files: with libnl3 (usnic), the EFA
    // headers (efa) or the Omni-Path ones (psm3, opx), libfabric.a also needs libnl-3, libefa, ... The installed
    // libfabric.pc lists every library the providers that were built use (Libs.private), so a static link names those
    // too, after the fixed list above. They are also exported as DEP_OFI_STATIC_LIBS for rofisys's configure probe,
    // which links libfabric.a itself. Nothing changes for a shared libfabric.so.
    let mut static_libs = String::new();
    if static_only {
        println!(
            "cargo::rerun-if-changed={}",
            artifacts.lib_dir().join("pkgconfig/libfabric.pc").display()
        );
        let named = [
            "rt", "rdmacm", "ibverbs", "atomic", "pthread", "dl", "numa", "uuid",
        ];
        for flag in pkg_config_private_libs(&artifacts.lib_dir().join("pkgconfig/libfabric.pc")) {
            if let Some(lib) = flag.strip_prefix("-l") {
                if !named.contains(&lib) {
                    println!("cargo::rustc-link-lib={lib}");
                }
            } else if let Some(dir) = flag.strip_prefix("-L") {
                println!("cargo::rustc-link-search=native={dir}");
            }
            if !static_libs.is_empty() {
                static_libs.push(' ');
            }
            static_libs.push_str(&flag);
        }
    }
    println!("cargo::metadata=static_libs={static_libs}");
}

/// The `-l` and `-L` flags of the `Libs.private` line of a libfabric.pc (none if it is missing). Read directly rather
/// than through pkg-config, which may not be installed and could find a different libfabric.
fn pkg_config_private_libs(pc: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(pc) else {
        return Vec::new();
    };
    let mut flags: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("Libs.private:") {
            for flag in rest.split_whitespace() {
                let keep = (flag.starts_with("-l") || flag.starts_with("-L"))
                    && flag.len() > 2
                    && !flag.contains('$')
                    && flag != "-lfabric";
                if keep && !flags.iter().any(|f| f == flag) {
                    flags.push(flag.to_string());
                }
            }
        }
    }
    flags
}

// libfabric's C API differs between releases: structs gain or lose fields (`xpu_ctx`, `max_group_id`, ...), fields move
// into anonymous unions (`data_progress`), and constants are removed (`FI_REG_MR`, `FI_MR_BASIC`, ...). The C ecosystem
// handles that with #ifdefs, and the Rust equivalent is a cfg per item, decided by looking at what bindgen actually
// generated rather than at the version number (2.3 and 2.7, for example, disagree about `xpu_ctx`).
//
// Exposed to dependents (this crate has `links = "ofi"`) as DEP_OFI_API_CFGS (the names that hold) and
// DEP_OFI_ALL_API_CFGS (every name that can be reported, for check-cfg); lamellar-libfabric's build script turns them
// into `cfg(...)`.
const STRUCT_FIELD_CFGS: &[(&str, &str, &str)] = &[
    // (cfg, struct, field): holds when the struct has the field directly
    ("ofi_ep_xpu_ctx", "fi_ep_attr", "xpu_ctx"),
    ("ofi_cq_xpu_ctx", "fi_cq_attr", "xpu_ctx"),
    ("ofi_cntr_xpu_ctx", "fi_cntr_attr", "xpu_ctx"),
    // 2.8: the work-request API's per-endpoint limits
    ("ofi_ep_max_wr_size", "fi_ep_attr", "max_tx_wr_size"),
    ("ofi_domain_max_group_id", "fi_domain_attr", "max_group_id"),
    (
        "ofi_domain_max_cntr_value",
        "fi_domain_attr",
        "max_cntr_value",
    ),
    (
        "ofi_domain_max_err_cntr_value",
        "fi_domain_attr",
        "max_err_cntr_value",
    ),
    (
        "ofi_domain_max_xpu_ctx_cnt",
        "fi_domain_attr",
        "max_xpu_ctx_cnt",
    ),
    // 1.x: a plain field; 2.x: inside an anonymous union (`__bindgen_anon_1.data_progress`)
    (
        "ofi_domain_data_progress_flat",
        "fi_domain_attr",
        "data_progress",
    ),
];
const CONST_CFGS: &[(&str, &str)] = &[
    // (cfg, constant): holds when bindgen generated the constant
    ("ofi_const_fi_reg_mr", "FI_REG_MR"),
    ("ofi_const_fi_local_mr", "FI_LOCAL_MR"),
    ("ofi_const_fi_buffered_recv", "FI_BUFFERED_RECV"),
    ("ofi_const_fi_order_strict", "FI_ORDER_STRICT"),
    ("ofi_const_fi_order_data", "FI_ORDER_DATA"),
    ("ofi_const_fi_mr_unspec", "fi_mr_mode_FI_MR_UNSPEC"),
    ("ofi_const_fi_mr_basic", "fi_mr_mode_FI_MR_BASIC"),
    ("ofi_const_fi_mr_scalable", "fi_mr_mode_FI_MR_SCALABLE"),
    ("ofi_const_fi_datatype_last", "fi_datatype_FI_DATATYPE_LAST"),
];

// The body of `pub struct <name> { ... }` in bindgen output, if present. `squashed` is the bindings with every
// whitespace character removed: bindgen formats its output with rustfmt when that is installed and otherwise leaves raw
// tokens (`pub max_group_id : u32 ,`), and the build machine may be either, so nothing here may depend on layout.
fn struct_body<'a>(squashed: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("pubstruct{}{{", name);
    let start = squashed.find(&open)? + open.len();
    let mut depth = 1usize;
    for (i, c) in squashed[start..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&squashed[start..start + i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn emit_api_cfgs(bindings_path: &std::path::Path) {
    let bindings =
        std::fs::read_to_string(bindings_path).expect("Couldn't read the generated bindings");
    let squashed: String = bindings.chars().filter(|c| !c.is_whitespace()).collect();
    // If the structs and constants cannot be found at all, the layout of the bindings is not what this parser expects;
    // stop here instead of reporting every optional item as absent (which would silently turn flags into 0).
    assert!(
        struct_body(&squashed, "fi_info").is_some()
            && squashed.contains("pubconstFI_MAJOR_VERSION:"),
        "could not parse the generated libfabric bindings at {} to detect optional items",
        bindings_path.display()
    );
    let mut all = Vec::new();
    let mut present = Vec::new();
    for (cfg, struct_name, field) in STRUCT_FIELD_CFGS {
        all.push(*cfg);
        match struct_body(&squashed, struct_name) {
            Some(body) => {
                if body.contains(&format!("pub{}:", field)) {
                    present.push(*cfg);
                }
            }
            None => println!(
                "cargo::warning=struct {} not found in the generated bindings; treating {} as absent",
                struct_name, cfg
            ),
        }
    }
    for (cfg, constant) in CONST_CFGS {
        all.push(*cfg);
        if squashed.contains(&format!("pubconst{}:", constant)) {
            present.push(*cfg);
        }
    }
    println!("cargo::metadata=api_cfgs={}", present.join(","));
    println!("cargo::metadata=all_api_cfgs={}", all.join(","));
    // the same cfgs for this crate's own code (src/compat.rs)
    for cfg in &all {
        println!("cargo::rustc-check-cfg=cfg({})", cfg);
    }
    for cfg in &present {
        println!("cargo::rustc-cfg={}", cfg);
    }
}

// Reads `#define <name> <n>` from `header`, or None if the header or macro cannot be read.
fn header_define(header: &std::path::Path, name: &str) -> Option<u32> {
    let text = std::fs::read_to_string(header).ok()?;
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if words.next()? != "#define" || words.next()? != name {
            return None;
        }
        words.next()?.parse().ok()
    })
}

// Warns, and never fails, when the library whose headers are about to be bound is outside the versions this crate was
// tested with: bindgen names anonymous C unions and structs by position (`..__bindgen_ty_N`), so a different release can
// move the names the Rust code uses and the build then fails far from here, in the code that uses the bindings. The same
// function is in lamellar-ucc-sys, lamellar-ucx-sys and libfabric-sys (their build scripts are standalone).
// Reads `#define <major_name> <n>` and `#define <minor_name> <n>` from `header`; a header or macro that cannot be read
// is skipped without a word.
fn check_api_version(
    library: &str,
    header: &std::path::Path,
    major_name: &str,
    minor_name: &str,
    tested: &str,
    in_range: impl Fn(u32, u32) -> bool,
) {
    // A header generated inside OUT_DIR by this very build script must not be tracked: its modification time is later than the
    // start of the run, so cargo would consider the script out of date on every build and rebuild the vendored library each time.
    // (The library's own source files are tracked individually.)
    let generated = std::env::var_os("OUT_DIR").map_or(false, |out| header.starts_with(out));
    if !generated {
        println!("cargo::rerun-if-changed={}", header.display());
    }
    let text = match std::fs::read_to_string(header) {
        Ok(text) => text,
        Err(_) => return,
    };
    let define = |name: &str| -> Option<u32> {
        text.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            if words.next()? != "#define" || words.next()? != name {
                return None;
            }
            words.next()?.parse().ok()
        })
    };
    if let (Some(major), Some(minor)) = (define(major_name), define(minor_name)) {
        if !in_range(major, minor) {
            println!(
                "cargo::warning={} {}.{} ({}) is outside the versions {} was tested with ({}); if the build fails on a name \
                 like `..__bindgen_ty_N` the bindings do not match this version",
                library,
                major,
                minor,
                header.display(),
                std::env::var("CARGO_PKG_NAME").unwrap_or_default(),
                tested
            );
        }
    }
}
