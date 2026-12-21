mod caps;
mod client;
mod criu;
mod jobs;
mod nix;
mod pressure;
mod queue;
mod resources;
mod roots;
mod scheduler;
mod select;
mod shutdown;
mod snapshot;
mod supervise;
mod transfer;
mod wake;

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File};
use std::num::NonZeroU32;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const HELP: &str = "Usage:
  compute local run NAME [--interval SECONDS] -- COMMAND [ARG...]
  compute local resume NAME
  compute [--host SSH_ALIAS|local|auto] submit [--input DIR] [--criu] [--interval SECONDS|--no-checkpoint] -- COMMAND [ARG...]
    [--cpus N] [--memory SIZE] [--threads N] [--gpu] [--vram SIZE] (before --)
    [--devshell FLAKE | --package INSTALLABLE | --flake INSTALLABLE]
    [--name TEXT] [--description TEXT] [--time-limit 2h] [--retries N] [--priority high|normal|low]
    [--scheduler HOST] [--wait-for-host] [--wake]
  compute [--host HOST] wait|checkpoint|retry|pause|resume ID
  compute [--host HOST] inspect ID [--json]
  compute [--host HOST] logs [-f] ID
  compute [--host HOST] priority ID high|normal|low
  compute [--host HOST] clean --older-than 30d
  compute [--host HOST] mode [background|quiet|idle-only|disabled|unlimited|default]
  compute nodes
  compute [--host SSH_ALIAS|local] wake TARGET
  compute [--host SSH_ALIAS|local] fetch ID NEW_DIR
  compute [--host SSH_ALIAS|local|all] status [NAME|HOST:ID]
  compute [--host SSH_ALIAS|local] start NAME
  compute [--host SSH_ALIAS|local] logs NAME
  compute [--host SSH_ALIAS|local] cancel ID
  compute [--host SSH_ALIAS|local] pause [--gpu]
  compute [--host SSH_ALIAS|local] resume|load

Runs a single CPU process in the foreground at nice 19.
Checkpoints every 3600 seconds by default. Use a fresh name for each run.
With --host auto, submit picks the least busy worker in COMPUTE_HOSTS and
prints HOST:ID. Commands accept HOST:ID in place of --host and an ID.
--criu checkpoints with CRIU, which also saves CUDA state, on workers that
enable it.";

fn validate_name(name: &str) -> Result<(), Box<dyn Error>> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err("use letters, digits, hyphens or underscores for NAME".into());
    }
    Ok(())
}

fn job_dir(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    validate_name(name)?;
    let state = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .ok_or("set HOME or XDG_STATE_HOME")?;
    Ok(state.join("compute/jobs").join(name))
}

fn run() -> Result<ExitCode, Box<dyn Error>> {
    if let Some(action) = env::var_os("CRTOOLS_SCRIPT_ACTION") {
        return Ok(criu::hook(&action));
    }
    let mut args = env::args_os().skip(1);
    let first = args.next().unwrap_or_default();
    if first.is_empty() || first == "--help" || first == "-h" {
        println!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    if first == "checkpoint-active" {
        shutdown::checkpoint()?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "monitor-pressure" {
        pressure::monitor()?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "queue-drain" {
        queue::drain()?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "dispatch" {
        scheduler::tick()?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "queue-hold" {
        let target = args.next().ok_or(HELP)?;
        let wake = args.next().ok_or(HELP)?;
        let token = args.next();
        println!(
            "{}",
            scheduler::hold(
                &queue::payload()?,
                token.as_deref().and_then(|s| s.to_str()),
                target.to_str().ok_or(HELP)?,
                wake == "1"
            )?
        );
        return Ok(ExitCode::SUCCESS);
    }
    if matches!(
        first.to_str(),
        Some("queue-deliver" | "queue-poll" | "queue-ack")
    ) {
        let id = args.next().ok_or(HELP)?;
        let key = args.next().ok_or(HELP)?;
        scheduler::worker(
            first.to_str().unwrap(),
            id.to_str().ok_or(HELP)?,
            key.to_str().ok_or(HELP)?,
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "queue-receive" {
        queue::receive(None)?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "queue-import" {
        let token = args.next().ok_or(HELP)?;
        queue::receive(Some(token.to_str().ok_or(HELP)?))?;
        return Ok(ExitCode::SUCCESS);
    }
    let queued = first == "queue-task";
    if !queued && first != "local" {
        client::manage(env::args_os().skip(1).collect())?;
        return Ok(ExitCode::SUCCESS);
    }
    let action = args.next().ok_or(HELP)?;
    let name = args.next().ok_or(HELP)?;
    let dir = job_dir(name.to_str().ok_or(HELP)?)?;
    let mut command = Command::new("nice");
    command.args(["-n", "19"]);
    let lock;
    let mut snapshots = None;
    // Some(job) launches with CRIU, and Some(None) resumes with CRIU.
    let mut criu_job = None;
    let open_snapshots = || {
        let root = dir.ancestors().nth(3).ok_or("invalid queue layout")?;
        if !queued
            || !root
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(queue::is_id)
        {
            return Err("snapshots require a managed queue job".into());
        }
        Ok::<_, Box<dyn Error>>(snapshot::Snapshots::open(&dir, root.join("work"))?)
    };
    match action.to_str() {
        Some("run") => {
            let mut separator = args.next().ok_or(HELP)?;
            let mut interval = NonZeroU32::new(3600).unwrap();
            if separator == "--interval" {
                interval = args.next().ok_or(HELP)?.to_str().ok_or(HELP)?.parse()?;
                separator = args.next().ok_or(HELP)?;
            }
            let criu = separator == "--criu";
            if criu {
                if !queued {
                    return Err("CRIU jobs run only in a worker's queue".into());
                }
                separator = args.next().ok_or(HELP)?;
            }
            if separator != "--" || args.len() == 0 {
                return Err(HELP.into());
            }
            let job: Vec<OsString> = args.collect();
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir.parent().unwrap())?;
            DirBuilder::new().mode(0o700).create(&dir)?;
            lock = File::open(&dir)?;
            lock.try_lock()?;
            // DMTCP syncs its images. Without this metadata they cannot be restored.
            queue::publish(&dir, "interval", interval.to_string().as_bytes())?;
            queue::publish(
                &dir,
                "cwd",
                env::current_dir()?.as_os_str().as_encoded_bytes(),
            )?;
            for path in dir.ancestors().skip(1).take(3) {
                File::open(path)?.sync_all()?;
            }
            roots::try_protect(&dir, &job);
            if criu {
                queue::publish(&dir, "criu", b"")?;
                criu_job = Some(Some(job));
            } else {
                command
                    .args(["dmtcp_launch", "--new-coordinator", "--coord-port", "0"])
                    .args(shutdown::register(&dir)?);
                if queued && env::var_os("COMPUTE_SNAPSHOT_WORK").is_some() {
                    let plugin = env::var_os("COMPUTE_DMTCP_PLUGIN")
                        .ok_or("missing DMTCP snapshot plugin")?;
                    snapshots = Some(open_snapshots()?);
                    queue::publish(&dir, "paired", b"")?;
                    command.arg("--with-plugin").arg(plugin);
                }
                command
                    .arg("--interval")
                    .arg(interval.to_string())
                    .arg("--ckptdir")
                    .arg(&dir)
                    .args(job);
            }
        }
        Some("resume") if args.len() == 0 => {
            lock = File::open(&dir)?;
            lock.try_lock()?;
            if dir.join("finished").exists() {
                return Err("job already completed".into());
            }
            if dir.join("criu").exists() {
                criu_job = Some(None);
            } else {
                let image = if dir.join("paired").exists() {
                    let manager = open_snapshots()?;
                    let image = manager.restore()?;
                    snapshots = Some(manager);
                    image
                } else {
                    snapshot::single_image(&dir)?
                };
                use std::os::unix::ffi::OsStringExt;
                let cwd = OsString::from_vec(fs::read(dir.join("cwd"))?);
                command
                    .current_dir(cwd)
                    .args(["dmtcp_restart", "--new-coordinator", "--coord-port", "0"])
                    .args(shutdown::register(&dir)?)
                    .arg("--interval")
                    .arg(fs::read_to_string(dir.join("interval"))?)
                    .arg("--ckptdir")
                    .arg(&dir)
                    .arg(image);
            }
        }
        _ => return Err(HELP.into()),
    }
    eprintln!("Job directory: {}", dir.display());
    let status = match (criu_job, snapshots) {
        (Some(Some(job)), _) => criu::launch(&dir, job)?,
        (Some(None), _) => criu::resume(&dir)?,
        (None, Some(manager)) => manager.run(&mut command)?,
        (None, None) => command.status()?,
    };
    shutdown::unregister();
    if status.success() {
        queue::publish(&dir, "finished", b"")?;
        if let Err(err) = roots::release(&dir) {
            eprintln!("compute: cannot release store paths: {err}");
        }
    }
    Ok(ExitCode::from(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)) as u8,
    ))
}

fn main() -> ExitCode {
    run().unwrap_or_else(|error| {
        eprintln!("compute: {error}");
        ExitCode::FAILURE
    })
}
