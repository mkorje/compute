use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Queue(PathBuf);

impl Queue {
    fn new(name: &str) -> Self {
        Self::under(&std::env::temp_dir(), name)
    }

    fn under(base: &Path, name: &str) -> Self {
        let root = base.join(format!("compute-{name}-{}", std::process::id()));
        fs::create_dir_all(root.join("pending")).unwrap();
        Self(root)
    }

    fn compute(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_compute"));
        if !["queue-", "scheduler-"]
            .iter()
            .any(|role| args[0].starts_with(role))
        {
            cmd.arg("worker");
        }
        // The host may be a deployed worker with its own policy and monitor.
        cmd.env("COMPUTE_QUEUE_DIR", &self.0)
            .env("COMPUTE_CAPACITY", "")
            .env_remove("COMPUTE_RUNTIME")
            .args(args);
        cmd
    }

    // The same, with no more than FILES open at once.
    fn limited(&self, files: u32, args: &[&str]) -> Command {
        let compute = self.compute(args);
        let mut sh = Command::new("sh");
        sh.args(["-c", "ulimit -n $0 && exec \"$@\"", &files.to_string()])
            .arg(compute.get_program())
            .args(compute.get_args())
            .env_remove("COMPUTE_RUNTIME")
            .envs(compute.get_envs().filter_map(|(k, v)| Some((k, v?))));
        sh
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

    /// Submit a job as the scheduler delivers one without requests that ran
    /// before. It runs until told to finish.
    fn submit_sized(&self) -> (String, PathBuf) {
        let gate = "touch started; while ! test -f finish; do sleep 0.05; done";
        let (id, dir) = self.submit(&["--no-checkpoint", "--", "sh", "-c", gate]);
        let command = read(&dir.join("command"));
        let expected = command.replacen("0\0", "0 expected-cpus=1 expected-memory=1048576\0", 1);
        assert_ne!(command, expected);
        fs::write(dir.join("command"), expected).unwrap();
        (id, dir)
    }

    fn drain(&self) -> Child {
        self.compute(&["queue-drain"]).spawn().unwrap()
    }

    fn slot(&self) -> Child {
        self.compute(&["queue-drain"])
            .env("COMPUTE_SLOT", "cpu")
            .spawn()
            .unwrap()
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

/// Keep the STATE of a simulated monitor from going stale until the result is
/// dropped. The real one writes it all the time, and after 20 seconds without
/// that, the worker pauses its jobs.
fn keep_fresh(state: PathBuf) -> mpsc::Sender<()> {
    let (sender, dropped) = mpsc::channel();
    std::thread::spawn(move || {
        while dropped.recv_timeout(Duration::from_secs(1)) == Err(mpsc::RecvTimeoutError::Timeout) {
            let file = fs::File::options().write(true).open(&state);
            let _ = file.and_then(|file| file.set_modified(SystemTime::now()));
        }
    });
    sender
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

fn started(dir: &Path) -> bool {
    dir.join("work/started").exists()
}

fn finish(dir: &Path) {
    fs::write(dir.join("work/finish"), "").unwrap();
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
fn jobs_write_only_inside_their_own_directory() {
    // Jobs may write to /tmp, so keep this queue elsewhere.
    let queue = Queue::under(Path::new(env!("CARGO_TARGET_TMPDIR")), "confined");
    let script = "echo ok > inside && ! echo ok > ../beside && ! cat ../command && ! cat ../../secret && ! cat link && ! ls ../.. \
        && ! echo forged > ../../mode && ! echo forged > ../../pending/forged \
        && ! kill -0 $PPID && ! echo $(cat /proc/self/oom_score_adj) > /proc/self/oom_score_adj \
        && [ \"$HOME\" -ef ../home ] && mkdir -p \"$HOME/.cache\" && echo cached > \"$HOME/.cache/entry\" \
        && touch confined";
    let (_, dir) = queue.submit(&["--no-checkpoint", "--", "sh", "-c", script]);
    fs::write(queue.0.join("secret"), "hidden").unwrap();
    std::os::unix::fs::symlink("../../secret", dir.join("work/link")).unwrap();
    exits(queue.drain());
    assert_eq!(
        read(&dir.join("result")),
        "completed",
        "{}",
        read(&dir.join("log"))
    );
    assert!(dir.join("work/confined").exists());
    assert_eq!(read(&dir.join("home/.cache/entry")), "cached\n");
    assert!(!dir.join("beside").exists());
    assert!(!queue.0.join("mode").exists());
    assert!(!queue.0.join("pending/forged").exists());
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
    assert!(status.starts_with("Queue paused (manual)\n"), "{status}");
    assert!(
        status.contains(&format!("{id}  paused (manual)")),
        "{status}"
    );

    queue.run(&["resume"]);
    exits(drain);
    assert_eq!(read(&dir.join("result")), "completed");
    assert_eq!(ticks(), 40);
    assert!(read(&dir.join("log")).ends_with("compute: resumed\n"));
}

/// Commands that stand in for DMTCP. Its coordinator starts only once the job's
/// directory has a file named go. That of a restore starts at once, but brings
/// the job back only then. Images hold nothing, so a restored job starts over.
fn fake_dmtcp(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir(bin).unwrap();
    let wait = r#"until [ -e "$HOME/../go" ]; do sleep 0.05; done; "#;
    let start = r#"
        while :; do case $1 in
            --port-file) port=$2; shift 2;;
            --ckptdir) dir=$2; shift 2;;
            --coord-port | --with-plugin | --interval) shift 2;;
            --new-coordinator) shift;;
            *) break;;
        esac; done
        echo 7779 > "$port"; "#;
    for (name, text) in [
        (
            "dmtcp_launch",
            format!("#!/bin/sh\n{wait}{start}exec \"$@\""),
        ),
        (
            "dmtcp_restart",
            format!(
                "#!/bin/sh\n{start}{wait}{}",
                r#"printf x >> "$dir/resumed"; echo >> restored
                while ! test -f finish; do sleep 0.05; done"#
            ),
        ),
        (
            "dmtcp_command",
            r#"#!/bin/sh
            echo image > "$COMPUTE_RUNTIME/images/ckpt_sh_1.dmtcp""#
                .into(),
        ),
    ] {
        fs::write(bin.join(name), text).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn a_full_pause_saves_a_job_that_has_just_started_or_leaves_its_checkpoint() {
    let q = Queue::new("starting");
    let (bin, runtime) = (q.0.join("bin"), q.0.join("runtime"));
    let monitor = q.0.with_extension("monitor");
    fake_dmtcp(&bin);
    fs::create_dir(&runtime).unwrap();
    fs::create_dir_all(&monitor).unwrap();
    let state = |line: &str| fs::write(monitor.join("state"), line).unwrap();
    state("action=run reason=clear cpu_pct=100");
    let _fresh = keep_fresh(monitor.join("state"));
    let gate = "touch started; while ! test -f finish; do sleep 0.05; done";
    let (_, dir) = q.submit(&["--", "sh", "-c", gate]);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let drain = q
        .compute(&["queue-drain"])
        .env("COMPUTE_RUNTIME", &runtime)
        .env("COMPUTE_CAPACITY", "automatic=1")
        .env("COMPUTE_PRESSURE_DIR", &monitor)
        .env("COMPUTE_DMTCP_PLUGIN", "/dev/null")
        .env("COMPUTE_READABLE", &bin)
        .env("PATH", path)
        .spawn()
        .unwrap();
    let logged = |text: &str| wait_for(text, || read(&dir.join("log")).contains(text));
    let image = dir.join("compute/jobs/task/ckpt_sh_1.dmtcp");
    wait_for("the job", || dir.join("compute/jobs/task").exists());
    q.run(&["pause"]);
    logged("pausing as soon as its checkpoint engine has started");
    assert!(!image.exists());
    fs::write(dir.join("go"), "").unwrap();
    logged("paused after a checkpoint");
    assert!(image.exists());

    // While it is being restored, there is nothing to save.
    fs::remove_file(dir.join("go")).unwrap();
    let written = || fs::metadata(&image).unwrap().modified().unwrap();
    let before = written();
    // As if it could not start before. The worker forgets this at the end of
    // an attempt, which holds the lock.
    let count = dir.join("start_failures");
    let attempt = fs::File::open(&dir).unwrap();
    attempt.lock().unwrap();
    fs::write(&count, "3").unwrap();
    drop(attempt);
    q.run(&["resume"]);
    let marks = [
        dir.join("compute/jobs/task/restoring"),
        runtime.join("port"),
    ];
    let restoring = || marks.iter().all(|mark| mark.exists());
    wait_for("the restore", restoring);
    q.run(&["pause"]);
    logged("paused while it was being restored");
    assert_eq!(written(), before);
    fs::write(dir.join("go"), "").unwrap();
    sleep(Duration::from_secs(1));
    assert!(!dir.join("work/restored").exists());
    assert!(!read(&dir.join("log")).contains("suspended in memory"));
    // It has not run since.
    assert!(count.exists());
    fs::remove_file(dir.join("go")).unwrap();

    // A short pause does not have it start over, but a longer one after that
    // does.
    let ended = || {
        let log = read(&dir.join("log"));
        log.matches("paused while it was being restored").count()
    };
    fs::remove_file(&marks[0]).unwrap();
    q.run(&["resume"]);
    wait_for("the next restore", restoring);
    state("action=hold reason=io-pressure cpu_pct=100");
    logged("suspended in memory");
    assert_eq!(ended(), 1);
    q.run(&["pause"]);
    wait_for("the end of that", || ended() == 2);
    state("action=run");
    assert_eq!(written(), before);
    fs::write(dir.join("go"), "").unwrap();
    q.run(&["resume"]);
    wait_for("the restored job", || dir.join("work/restored").exists());
    finish(&dir);
    exits(drain);
    let log = read(&dir.join("log"));
    fs::remove_dir_all(&monitor).unwrap();
    assert_eq!(read(&dir.join("result")), "completed", "{log}");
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
    queue.run(&["resume"]);
    // The job could otherwise end before its state returns.
    wait_for("the end of the pause", || {
        read(&dir.join("log")).contains("resumed")
    });
    fs::write(dir.join("work/done"), "").unwrap();
    exits(drain);
    let calls = read(&queue.0.join("calls"));
    assert!(calls.starts_with(&format!("suspend {}", pid.trim())));
    assert!(calls.ends_with(&format!("resume {pid}")));
    assert_eq!(read(&dir.join("result")), "completed");
}

#[test]
fn a_full_pause_does_not_keep_gpu_state_on_the_device() {
    use std::os::unix::fs::PermissionsExt;
    let q = Queue::new("gpu-and-memory");
    let helper = q.0.join("cuda");
    fs::write(
        &helper,
        "#!/bin/sh\nif [ $1 = suspend ]; then echo $2; fi\n",
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let monitor = q.0.with_extension("monitor");
    fs::create_dir_all(&monitor).unwrap();
    let state = |line: &str| fs::write(monitor.join("state"), line).unwrap();
    let run = "action=run reason=clear cpu_pct=100";
    state(run);
    // The GPU can be wanted before all jobs have to stop, or only after that.
    for gpu_first in [true, false] {
        let (_, dir) = q.submit(&[
            "--no-checkpoint",
            "--",
            "sh",
            "-c",
            "touch started; while ! test -f finish; do sleep 0.1; done",
        ]);
        let drain = q
            .compute(&["queue-drain"])
            .env("COMPUTE_CUDA_HELPER", &helper)
            .env("COMPUTE_CAPACITY", "automatic=1")
            .env("COMPUTE_PRESSURE_DIR", &monitor)
            .spawn()
            .unwrap();
        wait_for("the job", || started(&dir));
        let logged = |text: &str, times| {
            wait_for(text, || {
                read(&dir.join("log")).matches(text).count() == times
            });
        };
        // More than any host could take.
        fs::write(dir.join("vram_bytes"), (1u64 << 60).to_string()).unwrap();
        if gpu_first {
            q.run(&["pause", "--gpu"]);
            logged("GPU state stays on the device", 1);
        } else {
            state("action=hold reason=cpu-pressure cpu_pct=100");
            logged("suspended in memory", 1);
            sleep(Duration::from_secs(1));
            logged("GPU state", 0);
        }
        state("action=hold reason=cpu-pressure cpu_pct=100 gpu_wanted=yes");
        logged("suspended in memory", 1);
        logged("GPU state stays on the device", 1);
        assert!(dir.join("gpu_held").exists());
        // The state leaves as soon as host memory has room, whatever else
        // holds the job.
        fs::write(dir.join("vram_bytes"), "1").unwrap();
        logged("released GPU state to host memory", 1);
        assert!(!dir.join("gpu_held").exists());
        q.run(&["pause", "--gpu"]);
        state(run);
        finish(&dir);
        q.run(&["resume"]);
        exits(drain);
        assert_eq!(read(&dir.join("result")), "completed");
    }
    fs::remove_dir_all(&monitor).unwrap();
}

#[test]
fn a_job_chosen_to_free_memory_runs_on_if_the_shortage_has_ended() {
    let q = Queue::new("chosen");
    let monitor = q.0.with_extension("monitor");
    fs::create_dir_all(&monitor).unwrap();
    let state = |line: &str| {
        fs::write(monitor.join("new"), line).unwrap();
        fs::rename(monitor.join("new"), monitor.join("state")).unwrap();
    };
    // Nothing is left to free, so the worker itself chooses no job.
    let short = "action=hold reason=memory-reserve cpu_pct=100 shortfall_mib=0";
    let run = "action=run reason=clear cpu_pct=100";
    state(run);
    let fresh = keep_fresh(monitor.join("state"));
    let gate = "touch started; while ! test -f finish; do sleep 0.05; done";
    let (_, dir) = q.submit(&["--no-checkpoint", "--", "sh", "-c", gate]);
    let drain = q
        .compute(&["queue-drain"])
        .env("COMPUTE_CAPACITY", "automatic=1")
        .env("COMPUTE_PRESSURE_DIR", &monitor)
        .spawn()
        .unwrap();
    wait_for("the job", || started(&dir));
    let suspended = || {
        read(&dir.join("log"))
            .matches("suspended in memory")
            .count()
    };
    let mark = dir.join("evict");
    let choose = || fs::write(&mark, "").unwrap();
    // The mark comes too late, and is gone by the next shortage.
    choose();
    wait_for("the mark to go", || !mark.exists());
    state(short);
    sleep(Duration::from_secs(1));
    assert_eq!(suspended(), 0);
    choose();
    wait_for("the job to pause", || suspended() == 1);
    wait_for("the answer", || read(&mark) == "suspended");
    state(run);
    wait_for("the job to go on", || {
        read(&dir.join("log")).contains("compute: resumed")
    });
    assert!(!mark.exists());
    finish(&dir);
    exits(drain);
    drop(fresh);
    assert_eq!(read(&dir.join("result")), "completed");
    fs::remove_dir_all(&monitor).unwrap();
}

#[test]
fn a_running_job_gives_the_monitor_time_to_report_after_a_sleep() {
    let q = Queue::new("wakes");
    let monitor = q.0.with_extension("monitor");
    fs::create_dir_all(&monitor).unwrap();
    let state = |line: &str| {
        fs::write(monitor.join("new"), line).unwrap();
        fs::rename(monitor.join("new"), monitor.join("state")).unwrap();
    };
    // As after a sleep, or once the monitor is gone.
    let age = || {
        let file = fs::File::options().write(true).open(monitor.join("state"));
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        file.unwrap().set_modified(hour_ago).unwrap();
    };
    let run = "action=run reason=clear cpu_pct=100";
    let hold = "action=hold reason=io-pressure cpu_pct=100";
    state(run);
    let gate = "touch started; while ! test -f finish; do sleep 0.05; done";
    let (id, dir) = q.submit(&["--no-checkpoint", "--", "sh", "-c", gate]);
    let compute = |args: &[&str]| {
        let mut command = q.compute(args);
        command
            .env("COMPUTE_CAPACITY", "automatic=1")
            .env("COMPUTE_PRESSURE_DIR", &monitor);
        command
    };
    let drain = compute(&["queue-drain"]).spawn().unwrap();
    wait_for("the job", || started(&dir));
    let logged = |text: &str| read(&dir.join("log")).matches(text).count();
    // Nothing new starts meanwhile, but the job goes on.
    age();
    let status = compute(&["status"]).output().unwrap();
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(
        status.contains("Queue paused (monitor: monitor unavailable)"),
        "{status}"
    );
    sleep(Duration::from_secs(3));
    state(run);
    sleep(Duration::from_secs(1));
    assert_eq!(logged("suspended in memory"), 0);
    // A monitor that is gone for good stops it all the same.
    age();
    let gone = Instant::now();
    wait_for("the job to pause", || logged("suspended in memory") == 1);
    assert!(gone.elapsed() > Duration::from_secs(8));
    state(run);
    wait_for("the job to go on", || logged("compute: resumed") == 1);
    // A job that was paused before the sleep stays so.
    state(hold);
    wait_for("the next pause", || logged("suspended in memory") == 2);
    age();
    sleep(Duration::from_secs(2));
    state(hold);
    sleep(Duration::from_secs(1));
    assert_eq!(logged("compute: resumed"), 1);
    state(run);
    wait_for("the job to go on again", || logged("compute: resumed") == 2);
    finish(&dir);
    exits(drain);
    assert_eq!(read(&dir.join("result")), "completed");
    assert_eq!(logged("suspended in memory"), 2, "{id}");
    fs::remove_dir_all(&monitor).unwrap();
}

#[test]
fn a_gpu_pause_parks_a_plain_job_that_another_pause_already_holds() {
    use std::os::unix::fs::PermissionsExt;
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        return;
    }
    let q = Queue::new("gpu-late");
    for (name, text) in [
        (
            "cuda",
            "#!/bin/sh\necho $1 >> \"$COMPUTE_QUEUE_DIR/calls\"\n\
             if [ $1 = suspend ]; then echo $2; fi\n",
        ),
        ("nvidia-smi", "#!/bin/sh\necho 'GPU-test, 8192, 8192'\n"),
    ] {
        fs::write(q.0.join(name), text).unwrap();
        fs::set_permissions(q.0.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = format!("{}:{}", q.0.display(), std::env::var("PATH").unwrap());
    let compute = |args: &[&str]| {
        let mut command = q.compute(args);
        command
            .env("COMPUTE_CAPACITY", "gpu=1\nvramReserve=0\ncpuReserve=0")
            .env("COMPUTE_CUDA_HELPER", q.0.join("cuda"))
            .env("PATH", &path);
        command
    };
    let submit = |gpu: &[&str]| {
        let gate = "touch started; while ! test -f finish; do sleep 0.05; done";
        let args = [
            "submit",
            "--cpus",
            "1",
            "--memory",
            "16M",
            "--no-checkpoint",
        ];
        let job = ["--", "sh", "-c", gate];
        let output = compute(&[&args, gpu, &job].concat()).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let id = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        let dir = q.0.join(&id);
        (id, dir)
    };
    let slot = |name: &str| {
        let mut drain = compute(&["queue-drain"]);
        drain.env("COMPUTE_SLOT", name).spawn().unwrap()
    };
    let (id, job) = submit(&["--gpu"]);
    let (_, other) = submit(&[]);
    let slots = [slot("gpu"), slot("cpu")];
    wait_for("both jobs", || started(&job) && started(&other));
    let calls = || read(&q.0.join("calls"));
    let logged = |text: &str, times| {
        wait_for(text, || {
            read(&job.join("log")).matches(text).count() == times
        });
    };

    // Someone pauses the job alone, and then the GPU is wanted.
    q.run(&["pause", &id]);
    logged("suspended in memory", 1);
    sleep(Duration::from_secs(1));
    assert_eq!(calls(), "");
    q.run(&["pause", "--gpu"]);
    logged("released GPU state to host memory", 1);
    // It stays off the GPU while either pause lasts.
    q.run(&["resume"]);
    wait_for("the reason to wait", || job.join("gpu_wait").exists());
    let status = String::from_utf8(q.run(&["status", &id]).stdout).unwrap();
    assert!(
        status.contains("paused (manual), GPU state in host memory (paused)"),
        "{status}"
    );
    sleep(Duration::from_secs(1));
    assert_eq!(calls(), "suspend\n");
    q.run(&["resume", &id]);
    logged("compute: resumed", 1);
    assert_eq!(calls(), "suspend\nresume\n");
    assert!(!job.join("gpu_wait").exists());

    // The same if it waits to run alone, as its drain marks it.
    fs::write(job.join("outgrown"), "waiting").unwrap();
    logged("suspended in memory", 2);
    q.run(&["pause", "--gpu"]);
    logged("released GPU state to host memory", 2);
    q.run(&["resume"]);
    sleep(Duration::from_secs(1));
    assert_eq!(calls(), "suspend\nresume\nsuspend\n");
    // Its state does not keep it from going on once it is alone.
    finish(&other);
    logged("compute: resumed", 2);
    assert_eq!(calls(), "suspend\nresume\nsuspend\nresume\n");
    assert!(!read(&other.join("log")).contains("GPU state"));
    finish(&job);
    for slot in slots {
        exits(slot);
    }
    for dir in [&job, &other] {
        assert_eq!(read(&dir.join("result")), "completed");
    }
}

#[test]
fn time_outside_the_workers_hours_never_ends_a_job() {
    let q = Queue::new("hours");
    let monitor = q.0.with_extension("monitor");
    fs::create_dir_all(&monitor).unwrap();
    let state = |line: &str| fs::write(monitor.join("state"), line).unwrap();
    state("action=run reason=clear cpu_pct=100");
    let job = [
        "--time-limit",
        "5",
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "touch started; while ! test -f finish; do sleep 0.1; done",
    ];
    let (_, dir) = q.submit(&job);
    let drain = q
        .compute(&["queue-drain"])
        .env("COMPUTE_CAPACITY", "automatic=1")
        .env("COMPUTE_PRESSURE_DIR", &monitor)
        .spawn()
        .unwrap();
    wait_for("the job", || dir.join("work/started").exists());
    // Parked for its GPU first, it then waits for the hours elsewhere.
    q.run(&["pause", "--gpu"]);
    wait_for("the pause", || {
        read(&dir.join("log")).contains("suspended in memory")
    });
    state("action=hold reason=outside-hours cpu_pct=100");
    std::thread::sleep(Duration::from_secs(6));
    q.run(&["resume"]);
    state("action=run reason=clear cpu_pct=100");
    wait_for("the job to go on", || {
        read(&dir.join("log")).contains("resumed")
    });
    // The worker compares its running time with the limit once it goes on.
    std::thread::sleep(Duration::from_secs(1));
    fs::write(dir.join("work/finish"), "").unwrap();
    exits(drain);
    assert_eq!(read(&dir.join("result")), "completed");
    fs::remove_dir_all(&monitor).unwrap();
}

#[test]
fn a_job_whose_state_stayed_on_the_gpu_resumes_without_more_vram() {
    use std::os::unix::fs::PermissionsExt;
    let queue = Queue::new("gpu-held");
    let smi = queue.0.join("nvidia-smi");
    fs::write(&smi, "#!/bin/sh\necho 'GPU-test, 100, 8192'\n").unwrap();
    fs::set_permissions(&smi, fs::Permissions::from_mode(0o700)).unwrap();
    let (_, dir) = queue.submit(&[
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "touch started; while ! test -f finish; do sleep 0.1; done",
    ]);
    let path = std::env::var("PATH").unwrap();
    let drain = queue
        .compute(&["queue-drain"])
        .env("COMPUTE_CAPACITY", "gpu=1\nvramReserve=0")
        .env("PATH", format!("{}:{path}", queue.0.display()))
        .spawn()
        .unwrap();
    wait_for("the job", || started(&dir));
    // More than any host could take, or than the device has free.
    fs::write(dir.join("vram_bytes"), (1u64 << 60).to_string()).unwrap();
    queue.run(&["pause", "--gpu"]);
    wait_for("GPU pause", || {
        read(&dir.join("log")).contains("suspended in memory")
    });
    assert!(dir.join("gpu_held").exists());
    finish(&dir);
    queue.run(&["resume"]);
    exits(drain);
    assert_eq!(read(&dir.join("result")), "completed");
}

/// A plain job whose GPU state is in host memory.
struct ParkedJob {
    queue: Queue,
    dir: PathBuf,
    drain: Child,
}

impl ParkedJob {
    /// SCRIPT writes the processes that use CUDA to a file of that name. The
    /// device has no VRAM free, and the job needs some if a process does.
    fn new(name: &str, script: &str, vram: &str) -> Self {
        Self::with(name, script, vram, Path::new(""))
    }

    /// The same for a SCRIPT that runs PROGRAM.
    fn with(name: &str, script: &str, vram: &str, program: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let queue = Queue::new(name);
        for (name, text) in [
            (
                "cuda",
                r#"#!/bin/sh
action=$1
shift
if [ "$action" = suspend ]; then
    for pid; do grep -x "$pid" "$XDG_STATE_HOME/work/cuda"; done
    exit 0
fi
echo "$@" >> "$COMPUTE_QUEUE_DIR/returns"
for pid; do
    if [ -e "$COMPUTE_QUEUE_DIR/refuse" ] ||
        ! grep -Eq '^(State:[[:space:]][^Z]|Threads:[[:space:]][^1])' "/proc/$pid/status"
    then echo "cannot restore $pid" >&2; exit 1; fi
done
"#,
            ),
            ("nvidia-smi", "#!/bin/sh\necho 'GPU-test, 0, 8192'\n"),
        ] {
            let path = queue.0.join(name);
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let script = format!("{script}\ntouch started; while ! test -f finish; do sleep 0.1; done");
        let (_, dir) = queue.submit(&["--no-checkpoint", "--", "sh", "-c", &script]);
        let path = std::env::var("PATH").unwrap();
        let drain = queue
            .compute(&["queue-drain"])
            .env("COMPUTE_CUDA_HELPER", queue.0.join("cuda"))
            .env("COMPUTE_CAPACITY", "gpu=1\nvramReserve=0")
            .env("COMPUTE_READABLE", program)
            .env("PATH", format!("{}:{path}", queue.0.display()))
            .spawn()
            .unwrap();
        wait_for("the job", || started(&dir));
        fs::write(dir.join("vram_bytes"), vram).unwrap();
        queue.run(&["pause", "--gpu"]);
        wait_for("GPU pause", || {
            read(&dir.join("log")).contains("suspended in memory")
        });
        Self { queue, dir, drain }
    }

    /// The process that the script wrote to FILE.
    fn pid(&self, file: &str) -> String {
        read(&self.dir.join("work").join(file)).trim().to_owned()
    }

    /// Kill the process that the script wrote to FILE.
    fn kill(&self, file: &str) {
        let pid = self.pid(file);
        let killed = Command::new("sh")
            .args(["-c", "kill -9 \"$1\"", "kill", &pid])
            .status()
            .unwrap();
        assert!(killed.success());
        let stat = PathBuf::from(format!("/proc/{pid}/stat"));
        wait_for("the process to exit", || {
            let stat = read(&stat);
            stat.is_empty() || stat.contains(") Z ")
        });
    }

    /// End the pause and the job. Returns its result and the processes whose
    /// state returned, for each attempt.
    fn resume(self) -> (String, String) {
        self.queue.run(&["resume"]);
        // The job could otherwise end before anyone looks at its processes.
        wait_for("the end of the pause", || {
            read(&self.dir.join("log")).contains("resumed") || self.dir.join("result").exists()
        });
        finish(&self.dir);
        exits(self.drain);
        assert!(!self.dir.join("gpu_wait").exists());
        (
            read(&self.dir.join("result")),
            read(&self.queue.0.join("returns")),
        )
    }
}

#[test]
fn a_job_goes_on_without_a_process_that_exits_while_it_is_parked() {
    let script = "sleep 60 & echo $! > child; echo $$ > main; cat main child > cuda";
    let job = ParkedJob::new("exit-one", script, "0");
    let main = job.pid("main");
    job.kill("child");
    assert_eq!(job.resume(), ("completed".into(), format!("{main}\n")));
}

#[test]
fn a_job_whose_parked_processes_have_all_exited_waits_for_no_vram() {
    let script = "sleep 60 & echo $! > cuda";
    let job = ParkedJob::new("exit-all", script, "1000000");
    job.kill("cuda");
    assert_eq!(job.resume(), ("completed".into(), String::new()));
}

#[test]
fn a_job_whose_main_process_exits_while_it_is_parked_ends_with_its_status() {
    let script = "sleep 60 & echo $! > cuda; echo $$ > main";
    let job = ParkedJob::new("exit-main", script, "1000000");
    let child = job.pid("cuda");
    job.kill("main");
    let (result, returns) = job.resume();
    assert!(result.starts_with("failed (signal: 9"), "{result}");
    assert_eq!(returns, "");
    let _ = Command::new("kill").arg(child).status();
}

#[test]
fn a_parked_process_whose_parent_exits_gets_its_state_back() {
    let script = "sh -c 'sleep 60 & echo $! > cuda; echo $$ > parent; wait' &
        while ! test -s parent; do sleep 0.05; done";
    let job = ParkedJob::new("exit-parent", script, "0");
    let orphan = job.pid("cuda");
    job.kill("parent");
    assert_eq!(job.resume(), ("completed".into(), format!("{orphan}\n")));
    let _ = Command::new("kill").arg(orphan).status();
}

#[test]
fn a_process_whose_parent_has_exited_parks_with_the_job() {
    let script = "sh -c 'sleep 60 & echo $! > cuda'";
    let job = ParkedJob::new("orphan", script, "0");
    let orphan = job.pid("cuda");
    assert!(read(&job.dir.join("log")).contains("released GPU state"));
    assert_eq!(job.resume(), ("completed".into(), format!("{orphan}\n")));
    let _ = Command::new("kill").arg(orphan).status();
}

#[test]
fn a_parked_process_whose_main_thread_has_ended_gets_its_state_back() {
    let source = std::env::temp_dir().join(format!("compute-thread-{}.c", std::process::id()));
    let program = source.with_extension("out");
    let text = r##"
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void *go_on(void *unused) {
    char stat[256] = "";
    while (!strstr(stat, ") Z")) {
        FILE *file = fopen("/proc/self/stat", "r");
        if (!fgets(stat, sizeof stat, file)) abort();
        fclose(file);
    }
    fclose(fopen("started", "w"));
    while (access("finish", F_OK)) usleep(100000);
    exit(0);
}

int main(void) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, go_on, NULL)) return 1;
    pthread_exit(NULL);
}
"##;
    fs::write(&source, text).unwrap();
    let built = Command::new("cc")
        .arg(&source)
        .args(["-pthread", "-o"])
        .arg(&program)
        .status()
        .unwrap();
    assert!(built.success());
    let script = format!("echo $$ > cuda; exec {}", program.display());
    let job = ParkedJob::with("thread", &script, "0", &program);
    let main = job.pid("cuda");
    assert_eq!(job.resume(), ("completed".into(), format!("{main}\n")));
    fs::remove_file(source).unwrap();
    fs::remove_file(program).unwrap();
}

#[test]
fn a_job_ends_if_the_driver_refuses_a_process_that_is_still_there() {
    let job = ParkedJob::new("refused", "echo $$ > cuda", "0");
    let main = job.pid("cuda");
    fs::write(job.queue.0.join("refuse"), "").unwrap();
    let (result, returns) = job.resume();
    assert!(
        result.contains(&format!("cannot resume GPU state: cannot restore {main}")),
        "{result}"
    );
    assert_eq!(returns, format!("{main}\n"));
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
    for field in [
        r#""state":"failed""#,
        r#""result":"failed (exit status: 7)""#,
        r#""exit_code":7,"signal":null,"oom":null,"started":true"#,
        r#""host":null"#,
    ] {
        assert!(info.contains(field), "{field} in {info}");
    }
    assert!(!info.contains(r#""started_at":null"#) && !info.contains(r#""finished_at":null"#));
    assert!(String::from_utf8_lossy(&q.run(&["logs", "-f", &a]).stdout).contains("hello"));
    let retry = String::from_utf8(q.run(&["retry", &a]).stdout).unwrap();
    let unfinished = q.compute(&["clean", retry.trim()]).output().unwrap();
    assert!(String::from_utf8_lossy(&unfinished.stderr).contains("not finished"));
    // A delivered job stays until its scheduler acknowledges collection.
    fs::write(db.join("delivery"), "").unwrap();
    let refused = q.compute(&["clean", &b]).output().unwrap();
    assert!(String::from_utf8_lossy(&refused.stderr).contains("not collected"));
    fs::write(db.join("collected"), "").unwrap();
    let fetched = q.0.with_extension("fetched");
    q.run(&["fetch", "--clean", &b, fetched.to_str().unwrap()]);
    assert!(fetched.join("ran").exists() && !db.exists());
    fs::remove_dir_all(&fetched).unwrap();
    let (c, _) = q.submit(&["--time-limit", "1s", "--no-checkpoint", "--", "sleep", "5"]);
    let (d, _) = q.submit(&["--no-checkpoint", "--", "sh", "-c", "kill -TERM $$"]);
    exits(q.drain());
    assert_eq!(q.compute(&["wait", &c]).status().unwrap().code(), Some(124));
    let waited = q.compute(&["wait", "--json", &d]).output().unwrap();
    assert_eq!(waited.status.code(), Some(143));
    let record = String::from_utf8(waited.stdout).unwrap();
    assert!(
        record.contains(r#""state":"failed""#) && record.contains(r#""exit_code":143,"signal":15"#),
        "{record}"
    );
    let timed = String::from_utf8(q.compute(&["wait", &c, "--json"]).output().unwrap().stdout);
    assert!(timed.unwrap().contains(r#""state":"timed_out""#));
    assert_ne!(retry.trim(), a);
    q.run(&["clean", "--older-than", "1s"]);
    assert!(!da.exists());
}

#[test]
fn inspect_says_whether_a_job_will_test_a_restore() {
    let q = Queue::new("preflight");
    let refused = q
        .compute(&[
            "submit",
            "--preflight",
            "1m",
            "--no-checkpoint",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(
        error.contains("--preflight tests a restore, so it needs checkpoints"),
        "{error}"
    );
    for (args, state) in [
        (&["--no-checkpoint"][..], "none"),
        (&["--no-preflight", "--no-checkpoint"], "none"),
        (&["--no-preflight"], "off"),
        (&["--preflight", "5m", "--no-preflight"], "off"),
        (&[], "pending"),
        (&["--preflight", "1m"], "pending"),
    ] {
        let (id, _) = q.submit(&[args, &["--", "true"]].concat());
        let info = String::from_utf8(q.run(&["inspect", "--json", &id]).stdout).unwrap();
        assert!(
            info.contains(&format!(r#""preflight":"{state}""#)),
            "{args:?}: {info}"
        );
    }
}

#[test]
fn only_an_unfinished_job_goes_back_to_a_checkpoint_it_has() {
    let q = Queue::new("restore");
    let refused = |args: &[&str], why: &str| {
        let output = q.compute(args).output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && error.contains(why), "{error}");
    };
    let (plain, _) = q.submit(&["--no-checkpoint", "--", "true"]);
    refused(&["restore", &plain], "runs without checkpoints");
    let (id, dir) = q.submit(&["--", "true"]);
    refused(&["restore", &id], "no checkpoint yet");
    for n in ["4", "5"] {
        let generation = dir
            .join("compute/jobs/task")
            .join(format!("generation-{n}"));
        fs::create_dir_all(&generation).unwrap();
        fs::write(generation.join("ckpt_true_1.dmtcp"), "image").unwrap();
    }
    fs::write(dir.join("started"), "").unwrap();
    let stdout = |args: &[&str]| String::from_utf8(q.run(args).stdout).unwrap();
    let list = stdout(&["restore", &id]);
    let numbers: Vec<_> = list.lines().map(|line| line.split(' ').next()).collect();
    assert_eq!(
        numbers,
        [Some("CHECKPOINT"), Some("4"), Some("5")],
        "{list}"
    );
    assert!(!dir.join("restore").exists());
    let info = stdout(&["inspect", &id, "--json"]);
    for part in [
        r#""checkpoints":[{"number":4,"taken_at":"#,
        r#""bytes":5,"files":false,"aside":false}]"#,
    ] {
        assert!(info.contains(part), "{info}");
    }
    refused(
        &["restore", &id, "3"],
        "no checkpoint 3, the job has 4 and 5",
    );
    refused(&["restore", &id, "last"], "usage: compute restore ID");
    assert!(!dir.join("restore").exists());
    // While a drain runs the job, it must be one that heeds the request.
    let running = fs::File::open(&dir).unwrap();
    running.lock().unwrap();
    refused(&["restore", &id, "4"], "under an older version of compute");
    assert!(!dir.join("restore").exists());
    fs::write(dir.join("heeds_restore"), "").unwrap();
    assert!(stdout(&["restore", &id, "5"]).contains("if it is intact"));
    drop(running);
    // A paused job keeps the request until it resumes.
    q.run(&["pause", &id]);
    let told = stdout(&["restore", &id, "4"]);
    assert!(
        told.contains("once the job's pause ends") && told.contains("stays as it is"),
        "{told}"
    );
    assert!(read(&dir.join("restore")).starts_with("4 "));
    assert!(stdout(&["restore", &id]).contains("chosen for the next restore"));
    q.run(&["cancel", &id]);
    refused(&["restore", &id, "4"], "job already finished");
}

/// Write the shell SCRIPT to PATH as a program.
fn program(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, format!("#!/bin/sh\n{script}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_checkpoint_waits_for_the_copy_of_the_jobs_files_while_it_grows() {
    let q = Queue::new("copying");
    let (bin, runtime) = (q.0.join("bin"), q.0.join("runtime"));
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&runtime).unwrap();
    program(
        &bin.join("dmtcp_launch"),
        r#"until [ "$1" = --ckptdir ]; do
            [ "$1" = --port-file ] && echo 7779 > "$2"
            shift
        done
        shift 2
        exec "$@""#,
    );
    // In place of DMTCP and the job's supervisor, copy for longer than a
    // checkpoint may stand still, and sync for as long. The second copy hangs.
    program(
        &bin.join("dmtcp_command"),
        r#"cd "$COMPUTE_RUNTIME/images"
        slot=a; [ -e current ] && slot=b
        mkdir -p $slot/work
        (
            for i in 1 2 3 4 5 6 7 8 9 10 11 12; do
                echo data >> $slot/work/file
                [ $slot = b ] && exit
                sleep 0.5
            done
            touch copied
            until [ -e synced ]; do sleep 0.05; done
            echo image > $slot/ckpt_sh_1.dmtcp
            ln -s $slot current
        ) > /dev/null 2>&1 &"#,
    );
    let gate = "while ! test -f finish; do sleep 0.05; done";
    let (id, dir) = q.submit(&["--", "sh", "-c", gate]);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let drain = q
        .compute(&["queue-drain"])
        .env("COMPUTE_RUNTIME", &runtime)
        .env("COMPUTE_CHECKPOINT_PATIENCE", "2")
        .env("COMPUTE_SNAPSHOT_WORK", "1")
        .env("COMPUTE_DMTCP_PLUGIN", "/dev/null")
        .env("COMPUTE_READABLE", &bin)
        .env("PATH", path)
        .spawn()
        .unwrap();
    wait_for("the job", || runtime.join("port").exists());
    let log = || read(&dir.join("log"));
    let images = runtime.join("images");
    let sync = std::thread::spawn(move || {
        wait_for("the copy", || images.join("copied").exists());
        // The supervisor holds this lock while the disk is at work.
        let slot = fs::File::open(images.join("a")).unwrap();
        slot.lock().unwrap();
        sleep(Duration::from_secs(5));
        fs::write(images.join("synced"), "").unwrap();
    });
    for expected in ["manual checkpoint complete", "manual checkpoint failed"] {
        q.run(&["checkpoint", &id]);
        let done = || log().matches("manual checkpoint").count();
        let before = done();
        wait_for("the checkpoint", || done() > before);
        assert!(log().contains(expected), "{}", log());
    }
    sync.join().unwrap();
    finish(&dir);
    exits(drain);
}

#[test]
fn help_lists_every_command_and_a_bad_call_shows_its_usage() {
    let compute = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_compute"))
            .env("COMPUTE_SCHEDULER", "invalid-test")
            .args(args)
            .output()
            .unwrap()
    };
    let text = |out: Output| String::from_utf8(out.stdout).unwrap();
    let overview = text(compute(&["--help"]));
    for verb in [
        "submit", "inspect", "clean", "nodes", "drain", "mode", "wake",
    ] {
        assert!(
            overview.contains(&format!("\n  {verb} ")),
            "{verb} in {overview}"
        );
    }
    let page = text(compute(&["help", "submit"]));
    assert!(page.contains("--preflight DURATION"), "{page}");
    assert_eq!(text(compute(&["submit", "--gpu", "--help"])), page);
    assert_eq!(text(compute(&["worker", "submit", "--help"])), page);
    assert_eq!(text(compute(&["help", "submit", "--help"])), page);
    assert_eq!(text(compute(&["help", "--help"])), overview);
    let bad = compute(&["logs"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("usage: compute logs [-f] ID"));
    let unknown = compute(&["frobnicate"]);
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown command 'frobnicate'"));
}

#[test]
fn jobs_report_one_line_of_progress() {
    let q = Queue::new("progress");
    let script = "printf 'first\\nsecond\\tline\\n\\n' >> \"$COMPUTE_PROGRESS\" && touch reported \
        && while ! test -f finish; do sleep 0.05; done";
    let (id, dir) = q.submit(&["--no-checkpoint", "--", "sh", "-c", script]);
    let drain = q.drain();
    wait_for("the report", || dir.join("work/reported").exists());
    let status = String::from_utf8(q.run(&["status"]).stdout).unwrap();
    assert!(
        status.contains(&format!("{id}  running: second line")),
        "{status}"
    );
    let record = String::from_utf8(q.run(&["inspect", "--json", &id]).stdout).unwrap();
    assert!(record.contains(r#""progress":"second line""#), "{record}");
    fs::write(dir.join("work/finish"), "").unwrap();
    exits(drain);
    let record = String::from_utf8(q.run(&["inspect", "--json", &id]).stdout).unwrap();
    assert!(record.contains(r#""progress":"second line""#), "{record}");
}

#[test]
fn probes_report_what_running_jobs_leave_free() {
    let q = Queue::new("capacity");
    let report = || String::from_utf8(q.run(&["load"]).stdout).unwrap();
    let idle = report();
    assert!(idle.contains(" running=0 free_cpus="), "{idle}");
    let field = |report: &str, name: &str| -> usize {
        let value = report.split_whitespace().find_map(|f| f.strip_prefix(name));
        value.and_then(|v| v.parse().ok()).expect(name)
    };
    let cores = field(&idle, "free_cpus=");
    // A queued job that a drain would start counts before it starts.
    let small = [
        "--cpus",
        "1",
        "--memory",
        "1M",
        "--no-checkpoint",
        "--",
        "true",
    ];
    let (waiting, _) = q.submit(&small);
    let limited = q
        .compute(&["load"])
        .env("COMPUTE_CAPACITY", "maxJobs=2")
        .output();
    let limited = String::from_utf8(limited.unwrap().stdout).unwrap();
    assert_eq!(field(&limited, "running="), 1, "{limited}");
    assert_eq!(field(&limited, "free_cpus="), cores - 1, "{limited}");
    assert_eq!(field(&limited, "free_slots="), 1, "{limited}");
    // A paused one does not.
    q.run(&["pause", &waiting]);
    assert_eq!(field(&report(), "running="), 0);
    q.run(&["cancel", &waiting]);
    // The same job leaves nothing if it asked to run alone.
    let (alone, _) = q.submit(&[&["--alone"][..], &small].concat());
    let report_alone = report();
    assert!(
        report_alone.contains(" running=1 free_cpus=0 free_memory=0 "),
        "{report_alone}"
    );
    q.run(&["cancel", &alone]);
    let gate = "touch started; while ! test -f finish; do sleep 0.05; done";
    let (_, dir) = q.submit(&["--no-checkpoint", "--", "sh", "-c", gate]);
    let drain = q.drain();
    wait_for("the job", || dir.join("work/started").exists());
    // A job without requests holds the whole worker.
    let busy = report();
    assert!(
        busy.contains(" running=1 free_cpus=0 free_memory=0 gpu_running=0"),
        "{busy}"
    );
    fs::write(dir.join("work/finish"), "").unwrap();
    exits(drain);
}

#[test]
fn further_jobs_start_only_beside_other_work() {
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        return;
    }
    let q = Queue::new("busy");
    let monitor = q.0.with_extension("monitor");
    fs::create_dir_all(&monitor).unwrap();
    let state = |other: &str| {
        let line =
            format!("action=run mode=background reason=clear cpu_pct=100 other_cpus={other}");
        fs::write(monitor.join("state"), line).unwrap();
    };
    state("1000");
    let slot = || {
        q.compute(&["queue-drain"])
            .env("COMPUTE_SLOT", "cpu")
            .env("COMPUTE_CAPACITY", "automatic=1\ncpuReserve=0")
            .env("COMPUTE_PRESSURE_DIR", &monitor)
            .spawn()
            .unwrap()
    };
    // Release the jobs even if an assertion fails, so the slots exit.
    struct Finish<'a>(&'a Path);
    impl Drop for Finish<'_> {
        fn drop(&mut self) {
            let _ = fs::write(self.0.join("finish"), "");
        }
    }
    let _finish = Finish(&q.0);
    let gate = "touch started; while ! test -f ../../finish; do sleep 0.05; done";
    let job = [
        "--cpus",
        "1",
        "--memory",
        "16M",
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        gate,
    ];
    let (_, first) = q.submit(&job);
    let (_, second) = q.submit(&job);
    let slots = [slot(), slot()];
    wait_for("the first job", || first.join("work/started").exists());
    // A further job first waits for the last one to settle. Without this
    // record, only the other work that fills the machine holds it back.
    fs::remove_file(q.0.join("last-start")).unwrap();
    sleep(Duration::from_secs(6));
    assert!(!second.join("work/started").exists());
    state("0");
    wait_for("the second job", || second.join("work/started").exists());
    fs::write(q.0.join("finish"), "").unwrap();
    for slot in slots {
        exits(slot);
    }
    fs::remove_dir_all(&monitor).unwrap();
}

#[test]
fn a_job_that_outgrows_its_expected_size_goes_on_alone() {
    let q = Queue::new("outgrown");
    let load = || String::from_utf8(q.run(&["load"]).stdout).unwrap();
    let idle = load();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cores < 2 {
        return;
    }
    let submit = || q.submit_sized();
    assert!(idle.contains(" expects=1"), "{idle}");
    let (grown, first) = submit();
    let (_, second) = submit();
    let busy = load();
    let left = format!(" running=2 free_cpus={} ", cores - 2);
    assert!(busy.contains(&left), "{busy}");
    let slots = [q.slot(), q.slot()];
    let start = Instant::now();
    wait_for("both jobs", || started(&first) && started(&second));
    // As the drain marks it. Only the VM test measures memory.
    fs::write(first.join("outgrown"), "waiting").unwrap();
    wait_for("suspension", || {
        read(&first.join("log")).contains("suspended in memory")
    });
    let held = Instant::now();
    let status = String::from_utf8(q.run(&["status", &grown]).stdout).unwrap();
    assert!(status.contains("paused (waiting to run alone)"), "{status}");
    // Nothing starts ahead of it, not even in the space that is left.
    let (_, third) = submit();
    let full = load();
    assert!(full.contains(" free_cpus=0 free_memory=0 "), "{full}");
    // As the worker marks a job to free memory, which this one cannot do.
    fs::write(first.join("evict"), "").unwrap();
    wait_for("the answer", || read(&first.join("evict")) == "suspended");
    sleep(Duration::from_secs(2));
    finish(&second);
    wait_for("the job that outgrew its size", || {
        read(&first.join("log")).ends_with("compute: resumed\n")
    });
    let held = held.elapsed();
    assert_eq!(read(&first.join("outgrown")), "");
    sleep(Duration::from_secs(6));
    assert!(!started(&third));
    finish(&first);
    wait_for("the next job", || started(&third));
    finish(&third);
    let ran = start.elapsed();
    for slot in slots {
        exits(slot);
    }
    for dir in [&first, &second, &third] {
        assert_eq!(read(&dir.join("result")), "completed");
    }
    // Its time limit leaves out the time it was held for the others.
    let runtime = Duration::from_millis(read(&first.join("runtime_ms")).parse().unwrap());
    assert!(runtime < ran - held + Duration::from_secs(1), "{runtime:?}");
}

#[test]
fn a_job_that_stops_for_a_moment_keeps_its_place() {
    let q = Queue::new("returning");
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        return;
    }
    let (_, grown) = q.submit_sized();
    let (_, other) = q.submit_sized();
    let monitor = q.0.with_extension("monitor");
    fs::create_dir_all(&monitor).unwrap();
    let state = |quota: u32| {
        let line = format!("action=run mode=background reason=clear cpu_pct={quota} other_cpus=0");
        fs::write(monitor.join("state"), line).unwrap();
    };
    state(100);
    // This takes longer than a state counts for.
    let _fresh = keep_fresh(monitor.join("state"));
    let slot = || {
        q.compute(&["queue-drain"])
            .env("COMPUTE_SLOT", "cpu")
            .env("COMPUTE_CAPACITY", "automatic=1\ncpuReserve=0")
            .env("COMPUTE_PRESSURE_DIR", &monitor)
            .spawn()
            .unwrap()
    };
    let slots = [slot(), slot()];
    wait_for("both jobs", || started(&grown) && started(&other));
    fs::write(grown.join("outgrown"), "waiting").unwrap();
    wait_for("suspension", || {
        read(&grown.join("log")).contains("suspended in memory")
    });
    // From here on, the machine is busy with other work.
    state(25);
    // Like a job between two attempts, or one whose restore is tested.
    let (_, returning) = q.submit_sized();
    fs::write(returning.join("retries"), "1").unwrap();
    let (_, newer) = q.submit_sized();
    finish(&other);
    wait_for("the job that ran before", || started(&returning));
    sleep(Duration::from_secs(1));
    assert_eq!(read(&grown.join("outgrown")), "waiting");
    assert!(!started(&newer));
    // One that waits without its memory lets such a job go first, too.
    let (_, stopped) = q.submit_sized();
    fs::write(stopped.join("outgrown"), "waiting").unwrap();
    let (_, again) = q.submit_sized();
    fs::write(again.join("retries"), "1").unwrap();
    finish(&returning);
    wait_for("the next one that ran before", || started(&again));
    assert_eq!(read(&grown.join("outgrown")), "waiting");
    finish(&again);
    wait_for("the job in memory", || {
        read(&grown.join("log")).ends_with("compute: resumed\n")
    });
    assert!(!started(&stopped));
    let (_, last) = q.submit_sized();
    fs::write(last.join("retries"), "1").unwrap();
    finish(&grown);
    wait_for("the last one that ran before", || started(&last));
    assert!(!started(&stopped) && !started(&newer));
    finish(&last);
    wait_for("the stopped job", || started(&stopped));
    assert!(!started(&newer));
    finish(&stopped);
    wait_for("the new job", || started(&newer));
    finish(&newer);
    for slot in slots {
        exits(slot);
    }
    fs::remove_dir_all(&monitor).unwrap();
}

#[test]
fn status_says_when_the_monitor_pauses_jobs() {
    let q = Queue::new("monitored");
    let monitor = q.0.with_extension("monitor");
    fs::create_dir_all(&monitor).unwrap();
    let (id, _) = q.submit(&["--no-checkpoint", "--", "true"]);
    let status = |reason: &str| {
        let line = format!("action=hold mode=background reason={reason}");
        fs::write(monitor.join("state"), line).unwrap();
        let output = q
            .compute(&["status", &id])
            .env("COMPUTE_CAPACITY", "automatic=1")
            .env("COMPUTE_PRESSURE_DIR", &monitor)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let held = format!("{id}  paused (monitor: io pressure)  ");
    assert!(status("io-pressure").starts_with(&held));
    // A hold for memory keeps jobs from starting too.
    assert!(status("memory-reserve").contains("paused (monitor: memory reserve)"));
    // Someone's pause outlasts the monitor's.
    q.run(&["pause"]);
    let manual = format!("{id}  paused (manual)  ");
    assert!(status("io-pressure").starts_with(&manual));
    fs::remove_dir_all(&monitor).unwrap();
}

#[test]
fn waits_and_followers_end_when_their_reader_goes() {
    let q = Queue::new("reader");
    // Nothing drains the queue, so the job never ends.
    let (id, _) = q.submit(&["--no-checkpoint", "--", "true"]);
    for args in [&["wait", &id][..], &["logs", "-f", &id]] {
        let mut child = q.compute(args).stdout(Stdio::piped()).spawn().unwrap();
        sleep(Duration::from_millis(600));
        assert!(child.try_wait().unwrap().is_none(), "{args:?}");
        // As sshd does once the client's channel closes.
        drop(child.stdout.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("{args:?} kept waiting without a reader");
            }
            sleep(Duration::from_millis(50));
        };
        assert_eq!(status.code(), Some(141), "{args:?}");
    }
}

#[test]
fn a_command_finishes_its_work_without_a_reader() {
    let q = Queue::new("unread");
    let closed = || std::io::pipe().unwrap().1;
    let jobs = [(); 3].map(|()| q.submit(&["--no-checkpoint", "--", "true"]));
    for (id, dir) in &jobs {
        fs::write(dir.join("result"), "completed").unwrap();
        fs::write(dir.join("log"), "hello\n").unwrap();
        fs::remove_file(q.0.join("pending").join(id)).unwrap();
    }
    // One that only prints ends early, and without a word.
    let logs = q.compute(&["logs", &jobs[0].0]).stdout(closed()).output();
    let logs = logs.unwrap();
    assert_eq!(logs.status.code(), Some(141));
    assert!(logs.stderr.is_empty(), "{logs:?}");
    sleep(Duration::from_secs(1));
    let mut clean = q.compute(&["clean", "--older-than", "1s"]);
    let cleaned = clean.stdout(closed()).stderr(closed()).status().unwrap();
    assert!(cleaned.success(), "{cleaned}");
    assert!(jobs.iter().all(|(_, dir)| !dir.exists()));
    let mut again = q.compute(&["clean", &jobs[0].0]);
    let status = again.stderr(closed()).status().unwrap();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn an_interrupted_delivery_is_discarded_only_with_evidence() {
    use std::io::Write;
    let q = Queue::new("void");
    // A submission encoded as a scheduler sends it.
    let (_, local) = q.submit(&["--no-checkpoint", "--", "true"]);
    let data = fs::read(local.join("command")).unwrap();
    let id = "q-00000000000000000042";
    let dir = q.0.join(id);
    let verb = |args: &[&str]| q.compute(args).output().unwrap();
    let deliver = |key: &str| {
        let mut child = q
            .compute(&["queue-deliver", id, key, "here"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(&(data.len() as u64).to_be_bytes()).unwrap();
        pipe.write_all(&data).unwrap();
        drop(pipe);
        child.wait().unwrap().success()
    };
    let stage = |key: &str| fs::create_dir(q.0.join(format!(".upload-{key}"))).unwrap();
    let (lost, voided, partial, kept) = (
        "a".repeat(32),
        "b".repeat(32),
        "c".repeat(32),
        "d".repeat(32),
    );
    // Nothing shows that this queue ever saw the delivery.
    let poll = verb(&["queue-poll", id, &lost]);
    assert!(!poll.status.success(), "{poll:?}");
    // The staged input shows the delivery was interrupted before it
    // reached the queue, and it can no longer arrive late.
    stage(&voided);
    assert_eq!(verb(&["queue-poll", id, &voided]).stdout, b"absent\n");
    assert!(!q.0.join(format!(".upload-{voided}")).exists());
    assert!(!deliver(&voided));
    assert!(!dir.exists());
    // A copy that never joined the queue, as after a crash, is discarded.
    stage(&partial);
    assert!(deliver(&partial));
    fs::remove_file(q.0.join("pending").join(id)).unwrap();
    assert_eq!(verb(&["queue-poll", id, &partial]).stdout, b"absent\n");
    assert!(!dir.exists());
    // A stored delivery is never discarded.
    stage(&kept);
    assert!(deliver(&kept));
    let poll = verb(&["queue-poll", id, &kept]);
    assert!(poll.stdout.starts_with(b"pending"), "{poll:?}");
    assert!(dir.join("command").exists());
}

#[test]
fn orphans_that_exit_are_collected_while_the_job_runs() {
    let q = Queue::new("orphans");
    // Each subshell exits at once, so its sleep becomes the drain's orphan.
    let job = "for i in 1 2 3; do (sleep 0.1 &); done; touch started; \
               while ! test -f release; do sleep 0.05; done";
    let (_, dir) = q.submit(&["--no-checkpoint", "--", "sh", "-c", job]);
    let drain = q.drain();
    let zombies = || {
        let mut found = 0;
        for task in fs::read_dir(format!("/proc/{}/task", drain.id())).unwrap() {
            let children = fs::read_to_string(task.unwrap().path().join("children")).unwrap();
            for pid in children.split_whitespace() {
                let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
                found += usize::from(
                    stat.rsplit_once(") ")
                        .is_some_and(|(_, s)| s.starts_with('Z')),
                );
            }
        }
        found
    };
    wait_for("the job", || dir.join("work/started").exists());
    sleep(Duration::from_secs(1));
    // They have exited now. The drain looks about once a second, or less often
    // on a busy machine.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut left = zombies();
    while left > 0 && Instant::now() < deadline {
        sleep(Duration::from_millis(50));
        left = zombies();
    }
    fs::write(dir.join("work/release"), "").unwrap();
    exits(drain);
    assert_eq!(left, 0, "exited orphans were left uncollected");
}

#[test]
fn one_wait_follows_several_jobs() {
    let q = Queue::new("waits");
    let (ok, _) = q.submit(&["--no-checkpoint", "--", "true"]);
    let (bad, _) = q.submit(&["--no-checkpoint", "--", "sh", "-c", "exit 3"]);
    let gate = "while ! test -f release; do sleep 0.05; done; exit 4";
    let (held, held_dir) = q.submit(&["--no-checkpoint", "--", "sh", "-c", gate]);
    let drain = q.drain();
    let first = q.compute(&["wait", "--any", &held, &ok]).output().unwrap();
    assert_eq!(first.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(first.stdout).unwrap(),
        format!("{ok} completed\n")
    );
    let mut all = q
        .compute(&["wait", "--json", &held, &bad, &ok, &bad])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    sleep(Duration::from_millis(500));
    assert!(all.try_wait().unwrap().is_none());
    fs::write(held_dir.join("work/release"), "").unwrap();
    let all = all.wait_with_output().unwrap();
    exits(drain);
    // The first failure in the order given decides the status, not the
    // first to finish.
    assert_eq!(all.status.code(), Some(4));
    let records = String::from_utf8(all.stdout).unwrap();
    assert_eq!(records.lines().count(), 3, "{records}");
    for id in [&ok, &bad, &held] {
        let start = format!(r#"{{"id":"{id}""#);
        assert!(records.lines().any(|l| l.starts_with(&start)), "{records}");
    }
    let unknown = q
        .compute(&["wait", &ok, "q-00000000000000000000"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown job: q-0"));
    assert!(!q.compute(&["wait", "--any"]).status().unwrap().success());
}

#[test]
fn a_draining_worker_finishes_started_jobs_and_returns_the_rest() {
    use std::io::Write;
    use std::process::Stdio;
    let q = Queue::new("draining");
    let key = "a".repeat(32);
    let poll = |id: &str| String::from_utf8(q.run(&["queue-poll", id, &key]).stdout).unwrap();
    let wait = "touch started; while ! test -f finish; do sleep 0.05; done";
    let (_, running) = q.submit(&["--no-checkpoint", "--", "sh", "-c", wait]);
    let (moved, md) = q.submit(&["--no-checkpoint", "--", "touch", "ran"]);
    let (held, hd) = q.submit(&["--no-checkpoint", "--", "touch", "ran"]);
    q.run(&["pause", &held]);
    let drain = q.drain();
    wait_for("the first job", || running.join("work/started").exists());
    q.run(&["priority", &moved, "high"]);
    q.run(&["drain"]);
    for dir in [&md, &hd] {
        fs::write(dir.join("delivery"), &key).unwrap();
    }

    // A paused job stays until it is resumed, and the priority travels back.
    assert_eq!(poll(&held), "pending paused (manual)\n");
    assert_eq!(poll(&moved), "withdrawn high\n");
    assert_eq!(poll(&moved), "withdrawn high\n");
    assert!(!q.compute(&["retry", &moved]).status().unwrap().success());
    let status = String::from_utf8(q.run(&["status"]).stdout).unwrap();
    assert!(status.contains("Queue draining"), "{status}");
    assert!(status.contains(&format!("{moved}  withdrawn")), "{status}");
    let load = String::from_utf8(q.run(&["load"]).stdout).unwrap();
    assert!(load.contains("paused=1 draining=1"), "{load}");

    fs::write(running.join("work/finish"), "").unwrap();
    wait_for("the started job", || running.join("result").exists());
    assert_eq!(read(&running.join("result")), "completed");
    q.run(&["resume", &held]);
    sleep(Duration::from_millis(500));
    assert!(!hd.join("started").exists());
    assert_eq!(poll(&held), "withdrawn normal\n");
    exits(drain);
    assert!(!md.join("work/ran").exists() && !hd.join("work/ran").exists());
    // With no jobs left, the drain becomes a manual pause.
    assert!(!q.0.join("draining").exists());
    assert_eq!(read(&q.0.join("paused")), "");
    let status = String::from_utf8(q.run(&["status"]).stdout).unwrap();
    assert!(status.starts_with("Queue paused (manual)\n"), "{status}");
    let load = String::from_utf8(q.run(&["load"]).stdout).unwrap();
    assert!(load.contains("paused=1 draining=0"), "{load}");
    assert!(load.trim_end().ends_with(" pause=manual"), "{load}");

    q.run(&["queue-ack", &moved, &key]);
    q.run(&["clean", &moved]);
    assert!(!md.exists());
    // A later delivery of the same job replaces the copy left behind.
    let token = "b".repeat(32);
    fs::create_dir(q.0.join(format!(".upload-{token}"))).unwrap();
    let mut deliver = q
        .compute(&["queue-deliver", &held, &token])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let data = b"0\0touch\0ran\0";
    let mut stdin = deliver.stdin.take().unwrap();
    stdin.write_all(&(data.len() as u64).to_be_bytes()).unwrap();
    stdin.write_all(data).unwrap();
    drop(stdin);
    assert!(deliver.wait().unwrap().success());
    q.run(&["resume"]);
    assert!(!q.0.join("paused").exists());
    exits(q.drain());
    assert_eq!(read(&hd.join("result")), "completed");
    assert!(hd.join("work/ran").exists());
    // A worker with nothing to drain pauses at once.
    let drained = String::from_utf8(q.run(&["drain"]).stdout).unwrap();
    assert!(drained.starts_with("Queue paused"), "{drained}");
    assert!(q.0.join("paused").exists() && !q.0.join("draining").exists());
}

#[test]
fn a_draining_worker_keeps_a_job_between_two_attempts() {
    let q = Queue::new("attempts");
    let key = "a".repeat(32);
    let poll = |id: &str| String::from_utf8(q.run(&["queue-poll", id, &key]).stdout).unwrap();
    let submit = |args: &[&str]| {
        let (id, dir) = q.submit(&[args, &["--", "true"]].concat());
        fs::write(dir.join("delivery"), &key).unwrap();
        (id, dir)
    };
    let (fresh, _) = submit(&["--no-checkpoint"]);
    // As after a failed attempt, whose working tree the next one goes on in.
    let (failed, dir) = submit(&["--retries", "1", "--no-checkpoint"]);
    fs::write(dir.join("retries"), "1").unwrap();
    // As after a stop, with a checkpoint that only this worker has.
    let (stopped, dir) = submit(&[]);
    fs::write(dir.join("started"), "").unwrap();
    fs::create_dir_all(dir.join("compute/jobs/task")).unwrap();
    fs::write(dir.join("compute/jobs/task/ckpt.dmtcp"), "").unwrap();
    q.run(&["drain"]);
    assert_eq!(poll(&fresh), "withdrawn normal\n");
    assert_eq!(poll(&failed), "pending retrying\n");
    assert_eq!(poll(&stopped), "pending running / recovering\n");
    assert!(q.0.join("draining").exists());
}

/// `queue-reboot` with ARGS, which looks at the queue without a pause.
fn reboot(q: &Queue, args: &[&str]) -> Child {
    q.compute(&[&["queue-reboot"], args].concat())
        .env("COMPUTE_REBOOT_POLL", "0")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Its exit code and what it said.
fn ended(mut reboot: Child) -> (Option<i32>, String) {
    use std::io::Read;
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = reboot.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "timed out waiting for a reboot");
        sleep(Duration::from_millis(50));
    };
    let mut said = String::new();
    reboot.stdout.unwrap().read_to_string(&mut said).unwrap();
    (status.code(), said)
}

const GATE: &str = "touch started; while ! test -f finish; do sleep 0.05; done";

#[test]
fn a_reboot_waits_for_jobs_that_it_would_lose_and_starts_no_others() {
    let q = Queue::new("reboot");
    let key = "a".repeat(32);
    let (id, running) = q.submit(&["--no-checkpoint", "--", "sh", "-c", GATE]);
    let (moved, md) = q.submit(&["--no-checkpoint", "--", "touch", "ran"]);
    let (_, local) = q.submit(&["--no-checkpoint", "--", "touch", "ran"]);
    fs::write(md.join("delivery"), &key).unwrap();
    let mut drain = q.drain();
    wait_for("the first job", || started(&running));
    let waiting = reboot(&q, &[]);
    wait_for("the job's log", || {
        read(&running.join("log")).contains("would not survive the reboot")
    });
    // It drains, so a scheduler can take back what has not started.
    let load = String::from_utf8(q.run(&["load"]).stdout).unwrap();
    assert!(load.contains("paused=1 draining=1 "), "{load}");
    assert!(load.contains(" reboot=1"), "{load}");
    let status = String::from_utf8(q.run(&["status"]).stdout).unwrap();
    assert!(status.contains("Queue draining (for a reboot)"), "{status}");
    let poll = q.run(&["queue-poll", &moved, &key]).stdout;
    assert_eq!(poll, b"withdrawn normal\n");
    finish(&running);
    let (code, said) = ended(waiting);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains(&format!("Waiting for {id}")), "{said}");
    assert_eq!(read(&running.join("result")), "completed");
    // Nothing starts while the machine shuts down.
    sleep(Duration::from_secs(1));
    assert!(!local.join("started").exists());
    assert!(!q.0.join("paused").exists());
    // Another boot has another ID, and the worker goes on by itself.
    let lease = read(&q.0.join("rebooting"));
    let (_, until) = lease.split_once(' ').unwrap();
    fs::write(q.0.join("rebooting"), format!("earlier {until}")).unwrap();
    let status = String::from_utf8(q.run(&["status"]).stdout).unwrap();
    assert!(!status.contains("draining"), "{status}");
    wait_for("the other job", || local.join("result").exists());
    assert!(drain.wait().unwrap().success());
    assert_eq!(read(&local.join("result")), "completed");
}

#[test]
fn resuming_a_worker_calls_its_reboot_off() {
    let q = Queue::new("reboot-resume");
    let (_, running) = q.submit(&["--no-checkpoint", "--", "sh", "-c", GATE]);
    let drain = q.drain();
    wait_for("the job", || started(&running));
    let waiting = reboot(&q, &[]);
    wait_for("the drain", || q.0.join("rebooting").exists());
    let said = String::from_utf8(q.run(&["resume"]).stdout).unwrap();
    assert!(said.contains("does not reboot"), "{said}");
    let (code, said) = ended(waiting);
    assert_eq!(code, Some(1), "{said}");
    assert!(!q.0.join("rebooting").exists());
    let load = String::from_utf8(q.run(&["load"]).stdout).unwrap();
    assert!(load.contains("paused=0 draining=0"), "{load}");
    finish(&running);
    exits(drain);
    // An error is no decision against the reboot.
    assert_eq!(ended(reboot(&q, &["--deadline"])).0, Some(255));
}

#[test]
fn a_reboot_leaves_pauses_and_drains_that_someone_asked_for() {
    let q = Queue::new("reboot-paused");
    let (_, waiting) = q.submit(&["--no-checkpoint", "--", "touch", "ran"]);
    q.run(&["pause"]);
    q.run(&["drain"]);
    // The paused queue has no running job to wait for.
    assert_eq!(ended(reboot(&q, &[])).0, Some(0));
    assert!(q.0.join("paused").exists() && q.0.join("draining").exists());
    // As after the boot, only the reboot's own drain is over.
    fs::write(q.0.join("rebooting"), "earlier 1\n").unwrap();
    let status = String::from_utf8(q.run(&["status"]).stdout).unwrap();
    assert!(
        status.starts_with("Queue draining\nQueue paused (manual)\n"),
        "{status}"
    );
    let drain = q.drain();
    sleep(Duration::from_secs(1));
    assert!(!waiting.join("started").exists());
    q.run(&["resume"]);
    exits(drain);
    assert_eq!(read(&waiting.join("result")), "completed");
}

/// When this boot began, in seconds since the epoch.
fn booted() -> u64 {
    read(Path::new("/proc/stat"))
        .lines()
        .find_map(|line| line.strip_prefix("btime ")?.parse().ok())
        .unwrap()
}

#[test]
fn a_reboot_before_a_jobs_first_checkpoint_costs_it_a_try() {
    let q = Queue::new("reboot-first");
    let (_, last) = q.submit(&["--", "true"]);
    let (_, again) = q.submit(&["--retries", "1", "--", "true"]);
    for job in [&last, &again] {
        // As a shutdown leaves one that it could not save.
        fs::create_dir_all(job.join("compute/jobs/task")).unwrap();
        fs::write(job.join("started"), "").unwrap();
        fs::write(
            job.join("lost_at_reboot"),
            format!("earlier {}\n", booted()),
        )
        .unwrap();
    }
    let mut drain = q.drain();
    wait_for("the last try", || last.join("result").exists());
    assert_eq!(
        read(&last.join("result")),
        "failed (the worker rebooted for an update before the first checkpoint)"
    );
    wait_for("the next try", || again.join("failed-0").exists());
    assert_eq!(read(&again.join("retries")), "1");
    let _ = drain.kill();
    drain.wait().unwrap();
}

#[test]
fn a_reboot_waits_for_the_copy_that_belongs_to_a_checkpoint() {
    let q = Queue::new("reboot-paired");
    let (id, job) = q.submit(&["--", "true"]);
    let task = job.join("compute/jobs/task");
    let image = task.join("generation-1");
    fs::create_dir_all(&image).unwrap();
    fs::write(image.join("ckpt_a_1.dmtcp"), "image").unwrap();
    fs::write(task.join("paired"), "").unwrap();
    // As its drain does while it runs.
    fs::write(job.join("cores"), "").unwrap();
    let lock = fs::File::open(&job).unwrap();
    lock.lock().unwrap();
    let mut waiting = reboot(&q, &[]);
    wait_for("the request", || job.join("checkpoint").exists());
    assert!(waiting.try_wait().unwrap().is_none());
    std::os::unix::fs::symlink("generation-1", task.join("current")).unwrap();
    let (code, said) = ended(waiting);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains(&format!("Waiting for {id}")), "{said}");
}

#[test]
fn a_reboot_says_why_it_may_end_a_job_that_takes_checkpoints() {
    let q = Queue::new("reboot-unsaved");
    let (id, job) = q.submit(&["--", "true"]);
    // As its drain does while it runs.
    fs::write(job.join("cores"), "").unwrap();
    let lock = fs::File::open(&job).unwrap();
    lock.lock().unwrap();
    let (code, said) = ended(reboot(&q, &["--deadline", "1"]));
    assert_eq!(code, Some(0), "{said}");
    let why = format!("{id} may be lost, since it has saved no checkpoint yet");
    assert!(said.contains(&why), "{said}");
}

#[test]
fn a_reboot_that_is_no_longer_needed_is_called_off() {
    use std::os::unix::fs::symlink;
    let q = Queue::new("reboot-needless");
    let system = q.0.join("system");
    fs::create_dir(&system).unwrap();
    symlink("newer", system.join("kernel")).unwrap();
    let (_, running) = q.submit(&["--no-checkpoint", "--", "sh", "-c", GATE]);
    let drain = q.drain();
    wait_for("the job", || started(&running));
    let options = ["--system", system.to_str().unwrap()];
    let waiting = reboot(&q, &options);
    wait_for("the drain", || q.0.join("rebooting").exists());
    // As if someone went back to a system without another kernel.
    fs::remove_file(system.join("kernel")).unwrap();
    let (code, said) = ended(waiting);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("needs no reboot"), "{said}");
    assert!(!q.0.join("rebooting").exists());
    finish(&running);
    exits(drain);
}

#[test]
fn a_reboot_past_its_deadline_says_which_job_it_ends() {
    let q = Queue::new("reboot-deadline");
    let (id, running) = q.submit(&["--no-checkpoint", "--", "sh", "-c", GATE]);
    let mut drain = q.drain();
    wait_for("the job", || started(&running));
    let begun = Instant::now();
    let (code, said) = ended(reboot(&q, &["--deadline", "2"]));
    assert_eq!(code, Some(0), "{said}");
    assert!(begun.elapsed() >= Duration::from_secs(2));
    let why = format!("{id} is lost, since it has no checkpoints");
    assert!(said.contains(&why), "{said}");
    assert!(read(&running.join("log")).contains("at most 2 seconds"));
    // The machine goes down with the job.
    drain.kill().unwrap();
    drain.wait().unwrap();
    finish(&running);
    wait_for("the job to end", || {
        fs::File::open(&running).unwrap().try_lock().is_ok()
    });
    let mark = running.join("lost_at_reboot");
    let earlier = read(&mark);
    let (_, left) = earlier.split_once(' ').unwrap();
    // Pretend that this boot followed the reboot at once.
    let booted = booted();
    assert!(left.trim().parse::<u64>().unwrap() >= booted);
    fs::write(&mark, format!("earlier {booted}\n")).unwrap();
    fs::remove_file(q.0.join("rebooting")).unwrap();
    exits(q.drain());
    assert_eq!(
        read(&running.join("result")),
        "interrupted (the worker rebooted for an update)"
    );
}

#[test]
fn a_reboot_does_not_wait_for_a_job_that_runs_again_after_it() {
    let q = Queue::new("reboot-rerun");
    let (_, running) = q.submit(&["--rerun", "--", "sh", "-c", GATE]);
    let drain = q.drain();
    wait_for("the job", || started(&running));
    let (code, said) = ended(reboot(&q, &[]));
    assert_eq!(code, Some(0), "{said}");
    assert!(!said.contains("Waiting for"), "{said}");
    assert!(!running.join("lost_at_reboot").exists());
    fs::remove_file(q.0.join("rebooting")).unwrap();
    finish(&running);
    exits(drain);
    assert_eq!(read(&running.join("result")), "completed");
}

#[test]
fn a_reboot_does_not_wait_for_another_try_that_it_would_lose() {
    let q = Queue::new("reboot-retry");
    let script = "echo ran >> count; until test -e finish; do sleep 0.05; done; \
                  test $(wc -l < count) -ge 2";
    let options = ["--retries", "1", "--no-checkpoint", "--", "sh", "-c"];
    let (_, flaky) = q.submit(&[&options[..], &[script]].concat());
    let drain = q.drain();
    wait_for("the first try", || flaky.join("work/count").exists());
    // As while the worker waits for another job.
    let boot = read(Path::new("/proc/sys/kernel/random/boot_id"));
    let lease = format!("{} {} waiting\n", boot.trim(), u64::MAX);
    fs::write(q.0.join("rebooting"), lease).unwrap();
    finish(&flaky);
    // It would start at once otherwise.
    wait_for("the next try", || flaky.join("retries").exists());
    sleep(Duration::from_secs(1));
    assert_eq!(read(&flaky.join("work/count")).lines().count(), 1);
    fs::remove_file(q.0.join("rebooting")).unwrap();
    exits(drain);
    assert_eq!(read(&flaky.join("result")), "completed");
    assert_eq!(read(&flaky.join("work/count")).lines().count(), 2);
}

#[test]
fn a_reboot_waits_for_an_upgrade_that_runs() {
    use std::os::unix::fs::PermissionsExt;
    let q = Queue::new("reboot-upgrade");
    let bin = q.0.join("bin");
    fs::create_dir(&bin).unwrap();
    let state = q.0.join("state");
    fs::write(&state, "ActiveState=activating\n").unwrap();
    let systemctl = bin.join("systemctl");
    let script = format!("#!/bin/sh\ncat {}\n", state.display());
    fs::write(&systemctl, script).unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let reboot = || {
        q.compute(&["queue-reboot", "--after", "upgrade.service"])
            .args(["--deadline", "3"])
            .env("COMPUTE_REBOOT_POLL", "0")
            .env("PATH", &path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut waiting = reboot();
    sleep(Duration::from_secs(1));
    assert!(waiting.try_wait().unwrap().is_none());
    assert!(!q.0.join("rebooting").exists());
    // One that failed may have left the bootloader with the old system.
    fs::write(&state, "ExecMainStatus=1\nActiveState=failed\n").unwrap();
    let (code, said) = ended(waiting);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("upgrade failed"), "{said}");
    // The next one can also begin after the drain. The deadline goes on.
    fs::write(&state, "ActiveState=inactive\n").unwrap();
    let (id, running) = q.submit(&["--no-checkpoint", "--", "sh", "-c", GATE]);
    let mut drain = q.drain();
    wait_for("the job", || started(&running));
    let mut waiting = reboot();
    wait_for("the drain", || q.0.join("rebooting").exists());
    fs::write(&state, "ActiveState=activating\n").unwrap();
    sleep(Duration::from_secs(4));
    assert!(waiting.try_wait().unwrap().is_none());
    fs::write(&state, "ActiveState=inactive\n").unwrap();
    let (code, said) = ended(waiting);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("Waiting for an upgrade"), "{said}");
    assert_eq!(said.matches(&format!("Waiting for {id}")).count(), 1);
    assert!(said.contains(&format!("{id} is lost")), "{said}");
    let mark = running.join("lost_at_reboot");
    assert!(mark.exists());
    // Now it goes down, whatever anyone says.
    let resumed = String::from_utf8(q.run(&["resume"]).stdout).unwrap();
    assert!(resumed.contains("already reboots"), "{resumed}");
    assert!(q.0.join("rebooting").exists());
    // Unless something refuses the reboot.
    q.run(&["queue-reboot", "--refused"]);
    assert!(!q.0.join("rebooting").exists() && !mark.exists());
    // A mark from an earlier boot still explains how a job ends.
    fs::write(&mark, "earlier 1\n").unwrap();
    q.run(&["queue-reboot", "--refused"]);
    assert!(mark.exists());
    // The drain ends at once when an upgrade fails, whatever still runs.
    let waiting = reboot();
    wait_for("the drain", || q.0.join("rebooting").exists());
    fs::write(&state, "ExecMainStatus=1\nActiveState=failed\n").unwrap();
    assert_eq!(ended(waiting).0, Some(1));
    assert!(!q.0.join("rebooting").exists());
    finish(&running);
    drain.kill().unwrap();
    drain.wait().unwrap();
}

#[test]
fn a_reboot_waits_for_its_time_of_day() {
    let q = Queue::new("reboot-window");
    // An hour that is over, whatever the time.
    let clock = |ago: &str| {
        let output = Command::new("date").args(["-d", ago, "+%H:%M"]).output();
        String::from_utf8(output.unwrap().stdout).unwrap()
    };
    let window = format!(
        "{}-{}",
        clock("2 hours ago").trim(),
        clock("1 hour ago").trim()
    );
    let mut waiting = reboot(&q, &["--window", &window]);
    sleep(Duration::from_secs(1));
    assert!(waiting.try_wait().unwrap().is_none());
    assert!(!q.0.join("rebooting").exists());
    waiting.kill().unwrap();
    waiting.wait().unwrap();
    assert_eq!(ended(reboot(&q, &["--window", "00:00-24:00"])).0, Some(0));
}

#[test]
fn a_command_says_nothing_that_an_older_drain_does_not_know() {
    use std::io::Write;
    let q = Queue::new("older-drain");
    let id = "q-00000000000000000042";
    let token = "c".repeat(32);
    fs::create_dir(q.0.join(format!(".upload-{token}"))).unwrap();
    let mut deliver = q
        .compute(&["queue-deliver", id, &token])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let data = b"0 expected-disk=5000\0true\0";
    let mut stdin = deliver.stdin.take().unwrap();
    stdin.write_all(&(data.len() as u64).to_be_bytes()).unwrap();
    stdin.write_all(data).unwrap();
    drop(stdin);
    assert!(deliver.wait().unwrap().success());
    assert_eq!(
        fs::read(q.0.join(id).join("command")).unwrap(),
        b"0\0true\0"
    );
    let info = String::from_utf8(q.run(&["inspect", "--json", id]).stdout).unwrap();
    assert!(info.contains(r#""expected_disk_bytes":5000"#), "{info}");
}

#[test]
fn a_job_that_ended_just_before_its_drain_gets_its_result() {
    let q = Queue::new("ended");
    let (_, plain) = q.submit(&["--no-checkpoint", "--", "touch", "again"]);
    let (_, saved) = q.submit(&["--", "touch", "again"]);
    fs::write(plain.join("started"), "").unwrap();
    fs::write(plain.join("exit"), "0").unwrap();
    fs::create_dir_all(saved.join("compute/jobs/task")).unwrap();
    fs::write(saved.join("compute/jobs/task/finished"), "").unwrap();
    // Although nothing could start now.
    q.run(&["pause"]);
    exits(q.drain());
    for job in [plain, saved] {
        assert_eq!(read(&job.join("result")), "completed");
        assert!(!job.join("work/again").exists());
    }
}

/// Notes the ID of its process for each attempt.
const ATTEMPT: &str = "echo $$ >> attempts; test -e finish || exec sleep 300";

fn attempts(job: &Path) -> usize {
    read(&job.join("work/attempts")).lines().count()
}

/// Run JOB in a drain until its attempt number N, and kill the drain alone.
fn lose_drain(q: &Queue, job: &Path, n: usize) {
    let mut drain = q.drain();
    wait_for("the attempt", || attempts(job) == n);
    // The drain watches the job by then.
    wait_for("its running time", || job.join("runtime_ms").exists());
    drain.kill().unwrap();
    drain.wait().unwrap();
}

/// Kill the process of JOB's last attempt.
fn kill(job: &Path) {
    let attempts = read(&job.join("work/attempts"));
    let pid = attempts.lines().last().unwrap();
    let kill = Command::new("sh")
        .args(["-c", "kill -9 $0", pid])
        .status()
        .unwrap();
    assert!(kill.success());
}

#[test]
fn a_job_that_goes_on_from_its_own_files_runs_again_after_a_crash() {
    let q = Queue::new("rerun");
    let (id, again) = q.submit(&["--rerun", "--", "sh", "-c", ATTEMPT]);
    let (_, once) = q.submit(&["--no-checkpoint", "--", "sh", "-c", ATTEMPT]);
    // An older drain would not know the field.
    assert!(!read(&again.join("command")).contains("rerun"));
    let load = String::from_utf8(q.run(&["load"]).stdout).unwrap();
    assert!(load.contains(" reruns=1"), "{load}");
    let reruns = |id: &str| {
        let info = String::from_utf8(q.run(&["inspect", "--json", id]).stdout).unwrap();
        let (_, rest) = info.split_once(r#""reruns":"#).unwrap();
        rest.split([',', '}']).next().unwrap().to_owned()
    };
    assert_eq!(reruns(&id), "0");
    lose_drain(&q, &again, 1);
    finish(&again);
    finish(&once);
    kill(&again);
    exits(q.drain());
    assert_eq!(read(&again.join("result")), "completed");
    assert_eq!((attempts(&again), reruns(&id)), (2, "1".to_owned()));
    assert!(read(&again.join("log")).contains("so the command runs again"));
    let other = once.file_name().unwrap().to_str().unwrap();
    assert_eq!(reruns(other), "null");
}

#[test]
fn a_job_waits_until_its_last_attempt_has_ended() {
    let q = Queue::new("lingers");
    let (id, job) = q.submit(&["--no-checkpoint", "--", "sh", "-c", ATTEMPT]);
    lose_drain(&q, &job, 1);
    // Tests run without cgroups, so make one up that still holds processes.
    let group = q.0.join("workload");
    let events = |populated| fs::write(group.join("cgroup.events"), populated).unwrap();
    fs::create_dir(&group).unwrap();
    events("populated 1\n");
    let boot = read(Path::new("/proc/sys/kernel/random/boot_id"));
    let number = fs::metadata(&group).unwrap().ino();
    let record = format!("{} {number} {}", boot.trim(), group.display());
    fs::write(job.join("group"), record).unwrap();
    let drain = q.slot();
    let waiting = "waiting for the processes of the last attempt to end";
    wait_for("the wait", || read(&job.join("log")).contains(waiting));
    let status = || String::from_utf8(q.run(&["status", &id]).stdout).unwrap();
    let expected = "running (waiting for its last attempt to end)";
    assert!(status().contains(expected), "{}", status());
    // So does one between retries.
    fs::write(job.join("retries"), "1").unwrap();
    fs::rename(job.join("started"), job.join("ran")).unwrap();
    let expected = "retrying (waiting for its last attempt to end)";
    assert!(status().contains(expected), "{}", status());
    fs::rename(job.join("ran"), job.join("started")).unwrap();
    // The drain looks again several times meanwhile.
    sleep(Duration::from_secs(2));
    assert!(!job.join("result").exists());
    assert_eq!(read(&job.join("log")).matches(waiting).count(), 1);
    kill(&job);
    events("populated 0\n");
    exits(drain);
    let result = read(&job.join("result"));
    assert_eq!(result, "interrupted (checkpointing disabled)");
    assert!(!job.join("lingers").exists());
}

#[test]
fn a_planned_stop_is_no_fault_of_the_job() {
    let q = Queue::new("rerun-stops");
    let (_, job) = q.submit(&["--rerun", "--", "sh", "-c", ATTEMPT]);
    let runtime = q.0.join("runtime");
    fs::create_dir(&runtime).unwrap();
    let record = || {
        read(&job.join("rerun"))
            .rsplit_once(' ')
            .unwrap()
            .0
            .to_owned()
    };
    // systemd also runs ExecStop after a crash, without a main process.
    for (n, (main, counted)) in [(None, "1 1"), (Some("1"), "3 0"), (None, "5 2")]
        .into_iter()
        .enumerate()
    {
        let mut drain = q.compute(&["queue-drain"]);
        let mut drain = drain.env("COMPUTE_RUNTIME", &runtime).spawn().unwrap();
        wait_for("the attempt", || attempts(&job) == 2 * n + 1);
        let mut stop = Command::new(env!("CARGO_BIN_EXE_compute"));
        stop.arg("checkpoint-active")
            .env("COMPUTE_QUEUE_DIR", &q.0)
            .env("COMPUTE_RUNTIME", &runtime)
            .env_remove("MAINPID")
            .envs(main.map(|pid| ("MAINPID", pid)));
        assert!(stop.status().unwrap().success());
        drain.kill().unwrap();
        drain.wait().unwrap();
        kill(&job);
        fs::remove_file(runtime.join("stopping")).unwrap();
        // The next attempt writes the record of this one.
        lose_drain(&q, &job, 2 * n + 2);
        assert_eq!(record(), counted);
        kill(&job);
    }
}

#[test]
fn a_job_that_keeps_crashing_its_worker_ends() {
    let q = Queue::new("rerun-crashes");
    let (_, job) = q.submit(&["--rerun", "--retries", "5", "--", "sh", "-c", ATTEMPT]);
    for n in 1..=3 {
        lose_drain(&q, &job, n);
        kill(&job);
    }
    exits(q.drain());
    assert_eq!(
        read(&job.join("result")),
        "interrupted (3 times in a row in its first hour)"
    );
    assert_eq!(attempts(&job), 3);
}

#[test]
fn a_job_compute_cannot_start_is_retried_without_using_its_retries() {
    let q = Queue::new("unstartable");
    let key = "c".repeat(32);
    let (_, recovers) = q.submit(&["--no-checkpoint", "--", "touch", "ran"]);
    let (fails, never) = q.submit(&["--no-checkpoint", "--", "touch", "ran"]);
    let (returned, delivered) = q.submit(&["--no-checkpoint", "--", "touch", "ran"]);
    // A directory where the log belongs stops compute starting a job.
    for dir in [&recovers, &never, &delivered] {
        fs::create_dir(dir.join("log")).unwrap();
    }
    fs::write(delivered.join("delivery"), &key).unwrap();
    let drain = q.drain();
    wait_for("a failed start", || {
        read(&recovers.join("start_failures")) == "1"
    });
    let status = String::from_utf8(q.run(&["status"]).stdout).unwrap();
    assert!(
        status.contains("queued (could not start: Is a directory (os error 21))"),
        "{status}"
    );
    fs::remove_dir(recovers.join("log")).unwrap();
    wait_for("the next attempt", || recovers.join("result").exists());
    assert_eq!(read(&recovers.join("result")), "completed");
    assert!(!recovers.join("retries").exists());

    // The third failure ends a job that never ran.
    wait_for("the third failure", || never.join("result").exists());
    assert_eq!(
        q.compute(&["wait", &fails]).status().unwrap().code(),
        Some(125)
    );
    let record = String::from_utf8(q.run(&["inspect", "--json", &fails]).stdout).unwrap();
    assert!(
        record.contains(r#""state":"failed_to_start""#)
            && record.contains(r#""started":false,"start_error":"Is a directory (os error 21)""#),
        "{record}"
    );
    // A delivered job goes back to its scheduler instead.
    wait_for("the handback", || delivered.join("unstartable").exists());
    let reply = q.run(&["queue-poll", &returned, &key]).stdout;
    assert_eq!(
        String::from_utf8(reply).unwrap(),
        "unstartable normal Is a directory (os error 21)\n"
    );
    exits(drain);
    assert!(!never.join("work/ran").exists() && !delivered.join("work/ran").exists());
}

#[test]
fn a_shortage_does_not_lose_the_checkpoint_to_go_back_to() {
    let q = Queue::new("short-going-back");
    let runtime = q.0.join("runtime");
    fs::create_dir(&runtime).unwrap();
    let (_, dir) = q.submit(&["--", "true"]);
    let task = dir.join("compute/jobs/task");
    for number in [4, 5] {
        let generation = task.join(format!("generation-{number}"));
        fs::create_dir_all(&generation).unwrap();
        fs::write(generation.join("ckpt_true_1.dmtcp"), b"\x1f\x8b").unwrap();
    }
    let chosen = fs::metadata(task.join("generation-4/ckpt_true_1.dmtcp")).unwrap();
    let taken = chosen.modified().unwrap().duration_since(UNIX_EPOCH);
    let request = format!("4 {}", taken.unwrap().as_nanos());
    fs::write(dir.join("restore_from"), request).unwrap();
    let resume = |files| {
        let mut resume = q.limited(files, &["queue-task", "resume", "task"]);
        resume.current_dir(&dir).env("XDG_STATE_HOME", &dir);
        resume.env("COMPUTE_RUNTIME", &runtime);
        String::from_utf8(resume.output().unwrap().stderr).unwrap()
    };
    // With fewer, it cannot even lock the job or start. Files that the test
    // has inherited count too.
    let log = (4..32)
        .map(&resume)
        .find(|log| log.contains("go back") || log.contains("going back"))
        .unwrap();
    assert!(log.contains("cannot go back"), "{log}");
    assert!(read(&runtime.join("postponed")).contains("cannot go back"));
    assert!(dir.join("restore_from").exists() && task.join("generation-5").exists());
    let log = resume(1024);
    assert!(log.contains("going back to checkpoint 4"), "{log}");
    assert!(!dir.join("restore_from").exists());
    assert!(task.join("generation-4").exists() && !task.join("generation-5").exists());
}

#[test]
fn a_restore_that_cannot_begin_is_tried_again_with_the_same_checkpoint() {
    let q = Queue::new("postponed");
    let (bin, runtime) = (q.0.join("bin"), q.0.join("runtime"));
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&runtime).unwrap();
    let runs = |name: &str, mode| {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(mode)).unwrap();
    };
    // They run in the job's directory, which says how they fare.
    for (name, script) in [
        // The kernel kills the first to free memory.
        ("gzip", "test -e memory || kill -9 $$; ! test -e damaged"),
        (
            "cp",
            r#"for target; do :; done; mkdir "$target"; echo No space left >&2; exit 1"#,
        ),
        (
            "dmtcp_restart",
            r#"while [ "$1" != --port-file ]; do shift; done; echo 1 > "$2"
            while [ "$1" != --ckptdir ]; do shift; done
            for image; do :; done; echo "from ${image#"$2/"}"
            if test -s ../unready; then kill -9 $PPID; fi
            if test -e ../unready; then exit 1; fi; printf x >> "$2/resumed"
            while test -e ../hold; do sleep 0.1; done"#,
        ),
    ] {
        fs::write(bin.join(name), format!("#!/bin/sh\n{script}\n")).unwrap();
        runs(name, 0o755);
    }
    let drain = || {
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        q.compute(&["queue-drain"])
            .env("COMPUTE_RUNTIME", &runtime)
            .env("COMPUTE_READABLE", &bin)
            .env("PATH", path)
            .spawn()
            .unwrap()
    };
    // A job that DMTCP saved twice, with its files if PAIRED, and that waits
    // for the restore that tests its checkpoint. Only one without them gets as
    // far as its engine here: within Nix's sandbox, which has a Landlock domain
    // of its own, compute's does not allow moving the files into place.
    let saved = |paired| {
        let (id, dir) = q.submit(&["--", "sh", "-c", "exit 7"]);
        let task = dir.join("compute/jobs/task");
        let names = if paired {
            fs::create_dir_all(task.join("interrupted")).unwrap();
            fs::write(task.join("paired"), "").unwrap();
            std::os::unix::fs::symlink("a", task.join("current")).unwrap();
            ["previous", "a"]
        } else {
            ["generation-1", "generation-2"]
        };
        for name in names {
            fs::create_dir_all(task.join(name).join("work")).unwrap();
            fs::write(task.join(name).join("ckpt_sh_1.dmtcp"), b"\x1f\x8b").unwrap();
        }
        // A dump that did not finish has changed the job's clocks, so that the
        // first attempt only puts back those of the checkpoint.
        fs::write(task.join("clock"), "later").unwrap();
        fs::write(task.join(names[1]).join("clock"), "saved").unwrap();
        fs::write(task.join("cwd"), dir.join("work").to_str().unwrap()).unwrap();
        fs::write(task.join("interval"), "3600").unwrap();
        fs::write(task.join("resumed"), "").unwrap();
        fs::write(dir.join("started"), "").unwrap();
        fs::write(dir.join("preflight"), "testing").unwrap();
        // After so many, the next attempt is minutes away.
        fs::write(dir.join("start_failures"), "3").unwrap();
        (id, dir, task)
    };
    let (id, dir, task) = saved(true);
    fs::write(dir.join("work/later"), "").unwrap();
    let running = drain();
    // The next attempt then comes at once.
    let postponed = |dir: &Path, why: &str| {
        let later = dir.join("not_before");
        wait_for(why, || later.exists() || dir.join("result").exists());
        let error = read(&dir.join("start_error"));
        assert!(error.contains(why), "{error}: {}", read(&dir.join("log")));
        let status = String::from_utf8(q.run(&["status"]).stdout).unwrap();
        assert!(status.contains("(could not start: "), "{status}");
        // The scheduler announces this, since it can last.
        let fault = read(&dir.join("fault"));
        assert!(fault.contains(why), "{fault}");
        assert_eq!(read(&dir.join("preflight")), "testing");
        assert!(!dir.join("exit").exists());
        move || fs::remove_file(&later).unwrap()
    };
    let retry = postponed(&dir, "cannot test ckpt_sh_1.dmtcp");
    fs::write(dir.join("memory"), "").unwrap();
    retry();
    let _ = postponed(&dir, "No space left");
    // The copy can have the room of what an earlier restore replaced, and
    // leaves nothing of itself. The job's tree stays.
    assert!(!task.join("interrupted").exists() && !task.join("restored").exists());
    assert!(dir.join("work/later").exists());
    q.run(&["cancel", &id]);
    exits(running);

    // Nothing can run this, as if there were no memory for a process.
    std::os::unix::fs::symlink("nice", bin.join("nice")).unwrap();
    let (_, dir, _) = saved(false);
    fs::write(dir.join("memory"), "").unwrap();
    let running = drain();
    let retry = postponed(&dir, "symbolic links");
    fs::remove_file(bin.join("nice")).unwrap();
    // The one that runs can fail to run DMTCP in turn.
    runs("dmtcp_restart", 0o644);
    retry();
    let retry = postponed(&dir, "cannot run DMTCP");
    runs("dmtcp_restart", 0o755);
    fs::write(dir.join("hold"), "").unwrap();
    retry();
    // Once it runs, the delays would start over.
    wait_for("the job's return", || !dir.join("start_failures").exists());
    assert!(!dir.join("result").exists());
    fs::remove_file(dir.join("hold")).unwrap();
    wait_for("the restored job", || dir.join("result").exists());
    let log = read(&dir.join("log"));
    assert_eq!(read(&dir.join("result")), "completed", "{log}");
    assert!(log.contains("from generation-2/ckpt_sh_1.dmtcp"), "{log}");
    exits(running);

    // DMTCP could not restore the newest checkpoint of this one. That still
    // holds after an attempt that could not check the one before it.
    let (_, dir, task) = saved(false);
    fs::write(task.join("rejected"), "generation-2").unwrap();
    let running = drain();
    let retry = postponed(&dir, "cannot test ckpt_sh_1.dmtcp");
    fs::write(dir.join("memory"), "").unwrap();
    retry();
    exits(running);
    let log = read(&dir.join("log"));
    assert_eq!(read(&dir.join("result")), "completed", "{log}");
    assert!(log.contains("from generation-1/ckpt_sh_1.dmtcp"), "{log}");

    // DMTCP runs, and fails at first. Only a checkpoint that fails twice makes
    // way for the one before. The kernel can also kill the supervisor with it,
    // for the job's memory limit.
    for (killed, tries, last) in [(false, 1, 2), (false, 2, 1), (true, 1, 2), (true, 2, 1)] {
        let (_, dir, task) = saved(false);
        let (later, unready) = (dir.join("not_before"), dir.join("unready"));
        fs::write(dir.join("memory"), "").unwrap();
        fs::write(&unready, if killed { "killed" } else { "" }).unwrap();
        let running = drain();
        for n in 1..=tries {
            wait_for("a failed restore", || later.exists());
            let log = read(&dir.join("log"));
            let count = |text: &str| log.matches(text).count();
            let again = if killed { ", trying" } else { "trying it" };
            assert_eq!(count(&format!("{again} again in 30 seconds")), n, "{log}");
            let another = if killed { 0 } else { n - 1 };
            assert_eq!(count("trying another"), another, "{log}");
            let status = String::from_utf8(q.run(&["status"]).stdout).unwrap();
            assert!(status.contains("trying it once more)"), "{status}");
            if n == tries {
                fs::remove_file(&unready).unwrap();
            }
            fs::remove_file(&later).unwrap();
        }
        exits(running);
        let log = read(&dir.join("log"));
        assert_eq!(read(&dir.join("result")), "completed", "{log}");
        let from = format!("from generation-{last}/ckpt_sh_1.dmtcp\n");
        assert!(log.ends_with(&from), "{log}");
        assert_eq!(task.join("generation-2").exists(), last == 2, "{log}");
        assert!(!dir.join("restore-killed").exists());
    }

    // The last one left gets a second try too, and then the job fails.
    for (unready, waits) in [("", 1), ("killed", 2)] {
        let (_, dir, task) = saved(false);
        fs::remove_dir_all(task.join("generation-1")).unwrap();
        fs::write(dir.join("memory"), "").unwrap();
        fs::write(dir.join("unready"), unready).unwrap();
        let running = drain();
        for _ in 0..waits {
            wait_for("a failed restore", || dir.join("not_before").exists());
            fs::remove_file(dir.join("not_before")).unwrap();
        }
        exits(running);
        let (result, log) = (read(&dir.join("result")), read(&dir.join("log")));
        assert!(result.starts_with("failed (restore preflight"), "{result}");
        assert_eq!(log.matches("from generation-2").count(), 2, "{log}");
    }

    // No later attempt could do better with damaged checkpoints.
    let (_, dir, _) = saved(true);
    fs::write(dir.join("memory"), "").unwrap();
    fs::write(dir.join("damaged"), "").unwrap();
    exits(drain());
    let result = read(&dir.join("result"));
    assert!(result.starts_with("failed (restore preflight"), "{result}");
    assert!(!dir.join("start_error").exists());
}

#[test]
fn a_criu_checkpoint_counts_as_damaged_only_if_its_check_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let q = Queue::new("unchecked");
    let (_, dir) = q.submit(&["--criu", "--", "true"]);
    let (task, runtime) = (dir.join("compute/jobs/task"), dir.join("runtime"));
    fs::create_dir_all(&runtime).unwrap();
    for n in ["1", "2"] {
        let images = task.join("images").join(n);
        fs::create_dir_all(&images).unwrap();
        fs::write(images.join("core-1.img"), "").unwrap();
        fs::write(images.join("manifest"), "sum  core-1.img\n").unwrap();
    }
    fs::write(task.join("criu"), "").unwrap();
    std::os::unix::fs::symlink("images/2", task.join("current")).unwrap();
    let sum = dir.join("b2sum");
    // The kernel kills the first check to free memory.
    for (script, postponed) in [("kill -9 $$", true), ("exit 1", false)] {
        fs::write(&sum, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&sum, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
        let (keeper, _other) = std::os::unix::net::UnixStream::pair().unwrap();
        let resumed = q
            .compute(&["queue-task", "resume", "task"])
            .env("XDG_STATE_HOME", &dir)
            .env("COMPUTE_RUNTIME", &runtime)
            // It gets no further than to want its connection to the keeper.
            .env("COMPUTE_KEEPER", "0")
            .stdin(std::os::fd::OwnedFd::from(keeper))
            .env("PATH", path)
            .output()
            .unwrap();
        let said = String::from_utf8(resumed.stderr).unwrap();
        assert!(!resumed.status.success());
        let why = if postponed {
            "cannot check it"
        } else {
            "generation 2 is damaged"
        };
        assert!(said.contains(why), "{said}");
        assert_eq!(runtime.join("postponed").exists(), postponed, "{said}");
        let _ = fs::remove_file(runtime.join("postponed"));
        assert!(task.join("images/2").exists());
    }
}

#[test]
fn scheduler_owns_ids_and_holds_work() {
    let q = Queue::new("scheduler");
    let hub = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_compute"))
            .env("COMPUTE_QUEUE_DIR", &q.0)
            .env("COMPUTE_WORKERS", "desktop server")
            .arg("scheduler")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let id = hub(&[
        "submit",
        "--host",
        "desktop",
        "--no-checkpoint",
        "--",
        "true",
    ]);
    assert!(id.starts_with("q-") && !id.contains(':'));
    let dir = q.0.join(&id);
    assert_eq!(read(&dir.join("route")), "desktop 0");
    assert!(!q.0.join("pending").join(&id).exists());
    let record = hub(&["inspect", "--json", &id]);
    assert!(
        record.contains(r#""state":"waiting","status":"waiting for desktop""#)
            && record.contains(r#""started":false"#),
        "{record}"
    );
    hub(&["pause", &id]);
    hub(&["resume", &id]);
    assert!(hub(&["cancel", &id]).contains("cancelled"));
    assert!(hub(&["inspect", "--json", &id]).contains(r#""state":"cancelled""#));
    assert!(dir.join("finished_at").exists());
    fs::rename(dir.join("work"), dir.join("submitted")).unwrap();
    fs::write(dir.join("submitted/data"), "original").unwrap();
    fs::create_dir(dir.join("work")).unwrap();
    fs::write(dir.join("work/data"), "modified").unwrap();
    let next = hub(&["retry", &id]);
    assert_eq!(read(&q.0.join(&next).join("work/data")), "original");
    assert_ne!(next, id);
    assert_eq!(read(&q.0.join(&next).join("route")), "desktop 0");
    assert_eq!(hub(&["clean", &id]), id);
    assert!(!dir.exists() && q.0.join(&next).exists());
    // Worker controls name a configured worker, never "auto" or a job.
    for args in [
        &["drain", "auto"][..],
        &["drain", "laptop"],
        &["drain"],
        &["drain", &next],
        &["pause", "--host", "laptop"],
        &["resume", "--host", "laptop"],
        &["mode", "--host", "auto", "quiet"],
        &["pause", &next, "--host", "desktop"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_compute"))
            .env("COMPUTE_QUEUE_DIR", &q.0)
            .env("COMPUTE_WORKERS", "desktop server")
            .arg("scheduler")
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
    }
    assert!(!q.0.join("paused").exists());
}

#[test]
fn missing_scheduler_never_falls_back_to_a_worker() {
    let q = Queue::new("noscheduler");
    let output = Command::new(env!("CARGO_BIN_EXE_compute"))
        .env("COMPUTE_QUEUE_DIR", &q.0)
        .env_remove("COMPUTE_SCHEDULER")
        .args(["submit", "--", "true"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("COMPUTE_SCHEDULER"));
    assert_eq!(fs::read_dir(q.0.join("pending")).unwrap().count(), 0);
}

#[test]
fn a_job_between_retries_says_so() {
    let q = Queue::new("retrying");
    let (flaky, flaky_dir) = q.submit(&[
        "--retries",
        "1",
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "echo ran >> count; until test -e fail; do sleep 0.1; done; test $(wc -l < count) -ge 2",
    ]);
    let drain = q.drain();
    wait_for("first attempt", || flaky_dir.join("started").exists());
    let (_, urgent_dir) = q.submit(&[
        "--priority",
        "high",
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "until test -e finish; do sleep 0.1; done",
    ]);
    // The failed attempt frees the drain, which starts the urgent job first.
    fs::write(flaky_dir.join("work/fail"), "").unwrap();
    wait_for("urgent job", || urgent_dir.join("started").exists());
    // A scheduler would otherwise try to move it as a job still waiting to start.
    let status = String::from_utf8(q.run(&["status", &flaky]).stdout).unwrap();
    assert!(status.contains("retrying"), "{status}");
    let info = String::from_utf8(q.run(&["inspect", "--json", &flaky]).stdout).unwrap();
    assert!(info.contains(r#""state":"retrying""#), "{info}");
    fs::write(urgent_dir.join("work/finish"), "").unwrap();
    exits(drain);
    assert_eq!(read(&flaky_dir.join("result")), "completed");
    assert_eq!(read(&flaky_dir.join("work/count")).lines().count(), 2);
}

#[test]
fn disk_pressure_blocks_admission_and_suspends_without_dumping() {
    use std::os::unix::fs::PermissionsExt;
    let q = Queue::new("disk");
    let submit = |capacity: &str| {
        q.compute(&["submit", "--no-checkpoint", "--disk", "1", "--", "true"])
            .env("COMPUTE_CAPACITY", capacity)
            .output()
            .unwrap()
    };
    let link = q.0.join("link");
    std::os::unix::fs::symlink(&q.0, &link).unwrap();
    let at =
        |dir: &std::path::Path| format!("diskReserve=0\ndiskReserveAt=999999999 {}", dir.display());
    for capacity in ["diskReserve=999999999".into(), at(&q.0), at(&link)] {
        let result = submit(&capacity);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("disk space"));
    }
    let (id, dir) = q.submit(&[
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "until test -e finish; do sleep 0.1; done",
    ]);
    let stat = q.0.join("stat");
    let sh = Command::new("sh")
        .args(["-c", "command -v sh"])
        .output()
        .unwrap();
    fs::write(
        &stat,
        format!(
            "#!{}\nif test -e \"$LOW\"; then echo 4096 100000 0; else echo 4096 100000 90000; fi\n",
            String::from_utf8(sh.stdout).unwrap().trim()
        ),
    )
    .unwrap();
    fs::set_permissions(&stat, fs::Permissions::from_mode(0o755)).unwrap();
    let low = q.0.join("low");
    let path = format!("{}:{}", q.0.display(), std::env::var("PATH").unwrap());
    let drain = q
        .compute(&["queue-drain"])
        .env("LOW", &low)
        .env("PATH", &path)
        .spawn()
        .unwrap();
    wait_for("start", || dir.join("started").exists());
    fs::write(&low, "").unwrap();
    wait_for("disk hold", || {
        fs::read_to_string(dir.join("log"))
            .unwrap_or_default()
            .contains("disk reserve")
    });
    // A scheduler moves only jobs that wait to start, so a job that has
    // run says something else.
    let status = q
        .compute(&["status", &id])
        .env("LOW", &low)
        .env("PATH", &path)
        .output()
        .unwrap();
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(
        status.contains("waiting for disk space to continue"),
        "{status}"
    );
    fs::write(dir.join("work/finish"), "").unwrap();
    sleep(Duration::from_millis(300));
    assert!(!dir.join("result").exists());
    fs::remove_file(low).unwrap();
    exits(drain);
    assert_eq!(read(&dir.join("result")), "completed");
}

#[test]
fn a_transfer_keeps_the_space_that_it_still_needs() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    let q = Queue::new("transfers");
    let ledger = q.0.join("transfers");
    fs::create_dir_all(ledger.join("worker")).unwrap();
    // 400 MB are free on every filesystem.
    let stat = q.0.join("stat");
    let sh = Command::new("sh")
        .args(["-c", "command -v sh"])
        .output()
        .unwrap();
    let sh = String::from_utf8(sh.stdout).unwrap();
    fs::write(&stat, format!("#!{}\necho 1000 999999 400000\n", sh.trim())).unwrap();
    fs::set_permissions(&stat, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", q.0.display(), std::env::var("PATH").unwrap());
    let probe = |args: &[&str]| {
        let mut cmd = q.compute(&[&["queue-space", "queue"], args].concat());
        cmd.env("COMPUTE_TRANSFERS", &ledger)
            .env("PATH", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        cmd.spawn().unwrap()
    };
    let answer = |child: &mut Child| -> u64 {
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        line.trim().parse().unwrap()
    };
    let free = || {
        let mut child = probe(&[]);
        let free = answer(&mut child);
        exits(child);
        free
    };
    assert_eq!(free(), 400_000_000);
    let key = |c: &str| c.repeat(32);
    let mut first = probe(&["hold", &key("a"), "300000000"]);
    assert_eq!(answer(&mut first), 400_000_000);
    assert_eq!(free(), 100_000_000);
    // One that does not fit beside it holds nothing and ends at once.
    let mut second = probe(&["hold", &key("b"), "200000000"]);
    assert_eq!(answer(&mut second), 100_000_000);
    exits(second);
    let mut third = probe(&["hold", &key("c"), "60000000"]);
    assert_eq!(answer(&mut third), 100_000_000);
    assert_eq!(free(), 40_000_000);
    // A job waits for the space too.
    let submit = |disk: &str| {
        q.compute(&["submit", "--no-checkpoint", "--disk", disk, "--", "true"])
            .env("COMPUTE_TRANSFERS", &ledger)
            .env("PATH", &path)
            .output()
            .unwrap()
    };
    assert!(!submit("50000000").status.success());
    assert!(submit("30000000").status.success());
    // Nor does a transfer take what a queued job asked for, although that job
    // could not start beside it.
    let mut fourth = probe(&["hold", &key("d"), "20000000"]);
    assert_eq!(answer(&mut fourth), 10_000_000);
    exits(fourth);
    // A claim outlives neither its sender nor its own process. The queued job
    // keeps what it asked for.
    first.stdin.take().unwrap().write_all(b"\n").unwrap();
    exits(first);
    assert_eq!(free(), 310_000_000);
    third.kill().unwrap();
    third.wait().unwrap();
    assert_eq!(free(), 370_000_000);
}

#[test]
fn inputs_that_the_scheduler_dropped_go_last_under_pressure() {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    let q = Queue::new("released");
    let deliver = |id: &str, digit: &str, extra: &[&str]| {
        let key = digit.repeat(32);
        let upload = q.0.join(format!(".upload-{key}"));
        fs::create_dir(&upload).unwrap();
        fs::write(upload.join("input"), "data").unwrap();
        q.run(&["queue-keep", id, &key]);
        let mut child = q
            .compute(&[&["queue-deliver", id, &key, "here"], extra].concat())
            .env("COMPUTE_CAPACITY", "diskBackend=auto")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(&7u64.to_be_bytes()).unwrap();
        pipe.write_all(b"0\0true\0").unwrap();
        drop(pipe);
        assert!(child.wait().unwrap().success());
        q.0.join(id)
    };
    let (kept, shared) = ("q-00000000000000000051", "q-00000000000000000052");
    let job = deliver(kept, "a", &[kept]);
    deliver(shared, "b", &[]);
    // Only a queue on Btrfs makes a promise.
    let native = job.join("work").metadata().unwrap().ino() == 256;
    assert_eq!(job.join("keeps_inputs").exists(), native);
    fs::write(job.join("keeps_inputs"), kept).unwrap();
    let input = |id: &str| q.0.join(format!(".input-{id}/tree/input")).exists();
    assert!(input(kept) && input(shared));
    let reclaim = |policy: &str| {
        let mut cmd = q.compute(&["queue-reclaim"]);
        assert!(
            cmd.env("COMPUTE_CAPACITY", policy)
                .status()
                .unwrap()
                .success()
        );
    };
    reclaim("");
    assert!(input(kept) && input(shared));
    // What others can send again may have freed enough.
    reclaim("diskReserve=999999999");
    assert!(input(kept) && !input(shared));
    reclaim("diskReserve=999999999");
    assert!(!input(kept));
}

#[test]
fn only_collected_redundant_data_is_reclaimed_under_pressure() {
    let q = Queue::new("reclaim");
    let (id, job) = q.submit(&["--no-checkpoint", "--", "true"]);
    let reclaim = || {
        assert!(
            q.compute(&["queue-reclaim"])
                .env("COMPUTE_CAPACITY", "diskReserve=999999999")
                .status()
                .unwrap()
                .success()
        )
    };
    fs::write(job.join("delivery"), "test").unwrap();
    fs::write(job.join("result"), "completed").unwrap();
    fs::remove_file(q.0.join("pending").join(id)).unwrap();
    reclaim();
    assert!(job.join("work").exists());
    fs::write(job.join("collected"), "").unwrap();
    let lock = fs::File::open(&job).unwrap();
    lock.lock().unwrap();
    reclaim();
    assert!(job.join("work").exists());
    drop(lock);
    reclaim();
    assert!(!job.join("work").exists());
    assert!(job.join("delivery").exists());
    assert!(job.join("result").exists());
}

#[test]
fn a_job_may_leave_a_tree_deeper_than_files_can_be_open() {
    use std::os::unix::fs::{DirBuilderExt, symlink};
    let q = Queue::new("deep");
    // More levels than descriptors, and later a path that is too long to open.
    let limited = |args: &[&str]| q.limited(128, args).output().unwrap();
    let (id, dir) = q.submit(&["--no-checkpoint", "--", "true"]);
    let outside = q.0.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("record"), "kept").unwrap();
    let chain = |top: &Path| {
        let bottom = top.join("d/".repeat(1500));
        fs::create_dir_all(&bottom).unwrap();
        fs::write(bottom.join("data"), "12345").unwrap();
        bottom
    };
    let bottom = chain(&dir.join("work"));
    symlink(&outside, bottom.join("link")).unwrap();
    // An empty one on every level where it could be moved.
    for level in 0..100 {
        let empty = dir.join("work").join("d/".repeat(level)).join("empty");
        fs::DirBuilder::new().mode(0o555).create(empty).unwrap();
    }
    // As an interrupted removal, or a job, could leave them.
    fs::write(dir.join(".removed-1"), "").unwrap();
    fs::create_dir_all(dir.join(".removed-2/nested")).unwrap();
    fs::write(dir.join("result"), "completed").unwrap();
    fs::remove_file(q.0.join("pending").join(&id)).unwrap();
    let size = limited(&["queue-space", &id]);
    assert_eq!(size.stdout, b"5\n", "{size:?}");
    assert_eq!(size.stderr, b"", "{size:?}");
    let other = q.0.join("other");
    chain(&other);
    fs::rename(&other, bottom.join("longer")).unwrap();
    let size = limited(&["queue-space", &id]);
    assert_eq!(size.stdout, b"5\n", "{size:?}");
    let said = String::from_utf8_lossy(&size.stderr);
    assert!(said.contains("cannot be read"), "{said}");
    let cleaned = limited(&["clean", &id]);
    assert!(cleaned.status.success(), "{cleaned:?}");
    assert!(!dir.exists());
    assert_eq!(read(&outside.join("record")), "kept");
}

#[test]
fn kept_inputs_go_with_what_an_interrupted_removal_left() {
    let q = Queue::new("retired");
    // The filesystem decides which of the two is listed first.
    let names: Vec<_> = (71..79)
        .map(|n| (n, format!(".input-q-{n:020}")))
        .flat_map(|(n, name)| {
            let left = format!("{name}.removed");
            if n % 2 == 0 {
                [left, name]
            } else {
                [name, left]
            }
        })
        .collect();
    for name in &names {
        fs::create_dir_all(q.0.join(name).join("tree")).unwrap();
    }
    let output = q
        .compute(&["queue-reclaim"])
        .env("COMPUTE_CAPACITY", "diskReserve=999999999")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(names.iter().all(|name| !q.0.join(name).exists()));
}

#[test]
fn a_job_cannot_close_its_directory_to_its_worker() {
    // Root may do everything here, so only other users see a difference.
    let q = Queue::new("closed");
    let close = "chmod 0 ../log ../report ../command && chmod 0 ..";
    let (ended, done) = q.submit(&["--no-checkpoint", "--", "sh", "-c", close]);
    let stay = format!("{close} && exec sleep 600");
    let (running, held) = q.submit(&["--no-checkpoint", "--", "sh", "-c", &stay]);
    let drain = q.drain();
    wait_for("the first result", || {
        read(&done.join("result")) == "completed"
    });
    assert!(fs::read(done.join("log")).is_ok() && fs::read(done.join("report")).is_ok());
    q.run(&["clean", &ended]);
    assert!(!done.exists());
    // The other can still be stopped.
    wait_for("the second job", || held.join("started").exists());
    sleep(Duration::from_millis(500));
    wait_for("its directory", || {
        fs::read(held.join("command")).is_ok() && fs::read(held.join("log")).is_ok()
    });
    q.run(&["cancel", &running]);
    exits(drain);
    assert_eq!(read(&held.join("result")), "cancelled");
}

#[test]
fn a_job_that_closed_its_directory_keeps_no_other_from_starting() {
    use std::os::unix::fs::PermissionsExt;
    let close = |path: PathBuf, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let q = Queue::new("closed-start");
    // The drain that ran them died before it could take anything back.
    let jobs = [(); 3].map(|()| q.submit(&["--no-checkpoint", "--", "true"]).1);
    for dir in &jobs {
        fs::write(dir.join("started"), "").unwrap();
    }
    close(jobs[0].join("command"), 0);
    close(jobs[1].clone(), 0o600);
    close(jobs[2].clone(), 0);
    let (_, other) = q.submit(&["--no-checkpoint", "--", "true"]);
    q.run(&["queue-drain"]);
    for dir in jobs.iter().chain([&other]) {
        assert!(dir.join("result").exists(), "{}", dir.display());
    }
    assert_eq!(read(&other.join("result")), "completed");
}

#[test]
fn a_job_that_made_its_tree_read_only_can_run_again() {
    let q = Queue::new("closed-tree");
    let (id, dir) = q.submit(&["--no-checkpoint", "--", "chmod", "a-w", "."]);
    q.run(&["queue-drain"]);
    assert_eq!(read(&dir.join("result")), "completed");
    let again = String::from_utf8(q.run(&["retry", &id]).stdout).unwrap();
    q.run(&["queue-drain"]);
    let result = q.0.join(again.trim()).join("result");
    assert_eq!(read(&result), "completed");
}

#[test]
fn a_tree_that_cannot_be_removed_keeps_no_other_from_it() {
    use std::os::unix::fs::PermissionsExt;
    let q = Queue::new("stubborn");
    let [(first, stubborn), (_, other), (_, last)] =
        [(); 3].map(|()| q.submit(&["--no-checkpoint", "--", "true"]));
    for dir in [&stubborn, &other, &last] {
        let id = dir.file_name().unwrap();
        fs::write(dir.join("result"), "completed").unwrap();
        fs::remove_file(q.0.join("pending").join(id)).unwrap();
    }
    for dir in [&stubborn, &other] {
        fs::write(dir.join("delivery"), "").unwrap();
        fs::write(dir.join("collected"), "").unwrap();
    }
    // Nobody but root could open the last to lock it.
    fs::set_permissions(&last, fs::Permissions::from_mode(0o300)).unwrap();
    // Removal opens a few directories at once, here more than it may.
    let deep = stubborn.join("work").join("d/".repeat(50));
    fs::create_dir_all(&deep).unwrap();
    let output = q
        .limited(40, &["queue-reclaim"])
        .env("COMPUTE_CAPACITY", "diskReserve=999999999")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains(&format!("{first}/work")), "{said}");
    assert!(deep.exists() && !other.join("work").exists());
    sleep(Duration::from_secs(1));
    let output = q
        .limited(40, &["clean", "--older-than", "1s"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains(&format!("files of {first} are left")),
        "{said}"
    );
    // The others are gone, and what is left of the first goes later.
    assert!([&stubborn, &other, &last].iter().all(|dir| !dir.exists()));
    let left = || {
        let entries = fs::read_dir(&q.0).unwrap().flatten();
        let mut names = entries.map(|entry| entry.file_name().into_string().unwrap());
        names.find(|name| name.starts_with(&format!(".cleaned-{first}.")))
    };
    let name = left().unwrap();
    // Unless its removal still goes on, which holds its lock.
    let lock = fs::File::open(q.0.join(&name)).unwrap();
    lock.lock().unwrap();
    q.run(&["queue-reclaim"]);
    assert_eq!(left(), Some(name));
    drop(lock);
    q.run(&["queue-reclaim"]);
    assert_eq!(left(), None);
}

#[test]
fn a_running_job_can_be_fetched_from_a_stable_copy() {
    let q = Queue::new("snapshot");
    let script =
        "echo half > partial; while ! test -f finish; do sleep 0.05; done; echo whole > partial";
    let (id, dir) = q.submit(&["--no-checkpoint", "--", "sh", "-c", script]);
    let drain = q.drain();
    wait_for("the job", || read(&dir.join("work/partial")) == "half\n");
    let early = q.0.with_extension("early");
    q.run(&["fetch", "--snapshot", &id, early.to_str().unwrap()]);
    assert_eq!(read(&early.join("partial")), "half\n");
    // The copy beside the queue is gone once fetched.
    assert!(!q.0.join(format!(".snapshot-{id}")).exists());
    fs::write(dir.join("work/finish"), "").unwrap();
    exits(drain);
    let late = q.0.with_extension("late");
    q.run(&["fetch", "--snapshot", &id, late.to_str().unwrap()]);
    assert_eq!(read(&late.join("partial")), "whole\n");
    for copy in [early, late] {
        fs::remove_dir_all(copy).unwrap();
    }
    // A working tree replaced by a symlink is never followed.
    let (other, odir) = q.submit(&["--no-checkpoint", "--", "true"]);
    fs::remove_dir_all(odir.join("work")).unwrap();
    std::os::unix::fs::symlink(dir.join("work"), odir.join("work")).unwrap();
    assert!(!q.compute(&["snapshot", &other]).status().unwrap().success());
    assert!(!q.0.join(format!(".snapshot-{other}")).exists());
}

#[test]
fn a_job_that_has_not_finished_has_no_result_to_fetch() {
    let q = Queue::new("unfinished");
    let target = q.0.with_extension("fetched");
    let refused = |id: &str, why: &str| {
        let fetch = ["fetch", id, target.to_str().unwrap()];
        let output = q.compute(&fetch).output().unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(why), "{error}");
        assert!(!target.exists());
    };
    let (id, dir) = q.submit(&["--no-checkpoint", "--", "sh", "-c", GATE]);
    refused(&id, "--snapshot");
    let drain = q.drain();
    wait_for("the job", || started(&dir));
    refused(&id, "--snapshot");
    refused("q-00000000000000000001", "unknown job");
    finish(&dir);
    exits(drain);
    q.run(&["fetch", &id, target.to_str().unwrap()]);
    assert!(target.join("started").exists());
    fs::remove_dir_all(target).unwrap();
}

impl Queue {
    fn central(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_compute"))
            .env("COMPUTE_QUEUE_DIR", &self.0)
            .env("COMPUTE_CAPACITY", "")
            .env("COMPUTE_WORKERS", "desktop server")
            .arg("scheduler")
            .args(args)
            .output()
            .unwrap()
    }
    fn hub(&self, args: &[&str]) -> String {
        let output = self.central(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }
}

#[test]
fn jobs_that_end_before_they_reach_a_worker_are_announced() {
    let q = Queue::new("unplaced");
    let submit = |args: &[&str]| q.hub(&[&["submit", "--notify"], args, &["--", "true"]].concat());
    let first = submit(&["--name", "first"]);
    let after = submit(&["--name", "after", "--after", &first]);
    let array = submit(&["--name", "array", "--array", "0-1", "--after", &after]);
    let (one, other) = array.split_once('\n').unwrap();
    for id in [&first, &after, one, other] {
        fs::create_dir_all(q.0.join(id).join("roots")).unwrap();
    }
    for id in [&first, one, other] {
        q.hub(&["cancel", id]);
    }
    // A cancel tells of the job itself, and a pass does not repeat that.
    assert_eq!(q.hub(&["events"]).lines().count(), 4);
    q.dispatch_held();
    q.dispatch_held();
    let events = q.hub(&["events", "--json"]);
    let told = |title: &str, notify: bool| {
        let title = format!(r#""notify":{notify},"title":"{title}""#);
        assert_eq!(events.matches(&title).count(), 1, "{title}: {events}");
    };
    told("first was cancelled", false);
    told("after did not run", true);
    told("array[0] was cancelled", false);
    told("array[1] was cancelled", false);
    let arrays = events.matches(r#""event":"array-finished""#).count();
    assert_eq!((arrays, events.lines().count()), (1, 5), "{events}");
    let stats = q.hub(&["stats", "--json"]);
    assert!(stats.contains(r#""jobs":4"#), "{stats}");
    for id in [&first, &after, one, other] {
        let dir = q.0.join(id);
        assert!(!dir.join("route").exists() && !dir.join("roots").exists());
        q.hub(&["clean", id]);
    }
}

#[test]
fn a_cancel_that_was_interrupted_is_announced_by_the_next_pass() {
    let q = Queue::new("cancel-interrupted");
    let id = q.hub(&["submit", "--", "true"]);
    fs::write(q.0.join(&id).join("result"), "cancelled").unwrap();
    q.dispatch_held();
    q.dispatch_held();
    assert_eq!(q.hub(&["events"]).matches("was cancelled").count(), 1);
    q.hub(&["clean", &id]);
}

#[test]
fn a_cancel_waits_until_the_array_is_submitted() {
    let q = Queue::new("cancel-submitting");
    let array = q.hub(&["submit", "--array", "0-1", "--", "true"]);
    let (one, other) = array.split_once('\n').unwrap();
    // Go back to when only the first element was there.
    let submission = fs::File::open(&q.0).unwrap();
    submission.lock().unwrap();
    let later = q.0.join("later");
    fs::rename(q.0.join(other), &later).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| q.hub(&["cancel", one]));
        sleep(Duration::from_millis(500));
        fs::rename(&later, q.0.join(other)).unwrap();
        submission.unlock().unwrap();
    });
    let events = q.hub(&["events", "--json"]);
    assert_eq!(events.matches("array-finished").count(), 0, "{events}");
    q.hub(&["cancel", other]);
    let events = q.hub(&["events", "--json"]);
    assert_eq!(events.matches("array-finished").count(), 1, "{events}");
}

#[test]
fn arrays_expand_once_and_deliver_independent_indices() {
    use std::io::Write;
    let hub = Queue::new("array");
    let worker = Queue::new("elements");
    for bad in ["3-2", "1-10001", "abc", "-1", "1.5-2", "2-"] {
        assert!(
            !hub.central(&["submit", "--array", bad, "--", "true"])
                .status
                .success()
        );
    }
    let input = hub.0.join("dataset");
    fs::create_dir(&input).unwrap();
    fs::write(input.join("value"), "original").unwrap();
    let list = hub.hub(&[
        "submit",
        "--name",
        "samples",
        "--array",
        "0-2",
        "--input",
        input.to_str().unwrap(),
        "--no-checkpoint",
        "--",
        "sh",
        "-c",
        "echo $COMPUTE_ARRAY_INDEX > index",
    ]);
    let ids: Vec<_> = list.lines().collect();
    assert_eq!(ids.len(), 3);
    for (i, id) in ids.iter().enumerate() {
        let dir = hub.0.join(id);
        assert_eq!(read(&dir.join("work/value")), "original");
        fs::write(dir.join("work/value"), "changed").unwrap();
        let json = hub.hub(&["inspect", id, "--json"]);
        assert!(json.contains(&format!("\"array_index\":{i}")));
        assert!(json.contains(&format!("\"array_id\":\"{}\"", ids[0])));
        let data = fs::read(dir.join("command")).unwrap();
        let token = format!("{i:032x}");
        fs::create_dir(worker.0.join(format!(".upload-{token}"))).unwrap();
        let mut child = worker
            .compute(&["queue-deliver", id, &token, "desktop"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(&(data.len() as u64).to_be_bytes()).unwrap();
        pipe.write_all(&data).unwrap();
        drop(pipe);
        assert!(child.wait().unwrap().success());
    }
    exits(worker.drain());
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(
            read(&worker.0.join(id).join("work/index")).trim(),
            i.to_string()
        );
    }
    hub.hub(&["cancel", ids[1]]);
    let retry = hub.hub(&["retry", ids[1]]);
    assert_eq!(retry.lines().count(), 1);
    assert!(
        hub.hub(&["inspect", &retry, "--json"])
            .contains("\"array_index\":1")
    );
}

#[test]
fn an_upload_goes_by_the_last_inputs_from_the_same_place() {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    let hub = Queue::new("resembling");
    let ask = |key: &str, source: &str| {
        let output = hub
            .compute(&["scheduler-space", "queue", "hold", key, "4", source])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().contains("basis")
    };
    let hold = |key: &str, rest: &[&str]| {
        let mut child = hub
            .compute(&[&["queue-hold", "auto", "0", key], rest].concat())
            .env("COMPUTE_WORKERS", "desktop")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(&7u64.to_be_bytes()).unwrap();
        pipe.write_all(b"0\0true\0").unwrap();
        drop(pipe);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let (here, there) = ("0123456789abcdef", "fedcba9876543210");
    let [first, second, third] = ["a", "b", "c"].map(|digit| digit.repeat(32));
    let path = |kind: &str, key: &str| hub.0.join(format!(".{kind}-{key}"));
    assert!(!ask(&first, here));
    fs::create_dir(path("upload", &first)).unwrap();
    fs::write(path("upload", &first).join("input"), "data").unwrap();
    let job = hold(&first, &[&format!("from={here}")]);
    let input = hub.0.join(&job).join("work/input");
    // Another directory, or none at all, has nothing to go by.
    assert!(!ask(&second, there) && !ask(&second, "../../etc"));
    assert!(!path("offer", &second).exists());
    assert!(ask(&second, here));
    let basis = path("offer", &second).join("input");
    assert_eq!(read(&basis), "data");
    // A Btrfs subvolume shares its data in another way.
    if input.parent().unwrap().metadata().unwrap().ino() != 256 {
        assert_eq!(
            basis.metadata().unwrap().ino(),
            input.metadata().unwrap().ino()
        );
    }
    // The job that gets the upload removes what it went by.
    fs::create_dir(path("upload", &second)).unwrap();
    fs::hard_link(&basis, path("upload", &second).join("input")).unwrap();
    let next = hold(&second, &[&format!("from={here}")]);
    assert!(!path("offer", &second).exists());
    // A fork is as good as the job it copies, even once that is gone.
    let fork = hold(&next, &[]);
    for id in [&job, &next] {
        hub.hub(&["cancel", id]);
        hub.hub(&["clean", id]);
    }
    assert!(ask(&third, here));
    assert_eq!(read(&path("offer", &third).join("input")), "data");
    // An upload that failed leaves this behind for a day.
    assert!(hub.0.join(&fork).join("work/input").exists());
}

#[test]
fn a_worker_copies_kept_inputs_for_an_upload_that_resembles_them() {
    use std::os::unix::fs::MetadataExt;
    let worker = Queue::new("resembled");
    let origin = "q-00000000000000000061";
    let [first, second] = ["a", "b"].map(|digit| digit.repeat(32));
    let upload = worker.0.join(format!(".upload-{first}"));
    fs::create_dir(&upload).unwrap();
    fs::write(upload.join("input"), "data").unwrap();
    worker.run(&["queue-keep", origin, &first]);
    let ask = |origin: &str, bytes: &str| {
        let output = worker
            .compute(&["queue-space", "queue", "hold", &second, bytes, origin])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().contains("basis")
    };
    // Only inputs that it keeps, and not what clients name.
    for other in ["q-00000000000000000062", "../..", "0123456789abcdef"] {
        assert!(!ask(other, "4"));
    }
    // A copy of much more than the upload costs more than it spares.
    assert!(!ask(origin, "1") && ask(origin, "2"));
    let kept = worker.0.join(format!(".input-{origin}/tree/input"));
    let copy = worker.0.join(format!(".offer-{second}/input"));
    assert_eq!(read(&copy), "data");
    // The job may change its file.
    assert_ne!(
        copy.metadata().unwrap().ino(),
        kept.metadata().unwrap().ino()
    );
    // Nobody else would remove a copy whose sender has left.
    fs::remove_dir_all(copy.parent().unwrap()).unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = worker
        .compute(&["queue-space", "queue", "hold", &second, "4", origin])
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    assert!(!copy.exists() && kept.exists());
}

#[test]
fn a_retry_for_a_worker_that_is_gone_copies_nothing() {
    let hub = Queue::new("gone");
    let id = hub.hub(&["submit", "--no-checkpoint", "--", "true"]);
    hub.hub(&["cancel", &id]);
    // The worker that it names has the inputs, which the scheduler dropped.
    fs::write(hub.0.join(&id).join("target"), "gone 0").unwrap();
    fs::write(hub.0.join(&id).join("input_released"), "").unwrap();
    let output = hub.central(&["retry", &id]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("target not configured"), "{error}");
}

#[test]
fn a_job_says_that_its_worker_was_removed() {
    let hub = Queue::new("removed");
    let id = hub.hub(&["submit", "--no-checkpoint", "--", "true"]);
    let assigned = format!("laptop {}", "a".repeat(32));
    fs::write(hub.0.join(&id).join("assigned"), assigned).unwrap();
    hub.dispatch_held();
    fs::remove_file(hub.0.join("paused")).unwrap();
    let status = hub.hub(&["status"]);
    let state = "assigned to laptop (assigned worker removed: laptop)";
    assert!(status.contains(state), "{status}");
    let output = hub.central(&["cancel", &id]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("assigned worker removed: laptop"), "{error}");
}

#[test]
fn a_sweep_becomes_an_array_of_ordinary_commands() {
    let hub = Queue::new("sweep");
    let refused = |args: &[&str], why: &str| {
        let output = hub.central(args);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(error.contains(why), "{args:?}: {error}");
    };
    refused(&["sweep", "--", "true"], "missing --param");
    refused(&["submit", "--param", "n=1", "--", "true"], "compute sweep");
    refused(
        &["sweep", "--param", "n=1", "--array", "1-2", "--", "true"],
        "in place of --array",
    );
    refused(
        &["sweep", "--param", "n=1", "--param", "m=1", "--", "x{n}"],
        "not {m}",
    );
    refused(&["sweep", "--param", "n=0-10000", "--", "x"], "10000 jobs");
    let sweep = |args: &[&str]| {
        let params = ["sweep", "--param", "n=1,2,3", "--param", "seed=1-100"];
        let list = hub.hub(&[&params[..], args].concat());
        list.lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let ids = sweep(&["--name", "sim", "--", "./simulation"]);
    assert_eq!(ids.len(), 300);
    let command = |id: &str| read(&hub.0.join(id).join("command"));
    assert!(command(&ids[0]).ends_with("\0./simulation\0--n=1\0--seed=1\0"));
    assert!(command(&ids[299]).ends_with("\0./simulation\0--n=3\0--seed=100\0"));
    // Workers from before sweeps refuse a field that they do not know.
    assert!(!ids.iter().any(|id| command(id).contains(" param=")));
    let status = hub.hub(&["status", &ids[101]]);
    assert!(status.ends_with(r#""sim"[101]  "n=2 seed=2""#), "{status}");
    let join = hub.hub(&["submit", "--after-all", "sim", "--", "true"]);
    assert_eq!(read(&hub.0.join(join).join("needs")), ids.join("\n"));
    // The user's own description comes after the parameters.
    let ids = sweep(&["--description", "trial", "--", "./run-{n}", "{seed}"]);
    assert!(command(&ids[0]).ends_with("\0./run-1\x001\x00"));
    hub.hub(&["cancel", &ids[299]]);
    let retry = hub.hub(&["retry", &ids[299]]);
    assert!(command(&retry).ends_with("\0./run-3\x00100\x00"));
    let record = hub.hub(&["inspect", &retry, "--json"]);
    assert!(record.contains(r#""array_index":299"#));
    assert!(record.contains(r#""description":"n=3 seed=100 (trial)""#));
}

#[test]
fn abandoned_batch_rolls_back_before_new_submissions() {
    let hub = Queue::new("abandoned-array");
    let id = hub.hub(&["submit", "--", "true"]);
    fs::write(hub.0.join(".submitting"), &id).unwrap();
    let new = hub.hub(&["submit", "--", "true"]);
    assert!(!hub.0.join(id).exists());
    assert!(hub.0.join(new).join("route").exists());
}

impl Queue {
    // Hold placement fleet-wide to exercise dependency decisions without
    // contacting any worker. Each tick is a fresh scheduler process.
    fn dispatch_held(&self) {
        fs::write(self.0.join("paused"), "").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_compute"))
            .arg("dispatch")
            .env("COMPUTE_QUEUE_DIR", &self.0)
            .env("COMPUTE_WORKERS", "desktop server")
            .env("COMPUTE_CAPACITY", "")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    fn complete(&self, id: &str, result: &str) {
        let dir = self.0.join(id);
        fs::write(dir.join("result"), result).unwrap();
        fs::remove_file(dir.join("route")).unwrap();
    }
}

#[test]
fn dependencies_bind_once_and_join_every_index() {
    let q = Queue::new("dependencies");
    let first = q.hub(&["submit", "--name", "one job", "--", "true"]);
    let group = q.hub(&[
        "submit", "--after", "one job", "--name", "samples", "--array", "1-3", "--", "true",
    ]);
    let ids: Vec<_> = group.lines().collect();
    let join = q.hub(&[
        "submit",
        "--after-all",
        "samples",
        "--after",
        &first,
        "--after",
        ids[1],
        "--",
        "true",
    ]);
    let another = q.hub(&["submit", "--after-all", ids[2], "--", "true"]);
    let element = q.hub(&["submit", "--after", ids[0], "--", "true"]);
    let needs = |id: &str| read(&q.0.join(id).join("needs"));
    assert_eq!(needs(&join), format!("{first}\n{group}"));
    assert_eq!(needs(&another), group);
    assert_eq!(needs(&element), ids[0]);
    q.hub(&["submit", "--name", "one job", "--", "true"]);
    for (flag, value) in [
        ("--after", "one job"),
        ("--after", "samples"),
        ("--after-all", "missing"),
    ] {
        assert!(
            !q.central(&["submit", flag, value, "--", "true"])
                .status
                .success()
        );
    }
    assert!(q.hub(&["status", ids[0]]).contains(&first));
    q.dispatch_held();
    for id in &ids {
        assert_eq!(needs(id), first);
    }
    q.complete(&first, "completed");
    assert!(!q.central(&["clean", &first]).status.success());
    q.dispatch_held();
    for id in &ids {
        assert!(needs(id).is_empty());
    }
    q.complete(ids[0], "completed");
    q.dispatch_held();
    assert!(needs(&element).is_empty());
    assert!(!needs(&join).is_empty());
    q.complete(ids[1], "completed");
    q.dispatch_held();
    assert!(!needs(&join).is_empty());
    q.complete(ids[2], "completed");
    q.dispatch_held();
    assert!(needs(&join).is_empty() && needs(&another).is_empty());
    q.hub(&["clean", ids[1]]);
    assert!(
        !q.central(&["submit", "--after-all", "samples", "--", "true"])
            .status
            .success()
    );
    q.dispatch_held();
    assert!(q.0.join(join).join("route").exists());
}

#[test]
fn cancellation_and_failure_propagate_without_placement() {
    let q = Queue::new("dependency-failure");
    let group = q.hub(&[
        "submit", "--name", "parents", "--array", "1-2", "--", "true",
    ]);
    let first = group.lines().next().unwrap();
    let join = q.hub(&["submit", "--after-all", "parents", "--", "true"]);
    let next = q.hub(&["submit", "--after", &join, "--", "true"]);
    q.hub(&["cancel", first]);
    q.dispatch_held();
    q.dispatch_held();
    for id in [&join, &next] {
        let dir = q.0.join(id);
        assert!(!dir.join("assigned").exists() && !dir.join("route").exists());
        assert!(
            q.hub(&["inspect", id, "--json"])
                .contains("\"state\":\"dependency_failed\"")
        );
        assert!(!q.central(&["wait", id]).status.success());
        assert!(!q.central(&["retry", id]).status.success());
    }
    let bad = q.hub(&["submit", "--retries", "2", "--", "false"]);
    let child = q.hub(&["submit", "--after", &bad, "--", "true"]);
    fs::write(q.0.join(&bad).join("retries"), "1").unwrap();
    q.dispatch_held();
    assert!(q.0.join(&child).join("needs").exists());
    q.complete(&bad, "failed (exit status: 1)");
    q.dispatch_held();
    assert!(read(&q.0.join(child).join("result")).contains(&bad));
}

#[test]
fn rejected_array_discards_only_its_staged_inputs() {
    let q = Queue::new("array-reject");
    let source = q.hub(&["submit", "--", "true"]);
    fs::write(q.0.join(&source).join("work/input"), "keep").unwrap();
    let other = q.0.join(format!(".upload-{}", "a".repeat(32)));
    fs::create_dir(&other).unwrap();
    let failed = q.central(&[
        "submit",
        "--after",
        "unknown",
        "--input-from",
        &source,
        "--array",
        "1-3",
        "--",
        "true",
    ]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("unknown dependency"));
    let uploads: Vec<_> = fs::read_dir(&q.0)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".upload-"))
        .map(|e| e.path())
        .collect();
    assert_eq!(uploads, [other]);
    assert_eq!(read(&q.0.join(source).join("work/input")), "keep");
}
