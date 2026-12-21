//! One durable FIFO per worker. A pending link survives until the result is durable.
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::supervise;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const DEFAULT_ROOT: &str = "/var/lib/compute-queue";
const UNAVAILABLE: &str = "queue unavailable: enable services.compute.queue.user on the worker";

pub fn root() -> PathBuf {
    env::var_os("COMPUTE_QUEUE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT))
}

pub fn is_id(name: &str) -> bool {
    name.strip_prefix("q-")
        .is_some_and(|s| s.len() == 20 && s.bytes().all(|b| b.is_ascii_digit()))
}

pub fn publish(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    let mut file = File::create(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    fs::rename(tmp, dir.join(name))?;
    File::open(dir)?.sync_all()
}

fn decode(data: &[u8]) -> Result<(u32, Vec<OsString>)> {
    let data = data.strip_suffix(&[0]).ok_or("incomplete submission")?;
    let mut fields = data.split(|b| *b == 0);
    let interval = std::str::from_utf8(fields.next().unwrap())?.parse()?;
    let args: Vec<_> = fields.map(|s| OsString::from_vec(s.to_vec())).collect();
    if args.first().is_none_or(|s| s.is_empty()) {
        return Err("missing command".into());
    }
    Ok((interval, args))
}

pub fn submit(args: &[OsString]) -> Result<Vec<u8>> {
    let (interval, command) = match args {
        [flag, rest @ ..] if flag == "--" => (3600, rest),
        [flag, sep, rest @ ..] if flag == "--no-checkpoint" && sep == "--" => (0, rest),
        [flag, seconds, sep, rest @ ..] if flag == "--interval" && sep == "--" => {
            let seconds = seconds
                .to_str()
                .ok_or(crate::HELP)?
                .parse::<std::num::NonZeroU32>()?;
            (seconds.get(), rest)
        }
        _ => return Err(crate::HELP.into()),
    };
    let mut data = format!("{interval}\0").into_bytes();
    for arg in command {
        data.extend_from_slice(arg.as_encoded_bytes());
        data.push(0);
    }
    decode(&data)?;
    Ok(data)
}

pub fn receive(upload: Option<&str>) -> Result<()> {
    let mut data = Vec::new();
    let mut input = io::stdin().lock();
    let mut header = [0; 8];
    input.read_exact(&mut header)?;
    input.read_to_end(&mut data)?;
    if data.len() as u64 != u64::from_be_bytes(header) {
        return Err("truncated submission".into());
    }
    println!("{}", enqueue(&data, upload)?);
    Ok(())
}

pub fn enqueue(data: &[u8], upload: Option<&str>) -> Result<String> {
    let (_, args) = decode(data)?;
    let root = root();
    let pending = root.join("pending");
    if !pending.is_dir() {
        return Err(UNAVAILABLE.into());
    }
    let lock = File::open(&pending)?;
    lock.lock()?;
    let id = format!(
        "q-{:020}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let dir = root.join(&id);
    fs::create_dir(&dir)?;
    if let Some(token) = upload {
        if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid upload token".into());
        }
        let source = root.join(format!(".upload-{token}"));
        if !source.symlink_metadata()?.is_dir() {
            return Err("missing upload directory".into());
        }
        fs::rename(source, dir.join("work"))?;
    } else {
        fs::create_dir(dir.join("work"))?;
    }
    crate::roots::try_protect(&dir, &args);
    publish(&dir, "command", data)?;
    File::open(root)?.sync_all()?;
    fs::hard_link(dir.join("command"), pending.join(&id))?;
    lock.sync_all()?;
    Ok(id)
}

enum Outcome {
    Finished(String),
    // Stopped after a checkpoint. The job stays pending and resumes later.
    Paused,
}

fn finished(status: ExitStatus) -> Outcome {
    Outcome::Finished(if status.success() {
        "completed".into()
    } else {
        format!("failed ({status})")
    })
}

fn paused(root: &Path) -> bool {
    root.join("paused").exists()
}

// Record queue actions alongside the job's own output.
fn note(dir: &Path, message: &str) {
    if let Ok(mut log) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("log"))
    {
        let _ = writeln!(log, "compute: {message}");
    }
}

fn execute(root: &Path, dir: &Path) -> Result<Outcome> {
    let (interval, args) = decode(&fs::read(dir.join("command"))?)?;
    let state = dir.join("compute/jobs/task");
    let mut command = if interval == 0 {
        if dir.join("started").exists() {
            return Ok(Outcome::Finished(
                "interrupted (checkpointing disabled)".into(),
            ));
        }
        let mut cmd = Command::new("nice");
        cmd.args(["-n", "19"]).args(args);
        cmd
    } else {
        if state.join("finished").exists() {
            return Ok(Outcome::Finished("completed".into()));
        }
        let mut cmd = Command::new(env::current_exe()?);
        cmd.env("XDG_STATE_HOME", dir);
        if state.exists() {
            cmd.args(["queue-task", "resume", "task"]);
        } else {
            cmd.args(["queue-task", "run", "task", "--interval"])
                .arg(interval.to_string())
                .arg("--")
                .args(args);
        }
        cmd
    };
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("log"))?;
    {
        // Cancel decides under the same lock whether a job has started.
        let lock = File::open(root.join("pending"))?;
        lock.lock()?;
        if dir.join("cancel").exists() {
            return Ok(Outcome::Finished("cancelled".into()));
        }
        publish(dir, "started", b"")?;
    }
    let cwd = if state.exists() {
        dir.to_owned()
    } else {
        dir.join("work")
    };
    let mut child = command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
    let outcome = watch(root, dir, &mut child, interval != 0);
    // A killed job cannot remove its coordinator port itself.
    crate::shutdown::unregister();
    supervise::reap();
    outcome
}

fn watch(root: &Path, dir: &Path, child: &mut Child, checkpointed: bool) -> Result<Outcome> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(finished(status));
        }
        if dir.join("cancel").exists() {
            return cancel_running(dir, child);
        }
        if paused(root)
            && !crate::shutdown::stopping()
            && let Some(outcome) = pause_running(root, dir, child, checkpointed)?
        {
            return Ok(outcome);
        }
        std::thread::sleep(Duration::from_millis(200));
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

// Checkpoint and stop a job to free its memory, or else suspend it in place.
fn pause_running(
    root: &Path,
    dir: &Path,
    child: &mut Child,
    checkpointed: bool,
) -> Result<Option<Outcome>> {
    if checkpointed
        && let Some(runtime) = crate::shutdown::runtime()
        && runtime.join("port").exists()
    {
        match crate::shutdown::request(&runtime) {
            Ok(()) => {
                let status = supervise::kill_all(child)?;
                if status.signal() != Some(supervise::SIGKILL) {
                    return Ok(Some(finished(status)));
                }
                note(dir, "paused after a checkpoint");
                return Ok(Some(Outcome::Paused));
            }
            Err(err) => note(
                dir,
                &format!("cannot checkpoint for pause ({err}), suspending in memory"),
            ),
        }
    }
    supervise::signal_all(supervise::SIGSTOP)?;
    note(dir, "suspended in memory");
    // ExecStop needs a running job to checkpoint it.
    while paused(root) && !crate::shutdown::stopping() {
        if dir.join("cancel").exists() {
            return cancel_running(dir, child).map(Some);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    supervise::signal_all(supervise::SIGCONT)?;
    note(dir, "resumed");
    Ok(None)
}

fn ids(dir: &Path) -> io::Result<Vec<String>> {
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
        publish(&dir, "result", result.as_bytes())?;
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

// Nothing runs while paused, so cancellations can complete here.
fn wait_while_paused(root: &Path) -> Result<()> {
    while paused(root) && !crate::shutdown::stopping() {
        for id in ids(&root.join("pending"))? {
            if root.join(&id).join("cancel").exists() {
                finish(root, &id, "cancelled")?;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

pub fn drain() -> Result<()> {
    let root = root();
    let lock = File::open(&root)?;
    // Cancel holds this lock briefly when no worker is running.
    lock.lock()?;
    supervise::adopt_orphans()?;
    let pending = root.join("pending");
    'batches: loop {
        let batch = ids(&pending)?;
        if batch.is_empty() {
            return Ok(());
        }
        for id in batch {
            wait_while_paused(&root)?;
            if crate::shutdown::stopping() {
                return Ok(());
            }
            let dir = root.join(&id);
            let result = if dir.join("result").exists() {
                String::new()
            } else {
                match execute(&root, &dir) {
                    Ok(Outcome::Paused) => continue 'batches,
                    Ok(Outcome::Finished(result)) => result,
                    Err(err) => format!("failed ({err})"),
                }
            };
            finish(&root, &id, &result)?;
        }
    }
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
    publish(&dir, "cancel", b"")?;
    {
        let pending = File::open(root.join("pending"))?;
        pending.lock()?;
        let worker = File::open(&root)?;
        // An unstarted job, or any job without a running worker, ends here.
        if !dir.join("started").exists() || worker.try_lock().is_ok() {
            finish(&root, id, "cancelled")?;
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
    println!("{id}  {}", fs::read_to_string(dir.join("result"))?);
    Ok(())
}

pub fn pause(pause: bool) -> Result<()> {
    let root = root();
    if !available() {
        return Err(UNAVAILABLE.into());
    }
    if pause {
        publish(&root, "paused", b"")?;
        println!("Queue paused. A running checkpointed job stops after a new checkpoint.");
    } else {
        match fs::remove_file(root.join("paused")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        }
        File::open(&root)?.sync_all()?;
        println!("Queue resumed");
    }
    Ok(())
}

pub fn status(name: Option<&str>) -> Result<()> {
    let root = root();
    let paused = paused(&root);
    if paused && name.is_none() {
        println!("Queue paused");
    }
    let jobs = match name {
        Some(id) => vec![id.to_owned()],
        None => ids(&root)?,
    };
    for id in jobs {
        let dir = root.join(&id);
        let result = if dir.join("result").exists() {
            fs::read_to_string(dir.join("result"))?
        } else if root.join("pending").join(&id).exists() {
            if dir.join("cancel").exists() {
                "cancelling"
            } else if !dir.join("started").exists() {
                "queued"
            } else if paused {
                "paused"
            } else {
                "running / recovering"
            }
            .into()
        } else if name.is_some() {
            return Err("unknown job".into());
        } else {
            continue;
        };
        let command = fs::read(dir.join("command"))?;
        let (_, args) = decode(&command)?;
        println!("{id}  {result}  {:?}", args[0]);
    }
    Ok(())
}

pub fn logs(id: &str) -> Result<()> {
    io::copy(
        &mut File::open(root().join(id).join("log"))?,
        &mut io::stdout(),
    )?;
    Ok(())
}

/// Pending jobs and whether the worker is paused, for host selection.
pub fn backlog() -> Result<(usize, bool)> {
    let root = root();
    Ok((ids(&root.join("pending"))?.len(), paused(&root)))
}

pub fn available() -> bool {
    root().join("pending").is_dir()
}
