//! One durable FIFO per worker. A pending link survives until the result is durable.
use std::cell::Cell;
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::reboot::Phase;
use crate::{program::Obstacle, storage::Space, supervise};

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

// Not every architecture shares the generic value.
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64"
))]
pub const O_NOFOLLOW: i32 = 0o100_000;
#[cfg(not(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64"
)))]
pub const O_NOFOLLOW: i32 = 0o400_000;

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
/// Marks a running job chosen to free memory. It reads "suspended" once
/// the job waits in memory, which frees nothing.
pub const EVICT: &str = "evict";
/// A copy of a running job's tree asks the job's drain to freeze it by
/// locking this file, which holds the request's token.
pub const FREEZE: &str = "freeze";
/// The drain answers a freeze request with its token here, or with the
/// token after REFUSED, and removes the answer once the job runs again.
pub const FROZEN: &str = "frozen";
const REFUSED: &[u8] = b"refused ";
/// The longest a copy may keep a job frozen.
const LONGEST_FREEZE: Duration = Duration::from_secs(600);
/// When a chosen job last freed its memory, in milliseconds.
const EVICTED: &str = "evicted";
/// Marks a job that outgrew the size it was expected to have, and so needs
/// the worker to itself like a job of unknown size. It reads "waiting" while
/// the job waits for that.
const OUTGROWN: &str = "outgrown";
/// The RAM kept for a job that has grown past its expected size.
const KEPT: &str = "kept_memory";
const WAITING: &[u8] = b"waiting";
/// How long the worker waits after freeing memory before it chooses more
/// jobs, so that the monitor's readings catch up.
const SETTLE: Duration = Duration::from_secs(10);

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

// Shared by x86, Arm, RISC-V and PowerPC.
pub const O_NONBLOCK: i32 = 0o4000;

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

pub fn read_job_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    open_job_file(path, OpenOptions::new().read(true))?.read_to_end(&mut data)?;
    Ok(data)
}

pub fn read_job_text(path: &Path) -> io::Result<String> {
    String::from_utf8(read_job_file(path)?).map_err(io::Error::other)
}

/// Sync a directory that a job can replace with a symlink or a FIFO.
pub fn sync_job_dir(path: &Path) -> io::Result<()> {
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
    dir.sync_all()
}

/// Seconds since the Unix epoch, as recorded in job files.
pub fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |t| t.as_secs())
        .to_string()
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
    match fs::remove_file(&tmp) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    fs::rename(tmp, dir.join(name))?;
    File::open(dir)?.sync_all()
}

/// Point the symlink NAME in DIR at TARGET, atomically and durably.
pub fn repoint(dir: &Path, name: &str, target: &Path) -> io::Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    match fs::remove_file(&tmp) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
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
        match flag {
            "--" => break,
            "--array" if sweep => return Err("a sweep takes --param in place of --array".into()),
            "--param" if !sweep => return Err("--param is for compute sweep".into()),
            "--after" | "--after-all" | "--array" | "--param" | "--name" | "--description"
            | "--priority" | "--retries" | "--time-limit" | "--preflight" => job
                .meta
                .set(&flag[2..], value()?.to_str().ok_or_else(usage)?)?,
            "--criu" => job.criu = true,
            "--devshell" | "--flake" | "--package" if nix.is_none() => {
                nix = Some((flag[2..].to_owned(), value()?.clone()))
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
            "--no-checkpoint" => job.interval = 0,
            "--no-preflight" => job.meta.preflight = Some(0),
            "--notify" => job.meta.notify = true,
            "--checkpoint" if value()? == "auto" => {}
            "--require-checkpoint" => job.meta.needs_checkpoint = true,
            "--rerun" => job.meta.rerun = true,
            "--interval" => {
                job.interval = value()?
                    .to_str()
                    .ok_or_else(usage)?
                    .parse::<std::num::NonZeroU32>()?
                    .get();
                job.fixed = true;
            }
            "--disk" | "--cpus" | "--memory" | "--threads" | "--vram" => job
                .request
                .set(&flag[2..], value()?.to_str().ok_or_else(usage)?)?,
            _ => return Err(format!("unknown option {flag}\n{}", usage()).into()),
        }
    }
    if input.is_some() && fork.is_some() {
        return Err("use either --input or --input-from".into());
    }
    if release && input.is_none() && fork.is_none() {
        return Err("--release-input needs --input or --input-from".into());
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
        Some(token) if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) => {
            return Err("invalid upload token".into());
        }
        Some(token) => {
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
        && let Ok(old) = File::open(&dir)
    {
        old.lock()?;
        if dir.exists() {
            crate::btrfs::remove(&dir)?;
        }
    }
    fs::create_dir(&dir)?;
    let native = crate::btrfs::use_native(&root)?;
    if let Some(source) = source {
        if route.is_some() && crate::btrfs::native(&source)? {
            fs::rename(source, dir.join("work"))?;
        } else if native {
            crate::btrfs::create(&dir.join("work"), Some(&source))?;
        } else {
            fs::rename(source, dir.join("work"))?;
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

enum Outcome {
    Finished(String),
    // Stopped after a checkpoint. The job stays pending and resumes later.
    Paused,
    // Compute failed before the job could run in this attempt.
    NotStarted(String),
}

fn finished(status: ExitStatus) -> Outcome {
    Outcome::Finished(if status.success() {
        "completed".into()
    } else {
        format!("failed ({status})")
    })
}

fn automatic_pause() -> Option<Vec<u8>> {
    if scheduling() {
        return None;
    }
    crate::pressure::pause()
        .filter(|pause| pause != b"--gpu" || env::var("COMPUTE_SLOT").as_deref() == Ok("gpu"))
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
/// pause holds the queue or the job as well. While the monitor itself holds all
/// jobs, it says so only if memory is what is short.
fn gpu_wanted(root: &Path) -> bool {
    env::var("COMPUTE_SLOT").as_deref() != Ok("cpu")
        && (manual_pause(root).as_deref() == Some(b"--gpu") || crate::pressure::wants_gpu())
}

/// Whether the monitor or the queue-wide MANUAL pause parks GPU jobs only.
pub fn gpu_paused(manual: Option<Vec<u8>>) -> bool {
    gpu_only(manual.as_deref(), automatic_pause().as_deref())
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

fn mirror_pause(root: &Path, mirrored: &mut Option<Option<Vec<u8>>>) -> io::Result<()> {
    let Some(runtime) = crate::shutdown::runtime() else {
        return Ok(());
    };
    let manual = manual_pause(root);
    if mirrored.as_ref() == Some(&manual) {
        return Ok(());
    }
    match &manual {
        Some(mode) => publish(&runtime, MIRRORED_PAUSE, mode)?,
        None => match fs::remove_file(runtime.join(MIRRORED_PAUSE)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        },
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
/// that have not started and those that the worker chose to free it.
pub fn pause_holds(root: &Path, dir: &Path) -> bool {
    pause_wanted(root, dir) || (!dir.join("started").exists() && paused(root))
}

/// Whether a running job should pause.
fn pause_wanted(root: &Path, dir: &Path) -> bool {
    Pause::read(root, dir).is_some()
}

/// How a running job should pause.
#[derive(Debug, PartialEq)]
struct Pause {
    /// Only its GPU state leaves the device.
    gpu: bool,
    /// The worker chose it to free memory.
    evicting: bool,
}

impl Pause {
    /// Read each source once. A pause can lift at any moment, and a second
    /// reading that misses it would make a GPU pause look like a full one,
    /// which checkpoints and stops the job.
    fn read(root: &Path, dir: &Path) -> Option<Self> {
        Self::under(dir, manual_pause(root).as_deref())
    }

    /// The same under the queue-wide MANUAL pause, for a process that cannot
    /// read the queue.
    fn under(dir: &Path, manual: Option<&[u8]>) -> Option<Self> {
        Self::decide(
            dir.join("paused").exists() || outgrown(dir),
            manual,
            automatic_pause().as_deref(),
            || dir.join(EVICT).exists(),
        )
    }

    /// Combine a pause of this JOB alone, the queue-wide MANUAL pause and the
    /// monitor's AUTOMATIC one. A pause for memory alone stops only the jobs
    /// the worker chose to free it.
    fn decide(
        job: bool,
        manual: Option<&[u8]>,
        automatic: Option<&[u8]>,
        chosen: impl FnOnce() -> bool,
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
        })
    }
}

/// Why the job in DIR should not take the GPU now, under the MANUAL pause that
/// its drain mirrors.
pub fn hold(dir: &Path, manual: Option<Vec<u8>>) -> Option<String> {
    Pause::under(dir, manual.as_deref())
        .map(|pause| if pause.gpu { "GPU paused" } else { "paused" }.to_owned())
}

/// A running job that the worker could pause to free memory.
#[derive(Debug)]
pub struct Candidate {
    pub id: String,
    /// The memory it holds, or what it requested before a measurement. The
    /// shortfall already counts its page cache as free.
    pub memory: u64,
    pub rank: u8,
    /// Whether pausing it frees its memory through a checkpoint.
    pub frees: bool,
    pub chosen: bool,
    /// How large its next image may be, which is what saving and restoring it
    /// costs.
    pub image: u64,
    /// The disk space without which nobody would try to save it.
    pub space: u64,
    /// When it first started, in seconds since the epoch.
    pub started: u64,
}

/// Whether two amounts are so close that something else should decide.
fn alike(a: u64, b: u64) -> bool {
    a.max(b) - a.min(b) <= a.max(b) / 5
}

/// Choose the running jobs to pause to free SHORTFALL bytes, with DISK bytes
/// free for their images. Jobs already chosen count first. Checkpointed jobs
/// that fit on the disk follow, lowest priority first, taking the one that
/// covers the rest with the smallest image, or else the largest job. Of
/// several whose images are much the same, the one that started last goes, so
/// that the others finish. One that does not fit beside the images of others
/// waits for them. If all that cannot cover it, every other job is suspended
/// to stop its growth.
pub fn victims(jobs: &[Candidate], shortfall: u64, disk: u64) -> Vec<&str> {
    let (mut chosen, mut rest): (Vec<&Candidate>, Vec<_>) = jobs.iter().partition(|j| j.chosen);
    let saved = || chosen.iter().filter(|j| j.frees);
    let mut need = shortfall.saturating_sub(saved().map(|j| j.memory).sum());
    let images = saved().map(|j| j.image).sum();
    // What they have written so far is no longer free. It is again once they
    // are complete, if each replaces an older image.
    let later = disk.saturating_add(images);
    let mut disk = disk.saturating_sub(images);
    while need > 0 {
        let saving = chosen.iter().any(|j| j.frees);
        // How large an image gets is only a guess, which must not stop the
        // first. But a DMTCP job does not survive one that fills the disk.
        let fits = |j: &&&Candidate| j.frees && j.space < disk && (j.image < disk || !saving);
        let lowest = rest.iter().filter(fits).map(|j| j.rank).max();
        // While images are being written, the drains of other jobs would still
        // find space for theirs, and all would run out of it together. Those
        // wait for their turn, and no more important job stops in their place
        // if they can cover the rest.
        let waits = |j: &&&Candidate| j.frees && j.space < later && !fits(j);
        let waiting = rest.iter().filter(waits);
        let less = waiting.filter(|j| lowest.is_none_or(|rank| j.rank > rank));
        if less.map(|j| j.memory).sum::<u64>() >= need {
            break;
        }
        let Some(lowest) = lowest else {
            chosen.extend(rest.iter().filter(|j| !waits(j)));
            break;
        };
        let mut group: Vec<&Candidate> = rest
            .iter()
            .filter(fits)
            .filter(|j| j.rank == lowest)
            .copied()
            .collect();
        prefer(&mut group, |j| j.image < disk);
        if prefer(&mut group, |j| j.memory >= need) {
            let least = group.iter().map(|j| j.image).min().unwrap_or(0);
            group.retain(|j| alike(j.image, least));
        } else {
            // A smaller one could mean that yet another has to stop.
            let most = group.iter().map(|j| j.memory).max();
            group.retain(|j| Some(j.memory) == most);
        }
        let job = group.into_iter().max_by_key(|j| j.started);
        let job = job.expect("a job of the lowest rank");
        need = need.saturating_sub(job.memory);
        disk = disk.saturating_sub(job.image);
        rest.retain(|j| j.id != job.id);
        chosen.push(job);
    }
    chosen.into_iter().map(|j| j.id.as_str()).collect()
}

/// Leave only the jobs in GROUP for which GOOD holds, and return whether
/// there are any. Otherwise leave them all.
fn prefer(group: &mut Vec<&Candidate>, good: impl Fn(&Candidate) -> bool) -> bool {
    let any = group.iter().any(|j| good(j));
    group.retain(|j| !any || good(j));
    any
}

/// Whether host memory cannot take the GPU state of the job in DIR with
/// REQUEST now. A dump moves it there first, so the job's supervisor would
/// refuse to save it.
fn gpu_state_stays(dir: &Path, request: &crate::resources::Request) -> bool {
    !dir.join(GPU_PARKED).exists() && crate::resources::parking_room(parking(dir, request)).is_err()
}

/// Mark the running jobs that should pause to free SHORTFALL bytes. Each
/// job's drain then pauses its own.
fn choose_victims(root: &Path, shortfall: u64) -> Result<()> {
    let disk = crate::storage::available(root)?;
    let guard = File::open(root.join("pending"))?;
    guard.lock()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let freed = crate::jobs::read(root, EVICTED)
        .parse::<u128>()
        .unwrap_or(0);
    if now.saturating_sub(freed) < SETTLE.as_millis() {
        return Ok(());
    }
    let mut jobs = Vec::new();
    for id in ids(&root.join("pending"))? {
        let dir = root.join(&id);
        match File::open(&dir)?.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {}
            Ok(()) => continue,
            Err(e) => return Err(e.into()),
        }
        if !dir.join("cores").exists() || dir.join("paused").exists() {
            continue;
        }
        let job = load(&dir)?;
        let measured = crate::jobs::read(&dir, crate::jobs::HELD)
            .parse()
            .unwrap_or(0);
        let memory = if measured > 0 {
            measured
        } else {
            job.request.ram()
        };
        let mark = fs::read(dir.join(EVICT)).ok();
        let last = crate::jobs::checkpoint(&dir);
        // The drain of one that is already chosen says if it cannot be saved.
        let stuck = mark.is_none() && gpu_state_stays(&dir, &job.request);
        jobs.push(Candidate {
            memory,
            rank: rank(&dir),
            frees: job.interval != 0 && mark.as_deref() != Some(b"suspended") && !stuck,
            chosen: mark.is_some(),
            image: crate::jobs::next_image(&dir, last, memory),
            space: crate::storage::to_save(&job, last.0),
            started: crate::jobs::read(&dir, "started_at").parse().unwrap_or(0),
            id,
        });
    }
    for id in victims(&jobs, shortfall, disk) {
        let dir = root.join(id);
        if !dir.join(EVICT).exists() {
            publish(&dir, EVICT, b"")?;
        }
    }
    Ok(())
}

/// Whether the job in DIR outgrew its expected size and waits for the other
/// jobs to end.
pub fn outgrown(dir: &Path) -> bool {
    read_job_file(&dir.join(OUTGROWN)).is_ok_and(|state| state == WAITING)
}

/// A running job, as those beside it see it.
struct Neighbor {
    id: String,
    /// The host memory kept for it.
    kept: u64,
    /// It could outgrow its expected size, and keeps its memory while it
    /// waits, since it has no checkpoints.
    stays: bool,
}

/// How much a job that may outgrow its expected size can hold beside OTHERS.
/// Of the memory still AVAILABLE and that already TAKEN by jobs, it may use
/// what is kept for none of them. If several jobs that stay in memory filled
/// the worker together, none could go on, so all but the largest leave half
/// of the worker.
fn room(job: &Neighbor, others: &[Neighbor], available: u64, taken: u64) -> u64 {
    let kept = |sum: u64, job: &Neighbor| sum.saturating_add(job.kept);
    let requested = others.iter().fold(job.kept, kept);
    let unclaimed = crate::resources::unreserved(available, requested, taken);
    let first = !job.stays
        || others
            .iter()
            .all(|other| !other.stays || (other.kept, &job.id) < (job.kept, &other.id));
    job.kept.saturating_add(if first {
        unclaimed
    } else {
        unclaimed.saturating_sub(available.saturating_add(taken) / 2)
    })
}

/// Keep the job in DIR, whose size only earlier runs tell, from taking the
/// memory kept for others. It may use what nobody has claimed, and what it
/// grows into is kept for it from then on, so that no later job takes it.
/// Past that the kernel slows it down, and here it pauses until it can run
/// alone. That frees its memory if it has checkpoints, and otherwise ends
/// its growth.
fn contain(root: &Path, dir: &Path, group: &crate::resources::Budget) -> Result<()> {
    use crate::resources::{gib, held, unslowed_memory, with_headroom};
    if dir.join(OUTGROWN).exists() {
        return Ok(group.brake(None)?);
    }
    let guard = File::open(root.join("pending"))?;
    guard.lock()?;
    let (mut own, mut others) = (None, Vec::new());
    for Queued { id, job, lock } in queued(root)? {
        if lock.is_some() {
            continue;
        }
        let other = root.join(&id);
        let request = expected(&other, &job.request);
        let neighbor = Neighbor {
            id,
            kept: request.host_memory(),
            stays: job.interval == 0 && request.may_outgrow(),
        };
        if other == dir {
            own = Some((neighbor, request.ram()));
        } else {
            others.push(neighbor);
        }
    }
    let Some((job, ram)) = own else {
        return Ok(());
    };
    let holding = group.held();
    let room = (!others.is_empty()).then(|| room(&job, &others, unslowed_memory(), held()));
    group.brake(room)?;
    if room.is_none_or(|room| holding < room / 10 * 9) {
        // Room to park its GPU state is kept beside this.
        let most = room.unwrap_or(u64::MAX).saturating_sub(job.kept - ram);
        let grown = crate::jobs::own(dir, group).map_or(0, |own| with_headroom(own).min(most));
        // Publishing syncs the disk, so follow in steps.
        if grown >= ram.saturating_add(16 << 20) {
            publish(dir, KEPT, grown.to_string().as_bytes())?;
        }
        return Ok(());
    }
    // Under the lock, so that no further job starts meanwhile.
    publish(dir, OUTGROWN, WAITING)?;
    group.brake(None)?;
    note(
        dir,
        &format!(
            "holds {}, more than its earlier runs, and other jobs need the rest, \
             so it waits to run alone",
            gib(holding)
        ),
    );
    Ok(())
}

/// Let the waiting job in DIR go on once the others have ended. If they all
/// wait too, the one that holds the most goes first, since what the rest
/// hold is out of its reach.
fn let_go(root: &Path, dir: &Path) -> Result<()> {
    let guard = File::open(root.join("pending"))?;
    guard.lock()?;
    let holds = |dir: &Path| {
        crate::jobs::read(dir, crate::jobs::HELD)
            .parse::<u64>()
            .unwrap_or(0)
    };
    let own = holds(dir);
    let first = queued(root)?.iter().all(|other| {
        let path = root.join(&other.id);
        other.lock.is_some()
            || path == dir
            || (outgrown(&path) && (holds(&path), dir) < (own, &path))
    });
    if first && !survey(root)?.returning(root) {
        publish(dir, OUTGROWN, b"")?;
    }
    Ok(())
}

/// The result of a job a draining worker handed back to its scheduler.
pub const WITHDRAWN: &str = "withdrawn";

/// The marker of a drain that someone asked for.
const DRAINING: &str = "draining";

/// Which jobs a worker still starts.
#[derive(Clone, Copy, PartialEq)]
enum Starts {
    All,
    /// It drains: only those that have run here, such as retries.
    Begun,
    /// It waits to reboot: only those that have run here and outlast it.
    Saved,
    /// It goes down.
    Nothing,
}

impl Starts {
    fn read(root: &Path) -> Self {
        match crate::reboot::phase(root) {
            Some(Phase::Waiting) => Self::Saved,
            Some(Phase::Leaving) => Self::Nothing,
            None if root.join(DRAINING).exists() => Self::Begun,
            None => Self::All,
        }
    }

    fn allow(self, dir: &Path, job: &Submission) -> bool {
        match self {
            Self::All => true,
            Self::Begun => begun(dir),
            Self::Saved => job.outlasts_stops() && begun(dir),
            Self::Nothing => false,
        }
    }
}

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

/// Record that compute could not start a job. The worker tries again after
/// 2 and 10 seconds. A third failure hands a delivered job back to its
/// scheduler, or fails a job that has never run. A job that has run keeps
/// trying less often, since giving up would discard its checkpoint.
fn start_failed(root: &Path, id: &str, error: &str) -> Result<()> {
    let dir = root.join(id);
    let pending = File::open(root.join("pending"))?;
    pending.lock()?;
    // Keep the reason to one short line for status and the scheduler.
    let error: String = error
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect();
    note(&dir, &format!("could not start: {error}"));
    let attempts = crate::jobs::read(&dir, "start_failures")
        .parse::<u32>()
        .unwrap_or(0)
        + 1;
    // The count comes last, since tests and readers take it as the signal.
    publish(&dir, "start_error", error.as_bytes())?;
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
    let after = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + delay;
    publish(&dir, "not_before", after.to_string().as_bytes())?;
    Ok(())
}

// Whether a job is waiting out the delay after a failed start.
fn deferred(dir: &Path) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |t| t.as_secs());
    crate::jobs::read(dir, "not_before")
        .parse::<u64>()
        .is_ok_and(|after| after > now)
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
    let job = File::open(&dir)?;
    if job.try_lock().is_err() {
        return Ok(false);
    }
    finish(&root, id, WITHDRAWN)?;
    end_drain(&root)?;
    Ok(true)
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
struct Freezer {
    /// The request the job is frozen for, and since when.
    frozen: Option<(Vec<u8>, Instant)>,
    /// The last request the drain gave up on.
    refused: Option<Vec<u8>>,
}

impl Freezer {
    /// Follow the job's freeze requests, and return whether it is frozen.
    /// A stop or a cancellation thaws it, as does a copy that takes too long.
    fn follow(&mut self, dir: &Path, group: Option<&crate::resources::Budget>) -> bool {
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
    let lock = File::open(dir)?;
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

/// Whose writes a job's Landlock ruleset confines.
#[derive(Clone, Copy, PartialEq)]
pub enum Confined {
    /// A job without checkpoints.
    Plain,
    /// A checkpointed job's own processes, with the engine that saves and
    /// restores them, and a DMTCP job's supervisor once it starts them.
    Checkpointed,
    /// The supervisor of a checkpointed job, which manages its directory.
    Supervisor,
}

/// Confine writes to the job's own trees, its unit's runtime directory,
/// temporary files and devices. The queue, its markers, other jobs, the
/// job's own records and cgroup limits, and other processes' /proc entries
/// stay out of reach. Only a checkpointed job's supervisor, which is
/// compute's own code, may write the rest of the job's directory, and a
/// DMTCP job's supervisor only until it starts the job.
/// The Landlock ruleset for the job in DIR.
pub fn confine(dir: &Path, who: Confined) -> io::Result<crate::landlock::Sandbox> {
    let runtime = crate::shutdown::runtime();
    let work = dir.join("work");
    let home = dir.join("home");
    let report = dir.join(PROGRESS);
    let state = dir.join("compute");
    let log = dir.join("log");
    let mut writable = vec![Path::new("/dev")];
    match who {
        Confined::Supervisor => writable.push(dir),
        Confined::Plain => writable.extend([&*work, &home, &report]),
        // The engine keeps its images in its state, and a restore reopens
        // the job's log by name.
        Confined::Checkpointed => writable.extend([&*work, &home, &report, &state, &log]),
    }
    let queue = dir.parent().unwrap().canonicalize()?;
    for tmp in [Path::new("/tmp"), Path::new("/var/tmp")] {
        if !queue.starts_with(tmp) {
            writable.push(tmp);
        }
    }
    writable.extend(runtime.as_deref());
    let extra = env::var_os("COMPUTE_READABLE").unwrap_or_default();
    let mut paths: Vec<_> = env::split_paths(&extra)
        .filter(|p| p.is_absolute())
        .collect();
    paths.push(env::current_exe()?);
    paths.push(dir.join("environment.bash"));
    // libcuda names its threads through /proc/self/task, and the driver's
    // checkpoint API finds a process's CUDA state by those names. Where
    // /proc hides processes the job cannot trace, as on the worker service,
    // the job's Landlock domain hides every process outside the job, and
    // root owns the system's own settings. Elsewhere a job could change
    // the settings of every process of the queue's user, so /proc stays
    // read-only.
    let (updatable, proc): (&[&Path], _) = if proc_hides_others() {
        (&[Path::new("/proc")], None)
    } else {
        (&[], Some("/proc"))
    };
    let mut readable: Vec<_> = [
        "/nix/store",
        "/nix/var/nix/profiles",
        "/bin",
        "/usr",
        "/lib",
        "/lib64",
        "/etc",
        "/sys",
        "/run/current-system",
        "/run/opengl-driver",
        "/run/systemd/resolve",
        "/run/compute-quota",
        "/run/compute-pressure",
        "/var/empty",
    ]
    .map(Path::new)
    .to_vec();
    readable.extend(proc.map(Path::new));
    readable.extend(paths.iter().map(|p| p.as_path()));
    for path in writable.iter().chain(updatable).chain(&readable) {
        if let Ok(path) = path.canonicalize()
            && queue.starts_with(path)
        {
            return Err(io::Error::other("sandbox path exposes the queue"));
        }
    }
    crate::landlock::Sandbox::new(&writable, updatable, &readable)
}

/// Whether /proc hides the processes that this one cannot trace, as under
/// ProtectProc=invisible.
fn proc_hides_others() -> bool {
    fs::read_to_string("/proc/self/mountinfo").is_ok_and(|mounts| hides_others(&mounts))
}

fn hides_others(mounts: &str) -> bool {
    // The last mount on /proc is the visible one. Its superblock options
    // follow the filesystem type and source.
    mounts
        .lines()
        .rfind(|line| line.split(' ').nth(4) == Some("/proc"))
        .and_then(|line| line.split_once(" - "))
        .is_some_and(|(_, rest)| {
            let mut fields = rest.split(' ');
            fields.next() == Some("proc")
                && fields.nth(1).is_some_and(|options| {
                    options.split(',').any(|option| {
                        matches!(
                            option.strip_prefix("hidepid="),
                            Some("noaccess" | "invisible" | "ptraceable" | "1" | "2" | "4")
                        )
                    })
                })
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
    let mut child = command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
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
        let image = crate::jobs::checkpoint(dir).1;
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
    if !matches!(outcome, Ok(Outcome::Paused)) {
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
        // SAFETY: inherit only makes a system call.
        unsafe { command.pre_exec(move || crate::criu::inherit(fd)) };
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
        // If this fails, a try that never ran must not count as interrupted,
        // nor an interruption twice.
        let again = dir.join("started").exists();
        let group = budget.as_ref().map(|budget| budget.path.as_path());
        let begin = || attempt.map_or(Ok(()), |attempt| attempt.begin(dir, group));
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
        None => match fs::remove_file(dir.join(ENGINE)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        },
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
            // The supervisor settled on a checkpoint with other clocks, and
            // put those in place.
            if checkpointed
                && !status.success()
                && crate::snapshot::again(&dir.join("compute/jobs/task"))
            {
                supervise::kill_all(child)?;
                return Ok(Outcome::Paused);
            }
            // The supervisor found that the job never ran again. Each
            // attempt drops the checkpoint before it, so they come to an end.
            if checkpointed
                && !status.success()
                && crate::snapshot::rejected(&dir.join("compute/jobs/task"))
            {
                // A failed restore can leave its coordinator behind.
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
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Say once in the log of the GPU job in DIR if it is parked and only its own
/// size keeps it from returning, since that may never end by itself.
fn explain_vram(dir: &Path, explained: &mut bool) {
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

/// Choose jobs to pause if the worker runs short of memory.
fn relieve(root: &Path) {
    if let Some(shortfall) = crate::pressure::shortfall()
        && let Err(err) = choose_victims(root, shortfall)
    {
        eprintln!("compute: cannot choose jobs to free memory: {err}");
    }
}

/// Have the running job in DIR save a checkpoint now, and wait for it.
/// Returns false if the job is to end first, which the watch loop sees to.
/// A large image can take many minutes, so do what cannot wait that long.
fn save(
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
const DUMP_FAILURES: &str = "dump_failures";

/// TIME in nanoseconds since the epoch, as job files keep it.
pub fn nanos(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH).map_or(0, |t| t.as_nanos())
}

// How many dumps have failed since the image of WRITTEN.
fn failed_dumps(dir: &Path, written: SystemTime) -> u32 {
    match crate::jobs::read(dir, DUMP_FAILURES).split_once(' ') {
        Some((count, image)) if image == nanos(written).to_string() => count.parse().unwrap_or(0),
        _ => 0,
    }
}

// DMTCP ends a job when it cannot finish writing an image, for example on a
// full disk. Its last complete image survives, so resume from that once the
// disk has room again, unless dumps keep failing without a newer image.
fn failed_dump(dir: &Path, status: ExitStatus) -> Outcome {
    let Some(written) = crate::jobs::checkpoint(dir).1 else {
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
    err.downcast_ref::<io::Error>().is_some_and(|err| {
        matches!(
            err.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        )
    })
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

fn cancel_running(dir: &Path, child: &mut Child) -> Result<Outcome> {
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

/// The age of the image from which a CRIU job could go on later, if its VRAM
/// is worth the work since then.
fn may_give_up(dir: &Path) -> Result<Option<Duration>> {
    let minutes = |name| crate::resources::policy(name)?.parse::<u64>().ok();
    let most = Duration::from_secs(60 * minutes("gpuMaxLoss").unwrap_or(0));
    let written = crate::jobs::checkpoint(dir).1;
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
fn give_up_gpu(root: &Path, dir: &Path, child: &mut Child) -> Result<Option<Outcome>> {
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
fn halt(group: Option<&crate::resources::Budget>, stop: bool) -> Result<()> {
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

// Checkpoint and stop a job to free its memory, or else suspend it in place.
fn pause_running(
    root: &Path,
    dir: &Path,
    child: &mut Child,
    checkpointed: bool,
    criu: bool,
    Pause { gpu, evicting }: Pause,
    usage: &mut crate::jobs::Usage<'_>,
) -> Result<Option<Outcome>> {
    if evicting {
        note(dir, "chosen to free memory");
    }
    if checkpointed
        && !gpu
        && let Some(runtime) = crate::shutdown::runtime()
        && crate::shutdown::registered(&runtime)
    {
        match save(root, dir, &runtime, usage) {
            Ok(true) => {
                let status = supervise::kill_all(child)?;
                if evicting {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
                    publish(root, EVICTED, now.to_string().as_bytes())?;
                }
                let _ = fs::remove_file(dir.join(EVICT));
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
    let group = usage.group().filter(|_| criu);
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
    let mut retry = Instant::now() + Duration::from_secs(5);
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
    crate::roots::release(&dir.join("compute/jobs/task"))?;
    let pending = root.join("pending");
    match fs::remove_file(pending.join(id)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        other => other?,
    }
    File::open(&pending)?.sync_all()?;
    Ok(())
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

/// What running jobs leave free for the next job on this worker. Claims and
/// the scheduler's probes share this calculation, and a claim repeats it
/// under the pending lock because a probe can go stale.
#[derive(Clone, Debug, PartialEq)]
pub struct Capacity {
    /// Cores no running job holds.
    pub cpus: usize,
    /// Of those, the cores that further jobs leave for other work and the
    /// reserve.
    pub withheld: usize,
    pub memory: u64,
    /// Of that, what lies past the line where the kernel slows down all of
    /// compute. A job that could outgrow its size keeps below it.
    pub slowed: u64,
    pub disk: u64,
    pub running: usize,
    /// A running job holds the GPU.
    pub gpu: bool,
    /// Further CPU jobs that maxJobs allows.
    pub slots: usize,
    /// The worker's monitor holds back compute's CPU use, so only a first
    /// CPU job starts.
    pub limited: bool,
    /// When jobs with a time limit end at the latest. Running jobs that are
    /// missing here have none.
    pub ends: Vec<End>,
}

/// What a job with a time limit frees when it ends.
#[derive(Clone, Debug, PartialEq)]
pub struct End {
    /// The running time it has left.
    pub seconds: u64,
    pub cpus: usize,
    pub memory: u64,
    pub gpu: bool,
}

impl std::fmt::Display for End {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let gpu = u8::from(self.gpu);
        write!(f, "{}:{}:{}:{gpu}", self.seconds, self.cpus, self.memory)
    }
}

impl std::str::FromStr for End {
    type Err = Box<dyn Error>;
    fn from_str(text: &str) -> Result<Self> {
        let [seconds, cpus, memory, gpu] = text.split(':').collect::<Vec<_>>()[..] else {
            return Err("invalid end of a job".into());
        };
        Ok(Self {
            seconds: seconds.parse()?,
            cpus: cpus.parse()?,
            memory: memory.parse()?,
            gpu: match gpu {
                "0" => false,
                "1" => true,
                _ => return Err("invalid end of a job".into()),
            },
        })
    }
}

impl Default for Capacity {
    fn default() -> Self {
        Self {
            cpus: 0,
            withheld: 0,
            memory: 0,
            slowed: 0,
            disk: 0,
            running: 0,
            gpu: false,
            slots: usize::MAX,
            limited: false,
            ends: Vec::new(),
        }
    }
}

impl Capacity {
    /// The cores a CPU or GPU job could claim now. The first CPU job and
    /// the GPU job may always start. Further CPU jobs need room beside
    /// other work.
    pub fn room(&self, gpu: bool) -> usize {
        let first = if gpu {
            !self.gpu
        } else {
            self.running == usize::from(self.gpu)
        };
        if first {
            self.cpus
        } else {
            self.cpus.saturating_sub(self.withheld)
        }
    }

    /// Whether a job with this request, needing NEEDED disk space, can start
    /// now. A job of unknown size runs alone.
    pub fn admits(&self, r: &crate::resources::Request, needed: Space) -> bool {
        self.shortfall(r, needed).is_none()
    }

    /// Why a job with this request cannot start now, if it cannot.
    pub fn shortfall(&self, r: &crate::resources::Request, needed: Space) -> Option<String> {
        use crate::resources::gib;
        // What a job is expected to use only decides what may run beside it,
        // so an idle worker takes it in any case.
        let (r, needed) = if self.running == 0 {
            (&r.requested(), needed.firm)
        } else {
            (r, needed.likely)
        };
        let room = self.room(r.gpu);
        let memory = if r.may_outgrow() {
            self.memory.saturating_sub(self.slowed)
        } else {
            self.memory
        };
        Some(if needed >= self.disk {
            format!(
                "{} of disk space free, needs {}",
                gib(self.disk),
                gib(needed)
            )
        } else if self.running > 0 && r.exclusive {
            "busy, and the job asked to run alone".into()
        } else if self.running > 0 && r.alone() {
            "busy, and a job without --cpus and --memory runs alone until compute has measured one"
                .into()
        } else if r.gpu && self.gpu {
            "GPU in use".into()
        } else if !r.gpu && self.slots == 0 {
            "running maxJobs jobs".into()
        } else if r.host_memory() > memory {
            let park = if r.parking() > 0 {
                format!(", {} of it to park its VRAM", gib(r.parking()))
            } else {
                String::new()
            };
            format!(
                "{} RAM free, needs {}{park}",
                gib(memory),
                gib(r.host_memory())
            )
        } else if r.cores() > room && self.limited && r.cores() <= self.cpus {
            "its monitor is limiting CPU use".into()
        } else if r.cores() > room {
            format!("{room} CPUs free, needs {}", r.cores())
        } else {
            return None;
        })
    }

    /// Count an admitted job as started. Workers count the jobs waiting
    /// to start, and the scheduler each job it assigns before the next
    /// probe.
    pub fn commit(&mut self, r: &crate::resources::Request, needed: Space) {
        self.running += 1;
        self.disk = self.disk.saturating_sub(needed.likely);
        if r.gpu {
            self.gpu = true;
        } else {
            self.slots = self.slots.saturating_sub(1);
        }
        // A job of unknown size leaves nothing for others.
        if r.alone() {
            (self.cpus, self.memory) = (0, 0);
        }
        self.cpus = self.cpus.saturating_sub(r.cores());
        self.memory = self.memory.saturating_sub(r.host_memory());
    }

    /// Note that a job counted here ends within SECONDS. One of unknown size
    /// runs alone, so what it frees is unknown and beside the point.
    pub fn expect(&mut self, r: &crate::resources::Request, seconds: u64) {
        if !r.alone() {
            self.ends.push(End {
                seconds,
                cpus: r.cores(),
                memory: r.host_memory(),
                gpu: r.gpu,
            });
        }
    }

    /// In how many seconds jobs reach the time limits that free enough for a
    /// job with this request, or None if that alone is not sure to.
    pub fn opens(&self, r: &crate::resources::Request, needed: Space) -> Option<u64> {
        let mut later = self.clone();
        let mut ends = std::mem::take(&mut later.ends);
        ends.sort_by_key(|end| end.seconds);
        for end in ends {
            later.running = later.running.saturating_sub(1);
            later.cpus += end.cpus;
            later.memory = later.memory.saturating_add(end.memory);
            if end.gpu {
                later.gpu = false;
            } else {
                later.slots = later.slots.saturating_add(1);
            }
            if later.admits(r, needed) {
                return Some(end.seconds);
            }
        }
        None
    }
}

// The running time that the job in DIR has left, if it has a limit.
fn time_left(dir: &Path, job: &Submission) -> Option<u64> {
    let run = crate::jobs::read(dir, "runtime_ms").parse().unwrap_or(0) / 1000;
    (job.meta.limit > 0).then(|| job.meta.limit.saturating_sub(run))
}

/// The order in which queued jobs start: high, normal, then low priority.
pub fn rank(dir: &Path) -> u8 {
    match crate::jobs::read(dir, "priority").as_str() {
        "high" => 0,
        "low" => 2,
        _ => 1,
    }
}

// The disk budget of the job in DIR, whose images can hold all that the
// worker keeps for it in memory.
fn disk_needed(dir: &Path, job: &Submission) -> Space {
    // Those that it went back past stay on disk too, until its next one.
    let saved = crate::rollback::kept(&dir.join("compute/jobs/task")).len();
    disk_beside(dir, job, saved)
}

// The same if it has SAVED so many checkpoints.
fn disk_beside(dir: &Path, job: &Submission, saved: usize) -> Space {
    let previous = if begun(dir) {
        crate::jobs::checkpoint(dir).0
    } else {
        0
    };
    crate::storage::space(job, &expected(dir, &job.request), previous, saved)
}

// The disk space that must be free for the stopped job in DIR to start. One
// with a good image comes back with room for another as large, or later jobs
// could keep taking the place of a guess. A dump that has failed since shows
// that this is too little, but one image of the expected size will do.
fn disk_to_start(dir: &Path, job: &Submission) -> Space {
    match crate::jobs::checkpoint(dir).1 {
        Some(written) if begun(dir) => {
            let needed = disk_beside(dir, job, 2);
            if failed_dumps(dir, written) == 0 {
                needed.firm.into()
            } else {
                needed
            }
        }
        _ => disk_needed(dir, job),
    }
}

// A job in the queue. The survey holds the lock of one that no drain runs.
struct Queued {
    id: String,
    job: Submission,
    lock: Option<File>,
}

// The queue's jobs, under the pending lock.
fn queued(root: &Path) -> Result<Vec<Queued>> {
    let mut jobs = Vec::new();
    for id in ids(&root.join("pending"))? {
        let dir = root.join(&id);
        let lock = File::open(&dir)?;
        let job = load(&dir)?;
        let lock = match lock.try_lock() {
            Ok(()) => Some(lock),
            // Not a drain, but someone who only looks at the job.
            Err(std::fs::TryLockError::WouldBlock) if !dir.join("cores").exists() => continue,
            Err(std::fs::TryLockError::WouldBlock) => None,
            Err(e) => return Err(e.into()),
        };
        jobs.push(Queued { id, job, lock });
    }
    Ok(jobs)
}

// What admission keeps for the job in DIR with REQUEST. A GPU job keeps host
// memory free to park what it holds on the device, and a job that grew past
// its expected size keeps what it grew into.
fn expected(dir: &Path, request: &crate::resources::Request) -> crate::resources::Request {
    let mut request = *request;
    request.vram = parking(dir, &request);
    if request.may_outgrow() {
        let kept = crate::jobs::read(dir, KEPT).parse().unwrap_or(0);
        request.expected_memory = request.expected_memory.max(kept);
    }
    // What the job has written is no longer free, so only the rest counts.
    let number = |name| crate::jobs::read(dir, name).parse().unwrap_or(0u64);
    request.expected_disk =
        number(crate::jobs::EXPECTED_DISK).saturating_sub(number(crate::jobs::TAKEN));
    request
}

// A queued job that no drain is running, held locked during a claim.
struct Idle {
    id: String,
    lock: File,
    job: Submission,
    needed: Space,
    /// What must be free for it to start.
    starts: Space,
    /// It ran and outgrew its expected size, so it is next and needs the
    /// worker to itself.
    outgrown: bool,
}

// What a survey of the queue finds.
struct Survey {
    capacity: Capacity,
    /// The free cores.
    cores: Vec<usize>,
    /// The jobs that no drain is running.
    idle: Vec<Idle>,
    /// A job waits in memory to run alone. The capacity counts what is kept
    /// for it, which leaves room only for jobs that ran beside it.
    waiting: bool,
}

impl Survey {
    /// Whether the worker can go on with a job that has stopped for a moment,
    /// such as one whose checkpoint is put to the test. Those that wait to run
    /// alone wait for it too, or it would lose its place to them.
    fn returning(&self, root: &Path) -> bool {
        let starts = Starts::read(root);
        self.idle.iter().any(|j| {
            let dir = root.join(&j.id);
            !j.outgrown
                && begun(&dir)
                && ready(&dir, &j.job, None, starts)
                && self.capacity.admits(&j.job.request, j.starts)
        })
    }
}

// Survey the queue under the pending lock.
fn survey(root: &Path) -> Result<Survey> {
    let mut cores = crate::resources::cores()?;
    let total = cores.len();
    let mut requested = 0;
    let mut disk = crate::storage::vacant(root)?;
    let mut running = 0;
    let mut gpu = false;
    let (mut exclusive, mut waiting, mut active) = (false, false, false);
    let mut slots = crate::resources::max_jobs();
    let mut timed = Capacity::default();
    let mut idle = Vec::new();
    for Queued { id, mut job, lock } in queued(root)? {
        let dir = root.join(&id);
        let needed = disk_needed(&dir, &job);
        let starts = lock.as_ref().map(|_| disk_to_start(&dir, &job));
        job.request = expected(&dir, &job.request);
        let suspended = lock.is_none() && outgrown(&dir);
        waiting |= suspended;
        active |= lock.is_none() && !suspended;
        let outgrown = dir.join(OUTGROWN).exists();
        if outgrown && !suspended {
            job.request = job.request.requested();
        }
        match lock {
            Some(lock) => idle.push(Idle {
                starts: starts.unwrap_or(needed),
                id,
                lock,
                job,
                needed,
                outgrown,
            }),
            None => {
                let r = &job.request;
                running += 1;
                exclusive |= r.alone();
                gpu |= r.gpu;
                if !r.gpu {
                    slots = slots.saturating_sub(1);
                }
                requested += r.host_memory();
                if let Some(seconds) = time_left(&dir, &job).filter(|_| !suspended) {
                    timed.expect(r, seconds);
                }
                disk = disk.saturating_sub(needed.likely);
                for cpu in
                    String::from_utf8_lossy(&read_job_file(&dir.join("cores"))?).split_whitespace()
                {
                    let cpu = cpu.parse::<usize>()?;
                    cores.retain(|n| *n != cpu);
                }
            }
        }
    }
    let held = crate::resources::held();
    let unreserved = |available| crate::resources::unreserved(available, requested, held);
    let memory = unreserved(crate::resources::memory());
    let slowed = memory.saturating_sub(unreserved(crate::resources::unslowed_memory()));
    // A job of unknown size leaves nothing for others.
    if exclusive {
        cores.clear();
    }
    let cpus = cores.len();
    // Further jobs need their CPUs beside what other work uses and a
    // reserve, and none start while the monitor holds back compute's CPU use.
    // Beside suspended jobs alone, the next is as good as the first.
    let first = waiting && !active;
    let (withheld, limited) = if crate::pressure::enabled() && !first {
        match crate::pressure::other_cpus() {
            Some(other) if crate::pressure::quota() >= 100 => (
                cpus - crate::resources::spare(cpus, total, other, crate::resources::cpu_reserve()),
                false,
            ),
            _ => (cpus, true),
        }
    } else {
        (0, false)
    };
    let capacity = Capacity {
        cpus,
        withheld,
        memory: if exclusive { 0 } else { memory },
        slowed: if exclusive { 0 } else { slowed },
        disk,
        running,
        gpu,
        slots,
        limited,
        ends: timed.ends,
    };
    Ok(Survey {
        capacity,
        cores,
        idle,
        waiting,
    })
}

// Whether a drain for SLOT, or any drain without one, would start the job.
fn ready(dir: &Path, job: &Submission, slot: Option<&str>, starts: Starts) -> bool {
    slot.is_none_or(|s| (s == "gpu") == job.request.gpu)
        && ["result", "cancel", "paused", "unstartable"]
            .iter()
            .all(|name| !dir.join(name).exists())
        && starts.allow(dir, job)
        && !deferred(dir)
        && !(job.meta.rerun && crate::rerun::alive(dir))
}

/// What this worker has left for new jobs, after its running jobs and the
/// queued jobs that it would start next.
pub fn capacity(root: &Path) -> Result<Capacity> {
    let guard = File::open(root.join("pending"))?;
    guard.lock()?;
    let Survey {
        mut capacity,
        mut idle,
        waiting,
        ..
    } = survey(root)?;
    if waiting {
        (capacity.cpus, capacity.memory, capacity.slowed) = (0, 0, 0);
    }
    let starts = Starts::read(root);
    idle.retain(|j| ready(&root.join(&j.id), &j.job, None, starts));
    idle.sort_by_cached_key(|j| (!j.outgrown, rank(&root.join(&j.id))));
    for job in idle {
        // Nothing starts ahead of a job that waits to run alone.
        if job.outgrown || capacity.admits(&job.job.request, job.starts) {
            capacity.commit(&job.job.request, job.needed);
            if let Some(seconds) = time_left(&root.join(&job.id), &job.job) {
                capacity.expect(&job.job.request, seconds);
            }
        }
    }
    Ok(capacity)
}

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
        let lock = File::open(&dir)?;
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
        let result = match execute(&root, &dir, &claim.cores) {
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
                crate::roots::release(&state.join("jobs/task"))?;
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

pub fn cancel(id: &str) -> Result<()> {
    let root = root();
    let dir = root.join(id);
    if !dir.join("command").exists() {
        return Err("unknown job".into());
    }
    if dir.join("result").exists() {
        return Err("job already finished".into());
    }
    if dir.join("route").exists() {
        let lock = File::open(&dir)?;
        lock.try_lock()
            .map_err(|_| "dispatch in progress, check status before cancelling")?;
        if dir.join("assigned").exists() {
            return Err("assignment changed, retry cancellation".into());
        }
        if dir.join("route").exists() {
            conclude(&dir, "cancelled")?;
            fs::remove_file(dir.join("route"))?;
            crate::roots::release(&dir)?;
            println!("{id}  cancelled");
            return Ok(());
        }
    }
    publish(&dir, "cancel", b"")?;
    {
        let pending = File::open(root.join("pending"))?;
        pending.lock()?;
        let worker = File::open(&dir)?;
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
            match fs::remove_file(root.join(marker)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                other => other?,
            }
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

    fn submission(args: &[&str]) -> Result<Submission> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        decode(&submit("submit", &args)?.job.encode())
    }

    #[test]
    fn one_reading_decides_how_a_job_pauses() {
        let gpu = Some(Pause {
            gpu: true,
            evicting: false,
        });
        let full = Some(Pause {
            gpu: false,
            evicting: false,
        });
        let evict = Some(Pause {
            gpu: false,
            evicting: true,
        });
        for (job, manual, automatic, chosen, expected) in [
            // A pause that has lifted is none at all, never a full one.
            (false, None, None, true, &None),
            (false, None, Some("--gpu"), false, &gpu),
            (false, Some("--gpu"), None, false, &gpu),
            (false, Some("--gpu"), Some("--gpu"), false, &gpu),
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
            let pause = Pause::decide(job, manual, automatic, || chosen);
            assert_eq!(&pause, expected, "{job} {manual:?} {automatic:?} {chosen}");
        }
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
        };
        assert_eq!(pause, Some(full));
        assert!(!parks);
    }

    #[test]
    fn proc_writes_need_a_proc_that_hides_other_processes() {
        let mount = |options: &str| {
            format!(
                "1 2 0:5 / /sys rw - sysfs sysfs rw\n40 74 0:44 / /proc rw,nosuid shared:18 - proc proc {options}\n"
            )
        };
        assert!(hides_others(&mount("rw,hidepid=invisible")));
        assert!(hides_others(&mount("rw,hidepid=2")));
        assert!(!hides_others(&mount("rw")));
        assert!(!hides_others(&mount("rw,hidepid=off")));
        // Only the last mount on /proc is visible.
        let covered = mount("rw,hidepid=invisible") + "50 40 0:60 / /proc rw - proc proc rw\n";
        assert!(!hides_others(&covered));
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
    fn images_of_expected_size_take_disk_space_from_other_jobs_only() {
        let sized = |args: &[&str]| {
            let mut job = submission(&[args, &["--disk", "1G", "--", "true"]].concat()).unwrap();
            (job.request.expected_cpus, job.request.expected_memory) = (1, 2 << 30);
            job
        };
        let space = |firm: u64, likely: u64| Space {
            firm: firm << 30,
            likely: likely << 30,
        };
        let job = sized(&[]);
        assert_eq!(crate::storage::budget(&job), space(1, 7));
        let plain = sized(&["--no-checkpoint"]);
        assert_eq!(crate::storage::budget(&plain), space(1, 1));
        let asked = sized(&["--memory", "1G"]);
        assert_eq!(crate::storage::budget(&asked), space(4, 4));
        // An image holds what the job had on the device too.
        let mut gpu = sized(&["--gpu"]);
        gpu.request.expected_vram = 1 << 30;
        let mut writer = submission(&["--no-checkpoint", "--", "true"]).unwrap();
        writer.request.expected_disk = 2 << 30;
        assert_eq!(crate::storage::budget(&writer), space(0, 2));
        assert_eq!(crate::storage::budget(&gpu), space(1, 10));
        // A guess never keeps a job off an idle worker, but its images may
        // then need all that is left.
        let mut worker = Capacity {
            cpus: 6,
            memory: 16 << 30,
            disk: 6 << 30,
            ..Capacity::default()
        };
        let needed = crate::storage::budget(&job);
        assert!(worker.admits(&job.request, needed));
        let mut busy = worker.clone();
        busy.commit(&plain.request, crate::storage::budget(&plain));
        assert_eq!(
            busy.shortfall(&job.request, needed).as_deref(),
            Some("5.0 GiB of disk space free, needs 7.0 GiB")
        );
        worker.commit(&job.request, needed);
        assert_eq!(worker.disk, 0);
        assert!(!worker.admits(&plain.request, 0.into()));
    }

    #[test]
    fn a_job_that_has_run_needs_disk_space_for_what_it_holds() {
        let dir = std::env::temp_dir().join(format!("compute-images-{}", std::process::id()));
        let task = dir.join("compute/jobs/task");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&task).unwrap();
        let mut job = submission(&["--gpu", "--", "true"]).unwrap();
        (job.request.expected_cpus, job.request.expected_memory) = (1, 100);
        let space = |firm, likely| Space { firm, likely };
        assert_eq!(disk_needed(&dir, &job), space(0, 300));
        // It grew, and its images hold what it keeps on the device too.
        publish(&dir, KEPT, b"200").unwrap();
        publish(&dir, VRAM_BYTES, b"50").unwrap();
        assert_eq!(disk_needed(&dir, &job), space(0, 750));
        // The last image already takes up space.
        publish(&dir, "started", b"").unwrap();
        let save = |n: u8| {
            let generation = task.join(format!("generation-{n}"));
            fs::create_dir(&generation).unwrap();
            fs::write(generation.join("ckpt_x.dmtcp"), [0; 30]).unwrap();
        };
        save(1);
        let image = crate::jobs::checkpoint(&dir).0;
        assert_eq!(image, 30);
        // The second is still to come, and a third before the first goes.
        assert_eq!(disk_needed(&dir, &job), space(image, 500));
        // Once stopped, it returns with room for one more, unless a dump has
        // failed since for lack of more.
        assert_eq!(disk_to_start(&dir, &job), space(image, image));
        publish(&dir, DUMP_FAILURES, b"2 1").unwrap();
        assert_eq!(disk_to_start(&dir, &job), space(image, image));
        failed_dump(&dir, ExitStatus::default());
        assert_eq!(disk_to_start(&dir, &job), space(image, 250));
        save(2);
        assert_eq!(disk_needed(&dir, &job), space(image, 250));
        // Going back frees nothing before the next one.
        assert!(crate::snapshot::go_back(&task, 1).unwrap());
        assert_eq!(disk_needed(&dir, &job), space(image, 250));
        // Paired with the working tree, they lie in slots.
        fs::remove_dir_all(&task).unwrap();
        fs::create_dir_all(task.join("a")).unwrap();
        publish(&task, "paired", b"").unwrap();
        fs::write(task.join("a/ckpt_x.dmtcp"), [0; 30]).unwrap();
        std::os::unix::fs::symlink("a", task.join("current")).unwrap();
        assert_eq!(disk_needed(&dir, &job), space(image, 500));
        fs::create_dir(task.join("previous")).unwrap();
        fs::write(task.join("previous/ckpt_x.dmtcp"), [0; 30]).unwrap();
        assert_eq!(disk_needed(&dir, &job), space(image, 250));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_job_has_written_counts_no_longer() {
        let dir = std::env::temp_dir().join(format!("compute-taken-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let job = submission(&["--no-checkpoint", "--", "true"]).unwrap();
        publish(&dir, crate::jobs::EXPECTED_DISK, b"100").unwrap();
        let before = disk_needed(&dir, &job).likely;
        publish(&dir, crate::jobs::TAKEN, b"60").unwrap();
        let halfway = disk_needed(&dir, &job).likely;
        publish(&dir, crate::jobs::TAKEN, b"600").unwrap();
        let beyond = disk_needed(&dir, &job).likely;
        fs::remove_dir_all(dir).unwrap();
        assert_eq!((before, halfway, beyond), (100, 40, 0));
    }

    #[test]
    fn a_stopped_job_keeps_the_disk_space_that_it_will_need() {
        let root = std::env::temp_dir().join(format!("compute-stopped-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("pending")).unwrap();
        let mut job = submission(&["--", "true"]).unwrap();
        // Larger than any disk, whose free space can change meanwhile.
        (job.request.expected_cpus, job.request.expected_memory) = (1, 1 << 60);
        let id = format!("q-{:020}", 1);
        let dir = root.join(&id);
        let task = dir.join("compute/jobs/task");
        fs::create_dir_all(&task).unwrap();
        fs::write(root.join("pending").join(&id), b"").unwrap();
        publish(&dir, "command", &job.encode()).unwrap();
        publish(&dir, "started", b"").unwrap();
        fs::write(task.join("pages-1.img"), [0; 30]).unwrap();
        // Its small image lets it start in little space, but other jobs are
        // offered only what its next ones leave.
        let idle = survey(&root).unwrap().idle;
        assert!(idle[0].starts.likely < 1 << 20);
        drop(idle);
        assert_eq!(capacity(&root).unwrap().disk, 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_further_jobs_of_a_kind_leave_room_for_other_work() {
        let cpu = submission(&["--cpus", "2", "--memory", "1G", "--", "true"]).unwrap();
        let gpu = submission(&["--gpu", "--cpus", "2", "--memory", "1G", "--", "true"]).unwrap();
        let busy = Capacity {
            cpus: 3,
            withheld: 2,
            memory: 4 << 30,
            slowed: 0,
            disk: u64::MAX,
            running: 1,
            gpu: true,
            slots: 1,
            limited: false,
            ends: Vec::new(),
        };
        // A running GPU job does not hold back the first CPU job.
        assert!(busy.admits(&cpu.request, 0.into()));
        assert!(!busy.admits(&gpu.request, 0.into()));
        let busy = Capacity { gpu: false, ..busy };
        assert!(!busy.admits(&cpu.request, 0.into()));
        assert!(busy.admits(&gpu.request, 0.into()));
        assert_eq!((busy.room(false), busy.room(true)), (1, 3));
        assert_eq!(
            busy.shortfall(&cpu.request, 0.into()).as_deref(),
            Some("1 CPUs free, needs 2")
        );
        // Its monitor withholds every core, so say why rather than "0 CPUs free".
        let limited = Capacity {
            withheld: 3,
            limited: true,
            ..busy.clone()
        };
        assert_eq!(
            limited.shortfall(&cpu.request, 0.into()).as_deref(),
            Some("its monitor is limiting CPU use")
        );
    }

    #[test]
    fn time_limits_show_when_a_job_could_start() {
        let end = |seconds, cpus, gpu| End {
            seconds,
            cpus,
            memory: 1 << 30,
            gpu,
        };
        let busy = Capacity {
            cpus: 1,
            memory: 1 << 30,
            disk: 100,
            running: 3,
            gpu: true,
            ends: vec![end(900, 2, true), end(60, 1, false)],
            ..Capacity::default()
        };
        let opens = |args: &[&str]| {
            let job = submission(&[args, &["--memory", "1G", "--", "true"]].concat()).unwrap();
            busy.opens(&job.request, 10.into())
        };
        assert_eq!(opens(&["--cpus", "2"]), Some(60));
        assert_eq!(opens(&["--cpus", "4"]), Some(900));
        assert_eq!(opens(&["--cpus", "1", "--gpu"]), Some(900));
        // The third job has no limit, so nobody knows when more is free.
        assert_eq!(opens(&["--cpus", "5"]), None);
        assert_eq!(opens(&[]), None);
        let text = busy.ends[0].to_string();
        assert_eq!(text, "900:2:1073741824:1");
        assert_eq!(text.parse::<End>().unwrap(), busy.ends[0]);
        assert!("900:2:1".parse::<End>().is_err());
    }

    #[test]
    fn a_committed_job_takes_its_share_and_a_slot() {
        let cpu = submission(&["--cpus", "2", "--memory", "1G", "--", "true"]).unwrap();
        let gpu = submission(&["--gpu", "--cpus", "1", "--memory", "1G", "--", "true"]).unwrap();
        let mut free = Capacity {
            cpus: 6,
            memory: 4 << 30,
            disk: 100,
            slots: 1,
            ..Capacity::default()
        };
        assert!(free.admits(&cpu.request, 10.into()));
        free.commit(&cpu.request, 10.into());
        assert_eq!(
            (free.cpus, free.memory, free.disk, free.running, free.slots),
            (4, 3 << 30, 90, 1, 0)
        );
        // maxJobs is reached for CPU jobs, but the GPU has its own service.
        let full = free.shortfall(&cpu.request, 10.into());
        assert_eq!(full.as_deref(), Some("running maxJobs jobs"));
        assert!(free.admits(&gpu.request, 10.into()));
        free.commit(&gpu.request, 10.into());
        let taken = free.shortfall(&gpu.request, 10.into());
        assert_eq!(taken.as_deref(), Some("GPU in use"));
        // A GPU job keeps host memory to park the VRAM it requested.
        let parked = submission(&["--vram", "2G", "--cpus", "1", "--memory", "1G", "--", "x"]);
        let idle = Capacity {
            cpus: 4,
            memory: 2 << 30,
            disk: 100,
            ..Capacity::default()
        };
        let short = idle.shortfall(&parked.unwrap().request, 10.into());
        assert_eq!(
            short.as_deref(),
            Some("2.0 GiB RAM free, needs 3.0 GiB, 2.0 GiB of it to park its VRAM")
        );
        free.slots = 1;
        let ram = free.shortfall(
            &submission(&["--cpus", "1", "--memory", "4G", "--", "true"])
                .unwrap()
                .request,
            10.into(),
        );
        assert_eq!(ram.as_deref(), Some("2.0 GiB RAM free, needs 4.0 GiB"));
        let cpus = free.shortfall(
            &submission(&["--cpus", "4", "--memory", "1G", "--", "true"])
                .unwrap()
                .request,
            10.into(),
        );
        assert_eq!(cpus.as_deref(), Some("3 CPUs free, needs 4"));
        let disk = free.shortfall(&cpu.request, 80.into());
        assert_eq!(
            disk.as_deref(),
            Some("0.0 GiB of disk space free, needs 0.0 GiB")
        );
        // A job without requests takes everything.
        let alone = submission(&["--", "true"]).unwrap();
        let mut idle = Capacity {
            cpus: 6,
            memory: 4 << 30,
            disk: 100,
            ..Capacity::default()
        };
        idle.commit(&alone.request, 0.into());
        assert_eq!((idle.cpus, idle.memory), (0, 0));
    }

    #[test]
    fn a_job_of_expected_size_runs_beside_others() {
        let expecting = |args: &[&str], cpus, memory| {
            let mut job = submission(&[args, &["--", "true"]].concat()).unwrap();
            job.request.expected_cpus = cpus;
            job.request.expected_memory = memory;
            decode(&job.encode()).unwrap().request
        };
        let small = expecting(&[], 2, 1 << 30);
        assert_eq!((small.expected_cpus, small.expected_memory), (2, 1 << 30));
        let idle = Capacity {
            cpus: 6,
            memory: 4 << 30,
            disk: 100,
            ..Capacity::default()
        };
        let mut free = idle.clone();
        free.commit(&small, 0.into());
        assert!(free.admits(&small, 0.into()));
        free.expect(&small, 60);
        assert_eq!(free.ends, ["60:2:1073741824:0".parse().unwrap()]);
        free.commit(&small, 0.into());
        assert_eq!((free.cpus, free.memory), (2, 2 << 30));
        // Whatever it is expected to use, it can have an idle worker.
        let large = expecting(&[], 64, 1 << 40);
        assert!(idle.admits(&large, 0.into()));
        let reason = free.shortfall(&large, 0.into());
        assert_eq!(
            reason.as_deref(),
            Some("2.0 GiB RAM free, needs 1024.0 GiB")
        );
        // A GPU job also needs room to park the VRAM it is expected to use.
        let mut gpu = expecting(&["--gpu"], 1, 1 << 30);
        assert!(free.admits(&gpu, 0.into()));
        gpu.expected_vram = 3 << 30;
        assert!(idle.admits(&gpu, 0.into()));
        let reason = free.shortfall(&gpu, 0.into());
        assert_eq!(
            reason.as_deref(),
            Some("2.0 GiB RAM free, needs 4.0 GiB, 3.0 GiB of it to park its VRAM")
        );
        // It keeps below where the kernel slows all jobs down, unlike a job
        // that asked for its memory.
        let tight = Capacity {
            slowed: 3 << 30,
            ..free.clone()
        };
        let asked = expecting(&["--cpus", "1", "--memory", "1G"], 0, 0);
        assert!(!tight.admits(&small, 0.into()) && tight.admits(&asked, 0.into()));
        let reason = tight.shortfall(&small, 0.into());
        assert_eq!(reason.as_deref(), Some("0.0 GiB RAM free, needs 1.0 GiB"));
        // Requests win over what earlier runs used, and one that nobody can
        // tell still leaves the job alone.
        let both = expecting(&["--cpus", "1", "--memory", "3G"], 2, 1 << 30);
        assert_eq!((both.cores(), both.ram()), (1, 3 << 30));
        assert!(!both.may_outgrow() && small.may_outgrow());
        assert!(expecting(&["--cpus", "1"], 0, 0).alone());
        assert!(!expecting(&["--cpus", "1"], 0, 1 << 30).alone());
        // One that asked to run alone does, whatever is known about it.
        for args in [
            &["--alone"][..],
            &["--alone", "--cpus", "1", "--memory", "1G"],
        ] {
            let alone = expecting(args, 1, 1 << 30);
            assert!(alone.exclusive && !alone.may_outgrow());
            let reason = free.shortfall(&alone, 0.into());
            assert_eq!(
                reason.as_deref(),
                Some("busy, and the job asked to run alone")
            );
            let mut idle = idle.clone();
            assert!(idle.admits(&alone, 0.into()));
            idle.commit(&alone, 0.into());
            assert!(!idle.admits(&small, 0.into()) && !idle.admits(&both, 0.into()));
        }
    }

    #[test]
    fn a_job_that_outgrows_its_size_leaves_others_their_memory() {
        let job = |id: &str, kept, stays| Neighbor {
            id: id.into(),
            kept,
            stays,
        };
        // Of 100, 60 are held and 70 promised, so 30 are left.
        let (available, taken) = (40, 60);
        let alone = job("a", 20, true);
        assert_eq!(room(&alone, &[job("b", 50, false)], available, taken), 50);
        // Beside others that would also stay, only the largest takes that,
        // or the oldest of equals. The rest keep what they have.
        let pair = [job("a", 35, true), job("b", 35, true)];
        assert_eq!(room(&pair[0], &pair[1..], available, taken), 65);
        assert_eq!(room(&pair[1], &pair[..1], available, taken), 35);
        let grown = job("b", 50, true);
        assert_eq!(room(&grown, &[job("a", 20, true)], available, taken), 80);
        assert_eq!(room(&alone, &[grown], available, taken), 20);
        // On a worker with room to spare, they can grow a little too.
        let small = [job("a", 10, true), job("b", 10, true)];
        assert_eq!(room(&small[1], &small[..1], 90, 10), 40);
        // One that frees its memory while it waits need not hold back.
        let frees = job("c", 20, false);
        assert_eq!(room(&frees, &[job("a", 50, true)], available, taken), 50);
        // A newcomer that took all the rest leaves it what is kept for it.
        assert_eq!(room(&alone, &[job("d", 80, false)], available, taken), 20);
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

    #[test]
    fn only_enough_jobs_pause_to_cover_a_memory_shortfall() {
        const G: u64 = 1 << 30;
        let job = |id: &str, gib: u64, rank: u8, frees: bool| Candidate {
            id: id.into(),
            memory: gib * G,
            rank,
            frees,
            chosen: false,
            image: gib * G,
            space: 0,
            started: 0,
        };
        let jobs = [
            job("big", 8, 1, true),
            job("small", 2, 1, true),
            job("low", 1, 2, true),
            job("plain", 4, 2, false),
        ];
        // Low priority goes first, then the smallest job that covers the rest.
        assert_eq!(victims(&jobs, 0, u64::MAX), Vec::<&str>::new());
        assert_eq!(victims(&jobs, G / 2, u64::MAX), ["low"]);
        assert_eq!(victims(&jobs, 2 * G, u64::MAX), ["low", "small"]);
        assert_eq!(victims(&jobs, 4 * G, u64::MAX), ["low", "big"]);
        // Without a single job large enough, the largest goes next.
        assert_eq!(victims(&jobs, 10 * G, u64::MAX), ["low", "big", "small"]);
        // Checkpoints cannot free enough, so everything else stops.
        assert_eq!(
            victims(&jobs, 12 * G, u64::MAX),
            ["low", "big", "small", "plain"]
        );
        // A job already chosen counts first, and one that only waits in
        // memory frees nothing.
        let mut chosen = jobs;
        chosen[0].chosen = true;
        assert_eq!(victims(&chosen, 8 * G, u64::MAX), ["big"]);
        chosen[0].frees = false;
        assert_eq!(victims(&chosen, 2 * G, u64::MAX), ["big", "low", "small"]);
    }

    #[test]
    fn the_job_that_is_cheapest_to_save_pauses() {
        const G: u64 = 1 << 30;
        let job = |id: &str, memory: u64, image: u64, started: u64| Candidate {
            id: id.into(),
            memory: memory * G,
            rank: 1,
            frees: true,
            chosen: false,
            image: image * G,
            space: 0,
            started,
        };
        let mut jobs = vec![
            job("old", 6, 6, 10),
            job("new", 7, 7, 20),
            job("compact", 10, 2, 5),
        ];
        assert_eq!(victims(&jobs, 5 * G, 100 * G), ["compact"]);
        // Of two that cost much the same, the older one goes on.
        assert_eq!(victims(&jobs[..2], 5 * G, 100 * G), ["new"]);
        assert_eq!(victims(&jobs[..2], 9 * G, 100 * G), ["new", "old"]);
        // Its age spares it nothing if it has to stop anyway.
        let large = [
            job("old", 9, 9, 10),
            job("new", 8, 8, 20),
            job("tiny", 1, 1, 5),
        ];
        assert_eq!(victims(&large, 10 * G, 100 * G), ["old", "tiny"]);
        // One that covers only a part never replaces one that covers it all.
        jobs[2].memory = 4 * G;
        assert_eq!(victims(&jobs, 5 * G, 100 * G), ["new"]);
    }

    #[test]
    fn a_job_pauses_only_if_the_disk_can_take_its_image() {
        const G: u64 = 1 << 30;
        let job = |id: &str, memory: u64, space: u64, rank: u8| Candidate {
            id: id.into(),
            memory: memory * G,
            rank,
            frees: true,
            chosen: false,
            image: memory * G,
            space: space * G,
            started: 0,
        };
        // Nobody would even try to save the first with less than 16 GiB.
        let jobs = [job("asked", 4, 16, 2), job("other", 5, 0, 1)];
        assert_eq!(victims(&jobs, 3 * G, 20 * G), ["asked"]);
        assert_eq!(victims(&jobs, 3 * G, 10 * G), ["other"]);
        // Each image leaves less room for the next. One without room waits
        // until the others are complete.
        let jobs = [job("a", 8, 8, 1), job("b", 5, 5, 1), job("c", 2, 2, 1)];
        assert_eq!(victims(&jobs, 9 * G, 100 * G), ["a", "c"]);
        assert_eq!(victims(&jobs, 9 * G, 9 * G), ["a"]);
        // Half of the first image is on the disk already. Nothing has to stop
        // for want of space before it is complete.
        let mut jobs = [job("a", 8, 8, 1), job("b", 5, 5, 1), job("plain", 2, 0, 1)];
        jobs[0].chosen = true;
        jobs[2].frees = false;
        assert_eq!(victims(&jobs, 9 * G, 8 * G), ["a"]);
        assert_eq!(victims(&jobs, 9 * G, 20 * G), ["a", "b"]);
        assert_eq!(victims(&jobs, 14 * G, 20 * G), ["a", "b", "plain"]);
        // Two images are not enough here, so the job without one stops at
        // once. The other still waits for its turn.
        assert_eq!(victims(&jobs, 14 * G, 8 * G), ["a", "plain"]);
        // Nor is there any use in waiting for a job that can never be saved.
        jobs[1].space = 64 * G;
        assert_eq!(victims(&jobs, 9 * G, 8 * G), ["a", "b", "plain"]);
        // A more important job does not stop because a less important one has
        // to wait, unless both have to.
        let jobs = [job("a", 8, 0, 2), job("b", 5, 0, 2), job("c", 2, 0, 1)];
        assert_eq!(victims(&jobs, 9 * G, 12 * G), ["a"]);
        assert_eq!(victims(&jobs, 14 * G, 12 * G), ["a", "c"]);
        // What the first image has taken so far does not end the wait.
        let mut jobs = [job("a", 8, 0, 1), job("b", 8, 10, 1), job("c", 8, 0, 0)];
        jobs[0].chosen = true;
        jobs[0].image = 4 * G;
        assert_eq!(victims(&jobs, 12 * G, 12 * G), ["a"]);
        assert_eq!(victims(&jobs, 12 * G, 9 * G), ["a"]);
        // A guess that does not fit is only the second choice.
        let jobs = [job("a", 8, 0, 1), job("b", 5, 0, 1)];
        assert_eq!(victims(&jobs, 5 * G, 100 * G), ["b"]);
        assert_eq!(victims(&jobs, 8 * G, 5 * G + 1), ["b"]);
        assert_eq!(victims(&jobs, 5 * G, G), ["b"]);
        assert_eq!(victims(&jobs, 9 * G, G), ["a"]);
        // The last resort, once nothing can be saved, is to suspend all.
        let jobs = [job("a", 8, 8, 1), job("b", 5, 5, 1)];
        assert_eq!(victims(&jobs, 5 * G, 5 * G), ["a", "b"]);
    }

    #[test]
    fn a_job_whose_dump_would_be_refused_frees_no_memory() {
        let root = env::temp_dir().join(format!("compute-victims-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("pending")).unwrap();
        // The locks of drains that run the jobs.
        let mut drains = Vec::new();
        let mut run = |n: u32, request: &str, vram: &str| {
            let id = format!("q-{n:020}");
            let dir = root.join(&id);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("command"), format!("60 {request}\0true\0")).unwrap();
            fs::write(root.join("pending").join(&id), "").unwrap();
            for (name, text) in [("cores", "0"), ("held_bytes", "1000"), (VRAM_BYTES, vram)] {
                fs::write(dir.join(name), text).unwrap();
            }
            let drain = File::open(&dir).unwrap();
            drain.lock().unwrap();
            drains.push(drain);
            dir
        };
        let vast = (8191u64 << 40).to_string();
        let asked = run(1, "memory=8191T", "");
        let gpu = run(2, "criu gpu", &vast);
        let choose = || {
            choose_victims(&root, 1).unwrap();
            let chosen = [&asked, &gpu].map(|dir| dir.join(EVICT).exists());
            for dir in [&asked, &gpu] {
                let _ = fs::remove_file(dir.join(EVICT));
            }
            chosen
        };
        // The disk cannot take one's image, nor host memory the other's
        // VRAM, so both have to stop as they are.
        assert_eq!(choose(), [true, true]);
        // Once its GPU state is in host memory, a dump frees that too.
        fs::write(gpu.join(GPU_PARKED), "").unwrap();
        assert_eq!(choose(), [false, true]);
        // What it asked for counts too, also before it uses the device.
        fs::remove_file(gpu.join(GPU_PARKED)).unwrap();
        fs::remove_file(gpu.join(VRAM_BYTES)).unwrap();
        let mut request = crate::resources::Request {
            gpu: true,
            ..Default::default()
        };
        assert!(!gpu_state_stays(&gpu, &request));
        request.vram = 8191 << 40;
        assert!(gpu_state_stays(&gpu, &request));
        fs::remove_dir_all(&root).unwrap();
    }
}
