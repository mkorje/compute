mod batch;
mod btrfs;
// compute-keeper uses the rest.
#[allow(dead_code)]
mod caps;
mod client;
mod clock;
mod compat;
mod criu;
mod gate;
mod help;
mod jobs;
mod keeper;
mod landlock;
mod nix;
mod pressure;
mod queue;
mod reclaim;
mod resources;
mod roots;
mod scheduler;
mod select;
mod shutdown;
mod snapshot;
mod storage;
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

/// Internal commands that other compute processes run report only this.
const INVALID: &str = "invalid arguments for an internal command";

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

/// The drain passes only a CRIU job's supervisor compute-keeper's socket.
/// It and the supervisor decide from records that the job can edit, so
/// refuse a job whose records disagree, rather than hand a DMTCP job the
/// keeper or run a CRIU job without it.
fn agree(criu: bool) -> Result<(), Box<dyn Error>> {
    if criu == criu::keeper() {
        Ok(())
    } else {
        Err("the job's records disagree on whether it is a CRIU job".into())
    }
}

/// What a request for help asks about: None for the overview, or one
/// command. Help for a job's own command, after "--", is not compute's.
fn help_topic<'a>(words: &[&'a str]) -> Option<Option<&'a str>> {
    match words {
        [] | ["--help" | "-h"] | ["help"] => Some(None),
        ["help", topic, ..] => Some(Some(topic)),
        ["scheduler" | "worker", rest @ ..]
            if rest.first().is_some_and(|w| help::find(w).is_some()) =>
        {
            help_topic(rest)
        }
        [verb, rest @ ..] if help::find(verb).is_some() && help::requested(rest) => {
            Some(Some(verb))
        }
        _ => None,
    }
}

fn run() -> Result<ExitCode, Box<dyn Error>> {
    // Only compute-keeper uses a CRIU worker's capabilities, which systemd
    // also hands to the unit's other processes, such as ExecStop.
    caps::clear()?;
    criu::claim_keeper()?;
    if let Some(action) = env::var_os("CRTOOLS_SCRIPT_ACTION") {
        return Ok(criu::hook(&action));
    }
    let words: Vec<OsString> = env::args_os().skip(1).collect();
    let text: Vec<&str> = words.iter().map(|w| w.to_str().unwrap_or("")).collect();
    if let Some(topic) = help_topic(&text) {
        match topic {
            None => println!("{}", help::overview()),
            Some(name) => {
                println!(
                    "{}",
                    help::page(help::find(name).ok_or_else(|| help::unknown(name))?)
                )
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    if text == ["--version"] {
        println!("compute {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::SUCCESS);
    }
    let mut args = words.into_iter();
    let first = args.next().unwrap_or_default();
    if first == "ssh-gate" {
        let role = args.next().ok_or(INVALID)?;
        gate::serve(role.to_str().ok_or(INVALID)?)?;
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
    if first == "queue-reclaim" || first == "scheduler-reclaim" {
        if first == "scheduler-reclaim" {
            queue::enter_scheduler();
        }
        reclaim::run(&queue::root(), queue::scheduling())?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "queue-drain" {
        queue::drain()?;
        return Ok(ExitCode::SUCCESS);
    }
    if matches!(
        first.to_str(),
        Some("dispatch" | "scheduler-space" | "queue-hold" | "scheduler")
    ) {
        queue::enter_scheduler();
    }
    if first == "scheduler-space" || first == "queue-space" {
        let target = args.next().ok_or(INVALID)?;
        println!("{}", storage::probe(target.to_str().ok_or(INVALID)?)?);
        return Ok(ExitCode::SUCCESS);
    }
    if first == "dispatch" {
        scheduler::tick()?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "queue-hold" {
        let target = args.next().ok_or(INVALID)?;
        let wake = args.next().ok_or(INVALID)?;
        let token = args.next();
        let mut origin = None;
        let token = match token
            .as_deref()
            .map(|s| s.to_str().ok_or(INVALID))
            .transpose()?
        {
            // A job ID asks for a copy of that job's original inputs.
            Some(source) if queue::is_id(source) => {
                let token = scheduler::fork_input(source)?;
                origin = Some(scheduler::origin(&queue::root().join(source)));
                Some(token)
            }
            other => other.map(str::to_owned),
        };
        let release = args.next().is_some_and(|arg| arg == "release");
        println!(
            "{}",
            scheduler::hold(
                &queue::payload()?,
                token.as_deref(),
                origin.as_deref(),
                target.to_str().ok_or(INVALID)?,
                wake == "1",
                release,
            )?
        );
        return Ok(ExitCode::SUCCESS);
    }
    if matches!(
        first.to_str(),
        Some("queue-deliver" | "queue-poll" | "queue-withdraw" | "queue-ack")
    ) {
        let id = args.next().ok_or(INVALID)?;
        let key = args.next().ok_or(INVALID)?;
        let host = args.next();
        scheduler::worker(
            first.to_str().unwrap(),
            id.to_str().ok_or(INVALID)?,
            key.to_str().ok_or(INVALID)?,
            host.as_deref()
                .map(|h| h.to_str().ok_or(INVALID))
                .transpose()?,
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "queue-reuse" || first == "queue-keep" {
        let origin = args.next().ok_or(INVALID)?;
        let key = args.next().ok_or(INVALID)?;
        let (origin, key) = (
            origin.to_str().ok_or(INVALID)?,
            key.to_str().ok_or(INVALID)?,
        );
        if first == "queue-reuse" {
            transfer::reuse(origin, key)?;
        } else {
            transfer::keep(origin, key)?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    if first == "worker-control" {
        let id = args.next().ok_or(INVALID)?;
        let key = args.next().ok_or(INVALID)?;
        scheduler::control(
            id.to_str().ok_or(INVALID)?,
            key.to_str().ok_or(INVALID)?,
            args.collect(),
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    if first == "scheduler" || first == "worker" {
        client::manage(args.collect(), false)?;
        return Ok(ExitCode::SUCCESS);
    }
    if first != "queue-task" {
        client::manage(env::args_os().skip(1).collect(), true)?;
        return Ok(ExitCode::SUCCESS);
    }
    let action = args.next().ok_or(INVALID)?;
    let name = args.next().ok_or(INVALID)?;
    let dir = job_dir(name.to_str().ok_or(INVALID)?)?;
    // The drain runs every job inside its sandbox, from the job's directory.
    let root = dir
        .ancestors()
        .nth(3)
        .filter(|root| {
            root.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(queue::is_id)
        })
        .ok_or("queue-task runs only inside a worker's queue")?
        .to_owned();
    let mut command = Command::new("nice");
    // The job keeps its state in its home, like a job without checkpoints.
    command.args(["-n", "19"]).env_remove("XDG_STATE_HOME");
    let lock;
    let mut snapshots = None;
    // Some(job) launches with CRIU, and Some(None) resumes with CRIU.
    let mut criu_job = None;
    let open_snapshots = || snapshot::Snapshots::open(&dir, root.join("work"));
    match action.to_str() {
        Some("run") => {
            let mut separator = args.next().ok_or(INVALID)?;
            let mut interval = NonZeroU32::new(3600).unwrap();
            if separator == "--interval" {
                interval = args
                    .next()
                    .ok_or(INVALID)?
                    .to_str()
                    .ok_or(INVALID)?
                    .parse()?;
                separator = args.next().ok_or(INVALID)?;
            }
            let criu = separator == "--criu";
            if criu {
                separator = args.next().ok_or(INVALID)?;
            }
            agree(criu)?;
            if separator != "--" || args.len() == 0 {
                return Err(INVALID.into());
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
            if criu {
                queue::publish(&dir, "criu", b"")?;
                if env::var_os("COMPUTE_SNAPSHOT_WORK").is_some() {
                    queue::publish(&dir, "paired", b"")?;
                }
                criu_job = Some(Some(job));
            } else {
                command
                    .args(["dmtcp_launch", "--new-coordinator", "--coord-port", "0"])
                    .args(shutdown::register(&dir)?);
                // The hook records the job's clocks for a restore, and pairs
                // its files with each image.
                let plugin = env::var_os("COMPUTE_DMTCP_PLUGIN");
                if env::var_os("COMPUTE_SNAPSHOT_WORK").is_some() {
                    if plugin.is_none() {
                        return Err("missing DMTCP snapshot plugin".into());
                    }
                    snapshots = Some(open_snapshots()?);
                    queue::publish(&dir, "paired", b"")?;
                }
                if let Some(plugin) = plugin {
                    command.arg("--with-plugin").arg(plugin);
                }
                command
                    .arg("--interval")
                    .arg(if shutdown::runtime().is_some() {
                        "0".into()
                    } else {
                        interval.to_string()
                    })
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
            agree(dir.join("criu").exists())?;
            if dir.join("criu").exists() {
                // Choose the images first, since the working tree pairs with them.
                criu::choose(&dir)?;
                compat::compare(&dir.join("current"));
                if dir.join("paired").exists() {
                    snapshot::restore_work(&dir, &root.join("work"))?;
                }
                criu_job = Some(None);
            } else {
                let paired = dir.join("paired").exists();
                // A paired job can still roll back to its last single-process pair.
                if dir.join(snapshot::MULTIPROCESS).exists()
                    && snapshot::single_image(&if paired {
                        dir.join("current")
                    } else {
                        dir.clone()
                    })
                    .is_err()
                {
                    return Err(
                        "cannot resume: the job had more than one process when it was \
                                checkpointed. Resubmit it with --criu or --no-checkpoint"
                            .into(),
                    );
                }
                let images = if paired {
                    let manager = open_snapshots()?;
                    let images = manager.restore()?;
                    snapshots = Some(manager);
                    images
                } else {
                    snapshot::restore_point(&dir)?
                };
                if let Some(checkpoint) = images[0].parent() {
                    compat::compare(checkpoint);
                }
                // Discard what other checkpoints and a failed dump left, so
                // that the drain cannot mistake a later failure of the job
                // itself for another.
                snapshot::tidy(&dir, &images[0])?;
                use std::os::unix::ffi::OsStringExt;
                let cwd = OsString::from_vec(queue::read_job_file(&dir.join("cwd"))?);
                // The restored job takes this working directory, and the
                // coordinator writes its restart script into the variable's.
                command
                    .current_dir(cwd)
                    .env("DMTCP_CHECKPOINT_DIR", &dir)
                    .args(["dmtcp_restart", "--new-coordinator", "--coord-port", "0"])
                    .args(shutdown::register(&dir)?)
                    .arg("--interval")
                    .arg(if shutdown::runtime().is_some() {
                        "0".into()
                    } else {
                        queue::read_job_text(&dir.join("interval"))?
                    })
                    .arg("--ckptdir")
                    .arg(&dir)
                    .args(images);
            }
        }
        _ => return Err(INVALID.into()),
    }
    if criu_job.is_none() {
        // DMTCP's coordinator and the job write only their own trees and
        // the engine's state, never the records of the job's resources and
        // result. DMTCP reads its parent's /proc entry, which Landlock hides
        // from a nested domain, so this supervisor enters the job's domain
        // itself, now that it has restored the job's tree. Landlock confines
        // only the calling thread.
        if fs::read_dir("/proc/self/task")?.count() != 1 {
            return Err("the supervisor must be single-threaded to confine itself".into());
        }
        queue::confine(&root, queue::Confined::Checkpointed)?.enter()?;
    }
    eprintln!("Job directory: {}", dir.display());
    let status = match (criu_job, snapshots) {
        (Some(Some(job)), _) => criu::launch(&dir, job)?,
        (Some(None), _) => criu::resume(&dir)?,
        (None, snapshots) => snapshot::run(&dir, snapshots.as_ref(), &mut command)?,
    };
    shutdown::unregister();
    if status.success() {
        queue::publish(&dir, "finished", b"")?;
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
