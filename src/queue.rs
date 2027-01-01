//! One durable FIFO per worker. A pending link survives until the result is durable.
mod admit;
mod drain;
mod evict;
mod pause;
mod sandbox;

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::reboot::Phase;
use crate::sys::{O_NOFOLLOW, O_NONBLOCK};

pub use admit::{Capacity, End, capacity, deferred, rank};
use admit::{Starts, queued};
pub use drain::{PREFLIGHT, drain};
pub use evict::outgrown;
use pause::automatic_pause;
pub use pause::{
    MIRRORED_PAUSE, describe_pause, gpu_paused, hold, hold_still, monitor_cause, pause_cause,
    pause_holds, paused,
};
pub use sandbox::{Confined, confine};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const DEFAULT_ROOT: &str = "/var/lib/compute-queue";
const UNAVAILABLE: &str = "queue unavailable: enable services.compute.worker on the worker";

pub const SCHEDULER_ROOT: &str = "/var/lib/compute-scheduler";
static SCHEDULER: std::sync::OnceLock<()> = std::sync::OnceLock::new();

pub fn enter_scheduler() {
    SCHEDULER.get_or_init(|| ());
}

pub fn scheduling() -> bool {
    SCHEDULER.get().is_some()
}

pub fn root() -> PathBuf {
    env::var_os("COMPUTE_QUEUE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(if scheduling() {
                SCHEDULER_ROOT
            } else {
                DEFAULT_ROOT
            })
        })
}

pub fn is_id(name: &str) -> bool {
    name.strip_prefix("q-")
        .is_some_and(|s| s.len() == 20 && s.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether S could be the token of an upload or a delivery.
pub fn is_token(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The file where a job reports one line of progress, as $COMPUTE_PROGRESS.
pub const PROGRESS: &str = "report";
/// The VRAM a GPU job last occupied, in bytes. Parking and dumps move this
/// much into host memory.
pub const VRAM_BYTES: &str = "vram_bytes";
/// What each of its processes held of that, in lines of a PID and bytes.
pub const VRAM_BY_PID: &str = "vram_by_pid";
/// Why a parked GPU job's state stays on the device.
pub const GPU_HELD: &str = "gpu_held";
/// Why a GPU job's parked state waits in host memory to return.
pub const GPU_WAIT: &str = "gpu_wait";
/// Marks a CRIU job whose GPU state is in host memory or on its way there or
/// back, so that the drain does not take it for memory of the job's own.
pub const GPU_PARKED: &str = "gpu_parked";

/// The host memory to keep for parking a GPU job: what it requested or
/// was seen to use on the device, whichever is larger.
pub fn parking(dir: &Path, r: &crate::resources::Request) -> u64 {
    if !r.gpu {
        return 0;
    }
    let seen = crate::jobs::read(dir, VRAM_BYTES)
        .trim()
        .parse()
        .unwrap_or(0);
    r.vram.max(seen)
}

/// How much of VRAM_BYTES belonged to processes of the job in DIR that have
/// exited, given those still LIVING if known.
pub fn exited_vram(dir: &Path, living: Option<&[u32]>) -> u64 {
    let Some(living) = living else {
        return 0;
    };
    crate::jobs::read(dir, VRAM_BY_PID)
        .lines()
        .filter_map(|line| {
            let (pid, bytes) = line.split_once(' ')?;
            let bytes = bytes.parse::<u64>().ok()?;
            (!living.contains(&pid.parse().ok()?)).then_some(bytes)
        })
        .sum()
}

/// Open a regular file in a job directory. A job can plant a symlink or a
/// FIFO there, and controls and the drain run outside the job's sandbox, so
/// follow neither nor wait for a FIFO's other end.
pub fn open_job_file(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = options.custom_flags(O_NOFOLLOW | O_NONBLOCK).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

/// Give the worker's user back what the job in DIR may have taken from it with
/// chmod, since both are the same user: to use that directory, and to read and
/// write the files there. What fails for lack of it otherwise says so by itself.
pub fn take_back(dir: &Path) {
    let _ = crate::btrfs::permit(dir, 0o700);
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = crate::btrfs::permit(&entry.path(), 0o600);
        }
    }
}

/// Open the directory of a job to lock it. If the job has run, first take back
/// what it may have closed, which its drain cannot do if that has died.
pub fn open_job(dir: &Path) -> io::Result<File> {
    // If this fails, opening it says why.
    let _ = crate::btrfs::permit(dir, 0o700);
    if begun(dir) {
        take_back(dir);
    }
    File::open(dir)
}

pub fn read_job_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    open_job_file(path, OpenOptions::new().read(true))?.read_to_end(&mut data)?;
    Ok(data)
}

pub fn read_job_text(path: &Path) -> io::Result<String> {
    String::from_utf8(read_job_file(path)?).map_err(io::Error::other)
}

/// Open a directory that a job can replace with a symlink or a FIFO.
pub fn open_job_dir(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)?;
    if !dir.metadata()?.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    Ok(dir)
}

/// Sync such a directory.
pub fn sync_job_dir(path: &Path) -> io::Result<()> {
    open_job_dir(path)?.sync_all()
}

/// The current time, in seconds since the Unix epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |t| t.as_secs())
}

/// Seconds since the Unix epoch, as recorded in job files.
pub fn timestamp() -> String {
    now().to_string()
}

/// Remove the file at PATH, and return whether there was one.
pub fn remove_if_exists(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Publish a terminal result, after the time it was reached.
pub fn conclude(dir: &Path, result: &str) -> io::Result<()> {
    if !dir.join("finished_at").exists() {
        publish(dir, "finished_at", timestamp().as_bytes())?;
    }
    publish(dir, "result", result.as_bytes())
}

pub fn publish(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    // Never write through a file left behind, which may be a planted symlink.
    remove_if_exists(&tmp)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    fs::rename(tmp, dir.join(name))?;
    File::open(dir)?.sync_all()
}

/// Point the symlink NAME in DIR at TARGET, atomically and durably.
pub fn repoint(dir: &Path, name: &str, target: &Path) -> io::Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    remove_if_exists(&tmp)?;
    std::os::unix::fs::symlink(target, &tmp)?;
    fs::rename(tmp, dir.join(name))?;
    File::open(dir)?.sync_all()
}

pub struct Submission {
    pub environment: Option<String>,
    pub request: crate::resources::Request,
    // Seconds between checkpoints, or zero for none.
    pub interval: u32,
    /// Whether the user chose that. Otherwise it depends on what a checkpoint
    /// of the job costs.
    pub fixed: bool,
    pub meta: crate::jobs::Metadata,
    pub criu: bool,
    pub args: Vec<OsString>,
}

// The first field holds the interval and optional checkpoint and resource flags.
pub fn decode(data: &[u8]) -> Result<Submission> {
    let data = data.strip_suffix(&[0]).ok_or("incomplete submission")?;
    let mut fields = data.split(|b| *b == 0);
    let header = std::str::from_utf8(fields.next().unwrap())?;
    let mut parts = header.split(' ');
    let first = parts.next().unwrap();
    let interval = first.parse()?;
    // A sign tells an interval that the user chose from the same default. To
    // older versions of compute it says nothing, and they keep to either.
    let fixed = first.starts_with('+') || interval != crate::pace::DEFAULT;
    let mut environment = None;
    let mut meta = crate::jobs::Metadata::default();
    let mut criu = false;
    let mut request = crate::resources::Request::default();
    for field in parts {
        match field {
            "criu" => criu = true,
            "gpu" => request.gpu = true,
            "alone" => request.exclusive = true,
            _ => {
                let (key, value) = field.split_once('=').ok_or("unknown submission field")?;
                if matches!(key, "flake" | "devshell" | "package") && environment.is_none() {
                    environment = Some(field.to_owned());
                } else if matches!(
                    key,
                    "after"
                        | "after-all"
                        | "depends"
                        | "array"
                        | "param"
                        | "index"
                        | "group"
                        | "count"
                        | "name"
                        | "description"
                        | "retries"
                        | "priority"
                        | "time-limit"
                        | "preflight"
                        | "require-checkpoint"
                        | "rerun"
                        | "notify"
                ) {
                    meta.decode(key, value)?;
                } else {
                    request.set(key, value)?;
                }
            }
        }
    }
    if request.gpu && interval != 0 && !criu {
        return Err("GPU checkpointing requires CRIU".into());
    }
    let args: Vec<_> = fields.map(|s| OsString::from_vec(s.to_vec())).collect();
    if args.first().is_none_or(|s| s.is_empty()) {
        return Err("missing command".into());
    }
    if criu && interval == 0 {
        return Err("CRIU jobs need checkpoints".into());
    }
    Ok(Submission {
        meta,
        environment,
        interval,
        fixed,
        request,
        criu,
        args,
    })
}

pub struct Options {
    pub job: Submission,
    pub input: Option<OsString>,
    pub wake: bool,
    pub host: Option<OsString>,
    pub nix: Option<(String, OsString)>,
    /// Drop the scheduler's copy of the input once the job starts.
    pub release: bool,
    /// A scheduler job whose original inputs this one starts from.
    pub fork: Option<String>,
}

/// The job that the arguments of `compute VERB` ask for, where VERB is submit
/// or sweep.
pub fn submit(verb: &str, args: &[OsString]) -> Result<Options> {
    let sweep = verb == "sweep";
    let mut args = args.iter();
    let mut job = Submission {
        interval: crate::pace::DEFAULT,
        fixed: false,
        meta: Default::default(),
        environment: None,
        criu: false,
        request: Default::default(),
        args: vec![],
    };
    let mut nix = None;
    let mut input = None;
    let mut wake = false;
    let mut unsaved = false;
    let mut host = None;
    let mut release = false;
    let mut fork = None;
    let usage = || crate::help::usage(verb);
    loop {
        let flag = args
            .next()
            .ok_or_else(|| format!("missing -- before the command\n{}", usage()))?
            .to_str()
            .ok_or_else(usage)?;
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{flag} needs a value\n{}", usage()))
        };
        let invalid = |value: &str, why: &dyn std::fmt::Display| {
            format!("invalid value '{value}' for {flag}: {why}")
        };
        match flag {
            "--" => break,
            "--array" if sweep => return Err("a sweep takes --param in place of --array".into()),
            "--param" if !sweep => return Err("--param is for compute sweep".into()),
            "--array" if job.meta.array.is_some() => {
                return Err("--array can be given only once".into());
            }
            "--after" | "--after-all" | "--array" | "--param" | "--name" | "--description"
            | "--priority" | "--retries" | "--time-limit" | "--preflight" => {
                let value = value()?.to_str().ok_or_else(usage)?;
                let set = job.meta.set(&flag[2..], value);
                set.map_err(|why| invalid(value, &why))?
            }
            "--criu" => job.criu = true,
            "--devshell" | "--flake" | "--package" if nix.is_none() => {
                nix = Some((flag[2..].to_owned(), value()?.clone()))
            }
            "--devshell" | "--flake" | "--package" => {
                return Err("use only one of --flake, --package and --devshell".into());
            }
            "--gpu" => job.request.gpu = true,
            "--alone" => job.request.exclusive = true,
            "--input" if input.is_none() => input = Some(value()?.clone()),
            "--input-from" if fork.is_none() => {
                let id = value()?.to_str().filter(|id| is_id(id)).ok_or_else(usage)?;
                fork = Some(id.to_owned());
            }
            "--wake" => wake = true,
            "--release-input" => release = true,
            "--host" if host.is_none() => host = Some(value()?.clone()),
            "--input" | "--input-from" | "--host" => {
                return Err(format!("{flag} can be given only once").into());
            }
            "--no-checkpoint" => unsaved = true,
            "--no-preflight" => job.meta.preflight = Some(0),
            "--notify" => job.meta.notify = true,
            "--require-checkpoint" => job.meta.needs_checkpoint = true,
            "--rerun" => job.meta.rerun = true,
            "--interval" => {
                let value = value()?.to_str().ok_or_else(usage)?;
                let seconds = value.parse::<std::num::NonZeroU32>();
                job.interval = seconds.map_err(|why| invalid(value, &why))?.get();
                job.fixed = true;
            }
            "--disk" | "--cpus" | "--memory" | "--threads" | "--vram" => {
                let value = value()?.to_str().ok_or_else(usage)?;
                let set = job.request.set(&flag[2..], value);
                set.map_err(|why| invalid(value, &why))?
            }
            _ => return Err(format!("unknown option {flag}\n{}", usage()).into()),
        }
    }
    if input.is_some() && fork.is_some() {
        return Err("use either --input or --input-from".into());
    }
    if release && input.is_none() && fork.is_none() {
        return Err("--release-input needs --input or --input-from".into());
    }
    if unsaved {
        if job.fixed {
            return Err("use either --interval or --no-checkpoint".into());
        }
        job.interval = 0;
    }
    if job.meta.rerun {
        if job.fixed || job.criu || job.meta.needs_checkpoint {
            return Err(
                "--rerun runs the command again in place of checkpoints, so it goes with none \
                 of --interval, --criu and --require-checkpoint"
                    .into(),
            );
        }
        job.interval = 0;
    }
    if job.meta.needs_checkpoint && (job.interval == 0 || job.meta.preflight == Some(0)) {
        return Err(
            "--require-checkpoint tests whether the job can be saved, so it goes with \
             neither --no-checkpoint nor --no-preflight"
                .into(),
        );
    }
    if job.interval == 0 && job.meta.preflight.is_some_and(|s| s > 0) {
        return Err("--preflight tests a restore, so it needs checkpoints".into());
    }
    job.criu |= job.request.gpu && job.interval != 0;
    job.args = args.cloned().collect();
    // Before anything is built or uploaded.
    match crate::params::Sweep::parse(&job.meta.params)? {
        Some(params) => drop(params.command(&job.args, 0)?),
        None if sweep => return Err(format!("missing --param\n{}", usage()).into()),
        None => {}
    }
    if nix.as_ref().is_none_or(|(kind, _)| kind != "flake") {
        decode(&job.encode())?;
    } else if job.interval == 0 && job.criu {
        return Err("CRIU jobs need checkpoints".into());
    }
    Ok(Options {
        wake,
        job,
        input,
        host,
        nix,
        release,
        fork,
    })
}

impl Submission {
    /// Whether the job goes on after its worker went down, from a checkpoint
    /// or by running its command again.
    pub fn outlasts_stops(&self) -> bool {
        self.interval != 0 || self.meta.rerun
    }

    /// What saves the job.
    pub fn engine(&self) -> &'static str {
        match (self.criu, self.interval) {
            (true, _) => CRIU,
            (false, 0) => NO_ENGINE,
            (false, _) => "dmtcp",
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut data = format!(
            "{}{}{}{}{}{}\0",
            if self.fixed && self.interval == crate::pace::DEFAULT {
                "+"
            } else {
                ""
            },
            self.interval,
            if self.criu { " criu" } else { "" },
            self.request.header(),
            self.meta.header(),
            self.environment
                .as_ref()
                .map(|s| format!(" {s}"))
                .unwrap_or_default()
        )
        .into_bytes();
        for arg in &self.args {
            data.extend_from_slice(arg.as_encoded_bytes());
            data.push(0);
        }
        data
    }
}

/// The engine that this worker runs a job under, in place of the one that its
/// submission implies, and why on the next line. Only the drain writes it.
pub const ENGINE: &str = "engine";
const CRIU: &str = "criu";
const NO_ENGINE: &str = "none";

/// The other engine that the job in DIR runs under, if its worker chose one.
pub fn engine(dir: &Path) -> Option<&'static str> {
    match crate::jobs::read(dir, ENGINE).lines().next() {
        Some(CRIU) => Some(CRIU),
        Some(NO_ENGINE) => Some(NO_ENGINE),
        _ => None,
    }
}

/// Why the worker runs the job in DIR under another engine, if it does.
pub fn engine_reason(dir: &Path) -> Option<String> {
    let chosen = crate::jobs::read(dir, ENGINE);
    Some(chosen.split_once('\n')?.1.to_owned())
}

/// The job in DIR as this worker runs it, which is not as submitted if
/// DMTCP cannot save its program.
pub fn load(dir: &Path) -> Result<Submission> {
    let mut job = decode(&read_job_file(&dir.join("command"))?)?;
    match engine(dir) {
        Some(CRIU) => job.criu = true,
        Some(_) => job.interval = 0,
        None => {}
    }
    job.meta.rerun |= dir.join(crate::rerun::RERUN).exists();
    Ok(job)
}

/// The most a submission may hold, far more than a command line can.
const MAX_PAYLOAD: u64 = 16 << 20;

pub fn payload() -> Result<Vec<u8>> {
    read_payload(io::stdin().lock())
}

fn read_payload(mut input: impl Read) -> Result<Vec<u8>> {
    let mut header = [0; 8];
    input.read_exact(&mut header)?;
    let length = u64::from_be_bytes(header);
    if length > MAX_PAYLOAD {
        return Err("submission too large".into());
    }
    let mut data = Vec::new();
    input.take(length + 1).read_to_end(&mut data)?;
    if data.len() as u64 != length {
        return Err("truncated submission".into());
    }
    Ok(data)
}
pub fn enqueue(data: &[u8], upload: Option<&str>) -> Result<String> {
    store(data, upload, None, None)
}

/// A job from a scheduler.
#[derive(Clone, Copy)]
pub struct Delivery<'a> {
    pub id: &'a str,
    /// The origin of its inputs, if the scheduler is about to drop them.
    pub keeps: Option<&'a str>,
}

pub fn store(
    data: &[u8],
    upload: Option<&str>,
    route: Option<(&str, bool, &str)>,
    delivery: Option<Delivery>,
) -> Result<String> {
    let mut job = decode(data)?;
    if route.is_none() {
        let meta = &job.meta;
        if meta.array.is_some() || !meta.params.is_empty() || !meta.after.is_empty() {
            return Err("arrays, sweeps and dependencies need a scheduler".into());
        }
        crate::select::admit(&job, delivery.is_some())?;
    }
    // A drain from before these reads the commands of all queued jobs, and
    // would not know the fields. A scheduler has none, and delivers the job
    // from its command.
    let expected_disk = std::mem::take(&mut job.request.expected_disk);
    let rerun = route.is_none() && std::mem::take(&mut job.meta.rerun);
    let encoded;
    let data = if expected_disk > 0 || rerun {
        encoded = job.encode();
        &encoded
    } else {
        data
    };
    let args = job.args;
    let root = root();
    let pending = root.join("pending");
    if !pending.is_dir() {
        return Err(UNAVAILABLE.into());
    }
    if route.is_some() {
        crate::storage::check(&root, 0)?;
    }
    let lock = File::open(&pending)?;
    lock.lock()?;
    let id = format!(
        "q-{:020}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let given = delivery.map(|d| d.id).or(route.map(|r| r.2));
    let id = given.map_or(id, str::to_owned);
    let dir = root.join(&id);
    // A delivery that its scheduler's poll voided has lost its input.
    let source = match upload {
        Some(token) => {
            if !is_token(token) {
                return Err("invalid upload token".into());
            }
            let source = root.join(format!(".upload-{token}"));
            if !source.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                return Err("missing upload directory".into());
            }
            Some(source)
        }
        None => None,
    };
    // The scheduler normally removes a copy this worker handed back, but a
    // lost connection can leave it behind for a later delivery.
    if delivery.is_some()
        && crate::jobs::read(&dir, "result") == WITHDRAWN
        && !pending.join(&id).exists()
        && let Ok(old) = open_job(&dir)
    {
        old.lock()?;
        if dir.exists() {
            crate::reclaim::remove_job(&dir)?;
        }
    }
    fs::create_dir(&dir)?;
    let native = crate::btrfs::use_native(&root)?;
    if let Some(source) = source {
        if route.is_some() && crate::btrfs::native(&source)? {
            crate::btrfs::move_dir(&source, &dir.join("work"))?;
        } else if native {
            crate::btrfs::create(&dir.join("work"), Some(&source))?;
        } else {
            crate::btrfs::move_dir(&source, &dir.join("work"))?;
        }
    } else if native {
        crate::btrfs::create(&dir.join("work"), None)?;
    } else {
        fs::create_dir(dir.join("work"))?;
    }
    // Scheduler inputs are never executed here. Keep them immutable until
    // clean, including after collection renames work to submitted.
    if route.is_some() && native {
        let staging = dir.join("staging");
        fs::rename(dir.join("work"), &staging)?;
        crate::btrfs::snapshot(&staging, &dir.join("work"), true)?;
        crate::btrfs::remove(&staging)?;
    }
    if let Some(env) = job.environment {
        if let Err(error) = crate::nix::prepare(&dir, &env, &args) {
            crate::roots::release(&dir)?;
            return Err(error);
        }
    } else {
        crate::roots::try_protect(&dir, &args);
    }
    // A native tree shares its blocks with the worker's copy of the inputs, so
    // keeping that costs nothing until the job changes or removes them.
    if let Some(origin) = delivery.and_then(|d| d.keeps).filter(|_| native) {
        publish(&dir, crate::scheduler::KEEPS, origin.as_bytes())?;
    }
    publish(
        &dir,
        "input_bytes",
        crate::jobs::size(&dir.join("work")).to_string().as_bytes(),
    )?;
    publish(
        &dir,
        "priority",
        if job.meta.priority.is_empty() {
            b"normal"
        } else {
            job.meta.priority.as_bytes()
        },
    )?;
    if expected_disk > 0 {
        let bytes = expected_disk.to_string();
        publish(&dir, crate::jobs::EXPECTED_DISK, bytes.as_bytes())?;
    }
    if rerun {
        let record = crate::rerun::Record::default().encode();
        publish(&dir, crate::rerun::RERUN, record.as_bytes())?;
    }
    publish(&dir, "command", data)?;
    File::open(root)?.sync_all()?;
    if let Some((target, wake, _)) = route {
        publish(
            &dir,
            "target",
            format!("{target} {}", u8::from(wake)).as_bytes(),
        )?;
        publish(
            &dir,
            "route",
            format!("{target} {}", u8::from(wake)).as_bytes(),
        )?;
        return Ok(id);
    }
    if delivery.is_some() {
        publish(&dir, "delivery", upload.ok_or("expected input")?.as_bytes())?;
    }
    fs::hard_link(dir.join("command"), pending.join(&id))?;
    lock.sync_all()?;
    Ok(id)
}

/// The result of a job a draining worker handed back to its scheduler.
pub const WITHDRAWN: &str = "withdrawn";

/// The marker of a drain that someone asked for.
const DRAINING: &str = "draining";

/// A draining worker finishes the jobs it has started and starts no others,
/// because someone asked it to or because it waits to reboot.
pub fn draining(root: &Path) -> bool {
    Starts::read(root) != Starts::All
}

/// A running job that a reboot would lose.
pub struct Exposed {
    pub id: String,
    /// It takes checkpoints, but none is complete.
    pub checkpointed: bool,
}

/// The running jobs that a reboot would lose, under the pending lock.
pub fn exposed(root: &Path) -> Result<Vec<Exposed>> {
    Ok(queued(root)?
        .into_iter()
        .filter(|job| job.lock.is_none())
        .filter(|job| {
            !job.job.outlasts_stops()
                || (job.job.interval != 0 && !crate::jobs::restorable(&root.join(&job.id)))
        })
        .map(|job| Exposed {
            id: job.id,
            checkpointed: job.job.interval != 0,
        })
        .collect())
}

/// A drain that has no jobs left becomes a manual pause, which lasts until
/// someone resumes the worker. The caller holds the pending lock. Returns
/// whether the drain ended.
fn end_drain(root: &Path) -> Result<bool> {
    if !root.join(DRAINING).exists() || !ids(&root.join("pending"))?.is_empty() {
        return Ok(false);
    }
    publish(root, "paused", b"")?;
    fs::remove_file(root.join(DRAINING))?;
    File::open(root)?.sync_all()?;
    Ok(true)
}

/// End a drain that has no jobs left, under the pending lock.
fn settle_drain(root: &Path) -> Result<bool> {
    if !root.join(DRAINING).exists() {
        return Ok(false);
    }
    let pending = File::open(root.join("pending"))?;
    pending.lock()?;
    end_drain(root)
}

/// Whether a job has run here. A retry reruns in the job's own working
/// tree, so it stays with its worker.
pub fn begun(dir: &Path) -> bool {
    dir.join("started").exists() || dir.join("retries").exists()
}

/// Discard what an interrupted delivery of job ID with receipt KEY left
/// behind, if it never reached the queue, so that its scheduler can place
/// the job again. The pending lock orders this against the delivery
/// itself, which then fails for lack of its staged input. Only the staged
/// input or a partial copy shows that this queue saw the delivery at all.
/// Without either, say an empty queue mounted in place of the real one,
/// the worker cannot tell, so the scheduler keeps the assignment.
pub fn void(id: &str, key: &str) -> Result<bool> {
    let root = root();
    let pending = File::open(root.join("pending"))?;
    pending.lock()?;
    let dir = root.join(id);
    let stored = root.join("pending").join(id).exists() || dir.join("result").exists();
    if stored && crate::jobs::read(&dir, "delivery") == key {
        return Ok(false);
    }
    let upload = root.join(format!(".upload-{key}"));
    let partial = !stored && dir.symlink_metadata().is_ok();
    let staged = upload.symlink_metadata().is_ok();
    if !partial && !staged {
        return Ok(false);
    }
    if partial {
        crate::roots::release(&dir)?;
        crate::btrfs::remove(&dir)?;
    }
    if staged {
        crate::btrfs::remove(&upload)?;
    }
    File::open(&root)?.sync_all()?;
    Ok(true)
}

/// Remove an unstarted delivery from the queue, so that its scheduler can
/// place it elsewhere: while this worker drains, once it has failed to
/// start the job, or when the scheduler REQUESTED it for another worker.
/// The pending lock orders this against claims and cancellation. A paused
/// job stays until it is resumed.
pub fn withdraw(id: &str, requested: bool) -> Result<bool> {
    let root = root();
    let dir = root.join(id);
    if !requested && !draining(&root) && !dir.join("unstartable").exists() {
        return Ok(false);
    }
    let pending = File::open(root.join("pending"))?;
    pending.lock()?;
    if !root.join("pending").join(id).exists()
        || begun(&dir)
        || ["result", "cancel", "paused"]
            .iter()
            .any(|name| dir.join(name).exists())
    {
        return Ok(false);
    }
    // A drain holds this lock from claiming a job until it finishes.
    let job = open_job(&dir)?;
    if job.try_lock().is_err() {
        return Ok(false);
    }
    finish(&root, id, WITHDRAWN)?;
    end_drain(&root)?;
    Ok(true)
}

/// Add MESSAGE from compute to the log of the job in DIR, beside the job's own
/// output.
pub fn note(dir: &Path, message: &str) {
    if let Ok(mut log) = open_job_file(
        &dir.join("log"),
        OpenOptions::new().create(true).append(true),
    ) {
        let _ = writeln!(log, "compute: {message}");
    }
}

/// TIME in nanoseconds since the epoch, as job files keep it.
pub fn nanos(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH).map_or(0, |t| t.as_nanos())
}

pub fn ids(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if is_id(&name) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

// Publish the result before forgetting the job, so a crash cannot replay it.
fn finish(root: &Path, id: &str, result: &str) -> Result<()> {
    let dir = root.join(id);
    if !dir.join("result").exists() {
        conclude(&dir, result)?;
    }
    crate::roots::release(&dir)?;
    let pending = root.join("pending");
    remove_if_exists(&pending.join(id))?;
    File::open(&pending)?.sync_all()?;
    Ok(())
}

pub fn cancel(id: &str) -> Result<()> {
    let root = root();
    let dir = root.join(id);
    if scheduling() {
        // The array of a job that is still being submitted would seem to have
        // finished, since the elements to come look like removed ones.
        drop(crate::batch::lock(&root)?);
    }
    if !dir.join("command").exists() {
        return Err("unknown job".into());
    }
    if dir.join("result").exists() {
        return Err("job already finished".into());
    }
    if dir.join("route").exists() {
        let lock = open_job(&dir)?;
        lock.try_lock()
            .map_err(|_| "dispatch in progress, check status before cancelling")?;
        if dir.join("assigned").exists() {
            return Err("assignment changed, retry cancellation".into());
        }
        if dir.join("route").exists() {
            conclude(&dir, "cancelled")?;
            crate::scheduler::close(&dir, id)?;
            println!("{id}  cancelled");
            return Ok(());
        }
    }
    publish(&dir, "cancel", b"")?;
    {
        let pending = File::open(root.join("pending"))?;
        pending.lock()?;
        let worker = open_job(&dir)?;
        // An unstarted job, or any job without a running worker, ends here.
        if worker.try_lock().is_ok() {
            finish(&root, id, "cancelled")?;
            end_drain(&root)?;
        }
    }
    // Otherwise the worker stops the running job.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !dir.join("result").exists() {
        if Instant::now() >= deadline {
            return Err("cancellation requested, but the worker has not stopped the job".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!(
        "{id}  {}",
        String::from_utf8_lossy(&read_job_file(&dir.join("result"))?)
    );
    Ok(())
}

pub fn pause(mode: Option<&str>) -> Result<()> {
    let root = root();
    if !available() {
        return Err(UNAVAILABLE.into());
    }
    // A drain could otherwise end just after a resume and pause the queue.
    let pending = File::open(root.join("pending"))?;
    pending.lock()?;
    if let Some(mode) = mode {
        publish(&root, "paused", mode.as_bytes())?;
        if mode == "--gpu" {
            println!("GPU pause requested. Check the job log for GPU release.");
        } else {
            println!("Queue paused. A running checkpointed job stops after a new checkpoint.");
        }
    } else {
        match crate::reboot::call_off(&root)? {
            Some(Phase::Waiting) => println!("The worker does not reboot for its update now."),
            Some(Phase::Leaving) => println!("The worker already reboots for its update."),
            None => {}
        }
        for marker in ["paused", DRAINING] {
            remove_if_exists(&root.join(marker))?;
        }
        File::open(&root)?.sync_all()?;
        if automatic_pause().is_some() {
            println!("Manual pause cleared. Automatic pause still active.");
        } else {
            println!("Queue resumed");
        }
    }
    Ok(())
}

pub fn drain_worker() -> Result<()> {
    let root = root();
    if !available() {
        return Err(UNAVAILABLE.into());
    }
    let pending = File::open(root.join("pending"))?;
    pending.lock()?;
    publish(&root, DRAINING, b"")?;
    if end_drain(&root)? {
        println!("Queue paused, since it had no jobs to drain.");
    } else {
        println!(
            "Draining. Started jobs finish here, and the scheduler moves queued jobs. The queue then stays paused until resumed."
        );
    }
    Ok(())
}

pub fn status(name: Option<&str>) -> Result<()> {
    let root = root();
    settle_drain(&root)?;
    let paused = paused(&root);
    if draining(&root) && name.is_none() {
        println!(
            "Queue draining{}",
            if crate::reboot::pending(&root) {
                " (for a reboot)"
            } else {
                ""
            }
        );
    }
    if paused && name.is_none() {
        let cause = pause_cause(&root).map_or_else(String::new, |cause| {
            format!(" ({})", describe_pause(&cause))
        });
        let memory = !root.join("paused").exists()
            && automatic_pause().as_deref() == Some(crate::pressure::MEMORY);
        let only = if memory {
            ", pausing only the jobs chosen to free memory"
        } else {
            ""
        };
        println!("Queue paused{cause}{only}");
    }
    if !scheduling() && name.is_none() && crate::pressure::enabled() {
        println!("Resources: {}", crate::pressure::summary());
    }
    let jobs = match name {
        Some(id) => vec![id.to_owned()],
        None => ids(&root)?,
    };
    for id in jobs {
        let dir = root.join(&id);
        if !dir.join("result").exists()
            && !dir.join("route").exists()
            && !root.join("pending").join(&id).exists()
        {
            if name.is_some() {
                return Err("unknown job".into());
            }
            continue;
        }
        let command = load(&dir)?;
        let result = crate::jobs::state(&dir, command.request.gpu);
        let label = if command.meta.name.is_empty() {
            format!("{:?}", command.args[0])
        } else {
            format!("{:?}", command.meta.name)
        };
        let suffix = command
            .meta
            .index
            .map_or_else(String::new, |i| format!("[{i}]"));
        let description = match &command.meta.description {
            text if text.is_empty() => String::new(),
            text => format!("  {text:?}"),
        };
        println!("{id}  {result}  {label}{suffix}{description}");
    }
    Ok(())
}

pub fn logs(id: &str) -> Result<()> {
    io::copy(
        &mut open_job_file(&root().join(id).join("log"), OpenOptions::new().read(true))?,
        &mut io::stdout(),
    )?;
    Ok(())
}

/// Pending jobs and whether the worker is paused or draining, for host
/// selection. A drain with no jobs left ends first.
pub fn backlog() -> Result<(usize, bool, bool)> {
    let root = root();
    settle_drain(&root)?;
    Ok((
        ids(&root.join("pending"))?.len(),
        paused(&root),
        draining(&root),
    ))
}

pub fn available() -> bool {
    root().join("pending").is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn submission(args: &[&str]) -> Result<Submission> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        decode(&submit("submit", &args)?.job.encode())
    }

    #[test]
    fn disk_request_round_trips_and_includes_three_checkpoint_generations() {
        let job = submission(&[
            "--disk", "1G", "--memory", "2G", "--vram", "3G", "--", "true",
        ])
        .unwrap();
        assert_eq!(crate::storage::budget(&job), (16 << 30).into());
        let plain = submission(&[
            "--disk",
            "1G",
            "--memory",
            "2G",
            "--no-checkpoint",
            "--",
            "true",
        ])
        .unwrap();
        assert_eq!(crate::storage::budget(&plain), (1 << 30).into());
        assert!(submission(&["--disk", "0", "--", "true"]).is_err());
    }

    #[test]
    fn gpu_requests_require_capacity_and_checkpoint_support() {
        let job = submission(&["--vram", "6G", "--", "train"]).unwrap();
        assert!(job.criu && job.request.gpu);
        assert_eq!(job.request.vram, 6 << 30);
        assert!(submission(&["--gpu", "--no-checkpoint", "--", "train"]).is_ok_and(|j| !j.criu));
    }

    #[test]
    fn submissions_record_how_to_checkpoint() {
        let plain = submission(&["--", "true"]).unwrap();
        assert_eq!((plain.interval, plain.criu), (3600, false));
        let criu = submission(&["--criu", "--interval", "60", "--", "nvidia-smi"]).unwrap();
        assert_eq!((criu.interval, criu.criu), (60, true));
        assert_eq!(criu.args, [OsString::from("nvidia-smi")]);
        let off = submission(&["--no-checkpoint", "--", "true"]).unwrap();
        assert_eq!((off.interval, off.criu), (0, false));
        assert!(submission(&["--criu", "--no-checkpoint", "--", "true"]).is_err());
        assert!(submission(&["--criu"]).is_err());
        let args = ["--release-input", "--", "true"].map(OsString::from);
        assert!(submit("submit", &args).is_err());
        let args = ["--input", ".", "--release-input", "--", "true"].map(OsString::from);
        assert!(submit("submit", &args).is_ok_and(|o| o.release));
        let source = "q-01797914845536547937";
        let args = ["--input-from", source, "--release-input", "--", "true"].map(OsString::from);
        assert!(
            submit("submit", &args).is_ok_and(|o| o.fork.as_deref() == Some(source) && o.release)
        );
        let args = ["--input", ".", "--input-from", source, "--", "true"].map(OsString::from);
        assert!(submit("submit", &args).is_err());
        assert!(
            submit(
                "submit",
                &["--input-from", "..", "--", "true"].map(OsString::from)
            )
            .is_err()
        );
        // Only when asked for, since older workers refuse the field.
        assert!(!String::from_utf8_lossy(&plain.encode()).contains("require"));
        let needed = submission(&["--require-checkpoint", "--", "true"]).unwrap();
        assert!(decode(&needed.encode()).unwrap().meta.needs_checkpoint);
        for flag in ["--no-checkpoint", "--no-preflight"] {
            assert!(submission(&["--require-checkpoint", flag, "--", "true"]).is_err());
        }
        // Nor would they know this one, which takes the place of checkpoints.
        assert!(!String::from_utf8_lossy(&plain.encode()).contains("rerun"));
        let again = submission(&["--gpu", "--rerun", "--", "true"]).unwrap();
        assert_eq!((again.interval, again.criu), (0, false));
        assert!(decode(&again.encode()).unwrap().meta.rerun && again.outlasts_stops());
        for other in [
            "--criu",
            "--require-checkpoint",
            "--preflight=3s",
            "--interval=60",
        ] {
            let mut args = vec!["--rerun"];
            args.extend(other.split('='));
            args.extend(["--", "true"]);
            assert!(submission(&args).is_err(), "{other}");
        }
        // Older versions ignore the sign of an interval that the user chose.
        let chosen = submission(&["--interval", "3600", "--", "true"]).unwrap();
        assert!(chosen.encode().starts_with(b"+3600\0"));
        assert!(decode(&chosen.encode()).unwrap().fixed && criu.fixed && !plain.fixed);
        assert!(plain.encode().starts_with(b"3600\0"));
        // Older workers wrote the interval alone.
        assert!(decode(b"3600\0true\0").is_ok_and(|s| !s.criu));
    }

    #[test]
    fn errors_say_what_is_wrong_with_the_options() {
        let refused = |line: &str| {
            let args = line.split(' ').chain(["--", "true"]);
            let refused = submission(&args.collect::<Vec<_>>()).err();
            refused.unwrap().to_string()
        };
        let source = "--input-from q-00000000000000000001";
        for option in ["--array 1-2", "--input .", "--host desk", source] {
            let (flag, _) = option.split_once(' ').unwrap();
            let why = format!("{flag} can be given only once");
            assert_eq!(refused(&format!("{option} {option}")), why);
        }
        for line in ["--flake .#a --flake .#a", "--devshell . --package .#a"] {
            assert!(refused(line).starts_with("use only one of"), "{line}");
        }
        for line in ["--retries x", "--interval 0", "--memory 1X"] {
            let (flag, value) = line.split_once(' ').unwrap();
            let why = format!("invalid value '{value}' for {flag}: ");
            assert!(refused(line).starts_with(&why), "{}", refused(line));
        }
        for line in [
            "--interval 60 --no-checkpoint",
            "--no-checkpoint --interval 60",
        ] {
            assert_eq!(refused(line), "use either --interval or --no-checkpoint");
        }
        assert!(refused("--checkpoint auto").starts_with("unknown option --checkpoint"));
        // Later values replace earlier ones, and a name can be any text.
        let job = submission(&["--name", "a", "--name", "--wake", "--", "true"]).unwrap();
        assert_eq!(job.meta.name, "--wake");
    }

    #[test]
    fn a_worker_can_run_a_job_under_another_engine() {
        let dir = std::env::temp_dir().join(format!("compute-engine-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let job = submission(&["--interval", "60", "--", "true"]).unwrap();
        fs::write(dir.join("command"), job.encode()).unwrap();
        let ran = || {
            let job = load(&dir).unwrap();
            (job.interval, job.criu)
        };
        assert_eq!((ran(), engine_reason(&dir)), ((60, false), None));
        fs::write(dir.join(ENGINE), "criu\nit is static").unwrap();
        assert_eq!(ran(), (60, true));
        assert_eq!(engine_reason(&dir).as_deref(), Some("it is static"));
        fs::write(dir.join(ENGINE), "none\nit is static").unwrap();
        assert_eq!(ran(), (0, false));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_preflight_is_recorded_only_when_chosen() {
        let default = submission(&["--", "true"]).unwrap();
        // Workers from before preflights would reject the field.
        assert!(!String::from_utf8_lossy(&default.encode()).contains("preflight"));
        assert_eq!(default.meta.preflight, None);
        assert!(!default.meta.notify);
        let told = submission(&["--notify", "--", "true"]).unwrap();
        assert!(decode(&told.encode()).unwrap().meta.notify);
        for (flags, seconds) in [(&["--preflight", "2m"][..], 120), (&["--no-preflight"], 0)] {
            let args: Vec<_> = flags.iter().chain(&["--", "true"]).copied().collect();
            let chosen = submission(&args).unwrap();
            assert_eq!(chosen.meta.preflight, Some(seconds));
            assert_eq!(
                decode(&chosen.encode()).unwrap().meta.preflight,
                Some(seconds)
            );
        }
        assert!(submission(&["--no-checkpoint", "--preflight", "1m", "--", "true"]).is_err());
        assert!(submission(&["--no-checkpoint", "--no-preflight", "--", "true"]).is_ok());
    }

    #[test]
    fn a_submission_is_its_announced_length_and_bounded() {
        let framed = |length: u64, body: &[u8]| [&length.to_be_bytes()[..], body].concat();
        assert_eq!(read_payload(&framed(3, b"abc")[..]).unwrap(), b"abc");
        assert!(read_payload(&framed(4, b"abc")[..]).is_err());
        assert!(read_payload(&framed(2, b"abc")[..]).is_err());
        assert!(read_payload(&framed(MAX_PAYLOAD + 1, b"")[..]).is_err());
    }

    #[test]
    fn job_files_never_lead_through_a_planted_symlink() {
        use std::os::unix::fs::symlink;
        let dir = env::temp_dir().join(format!("compute-planted-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        fs::write(&target, "kept").unwrap();
        symlink(&target, dir.join(".result.tmp")).unwrap();
        symlink(&target, dir.join("log")).unwrap();
        publish(&dir, "result", b"done").unwrap();
        note(&dir, "message");
        let kept = fs::read_to_string(&target).unwrap();
        let result = fs::read_to_string(dir.join("result")).unwrap();
        let followed = read_job_file(&dir.join("log")).is_ok();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(kept, "kept");
        assert_eq!(result, "done");
        assert!(!followed);
    }
}
