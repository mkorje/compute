//! How the drain claims, prepares, runs and watches the jobs of the queue.
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::program::Obstacle;
use crate::supervise;

use super::admit::{Idle, Starts, Survey, rank, ready, survey};
use super::evict::{EVICT, OUTGROWN, contain, forget_choice, outgrown, relieve};
use super::pause::{
    FROZEN, Freezer, Pause, explain_vram, give_up_gpu, halt, mirror_pause, pause_running, paused,
    starting,
};
use super::sandbox::{Confined, confine};
use super::{
    CRIU, ENGINE, GPU_HELD, GPU_PARKED, GPU_WAIT, NO_ENGINE, PROGRESS, Result, Submission, begun,
    decode, end_drain, engine_reason, finish, ids, load, nanos, note, now, open_job, open_job_file,
    parking, publish, read_job_file, read_job_text, remove_if_exists, root, take_back, timestamp,
};

pub(super) enum Outcome {
    Finished(String),
    // Stopped after a checkpoint. The job stays pending and resumes later.
    Paused,
    // Compute failed before the job could run in this attempt.
    NotStarted(String),
}

pub(super) fn finished(status: ExitStatus) -> Outcome {
    Outcome::Finished(if status.success() {
        "completed".into()
    } else {
        format!("failed ({status})")
    })
}

/// Record that compute could not start a job. The worker tries again after
/// 2 and 10 seconds. A third failure hands a delivered job back to its
/// scheduler, or fails a job that has never run. A job that has run keeps
/// trying less often, since giving up would discard its checkpoint, and its
/// scheduler announces that.
fn start_failed(root: &Path, id: &str, error: &str) -> Result<()> {
    let dir = root.join(id);
    // Keep the reason to one short line for status and the scheduler.
    let error = crate::faults::brief(error);
    note(&dir, &format!("could not start: {error}"));
    let attempts = crate::jobs::read(&dir, "start_failures")
        .parse::<u32>()
        .unwrap_or(0)
        + 1;
    let at = SystemTime::now();
    // A full disk can be why it failed.
    with_room(&dir, || {
        let pending = File::open(root.join("pending"))?;
        pending.lock()?;
        publish(&dir, "start_error", error.as_bytes())?;
        if attempts >= 3 && begun(&dir) {
            crate::faults::record_stuck(&dir, &error, at, attempts == 3)?;
        }
        // The count comes last, since tests and readers take it as the signal,
        // and the fault above must not go missing once it has counted.
        publish(&dir, "start_failures", attempts.to_string().as_bytes())?;
        let delay = match attempts {
            1 => 2,
            2 => 10,
            _ if begun(&dir) => 300,
            _ if dir.join("delivery").exists() => {
                return Ok(publish(&dir, "unstartable", b"")?);
            }
            _ => return finish(root, id, &format!("failed to start ({error})")),
        };
        let after = now() + delay;
        publish(&dir, "not_before", after.to_string().as_bytes())?;
        Ok(())
    })
}

// Everything needed to run a claimed job that has been marked started.
struct Launch {
    command: Command,
    /// A CRIU supervisor's connection to compute-keeper, which the drain
    /// closes once the supervisor has its own copy.
    keeper: Option<OwnedFd>,
    budget: Option<crate::resources::Budget>,
    log: File,
    interval: u32,
    fixed: bool,
    criu: bool,
    gpu: bool,
    /// Whether to keep the job from outgrowing its expected size.
    contained: bool,
    /// Whether space is kept for what the job is expected to write.
    expects_disk: bool,
    limit: u64,
    restoring: bool,
    preflight: Option<Duration>,
    /// Whether to end the job if that test cannot save it.
    needs_checkpoint: bool,
}

/// Records whether a restore from the job's checkpoint has worked: absent
/// before a test, then `testing`, `passed`, `failed` or why the test could
/// not happen.
pub const PREFLIGHT: &str = "preflight";
/// How long after a checkpointed job starts compute tests a restore.
const DEFAULT_PREFLIGHT: u64 = 600;
/// How long a restored job must run for its restore to count as working. A
/// restore that fails usually does so as soon as it has read the image. If
/// the job's hook does not report when the job runs again, allow for reading
/// the image at 100 MB/s too.
const SURVIVAL: Duration = Duration::from_secs(10);

fn survival(dir: &Path) -> Duration {
    SURVIVAL + Duration::from_millis(crate::jobs::checkpoint(dir).0 / 100_000)
}

/// Stops a checkpointed job once, early on, to test a restore from its
/// image. A job that cannot survive one then fails within minutes rather
/// than at its first stop, which may come days later.
struct Preflight {
    after: Option<Duration>,
    /// How long a restored job must run before its restore counts.
    restoring: Option<Duration>,
    /// When the job started, or was last seen being restored.
    since: Instant,
    /// How often a job that needs a checkpoint may still fail to save one,
    /// or None for a job that runs on without.
    tries: Option<u32>,
}

/// How often to try before a job that needs a checkpoint has to end. What
/// keeps it from being saved can pass, such as a full disk.
const PREFLIGHT_TRIES: u32 = 3;
/// The longest wait between two tries, and for the engine to start.
const PREFLIGHT_RETRY: Duration = Duration::from_secs(60);

impl Preflight {
    fn state(dir: &Path) -> String {
        crate::jobs::read(dir, PREFLIGHT)
    }

    /// Whether the job ended in the restore that tested it, or soon after.
    fn failed(&self, dir: &Path) -> bool {
        self.after.is_some()
            && self.restoring.is_some_and(|window| {
                self.since.elapsed() < window
                    || crate::snapshot::restoring(&dir.join("compute/jobs/task"))
            })
            && Self::state(dir) == "testing"
    }

    fn check(
        &mut self,
        root: &Path,
        dir: &Path,
        child: &mut Child,
        usage: &mut crate::jobs::Usage<'_>,
    ) -> Result<Option<Outcome>> {
        let Some(after) = self.after else {
            return Ok(None);
        };
        let state = Self::state(dir);
        if !state.is_empty() && state != "testing" {
            self.after = None;
            return Ok(None);
        }
        // Any restore tests the same path, whatever caused it. On a full
        // disk, try to record the result again later.
        if let Some(window) = self.restoring {
            if crate::snapshot::restoring(&dir.join("compute/jobs/task")) {
                self.since = Instant::now();
                self.restoring = Some(SURVIVAL);
                return Ok(None);
            }
            if self.since.elapsed() >= window && publish(dir, PREFLIGHT, b"passed").is_ok() {
                self.after = None;
                note(dir, "the job survived a restore from its checkpoint");
            }
            return Ok(None);
        }
        if self.since.elapsed() < after || crate::shutdown::stopping() {
            return Ok(None);
        }
        self.after = None;
        let Some(runtime) = crate::shutdown::runtime() else {
            return Ok(None);
        };
        let saved = if crate::shutdown::registered(&runtime) {
            save(root, dir, &runtime, usage)
        } else if self.tries.is_none() {
            return Ok(None);
        } else if self.since.elapsed() < PREFLIGHT_RETRY {
            // The engine may yet start, on a busy worker.
            self.after = Some(after + Duration::from_secs(1));
            return Ok(None);
        } else {
            Err("its checkpoint engine does not answer".into())
        };
        // The first periodic checkpoint may have come before this one.
        let task = dir.join("compute/jobs/task");
        let tries = self
            .tries
            .filter(|_| crate::rollback::kept(&task).is_empty());
        match saved {
            Ok(true) => {
                // Without the record, a failed restore would go unexplained.
                if let Err(err) = publish(dir, PREFLIGHT, b"testing") {
                    note(dir, &format!("cannot test a restore: {err}"));
                    return Ok(None);
                }
                let status = supervise::kill_all(child)?;
                if status.signal() != Some(supervise::SIGKILL) {
                    return Ok(Some(finished(status)));
                }
                note(dir, "stopped after a checkpoint to test a restore from it");
                Ok(Some(Outcome::Paused))
            }
            Ok(false) => Ok(None),
            // The watch loop handles a job that the attempt ended.
            Err(_) if child.try_wait()?.is_some() => Ok(None),
            Err(err) if tries.is_some_and(|left| left > 1) => {
                self.tries = tries.map(|left| left - 1);
                self.after = Some(self.since.elapsed() + after.min(PREFLIGHT_RETRY));
                note(dir, &format!("cannot save the job yet: {err}"));
                crate::faults::record(dir, &err.to_string());
                Ok(None)
            }
            Err(err) if tries.is_some() => {
                let status = supervise::kill_all(child)?;
                if status.signal() != Some(supervise::SIGKILL) {
                    return Ok(Some(finished(status)));
                }
                let _ = publish(dir, PREFLIGHT, b"failed");
                note(dir, &format!("ended, since it cannot be saved: {err}"));
                Ok(Some(Outcome::Finished(format!(
                    "failed (no checkpoint could be saved: {err})"
                ))))
            }
            Err(err) => {
                let why = format!("untested, since its checkpoint failed: {err}");
                let _ = publish(dir, PREFLIGHT, why.as_bytes());
                note(dir, &format!("cannot test a restore: {err}"));
                crate::faults::record(dir, &err.to_string());
                Ok(None)
            }
        }
    }
}

fn execute(root: &Path, dir: &Path, cores: &[usize]) -> Result<Outcome> {
    let Launch {
        mut command,
        keeper,
        budget,
        log,
        interval,
        fixed,
        criu,
        gpu,
        contained,
        expects_disk,
        limit,
        restoring,
        preflight,
        needs_checkpoint,
    } = match prepare(root, dir, cores) {
        Ok(Ok(launch)) => launch,
        Ok(Err(outcome)) => return Ok(outcome),
        Err(err) => return Ok(Outcome::NotStarted(err.to_string())),
    };
    let cwd = if restoring {
        dir.to_owned()
    } else {
        dir.join("work")
    };
    // A restore replaces the working tree, so look at it first.
    let inputs = expects_disk.then(|| crate::footprint::Inputs::of(dir, restoring));
    // Forget what the last attempt in this slot may have left.
    crate::snapshot::take_postponed();
    let spawned = log.try_clone().and_then(|output| {
        command
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(log)
            .spawn()
    });
    let mut child = match spawned {
        Ok(child) => child,
        // Its checkpoint is as good as before.
        Err(err) if restoring => return Ok(Outcome::NotStarted(err.to_string())),
        Err(err) => return Err(err.into()),
    };
    drop(keeper);
    let _meter = inputs.map(|inputs| crate::jobs::Meter::new(dir, inputs, RAMP));
    let mut usage = crate::jobs::Usage::new(dir, budget.as_ref(), limit, restoring, gpu);
    usage.contained = contained;
    let preflight = Preflight {
        after: preflight,
        restoring: (preflight.is_some() && restoring).then(|| survival(dir)),
        since: Instant::now(),
        tries: needs_checkpoint.then_some(PREFLIGHT_TRIES),
    };
    let pace = (interval != 0).then(|| {
        let mut pace = crate::pace::Pace::new(&dir.join("compute/jobs/task"), interval, fixed);
        // What failed the dump that ended the job's last run may still be so.
        let image = crate::jobs::checkpoint_time(dir);
        if image.is_some_and(|written| failed_dumps(dir, written) > 0) {
            pace.done(false);
        }
        pace
    });
    let outcome = watch(root, dir, &mut child, pace, criu, preflight, &mut usage);
    if outcome.is_err() {
        let _ = supervise::kill_all(&mut child);
    }
    // The supervisor may have left one just before it ended.
    if interval != 0 {
        crate::faults::collect(dir);
    }
    // A killed job cannot remove its coordinator port itself.
    crate::shutdown::unregister();
    crate::rerun::ended();
    supervise::reap();
    let Some(cause) = budget.as_ref().and_then(|b| b.out_of_memory()) else {
        return outcome;
    };
    note(dir, &format!("killed: {cause}"));
    // One that was killed while it wrote a checkpoint goes on from the last.
    // Its record says only how it ended for good.
    if !matches!(outcome, Ok(Outcome::Paused | Outcome::NotStarted(_))) {
        publish(dir, "oom", cause.record().as_bytes())?;
    }
    match outcome? {
        Outcome::Finished(result) if result.starts_with("failed") => {
            Ok(Outcome::Finished(format!("failed ({cause})")))
        }
        other => Ok(other),
    }
}

// Whether the job in DIR, with this checkpoint INTERVAL, has completed. Its
// drain may have ended before it could record the result.
fn completed(dir: &Path, interval: u32) -> bool {
    if interval == 0 {
        dir.join("started").exists() && crate::jobs::read(dir, "exit") == "0"
    } else {
        dir.join("compute/jobs/task/finished").exists()
    }
}

/// Set up a claimed job and mark it started. An error means that compute
/// could not start it, so the job never ran in this attempt. Some jobs
/// finish here instead, without running.
fn prepare(
    root: &Path,
    dir: &Path,
    cores: &[usize],
) -> Result<std::result::Result<Launch, Outcome>> {
    // Tools keep caches and settings here across restores and retries.
    let home = dir.join("home");
    match fs::DirBuilder::new().mode(0o700).create(&home) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        other => other?,
    }
    // Landlock follows symlinks, so never grant a replaced home.
    if !home.symlink_metadata()?.is_dir() {
        return Err("the job's home is not a directory".into());
    }
    let state = dir.join("compute/jobs/task");
    if !state.exists() && !dir.join("started").exists() {
        choose_engine(dir)?;
    }
    let Submission {
        interval,
        fixed,
        request,
        criu,
        environment,
        mut args,
        meta,
    } = load(dir)?;
    if let Some(env) = environment {
        crate::nix::wrap(dir, &env, &mut args);
    }
    if let Some(number) = crate::rollback::take(dir)? {
        note(
            dir,
            &format!(
                "ignoring the request for checkpoint {number}, since the job \
                 has resumed under an older version since"
            ),
        );
    }
    let attempt = (interval == 0 && meta.rerun).then(|| crate::rerun::Record::next(dir));
    let mut command = if interval == 0 {
        if let Some(attempt) = &attempt {
            if let Some(why) = attempt.verdict() {
                return Ok(Err(Outcome::Finished(format!("interrupted ({why})"))));
            }
        } else if dir.join("started").exists() {
            // The submitter wanted checkpoints, and counts on the retries.
            let retried = engine_reason(dir).is_some() && meta.retries > 0;
            let why = if crate::reboot::lost(dir) {
                "the worker rebooted for an update"
            } else if retried {
                "interrupted without a checkpoint"
            } else {
                "checkpointing disabled"
            };
            let result = if retried { "failed" } else { "interrupted" };
            return Ok(Err(Outcome::Finished(format!("{result} ({why})"))));
        }
        let mut cmd = Command::new("nice");
        cmd.args(["-n", "19"]).args(args);
        cmd
    } else {
        // Only a new try can start over, so spend a retry if there is one.
        if state.exists() && !crate::jobs::restorable(dir) && crate::reboot::lost(dir) {
            return Ok(Err(Outcome::Finished(
                "failed (the worker rebooted for an update before the first checkpoint)".into(),
            )));
        }
        let mut cmd = Command::new(env::current_exe()?);
        cmd.env("XDG_STATE_HOME", dir);
        if state.exists() {
            cmd.args(["queue-task", "resume", "task"]);
        } else {
            cmd.args(["queue-task", "run", "task", "--interval"])
                .arg(interval.to_string());
            if criu {
                cmd.arg("--criu");
            }
            cmd.arg("--").args(args);
        }
        cmd
    };
    command.env("HOME", &home);
    command.env_remove("COMPUTE_ARRAY_INDEX");
    if let Some(index) = meta.index {
        command.env("COMPUTE_ARRAY_INDEX", index.to_string());
    }
    // A job can write only this file and its log outside its trees.
    // Landlock needs it to exist, and only the drain can replace it.
    let report = dir.join(PROGRESS);
    open_job_file(&report, OpenOptions::new().create(true).append(true))?;
    command.env("COMPUTE_PROGRESS", &report);
    request.apply(&mut command, cores)?;
    // Quotas are a share of the job's CPUs, also of those it is expected to
    // use.
    let budget = crate::resources::Budget::attach(&mut command, request.memory, request.cores())?;
    // A restore brings GPU state back through host memory.
    if let Some(budget) = &budget {
        budget.cover(parking(dir, &request))?;
    }
    let mut keeper = None;
    if criu {
        // compute-keeper starts and confines a CRIU job. Only its supervisor
        // receives a connection to the keeper. It refuses to run a job that
        // is not a CRIU job, since the job can edit what decides this.
        let session = crate::criu::session()?;
        let fd = session.as_raw_fd();
        command.env(crate::keeper::SOCKET, fd.to_string());
        // SAFETY: set_inherited only makes a system call.
        unsafe { command.pre_exec(move || crate::sys::set_inherited(fd, true)) };
        keeper = Some(session);
    } else if interval != 0
        && state.exists()
        && let Some(namespaces) = clock_namespaces(dir, &state)?
    {
        // SAFETY: enter only makes system calls.
        unsafe { command.pre_exec(move || namespaces.enter()) };
    }
    // A checkpointed job's supervisor confines the job further. A CRIU
    // job's supervisor gets a domain of its own, so the job's symlinks
    // cannot lead it outside the job's directory. Registered last, so that
    // Budget has already moved the job into its cgroup.
    let sandbox = confine(
        dir,
        if interval == 0 {
            Confined::Plain
        } else {
            Confined::Supervisor
        },
    )?;
    // SAFETY: enter only makes system calls.
    unsafe { command.pre_exec(move || sandbox.enter()) };
    let log = open_job_file(
        &dir.join("log"),
        OpenOptions::new().create(true).append(true),
    )?;
    {
        // Cancel decides under the same lock whether a job has started.
        let lock = File::open(root.join("pending"))?;
        lock.lock()?;
        if dir.join("cancel").exists() {
            return Ok(Err(Outcome::Finished("cancelled".into())));
        }
        // It starts only once it has the worker to itself.
        if outgrown(dir) {
            publish(dir, OUTGROWN, b"")?;
        }
        if !dir.join("started_at").exists() {
            publish(dir, "started_at", timestamp().as_bytes())?;
        }
        // CRIU restores GPU state into host memory, and the job's supervisor
        // then says when it is back on the device.
        if criu && request.gpu && state.exists() {
            publish(dir, GPU_PARKED, b"")?;
        }
        let group = budget.as_ref().map(|budget| budget.path.as_path());
        crate::rerun::enter(dir, group)?;
        // If this fails, a try that never ran must not count as interrupted,
        // nor an interruption twice.
        let again = dir.join("started").exists();
        let begin = || attempt.map_or(Ok(()), |attempt| attempt.begin(dir));
        if !again {
            begin()?;
        }
        publish(dir, "started", b"")?;
        if again {
            begin()?;
        }
        // There is nothing to go back to without checkpoints.
        if interval != 0 {
            crate::rollback::heed(dir)?;
        }
    }
    Ok(Ok(Launch {
        command,
        keeper,
        budget,
        log,
        interval,
        fixed,
        criu,
        gpu: request.gpu,
        contained: request.may_outgrow(),
        expects_disk: dir.join(crate::jobs::EXPECTED_DISK).exists(),
        limit: meta.limit,
        restoring: state.exists(),
        needs_checkpoint: meta.needs_checkpoint,
        preflight: match (interval, meta.preflight) {
            // The drain then reports what keeps it from having checkpoints.
            (0, seconds) => {
                engine_reason(dir).map(|_| seconds.filter(|s| *s > 0).unwrap_or(DEFAULT_PREFLIGHT))
            }
            (_, Some(0)) => None,
            (_, seconds) => Some(seconds.unwrap_or(DEFAULT_PREFLIGHT)),
        }
        .map(Duration::from_secs),
    }))
}

/// Choose the engine for the job in DIR, which has not run yet or runs anew.
/// If DMTCP cannot save its program, CRIU can, where the worker offers it.
/// Elsewhere a program that DMTCP keeps from starting runs without
/// checkpoints. DMTCP keeps any other, which may start one that it can save.
fn choose_engine(dir: &Path) -> Result<()> {
    let job = decode(&read_job_file(&dir.join("command"))?)?;
    let obstacle = if job.interval == 0 || job.criu {
        None
    } else {
        examine(dir, &job).unwrap_or_else(|err| {
            note(dir, &format!("cannot examine the job's program: {err}"));
            None
        })
    };
    if let Some(Obstacle { why, fatal: true }) = &obstacle
        && job.meta.needs_checkpoint
        && !crate::criu::keeper()
    {
        return Err(format!("{why}, and this worker offers no CRIU").into());
    }
    let engine = obstacle.and_then(|Obstacle { why, fatal }| {
        if crate::criu::keeper() {
            note(dir, &format!("{why}, so CRIU saves the job instead"));
            return Some((CRIU, why));
        }
        let rest = if fatal {
            "The job runs without checkpoints, so a stop or reboot ends it"
        } else {
            "Unless it starts one that DMTCP can save, a stop or reboot ends the job"
        };
        note(
            dir,
            &format!("{why}, and this worker offers no CRIU. {rest}"),
        );
        fatal.then_some((NO_ENGINE, why))
    });
    match engine {
        Some((engine, why)) => publish(dir, ENGINE, format!("{engine}\n{why}").as_bytes())?,
        None => drop(remove_if_exists(&dir.join(ENGINE))?),
    }
    Ok(())
}

/// What keeps DMTCP from saving the program of JOB in DIR, if that is certain.
/// The job can name any file and brings its own loader, so look from inside
/// the sandbox that a job without checkpoints gets.
fn examine(dir: &Path, job: &Submission) -> Result<Option<Obstacle>> {
    let mut path = OsString::new();
    match job.environment.as_deref().and_then(|e| e.split_once('=')) {
        Some(("package", package)) => path.push(format!("{package}/bin:")),
        Some(("devshell", _)) => {
            let script = read_job_text(&dir.join("environment.bash"))?;
            let variable = |name| crate::program::shell_variable(&script, name);
            // The program may find other libraries than its loader says.
            if variable("LD_LIBRARY_PATH").is_some() {
                return Ok(None);
            }
            if let Some(shell) = variable("PATH") {
                path.push(shell + ":");
            }
        }
        _ => {}
    }
    path.push(env::var_os("PATH").unwrap_or_default());
    let mut command = Command::new(env::current_exe()?);
    command
        .arg("queue-examine")
        .args([&path, &job.args[0]])
        .current_dir(dir.join("work"))
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let sandbox = confine(dir, Confined::Plain)?;
    // SAFETY: enter only makes system calls.
    unsafe { command.pre_exec(move || sandbox.enter()) };
    let output = command.output()?;
    if !output.status.success() {
        return Err(output.status.to_string().into());
    }
    Ok(Obstacle::decode(&String::from_utf8_lossy(&output.stdout)))
}

/// Namespaces that continue a restored DMTCP job's clocks from the record
/// its hook left in STATE. A job from before the hook recorded them keeps
/// the host's clocks.
fn clock_namespaces(dir: &Path, state: &Path) -> io::Result<Option<crate::clock::Namespaces>> {
    let mut record = Vec::new();
    // The job writes this file, so bound what the drain reads.
    match open_job_file(
        &state.join(crate::clock::RECORD),
        OpenOptions::new().read(true),
    ) {
        Ok(file) => file.take(256).read_to_end(&mut record)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            note(dir, &format!("cannot read the job's clocks: {err}"));
            return Ok(None);
        }
    };
    let namespaces = crate::clock::Namespaces::continuing(&record)?;
    if namespaces.is_none() {
        note(
            dir,
            "the job's clock record is invalid, so it keeps the host's clocks",
        );
    }
    Ok(namespaces)
}

/// Whether the engine of the job in DIR runs it, and not only tries to.
fn back(dir: &Path) -> bool {
    crate::shutdown::runtime().is_some_and(|runtime| crate::shutdown::registered(&runtime))
        && !crate::snapshot::restoring(&dir.join("compute/jobs/task"))
}

/// Seconds between the two tries to restore a checkpoint.
const RESTORE_RETRY: u64 = 30;

fn watch(
    root: &Path,
    dir: &Path,
    child: &mut Child,
    mut pace: Option<crate::pace::Pace>,
    criu: bool,
    mut preflight: Preflight,
    usage: &mut crate::jobs::Usage<'_>,
) -> Result<Outcome> {
    let checkpointed = pace.is_some();
    let mut probe = Instant::now();
    let mut mirrored = None;
    let mut requests = Requests::default();
    // Left behind if an earlier drain stopped while choosing or copying.
    let _ = fs::remove_file(dir.join(EVICT));
    let _ = fs::remove_file(dir.join(FROZEN));
    // This would seem to say that the next pause cannot free any VRAM.
    let _ = fs::remove_file(dir.join(GPU_HELD));
    let mut freezer = Freezer::default();
    // Since when a full pause waits for the job's engine to start.
    let mut awaited: Option<Instant> = None;
    // Whether the delays between attempts have yet to start over.
    let mut waited = dir.join("start_failures").exists();
    // The answer to whoever stopped the job before stays too.
    let runtime = crate::shutdown::runtime().filter(|_| criu);
    let stopped = runtime.map(|runtime| runtime.join("stopped"));
    if let Some(stopped) = &stopped {
        let _ = fs::remove_file(stopped);
    }
    loop {
        // Nothing else happens to a job while a copy holds it frozen.
        if freezer.follow(dir, usage.group()) {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        if checkpointed {
            crate::faults::collect(dir);
        }
        if criu {
            mirror_pause(root, &mut mirrored)?;
        }
        if let Some(status) = child.try_wait()? {
            take_back(dir);
            // The supervisor could not get as far as restoring the job.
            if checkpointed
                && !status.success()
                && let Some(why) = crate::snapshot::take_postponed()
            {
                supervise::kill_all(child)?;
                return Ok(Outcome::NotStarted(why));
            }
            // The supervisor settled on a checkpoint with other clocks, and
            // put those in place.
            if checkpointed
                && !status.success()
                && crate::snapshot::again(&dir.join("compute/jobs/task"))
            {
                supervise::kill_all(child)?;
                return Ok(Outcome::Paused);
            }
            // The supervisor found that the job never ran again. What failed
            // the restore can pass, such as a lack of memory or a driver that
            // is not ready yet after a boot, so first try the same once more.
            let task = dir.join("compute/jobs/task");
            let killed = checkpointed
                && status.signal() == Some(supervise::SIGKILL)
                && crate::snapshot::restoring(&task);
            if killed {
                with_room(dir, || Ok(crate::snapshot::restore_killed(dir)?))?;
            }
            if checkpointed
                && !status.success()
                && (killed || crate::snapshot::worth_another_try(&task))
            {
                // A failed restore can leave its coordinator behind.
                supervise::kill_all(child)?;
                let what = if killed {
                    "something killed the restore of the job, as the kernel does if it runs out \
                     of memory, trying again"
                } else {
                    "the job's last checkpoint could not be restored, trying it again"
                };
                note(dir, &format!("{what} in {RESTORE_RETRY} seconds"));
                with_room(dir, || {
                    let why = b"its checkpoint could not be restored, trying it once more";
                    publish(dir, "start_error", why)?;
                    let after = now() + RESTORE_RETRY;
                    Ok(publish(dir, "not_before", after.to_string().as_bytes())?)
                })?;
                return Ok(Outcome::Paused);
            }
            // Each attempt drops the checkpoint before it, so they come to an
            // end.
            if checkpointed
                && !status.success()
                && crate::snapshot::rejected(&dir.join("compute/jobs/task"))
            {
                supervise::kill_all(child)?;
                note(
                    dir,
                    "the job's last checkpoint could not be restored, \
                     trying another",
                );
                return Ok(Outcome::Paused);
            }
            if checkpointed
                && !criu
                && !status.success()
                && crate::snapshot::partial_images(&dir.join("compute/jobs/task"))
                    .is_ok_and(|partial| !partial.is_empty())
            {
                return Ok(failed_dump(dir, status));
            }
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
            with_room(dir, || {
                publish(dir, "exit", code.to_string().as_bytes())?;
                if let Some(signal) = status.signal() {
                    publish(dir, "signal", signal.to_string().as_bytes())?;
                }
                Ok(())
            })?;
            if !status.success() && preflight.failed(dir) {
                with_room(dir, || Ok(publish(dir, PREFLIGHT, b"failed")?))?;
                note(
                    dir,
                    &format!(
                        "the job failed within {} seconds of the restore that tested its \
                         checkpoint, so it would not survive a stop or reboot either. \
                         Resubmit it {}with --no-checkpoint",
                        preflight.since.elapsed().as_secs(),
                        if criu { "" } else { "with --criu, or " }
                    ),
                );
                return Ok(Outcome::Finished(format!(
                    "failed (restore preflight, {status})"
                )));
            }
            return Ok(finished(status));
        }
        if !checkpointed
            && preflight
                .after
                .is_some_and(|after| preflight.since.elapsed() >= after)
        {
            preflight.after = None;
            if let Some(why) = engine_reason(dir) {
                crate::faults::record(dir, &format!("{why}, so it runs without checkpoints"));
            }
        }
        if usage.tick(false) {
            supervise::kill_all(child)?;
            return Ok(Outcome::Finished("timed out".into()));
        }
        if Instant::now() >= probe {
            probe = Instant::now() + Duration::from_secs(1);
            let spared = requests.check.as_ref().map(|check| check.process.id());
            supervise::reap_orphans(&[child.id(), spared.unwrap_or(0)])?;
            relieve(root);
            forget_choice(dir);
            take_back(dir);
            // Not only once the job ends, which a crash of the worker can keep
            // this from seeing.
            if waited && (!checkpointed || back(dir)) {
                let _ = fs::remove_file(dir.join("start_failures"));
                waited = false;
            }
            explain_vram(dir, &mut usage.explained);
            if usage.contained
                && let Some(group) = usage.group()
                && let Err(err) = contain(root, dir, group)
            {
                eprintln!("compute: cannot compare a job with its expected size: {err}");
            }
            if crate::storage::check(root, 0).is_err() {
                let group = usage.group().filter(|_| criu);
                halt(group, true)?;
                note(dir, "disk reserve reached, suspended without checkpoint");
                while crate::storage::check(root, 0).is_err() {
                    if dir.join("cancel").exists() {
                        return cancel_running(dir, child);
                    }
                    // A stop now cannot save the job.
                    crate::faults::collect(dir);
                    std::thread::sleep(Duration::from_secs(1));
                }
                halt(group, false)?;
                note(dir, "disk space recovered");
            }
        }
        if checkpointed
            && !crate::shutdown::stopping()
            && let Some(outcome) = heed(dir, child, &mut requests)?
        {
            return Ok(outcome);
        }
        // A checkpoint taken now could replace the one to go back to.
        if !criu
            && requests.check.is_none()
            && let Some(pace) = &mut pace
            && pace.due()
            && let Some(runtime) = crate::shutdown::runtime()
        {
            // DMTCP only says whether it begins one.
            pace.done(false);
            match crate::shutdown::periodic(&runtime) {
                Ok(true) => {}
                // It may still be writing the last one, or the job may be
                // starting or ending.
                Ok(false) => note(dir, "skipping periodic checkpoint: DMTCP is busy"),
                Err(e) => {
                    note(dir, &format!("skipping periodic checkpoint: {e}"));
                    crate::faults::record(dir, &e.to_string());
                }
            }
        }
        if checkpointed
            && !criu
            && dir.join("checkpoint").exists()
            && let Some(runtime) = crate::shutdown::runtime()
            && crate::shutdown::registered(&runtime)
        {
            let _ = fs::remove_file(dir.join("checkpoint"));
            match save(root, dir, &runtime, usage) {
                Ok(true) => note(dir, "manual checkpoint complete"),
                Ok(false) => {}
                Err(e) => {
                    note(dir, &format!("manual checkpoint failed: {e}"));
                    // If the job ended meanwhile, that says enough.
                    if child.try_wait()?.is_none() {
                        crate::faults::record(dir, &e.to_string());
                    }
                }
            }
        }
        if dir.join("cancel").exists() {
            return cancel_running(dir, child);
        }
        // Whoever asked the supervisor to save and stop the job has given up
        // before that was done.
        if stopped.as_ref().is_some_and(|stopped| stopped.exists()) && !crate::shutdown::stopping()
        {
            supervise::kill_all(child)?;
            note(
                dir,
                "stopped by a checkpoint that took too long, resuming from it",
            );
            return Ok(Outcome::Paused);
        }
        if checkpointed && let Some(outcome) = preflight.check(root, dir, child, usage)? {
            return Ok(outcome);
        }
        if criu && let Some(outcome) = give_up_gpu(root, dir, child)? {
            return Ok(outcome);
        }
        if let Some(pause) = Pause::read(root, dir)
            && !crate::shutdown::stopping()
            // CRIU must serialize the GPU transition with its own periodic dumps.
            && !(criu && pause.gpu)
        {
            // Suspended now, its engine would never start, and the job would
            // hold its memory until the pause ends. So let it run until it can
            // be saved.
            let early = checkpointed && !pause.gpu && starting(dir, criu);
            if early && awaited.is_none() {
                awaited = Some(Instant::now());
                note(dir, "pausing as soon as its checkpoint engine has started");
            }
            if !early || awaited.is_some_and(|since| since.elapsed() >= PREFLIGHT_RETRY) {
                if early {
                    note(dir, "its checkpoint engine has not started in time");
                }
                awaited = None;
                // If the job cannot be saved, its supervisor must know of the
                // pause, or it would return parked state to the GPU.
                if criu {
                    mirror_pause(root, &mut mirrored)?;
                }
                if let Some(outcome) =
                    pause_running(root, dir, child, checkpointed, criu, pause, usage)?
                {
                    return Ok(outcome);
                }
            }
        } else {
            awaited = None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Have the running job in DIR save a checkpoint now, and wait for it.
/// Returns false if the job is to end first, which the watch loop sees to.
/// A large image can take many minutes, so do what cannot wait that long.
pub(super) fn save(
    root: &Path,
    dir: &Path,
    runtime: &Path,
    usage: &mut crate::jobs::Usage<'_>,
) -> Result<bool> {
    let mut over = false;
    let mut probe = Instant::now();
    let saved = crate::shutdown::request(runtime, &mut || {
        over = dir.join("cancel").exists() || usage.tick(false);
        if over {
            return Err("the job is to end".into());
        }
        if Instant::now() >= probe {
            probe = Instant::now() + Duration::from_secs(1);
            relieve(root);
            // The watch loop then suspends the job.
            if crate::storage::exhausted(root) {
                return Err("the disk is almost full".into());
            }
        }
        Ok(())
    });
    if over {
        Ok(false)
    } else {
        saved.map(|()| true)
    }
}

/// Consecutive failed dumps, with the time of the image the job resumed from.
pub(super) const DUMP_FAILURES: &str = "dump_failures";

// How many dumps have failed since the image of WRITTEN.
pub(super) fn failed_dumps(dir: &Path, written: SystemTime) -> u32 {
    match crate::jobs::read(dir, DUMP_FAILURES).split_once(' ') {
        Some((count, image)) if image == nanos(written).to_string() => count.parse().unwrap_or(0),
        _ => 0,
    }
}

// DMTCP ends a job when it cannot finish writing an image, for example on a
// full disk. Its last complete image survives, so resume from that once the
// disk has room again, unless dumps keep failing without a newer image.
pub(super) fn failed_dump(dir: &Path, status: ExitStatus) -> Outcome {
    let Some(written) = crate::jobs::checkpoint_time(dir) else {
        return Outcome::Finished(format!(
            "failed (its first checkpoint could not be written, {status})"
        ));
    };
    let failures = failed_dumps(dir, written) + 1;
    if failures >= 3 {
        return Outcome::Finished(format!(
            "failed (no checkpoint could be written in {failures} attempts, {status})"
        ));
    }
    // Without this record, the disk check before the job resumes still
    // prevents a busy loop.
    let _ = with_room(dir, || {
        Ok(publish(
            dir,
            DUMP_FAILURES,
            format!("{failures} {}", nanos(written)).as_bytes(),
        )?)
    });
    let why = format!("the job ended while writing a checkpoint ({status})");
    note(dir, &format!("{why}, resuming from the last one"));
    crate::faults::record(dir, &format!("{why} and resumes from the last one"));
    Outcome::Paused
}

fn no_room(err: &(dyn Error + 'static)) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(crate::snapshot::no_room)
}

// A job may have used up compute's disk reserve since the last probe, and
// quota counters lag behind writes. Retry records of how a job ended until
// there is room, rather than lose them or exit.
fn with_room<T>(dir: &Path, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
    let mut waiting = false;
    loop {
        match attempt() {
            Err(err) if no_room(&*err) && !crate::shutdown::stopping() => {
                if !waiting {
                    eprintln!(
                        "compute: waiting for disk space to record {}",
                        dir.display()
                    );
                    waiting = true;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            other => return other,
        }
    }
}

pub(super) fn cancel_running(dir: &Path, child: &mut Child) -> Result<Outcome> {
    let status = supervise::kill_all(child)?;
    // The job may have ended on its own before the signal arrived.
    if status.signal() != Some(supervise::SIGKILL) {
        return Ok(finished(status));
    }
    note(dir, "cancelled");
    Ok(Outcome::Finished("cancelled".into()))
}

/// A check of the checkpoint that the user chose, while the job runs on.
struct Check {
    request: crate::rollback::Request,
    process: Child,
}

impl Check {
    /// Read the images in a process of their own, confined like the job's
    /// supervisor, since the job can change what they and their checksums
    /// name.
    fn start(dir: &Path, request: crate::rollback::Request) -> Result<Self> {
        let mut command = Command::new("nice");
        command
            .args(["-n", "19"])
            .arg(env::current_exe()?)
            .args(["queue-task", "verify", "task"])
            .arg(request.number.to_string())
            .env("XDG_STATE_HOME", dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(open_job_file(
                &dir.join("log"),
                OpenOptions::new().create(true).append(true),
            )?);
        let sandbox = confine(dir, Confined::Supervisor)?;
        // SAFETY: enter only makes system calls.
        unsafe { command.pre_exec(move || sandbox.enter()) };
        let process = command.spawn()?;
        Ok(Self { request, process })
    }
}

/// How the drain follows the requests to go back to a checkpoint.
#[derive(Default)]
struct Requests {
    check: Option<Check>,
    /// One that was refused, but that a full disk may have kept from being
    /// removed.
    refused: Option<crate::rollback::Request>,
}

impl Drop for Check {
    fn drop(&mut self) {
        // Killing the job can have ended and collected it already.
        if supervise::is_child(self.process.id()) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

// Go back to the checkpoint that the user chose, if any. The job runs on
// until that one proves intact, and for good if it does not or if the job
// has replaced it.
fn heed(dir: &Path, child: &mut Child, requests: &mut Requests) -> Result<Option<Outcome>> {
    let Requests { check, refused } = requests;
    let Some(request) = crate::rollback::pending(dir) else {
        (*check, *refused) = (None, None);
        return Ok(None);
    };
    if refused.as_ref() == Some(&request) {
        return Ok(None);
    }
    let number = request.number;
    let mut refuse = |why: &str| {
        crate::rollback::forget(dir);
        *refused = crate::rollback::pending(dir);
        note(
            dir,
            &format!("checkpoint {number} {why}, so the job goes on"),
        );
    };
    let task = dir.join("compute/jobs/task");
    let Some(checking) = check.as_mut().filter(|check| check.request == request) else {
        *check = None;
        if request.find(&task).is_none() {
            refuse("is no longer kept");
            return Ok(None);
        }
        match Check::start(dir, request.clone()) {
            Ok(started) => *check = Some(started),
            Err(err) => refuse(&format!("cannot be checked ({err})")),
        }
        return Ok(None);
    };
    let intact = match checking.process.try_wait() {
        Ok(None) => return Ok(None),
        Ok(Some(status)) => status.success(),
        Err(_) => false,
    };
    *check = None;
    if !intact {
        refuse("did not pass its check");
        crate::faults::record(dir, &format!("checkpoint {number} did not pass its check"));
        return Ok(None);
    }
    // The supervisor could otherwise replace it from now on.
    supervise::signal_all(supervise::SIGSTOP)?;
    let ready = match request.find(&task) {
        None => Err("is no longer kept".into()),
        // Without this, the next attempt would resume from the newest, as
        // on a full disk, and lose the job's progress for nothing.
        Some(_) => crate::rollback::hand_over(dir)
            .map_err(|err| format!("cannot be handed over to a restore ({err})")),
    };
    if let Err(why) = ready {
        refuse(&why);
        supervise::signal_all(supervise::SIGCONT)?;
        return Ok(None);
    }
    let status = supervise::kill_all(child)?;
    // The job may have ended on its own before the signal arrived, which
    // the watch loop handles.
    if status.signal() != Some(supervise::SIGKILL) {
        crate::rollback::forget(dir);
        return Ok(None);
    }
    // What a stopped CRIU supervisor said about the GPU no longer holds.
    for name in [GPU_HELD, GPU_WAIT] {
        let _ = fs::remove_file(dir.join(name));
    }
    note(dir, &format!("stopped to go back to checkpoint {number}"));
    Ok(Some(Outcome::Paused))
}

// Hold the job directory lock through execution. The pending lock serializes
// allocation only. A crashed service releases its reservations automatically.
struct Claim {
    id: String,
    cores: Vec<usize>,
    _lock: File,
}

/// Further jobs start at least this far apart.
const RAMP: Duration = Duration::from_secs(5);
/// When a drain last started a job, in milliseconds since the epoch.
const LAST_START: &str = "last-start";

fn claim(root: &Path, slot: Option<&str>) -> Result<Option<Claim>> {
    let guard = File::open(root.join("pending"))?;
    guard.lock()?;
    let survey = survey(root)?;
    let allowed = Starts::read(root);
    let returning = survey.returning(root);
    let Survey {
        capacity,
        mut cores,
        idle,
        waiting: suspended,
    } = survey;
    // Smaller jobs could otherwise keep one that waits to run alone waiting.
    let alone = idle
        .iter()
        .any(|j| j.outgrown && ready(&root.join(&j.id), &j.job, None, allowed));
    let mut waiting = Vec::new();
    for Idle {
        id,
        lock,
        job,
        starts,
        outgrown,
        ..
    } in idle
    {
        let dir = root.join(&id);
        crate::rerun::follow(&dir);
        if dir.join("result").exists() || dir.join("cancel").exists() {
            finish(root, &id, "cancelled")?;
        } else if completed(&dir, job.interval) {
            // Never start it again, and record its result once there is room.
            if let Err(err) = finish(root, &id, "completed")
                && !no_room(&*err)
            {
                return Err(err);
            }
        } else if ready(&dir, &job, slot, allowed)
            && if suspended || (alone && returning) {
                !outgrown && begun(&dir)
            } else {
                outgrown == alone
            }
        {
            waiting.push((id, job.request, starts));
        }
        drop(lock);
    }
    end_drain(root)?;
    if paused(root) || crate::shutdown::stopping() {
        return Ok(None);
    }
    // Start further jobs one at a time, so that each settles first.
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let last = crate::jobs::read(root, LAST_START)
        .parse::<u128>()
        .unwrap_or(0);
    if capacity.running > 0 && now.saturating_sub(last) < RAMP.as_millis() {
        return Ok(None);
    }
    waiting.sort_by_cached_key(|(id, _, _)| rank(&root.join(id)));
    for (id, r, starts) in waiting {
        if !capacity.admits(&r, starts) {
            continue;
        }
        let dir = root.join(&id);
        let lock = open_job(&dir)?;
        lock.lock()?;
        publish(root, LAST_START, now.to_string().as_bytes())?;
        cores.truncate(r.cores());
        publish(
            &dir,
            "cores",
            cores
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(" ")
                .as_bytes(),
        )?;
        return Ok(Some(Claim {
            id,
            cores,
            _lock: lock,
        }));
    }
    Ok(None)
}

pub fn drain() -> Result<()> {
    let root = root();
    let slot = env::var("COMPUTE_SLOT").ok();
    let lock = File::open(&root)?;
    if slot.is_none() {
        lock.lock()?;
    }
    supervise::adopt_orphans()?;
    // Idle slots wait longer between attempts, up to five seconds.
    let mut idle = Duration::from_millis(250);
    while !crate::shutdown::stopping() {
        let Some(claim) = claim(&root, slot.as_deref())? else {
            if ids(&root.join("pending"))?.is_empty() {
                break;
            }
            std::thread::sleep(idle);
            idle = (idle * 2).min(Duration::from_secs(5));
            continue;
        };
        idle = Duration::from_millis(250);
        let dir = root.join(&claim.id);
        let outcome = execute(&root, &dir, &claim.cores);
        // Now that no process of the job is left.
        take_back(&dir);
        // The delays start over the next time that it cannot start, unless it
        // has yet to run since the last one. A restore can also end for a
        // pause, or to begin again with other clocks.
        let task = dir.join("compute/jobs/task");
        let waits = match outcome {
            Ok(Outcome::NotStarted(_)) => true,
            Ok(Outcome::Paused) => {
                crate::snapshot::restoring(&task) || crate::snapshot::again(&task)
            }
            _ => false,
        };
        if !waits {
            let _ = fs::remove_file(dir.join("start_failures"));
        }
        let result = match outcome {
            Ok(Outcome::Paused) => continue,
            Ok(Outcome::NotStarted(error)) => {
                start_failed(&root, &claim.id, &error)?;
                continue;
            }
            Ok(Outcome::Finished(result)) => result,
            Err(err) => format!("failed ({err})"),
        };
        if result == "completed" && !crate::shutdown::stopping() {
            crate::jobs::record_disk(&dir);
        }
        // Hold the pending lock only while attempting.
        with_room(&dir, || {
            let pending = File::open(root.join("pending"))?;
            pending.lock()?;
            settle(&root, &claim.id, &result)?;
            end_drain(&root)
        })?;
    }
    Ok(())
}

// Retry a failed job that has retries left, or else finish it. The caller
// holds the pending lock.
fn settle(root: &Path, id: &str, result: &str) -> Result<()> {
    let dir = root.join(id);
    if result.starts_with("failed") && !dir.join("cancel").exists() {
        let retries = crate::jobs::read(&dir, "retries")
            .parse::<u32>()
            .unwrap_or(0);
        let job = load(&dir)?;
        if retries < job.meta.retries {
            publish(&dir, "retries", (retries + 1).to_string().as_bytes())?;
            let state = dir.join("compute");
            if state.exists() {
                fs::rename(&state, dir.join(format!("failed-{retries}")))?;
            }
            for name in [
                "started",
                "exit",
                "signal",
                "oom",
                "checkpoint",
                PREFLIGHT,
                PROGRESS,
                crate::reboot::LOST,
            ] {
                let _ = fs::remove_file(dir.join(name));
            }
            crate::rollback::forget(&dir);
            note(
                &dir,
                &format!("{result}, retrying in the existing working directory"),
            );
            return Ok(());
        }
    }
    finish(root, id, result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_passes_only_once_the_job_is_back() {
        let dir = std::env::temp_dir().join(format!("compute-preflight-{}", std::process::id()));
        let task = dir.join("compute/jobs/task");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&task).unwrap();
        crate::snapshot::expect_reports(&task).unwrap();
        crate::snapshot::await_reports(&task).unwrap();
        publish(&dir, PREFLIGHT, b"testing").unwrap();
        let mut child = Command::new("true").spawn().unwrap();
        let mut usage = crate::jobs::Usage::new(&dir, None, 0, false, false);
        let mut check =
            |preflight: &mut Preflight| preflight.check(&dir, &dir, &mut child, &mut usage);
        // The job was started long enough ago to pass.
        let mut preflight = Preflight {
            after: Some(Duration::from_secs(600)),
            restoring: Some(Duration::ZERO),
            since: Instant::now(),
            tries: None,
        };
        assert!(check(&mut preflight).unwrap().is_none());
        assert_eq!(Preflight::state(&dir), "testing");
        assert!(preflight.failed(&dir));
        // Once back, it has to run for a while.
        fs::remove_file(task.join("restoring")).unwrap();
        assert!(check(&mut preflight).unwrap().is_none());
        assert_eq!(Preflight::state(&dir), "testing");
        assert!(preflight.failed(&dir));
        preflight.restoring = Some(Duration::ZERO);
        assert!(check(&mut preflight).unwrap().is_none());
        assert_eq!(Preflight::state(&dir), "passed");
        assert!(!preflight.failed(&dir));
        drop(usage);
        child.wait().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_job_that_ends_cannot_lead_the_drain_to_another() {
        let root = std::env::temp_dir().join(format!("compute-settle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let id = "q-01797914845536547937";
        let (dir, other) = (root.join(id), root.join("other"));
        fs::create_dir_all(root.join("pending")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::create_dir_all(other.join("roots")).unwrap();
        fs::write(other.join("roots/path"), "").unwrap();
        let job = crate::queue::tests::submission(&["--retries", "1", "--", "true"]).unwrap();
        fs::write(dir.join("command"), job.encode()).unwrap();
        // First the job is tried again, then it ends.
        for finished in [false, true] {
            // A job can replace what lies below its engine's state.
            fs::create_dir_all(dir.join("compute/jobs")).unwrap();
            std::os::unix::fs::symlink(&other, dir.join("compute/jobs/task")).unwrap();
            settle(&root, id, "failed").unwrap();
            assert_eq!(dir.join("result").exists(), finished);
            assert!(other.join("roots/path").exists());
        }
        fs::remove_dir_all(root).unwrap();
    }
}
