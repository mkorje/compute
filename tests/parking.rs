//! A CRIU job's supervisor while the job's GPU state is in host memory. The
//! test plays compute-keeper, the job and the CUDA driver, and asks the
//! supervisor for stops as the drain does.
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::sleep;
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[path = "../src/keeper.rs"]
mod keeper;

unsafe extern "C" {
    fn fcntl(fd: i32, command: i32, ...) -> i32;
}

/// The job's processes, which all use CUDA.
const PID: &str = "4242";
const CHILD: &str = "4243";

/// What the keeper, the driver and the job know.
#[derive(Default)]
struct Host {
    /// The processes whose GPU state is in host memory.
    parked: Vec<&'static str>,
    /// The job's threads are stopped.
    stopped: bool,
    killed: bool,
    /// What to answer to a restore instead, if anything.
    refusal: &'static [&'static str],
    /// CRIU fails to dump.
    dumps_fail: bool,
    /// Dumps do not end before this does.
    dumps_hang: bool,
    /// Nothing more can be written beside an image, as on a disk that it has
    /// filled.
    disk_full: bool,
    /// How many dumps began.
    begun: usize,
    /// Another program takes part of the job's VRAM as soon as the job leaves
    /// it. What remains is enough for only one of its processes.
    taken: bool,
    /// The driver cannot suspend the last process that is on the device, nor
    /// return any other.
    stuck: bool,
    /// The child exits once the driver is to return its state, but is still
    /// there the next few times that someone looks.
    exits: bool,
    lingers: usize,
    /// It has exited.
    exited: bool,
    /// How often GPU state of the job left the device.
    suspended: usize,
    /// For each dump that worked, whether the job ran on.
    dumps: Vec<bool>,
}

impl Host {
    fn answer(&mut self, fields: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let fields: Vec<&str> = fields
            .iter()
            .map(|field| std::str::from_utf8(field).unwrap())
            .collect();
        let failed = "256";
        let reply = match fields.as_slice() {
            ["launch", ..] => vec!["pid", PID],
            ["restore", ..] if !self.refusal.is_empty() => self.refusal.to_vec(),
            ["restore", ..] => {
                self.parked = vec![PID, CHILD];
                vec!["done", "0", ""]
            }
            // SIGKILL, as a raw status.
            ["wait"] if self.killed => vec!["exited", "9"],
            ["wait"] => vec!["running"],
            ["tree"] if self.exited && self.lingers == 0 => vec!["pids", PID],
            ["tree"] => {
                self.lingers -= usize::from(self.exited);
                vec!["pids", PID, CHILD]
            }
            ["signal", signal] => {
                match *signal {
                    "stop" => self.stopped = true,
                    "continue" => self.stopped = false,
                    _ => self.killed = true,
                }
                vec!["signalled"]
            }
            // The driver needs the job's threads to answer.
            ["cuda", action, _, PID, others @ ..] => {
                assert!(!self.stopped);
                self.exited |= self.exits;
                if self.exited && others.contains(&CHILD) {
                    self.parked.clear();
                    return ["ran", failed, "", "no process 4243"]
                        .map(|s| s.as_bytes().to_vec())
                        .to_vec();
                }
                match (*action, self.taken) {
                    ("suspend", _) if self.stuck => {
                        if self.parked.is_empty() {
                            self.parked = vec![PID];
                        }
                        vec!["ran", failed, self.parked[0], "cannot suspend 4243"]
                    }
                    ("suspend", _) => {
                        self.suspended += usize::from(self.parked.len() < 2);
                        self.parked = vec![PID, CHILD];
                        vec!["ran", "0", "4242\n4243", ""]
                    }
                    (_, true) => {
                        self.parked = vec![CHILD];
                        vec!["ran", failed, "", "CUDA_ERROR_OUT_OF_MEMORY"]
                    }
                    (_, false) => {
                        self.parked.clear();
                        vec!["ran", "0", "", ""]
                    }
                }
            }
            ["dump", ..] if self.dumps_fail => vec!["done", failed, "no room"],
            ["dump", images, keep_running, _] => {
                assert!(self.parked.len() == 2 && !self.stopped);
                fs::write(format!("{images}/pages-1.img"), "pages").unwrap();
                if self.disk_full {
                    // No file can take this name.
                    fs::create_dir(format!("{images}/cuda")).unwrap();
                }
                self.dumps.push(*keep_running == "1");
                vec!["done", "0", ""]
            }
            other => panic!("unexpected request {other:?}"),
        };
        reply.into_iter().map(|s| s.as_bytes().to_vec()).collect()
    }
}

struct Job {
    root: PathBuf,
    dir: PathBuf,
    runtime: PathBuf,
    host: Arc<Mutex<Host>>,
    supervisor: Child,
}

impl Job {
    /// Start a job that uses 100 MiB of VRAM.
    fn start(name: &str) -> Self {
        Self::supervise(name, false, 8192, Host::default()).ready()
    }

    /// Restore one from an image while the device has FREE MiB of VRAM.
    fn restore(name: &str, free: u64) -> Self {
        Self::supervise(name, true, free, Host::default()).ready()
    }

    /// The same once its supervisor has taken over the job.
    fn ready(self) -> Self {
        self.wait("the supervisor", || self.runtime.join("criu").exists());
        self
    }

    fn supervise(name: &str, restore: bool, free: u64, host: Host) -> Self {
        let root = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("q-00000000000000000001");
        let runtime = root.join("runtime");
        for path in [dir.join("work"), dir.join("home"), runtime.clone()] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(dir.join("log"), "").unwrap();
        fs::write(dir.join("report"), "").unwrap();
        fs::write(dir.join("vram_bytes"), (100u64 << 20).to_string()).unwrap();
        let smi = root.join("bin/nvidia-smi");
        fs::create_dir(root.join("bin")).unwrap();
        fs::write(
            &smi,
            format!(
                "#!/bin/sh\ncd {}\nread -r free < free\n\
                 case \"$*\" in\n\
                 *compute-apps*) cat apps;;\n\
                 *) echo \"GPU-test, $free, 8192\";;\n\
                 esac\n",
                root.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&smi, fs::Permissions::from_mode(0o755)).unwrap();

        let (ours, theirs) = UnixStream::pair().unwrap();
        let fd = theirs.as_raw_fd();
        let host = Arc::new(Mutex::new(host));
        let answers = host.clone();
        std::thread::spawn(move || {
            while let Ok(Some((fields, _))) = keeper::receive(&ours) {
                if fields[0] == b"dump" {
                    answers.lock().unwrap().begun += 1;
                    while answers.lock().unwrap().dumps_hang {
                        sleep(Duration::from_millis(5));
                    }
                }
                let reply = answers.lock().unwrap().answer(&fields);
                let reply: Vec<&[u8]> = reply.iter().map(Vec::as_slice).collect();
                if keeper::send(&ours, &reply, &[]).is_err() {
                    break;
                }
            }
        });

        let mut command = Command::new(env!("CARGO_BIN_EXE_compute"));
        command.arg("queue-task");
        if restore {
            let task = dir.join("compute/jobs/task");
            fs::create_dir_all(task.join("images/1")).unwrap();
            for (name, text) in [
                ("criu", ""),
                ("interval", "3600"),
                ("pid", PID),
                ("images/1/cuda", "4242\n4243"),
            ] {
                fs::write(task.join(name), text).unwrap();
            }
            symlink("images/1", task.join("current")).unwrap();
            fs::write(dir.join("gpu_parked"), "").unwrap();
            command.args(["resume", "task"]);
        } else {
            command.args(["run", "task", "--interval", "3600", "--criu", "--", "train"]);
        }
        let path = std::env::var("PATH").unwrap();
        command
            .env("PATH", format!("{}:{path}", root.join("bin").display()))
            .env("XDG_STATE_HOME", &dir)
            .env("COMPUTE_CAPACITY", "gpu=1\nvramReserve=10\nramReserve=0")
            .env("COMPUTE_RUNTIME", &runtime)
            .env("COMPUTE_SLOT", "gpu")
            .env(keeper::SOCKET, fd.to_string())
            .env_remove("COMPUTE_DELEGATED")
            .env_remove("COMPUTE_SNAPSHOT_WORK")
            .current_dir(dir.join("work"))
            .stdin(Stdio::null())
            .stderr(fs::File::create(dir.join("log")).unwrap());
        // SAFETY: F_SETFD takes one integer argument.
        unsafe {
            command.pre_exec(move || match fcntl(fd, 2, 0) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            })
        };
        write_free(&root, free);
        fs::write(root.join("apps"), "").unwrap();
        write_command(&dir, true);
        let supervisor = command.spawn().unwrap();
        Self {
            root,
            dir,
            runtime,
            host,
            supervisor,
        }
    }

    fn host(&self) -> MutexGuard<'_, Host> {
        self.host.lock().unwrap()
    }

    /// Whether the job's request leaves room on the disk for its images.
    fn disk_has_room(&self, room: bool) {
        write_command(&self.dir, room);
    }

    /// The VRAM that the device has free, in MiB.
    fn free_vram(&self, mib: u64) {
        write_free(&self.root, mib);
    }

    /// The VRAM that one of the job's processes holds, in MiB.
    fn hold_vram(&self, pid: &str, mib: u64) {
        fs::write(self.root.join("apps.new"), format!("{pid}, {mib}\n")).unwrap();
        fs::rename(self.root.join("apps.new"), self.root.join("apps")).unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("log")).unwrap()
    }

    fn wait(&self, what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}:\n{}",
                self.log()
            );
            sleep(Duration::from_millis(20));
        }
    }

    /// Set the queue-wide pause as the drain mirrors it.
    fn pause(&self, mode: Option<&str>) {
        let path = self.runtime.join("paused");
        match mode {
            Some(mode) => fs::write(path, mode).unwrap(),
            None => fs::remove_file(path).unwrap(),
        }
    }

    /// Park the job's GPU state through a pause of the GPU.
    fn park(&self) {
        self.pause(Some("--gpu"));
        self.wait("the GPU state to park", || self.is_parked());
        self.wait("the job to stop", || self.host().stopped);
    }

    /// The state is in host memory, and compute says so.
    fn is_parked(&self) -> bool {
        self.host().parked.len() == 2 && self.marked()
    }

    fn marked(&self) -> bool {
        self.dir.join("gpu_parked").exists()
    }

    fn ask_to_stop(&self) {
        fs::write(self.runtime.join("stop"), "").unwrap();
    }

    /// Ask for a stop that fails, and withdraw it as the drain does.
    fn fail_to_stop(&self) -> String {
        self.ask_to_stop();
        let failed = self.runtime.join("stop-failed");
        self.wait("the stop to fail", || failed.exists());
        let why = fs::read_to_string(&failed).unwrap();
        fs::remove_file(&failed).unwrap();
        let _ = fs::remove_file(self.runtime.join("stop"));
        why
    }

    fn wait_until_back(&self) {
        self.wait("the GPU state to return", || {
            let host = self.host();
            host.parked.is_empty() && !host.stopped && !self.marked()
        });
        assert!(!self.host().killed);
        assert!(!self.dir.join("gpu_wait").exists());
    }

    /// Ask for a stop as systemd does when it stops the worker, and give up
    /// after half a minute.
    fn stop_worker(&self) -> Child {
        Command::new(env!("CARGO_BIN_EXE_compute"))
            .arg("checkpoint-active")
            .env("COMPUTE_RUNTIME", &self.runtime)
            .env("COMPUTE_STOP_TIMEOUT", "30")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Freeze the supervisor or let it go on, as the drain does.
    fn signal(&self, signal: &str) {
        let status = Command::new("sh")
            .args(["-c", &format!("kill -{signal} {}", self.supervisor.id())])
            .status()
            .unwrap();
        assert!(status.success());
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = self.supervisor.kill();
        let _ = self.supervisor.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_command(dir: &std::path::Path, room: bool) {
    let memory = if room { "1M" } else { "8191T" };
    // Replace it whole, since the supervisor may be reading it.
    let new = dir.join("command.new");
    fs::write(&new, format!("3600 criu gpu memory={memory}\0train\0")).unwrap();
    fs::rename(new, dir.join("command")).unwrap();
}

fn write_free(root: &std::path::Path, mib: u64) {
    fs::write(root.join("free.new"), format!("{mib}\n")).unwrap();
    fs::rename(root.join("free.new"), root.join("free")).unwrap();
}

#[test]
fn a_job_waits_for_a_pause_to_end_without_writing_all_the_time() {
    let job = Job::start("parking-quiet");
    job.park();
    job.free_vram(50);
    job.pause(None);
    let reason = || fs::read_to_string(job.dir.join("gpu_wait")).unwrap_or_default();
    job.wait("the reason to wait", || reason().contains("VRAM"));
    job.pause(Some("--gpu"));
    job.wait("the new reason", || reason() == "GPU paused");
    let written = || {
        let file = fs::metadata(job.dir.join("gpu_wait")).unwrap();
        file.modified().unwrap()
    };
    let mut times = vec![written()];
    for _ in 0..50 {
        sleep(Duration::from_millis(20));
        times.push(written());
    }
    times.dedup();
    assert!(
        times.len() <= 2,
        "written {} times in a second",
        times.len()
    );
}

#[test]
fn parked_state_leaves_the_reserve_to_other_programs() {
    let job = Job::start("parking-reserve");
    job.park();
    // The job's state would fit if nobody counted the reserve.
    job.free_vram(105);
    job.pause(None);
    let reason = || fs::read_to_string(job.dir.join("gpu_wait")).unwrap_or_default();
    job.wait("the reason to wait", || reason().contains("free"));
    // Others now use some of the reserve too.
    job.free_vram(5);
    job.wait("the new reason", || reason().contains("the reserve"));
    sleep(Duration::from_secs(1));
    assert!(job.is_parked() && job.host().stopped);
    job.free_vram(8192);
    job.wait_until_back();
}

#[test]
fn a_job_whose_stop_is_refused_gets_its_gpu_state_back() {
    let job = Job::start("parking-refused");
    job.park();
    job.disk_has_room(false);
    // The pause ends, but another program has taken the VRAM.
    job.free_vram(50);
    job.pause(None);
    job.wait("the reason to wait", || job.dir.join("gpu_wait").exists());
    let why = job.fail_to_stop();
    assert!(why.contains("insufficient disk space"), "{why}");
    sleep(Duration::from_millis(500));
    assert!(job.is_parked() && job.host().stopped);
    job.wait("the reason to wait", || job.dir.join("gpu_wait").exists());
    job.free_vram(8192);
    job.wait_until_back();
    assert_eq!(job.host().suspended, 1);
}

#[test]
fn a_refused_stop_leaves_parked_state_alone_while_the_job_is_paused() {
    let job = Job::start("parking-paused");
    job.park();
    job.disk_has_room(false);
    // A full pause wins over that of the GPU, so the drain asks for a stop.
    job.pause(Some(""));
    job.fail_to_stop();
    sleep(Duration::from_secs(1));
    assert!(job.is_parked() && job.host().stopped);
    // The same for a pause of this job alone, and then for one of the GPU.
    fs::write(job.dir.join("paused"), "").unwrap();
    job.pause(None);
    job.fail_to_stop();
    sleep(Duration::from_secs(1));
    assert!(job.is_parked() && job.host().stopped);
    job.pause(Some("--gpu"));
    fs::remove_file(job.dir.join("paused")).unwrap();
    job.fail_to_stop();
    sleep(Duration::from_secs(1));
    assert!(job.is_parked() && job.host().stopped);
    job.pause(None);
    job.wait_until_back();
    assert_eq!(job.host().suspended, 1);
}

#[test]
fn a_later_stop_saves_state_that_stayed_parked() {
    let job = Job::start("parking-later");
    job.park();
    job.disk_has_room(false);
    job.pause(Some(""));
    job.ask_to_stop();
    let failed = job.runtime.join("stop-failed");
    job.wait("the stop to fail", || failed.exists());
    // The drain freezes the supervisor at once, which only sees the next
    // request once it goes on.
    job.signal("STOP");
    fs::remove_file(failed).unwrap();
    let _ = fs::remove_file(job.runtime.join("stop"));
    job.disk_has_room(true);
    fs::write(job.runtime.join("stopping"), "").unwrap();
    job.ask_to_stop();
    job.signal("CONT");
    job.wait("the job's image", || job.runtime.join("stopped").exists());
    let host = job.host();
    assert_eq!((host.dumps.as_slice(), host.suspended), (&[false][..], 1));
}

#[test]
fn a_shutdown_does_not_take_an_older_answer_for_its_own() {
    let job = Job::start("parking-late");
    job.host().dumps_fail = true;
    job.ask_to_stop();
    // Whoever asked had given up by the time that the dump failed.
    let failed = job.runtime.join("stop-failed");
    job.wait("the stop to fail", || failed.exists());
    job.host().dumps_fail = false;
    let asked = job.stop_worker().wait_with_output().unwrap();
    assert!(asked.status.success(), "{asked:?}");
    assert!(job.runtime.join("stopped").exists());
}

#[test]
fn a_failed_dump_answers_those_who_asked_while_it_ran() {
    let job = Job::start("parking-overlap");
    {
        let mut host = job.host();
        (host.dumps_fail, host.dumps_hang) = (true, true);
    }
    job.ask_to_stop();
    job.wait("the dump", || job.host().begun == 1);
    // Whoever asked gives up, and the next asks while that dump still runs.
    job.ask_to_stop();
    job.host().dumps_hang = false;
    job.wait("the stop to fail", || {
        job.runtime.join("stop-failed").exists()
    });
    // The answer is for both, so nobody waits for another dump.
    sleep(Duration::from_secs(1));
    assert_eq!(job.host().begun, 1);
    assert!(!job.runtime.join("stop").exists());
}

#[test]
fn a_running_job_outlives_an_image_that_cannot_be_kept() {
    let job = Job::start("parking-full");
    job.host().disk_full = true;
    let manual = job.dir.join("checkpoint");
    fs::write(&manual, "").unwrap();
    job.wait("the checkpoint to fail", || {
        job.log()
            .contains("checkpoint failed: cannot keep the checkpoint")
    });
    job.wait_until_back();
    let task = job.dir.join("compute/jobs/task");
    assert_eq!(fs::read_dir(task.join("images")).unwrap().count(), 0);
    job.wait("the fault", || job.runtime.join("fault").exists());
    job.host().disk_full = false;
    fs::write(&manual, "").unwrap();
    job.wait("the next one", || task.join("current").exists());
    assert!(!job.host().killed);
}

#[test]
fn a_job_whose_last_image_cannot_be_kept_resumes_from_the_one_before() {
    let job = Job::restore("parking-lost", 8192);
    job.wait_until_back();
    job.host().disk_full = true;
    let asked = job.stop_worker().wait_with_output().unwrap();
    assert!(asked.status.success(), "{asked:?}");
    assert_eq!(job.host().dumps, [false]);
    // The supervisor waits to be stopped, rather than end as if the job had.
    assert!(job.runtime.join("stopped").exists() && !job.host().killed);
    let task = job.dir.join("compute/jobs/task");
    let current = fs::read_link(task.join("current")).unwrap();
    assert_eq!(current.to_str(), Some("images/1"));
    assert_eq!(fs::read_dir(task.join("images")).unwrap().count(), 1);
    let log = job.log();
    assert!(
        log.contains("so the job resumes from the one before"),
        "{log}"
    );

    // Without one, there is nothing to go on from.
    let mut job = Job::start("parking-lost-first");
    job.host().disk_full = true;
    job.ask_to_stop();
    assert_eq!(job.supervisor.wait().unwrap().code(), Some(1));
    assert!(!job.runtime.join("stopped").exists());
}

#[test]
fn everyone_who_asked_for_a_stop_learns_that_it_failed() {
    let job = Job::start("parking-both");
    job.disk_has_room(false);
    // The supervisor is busy while a pause and a shutdown both ask.
    job.signal("STOP");
    let asked = [(); 2].map(|()| {
        let asked = job.stop_worker();
        job.wait("the request", || {
            fs::read_to_string(job.runtime.join("stop"))
                .is_ok_and(|asker| asker == asked.id().to_string())
        });
        asked
    });
    job.signal("CONT");
    for asked in asked {
        let answer = asked.wait_with_output().unwrap();
        let why = String::from_utf8_lossy(&answer.stderr);
        assert!(why.contains("insufficient disk space"), "{why}");
    }
}

#[test]
fn a_failed_dump_keeps_a_job_whose_vram_is_taken() {
    let job = Job::start("parking-dump");
    job.park();
    {
        let mut host = job.host();
        (host.dumps_fail, host.taken) = (true, true);
    }
    job.pause(Some(""));
    let why = job.fail_to_stop();
    assert!(why.contains("no room"), "{why}");
    job.pause(None);
    // The driver says that there is no room, whatever the device reports.
    job.wait("the reason to wait", || {
        fs::read_to_string(job.dir.join("gpu_wait"))
            .is_ok_and(|why| why.contains("CUDA_ERROR_OUT_OF_MEMORY"))
    });
    // Nor does it keep the part that the driver could restore.
    job.wait("all GPU state to park again", || job.is_parked());
    assert!(!job.host().killed);
    job.host().taken = false;
    job.wait_until_back();
}

#[test]
fn a_job_does_not_wait_for_vram_that_it_holds_itself() {
    let job = Job::start("parking-held");
    job.park();
    {
        // The driver restores one process, but cannot park it again.
        let mut host = job.host();
        (host.taken, host.stuck) = (true, true);
    }
    job.pause(None);
    job.wait("the driver to fail", || {
        job.log().contains("cannot park all GPU state again")
    });
    // The other needs 40 of the job's 100 MiB.
    job.hold_vram(PID, 60);
    job.free_vram(30);
    let reason = || fs::read_to_string(job.dir.join("gpu_wait")).unwrap_or_default();
    job.wait("the reason to wait", || reason().starts_with("needs"));
    job.host().taken = false;
    sleep(Duration::from_secs(1));
    assert_eq!(job.host().parked, [CHILD]);
    job.free_vram(50);
    job.wait_until_back();
}

#[test]
fn a_process_that_a_failed_pause_leaves_parked_returns() {
    let job = Job::start("parking-stuck");
    job.host().stuck = true;
    job.pause(Some("--gpu"));
    job.wait("the driver to fail", || {
        job.log().contains("left in host memory: [4242]")
    });
    job.wait("the job to stop", || job.host().stopped);
    assert!(job.marked());
    // The child keeps its part, so there is room if only the rest counts.
    job.hold_vram(CHILD, 60);
    job.free_vram(50);
    job.host().stuck = false;
    job.pause(None);
    job.wait_until_back();
}

#[test]
fn a_job_goes_on_without_a_process_that_exits_as_its_state_returns() {
    let job = Job::start("parking-exit");
    job.park();
    {
        let mut host = job.host();
        (host.exits, host.lingers) = (true, 3);
    }
    job.pause(None);
    job.wait_until_back();
    assert!(job.host().exited);
}

#[test]
fn a_dump_goes_on_without_a_process_that_exits_during_it() {
    let job = Job::start("parking-dump-exit");
    fs::write(job.dir.join("checkpoint"), "").unwrap();
    job.host().dumps_hang = true;
    job.wait("the dump", || job.host().begun == 1);
    {
        let mut host = job.host();
        (host.exits, host.dumps_hang) = (true, false);
    }
    job.wait("the job's image", || {
        job.log().contains("manual checkpoint complete")
    });
    job.wait_until_back();
}

#[test]
fn a_job_waits_only_for_the_vram_of_processes_that_are_left() {
    let job = Job::start("parking-left");
    let by_pid = format!("{PID} {}\n{CHILD} {}\n", 60 << 20, 40 << 20);
    fs::write(job.dir.join("vram_by_pid"), by_pid).unwrap();
    job.park();
    job.free_vram(70);
    job.pause(None);
    let reason = || fs::read_to_string(job.dir.join("gpu_wait")).unwrap_or_default();
    job.wait("the reason to wait", || reason().starts_with("needs"));
    assert!(job.is_parked() && job.host().stopped);
    job.host().exited = true;
    job.wait_until_back();
}

#[test]
fn a_dump_after_a_failed_pause_parks_the_other_processes_first() {
    let job = Job::start("parking-partly");
    job.host().stuck = true;
    job.pause(Some("--gpu"));
    job.wait("the driver to fail", || job.log().contains("left in host"));
    job.pause(Some(""));
    let why = job.fail_to_stop();
    assert!(why.contains("cannot suspend 4243"), "{why}");
    assert_eq!(job.host().parked, [PID]);
    job.host().stuck = false;
    job.ask_to_stop();
    job.wait("the job's image", || job.runtime.join("stopped").exists());
    assert_eq!(job.host().dumps, [false]);
    let images = job.dir.join("compute/jobs/task/current/cuda");
    assert_eq!(fs::read_to_string(images).unwrap(), "4242\n4243");
}

#[test]
fn a_dump_that_cannot_begin_returns_what_it_parked() {
    let job = Job::start("parking-begin");
    job.host().stuck = true;
    fs::write(job.dir.join("checkpoint"), "").unwrap();
    job.wait("the driver to fail", || {
        job.log().contains("cannot suspend GPU state")
    });
    job.host().stuck = false;
    job.wait_until_back();
    assert!(job.host().dumps.is_empty());
}

#[test]
fn a_running_job_waits_if_its_vram_is_taken_during_a_dump() {
    let job = Job::start("parking-taken");
    job.host().taken = true;
    fs::write(job.dir.join("checkpoint"), "").unwrap();
    job.wait("the job's image", || job.host().dumps == [true]);
    job.wait("the job to wait", || job.host().stopped);
    job.wait("all GPU state to park again", || job.is_parked());
    assert!(!job.host().killed);
    job.host().taken = false;
    job.wait_until_back();
}

#[test]
fn a_restored_job_whose_stop_is_refused_still_gets_its_gpu_state_back() {
    let job = Job::restore("parking-restored", 50);
    let restoring = job.dir.join("compute/jobs/task/restoring");
    job.wait("the reason to wait", || job.dir.join("gpu_wait").exists());
    job.disk_has_room(false);
    job.fail_to_stop();
    sleep(Duration::from_millis(500));
    assert!(job.is_parked() && job.host().stopped && restoring.exists());
    job.free_vram(8192);
    job.wait_until_back();
    job.wait("the restore to end", || !restoring.exists());
}

#[test]
fn only_a_restore_that_criu_never_began_is_tried_again() {
    const BUSY: &str = "Resource temporarily unavailable";
    let answers: [(&[&str], _); 2] = [
        (&["error", BUSY], Some(BUSY)),
        // CRIU has tried, so it says what the checkpoint is worth.
        (&["done", "256", BUSY], None),
    ];
    for (refusal, why) in answers {
        let host = Host {
            refusal,
            ..Host::default()
        };
        let mut job = Job::supervise("parking-refused", true, 8192, host);
        assert_eq!(job.supervisor.wait().unwrap().code(), Some(1));
        let told = fs::read_to_string(job.runtime.join("postponed")).ok();
        assert_eq!(told.as_deref(), why, "{}", job.log());
    }
}
