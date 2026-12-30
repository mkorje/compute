//! `compute counts`, with a script in place of SSH.
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A home directory in which SSH notes its arguments and runs BODY.
fn home(name: &str, body: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("compute-counts-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(home.join("bin")).unwrap();
    let ssh = home.join("bin/ssh");
    let script = format!("#!/bin/sh\necho \"$*\" >> \"$HOME/calls\"\n{body}");
    fs::write(&ssh, script).unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    home
}

fn counts(home: &Path, args: &[&str]) -> Command {
    let path = std::env::var("PATH").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_compute"));
    command
        .arg("counts")
        .args(args)
        .env("PATH", format!("{}/bin:{path}", home.display()))
        .env("HOME", home)
        .env("COMPUTE_SCHEDULER", "invalid-test");
    command
}

/// Check that the first call asks for ARGS, for no password behind the user's
/// back, and shares no connection. Other commands could not use one that
/// began with a key for events.
fn assert_unattended(home: &Path, args: &str) {
    let calls = fs::read_to_string(home.join("calls")).unwrap();
    let call = calls.lines().next().unwrap();
    assert!(
        call.ends_with(&format!("compute scheduler {args}")),
        "{call}"
    );
    assert!(call.contains("BatchMode=yes"), "{call}");
    assert!(call.contains("ControlPath=none"), "{call}");
}

#[test]
fn a_bar_can_ask_on_a_timer() {
    let home = home("once", "echo '{}'\n");
    let output = counts(&home, &["--json"]).output().unwrap();
    assert_eq!(output.stdout, b"{}\n");
    assert_unattended(&home, "counts --json");
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_follower_that_gives_up_leaves_no_old_numbers() {
    let home = home("refused", "echo '1 running'\nexit 1\n");
    let output = counts(&home, &["--follow"]).output().unwrap();
    assert!(!output.status.success());
    assert_eq!(output.stdout, b"1 running\nscheduler unreachable\n");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(errors.contains("cannot follow counts"), "{errors}");
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_follower_reconnects_until_nobody_reads_it() {
    // The first connection drops in the middle of a line. The second lasts.
    let home = home(
        "follow",
        r#"if test "$(wc -l < "$HOME/calls")" = 1; then
  echo '1 running'
  printf '2 run'
  exit 255
fi
echo '3 running'
echo $$ > "$HOME/pid"
exec sleep 60
"#,
    );
    let mut follower = counts(&home, &["--follow"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(follower.stdout.take().unwrap()).lines();
    let mut next = || output.next().unwrap().unwrap();
    assert_eq!(next(), "1 running");
    assert_eq!(next(), "scheduler unreachable");
    assert_eq!(next(), "3 running");
    assert_unattended(&home, "counts --follow");
    // The bar goes away, and takes the connection along.
    drop(output);
    let since = Instant::now();
    while follower.try_wait().unwrap().is_none() {
        assert!(since.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(50));
    }
    let pid = fs::read_to_string(home.join("pid")).unwrap();
    let process = format!("/proc/{}", pid.trim());
    assert!(!Path::new(&process).exists());
    fs::remove_dir_all(home).unwrap();
}
