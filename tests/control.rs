use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};

struct Queue(PathBuf);

impl Queue {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
        fs::create_dir_all(root.join("pending")).unwrap();
        Self(root)
    }

    fn compute(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_compute"));
        cmd.env("COMPUTE_QUEUE_DIR", &self.0)
            .env("COMPUTE_HOST", "local")
            .env_remove("COMPUTE_RUNTIME")
            .args(args);
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        let output = self.compute(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        output
    }

    fn submit(&self, args: &[&str]) -> (String, PathBuf) {
        let output = self.run(&[&["submit"], args].concat());
        let id = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        let dir = self.0.join(&id);
        (id, dir)
    }

    fn drain(&self) -> Child {
        self.compute(&["queue-drain"]).spawn().unwrap()
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(50));
    }
}

fn exits(mut drain: Child) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = drain.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "timed out waiting for the drain");
        sleep(Duration::from_millis(50));
    };
    assert!(status.success());
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn cancel_stops_the_whole_job_and_skips_queued_work() {
    let queue = Queue::new("cancel");
    // The inner shell exits at once and leaves an orphan for the drain to adopt.
    let script = "sh -c '(sleep 2; touch escaped) &'; touch started; sleep 30";
    let (running, running_dir) = queue.submit(&["--no-checkpoint", "--", "sh", "-c", script]);
    let (queued, queued_dir) = queue.submit(&["--no-checkpoint", "--", "touch", "ran"]);
    let drain = queue.drain();
    wait_for("the job to start", || {
        running_dir.join("work/started").exists()
    });

    let output = queue.run(&["cancel", &queued]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("cancelled"));
    queue.run(&["cancel", &running]);
    assert_eq!(read(&running_dir.join("result")), "cancelled");
    exits(drain);
    sleep(Duration::from_secs(3));
    assert!(!running_dir.join("work/escaped").exists());
    assert_eq!(read(&queued_dir.join("result")), "cancelled");
    assert!(!queued_dir.join("work/ran").exists());
    assert!(
        !queue
            .compute(&["cancel", &running])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn pause_suspends_a_job_without_checkpoints_until_resumed() {
    let queue = Queue::new("pause");
    let script = "for i in $(seq 40); do echo $i >> ticks; sleep 0.05; done";
    let (id, dir) = queue.submit(&["--no-checkpoint", "--", "sh", "-c", script]);
    let ticks = || read(&dir.join("work/ticks")).lines().count();
    let drain = queue.drain();
    wait_for("progress", || ticks() >= 3);

    queue.run(&["pause"]);
    wait_for("suspension", || {
        read(&dir.join("log")).contains("suspended in memory")
    });
    let before = ticks();
    sleep(Duration::from_millis(500));
    assert_eq!(ticks(), before);
    let status = String::from_utf8(queue.run(&["status"]).stdout).unwrap();
    assert!(status.starts_with("Queue paused\n"), "{status}");
    assert!(status.contains(&format!("{id}  paused")), "{status}");

    queue.run(&["resume"]);
    exits(drain);
    assert_eq!(read(&dir.join("result")), "completed");
    assert_eq!(ticks(), 40);
    assert!(read(&dir.join("log")).ends_with("compute: resumed\n"));
}

#[test]
fn resource_requests() {
    let q = Queue::new("resources");
    for args in [["--cpus", "0"], ["--memory", "999T"], ["--cpus", "9999999"]] {
        assert!(
            !q.compute(&["submit", args[0], args[1], "--", "true"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let (_, dir) = q.submit(&[
        "--threads",
        "3",
        "--cpus",
        "1",
        "--memory",
        "1K",
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        r#"echo "$OMP_NUM_THREADS $RAYON_NUM_THREADS"; grep Cpus_allowed_list /proc/self/status"#,
    ]);
    exits(q.drain());
    let log = read(&dir.join("log"));
    assert!(log.contains("3 3"), "{log}");
    assert!(
        log.split_whitespace()
            .last()
            .unwrap()
            .parse::<usize>()
            .is_ok(),
        "{log}"
    );
}

#[test]
fn automatic_submission_names_the_worker_in_the_job_id() {
    let queue = Queue::new("auto");
    let output = queue
        .compute(&["--host", "auto", "submit", "--no-checkpoint", "--", "true"])
        .env("COMPUTE_HOSTS", "local")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let named = String::from_utf8(output.stdout).unwrap().trim().to_owned();
    let id = named.strip_prefix("local:").expect(&named);
    assert!(String::from_utf8_lossy(&output.stderr).contains("submitting to local"));

    let report = String::from_utf8(queue.run(&["load"]).stdout).unwrap();
    assert!(report.starts_with("queued=1 paused=0 cpus="), "{report}");
    exits(queue.drain());
    // HOST:ID overrides the default host.
    let status = queue
        .compute(&["status", &named])
        .env("COMPUTE_HOST", "elsewhere")
        .output()
        .unwrap();
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(status.starts_with(&format!("{id}  completed")), "{status}");
    let all = queue
        .compute(&["--host", "all", "status"])
        .env("COMPUTE_HOSTS", "local")
        .output()
        .unwrap();
    assert!(
        String::from_utf8(all.stdout)
            .unwrap()
            .starts_with("local:\n")
    );
    assert!(
        !queue
            .compute(&["--host", "auto", "pause"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn gpu_pause_keeps_a_plain_job_in_ram_and_restores_its_cuda_processes() {
    use std::os::unix::fs::PermissionsExt;
    let queue = Queue::new("gpu-pause");
    let helper = queue.0.join("cuda");
    fs::write(
        &helper,
        r#"#!/bin/sh
echo "$@" >> "$COMPUTE_QUEUE_DIR/calls"
if [ "$1" = suspend ]; then echo "$2"; fi
"#,
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let (_, dir) = queue.submit(&[
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "echo $$ > pid; while ! test -f done; do sleep 0.1; done",
    ]);
    let drain = queue
        .compute(&["queue-drain"])
        .env("COMPUTE_CUDA_HELPER", helper)
        .spawn()
        .unwrap();
    wait_for("the job", || dir.join("work/pid").exists());
    let pid = read(&dir.join("work/pid"));
    queue.run(&["pause", "--gpu"]);
    wait_for("GPU pause", || {
        read(&dir.join("log")).contains("suspended in memory")
    });
    assert!(!dir.join("compute").exists());
    fs::write(dir.join("work/done"), "").unwrap();
    queue.run(&["resume"]);
    exits(drain);
    let calls = read(&queue.0.join("calls"));
    assert!(calls.starts_with(&format!("suspend {}", pid.trim())));
    assert!(calls.ends_with(&format!("resume {pid}")));
    assert_eq!(read(&dir.join("result")), "completed");
}

#[test]
fn management() {
    let q = Queue::new("manage");
    let (a, da) = q.submit(&[
        "--name",
        "example",
        "--description",
        "x \"y\"",
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "echo hello; exit 7",
    ]);
    q.run(&["pause", &a]);
    let (b, db) = q.submit(&[
        "--retries",
        "1",
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "if ! test -f ran; then touch ran; exit 5; fi",
    ]);
    q.run(&["priority", &b, "high"]);
    let drain = q.drain();
    wait_for("automatic retry", || db.join("result").exists());
    assert_eq!(read(&db.join("result")), "completed");
    assert!(!da.join("started").exists());
    q.run(&["resume", &a]);
    assert_eq!(q.compute(&["wait", &a]).status().unwrap().code(), Some(7));
    exits(drain);
    let info = String::from_utf8(q.run(&["inspect", "--json", &a]).stdout).unwrap();
    assert!(info.contains(r#""description":"x \"y\"""#), "{info}");
    assert!(String::from_utf8_lossy(&q.run(&["logs", "-f", &a]).stdout).contains("hello"));
    let retry = String::from_utf8(q.run(&["retry", &a]).stdout).unwrap();
    let (c, _) = q.submit(&["--time-limit", "1s", "--no-checkpoint", "--", "sleep", "5"]);
    exits(q.drain());
    assert_eq!(q.compute(&["wait", &c]).status().unwrap().code(), Some(124));
    assert_ne!(retry.trim(), a);
    q.run(&["clean", "--older-than", "1s"]);
    assert!(!da.exists());
}

#[test]
fn durable_local_scheduler() {
    let q = Queue::new("hub");
    let hub = |args: &[&str]| {
        let out = q
            .compute(args)
            .env("COMPUTE_WORKERS", "local")
            .env("COMPUTE_SCHEDULER", "local")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let named = hub(&[
        "submit",
        "--host",
        "auto",
        "--wait-for-host",
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "echo once >> runs",
    ]);
    let id = named.strip_prefix("local:").unwrap();
    let dir = q.0.join(id);
    assert!(dir.join("route").exists());
    assert!(!q.0.join("pending").join(id).exists());
    hub(&["pause", &named]);
    hub(&["dispatch"]);
    assert!(dir.join("route").exists());
    hub(&["resume", &named]);
    hub(&["dispatch"]);
    hub(&["dispatch"]);
    exits(q.drain());
    hub(&["dispatch"]);
    assert_eq!(read(&dir.join("work/runs")), "once\n");
    let named = hub(&[
        "submit",
        "--scheduler",
        "local",
        "--no-checkpoint",
        "--",
        "false",
    ]);
    assert!(hub(&["cancel", &named]).contains("cancelled"));
}
