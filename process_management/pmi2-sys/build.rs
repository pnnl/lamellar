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

fn find_pmi2_normal(out_path: &std::path::PathBuf) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::path::PathBuf;

    let lib_dir = env_inner("PMI2_LIB_DIR").map(PathBuf::from);
    let include_dir = env_inner("PMI2_INCLUDE_DIR").map(PathBuf::from);

    if let (Some(lib_dir), Some(include_dir)) = (lib_dir, include_dir) {
        // A previous vendored build owns OUT_DIR/lib and include as real
        // directories. External selection must not silently keep those files.
        let external = out_path.join("external-pmi");
        std::fs::create_dir_all(&external).expect("create external PMI2 selection directory");
        for (name, target) in [("lib", &lib_dir), ("include", &include_dir)] {
            let link = external.join(name);
            match std::fs::symlink_metadata(&link) {
                Ok(metadata) => {
                    assert!(
                        metadata.file_type().is_symlink(),
                        "PMI2 selection path is not a symlink: {}",
                        link.display()
                    );
                    if std::fs::read_link(&link).expect("read PMI2 selection link") == *target {
                        continue;
                    }
                    std::fs::remove_file(&link).expect("remove stale PMI2 selection link");
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("inspect PMI2 selection link {}: {error}", link.display()),
            }
            std::os::unix::fs::symlink(target, &link).expect("link external PMI2 selection");
        }
        println!("cargo::metadata=root={}", external.display());
        return (external.join("lib"), external.join("include"));
    } else {
        panic!(
            "PMI2_LIB_DIR and PMI2_INCLUDE_DIR must be set to use a non-vendored PMI implementation"
        );
    }
}

fn find_pmi2(out_path: &std::path::PathBuf) -> (std::path::PathBuf, std::path::PathBuf) {
    #[cfg(feature = "vendored")]
    {
        if env_inner("PMI2_NO_VENDORED").map_or(true, |v| v == "0") {
            let artifacts = pmi_mpich_src::Build::new().build(pmi_mpich_src::Protocol::V2);
            return (
                artifacts.lib_dir().to_path_buf(),
                artifacts.include_dir().to_path_buf(),
            );
        }
    }
    find_pmi2_normal(&out_path)
}

fn main() {
    let out_path = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());

    println!("cargo::rerun-if-changed={}", "build.rs");

    let artifacts = find_pmi2(&out_path);

    // Generate the rust bindings
    let bindings = bindgen::Builder::default()
        .wrap_unsafe_ops(true)
        .header(artifacts.1.join("pmi2.h").to_str().unwrap())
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
    println!("cargo::rustc-link-lib=pmi2");
    println!("cargo::rustc-link-search=native={}", artifacts.0.display());
    println!("cargo::rustc-link-arg=-Wl,-rpath,{}", artifacts.0.display());
}
