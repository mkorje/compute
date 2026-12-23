use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn queue_preserves_arguments_and_never_replays_finished_or_interrupted_commands() {
    let root = std::env::temp_dir().join(format!("compute-test-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("pending")).unwrap();
    let compute = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_compute"));
        // The host may be a deployed worker with its own policy and monitor.
        cmd.env("COMPUTE_QUEUE_DIR", &root)
            .env("COMPUTE_CAPACITY", "");
        cmd
    };
    let mut receiver = compute()
        .arg("queue-hold")
        .args(["auto", "0"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = receiver.stdin.take().unwrap();
    input.write_all(&100u64.to_be_bytes()).unwrap();
    input.write_all(b"0\0true\0").unwrap();
    drop(input);
    assert!(!receiver.wait().unwrap().success());
    assert_eq!(fs::read_dir(root.join("pending")).unwrap().count(), 0);

    let submit = || {
        let output = compute()
            .args([
                "worker",
                "submit",
                "--no-checkpoint",
                "--",
                "printf",
                "<%s>",
                "a b",
                "",
                "$x;\n",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        root.join(String::from_utf8(output.stdout).unwrap().trim())
    };
    let first = submit();
    let second = submit();
    fs::write(second.join("started"), "").unwrap();
    for _ in 0..2 {
        assert!(compute().arg("queue-drain").status().unwrap().success());
    }
    assert_eq!(
        fs::read_to_string(first.join("log")).unwrap(),
        "<a b><><$x;\n>"
    );
    assert_eq!(
        fs::read_to_string(first.join("result")).unwrap(),
        "completed"
    );
    assert!(!second.join("log").exists());
    assert!(
        fs::read_to_string(second.join("result"))
            .unwrap()
            .starts_with("interrupted")
    );
    assert_eq!(fs::read_dir(root.join("pending")).unwrap().count(), 0);
    let input = root.join("my project");
    fs::create_dir(&input).unwrap();
    fs::write(input.join("source file"), b"abc").unwrap();
    let submission = compute()
        .args(["worker", "submit", "--input"])
        .arg(&input)
        .args(["--no-checkpoint", "--", "cp", "source file", "output"])
        .output()
        .unwrap();
    assert!(submission.status.success());
    let id = String::from_utf8(submission.stdout).unwrap();
    assert!(compute().arg("queue-drain").status().unwrap().success());
    let fetch = |output: &std::path::Path| {
        compute()
            .args(["worker", "fetch", id.trim()])
            .arg(output)
            .output()
            .unwrap()
            .status
    };
    let output = root.join("results");
    assert!(fetch(&output).success());
    assert_eq!(fs::read(output.join("output")).unwrap(), b"abc");
    // An existing destination is refused and left alone.
    assert!(!fetch(&output).success());
    assert!(output.join("output").exists());
    // A failed copy removes its partial destination.
    let secret = root.join(id.trim()).join("work/unreadable");
    fs::write(&secret, "x").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
    let partial = root.join("partial");
    if fs::read(&secret).is_err() {
        assert!(!fetch(&partial).success());
        assert!(!partial.exists());
    }
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_dir_all(root).unwrap();
}
