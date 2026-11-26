extern crate bindgen;
#[cfg(feature = "vendored")]
extern crate pmi_mpich_src;

fn env_inner(name: &str) -> Option<String> {
    let var = std::env::var(name);
    println!("cargo::rerun-if-env-changed={name}");

    match var {
        Ok(v) => {
            println!("{} = {}", name, v);
            Some(v)
        }
        Err(_) => {
            println!("{name} unset");
            None
        }
    }
}

fn find_pmi_normal(out_path: &std::path::PathBuf) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::path::PathBuf;

    let lib_dir = env_inner("PMI_LIB_DIR").map(PathBuf::from);
    let include_dir = env_inner("PMI_INCLUDE_DIR").map(PathBuf::from);

    if let (Some(lib_dir), Some(include_dir)) = (lib_dir, include_dir) {
        // Do not reuse OUT_DIR/lib or include: a prior vendored build owns real
        // directories there. Keep external selection separate and refresh only
        // links that this path created, never the caller's installation.
        let external = out_path.join("external-pmi");
        std::fs::create_dir_all(&external).expect("create external PMI selection directory");
        for (name, target) in [("lib", &lib_dir), ("include", &include_dir)] {
            let link = external.join(name);
            match std::fs::symlink_metadata(&link) {
                Ok(metadata) => {
                    assert!(
                        metadata.file_type().is_symlink(),
                        "PMI selection path is not a symlink: {}",
                        link.display()
                    );
                    if std::fs::read_link(&link).expect("read PMI selection link") == *target {
                        continue;
                    }
                    std::fs::remove_file(&link).expect("remove stale PMI selection link");
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("inspect PMI selection link {}: {error}", link.display()),
            }
            std::os::unix::fs::symlink(target, &link).expect("link external PMI selection");
        }
        println!("cargo::metadata=root={}", external.display());
        return (external.join("lib"), external.join("include"));
    } else {
        panic!(
            "PMI_LIB_DIR and PMI_INCLUDE_DIR must be set to use a non-vendored PMI implementation"
        );
    }
}

fn find_pmi(out_path: &std::path::PathBuf) -> (std::path::PathBuf, std::path::PathBuf) {
    #[cfg(feature = "vendored")]
    {
        if env_inner("PMI_NO_VENDORED").map_or(true, |v| v == "0") {
            let artifacts = pmi_mpich_src::Build::new().build(pmi_mpich_src::Protocol::V1);
            return (
                artifacts.lib_dir().to_path_buf(),
                artifacts.include_dir().to_path_buf(),
            );
        }
    }
    find_pmi_normal(out_path)
}

fn main() {
    let out_path = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());

    println!("cargo::rerun-if-changed={}", "build.rs");

    let artifacts = find_pmi(&out_path);

    // Generate the rust bindings
    let bindings = bindgen::Builder::default()
        .wrap_unsafe_ops(true)
        .header(artifacts.1.join("pmi.h").to_str().unwrap())
        .clang_arg(format!("-I{}", artifacts.1.to_str().unwrap()))
        .generate()
        .expect("Unable to generate bindings");

    // Write them to the respective file
    bindings
        .write_to_file(out_path.join("bindings.rs"))
        .expect("Couldn't write bindings!");

    // Instruct cargo to rerun the build script if any of the relevant files change
    println!("cargo::rerun-if-changed=build.rs");

    // Link with the pmi to access its symbols.
    println!("cargo::rustc-link-lib=pmi");
    println!("cargo::rustc-link-search=native={}", artifacts.0.display());
    println!("cargo::rustc-link-arg=-Wl,-rpath,{}", artifacts.0.display());
}
