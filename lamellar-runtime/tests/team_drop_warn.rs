//! Harness for `tests/team/team_drop_warn_test.rs` (TEAM-DROP-WARN1). Runs each case on two PEs with a 1 s deadlock
//! warning timeout and a launcher timeout, so a regression to the silent hang fails instead of stalling the suite.
//!
//! With the `runtime-warnings-panic` feature the warning about live team handles panics (the world's drop would
//! otherwise wait, possibly for ever), so the cases that keep a handle alive then exit with an error instead.

use std::time::Duration;

use assert_cmd::Command;
use serial_test::serial;

mod common;

const LIVE: &str =
    "The last LamellarWorld handle is being dropped while team handles are still alive";
const WAITING: &str = "Dropping the LamellarWorld has waited";

fn run(case: &str, extra_env: &[(&str, &str)]) -> (bool, String) {
    common::ensure_example_built("team_drop_warn_test");
    let mut cmd = Command::new(common::example_path("team_drop_warn_test"));
    cmd.env("LAMELLAR_DEADLOCK_WARNING_TIMEOUT", "1")
        .env("TEAM_DROP_CASE", case)
        .timeout(Duration::from_secs(150))
        .arg("--")
        .arg("--pes")
        .arg("2")
        .arg("--threads-per-pe")
        .arg("2")
        .arg("--timeout")
        .arg("120");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("could not run team_drop_warn_test");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    println!("{case}: {:?}\n{text}", out.status);
    (out.status.success(), text)
}

fn done(text: &str, case: &str) -> bool {
    (0..2).all(|pe| text.contains(&format!("PE {pe}: team_drop_warn {case} done")))
}

#[test]
#[serial]
fn no_warning_when_teams_are_dropped_first() {
    let (ok, text) = run("clean", &[]);
    assert!(ok && done(&text, "clean"), "clean case failed:\n{text}");
    assert!(
        !text.contains(LIVE) && !text.contains(WAITING),
        "unexpected warning:\n{text}"
    );
}

fn held_case(case: &str, warning_pe: usize) {
    let (ok, text) = run(case, &[]);
    assert!(
        text.contains(&format!("[LAMELLAR WARNING][PE {warning_pe}] {LIVE}")),
        "no live-team warning on PE {warning_pe}:\n{text}"
    );
    if cfg!(feature = "runtime-warnings-panic") {
        assert!(!ok, "expected the warning to panic:\n{text}");
    } else {
        assert!(ok && done(&text, case), "{case} did not finish:\n{text}");
        assert!(text.contains(WAITING), "no waiting warning:\n{text}");
    }
}

#[test]
#[serial]
fn warns_for_a_live_world_team_handle() {
    held_case("world_team", 0);
}

#[test]
#[serial]
fn warns_for_a_live_sub_team() {
    held_case("sub_team", 0);
}

#[test]
#[serial]
fn warning_can_be_silenced() {
    let (ok, text) = run("world_team", &[("LAMELLAR_TEAM_DROP_WARNING", "0")]);
    assert!(
        ok && done(&text, "world_team"),
        "silenced case failed:\n{text}"
    );
    assert!(
        !text.contains(LIVE) && !text.contains(WAITING),
        "warning not silenced:\n{text}"
    );
}
