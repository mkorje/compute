//! Checkpoint queued jobs with CRIU, which can also restore CUDA state.
//! compute-cuda moves GPU memory into host memory before each dump.
//!
//! The worker holds CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE, and jobs
//! receive neither. Dumps need both, because Yama lets a process without
//! CAP_SYS_PTRACE trace only its descendants and the job is CRIU's sibling.
//! Restores keep only CAP_CHECKPOINT_RESTORE. The job returns as CRIU's
//! child and this process adopts it as a subreaper, and only ever dumps that
//! child. CRIU restores capabilities from the image unchecked, so the
//! pre-resume hook kills any restored task that holds one before it runs.
use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::{caps, queue, shutdown, supervise};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

unsafe extern "C" {
    fn setsid() -> std::ffi::c_int;
}

// CRIU restores a job under its original PIDs, which fail if taken. After a
// reboot, new processes take low PIDs again, so start the job high up.
// Writing ns_last_pid needs CAP_CHECKPOINT_RESTORE, which the worker holds,
// so the drain calls this before it starts the confined supervisor.
pub fn pick_high_pid() {
    let Some(max) = fs::read_to_string("/proc/sys/kernel/pid_max")
        .ok()
        .and_then(|max| max.trim().parse::<u64>().ok())
        .filter(|&max| max / 2 > 65536)
    else {
        return;
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| u64::from(time.subsec_nanos()));
    let random = (nanos ^ u64::from(std::process::id())).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    // Leave room for the job's own children and threads below pid_max.
    let start = max / 2 + random % (max / 2 - 65536);
    let _ = fs::write("/proc/sys/kernel/ns_last_pid", start.to_string());
}

/// Start JOB under DIR and supervise it until it exits.
pub fn launch(dir: &Path, job: Vec<OsString>) -> Result<ExitStatus> {
    supervise::adopt_orphans()?;
    let mut command = Command::new("nice");
    command
        .args(["-n", "19"])
        .args(job)
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::null());
    // SAFETY: both only make system calls. CRIU dumps a whole session, so
    // the job leads its own rather than sharing the worker's.
    unsafe {
        command.pre_exec(|| {
            if setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            caps::drop_all()
        })
    };
    let pid = command.spawn()?.id();
    // CRIU restores the same PID, which resume needs to find the job.
    queue::publish(dir, "pid", pid.to_string().as_bytes())?;
    supervise_job(dir, pid, Vec::new())
}

/// Restore the job under DIR from its last image and supervise it.
pub fn resume(dir: &Path) -> Result<ExitStatus> {
    let pid: u32 = fs::read_to_string(dir.join("pid"))?.trim().parse()?;
    let image = dir.join("current");
    if !image.exists() {
        return Err("no checkpoint to resume from".into());
    }
    if let Err(err) = retire(dir) {
        eprintln!("compute: could not remove interrupted dump: {err}");
    }
    supervise::adopt_orphans()?;
    let mut restore = criu("restore", &image);
    restore
        .arg("--restore-detached")
        .arg("--action-script")
        .arg(env::current_exe()?);
    // SAFETY: lower only makes a system call.
    unsafe { restore.pre_exec(|| caps::lower(caps::CAP_SYS_PTRACE)) };
    run(restore, &image, "restore")?;
    // CRIU has exited, so the restored job is our child now. The job can
    // rewrite its recorded PID, and this process may dump any process, so
    // supervise nothing but a child.
    if !supervise::is_child(pid) {
        supervise::signal_all(supervise::SIGKILL)?;
        return Err("the recorded PID is not the restored job".into());
    }
    let tree = supervise::tree(pid)?;
    let suspended: Vec<_> = read_pids(&image.join("cuda"))?
        .into_iter()
        .filter(|pid| tree.contains(pid))
        .collect();
    eprintln!("compute: restored the job from its last CRIU checkpoint");
    supervise_job(dir, pid, suspended)
}

/// Ask the job's supervisor to save the job and stop it. Used by ExecStop
/// and by pausing. Returns once the image is durable or the job has ended.
pub fn request(runtime: &Path) -> Result<()> {
    queue::publish(runtime, "stop", b"")?;
    let seconds = env::var("COMPUTE_STOP_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while runtime.join("criu").exists() {
        if runtime.join("stopped").exists() {
            return Ok(());
        }
        if let Ok(err) = fs::read_to_string(runtime.join("stop-failed")) {
            let _ = fs::remove_file(runtime.join("stop-failed"));
            let _ = fs::remove_file(runtime.join("stop"));
            return Err(err.into());
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for a CRIU checkpoint".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// CRIU runs this program as its action script. After credentials are
/// restored and before any restored task runs, kill them all if one holds
/// a capability. Only a tampered image can arrange that.
pub fn hook(action: &OsStr) -> ExitCode {
    // post-dump runs while all tasks are still stopped. Failure tells
    // CRIU to abandon the dump and resume the original process tree.
    if action == "post-dump" {
        let result = (|| -> Result<()> {
            caps::clear()?;
            let slot = PathBuf::from(env::var_os("COMPUTE_DUMP_SLOT").ok_or("missing dump slot")?);
            let job = slot.ancestors().nth(5).ok_or("invalid dump slot")?;
            crate::snapshot::save_work(&job.join("work"), &slot.join("work"))?;
            Ok(())
        })();
        if let Err(err) = result {
            eprintln!("compute: CRIU workspace snapshot failed: {err}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }
    if action != "pre-resume" {
        return ExitCode::SUCCESS;
    }
    let Some(root) = env::var("CRTOOLS_INIT_PID")
        .ok()
        .and_then(|pid| pid.parse().ok())
    else {
        eprintln!("compute: CRIU did not name the restored process");
        return ExitCode::FAILURE;
    };
    let tasks = match supervise::tree(root) {
        Ok(tasks) => tasks,
        Err(err) => {
            eprintln!("compute: cannot inspect the restored processes: {err}");
            supervise::signal(&[root], supervise::SIGKILL);
            return ExitCode::FAILURE;
        }
    };
    // An unreadable task counts as privileged.
    if tasks
        .iter()
        .all(|&pid| caps::held(pid).is_ok_and(|held| !held))
    {
        return ExitCode::SUCCESS;
    }
    eprintln!("compute: a restored process holds capabilities, so it was killed");
    supervise::signal(&tasks, supervise::SIGKILL);
    ExitCode::FAILURE
}

fn criu(action: &str, images: &Path) -> Command {
    let mut command = Command::new("criu");
    command
        .arg(action)
        .arg("--unprivileged")
        .arg("--images-dir")
        .arg(images)
        .arg("--log-file")
        .arg(format!("{action}.log"))
        // compute-cuda moves GPU state, so CRIU's CUDA plugin stays unloaded.
        .args(["--libdir", "/var/empty", "--manage-cgroups=ignore"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

fn run(mut command: Command, images: &Path, action: &str) -> Result<()> {
    let output = command.output()?;
    if output.status.success() {
        return Ok(());
    }
    let log = fs::read_to_string(images.join(format!("{action}.log"))).unwrap_or_default();
    // CRIU carries on without raising its file limit or probing binfmt_misc.
    let errors: Vec<_> = log
        .lines()
        .filter(|line| {
            line.contains("Error")
                && !line.contains("RLIMIT_NOFILE")
                && !line.contains("binfmt_misc")
        })
        .collect();
    // The first error is usually the cause, and the last says what failed.
    let mut detail = match errors.as_slice() {
        [] => String::new(),
        [only] => only.to_string(),
        [first, .., last] => format!("{first} | {last}"),
    };
    // The pre-resume hook's output lands in the log too, and explains more.
    if let Some(hook) = log.lines().find(|line| line.starts_with("compute: ")) {
        detail = format!("{} ({detail})", &hook["compute: ".len()..]);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        detail = format!("{} {detail}", stderr.trim());
    }
    Err(format!("criu {action} failed: {detail}").into())
}

// The helper keeps any state of its own in STATE, the job directory, or
// where the job's environment says when it runs as part of the job.
fn cuda_in(action: &str, pids: &[u32], state: Option<&Path>) -> Result<Vec<u32>> {
    let Some(helper) = env::var_os("COMPUTE_CUDA_HELPER") else {
        return Ok(Vec::new());
    };
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    let mut command = Command::new(helper);
    command
        .arg(action)
        .args(pids.iter().map(u32::to_string))
        .stdin(Stdio::null());
    if let Some(state) = state {
        command.env("XDG_STATE_HOME", state);
    }
    // SAFETY: drop_all only makes system calls.
    unsafe { command.pre_exec(caps::drop_all) };
    let output = command.output()?;
    match output.status.code() {
        Some(0) => Ok(String::from_utf8(output.stdout)?
            .split_whitespace()
            .map(str::parse)
            .collect::<std::result::Result<_, _>>()?),
        // Without a driver, no process can be using CUDA.
        Some(3) if action == "suspend" => Ok(Vec::new()),
        _ => Err(String::from_utf8_lossy(&output.stderr)
            .trim()
            .to_owned()
            .into()),
    }
}

fn cuda(action: &str, pids: &[u32]) -> Result<Vec<u32>> {
    cuda_in(action, pids, None)
}

/// Park CUDA contexts while their CPU threads can still respond to the driver.
pub fn release_gpu(pid: u32, state: Option<&Path>, log: impl Fn(&str)) -> Vec<u32> {
    match supervise::tree(pid)
        .map_err(Into::into)
        .and_then(|pids| cuda_in("suspend", &pids, state))
    {
        Ok(pids) => {
            if pids.is_empty() {
                log("no CUDA contexts released");
            } else {
                log("released GPU state to host memory");
            }
            pids
        }
        Err(err) => {
            log(&format!("GPU release failed: {err}"));
            Vec::new()
        }
    }
}

/// Why parked GPU state cannot return to the device yet, if the worker
/// can tell. The VRAM reserve stays free, so the monitor does not park the
/// job again at once.
fn vram_short(footprint: u64) -> Option<String> {
    let (free, _) = crate::resources::gpu()?;
    (free < footprint).then(|| {
        use crate::resources::gib;
        format!("needs {} of VRAM, {} free", gib(footprint), gib(free))
    })
}

/// Return parked GPU state to the device once there is VRAM for FOOTPRINT
/// bytes, retrying a driver that runs out of memory with backoff. RUN
/// continues or stops the job's CPU threads, which stay stopped while the
/// job waits. HOLD names a reason to keep waiting, such as a new pause.
/// REPORT records why the job waits. Returns false without restoring if
/// INTERRUPTED says to give up.
pub fn return_gpu(
    pids: &[u32],
    state: Option<&Path>,
    footprint: u64,
    run: impl Fn(bool),
    hold: impl Fn() -> Option<String>,
    interrupted: impl Fn() -> bool,
    report: impl Fn(Option<&str>),
) -> Result<bool> {
    let mut delay = Duration::from_secs(2);
    loop {
        if interrupted() {
            report(None);
            return Ok(false);
        }
        let why = match hold().or_else(|| vram_short(footprint)) {
            Some(why) => why,
            None if pids.is_empty() => {
                run(true);
                report(None);
                return Ok(true);
            }
            None => {
                run(true);
                match cuda_in("resume", pids, state) {
                    Ok(_) => {
                        report(None);
                        return Ok(true);
                    }
                    Err(err) if err.to_string().contains("CUDA_ERROR_OUT_OF_MEMORY") => {
                        run(false);
                        format!("the driver could not restore it yet: {err}")
                    }
                    Err(err) => {
                        report(None);
                        return Err(format!("cannot resume GPU state: {err}").into());
                    }
                }
            }
        };
        report(Some(&why));
        let until = Instant::now() + delay;
        while Instant::now() < until && !interrupted() && hold().is_none() {
            std::thread::sleep(Duration::from_millis(200));
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

/// Record in the job directory why its GPU state waits in host memory.
pub fn report_wait(job: &Path, why: Option<&str>) {
    let _ = match why {
        Some(why) => queue::publish(job, queue::GPU_WAIT, why.as_bytes()),
        None => match fs::remove_file(job.join(queue::GPU_WAIT)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    };
}

fn read_pids(path: &Path) -> Result<Vec<u32>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text
            .split_whitespace()
            .map(str::parse)
            .collect::<std::result::Result<_, _>>()?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err.into()),
    }
}

fn generations(images: &Path) -> io::Result<Vec<u64>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(images)? {
        if let Ok(number) = entry?.file_name().to_string_lossy().parse() {
            found.push(number);
        }
    }
    Ok(found)
}

// Only the supervisor calls this, between dumps. Never guess the active
// generation if a damaged or legacy pointer is encountered.
fn retire(dir: &Path) -> io::Result<()> {
    let images = dir.join("images");
    if !images.is_dir() {
        return Ok(());
    }
    let current = dir.join("current").read_link()?;
    if !generations(&images)?
        .iter()
        .any(|n| current == PathBuf::from("images").join(n.to_string()))
    {
        return Err(io::Error::other("invalid CRIU checkpoint pointer"));
    }
    for item in fs::read_dir(&images)? {
        let item = item?;
        let name = item.file_name();
        let Some(s) = name.to_str() else { continue };
        if s.strip_prefix('.').unwrap_or(s).parse::<u64>().is_ok()
            && Path::new("images").join(&name) != current
            && item.file_type()?.is_dir()
        {
            crate::btrfs::remove(&item.path())?;
        }
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        File::open(entry?.path())?.sync_all()?;
    }
    File::open(dir)?.sync_all()
}

enum Saved {
    Yes,
    // The dump failed and the job runs on.
    No(String),
}

/// Write a new image generation and point `current` at it. An error means
/// the job cannot continue, because its GPU state could not be resumed.
fn checkpoint(dir: &Path, pid: u32, keep_running: bool, parked: Option<Vec<u32>>) -> Result<Saved> {
    let images = dir.join("images");
    fs::create_dir_all(&images)?;
    let number = generations(&images)?.into_iter().max().map_or(0, |n| n + 1);
    let partial = images.join(format!(".{number}"));
    if partial.exists() {
        crate::btrfs::remove(&partial)?;
    }
    fs::create_dir(&partial)?;
    // If a foreground app still owns the GPU on shutdown, dump the
    // already parked contexts without trying to allocate VRAM again.
    let suspended = if let Some(pids) = parked {
        pids
    } else {
        match cuda("suspend", &supervise::tree(pid)?) {
            Ok(suspended) => suspended,
            Err(err) => {
                crate::btrfs::remove(&partial)?;
                return Ok(Saved::No(format!("cannot suspend GPU state: {err}")));
            }
        }
    };
    let mut dump = criu("dump", &partial);
    let paired = dir.join("paired").exists();
    if paired {
        dump.arg("--action-script")
            .arg(env::current_exe()?)
            .env("COMPUTE_DUMP_SLOT", &partial);
    }
    dump.arg("--tree").arg(pid.to_string());
    if keep_running {
        dump.arg("--leave-running");
    }
    let dumped = run(dump, &partial, "dump");
    // A failed dump leaves the job running.
    if (keep_running || dumped.is_err())
        && let Err(err) = cuda("resume", &suspended)
    {
        return Err(format!("cannot resume GPU state: {err}").into());
    }
    if let Err(err) = dumped {
        // Keep the log of the last failed dump for diagnosis.
        let _ = fs::rename(partial.join("dump.log"), dir.join("criu-dump.log"));
        crate::btrfs::remove(&partial)?;
        return Ok(Saved::No(err.to_string()));
    }
    if paired && !partial.join("work").is_dir() {
        return Err("CRIU completed without a workspace snapshot".into());
    }
    let pids: Vec<_> = suspended.iter().map(u32::to_string).collect();
    fs::write(partial.join("cuda"), pids.join("\n"))?;
    sync_dir(&partial)?;
    let complete = images.join(number.to_string());
    fs::rename(&partial, &complete)?;
    File::open(&images)?.sync_all()?;
    let link = dir.join(".current.tmp");
    if link.is_symlink() {
        fs::remove_file(&link)?;
    }
    symlink(PathBuf::from("images").join(number.to_string()), &link)?;
    fs::rename(&link, dir.join("current"))?;
    File::open(dir)?.sync_all()?;
    if let Err(err) = retire(dir) {
        eprintln!("compute: could not retire old CRIU checkpoint: {err}");
    }
    Ok(Saved::Yes)
}

fn mark(runtime: Option<&Path>, name: &str, text: &str) {
    if let Some(runtime) = runtime {
        let _ = fs::write(runtime.join(name), text);
    }
}

// Checkpoint on schedule and on request until the job exits. RESTORED
// lists the processes whose GPU state a restore left in host memory.
fn supervise_job(dir: &Path, pid: u32, restored: Vec<u32>) -> Result<ExitStatus> {
    let interval = Duration::from_secs(fs::read_to_string(dir.join("interval"))?.trim().parse()?);
    let runtime = shutdown::runtime();
    let runtime = runtime.as_deref();
    if let Some(runtime) = runtime {
        for stale in ["stop", "stopped", "stop-failed"] {
            let _ = fs::remove_file(runtime.join(stale));
        }
    }
    mark(runtime, "criu", &std::process::id().to_string());
    let mut due = Instant::now() + interval;
    let mut refused = false;
    // The drain mirrors the queue-wide pause, since the queue is out of reach.
    let gpu_pause = || {
        let mirror = runtime.map(|runtime| runtime.join(queue::MIRRORED_PAUSE));
        queue::gpu_paused(mirror.and_then(|path| queue::read_job_file(&path).ok()))
    };
    let stop_requested = || {
        runtime.is_some_and(|runtime| {
            runtime.join("stopping").exists() || runtime.join("stop").exists()
        })
    };
    // The drain records the job's VRAM in its directory. Parking or dumping
    // moves that much into host memory, so wait until the host has room.
    let job = dir.ancestors().nth(3).map(Path::to_owned);
    let request = match &job {
        Some(job) => queue::decode(&queue::read_job_file(&job.join("command"))?)?.request,
        None => Default::default(),
    };
    let footprint = || {
        job.as_deref()
            .map_or(0, |job| queue::parking(job, &request))
    };
    let held = |why: Option<&str>| {
        let Some(job) = &job else { return };
        let _ = match why {
            Some(why) => queue::publish(job, queue::GPU_HELD, why.as_bytes()),
            None => fs::remove_file(job.join(queue::GPU_HELD)),
        };
    };
    let park = || match crate::resources::parking_room(footprint()) {
        Ok(()) => {
            held(None);
            Some(release_gpu(pid, None, |message| {
                eprintln!("compute: {message}")
            }))
        }
        Err(why) => {
            if job
                .as_deref()
                .is_some_and(|job| !job.join(queue::GPU_HELD).exists())
            {
                eprintln!("compute: GPU state stays on the device: {why}");
            }
            held(Some(&why));
            None
        }
    };
    let report = |why: Option<&str>| {
        if let Some(job) = &job {
            report_wait(job, why);
        }
    };
    // A restored job waits stopped for room on the device, or for a GPU
    // pause to end. If the unit stops first, it is saved as it is.
    let mut restoring = None;
    if !restored.is_empty() {
        let tree = supervise::tree(pid)?;
        supervise::signal(&tree, supervise::SIGSTOP);
        let result = return_gpu(
            &restored,
            None,
            footprint(),
            |run| {
                let signal = if run {
                    supervise::SIGCONT
                } else {
                    supervise::SIGSTOP
                };
                supervise::signal(&tree, signal);
            },
            || gpu_pause().then(|| "GPU paused".to_owned()),
            stop_requested,
            report,
        );
        supervise::signal(&tree, supervise::SIGCONT);
        match result {
            Ok(true) => {}
            Ok(false) => restoring = Some(restored),
            Err(err) => {
                supervise::signal(&tree, supervise::SIGKILL);
                shutdown::unregister();
                return Err(err);
            }
        }
    }
    loop {
        if let Some(status) = supervise::reap_until(pid) {
            shutdown::unregister();
            return Ok(status);
        }
        // ExecStop marks the unit as stopping. Pausing asks with "stop".
        let mut parked = restoring.take();
        if !stop_requested() && gpu_pause() {
            let tree = supervise::tree(pid)?;
            let mut pids = park();
            supervise::signal(&tree, supervise::SIGSTOP);
            eprintln!("compute: suspended in memory");
            let started = Instant::now();
            let mut retry = Instant::now() + Duration::from_secs(5);
            while gpu_pause() && !stop_requested() {
                std::thread::sleep(Duration::from_millis(200));
                if pids.is_none() && Instant::now() >= retry {
                    retry = Instant::now() + Duration::from_secs(5);
                    // The driver needs the job's threads to answer.
                    supervise::signal(&tree, supervise::SIGCONT);
                    pids = park();
                    supervise::signal(&tree, supervise::SIGSTOP);
                }
            }
            held(None);
            // Parked state waits stopped in host memory until the device
            // has room, unless the unit stops first.
            let restored = match &pids {
                Some(parked) if !stop_requested() => return_gpu(
                    parked,
                    None,
                    footprint(),
                    |run| {
                        let signal = if run {
                            supervise::SIGCONT
                        } else {
                            supervise::SIGSTOP
                        };
                        supervise::signal(&tree, signal);
                    },
                    || gpu_pause().then(|| "GPU paused".to_owned()),
                    stop_requested,
                    report,
                ),
                _ => Ok(false),
            };
            supervise::signal(&tree, supervise::SIGCONT);
            due += started.elapsed();
            match restored {
                Ok(true) => eprintln!("compute: resumed"),
                // State still on the device is suspended by the dump itself.
                Ok(false) if stop_requested() => {
                    parked = pids;
                    refused = false;
                }
                Ok(false) => eprintln!("compute: resumed"),
                Err(err) => {
                    supervise::signal(&tree, supervise::SIGKILL);
                    shutdown::unregister();
                    return Err(err);
                }
            }
        }
        let requested = parked.is_some() || stop_requested();
        refused &= requested;
        let manual = dir
            .ancestors()
            .nth(3)
            .is_some_and(|job| fs::remove_file(job.join("checkpoint")).is_ok());
        if manual || (requested && !refused) || Instant::now() >= due {
            let stop = requested && !refused;
            let room = crate::storage::checkpoint(dir)
                .map_err(|err| err.to_string())
                .and_then(|()| match parked {
                    Some(_) => Ok(()),
                    None => crate::resources::parking_room(footprint())
                        .map_err(|why| format!("GPU state {why}")),
                });
            if let Err(err) = room {
                if stop {
                    refused = true;
                    mark(runtime, "stop-failed", &err.to_string());
                }
                eprintln!("compute: skipping checkpoint: {err}");
                due = Instant::now() + interval;
                continue;
            }
            match checkpoint(dir, pid, !stop, parked) {
                Ok(Saved::Yes) if stop => {
                    mark(runtime, "stopped", "");
                    // CRIU killed the job. Whoever asked now stops this process.
                    loop {
                        supervise::reap_until(pid);
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
                Ok(Saved::Yes) => {
                    if manual {
                        eprintln!("compute: manual checkpoint complete");
                    }
                }
                Ok(Saved::No(err)) => {
                    eprintln!("compute: checkpoint failed: {err}");
                    if stop {
                        refused = true;
                        mark(runtime, "stop-failed", &err);
                    }
                }
                Err(err) => {
                    supervise::signal(&supervise::tree(pid)?, supervise::SIGKILL);
                    shutdown::unregister();
                    return Err(err);
                }
            }
            due = Instant::now() + interval;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paired_restore_displaces_uncheckpointed_writes() {
        let job = env::temp_dir().join(format!("compute-criu-pair-{}", std::process::id()));
        let work = job.join("work");
        let task = job.join("compute/jobs/task");
        let slot = task.join("images/1");
        fs::create_dir_all(&slot).unwrap();
        fs::create_dir(&work).unwrap();
        fs::write(work.join("numbers"), "1").unwrap();
        crate::snapshot::save_work(&work, &slot.join("work")).unwrap();
        symlink("images/1", task.join("current")).unwrap();
        fs::create_dir(task.join("images/.2")).unwrap();
        fs::create_dir(task.join("images/0")).unwrap();
        retire(&task).unwrap();
        assert!(!task.join("images/.2").exists());
        assert!(!task.join("images/0").exists());
        fs::write(work.join("numbers"), "12").unwrap();
        crate::snapshot::restore_work(&task, &work).unwrap();
        assert_eq!(fs::read(work.join("numbers")).unwrap(), b"1");
        assert_eq!(fs::read(task.join("interrupted/numbers")).unwrap(), b"12");
        fs::remove_dir_all(job).unwrap();
    }
}
