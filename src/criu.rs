//! Checkpoint queued jobs with CRIU, which can also restore CUDA state.
//! compute-cuda moves GPU memory into host memory before each dump.
//!
//! On a CRIU worker, compute-keeper alone holds CAP_CHECKPOINT_RESTORE and
//! CAP_SYS_PTRACE. A CRIU job's supervisor, which holds neither, asks it to
//! start, dump and restore the job, which a warden runs inside the job's
//! sandbox. The supervisor decides when to checkpoint and handles GPU
//! state. It runs confined like the job, but in a Landlock domain of its
//! own, where /proc hides the job's processes and the CUDA driver refuses
//! its requests. The warden therefore lists and signals the job's
//! processes and runs the CUDA helper for it.
use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::{keeper, queue, shutdown, supervise, sys};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The drain's socket to compute-keeper, which opens sessions, or a CRIU
/// supervisor's session, which carries its requests.
static KEEPER: OnceLock<UnixStream> = OnceLock::new();

/// Take the keeper's socket that compute-keeper or the drain passed down,
/// so that nothing this process starts inherits it. Call at startup, while
/// only one thread runs.
pub fn claim_keeper() -> Result<()> {
    let socket = env::var_os(keeper::SOCKET);
    let pid = env::var_os(keeper::PID);
    // SAFETY: only one thread runs yet.
    unsafe {
        env::remove_var(keeper::SOCKET);
        env::remove_var(keeper::PID);
    }
    if let Some(pid) = pid {
        supervise::spare(pid.to_str().ok_or("invalid keeper PID")?.parse()?);
    }
    let Some(socket) = socket else {
        return Ok(());
    };
    let fd: RawFd = socket.to_str().ok_or("invalid keeper socket")?.parse()?;
    sys::set_inherited(fd, false).map_err(|error| format!("keeper socket: {error}"))?;
    // SAFETY: the parent left this descriptor open for this process alone.
    let socket = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    // Reject anything but a socket, so that a stray variable cannot make
    // this process write requests into some other file.
    socket.peer_addr()?;
    let _ = KEEPER.set(socket);
    Ok(())
}

/// Whether this process can reach compute-keeper.
pub fn keeper() -> bool {
    KEEPER.get().is_some()
}

/// A new connection to compute-keeper for the drain to pass to one CRIU
/// supervisor. The keeper then serves only it, so a supervisor that dies
/// while waiting leaves no reply for the next.
pub fn session() -> Result<OwnedFd> {
    let control = KEEPER
        .get()
        .ok_or("CRIU jobs need compute-keeper, which the worker module runs")?;
    let (ours, theirs) = UnixStream::pair()?;
    keeper::send(control, &[b"session"], &[theirs.as_fd()])?;
    Ok(ours.into())
}

fn ask(fields: &[&[u8]], files: &[BorrowedFd]) -> Result<Vec<Vec<u8>>> {
    let socket = KEEPER
        .get()
        .ok_or("CRIU jobs need compute-keeper, which the worker module runs")?;
    keeper::send(socket, fields, files)?;
    let (reply, _) = keeper::receive(socket)?.ok_or("compute-keeper has exited")?;
    match reply.first().map(Vec::as_slice) {
        Some(b"error") => Err(String::from_utf8_lossy(reply.get(1).map_or(&[][..], |e| e))
            .into_owned()
            .into()),
        Some(_) => Ok(reply),
        None => Err("empty reply from compute-keeper".into()),
    }
}

/// The status and error output of a CRIU run by the keeper.
fn ran(reply: &[Vec<u8>]) -> Result<(ExitStatus, String)> {
    let [kind, status, stderr] = reply else {
        return Err("unexpected reply from compute-keeper".into());
    };
    if kind != b"done" {
        return Err("unexpected reply from compute-keeper".into());
    }
    let status = ExitStatus::from_raw(std::str::from_utf8(status)?.parse()?);
    Ok((status, String::from_utf8_lossy(stderr).into_owned()))
}

/// How the job ended, once the keeper has collected it.
fn ended() -> Result<Option<ExitStatus>> {
    let reply = ask(&[b"wait"], &[])?;
    match reply.as_slice() {
        [kind, status] if kind == b"exited" => Ok(Some(ExitStatus::from_raw(
            std::str::from_utf8(status)?.parse()?,
        ))),
        [kind] if kind == b"running" => Ok(None),
        _ => Err("compute-keeper lost the job".into()),
    }
}

/// The job's Landlock ruleset, this process's cgroup if delegated, and its
/// CPUs, for the keeper to confine the job like this process.
fn confinement(dir: &Path) -> Result<(OwnedFd, Option<File>, Vec<u8>)> {
    let job = dir.ancestors().nth(3).ok_or("invalid job directory")?;
    let ruleset = queue::confine(job, queue::Confined::Checkpointed)?.into_fd();
    let cgroup = if env::var_os("COMPUTE_DELEGATED").is_some() {
        let own = fs::read_to_string("/proc/self/cgroup")?;
        let path = own
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))
            .ok_or("missing cgroup")?;
        Some(File::open(Path::new("/sys/fs/cgroup").join(path))?)
    } else {
        None
    };
    let cpus: Vec<String> = sys::cpus()?.iter().map(usize::to_string).collect();
    Ok((ruleset, cgroup, cpus.join(",").into_bytes()))
}

/// Have the keeper start JOB under DIR, and supervise it until it exits.
pub fn launch(dir: &Path, job: Vec<OsString>) -> Result<ExitStatus> {
    let (ruleset, cgroup, cpus) = confinement(dir)?;
    let argv: Vec<OsString> = ["nice", "-n", "19"]
        .into_iter()
        .map(OsString::from)
        .chain(job)
        .collect();
    let environment: Vec<Vec<u8>> = env::vars_os()
        .filter(|(key, _)| key != "XDG_STATE_HOME")
        .map(|(key, value)| {
            let mut entry = key.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            entry
        })
        .collect();
    let cwd = env::current_dir()?;
    let count = argv.len().to_string();
    let mut fields: Vec<&[u8]> = vec![
        b"launch",
        cwd.as_os_str().as_bytes(),
        &cpus,
        count.as_bytes(),
    ];
    fields.extend(argv.iter().map(|arg| arg.as_bytes()));
    fields.extend(environment.iter().map(Vec::as_slice));
    // The drain sends the supervisor's output to the job's log.
    // SAFETY: standard output and error stay open for this process's life.
    let (stdout, stderr) = unsafe { (BorrowedFd::borrow_raw(1), BorrowedFd::borrow_raw(2)) };
    let mut files = vec![stdout, stderr, ruleset.as_fd()];
    files.extend(cgroup.as_ref().map(AsFd::as_fd));
    let reply = ask(&fields, &files)?;
    let pid: u32 = match reply.as_slice() {
        [kind, pid] if kind == b"pid" => std::str::from_utf8(pid)?.parse()?,
        _ => return Err("unexpected reply from compute-keeper".into()),
    };
    // CRIU restores the same PID, which resume needs to find the job.
    queue::publish(dir, "pid", pid.to_string().as_bytes())?;
    Supervisor::new(dir, Vec::new())?.run()
}

/// Have the keeper restore the job in DIR from IMAGE, and return how CRIU ended
/// and what it said. After an error, CRIU has never run or nobody knows how it
/// fared.
fn restore(dir: &Path, image: &Path) -> Result<(ExitStatus, String)> {
    let pid: u32 = queue::read_job_text(&dir.join("pid"))?.trim().parse()?;
    if !image.exists() {
        return Err("no checkpoint to resume from".into());
    }
    if let Err(err) = retire(dir) {
        eprintln!("compute: could not remove interrupted dump: {err}");
    }
    let (ruleset, cgroup, cpus) = confinement(dir)?;
    let mut files = vec![ruleset.as_fd()];
    files.extend(cgroup.as_ref().map(AsFd::as_fd));
    let pid_text = pid.to_string();
    // The warden recorded the job's clocks before the dump. The job can
    // rewrite the record, so the keeper checks it.
    let mut record = Vec::new();
    let opened = queue::open_job_file(
        &image.join(crate::clock::RECORD),
        fs::OpenOptions::new().read(true),
    );
    match opened.and_then(|file| file.take(256).read_to_end(&mut record)) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            eprintln!("compute: the image has no clock record, so the job keeps the host's clocks");
        }
        Err(err) => {
            record.clear();
            eprintln!("compute: cannot read the job's clocks, so it keeps the host's: {err}");
        }
    }
    // The keeper checks that the job's recorded PID names the restored job.
    let mut reply = ask(
        &[
            b"restore",
            image.as_os_str().as_bytes(),
            pid_text.as_bytes(),
            &cpus,
            &record,
        ],
        &files,
    )
    .map_err(|err| io::Error::other(err.to_string()))?;
    if reply.len() == 4
        && let Some(note) = reply.pop()
    {
        eprintln!("compute: {}", String::from_utf8_lossy(&note));
    }
    ran(&reply)
}

/// Restore the job under DIR from its last image and supervise it.
pub fn resume(dir: &Path) -> Result<ExitStatus> {
    let image = dir.join("current");
    let (status, stderr) =
        restore(dir, &image).inspect_err(|err| crate::snapshot::postpone(&**err))?;
    if let Err(err) = explain(status, &stderr, &image, "restore") {
        // CRIU kills what it restored if it fails, so the job never ran.
        if !shutdown::stopping() {
            blame(dir).inspect_err(|err| crate::snapshot::postpone(err))?;
        }
        return Err(err);
    }
    let tree = job_tree()?;
    let suspended: Vec<_> = read_pids(&image.join("cuda"))?
        .into_iter()
        .filter(|pid| tree.contains(pid))
        .collect();
    eprintln!("compute: restored the job from its last CRIU checkpoint");
    Supervisor::new(dir, suspended)?.run().inspect_err(|_| {
        // The driver refused the job's GPU state, for example because it
        // is not ready yet after a boot.
        if crate::snapshot::restoring(dir)
            && !shutdown::stopping()
            && let Err(err) = blame(dir)
        {
            crate::snapshot::postpone(&err);
            eprintln!("compute: cannot record that the restore failed: {err}");
        }
    })
}

/// Note that the checkpoint that `current` names did not bring the job in DIR
/// back. Returns whether there is anything left to try.
pub fn blame(dir: &Path) -> io::Result<bool> {
    let Ok(newest) = current(dir) else {
        return Ok(false);
    };
    let others = previous(&dir.join("images"), newest)?.is_some()
        || !crate::rollback::aside(dir)?.is_empty();
    crate::snapshot::failed(dir, &newest.to_string(), others)
}

/// Ask the job's supervisor to save the job and stop it. Used by ExecStop
/// and by pausing. Returns once the image is durable or the job has ended.
pub fn request(runtime: &Path) -> Result<()> {
    // A request that gave up left its answer behind.
    let failed = runtime.join("stop-failed");
    let _ = fs::remove_file(&failed);
    let stop = runtime.join("stop");
    let own = std::process::id().to_string();
    queue::publish(runtime, "stop", own.as_bytes())?;
    // The supervisor takes "stop" away as it answers. One that still names
    // this process must not stop the job later. Leave that of someone else,
    // such as ExecStop's after one for a pause.
    let withdraw = || {
        if queue::read_job_text(&stop).is_ok_and(|asker| asker == own) {
            let _ = fs::remove_file(&stop);
        }
    };
    let seconds = env::var("COMPUTE_STOP_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while runtime.join("criu").exists() {
        if runtime.join("stopped").exists() {
            return Ok(());
        }
        // Leave the answer for anyone else who asked at the same time.
        if let Ok(err) = queue::read_job_text(&failed) {
            withdraw();
            return Err(err.into());
        }
        if Instant::now() >= deadline {
            withdraw();
            return Err("timed out waiting for a CRIU checkpoint".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// compute-keeper runs this program for CRIU's post-dump action, after
/// giving up its capabilities, to pair the image with a snapshot of the
/// working tree. It runs while all tasks are still stopped. Failure tells
/// CRIU to abandon the dump and resume the original process tree.
pub fn hook(action: &OsStr) -> ExitCode {
    if action != "post-dump" {
        // The keeper checks restored processes itself. Refuse anything else
        // rather than skip that check.
        eprintln!("compute: CRIU must run compute-keeper as its action script");
        return ExitCode::FAILURE;
    }
    let result = (|| -> Result<()> {
        let slot = PathBuf::from(env::var_os("COMPUTE_DUMP_SLOT").ok_or("missing dump slot")?);
        let job = slot.ancestors().nth(5).ok_or("invalid dump slot")?;
        crate::snapshot::save_work(&job.join("work"), &slot.join("work"))?;
        Ok(())
    })();
    if let Err(err) = result {
        eprintln!("compute: CRIU workspace snapshot failed: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Explain a failed CRIU ACTION from its STDERR and the log in IMAGES.
fn explain(status: ExitStatus, stderr: &str, images: &Path, action: &str) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    let log = queue::read_job_file(&images.join(format!("{action}.log"))).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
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
    if !stderr.trim().is_empty() {
        detail = format!("{} {detail}", stderr.trim());
    }
    Err(format!("criu {action} failed: {detail}").into())
}

/// Where the CUDA helper runs. The drain runs it for a plain job, whose
/// root process is PID and whose directory STATE keeps the helper's state.
/// A CRIU job's warden runs it, since the driver refuses requests from
/// outside the job's Landlock domain.
#[derive(Clone, Copy)]
pub enum Helper<'a> {
    Drain { pid: u32, state: &'a Path },
    Warden,
}

fn parse_pids(fields: &[Vec<u8>]) -> Result<Vec<u32>> {
    fields
        .iter()
        .map(|pid| Ok(std::str::from_utf8(pid)?.parse()?))
        .collect()
}

/// The CRIU job's live processes, which only its warden can see.
fn job_tree() -> Result<Vec<u32>> {
    match ask(&[b"tree"], &[])?.split_first() {
        Some((kind, pids)) if kind == b"pids" => parse_pids(pids),
        _ => Err("unexpected reply from compute-keeper".into()),
    }
}

/// Have the warden stop, continue or kill the CRIU job's processes.
fn signal_job(signal: &str) {
    if let Err(err) = ask(&[b"signal", signal.as_bytes()], &[]) {
        eprintln!("compute: cannot {signal} the job: {err}");
    }
}

fn run_or_stop(run: bool) {
    signal_job(if run { "continue" } else { "stop" });
}

/// Run compute-cuda with ACTION for PIDS, unless there is nothing to do.
fn cuda(action: &str, pids: &[u32], helper: Helper) -> Result<Option<Output>> {
    if pids.is_empty() {
        return Ok(None);
    }
    match helper {
        Helper::Drain { state, .. } => {
            let Some(program) = env::var_os("COMPUTE_CUDA_HELPER") else {
                return Ok(None);
            };
            let output = Command::new(program)
                .arg(action)
                .args(pids.iter().map(u32::to_string))
                .env("XDG_STATE_HOME", state)
                .stdin(Stdio::null())
                .output()?;
            Ok(Some(output))
        }
        Helper::Warden => {
            let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
            // The test driver keeps its state where the job's own goes.
            let state = env::var_os("XDG_STATE_HOME").unwrap_or_default();
            let mut fields: Vec<&[u8]> = vec![b"cuda", action.as_bytes(), state.as_bytes()];
            fields.extend(pids.iter().map(String::as_bytes));
            match ask(&fields, &[])?.as_slice() {
                [kind] if kind == b"none" => Ok(None),
                [kind, status, stdout, stderr] if kind == b"ran" => Ok(Some(Output {
                    status: ExitStatus::from_raw(std::str::from_utf8(status)?.parse()?),
                    stdout: stdout.clone(),
                    stderr: stderr.clone(),
                })),
                _ => Err("unexpected reply from compute-keeper".into()),
            }
        }
    }
}

/// Why GPU state could not leave the device.
struct Unsuspended {
    why: String,
    /// The processes whose state is in host memory all the same.
    parked: Vec<u32>,
}

/// Move the GPU state of PIDS into host memory. Returns the processes that
/// have some there now.
fn suspend(pids: &[u32], helper: Helper) -> std::result::Result<Vec<u32>, Unsuspended> {
    let failed = |why: String| Unsuspended {
        why,
        parked: Vec::new(),
    };
    let ran = cuda("suspend", pids, helper).map_err(|err| failed(err.to_string()))?;
    let Some(Output {
        status,
        stdout,
        stderr,
    }) = ran
    else {
        return Ok(Vec::new());
    };
    // Without a driver, no process can be using CUDA.
    if status.code() == Some(3) {
        return Ok(Vec::new());
    }
    let parked = String::from_utf8_lossy(&stdout)
        .split_whitespace()
        .map(str::parse)
        .collect::<std::result::Result<Vec<u32>, _>>()
        .map_err(|err| failed(err.to_string()))?;
    if status.success() {
        return Ok(parked);
    }
    let why = String::from_utf8_lossy(&stderr).trim().to_owned();
    Err(Unsuspended { why, parked })
}

/// Return the GPU state of PIDS to the device.
fn unsuspend(pids: &[u32], helper: Helper) -> Result<()> {
    match cuda("resume", pids, helper)? {
        Some(output) if !output.status.success() => Err(String::from_utf8_lossy(&output.stderr)
            .trim()
            .to_owned()
            .into()),
        _ => Ok(()),
    }
}

/// The processes that the job still has. There are none once its main process
/// has exited, since that ends the job.
fn living(helper: Helper) -> Result<Vec<u32>> {
    match helper {
        Helper::Drain { pid, .. } => {
            // One whose parent has exited comes to the drain.
            let mut living = supervise::tree(std::process::id())?;
            living.retain(|&process| process != std::process::id());
            Ok(if living.contains(&pid) {
                living
            } else {
                Vec::new()
            })
        }
        Helper::Warden => job_tree(),
    }
}

/// Drop those of PIDS that have exited, and say whether there were any.
fn forget_exited(pids: &mut Vec<u32>, helper: Helper) -> bool {
    // If this fails, the driver still says whether they are there.
    let Ok(living) = living(helper) else {
        return false;
    };
    let exited: Vec<u32> = pids.extract_if(.., |pid| !living.contains(pid)).collect();
    // Without any, the job is about to end.
    if !exited.is_empty() && !living.is_empty() {
        let message =
            format!("processes exited while their GPU state was in host memory: {exited:?}");
        match helper {
            Helper::Drain { state, .. } => queue::note(state, &message),
            Helper::Warden => eprintln!("compute: {message}"),
        }
    }
    !exited.is_empty()
}

/// The VRAM that the job still holds. State that is parked holds none.
fn on_device(helper: Helper) -> u64 {
    let pids = living(helper).unwrap_or_default();
    let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
    crate::resources::gpu_footprint(&pids.join(" ")).unwrap_or(0)
}

/// Park CUDA contexts while their CPU threads can still respond to the driver.
/// Returns the processes that have to return to the device later.
pub fn release_gpu(helper: Helper, log: impl Fn(&str)) -> Vec<u32> {
    let tree = match living(helper) {
        Ok(tree) => tree,
        Err(err) => {
            log(&format!("GPU release failed: {err}"));
            return Vec::new();
        }
    };
    match suspend(&tree, helper) {
        Ok(pids) => {
            if pids.is_empty() {
                log("no CUDA contexts released");
            } else {
                log("released GPU state to host memory");
            }
            pids
        }
        Err(Unsuspended { why, parked }) => {
            log(&format!("GPU release failed: {why}"));
            if !parked.is_empty() {
                log(&format!(
                    "processes with GPU state left in host memory: {parked:?}"
                ));
            }
            parked
        }
    }
}

/// Why parked GPU state cannot return to the device yet, if the worker
/// can tell. The VRAM reserve stays free, so the monitor does not park the
/// job again at once.
fn vram_short(footprint: u64) -> Option<String> {
    use crate::resources::gib;
    let needs = format!("needs {} of VRAM", gib(footprint));
    match crate::resources::gpu()?.free {
        None => Some(format!("{needs}, less free than the reserve")),
        Some(free) if free < footprint => Some(format!("{needs}, {} free", gib(free))),
        Some(_) => None,
    }
}

/// Try to restore the parked GPU state of PIDS, except of those that have
/// exited, which it drops. Returns why it stays in host memory for now if the
/// driver has no room for all of it on the device, and an error if it can
/// never return. The job's threads must run meanwhile.
fn unpark(pids: &mut Vec<u32>, helper: Helper) -> Result<Option<String>> {
    // The kernel frees the memory of a killed process, which can hold all of
    // its GPU state, before the process is gone.
    const EXIT: Duration = Duration::from_secs(10);
    forget_exited(pids, helper);
    let err = loop {
        let Err(err) = unsuspend(pids, helper) else {
            return Ok(None);
        };
        if err.to_string().contains("CUDA_ERROR_OUT_OF_MEMORY") {
            break err;
        }
        // The driver also refuses a process that exits just then.
        let deadline = Instant::now() + EXIT;
        while !forget_exited(pids, helper) {
            if Instant::now() >= deadline {
                return Err(format!("cannot resume GPU state: {err}").into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    // Some processes can have their state back. Park all of them again, or
    // they would hold VRAM through a pause, and CRIU could not dump the job.
    if let Err(Unsuspended { why, .. }) = suspend(pids, helper) {
        eprintln!("compute: cannot park all GPU state again: {why}");
    }
    Ok(Some(err.to_string()))
}

/// Return the parked GPU state of PIDS to the device once there is VRAM for
/// what the job lacks, retrying a driver that runs out of memory with backoff.
/// FOOTPRINT tells how many bytes the job needs there with only the given
/// processes left, or with all of them if that is unknown. Those that have
/// exited get nothing back, and the rest of the job goes on.
/// Without PIDS, the state never left the device and needs no more room
/// there. RUN continues or stops the job's CPU threads, which stay stopped
/// while the job waits. HOLD names a reason to keep waiting, such as a new
/// pause. REPORT records why the job waits. Returns false without restoring
/// if INTERRUPTED says to give up.
pub fn return_gpu(
    pids: &[u32],
    helper: Helper,
    footprint: impl Fn(Option<&[u32]>) -> u64,
    run: impl Fn(bool),
    hold: impl Fn() -> Option<String>,
    interrupted: impl Fn() -> bool,
    report: impl Fn(Option<&str>),
) -> Result<bool> {
    const FIRST: Duration = Duration::from_secs(2);
    let mut pids = pids.to_vec();
    let mut delay = FIRST;
    let mut held = None;
    loop {
        if interrupted() {
            report(None);
            return Ok(false);
        }
        forget_exited(&mut pids, helper);
        let hold_now = hold();
        if hold_now != held {
            delay = FIRST;
            held = hold_now;
        }
        let short = || {
            // The driver can fail to park a part again that it has restored.
            let lacks =
                || footprint(living(helper).ok().as_deref()).saturating_sub(on_device(helper));
            (!pids.is_empty()).then(|| vram_short(lacks())).flatten()
        };
        let why = match held.clone().or_else(short) {
            Some(why) => {
                // A pause that ends continues every process below the drain,
                // also those that were stopped to wait here.
                run(false);
                why
            }
            None if pids.is_empty() => {
                // The job's supervisor may have a reason of its own to report
                // once it goes on.
                report(None);
                run(true);
                return Ok(true);
            }
            None => {
                run(true);
                let refused = unpark(&mut pids, helper);
                let Ok(Some(why)) = refused else {
                    report(None);
                    return refused.map(|_| true);
                };
                run(false);
                format!("the driver could not restore it yet: {why}")
            }
        };
        report(Some(&why));
        let until = Instant::now() + delay;
        let mut look = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until && !interrupted() && hold() == held {
            std::thread::sleep(Duration::from_millis(200));
            // The job can need less by then, or be over.
            if held.is_none() && Instant::now() >= look {
                look = Instant::now() + Duration::from_secs(1);
                if forget_exited(&mut pids, helper) {
                    break;
                }
            }
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

/// Record in the job directory why its GPU state waits in host memory.
pub fn report_wait(job: &Path, why: Option<&str>) {
    let _ = match why {
        Some(why) => queue::publish(job, queue::GPU_WAIT, why.as_bytes()),
        None => queue::remove_if_exists(&job.join(queue::GPU_WAIT)).map(drop),
    };
}

/// Record whether the GPU state of the job whose state is in DIR is in host
/// memory, or on its way there or back.
fn mark_parked(dir: &Path, parked: bool) {
    let Some(job) = dir.ancestors().nth(3) else {
        return;
    };
    // Without the mark the drain only takes the job for larger than it is.
    let _ = if parked {
        queue::publish(job, queue::GPU_PARKED, b"")
    } else {
        fs::remove_file(job.join(queue::GPU_PARKED))
    };
}

fn read_pids(path: &Path) -> Result<Vec<u32>> {
    match queue::read_job_text(path) {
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

/// The generation `current` points to in the CRIU job's directory DIR.
/// Never guess the active generation from a damaged or legacy pointer.
fn current(dir: &Path) -> io::Result<u64> {
    let current = dir.join("current").read_link()?;
    let number = current
        .strip_prefix("images")
        .ok()
        .and_then(|rest| rest.to_str())
        .and_then(|rest| rest.parse::<u64>().ok());
    match number {
        Some(number) if generations(&dir.join("images"))?.contains(&number) => Ok(number),
        _ => Err(crate::snapshot::hopeless("invalid CRIU checkpoint pointer")),
    }
}

/// The generation in IMAGES before NUMBER, to fall back on.
fn previous(images: &Path, number: u64) -> io::Result<Option<u64>> {
    Ok(generations(images)?
        .into_iter()
        .filter(|&n| n < number)
        .max())
}

// Only the supervisor calls this, between dumps. Keep the current generation
// and the one before it, to fall back on if the current one is unusable.
fn retire(dir: &Path) -> io::Result<()> {
    let images = dir.join("images");
    if !images.is_dir() {
        return Ok(());
    }
    let current = current(dir)?;
    let previous = previous(&images, current)?;
    for item in fs::read_dir(&images)? {
        let item = item?;
        let name = item.file_name();
        let Some(s) = name.to_str() else { continue };
        let Ok(number) = s.strip_prefix('.').unwrap_or(s).parse::<u64>() else {
            continue;
        };
        let kept = !s.starts_with('.') && (number == current || Some(number) == previous);
        if kept || !item.file_type()?.is_dir() {
            continue;
        }
        if s.starts_with('.') {
            crate::btrfs::remove(&images.join(format!(".{number}")))?;
        } else {
            discard_generation(&images, number, &item.path())?;
        }
    }
    Ok(())
}

/// Remove generation NUMBER of IMAGES, in PATH. Mark it partial first, since
/// its removal can be interrupted.
fn discard_generation(images: &Path, number: u64, path: &Path) -> io::Result<()> {
    let partial = images.join(format!(".{number}"));
    if partial.try_exists()? {
        crate::btrfs::remove(&partial)?;
    }
    fs::rename(path, &partial)?;
    crate::btrfs::remove(&partial)
}

/// Lists the checksums of a generation's images.
const MANIFEST: &str = "manifest";

// The process images in GENERATION, by name.
fn image_names(generation: &Path) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(generation)? {
        let entry = entry?;
        let name = entry.file_name();
        if Path::new(&name).extension().is_some_and(|e| e == "img") {
            if !entry.file_type()?.is_file() {
                return Err(io::Error::other(format!(
                    "{} is not a regular file",
                    name.to_string_lossy()
                )));
            }
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Record the checksums of the images in GENERATION, so that a restore can
/// tell whether they have changed since.
fn record_checksums(generation: &Path) -> Result<()> {
    let names = image_names(generation)?;
    let summed = Command::new("b2sum")
        .arg("--")
        .args(&names)
        .current_dir(generation)
        .stdin(Stdio::null())
        .output()?;
    if !summed.status.success() {
        return Err(String::from_utf8_lossy(&summed.stderr)
            .trim()
            .to_owned()
            .into());
    }
    queue::publish(generation, MANIFEST, &summed.stdout)?;
    Ok(())
}

/// Check the images in GENERATION against their checksums, and say what is wrong
/// with them if they do not match. Generations from before checksums pass
/// unchecked. An error means that there was no way to tell.
pub fn verify(generation: &Path) -> io::Result<std::result::Result<(), String>> {
    let manifest = match queue::read_job_file(&generation.join(MANIFEST)) {
        Ok(manifest) => manifest,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Ok(())),
        Err(err) if crate::snapshot::shortage(&err) => return Err(err),
        Err(err) => return Ok(Err(format!("cannot read its checksums: {err}"))),
    };
    let mut listed: Vec<&[u8]> = manifest
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| line.splitn(2, |&b| b == b' ').nth(1).unwrap_or_default())
        .map(|name| name.strip_prefix(b" ").unwrap_or(name))
        .collect();
    listed.sort();
    let present = match image_names(generation) {
        Ok(present) => present,
        Err(err) if crate::snapshot::shortage(&err) => return Err(err),
        Err(err) => return Ok(Err(err.to_string())),
    };
    if listed
        != present
            .iter()
            .map(|name| name.as_bytes())
            .collect::<Vec<_>>()
    {
        return Ok(Err("its images differ from those it recorded".into()));
    }
    let checked = Command::new("b2sum")
        .args(["--check", "--strict", "--quiet", "--", MANIFEST])
        .current_dir(generation)
        .stdin(Stdio::null())
        .output()?;
    if checked.status.success() {
        return Ok(Ok(()));
    }
    // The kernel may have killed it to free memory, or a wrapper could not
    // start it.
    if checked.status.code().is_none_or(|code| code >= 126) {
        let status = checked.status;
        return Err(io::Error::other(format!("cannot check it: {status}")));
    }
    let mut why = String::from_utf8_lossy(&checked.stdout).into_owned();
    why.push_str(&String::from_utf8_lossy(&checked.stderr));
    Ok(Err(why.split_whitespace().collect::<Vec<_>>().join(" ")))
}

/// Before a restore, make sure that `current` names intact images that the
/// last restore did not REJECT, falling back to the generation before it, or
/// to one that the job went back past, if not.
pub fn choose(dir: &Path, rejected: Option<&str>) -> Result<()> {
    let images = dir.join("images");
    // Jobs dumped before generations keep a single image in place.
    if !images.is_dir() {
        return Ok(());
    }
    let newest = current(dir)?;
    // A crash can leave a newer one that `current` does not name yet: one
    // that was just saved, or one that the job was returning to. Without an
    // older one, keep it to fall back on.
    if previous(&images, newest)?.is_none() {
        for number in generations(&images)?.into_iter().filter(|&n| n > newest) {
            let generation = images.join(number.to_string());
            crate::rollback::set_aside(dir, number, &generation)?;
        }
    }
    let why = if rejected == Some(newest.to_string().as_str()) {
        "could not be restored".into()
    } else {
        match verify(&images.join(newest.to_string()))? {
            Ok(()) => return Ok(()),
            Err(why) => format!("is damaged ({why})"),
        }
    };
    let mut other = match previous(&images, newest)? {
        Some(number) if verify(&images.join(number.to_string()))?.is_ok() => Some(number),
        _ => None,
    };
    if other.is_none() {
        for (number, path) in crate::rollback::aside(dir)?.into_iter().rev() {
            if verify(&path)?.is_ok() {
                reinstate(&images, number, &path)?;
                other = Some(number);
                break;
            }
        }
    }
    let Some(other) = other else {
        return Err(format!("no usable checkpoint (generation {newest} {why})").into());
    };
    let why =
        format!("checkpoint generation {newest} {why}, so the job resumes from generation {other}");
    eprintln!("compute: {why}");
    point_to(dir, other)?;
    // Only now, or an attempt that fails here would say so each time.
    crate::faults::leave(&why);
    discard_generation(&images, newest, &images.join(newest.to_string()))?;
    Ok(())
}

/// Point the CRIU job in DIR at generation NUMBER.
fn point_to(dir: &Path, number: u64) -> io::Result<()> {
    let target = Path::new("images").join(number.to_string());
    queue::repoint(dir, "current", &target)
}

/// Move the checkpoint in ASIDE back among IMAGES as generation NUMBER.
fn reinstate(images: &Path, number: u64, aside: &Path) -> io::Result<()> {
    fs::rename(aside, images.join(number.to_string()))?;
    File::open(images)?.sync_all()
}

/// The checkpoints that the CRIU job in DIR could be restored from, by
/// number, not counting those it went back past.
pub fn kept(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    // Until the first is complete, none is current.
    current(dir)?;
    let images = dir.join("images");
    Ok(generations(&images)?
        .into_iter()
        .map(|number| (number, images.join(number.to_string())))
        .collect())
}

/// Make checkpoint NUMBER of the stopped CRIU job in DIR its last one, and
/// set newer ones aside. Returns false if there is no such checkpoint.
/// Repeating this after an interruption completes it.
pub fn go_back(dir: &Path, number: u64) -> io::Result<bool> {
    let images = dir.join("images");
    let newest = current(dir)?;
    if !generations(&images)?.contains(&number) {
        match crate::rollback::find_aside(dir, number)? {
            Some(aside) => reinstate(&images, number, &aside)?,
            None => return Ok(false),
        }
    }
    if newest != number {
        point_to(dir, number)?;
    }
    for (n, generation) in kept(dir)? {
        if n > number {
            crate::rollback::set_aside(dir, n, &generation)?;
        }
    }
    Ok(true)
}

// The running job can plant links and FIFOs in a new generation, so sync
// only the files and directories there, without following links.
fn sync_generation(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_file() {
            queue::open_job_file(&entry.path(), fs::OpenOptions::new().read(true))?.sync_all()?;
        } else if kind.is_dir() {
            queue::sync_job_dir(&entry.path())?;
        }
    }
    queue::sync_job_dir(dir)
}

enum Saved {
    Yes,
    // The dump failed and the job runs on.
    No(String),
    // The dump ended the job, but its image could not be kept.
    Lost(String),
}

/// Make a directory for the job's next image generation in IMAGES, and return
/// it with the generation's number.
fn next_generation(images: &Path) -> io::Result<(u64, PathBuf)> {
    fs::create_dir_all(images)?;
    let number = generations(images)?.into_iter().max().map_or(0, |n| n + 1);
    let partial = images.join(format!(".{number}"));
    if partial.exists() {
        crate::btrfs::remove(&partial)?;
    }
    fs::create_dir(&partial)?;
    Ok((number, partial))
}

/// Remove what a failed dump left in PARTIAL. Nothing takes it for an image,
/// and the next one that works retires it too.
fn discard(partial: &Path) {
    if let Err(err) = crate::btrfs::remove(partial) {
        eprintln!("compute: cannot remove a failed checkpoint: {err}");
    }
}

/// Write a new image generation and point `current` at it. PARKED lists the
/// processes whose GPU state is in host memory. If it names any, a foreground
/// app may still own the GPU, so leave them parked if the dump fails. State
/// that only this dump moved returns at once, unless someone else has taken
/// its VRAM or the driver fails, and then stays in PARKED too. An image that
/// cannot be kept is discarded, and the one before stays. An error means that
/// the job cannot continue.
fn checkpoint(dir: &Path, keep_running: bool, parked: &mut Vec<u32>) -> Result<Saved> {
    let images = dir.join("images");
    let began = Instant::now();
    // The job runs on if there is no room even for this.
    let (number, partial) = match next_generation(&images) {
        Ok(next) => next,
        Err(err) => return Ok(Saved::No(format!("cannot begin a checkpoint: {err}"))),
    };
    let borrowed = parked.is_empty();
    if borrowed {
        mark_parked(dir, true);
    }
    // A pause that failed can have parked only some of the processes.
    let moved = match job_tree() {
        Ok(tree) => suspend(&tree, Helper::Warden),
        Err(err) => Err(Unsuspended {
            why: err.to_string(),
            parked: parked.clone(),
        }),
    };
    match moved {
        Ok(all) if borrowed || !all.is_empty() => *parked = all,
        Ok(_) => {}
        Err(Unsuspended { why, parked: left }) => {
            if borrowed || !left.is_empty() {
                *parked = left;
            }
            if parked.is_empty() {
                mark_parked(dir, false);
            }
            discard(&partial);
            return Ok(Saved::No(format!("cannot suspend GPU state: {why}")));
        }
    }
    let suspended = parked.clone();
    let paired = dir.join("paired").exists();
    let flag = |on: bool| if on { &b"1"[..] } else { &b"0"[..] };
    // The warden dumps only the job it started or restored.
    let dumped = ask(
        &[
            b"dump",
            partial.as_os_str().as_bytes(),
            flag(keep_running),
            flag(paired),
        ],
        &[],
    )
    .and_then(|reply| ran(&reply))
    .and_then(|(status, stderr)| explain(status, &stderr, &partial, "dump"));
    // A failed dump leaves the job running.
    if borrowed && (keep_running || dumped.is_err()) {
        match unpark(parked, Helper::Warden)? {
            None => {
                parked.clear();
                mark_parked(dir, false);
            }
            Some(why) => eprintln!("compute: GPU state stays in host memory for now: {why}"),
        }
    }
    let froze = began.elapsed();
    if let Err(err) = dumped {
        // Keep the log of the last failed dump for diagnosis.
        let _ = fs::rename(partial.join("dump.log"), dir.join("criu-dump.log"));
        discard(&partial);
        return Ok(Saved::No(err.to_string()));
    }
    if let Err(err) = keep(dir, &partial, number, &suspended, froze) {
        // The image may have filled the disk.
        discard(&partial);
        let why = format!("cannot keep the checkpoint: {err}");
        return Ok(if keep_running {
            Saved::No(why)
        } else {
            Saved::Lost(why)
        });
    }
    if let Err(err) = retire(dir).and_then(|()| crate::rollback::forget_aside(dir)) {
        eprintln!("compute: could not retire old CRIU checkpoint: {err}");
    }
    Ok(Saved::Yes)
}

/// Make the finished dump in PARTIAL the last checkpoint of the job in DIR.
/// NUMBER is its own, SUSPENDED lists the processes whose GPU state it holds,
/// and the job stood still for as long as FROZE. After an error, the checkpoint
/// before is still the last one, and the dump is in PARTIAL again.
fn keep(dir: &Path, partial: &Path, number: u64, suspended: &[u32], froze: Duration) -> Result<()> {
    if dir.join("paired").exists() && !partial.join("work").is_dir() {
        return Err("CRIU completed without a workspace snapshot".into());
    }
    let pids: Vec<_> = suspended.iter().map(u32::to_string).collect();
    queue::publish(partial, "cuda", pids.join("\n").as_bytes())?;
    if let Err(err) = crate::compat::record(partial) {
        eprintln!("compute: cannot record where the checkpoint was written: {err}");
    }
    crate::pace::record(partial, froze);
    // Without checksums the generation is still usable, but unverified.
    if let Err(err) = record_checksums(partial) {
        eprintln!("compute: cannot record the checkpoint's checksums: {err}");
    }
    sync_generation(partial)?;
    let number = crate::rollback::assign(dir, number).unwrap_or_else(|err| {
        eprintln!("compute: cannot record the checkpoint's number: {err}");
        number
    });
    let images = dir.join("images");
    let complete = images.join(number.to_string());
    fs::rename(partial, &complete)?;
    let pointed = File::open(&images)
        .and_then(|images| images.sync_all())
        .and_then(|()| point_to(dir, number));
    match pointed {
        // It can fail to sync the pointer once that names the new one. Both
        // are there for a restore, whichever it finds after a crash.
        Err(err) if current(dir).is_ok_and(|newest| newest == number) => {
            eprintln!("compute: cannot sync the last checkpoint's name: {err}");
        }
        Err(err) => {
            // Only under this name may it be removed bit by bit.
            fs::rename(&complete, partial)?;
            return Err(err.into());
        }
        Ok(()) => {}
    }
    Ok(())
}

fn mark(runtime: Option<&Path>, name: &str, text: &str) {
    if let Some(runtime) = runtime {
        // The job can write here too, so replace what it may have left.
        let _ = queue::publish(runtime, name, text.as_bytes());
    }
}

/// Supervises a CRIU job until it exits.
struct Supervisor<'a> {
    /// Where the job's state and images are.
    dir: &'a Path,
    /// The job's directory in the queue.
    job: Option<PathBuf>,
    /// The unit's runtime directory, where others ask for a stop.
    runtime: Option<PathBuf>,
    request: crate::resources::Request,
    pace: crate::pace::Pace,
    /// The processes whose GPU state is in host memory. It stays there through
    /// a stop that fails, and returns once nothing holds the job any more.
    parked: Vec<u32>,
    /// Whether that is still so from a restore, which is complete only once
    /// the state is back.
    restoring: bool,
    /// Whether the last stop was refused. The unit's own stop outlasts that.
    refused: bool,
}

impl<'a> Supervisor<'a> {
    /// Begin to supervise the job in DIR. RESTORED lists the processes whose
    /// GPU state a restore left in host memory.
    fn new(dir: &'a Path, restored: Vec<u32>) -> Result<Self> {
        let runtime = shutdown::runtime();
        if let Some(runtime) = &runtime {
            for stale in ["stop", "stopped", "stop-failed"] {
                let _ = fs::remove_file(runtime.join(stale));
            }
        }
        mark(runtime.as_deref(), "criu", &std::process::id().to_string());
        let job = dir.ancestors().nth(3).map(Path::to_owned);
        let (request, fixed) = match &job {
            Some(job) => {
                let job = queue::decode(&queue::read_job_file(&job.join("command"))?)?;
                (job.request, job.fixed)
            }
            None => Default::default(),
        };
        let interval = queue::read_job_text(&dir.join("interval"))?;
        let pace = crate::pace::Pace::new(dir, interval.trim().parse()?, fixed);
        let restoring = !restored.is_empty();
        if !restoring {
            mark_parked(dir, false);
            crate::snapshot::restored(dir);
        }
        Ok(Self {
            dir,
            job,
            runtime,
            request,
            pace,
            parked: restored,
            restoring,
            refused: false,
        })
    }

    /// The queue-wide pause, which the drain mirrors, since the queue is out
    /// of reach.
    fn mirrored(&self) -> Option<Vec<u8>> {
        let path = self.runtime.as_ref()?.join(queue::MIRRORED_PAUSE);
        queue::read_job_file(&path).ok()
    }

    fn gpu_paused(&self) -> bool {
        queue::gpu_paused(self.mirrored())
    }

    /// Why the job's GPU state should stay off the device. After a stop that
    /// was refused, that can be a full pause, which suspends the job as it is.
    fn hold(&self) -> Option<String> {
        queue::hold(self.job.as_deref()?, self.mirrored())
    }

    /// Whether someone asks for a stop. ExecStop marks the unit as stopping,
    /// and pausing asks with "stop".
    fn stop_requested(&self) -> bool {
        self.runtime.as_ref().is_some_and(|runtime| {
            runtime.join("stopping").exists() || runtime.join("stop").exists()
        })
    }

    /// The VRAM that the job holds, as the drain records it in the job's
    /// directory. Parking or dumping moves that much into host memory, so wait
    /// until the host has room.
    fn footprint(&self) -> u64 {
        self.job
            .as_deref()
            .map_or(0, |job| queue::parking(job, &self.request))
    }

    /// Record why host memory cannot take the job's GPU state.
    fn held(&self, why: Option<&str>) {
        let Some(job) = &self.job else { return };
        let _ = match why {
            Some(why) => queue::publish(job, queue::GPU_HELD, why.as_bytes()),
            None => fs::remove_file(job.join(queue::GPU_HELD)),
        };
    }

    /// Move the job's GPU state into host memory. Returns None while the host
    /// has no room for it, and an empty list if nothing left the device.
    fn park(&self) -> Option<Vec<u32>> {
        match crate::resources::parking_room(self.footprint()) {
            Ok(()) => {
                self.held(None);
                mark_parked(self.dir, true);
                let pids = release_gpu(Helper::Warden, |message| eprintln!("compute: {message}"));
                if pids.is_empty() {
                    mark_parked(self.dir, false);
                }
                Some(pids)
            }
            Err(why) => {
                // Status reads the file, so publish it before the log says so.
                let first = self
                    .job
                    .as_deref()
                    .is_some_and(|job| !job.join(queue::GPU_HELD).exists());
                self.held(Some(&why));
                if first {
                    eprintln!("compute: GPU state stays on the device: {why}");
                }
                None
            }
        }
    }

    /// Record why the job's GPU state waits in host memory.
    fn report(&self, why: Option<&str>) {
        if let Some(job) = &self.job {
            report_wait(job, why);
        }
    }

    /// Report that a checkpoint failed for the reason ERR. If it was to STOP the
    /// job, this answers everyone who asked for that until now, also while the
    /// dump ran. They stop waiting, so none of their requests may stop the job
    /// later. One that comes after this is a new one.
    fn refuse(&mut self, stop: bool, err: &str) {
        crate::faults::leave(err);
        if stop {
            if let Some(runtime) = &self.runtime {
                let _ = fs::remove_file(runtime.join("stop"));
            }
            self.refused = true;
            mark(self.runtime.as_deref(), "stop-failed", err);
        }
    }

    /// Checkpoint on schedule and on request until the job exits.
    fn run(mut self) -> Result<ExitStatus> {
        loop {
            if let Some(status) = ended()? {
                shutdown::unregister();
                return Ok(status);
            }
            match self.pause().and_then(|()| self.save()) {
                // A checkpoint takes a while, so look at the job again at once.
                Ok(true) => {}
                Ok(false) => std::thread::sleep(Duration::from_millis(200)),
                // The job cannot go on.
                Err(err) => {
                    signal_job("kill");
                    shutdown::unregister();
                    return Err(err);
                }
            }
        }
    }

    /// Suspend the job while the GPU is paused, and return any GPU state that is
    /// parked, also after a restore or a stop that failed. A new stop comes
    /// first, and saves a job with parked state without returning it.
    fn pause(&mut self) -> Result<()> {
        if self.stop_requested() || (self.parked.is_empty() && !self.gpu_paused()) {
            return Ok(());
        }
        let started = Instant::now();
        let mut short = false;
        if self.parked.is_empty() {
            let pids = self.park();
            short = pids.is_none();
            self.parked = pids.unwrap_or_default();
            signal_job("stop");
            eprintln!("compute: suspended in memory");
        } else {
            signal_job("stop");
        }
        let mut retry = Instant::now() + Duration::from_secs(5);
        while self.gpu_paused() && !self.stop_requested() {
            std::thread::sleep(Duration::from_millis(200));
            if short && Instant::now() >= retry {
                retry = Instant::now() + Duration::from_secs(5);
                // The driver needs the job's threads to answer.
                signal_job("continue");
                let pids = self.park();
                short = pids.is_none();
                self.parked = pids.unwrap_or_default();
                signal_job("stop");
            }
        }
        self.held(None);
        if !self.parked.is_empty() {
            self.return_parked()?;
        }
        self.pace.waited(started.elapsed());
        if self.parked.is_empty() {
            signal_job("continue");
            if self.restoring {
                self.restoring = false;
                crate::snapshot::restored(self.dir);
            } else if !self.stop_requested() {
                eprintln!("compute: resumed");
            }
        }
        Ok(())
    }

    /// Return the parked state once nothing holds the job and the device has
    /// room, unless the unit stops first. It waits in host memory until then,
    /// with the job stopped.
    fn return_parked(&mut self) -> Result<()> {
        let returned = return_gpu(
            &self.parked,
            Helper::Warden,
            |living| {
                let exited = self.job.as_ref().map(|job| queue::exited_vram(job, living));
                self.footprint().saturating_sub(exited.unwrap_or(0))
            },
            run_or_stop,
            || self.hold(),
            || self.stop_requested(),
            |why| self.report(why),
        )?;
        if returned {
            self.parked.clear();
            mark_parked(self.dir, false);
        }
        Ok(())
    }

    /// Answer a request to stop, for which CRIU has killed the job. Whoever
    /// asked then stops this process.
    fn stopped(&self) -> ! {
        mark(self.runtime.as_deref(), "stopped", "");
        loop {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Save the job if a checkpoint is due or someone asks for one, and return
    /// whether it was time for that. A stop then ends the job, and this waits
    /// for the end of its own process. An error means that the job cannot
    /// continue.
    fn save(&mut self) -> Result<bool> {
        // Each "stop" is a request of its own. The unit's own stop outlasts
        // one that was refused, and must not ask again.
        let asked = self
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.join("stop").exists());
        self.refused &= !asked && self.stop_requested();
        let stop = self.stop_requested() && !self.refused;
        let running = self.parked.is_empty();
        let manual = running
            && self
                .job
                .as_ref()
                .is_some_and(|job| fs::remove_file(job.join("checkpoint")).is_ok());
        if !(stop || manual || (running && self.pace.due())) {
            return Ok(false);
        }
        let room = crate::storage::checkpoint(self.dir)
            .map_err(|err| err.to_string())
            .and_then(|()| {
                // A pause can have parked only a part.
                let moves = if running {
                    self.footprint()
                } else {
                    on_device(Helper::Warden)
                };
                crate::resources::parking_room(moves).map_err(|why| format!("GPU state {why}"))
            });
        if let Err(err) = room {
            eprintln!("compute: skipping checkpoint: {err}");
            self.refuse(stop, &err);
            self.pace.done(false);
            return Ok(true);
        }
        // CRIU saves stopped processes as stopped.
        if !running {
            signal_job("continue");
        }
        let saved = checkpoint(self.dir, !stop, &mut self.parked);
        self.pace.done(matches!(saved, Ok(Saved::Yes)));
        match saved {
            Ok(Saved::Yes) if stop => self.stopped(),
            // The job goes on from the checkpoint before, like one that
            // crashed, so give the same answer.
            Ok(Saved::Lost(err)) if current(self.dir).is_ok() => {
                let why = format!("{err}, so the job resumes from the one before");
                eprintln!("compute: {why}");
                match &self.runtime {
                    Some(runtime) if shutdown::stopping() => {
                        crate::faults::leave_at_stop(runtime, &why);
                    }
                    _ => crate::faults::leave(&why),
                }
                self.stopped();
            }
            Ok(Saved::Lost(err)) => return Err(err.into()),
            Ok(Saved::Yes) => {
                if manual {
                    eprintln!("compute: manual checkpoint complete");
                }
            }
            Ok(Saved::No(err)) => {
                eprintln!("compute: checkpoint failed: {err}");
                self.refuse(stop, &err);
            }
            Err(err) => return Err(err),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_request_to_stop_waits_for_its_own_answer() {
        let runtime = env::temp_dir().join(format!("compute-criu-stop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&runtime);
        fs::create_dir_all(&runtime).unwrap();
        let (stop, failed) = (runtime.join("stop"), runtime.join("stop-failed"));
        fs::write(runtime.join("criu"), "").unwrap();
        // The supervisor gave this answer after whoever asked had given up.
        fs::write(&failed, "too late").unwrap();
        // It then either takes the next request or answers without having
        // seen it, and someone else may ask before the answer is read.
        for (taken, other) in [(true, false), (false, false), (true, true)] {
            let why = std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !stop.exists() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    assert!(!failed.exists());
                    if taken {
                        fs::remove_file(&stop).unwrap();
                    }
                    if other {
                        queue::publish(&runtime, "stop", b"other").unwrap();
                    }
                    queue::publish(&runtime, "stop-failed", b"no room").unwrap();
                });
                request(&runtime).unwrap_err().to_string()
            });
            assert_eq!(why, "no room");
            assert_eq!(stop.exists(), other);
            assert!(failed.exists());
        }
        fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn a_planted_fifo_or_link_in_a_generation_is_never_opened() {
        let dir = env::temp_dir().join(format!("compute-criu-sync-{}", std::process::id()));
        fs::create_dir_all(dir.join("work")).unwrap();
        fs::write(dir.join("pages-1.img"), "pages").unwrap();
        let fifo = dir.join("cuda");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        symlink(&fifo, dir.join("dump.log")).unwrap();
        // A blocking open of either would wait for a writer forever.
        let synced = sync_generation(&dir);
        let pids = read_pids(&fifo);
        let log = queue::read_job_file(&dir.join("dump.log"));
        fs::remove_dir_all(&dir).unwrap();
        synced.unwrap();
        assert!(pids.is_err() && log.is_err());
    }

    #[test]
    fn paired_restore_displaces_uncheckpointed_writes() {
        let job = env::temp_dir().join(format!("compute-criu-pair-{}", std::process::id()));
        let work = job.join("work");
        let task = job.join("compute/jobs/task");
        let slot = task.join("images/2");
        fs::create_dir_all(&slot).unwrap();
        fs::create_dir(&work).unwrap();
        fs::write(work.join("numbers"), "1").unwrap();
        crate::snapshot::save_work(&work, &slot.join("work")).unwrap();
        symlink("images/2", task.join("current")).unwrap();
        fs::create_dir(task.join("images/.3")).unwrap();
        fs::create_dir(task.join("images/1")).unwrap();
        fs::create_dir(task.join("images/0")).unwrap();
        retire(&task).unwrap();
        assert!(!task.join("images/.3").exists());
        assert!(!task.join("images/0").exists());
        // The one before the current generation remains to fall back on.
        assert!(task.join("images/1").exists());
        fs::write(work.join("numbers"), "12").unwrap();
        crate::snapshot::restore_work(&task, &work).unwrap();
        assert_eq!(fs::read(work.join("numbers")).unwrap(), b"1");
        assert_eq!(fs::read(task.join("interrupted/numbers")).unwrap(), b"12");
        fs::remove_dir_all(job).unwrap();
    }

    #[test]
    fn a_dump_that_cannot_become_current_is_partial_again() {
        let task = env::temp_dir().join(format!("compute-criu-keep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&task);
        let partial = task.join("images/.2");
        fs::create_dir_all(task.join("images/1")).unwrap();
        fs::create_dir(&partial).unwrap();
        fs::write(partial.join("pages-1.img"), "pages").unwrap();
        point_to(&task, 1).unwrap();
        let keep = || keep(&task, &partial, 2, &[7], Duration::ZERO);
        // In the way of the new pointer.
        let blocker = task.join(".current.tmp");
        fs::create_dir(&blocker).unwrap();
        assert!(keep().is_err());
        assert_eq!(current(&task).unwrap(), 1);
        assert_eq!(generations(&task.join("images")).unwrap(), [1]);
        assert!(partial.exists());
        fs::remove_dir(&blocker).unwrap();
        keep().unwrap();
        assert!(current(&task).unwrap() > 1 && !partial.exists());
        assert_eq!(read_pids(&task.join("current/cuda")).unwrap(), [7]);
        fs::remove_dir_all(task).unwrap();
    }

    #[test]
    fn a_restore_refuses_a_link_in_place_of_the_working_tree() {
        let queue = env::temp_dir().join(format!("compute-criu-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&queue);
        let (job, other) = (queue.join("job"), queue.join("other"));
        let work = job.join("work");
        let task = job.join("compute/jobs/task");
        let slot = task.join("images/1");
        for dir in [&work, &slot, &other] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(work.join("numbers"), "1").unwrap();
        symlink("images/1", task.join("current")).unwrap();
        // The job can write in its checkpoint.
        symlink(&other, slot.join("work")).unwrap();
        // Another attempt finds what this one left.
        let restored = [(); 2].map(|()| crate::snapshot::restore_work(&task, &work));
        let kept = work.symlink_metadata().unwrap().is_dir();
        let numbers = fs::read(work.join("numbers"));
        fs::remove_dir_all(&queue).unwrap();
        assert!(restored.iter().all(|restored| restored.is_err()));
        assert!(kept);
        assert_eq!(numbers.unwrap(), b"1");
    }

    #[test]
    fn a_damaged_generation_falls_back_to_the_one_before() {
        let task = env::temp_dir().join(format!("compute-criu-verify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&task);
        for n in ["1", "2"] {
            let generation = task.join("images").join(n);
            fs::create_dir_all(&generation).unwrap();
            fs::write(generation.join("pages-1.img"), format!("pages {n}")).unwrap();
            fs::write(generation.join("core-7.img"), "core").unwrap();
            record_checksums(&generation).unwrap();
            assert!(verify(&generation).unwrap().is_ok());
        }
        symlink("images/2", task.join("current")).unwrap();
        choose(&task, None).unwrap();
        assert_eq!(current(&task).unwrap(), 2);
        // A changed byte, or a missing image, fails the check.
        fs::write(task.join("images/1/pages-1.img"), "pages X").unwrap();
        assert!(verify(&task.join("images/1")).unwrap().is_err());
        fs::write(task.join("images/1/pages-1.img"), "pages 1").unwrap();
        fs::remove_file(task.join("images/1/core-7.img")).unwrap();
        assert!(verify(&task.join("images/1")).unwrap().is_err());
        fs::write(task.join("images/1/core-7.img"), "core").unwrap();
        fs::write(task.join("images/2/pages-1.img"), "pages X").unwrap();
        choose(&task, None).unwrap();
        assert_eq!(current(&task).unwrap(), 1);
        assert!(!task.join("images/2").exists());
        // With nothing intact to fall back on, the restore fails.
        fs::write(task.join("images/1/pages-1.img"), "pages X").unwrap();
        assert!(choose(&task, None).is_err());
        // Generations from before checksums pass unchecked.
        fs::remove_file(task.join("images/1/manifest")).unwrap();
        choose(&task, None).unwrap();
        fs::remove_dir_all(task).unwrap();
    }

    #[test]
    fn going_back_keeps_the_newer_generation_until_the_next() {
        let task = env::temp_dir().join(format!("compute-criu-back-{}", std::process::id()));
        let _ = fs::remove_dir_all(&task);
        let write = |n: u64| {
            let generation = task.join("images").join(n.to_string());
            fs::create_dir_all(&generation).unwrap();
            fs::write(generation.join("pages-1.img"), format!("pages {n}")).unwrap();
            record_checksums(&generation).unwrap();
        };
        let numbers = || {
            let (aside, kept): (Vec<_>, Vec<_>) = crate::rollback::kept(&task)
                .into_iter()
                .partition(|c| c.aside);
            let numbers = |list: Vec<crate::rollback::Checkpoint>| {
                list.iter().map(|c| c.number).collect::<Vec<_>>()
            };
            (numbers(kept), numbers(aside))
        };
        write(3);
        write(4);
        fs::write(task.join("criu"), "").unwrap();
        assert_eq!(numbers(), (vec![], vec![]));
        point_to(&task, 4).unwrap();
        assert!(!go_back(&task, 5).unwrap());
        for _ in 0..2 {
            assert!(go_back(&task, 3).unwrap());
            choose(&task, None).unwrap();
            retire(&task).unwrap();
            assert_eq!(current(&task).unwrap(), 3);
            assert_eq!(numbers(), (vec![3], vec![4]));
        }
        assert!(go_back(&task, 4).unwrap());
        assert_eq!(current(&task).unwrap(), 4);
        assert_eq!(numbers(), (vec![3, 4], vec![]));
        // A crash after the pointer moved leaves the rest to a repetition.
        point_to(&task, 3).unwrap();
        assert!(go_back(&task, 3).unwrap());
        assert_eq!(numbers(), (vec![3], vec![4]));
        // If the chosen one cannot be restored, the job returns to the newer.
        choose(&task, Some("3")).unwrap();
        assert_eq!(current(&task).unwrap(), 4);
        assert_eq!(numbers(), (vec![4], vec![]));
        // As after a crash that left it back among the images, but not yet
        // current: the chosen one still fails, and only then makes way.
        write(3);
        point_to(&task, 3).unwrap();
        for rejected in [None, Some("3")] {
            choose(&task, rejected).unwrap();
            retire(&task).unwrap();
        }
        assert_eq!(current(&task).unwrap(), 4);
        assert!(choose(&task, Some("4")).is_err());
        fs::remove_dir_all(task).unwrap();
    }

    #[test]
    fn a_rejected_generation_is_marked_partial_before_it_goes() {
        let task = env::temp_dir().join(format!("compute-criu-partial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&task);
        for n in ["3", "4"] {
            fs::create_dir_all(task.join("images").join(n)).unwrap();
        }
        symlink("images/4", task.join("current")).unwrap();
        let removed = File::open(task.join("images/4")).unwrap();
        choose(&task, Some("4")).unwrap();
        let name = crate::snapshot::last_name(&removed);
        fs::remove_dir_all(task).unwrap();
        assert_eq!(name, ".4");
    }

    #[test]
    fn a_rejected_generation_falls_back_to_the_one_before() {
        let task = env::temp_dir().join(format!("compute-criu-reject-{}", std::process::id()));
        let _ = fs::remove_dir_all(&task);
        for n in ["3", "4"] {
            fs::create_dir_all(task.join("images").join(n)).unwrap();
        }
        symlink("images/4", task.join("current")).unwrap();
        // A stale rejection of another generation changes nothing.
        choose(&task, Some("3")).unwrap();
        assert_eq!(current(&task).unwrap(), 4);
        choose(&task, Some("4")).unwrap();
        assert_eq!(current(&task).unwrap(), 3);
        assert!(!task.join("images/4").exists());
        assert_eq!(previous(&task.join("images"), 3).unwrap(), None);
        let error = choose(&task, Some("3")).unwrap_err().to_string();
        assert!(
            error.contains("generation 3 could not be restored"),
            "{error}"
        );
        fs::remove_dir_all(task).unwrap();
    }
}
