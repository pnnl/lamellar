use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Dependency {
    pub(crate) prefix: PathBuf,
    pub(crate) library_dir: PathBuf,
    pub(crate) kind: &'static str,
}

/// Match native-prefix lookup, preferring a shared library when both exist.
pub(crate) fn dependency(prefix: &Path, stem: &str) -> Dependency {
    let static_name = format!("lib{stem}.a");
    let shared_name = format!("lib{stem}.so");
    let lib = prefix.join("lib");
    let lib64 = prefix.join("lib64");
    let has_library =
        |path: &Path| path.join(&static_name).exists() || path.join(&shared_name).exists();
    let library_dir = if !has_library(&lib) && has_library(&lib64) {
        lib64
    } else {
        lib
    };
    let kind =
        if library_dir.join(&static_name).exists() && !library_dir.join(&shared_name).exists() {
            "static"
        } else {
            "dylib"
        };
    Dependency {
        prefix: prefix.to_path_buf(),
        library_dir,
        kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "pmix-build-support-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn library(&self, dir: &str, name: &str) {
            std::fs::create_dir_all(self.0.join(dir)).unwrap();
            std::fs::write(self.0.join(dir).join(name), []).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn static_only_prefix_selects_static() {
        let fixture = Fixture::new();
        fixture.library("lib", "libevent_core.a");
        let selected = dependency(&fixture.0, "event_core");
        assert_eq!(selected.kind, "static");
        assert_eq!(selected.library_dir, fixture.0.join("lib"));
    }

    #[test]
    fn shared_wins_when_both_exist() {
        let fixture = Fixture::new();
        fixture.library("lib", "libhwloc.a");
        fixture.library("lib", "libhwloc.so");
        assert_eq!(dependency(&fixture.0, "hwloc").kind, "dylib");
    }

    #[test]
    fn lib64_is_used_when_lib_has_no_matching_library() {
        let fixture = Fixture::new();
        fixture.library("lib", "libunrelated.a");
        fixture.library("lib64", "libhwloc.a");
        let selected = dependency(&fixture.0, "hwloc");
        assert_eq!(selected.library_dir, fixture.0.join("lib64"));
        assert_eq!(selected.kind, "static");
    }

    #[test]
    fn absent_static_archive_uses_dynamic_linker_lookup() {
        let fixture = Fixture::new();
        assert_eq!(dependency(&fixture.0, "event_core").kind, "dylib");
    }
}
