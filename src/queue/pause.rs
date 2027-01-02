//! What pauses jobs, and how a running one pauses, parks or holds still.
use std::cell::Cell;
use std::env;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::supervise;

use super::admit::expected;
use super::drain::{Outcome, cancel_running, finished, save};
use super::evict::{EVICT, EVICTED, let_go, outgrown};
use super::{
    GPU_HELD, GPU_PARKED, GPU_WAIT, Result, VRAM_BYTES, exited_vram, load, note, open_job,
    open_job_file, parking, publish, read_job_file, remove_if_exists, scheduling,
};

/// A copy of a running job's tree asks the job's drain to freeze it by
/// locking this file, which holds the request's token.
pub const FREEZE: &str = "freeze";
/// The drain answers a freeze request with its token here, or with the
/// token after REFUSED, and removes the answer once the job runs again.
pub const FROZEN: &str = "frozen";
const REFUSED: &[u8] = b"refused ";
/// The longest a copy may keep a job frozen.
const LONGEST_FREEZE: Duration = Duration::from_secs(600);

pub(super) fn automatic_pause() -> Option<Vec<u8>> {
    for_slot(crate::pressure::pause)
}

/// The same for a job that already runs, for its drain and its supervisor. A
/// worker that wakes from sleep must not stop its jobs before its monitor can
/// report again.
fn running_pause() -> Option<Vec<u8>> {
    for_slot(crate::pressure::running_pause)
}

fn for_slot(pause: fn() -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    if scheduling() {
        return None;
    }
    pause().filter(|pause| pause != b"--gpu" || env::var("COMPUTE_SLOT").as_deref() == Ok("gpu"))
}

/// The queue-wide manual pause: `--gpu` for GPU jobs only, or anything else
/// for all. One that cannot be read, as when root wrote it, holds them all.
fn manual_pause(root: &Path) -> Option<Vec<u8>> {
    match fs::read(root.join("paused")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        mode => Some(mode.unwrap_or_default()),
    }
}

/// Whether someone wants the GPU that this drain's job may use, even if another
/// pause holds the queue or the job as well.
fn gpu_wanted(root: &Path) -> bool {
    env::var("COMPUTE_SLOT").as_deref() != Ok("cpu")
        && (manual_pause(root).as_deref() == Some(b"--gpu") || crate::pressure::wants_gpu())
}

/// Whether the monitor or the queue-wide MANUAL pause parks only the GPU state of
/// a running job.
pub fn gpu_paused(manual: Option<Vec<u8>>) -> bool {
    gpu_only(manual.as_deref(), running_pause().as_deref())
}

// A full pause wins if both a user and the monitor have requested one.
fn gpu_only(manual: Option<&[u8]>, automatic: Option<&[u8]>) -> bool {
    (manual.is_some() || automatic.is_some())
        && [manual, automatic]
            .iter()
            .flatten()
            .all(|mode| *mode == b"--gpu")
}

/// Where the drain mirrors the queue-wide pause for a CRIU supervisor, which
/// shares its job's sandbox and cannot read the queue.
pub const MIRRORED_PAUSE: &str = "paused";

pub(super) fn mirror_pause(root: &Path, mirrored: &mut Option<Option<Vec<u8>>>) -> io::Result<()> {
    let Some(runtime) = crate::shutdown::runtime() else {
        return Ok(());
    };
    let manual = manual_pause(root);
    if mirrored.as_ref() == Some(&manual) {
        return Ok(());
    }
    match &manual {
        Some(mode) => publish(&runtime, MIRRORED_PAUSE, mode)?,
        None => drop(remove_if_exists(&runtime.join(MIRRORED_PAUSE))?),
    }
    *mirrored = Some(manual);
    Ok(())
}

pub fn paused(root: &Path) -> bool {
    root.join("paused").exists() || automatic_pause().is_some()
}

/// Why the queue in ROOT is paused, as one word: manual, manual-gpu for a
/// manual pause of GPU jobs, or monitor:REASON. A manual pause wins, since
/// only someone can end it.
pub fn pause_cause(root: &Path) -> Option<String> {
    match manual_pause(root) {
        Some(mode) if mode == b"--gpu" => Some("manual-gpu".into()),
        Some(_) => Some("manual".into()),
        None => automatic_pause().and_then(|_| monitor_cause()),
    }
}

/// Why the worker's monitor pauses jobs, as a cause for pause_cause.
pub fn monitor_cause() -> Option<String> {
    crate::pressure::reason().map(|reason| format!("monitor:{reason}"))
}

/// A cause from pause_cause in words.
pub fn describe_pause(cause: &str) -> String {
    match cause {
        "manual-gpu" => "manual, GPU jobs only".into(),
        _ => match cause.strip_prefix("monitor:") {
            Some(reason) => format!("monitor: {}", reason.replace('-', " ")),
            None => cause.replace('-', " "),
        },
    }
}

/// Whether a pause holds the job in DIR. One for memory alone holds jobs
/// that have not started and those that the worker chose to free it. Whoever
/// asks looks only once, so a monitor that seems gone counts as such at once.
pub fn pause_holds(root: &Path, dir: &Path) -> bool {
    let (manual, automatic) = (manual_pause(root), automatic_pause());
    Pause::under(dir, manual.as_deref(), automatic.as_deref()).is_some()
        || (!dir.join("started").exists() && paused(root))
}

/// Whether a running job should pause.
fn pause_wanted(root: &Path, dir: &Path) -> bool {
    Pause::read(root, dir).is_some()
}

/// How long a pause only suspends a restore. Restoring a large job takes a
/// while, and would never end if each short pause had it start over, but one
/// that waits holds memory for nothing.
const LONGEST_HELD_RESTORE: Duration = Duration::from_secs(5 * 60);

/// How a running job should pause.
#[derive(Debug, PartialEq)]
pub(super) struct Pause {
    /// Only its GPU state leaves the device.
    pub(super) gpu: bool,
    /// The worker chose it to free memory.
    evicting: bool,
    /// It should free the job's memory or can take long, unlike most pauses of
    /// the monitor, which soon end.
    lasts: bool,
}

impl Pause {
    /// Read each source once. A pause can lift at any moment, and a second
    /// reading that misses it would make a GPU pause look like a full one,
    /// which checkpoints and stops the job.
    pub(super) fn read(root: &Path, dir: &Path) -> Option<Self> {
        let (manual, automatic) = (manual_pause(root), running_pause());
        Self::under(dir, manual.as_deref(), automatic.as_deref())
    }

    /// The same under the queue-wide MANUAL pause and the monitor's AUTOMATIC
    /// one.
    fn under(dir: &Path, manual: Option<&[u8]>, automatic: Option<&[u8]>) -> Option<Self> {
        Self::decide(
            dir.join("paused").exists() || outgrown(dir),
            manual,
            automatic,
            || dir.join(EVICT).exists(),
            crate::pressure::off_duty,
        )
    }

    /// Combine a pause of this JOB alone, the queue-wide MANUAL pause and the
    /// monitor's AUTOMATIC one, which can be for being OFF_DUTY. A pause for
    /// memory alone stops only the jobs the worker chose to free it.
    fn decide(
        job: bool,
        manual: Option<&[u8]>,
        automatic: Option<&[u8]>,
        chosen: impl FnOnce() -> bool,
        off_duty: impl FnOnce() -> bool,
    ) -> Option<Self> {
        let evicting = !job && manual.is_none() && automatic == Some(crate::pressure::MEMORY);
        let wanted = if evicting {
            chosen()
        } else {
            job || manual.is_some() || automatic.is_some()
        };
        wanted.then(|| Self {
            gpu: !job && gpu_only(manual, automatic),
            evicting,
            lasts: job || manual.is_some() || evicting || off_duty(),
        })
    }
}

/// Why the job in DIR should not take the GPU now, under the MANUAL pause that
/// its drain mirrors.
pub fn hold(dir: &Path, manual: Option<Vec<u8>>) -> Option<String> {
    Pause::under(dir, manual.as_deref(), running_pause().as_deref())
        .map(|pause| if pause.gpu { "GPU paused" } else { "paused" }.to_owned())
}

/// The token of the freeze request pending for the job in DIR, if a copy
/// holds its lock and has written it in full.
fn freeze_request(dir: &Path) -> Option<Vec<u8>> {
    let mut file = open_job_file(&dir.join(FREEZE), OpenOptions::new().read(true)).ok()?;
    if !matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
        return None;
    }
    let mut token = Vec::new();
    file.read_to_end(&mut token).ok()?;
    token.ends_with(b"\n").then_some(token)
}

/// The drain's side of the copies that freeze its running job.
#[derive(Default)]
pub(super) struct Freezer {
    /// The request the job is frozen for, and since when.
    frozen: Option<(Vec<u8>, Instant)>,
    /// The last request the drain gave up on.
    refused: Option<Vec<u8>>,
}

impl Freezer {
    /// Follow the job's freeze requests, and return whether it is frozen.
    /// A stop or a cancellation thaws it, as does a copy that takes too long.
    pub(super) fn follow(&mut self, dir: &Path, group: Option<&crate::resources::Budget>) -> bool {
        let request = freeze_request(dir);
        let release = crate::shutdown::stopping() || dir.join("cancel").exists();
        if let Some((token, since)) = &self.frozen {
            if request.as_ref() == Some(token) && !release && since.elapsed() < LONGEST_FREEZE {
                return true;
            }
            if let Some(Err(err)) = group.map(|g| g.freeze(false)) {
                note(dir, &format!("cannot thaw the job: {err}"));
                return true;
            }
            let _ = fs::remove_file(dir.join(FROZEN));
            if request.as_ref() == Some(token) {
                self.refused = request;
            }
            self.frozen = None;
            return false;
        }
        let Some(token) = request.filter(|token| self.refused.as_ref() != Some(token)) else {
            return false;
        };
        let frozen = match group {
            _ if release => Err("the job is stopping".to_string()),
            None => Err("the worker delegates no cgroup".to_string()),
            Some(group) => group.freeze(true).map_err(|err| err.to_string()),
        };
        let answer = match &frozen {
            Ok(()) => publish(dir, FROZEN, &token),
            Err(err) => {
                note(dir, &format!("cannot freeze the job for a copy: {err}"));
                publish(dir, FROZEN, &[REFUSED, &token].concat())
            }
        };
        if frozen.is_ok() && answer.is_ok() {
            self.frozen = Some((token, Instant::now()));
            return true;
        }
        if frozen.is_ok()
            && let Some(group) = group
        {
            let _ = group.freeze(false);
        }
        self.refused = Some(token);
        false
    }
}

/// Holds a job still while a copy of its tree is taken.
pub enum Still {
    /// The job is not running, and cannot start while this holds its lock.
    Idle { _lock: File },
    /// The job's drain froze it, until this drops its request.
    Frozen { request: File, token: Vec<u8> },
    /// The job keeps running, for this reason.
    Running(&'static str),
}

/// Keep the job in DIR from changing its tree until the result is released.
pub fn hold_still(dir: &Path) -> Result<Still> {
    let lock = open_job(dir)?;
    if lock.try_lock().is_ok() {
        return Ok(Still::Idle { _lock: lock });
    }
    let mut request = open_job_file(
        &dir.join(FREEZE),
        OpenOptions::new().create(true).write(true),
    )?;
    // One copy at a time. The drain reads a token only once it ends a line.
    request.lock()?;
    request.set_len(0)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |t| t.as_nanos());
    let token = format!("{} {nanos}\n", std::process::id()).into_bytes();
    request.write_all(&token)?;
    let refused = [REFUSED, &token].concat();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match read_job_file(&dir.join(FROZEN)) {
            Ok(answer) if answer == token => return Ok(Still::Frozen { request, token }),
            Ok(answer) if answer == refused => {
                return Ok(Still::Running("its drain could not freeze it"));
            }
            _ => {}
        }
        // The job may have stopped meanwhile.
        if lock.try_lock().is_ok() {
            return Ok(Still::Idle { _lock: lock });
        }
        if Instant::now() >= deadline {
            return Ok(Still::Running("its drain did not answer"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Still {
    /// Let the job run again. Returns why it may have changed its tree
    /// since hold_still, if it may have.
    pub fn release(self, dir: &Path) -> Option<&'static str> {
        match self {
            Still::Idle { .. } => None,
            Still::Frozen { request, token } => {
                let thawed = read_job_file(&dir.join(FROZEN)).ok() != Some(token);
                drop(request);
                thawed.then_some("its drain let it run before the copy finished")
            }
            Still::Running(reason) => Some(reason),
        }
    }
}

/// Say once in the log of the GPU job in DIR if it is parked and only its own
/// size keeps it from returning, since that may never end by itself.
pub(super) fn explain_vram(dir: &Path, explained: &mut bool) {
    use crate::resources::gib;
    if *explained || env::var("COMPUTE_SLOT").as_deref() != Ok("gpu") {
        return;
    }
    if let Some((held, room)) = crate::pressure::too_much_vram() {
        *explained = true;
        note(
            dir,
            &format!(
                "parked, since the job took {} of VRAM and only {} fit beside other programs \
                 and what this worker keeps free for them. It may never go on. Cancel it, and \
                 limit the VRAM that its program takes",
                gib(held),
                gib(room)
            ),
        );
    }
}

/// The age of the image from which a CRIU job could go on later, if its VRAM
/// is worth the work since then.
fn may_give_up(dir: &Path) -> Result<Option<Duration>> {
    let minutes = |name| crate::resources::policy(name)?.parse::<u64>().ok();
    let most = Duration::from_secs(60 * minutes("gpuMaxLoss").unwrap_or(0));
    let written = crate::jobs::checkpoint_time(dir);
    let Some(age) = written
        .and_then(|at| at.elapsed().ok())
        .filter(|&age| age < most)
    else {
        return Ok(None);
    };
    // Newer files can keep CRIU from restoring an older image, and a job that
    // never fits in host memory again would wait forever.
    let request = load(dir)?.request;
    let needed = expected(dir, &request).requested().host_memory();
    let returns =
        dir.join("compute/jobs/task/paired").exists() && needed <= crate::resources::idle_memory();
    Ok(returns.then_some(age))
}

/// Stop a CRIU job whose VRAM is wanted while host memory cannot take it, if
/// it can go on later from a recent image with the files that belong to it.
pub(super) fn give_up_gpu(root: &Path, dir: &Path, child: &mut Child) -> Result<Option<Outcome>> {
    // Its supervisor says so for as long as it cannot park the job.
    let held = || {
        !crate::shutdown::stopping()
            && Pause::read(root, dir).is_some_and(|pause| pause.gpu)
            && dir.join(GPU_HELD).exists()
    };
    if !held() {
        return Ok(None);
    }
    let Some(age) = may_give_up(dir)? else {
        return Ok(None);
    };
    // Its supervisor must not park it after all meanwhile.
    supervise::signal_all(supervise::SIGSTOP)?;
    if !held() {
        supervise::signal_all(supervise::SIGCONT)?;
        return Ok(None);
    }
    let why = crate::jobs::read(dir, GPU_HELD);
    give_up(dir, child, &why, age)
}

/// Why host memory cannot take the VRAM of the suspended GPU job in DIR, if
/// someone wants that.
fn vram_stuck(root: &Path, dir: &Path) -> Result<Option<String>> {
    if !gpu_wanted(root) || dir.join(GPU_PARKED).exists() {
        return Ok(None);
    }
    let holds = parking(dir, &load(dir)?.request);
    Ok(crate::resources::parking_room(holds).err())
}

/// End the job, whose image is of AGE, since host memory cannot take its VRAM
/// for the reason WHY.
fn give_up(dir: &Path, child: &mut Child, why: &str, age: Duration) -> Result<Option<Outcome>> {
    let status = supervise::kill_all(child)?;
    // The watch loop handles a job that had just ended by itself.
    if status.signal() != Some(supervise::SIGKILL) {
        return Ok(None);
    }
    let _ = fs::remove_file(dir.join(GPU_HELD));
    note(
        dir,
        &format!(
            "stopped to free its VRAM, since host memory cannot take it ({why}). \
             It resumes from its checkpoint of {} s ago",
            age.as_secs()
        ),
    );
    Ok(Some(Outcome::Paused))
}

/// Stop or continue the job's processes. Where /proc hides the warden of a
/// CRIU job from this process, it cannot find the job below that, so such a
/// job has to give its GROUP.
pub(super) fn halt(group: Option<&crate::resources::Budget>, stop: bool) -> Result<()> {
    if stop {
        supervise::signal_all(supervise::SIGSTOP)?;
    }
    if let Some(group) = group {
        group.hold(stop)?;
    }
    if !stop {
        supervise::signal_all(supervise::SIGCONT)?;
    }
    Ok(())
}

/// Whether the checkpointed job in DIR is being restored and has yet to run. It
/// then loses nothing if it stops, and its engine could not save it.
fn unrestored(dir: &Path, criu: bool) -> bool {
    let task = dir.join("compute/jobs/task");
    if criu {
        // Its supervisor registers once CRIU is done.
        crate::snapshot::restoring(&task)
            && crate::shutdown::runtime().is_some_and(|dir| !crate::shutdown::registered(&dir))
    } else {
        crate::snapshot::nothing_restored(&task)
    }
}

/// Whether the engine of the checkpointed job in DIR has yet to start, so that
/// a full pause could only suspend the job.
pub(super) fn starting(dir: &Path, criu: bool) -> bool {
    crate::shutdown::runtime().is_some_and(|dir| !crate::shutdown::registered(&dir))
        && !unrestored(dir, criu)
}

/// Record that the job in DIR, if EVICTING, has made way for others.
fn made_way(root: &Path, dir: &Path, evicting: bool) -> Result<()> {
    if evicting {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        publish(root, EVICTED, now.to_string().as_bytes())?;
    }
    let _ = fs::remove_file(dir.join(EVICT));
    Ok(())
}

/// End the restore of the job in DIR, which has nothing new to save.
fn end_restore(
    root: &Path,
    dir: &Path,
    child: &mut Child,
    evicting: bool,
) -> Result<Option<Outcome>> {
    let status = supervise::kill_all(child)?;
    // The watch loop handles a restore that had just failed.
    if status.signal() != Some(supervise::SIGKILL) {
        return Ok(None);
    }
    made_way(root, dir, evicting)?;
    note(
        dir,
        "paused while it was being restored, so it resumes from the same checkpoint",
    );
    Ok(Some(Outcome::Paused))
}

// Checkpoint and stop a job to free its memory, or else suspend it in place.
pub(super) fn pause_running(
    root: &Path,
    dir: &Path,
    child: &mut Child,
    checkpointed: bool,
    criu: bool,
    pause: Pause,
    usage: &mut crate::jobs::Usage<'_>,
) -> Result<Option<Outcome>> {
    let Pause {
        gpu,
        evicting,
        lasts,
    } = pause;
    if evicting {
        note(dir, "chosen to free memory");
    }
    let group = usage.group().filter(|_| criu);
    let restoring = checkpointed && !gpu && unrestored(dir, criu);
    if restoring {
        halt(group, true)?;
        // It may have come back just before that.
        if !unrestored(dir, criu) {
            halt(group, false)?;
            return Ok(None);
        }
        if lasts {
            return end_restore(root, dir, child, evicting);
        }
    }
    if checkpointed
        && !gpu
        && !restoring
        && let Some(runtime) = crate::shutdown::runtime()
        && crate::shutdown::registered(&runtime)
    {
        match save(root, dir, &runtime, usage) {
            Ok(true) => {
                let status = supervise::kill_all(child)?;
                made_way(root, dir, evicting)?;
                if status.signal() != Some(supervise::SIGKILL) {
                    return Ok(Some(finished(status)));
                }
                note(dir, "paused after a checkpoint");
                return Ok(Some(Outcome::Paused));
            }
            Ok(false) => return Ok(None),
            // The watch loop handles a job that the attempt ended.
            Err(_) if child.try_wait()?.is_some() => return Ok(None),
            Err(err) => {
                note(
                    dir,
                    &format!("cannot checkpoint for pause ({err}), suspending in memory"),
                );
                crate::faults::record(dir, &err.to_string());
            }
        }
    }
    // A job without checkpoints makes way on the GPU for whoever wants it,
    // whatever else holds the job.
    let wanted = || !checkpointed && gpu_wanted(root);
    let pid = child.id();
    // Parking moves the job's VRAM into host memory. Without room for it,
    // the state stays on the device until memory frees up.
    let release = |footprint| match crate::resources::parking_room(footprint) {
        Ok(()) => {
            let _ = fs::remove_file(dir.join(GPU_HELD));
            // The driver needs the job's threads to answer while it parks.
            halt(group, false)?;
            let pids = crate::criu::release_gpu(
                crate::criu::Helper::Drain { pid, state: dir },
                |message| note(dir, message),
            );
            halt(group, true)?;
            Ok::<_, Box<dyn Error>>(Some(pids))
        }
        Err(why) => {
            // Status reads the file, so publish it before the log says so.
            let first = !dir.join(GPU_HELD).exists();
            let _ = publish(dir, GPU_HELD, why.as_bytes());
            if first {
                note(dir, &format!("GPU state stays on the device: {why}"));
            }
            Ok(None)
        }
    };
    // The processes whose state has to return, or None while nobody has wanted
    // the GPU or host memory has had no room for it.
    let mut parked = if wanted() {
        release(usage.sample_gpu())?
    } else {
        None
    };
    halt(group, true)?;
    crate::rerun::suspended(dir, true);
    note(dir, "suspended in memory");
    // A job held for the sake of others, or until the worker's hours or mains
    // power come back, loses none of its time limit.
    let (checked, spared) = (Cell::new(Instant::now()), Cell::new(Duration::ZERO));
    let spare = || {
        let now = Instant::now();
        let since = checked.replace(now);
        if outgrown(dir) || crate::pressure::off_duty() {
            spared.set(spared.get() + (now - since));
        }
    };
    let since = Instant::now();
    let mut retry = since + Duration::from_secs(5);
    // ExecStop needs a running job to checkpoint it.
    while let Some(pause) = Pause::read(root, dir)
        && !crate::shutdown::stopping()
    {
        spare();
        // Once only the GPU is wanted, or no longer only that, the job's
        // supervisor or the watch loop decides anew.
        if checkpointed && pause.gpu != gpu {
            usage.waited(spared.get());
            crate::rerun::suspended(dir, false);
            let _ = fs::remove_file(dir.join(GPU_HELD));
            if pause.gpu {
                let _ = fs::remove_file(dir.join(EVICT));
            }
            halt(group, false)?;
            return Ok(None);
        }
        if restoring && (pause.lasts || since.elapsed() >= LONGEST_HELD_RESTORE) {
            usage.waited(spared.get());
            return end_restore(root, dir, child, pause.evicting);
        }
        explain_vram(dir, &mut usage.explained);
        // Suspension frees nothing, so the worker chooses other jobs too. It
        // can also choose one that was suspended for another reason before.
        if fs::read(dir.join(EVICT)).is_ok_and(|mark| mark.is_empty()) {
            publish(dir, EVICT, b"suspended")?;
        }
        if outgrown(dir)
            && let Err(err) = let_go(root, dir)
        {
            eprintln!("compute: cannot tell whether a job can run alone: {err}");
        }
        if dir.join("cancel").exists() {
            usage.waited(spared.get());
            let _ = fs::remove_file(dir.join(GPU_HELD));
            crate::criu::report_wait(dir, None);
            return cancel_running(dir, child).map(Some);
        }
        if criu
            && let Some(why) = vram_stuck(root, dir)?
            && let Some(age) = may_give_up(dir)?
        {
            usage.waited(spared.get());
            let _ = fs::remove_file(dir.join(EVICT));
            return give_up(dir, child, &why, age);
        }
        if wanted() {
            if parked.is_none() && Instant::now() >= retry {
                retry = Instant::now() + Duration::from_secs(5);
                parked = release(usage.sample_gpu())?;
            }
        } else if !checkpointed {
            let _ = fs::remove_file(dir.join(GPU_HELD));
            // What has left the device stays away until no pause holds the job.
            // If nothing has, try again for the next one who wants the GPU.
            parked = parked.filter(|pids| !pids.is_empty());
            if parked.is_some() && !dir.join(GPU_WAIT).exists() {
                crate::criu::report_wait(dir, Some("paused"));
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let _ = fs::remove_file(dir.join(GPU_HELD));
    let _ = fs::remove_file(dir.join(EVICT));
    // Parked state waits in host memory, with the job stopped, until the
    // device has room for it.
    let footprint: u64 = crate::jobs::read(dir, VRAM_BYTES)
        .trim()
        .parse()
        .unwrap_or(0);
    let restored = crate::criu::return_gpu(
        &parked.unwrap_or_default(),
        crate::criu::Helper::Drain { pid, state: dir },
        |living| footprint.saturating_sub(exited_vram(dir, living)),
        |run| {
            let _ = halt(group, !run);
        },
        || {
            spare();
            // The watch loop decides anew on a new pause of a job that can be
            // saved, whose state this drain never parks.
            (!checkpointed && pause_wanted(root, dir)).then(|| "paused".to_owned())
        },
        || dir.join("cancel").exists() || crate::shutdown::stopping(),
        |why| crate::criu::report_wait(dir, why),
    );
    usage.waited(spared.get());
    crate::rerun::suspended(dir, false);
    match restored {
        Ok(true) => note(dir, "resumed"),
        Ok(false) if dir.join("cancel").exists() => return cancel_running(dir, child).map(Some),
        Ok(false) => halt(group, false)?,
        Err(err) => {
            supervise::kill_all(child)?;
            return Err(err);
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_reading_decides_how_a_job_pauses() {
        let gpu = Some(Pause {
            gpu: true,
            evicting: false,
            lasts: false,
        });
        let asked = Some(Pause {
            gpu: true,
            evicting: false,
            lasts: true,
        });
        let short = Some(Pause {
            gpu: false,
            evicting: false,
            lasts: false,
        });
        let full = Some(Pause {
            gpu: false,
            evicting: false,
            lasts: true,
        });
        let evict = Some(Pause {
            gpu: false,
            evicting: true,
            lasts: true,
        });
        for (job, manual, automatic, chosen, expected) in [
            // A pause that has lifted is none at all, never a full one.
            (false, None, None, true, &None),
            (false, None, Some("--gpu"), false, &gpu),
            (false, None, Some("pressure"), false, &short),
            (false, Some("--gpu"), None, false, &asked),
            (false, Some("--gpu"), Some("--gpu"), false, &asked),
            (false, Some(""), Some("--gpu"), false, &full),
            (false, Some("--gpu"), Some("pressure"), false, &full),
            (true, Some("--gpu"), Some("--gpu"), false, &full),
            (false, None, Some("memory"), false, &None),
            (false, None, Some("memory"), true, &evict),
            (false, Some(""), Some("memory"), true, &full),
            (true, None, Some("memory"), true, &full),
        ] {
            let manual = manual.map(str::as_bytes);
            let automatic = automatic.map(str::as_bytes);
            let pause = Pause::decide(job, manual, automatic, || chosen, || false);
            assert_eq!(&pause, expected, "{job} {manual:?} {automatic:?} {chosen}");
        }
        // Outside the worker's hours, or on battery.
        let pause = Pause::decide(false, None, Some(b"pressure"), || false, || true);
        assert_eq!(pause, full);
    }

    #[test]
    fn a_manual_pause_that_cannot_be_read_holds_every_job() {
        let root = env::temp_dir().join(format!("compute-unreadable-{}", std::process::id()));
        let job = root.join("job");
        fs::create_dir_all(&job).unwrap();
        let none = manual_pause(&root);
        publish(&root, "paused", b"--gpu").unwrap();
        let gpu = manual_pause(&root);
        // Reading a directory fails even as root, which ignores file modes.
        fs::remove_file(root.join("paused")).unwrap();
        fs::create_dir(root.join("paused")).unwrap();
        let (pause, parks) = (Pause::read(&root, &job), gpu_paused(manual_pause(&root)));
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(none, None);
        assert_eq!(gpu.as_deref(), Some(&b"--gpu"[..]));
        let full = Pause {
            gpu: false,
            evicting: false,
            lasts: true,
        };
        assert_eq!(pause, Some(full));
        assert!(!parks);
    }

    #[test]
    fn a_copy_holds_a_job_still_or_says_why_not() {
        let dir = env::temp_dir().join(format!("compute-still-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // Nothing runs the job, so the copy holds its lock instead.
        let idle = hold_still(&dir).unwrap();
        assert!(matches!(idle, Still::Idle { .. }));
        assert_eq!(idle.release(&dir), None);
        // A drain without a cgroup refuses at once.
        let drain = File::open(&dir).unwrap();
        drain.lock().unwrap();
        let copy = {
            let dir = dir.clone();
            std::thread::spawn(move || hold_still(&dir).unwrap().release(&dir))
        };
        let mut freezer = Freezer::default();
        while !dir.join(FROZEN).exists() {
            assert!(!freezer.follow(&dir, None));
            std::thread::sleep(Duration::from_millis(10));
        }
        let reason = copy.join().unwrap();
        let log = fs::read_to_string(dir.join("log")).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(reason, Some("its drain could not freeze it"));
        assert!(log.contains("cannot freeze the job for a copy"));
    }
}
