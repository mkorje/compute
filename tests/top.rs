//! The reports behind `compute top`, with a script in place of SSH.
use std::fs;
use std::io::{BufRead, BufReader, Lines};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const KEY: &str = "0123456789abcdef0123456789abcdef";

/// A scheduler and a worker that SSH reaches as `near`. No other host answers.
struct Fleet(PathBuf);

impl Fleet {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("compute-top-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for queue in ["hub", "near"] {
            fs::create_dir_all(dir.join(queue).join("pending")).unwrap();
        }
        fs::create_dir(dir.join("bin")).unwrap();
        let ssh = dir.join("bin/ssh");
        let script = format!(
            "#!/bin/sh
while [ \"$1\" != -- ]; do shift; done
echo \"$*\" >> {dir}/calls
test \"$2\" = near || exit 255
shift 3
COMPUTE_QUEUE_DIR={dir}/near exec {compute} \"$@\"
",
            dir = dir.display(),
            compute = env!("CARGO_BIN_EXE_compute"),
        );
        fs::write(&ssh, script).unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        Self(dir)
    }

    fn compute(&self, args: &[&str]) -> Command {
        let path = std::env::var("PATH").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_compute"));
        command
            .args(args)
            .env("PATH", format!("{}/bin:{path}", self.0.display()))
            .env("COMPUTE_QUEUE_DIR", self.0.join("hub"))
            .env("COMPUTE_POWER_DIR", self.0.join("power"))
            .env("COMPUTE_WORKERS", "near far")
            .env("COMPUTE_CAPACITY", "")
            .env_remove("COMPUTE_SCHEDULER")
            .env_remove("COMPUTE_RUNTIME");
        command
    }

    fn submit(&self, name: &str) -> String {
        let args = ["scheduler", "submit", "--name", name, "--no-checkpoint"];
        let output = self.compute(&[&args[..], &["--", "true"]].concat());
        let output = { output }.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Hand job ID to the worker as a dispatch pass would.
    fn deliver(&self, id: &str) {
        let (central, near) = (self.0.join("hub").join(id), self.0.join("near"));
        fs::create_dir(near.join(format!(".upload-{KEY}"))).unwrap();
        let data = fs::read(central.join("command")).unwrap();
        fs::write(self.0.join("payload"), {
            let mut payload = (data.len() as u64).to_be_bytes().to_vec();
            payload.extend(data);
            payload
        })
        .unwrap();
        let status = self
            .compute(&["queue-deliver", id, KEY, "near"])
            .env("COMPUTE_QUEUE_DIR", &near)
            .stdin(fs::File::open(self.0.join("payload")).unwrap())
            .status()
            .unwrap();
        assert!(status.success());
        fs::write(central.join("assigned"), format!("near {KEY}")).unwrap();
    }

    fn feed(&self) -> Feed {
        let mut command = self.compute(&["scheduler", "feed"]);
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Feed(child, lines)
    }

    fn calls(&self) -> usize {
        let calls = fs::read_to_string(self.0.join("calls")).unwrap_or_default();
        calls.lines().filter(|call| call.contains("near")).count()
    }
}

impl Drop for Fleet {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Feed(Child, Lines<BufReader<ChildStdout>>);

impl Feed {
    /// The first report with a line that has each of FIELDS.
    fn wait_for(&mut self, fields: &[&str]) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut report = Vec::new();
        loop {
            assert!(Instant::now() < deadline, "no {fields:?} in {report:?}");
            report.clear();
            for line in self.1.by_ref() {
                let line = line.unwrap();
                if line == "end" {
                    break;
                }
                report.push(line);
            }
            let has = |line: &String| fields.iter().all(|f| line.split('\t').any(|g| g == *f));
            if report.iter().any(has) {
                return report;
            }
        }
    }
}

fn ends(child: &mut Child) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn reports_come_from_the_workers_until_nobody_reads_them() {
    let fleet = Fleet::new("feed");
    let (first, _second) = (fleet.submit("first"), fleet.submit("second"));
    fleet.deliver(&first);
    let mut feed = fleet.feed();
    // The worker says queued, where the scheduler only knows the assignment.
    let report = feed.wait_for(&["name=first", "host=near", "phase=queued"]);
    let line = |name: &str| report.iter().find(|line| line.contains(name)).unwrap();
    assert!(line("name=second").contains("\tphase=waiting"));
    assert!(line("name=near").contains("\tstate=online"));
    assert!(line("name=near").contains("\tcpus="));
    feed.wait_for(&["name=far", "state=unreachable"]);
    // One connection brings all reports, also those that follow.
    for _ in 0..3 {
        feed.wait_for(&["name=near", "state=online"]);
    }
    assert_eq!(fleet.calls(), 1);
    let Feed(mut child, lines) = feed;
    drop(lines);
    assert!(ends(&mut child));
}

#[test]
fn a_worker_that_may_sleep_is_left_alone_until_it_has_a_job() {
    let fleet = Fleet::new("sleep");
    fs::create_dir(fleet.0.join("power")).unwrap();
    fs::write(fleet.0.join("power/last"), "operation=suspend").unwrap();
    fs::write(fleet.0.join("near/woken"), "1 2\n").unwrap();
    let id = fleet.submit("first");
    let mut feed = fleet.feed();
    let asleep = ["name=near", "state=left alone to sleep"];
    feed.wait_for(&asleep);
    feed.wait_for(&asleep);
    assert_eq!(fleet.calls(), 1);
    fleet.deliver(&id);
    feed.wait_for(&["name=first", "phase=queued"]);
    assert_eq!(fleet.calls(), 2);
    // Finished, and the scheduler has yet to collect it.
    fs::write(fleet.0.join("near").join(&id).join("result"), "completed").unwrap();
    fs::remove_file(fleet.0.join("near/pending").join(&id)).unwrap();
    for _ in 0..4 {
        feed.wait_for(&asleep);
    }
    assert!(fleet.calls() <= 3);
    feed.0.kill().unwrap();
    feed.0.wait().unwrap();
}

#[test]
fn it_needs_a_terminal() {
    let fleet = Fleet::new("terminal");
    let mut command = fleet.compute(&["scheduler", "top"]);
    let output = command.stdin(Stdio::null()).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("needs a terminal"));
    assert!(output.stdout.is_empty());
}
