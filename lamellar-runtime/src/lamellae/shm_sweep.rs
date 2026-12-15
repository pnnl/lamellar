//! Start-up sweep of stale Lamellar names in `/dev/shm`.
//!
//! The shared-memory lamellae remove every name they create in `/dev/shm` as soon as every PE that needs it has mapped
//! it, so a job that is killed later leaves nothing behind. A job that dies while it is setting up (or a build that
//! predates the early removal) can still leave names, and nothing else ever removes them: `/dev/shm` is RAM-backed and
//! shared by everybody on the node. So each process, once, before its lamellae create anything, removes the stale
//! `lamellar_*` names it can prove are dead (`LAMELLAR_SHM_SWEEP=0` turns this off). Proof means:
//!
//! * the name belongs to this process's effective uid (a regular file whose `st_uid` is ours), starts with `lamellar_`
//!   and was not modified in the last [`MIN_AGE`] (only defence in depth: the proofs below do not rely on it);
//! * a memfd side file (`lamellar_*.memfd`, and the `.memfd.tmp` it is written as) holds `<pid> <fd>` of the PE that
//!   published it, on this node (`/dev/shm` is node-local): it is stale when `kill(pid, 0)` fails with `ESRCH`. A pid
//!   that exists, ours or another user's (`EPERM`), keeps it;
//! * any other name is a posix segment. Its name cannot carry the owner's pid, because the attaching PEs derive the name
//!   on their own, so the proof is that no process holds it: none of this uid's processes has it open (`/proc/<pid>/fd`)
//!   or mapped (`/proc/<pid>/maps`). Every Lamellar segment is held from the moment it is created (`shm_open` with
//!   `O_CREAT` returns the descriptor, which the creator keeps until it has mapped the segment), so a name that is in
//!   the listing taken BEFORE the process scan and is held by nobody during the scan is garbage. Other users' processes
//!   cannot open our segments (mode 0600), so they are not looked at. Processes of this uid that the kernel does not let
//!   us inspect (`EACCES`: non-dumpable ones, such as the session's `sshd` and `(sd-pam)`, which run on every login and
//!   compute node) are taken not to hold any: a Lamellar PE is an ordinary dumpable process. A Lamellar binary that is
//!   setuid/setgid, has file capabilities or turns `PR_SET_DUMPABLE` off is outside that assumption; so is a node whose
//!   `/dev/shm` is shared with processes in another pid namespace (containers). Turn the sweep off there. Any other
//!   failure to inspect a process makes the sweep leave every posix name alone.
//!
//! Two jobs that start at once on one node are safe: a sweeping job removes only names that are provably dead, and the
//! other job's names are held by their creators throughout. Two sweeps at once just race to remove the same names.
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tracing::debug;

const SHM_DIR: &str = "/dev/shm";
const PREFIX: &str = "lamellar_";
/// Names modified more recently than this are left alone.
pub(crate) const MIN_AGE: Duration = Duration::from_secs(30);

/// `LAMELLAR_SHM_SWEEP`: on unless set to an off value (`0`, `false`, `off`, `no`); a value that is not a boolean panics,
/// like every other boolean variable.
fn sweep_enabled() -> bool {
    match std::env::var("LAMELLAR_SHM_SWEEP") {
        Ok(v) if v.trim().is_empty() => true,
        Ok(v) => crate::env_var::parse_flag(&v).unwrap_or_else(|| {
            panic!("LAMELLAR_SHM_SWEEP must be one of 1/true/on/yes or 0/false/off/no, got {v:?}")
        }),
        Err(_) => true,
    }
}

/// Remove this uid's stale `lamellar_*` names from `/dev/shm` (see the module docs). Runs once per process; cheap when
/// there is nothing to remove (one directory listing).
pub(crate) fn sweep_stale_segments() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if !sweep_enabled() {
            return;
        }
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        let start = std::time::Instant::now();
        let removed = sweep_dir(Path::new(SHM_DIR), uid, MIN_AGE);
        debug!(
            target: "shmem",
            "lamellar: removed {} stale names from {SHM_DIR} in {:?}",
            removed.len(),
            start.elapsed()
        );
    });
}

/// What a name in the directory is, for the sweep.
#[derive(Debug, PartialEq, Eq)]
enum Entry {
    /// a memfd side file
    SideFile,
    /// a posix segment (any other `lamellar_*` regular file)
    Segment,
}

/// Whether the sweep looks at `name` at all: ours, a regular file, the prefix, old enough.
fn classify(name: &str, meta: &std::fs::Metadata, uid: u32, min_age: Duration) -> Option<Entry> {
    if !name.starts_with(PREFIX) || !meta.file_type().is_file() || meta.uid() != uid {
        return None;
    }
    let modified = meta.modified().ok()?;
    if modified.elapsed().map_or(true, |age| age < min_age) {
        return None;
    }
    if name.ends_with(".memfd") || name.ends_with(".memfd.tmp") {
        Some(Entry::SideFile)
    } else {
        Some(Entry::Segment)
    }
}

/// The publisher's pid from a side file's `<pid> <fd>` content.
fn side_file_pid(content: &str) -> Option<i32> {
    let mut it = content.split_whitespace();
    let pid = it.next()?.parse::<i32>().ok()?;
    it.next()?.parse::<i32>().ok()?;
    (pid > 0).then_some(pid)
}

/// True only when there is no process `pid` on this node (`kill(pid, 0)` fails with `ESRCH`).
fn pid_is_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that `pid` exists and may be signalled; nothing is delivered.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Remove `path` only if it is still the object identified by `ino` (a name that was replaced since it was examined is
/// left alone). Errors (somebody else removed it first) are ignored.
fn remove_if_same(path: &Path, ino: u64) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.ino() == ino => std::fs::remove_file(path).is_ok(),
        _ => false,
    }
}

/// The real, effective, saved and filesystem uids from `/proc/<pid>/status`.
fn status_uids(status: &str) -> Option<Vec<u32>> {
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    Some(
        line["Uid:".len()..]
            .split_whitespace()
            .filter_map(|v| v.parse().ok())
            .collect(),
    )
}

/// The inodes among `wanted` (all on the filesystem `dev` of `dir`) that some process of `uid` has open or mapped.
/// Processes we may not inspect (`EACCES`, non-dumpable) are skipped (see the module docs); `None` when a process of `uid`
/// could not be inspected for any other reason, so nothing can be proven unheld.
fn held_inodes(dir: &Path, dev: u64, wanted: &HashSet<u64>, uid: u32) -> Option<HashSet<u64>> {
    let mut held = HashSet::new();
    let map_prefix = format!("{}/", dir.display());
    let procs = std::fs::read_dir("/proc").ok()?;
    for p in procs.flatten() {
        let name = p.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        let base = Path::new("/proc").join(pid);
        let status = match std::fs::read_to_string(base.join("status")) {
            Ok(s) => s,
            Err(_) => continue, // gone (its holds went with it)
        };
        let uids = status_uids(&status)?;
        if !uids.contains(&uid) {
            continue;
        }
        // descriptors first, then mappings: a creator maps before it closes, so a hold cannot slip between the two reads
        match std::fs::read_dir(base.join("fd")) {
            Ok(fds) => {
                for fd in fds.flatten() {
                    if let Ok(m) = std::fs::metadata(fd.path())
                        && m.dev() == dev
                        && wanted.contains(&m.ino())
                    {
                        held.insert(m.ino());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(_) => return None,
        }
        match std::fs::read_to_string(base.join("maps")) {
            Ok(maps) => {
                for line in maps.lines() {
                    // address perms offset dev inode path
                    let mut f = line.split_whitespace();
                    let (Some(ino), Some(path)) = (f.nth(4), f.next()) else {
                        continue;
                    };
                    if path.starts_with(&map_prefix)
                        && let Ok(ino) = ino.parse::<u64>()
                        && wanted.contains(&ino)
                    {
                        held.insert(ino);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(_) => return None,
        }
    }
    Some(held)
}

/// The sweep over `dir` for `uid`, returning the names removed.
fn sweep_dir(dir: &Path, uid: u32, min_age: Duration) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(dir_meta) = std::fs::metadata(dir) else {
        return removed;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return removed;
    };
    // SAFETY: `getpid` takes no arguments and cannot fail.
    let me = unsafe { libc::getpid() };
    let mut segments = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        match classify(name, &meta, uid, min_age) {
            Some(Entry::SideFile) => {
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                if let Some(pid) = side_file_pid(&content)
                    && pid != me
                    && pid_is_gone(pid)
                    && remove_if_same(&path, meta.ino())
                {
                    removed.push(path);
                }
            }
            Some(Entry::Segment) => segments.push((path, meta.ino())),
            None => {}
        }
    }
    if segments.is_empty() {
        return removed;
    }
    // the listing above was taken before the process scan, which is what makes "nobody holds it" a proof
    let wanted: HashSet<u64> = segments.iter().map(|(_, ino)| *ino).collect();
    let Some(held) = held_inodes(dir, dir_meta.dev(), &wanted, uid) else {
        return removed;
    };
    for (path, ino) in segments {
        if !held.contains(&ino) && remove_if_same(&path, ino) {
            removed.push(path);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    //! The sweep's decisions, on a private temporary directory (never `/dev/shm`). The holder scan is the real one, over
    //! `/proc`, keyed by the directory's path.
    use super::*;
    use std::time::SystemTime;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let p = std::env::temp_dir()
                .join(format!("lamellar_sweep_test_{tag}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
        fn file(&self, name: &str, content: &str, age_secs: u64) -> PathBuf {
            let p = self.0.join(name);
            std::fs::write(&p, content).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
                .unwrap();
            p
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn uid() -> u32 {
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// The pid of a child that has been reaped: no such process (reuse within the test is vanishingly unlikely).
    fn dead_pid() -> i32 {
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id() as i32;
        c.wait().unwrap();
        pid
    }

    #[test]
    fn side_files_of_dead_publishers_are_removed_live_ones_kept() {
        let d = TempDir::new("side");
        let dead = d.file(
            "lamellar_1_64_3_pe0.memfd",
            &format!("{} 7\n", dead_pid()),
            3600,
        );
        let dead_tmp = d.file(
            "lamellar_1_64_4_pe0.memfd.tmp",
            &format!("{} 7\n", dead_pid()),
            3600,
        );
        // pid 1 exists (kill gives EPERM or 0): kept
        let live = d.file("lamellar_1_64_3_pe1.memfd", "1 7\n", 3600);
        let mine = d.file(
            "lamellar_1_64_3_pe2.memfd",
            &format!("{} 7\n", std::process::id()),
            3600,
        );
        let garbled = d.file("lamellar_1_64_3_pe3.memfd.tmp", "", 3600);
        let young = d.file(
            "lamellar_1_64_5_pe0.memfd",
            &format!("{} 7\n", dead_pid()),
            0,
        );
        let removed = sweep_dir(&d.0, uid(), MIN_AGE);
        assert!(!dead.exists() && !dead_tmp.exists(), "{removed:?}");
        assert!(live.exists() && mine.exists() && garbled.exists() && young.exists());
        assert_eq!(removed.len(), 2);
    }

    #[test]
    fn segments_are_removed_only_when_nobody_holds_them() {
        let d = TempDir::new("seg");
        let stale = d.file("lamellar_9_4096_alloc", "x", 3600);
        let open = d.file("lamellar_9_4096_1", "x", 3600);
        let mapped = d.file("lamellar_9_4096_2", "x", 3600);
        let other = d.file("not_lamellar_9", "x", 3600);
        let fd_holder = std::fs::File::open(&open).unwrap();
        let f = std::fs::File::open(&mapped).unwrap();
        // SAFETY: a fresh shared read-only mapping of the 1-byte file at a kernel-chosen address; checked below.
        let m = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                1,
                libc::PROT_READ,
                libc::MAP_SHARED,
                std::os::unix::io::AsRawFd::as_raw_fd(&f),
                0,
            )
        };
        assert_ne!(m, libc::MAP_FAILED);
        drop(f); // held by the mapping only
        let removed = sweep_dir(&d.0, uid(), MIN_AGE);
        // SAFETY: the mapping made above, not used again.
        unsafe { libc::munmap(m, 1) };
        drop(fd_holder);
        assert_eq!(removed, vec![stale.clone()]);
        assert!(!stale.exists() && open.exists() && mapped.exists() && other.exists());
    }

    #[test]
    fn another_users_names_are_never_touched() {
        let d = TempDir::new("uid");
        let a = d.file("lamellar_9_4096_alloc", "x", 3600);
        let b = d.file(
            "lamellar_9_64_3_pe0.memfd",
            &format!("{} 7\n", dead_pid()),
            3600,
        );
        let removed = sweep_dir(&d.0, uid().wrapping_add(1), MIN_AGE);
        assert!(removed.is_empty() && a.exists() && b.exists());
    }

    /// A creator that keeps making names the way the backends do (create, map, close the descriptor) while sweeps with no
    /// age guard run back to back: none of its live names may go.
    #[test]
    fn a_concurrent_creator_never_loses_a_live_name() {
        let d = TempDir::new("race");
        let dir = d.0.clone();
        let creator = std::thread::spawn(move || {
            let mut live = Vec::new();
            for i in 0..300 {
                let p = dir.join(format!("lamellar_7_4096_{i}"));
                let f = std::fs::File::options()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&p)
                    .unwrap();
                f.set_len(4096).unwrap();
                // SAFETY: a fresh shared mapping of the 4096-byte file at a kernel-chosen address; checked below.
                let m = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        4096,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        std::os::unix::io::AsRawFd::as_raw_fd(&f),
                        0,
                    )
                };
                assert_ne!(m, libc::MAP_FAILED);
                drop(f);
                live.push((p, m));
            }
            let lost = live.iter().filter(|(p, _)| !p.exists()).count();
            for (_, m) in live {
                // SAFETY: a mapping made above, not used again.
                unsafe { libc::munmap(m, 4096) };
            }
            lost
        });
        let mut sweeps = 0;
        while !creator.is_finished() {
            sweep_dir(&d.0, uid(), Duration::ZERO);
            sweeps += 1;
        }
        assert_eq!(
            creator.join().unwrap(),
            0,
            "live names removed ({sweeps} sweeps)"
        );
    }

    #[test]
    fn parsing() {
        assert_eq!(side_file_pid("123 7\n"), Some(123));
        assert_eq!(side_file_pid("123"), None);
        assert_eq!(side_file_pid("-1 7"), None);
        assert_eq!(side_file_pid("x 7"), None);
        assert_eq!(
            status_uids("Name:\tx\nUid:\t1000\t1001\t1002\t1003\nGid:\t5\n"),
            Some(vec![1000, 1001, 1002, 1003])
        );
        assert!(!pid_is_gone(1));
        assert!(pid_is_gone(dead_pid()));
    }
}
