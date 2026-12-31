use crate::{queue, scheduler::Lineage, select, transfer};
use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::io::{BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};

use crate::help::usage;
use crate::validate_name;

/// `compute scheduler VERB ARGS` on the scheduler, over SSH. SSH runs it
/// through a shell, so pass only fixed verbs and validated names.
pub fn on_scheduler(host: &OsStr, verb: &str) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.arg("--").arg(host).args(["compute", "scheduler", verb]);
    ssh
}

/// The output of a scheduler's command that goes on for ever, such as one
/// that follows events, with nobody there. The connection ends with this
/// value.
pub struct Stream {
    pub ssh: Child,
    pub output: Option<BufReader<ChildStdout>>,
}

/// `compute scheduler VERB` on the scheduler HOST, for a service or a status
/// bar. Nobody is there to answer a prompt, and a suspended laptop must
/// notice that its connection has gone. A key that may only read events must
/// not lend its connection to other commands.
pub fn unattended(host: &OsStr, verb: &str) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.arg("-T");
    for option in [
        "BatchMode=yes",
        "ControlPath=none",
        "ConnectTimeout=15",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=4",
    ] {
        ssh.args(["-o", option]);
    }
    ssh.arg("--").arg(host).args(["compute", "scheduler", verb]);
    ssh.stdin(Stdio::null());
    ssh
}

impl Stream {
    /// Run `compute scheduler VERB ARGS` on HOST. QUIET hides why SSH fails.
    pub fn open(host: &str, verb: &str, args: &[&str], quiet: bool) -> std::io::Result<Self> {
        let mut ssh = unattended(host.as_ref(), verb);
        ssh.args(args).stdout(Stdio::piped());
        if quiet {
            ssh.stderr(Stdio::null());
        }
        let mut ssh = ssh.spawn()?;
        let output = ssh.stdout.take().map(BufReader::new);
        Ok(Self { ssh, output })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.ssh.kill();
        let _ = self.ssh.wait();
    }
}

pub fn manage(mut args: Vec<OsString>, client: bool) -> Result<(), Box<dyn Error>> {
    let action = args
        .first()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned();
    let mut action = action.as_str();
    // Other compute processes also send these internal verbs. src/gate.rs lists
    // which of all actions a key may send.
    if crate::help::find(action).is_none()
        && !matches!(
            action,
            "feed" | "follow" | "ready" | "load" | "snapshot" | "grant"
        )
    {
        return Err(crate::help::unknown(action).into());
    }
    // Usage errors name the command as the user typed it.
    let topic = action;
    let remote = if client {
        let name = env::var("COMPUTE_SCHEDULER")
            .map_err(|_| "set COMPUTE_SCHEDULER to the scheduler SSH alias")?;
        validate_name(&name)?;
        if name.starts_with('-') {
            return Err("invalid scheduler alias".into());
        }
        Some(OsString::from(name))
    } else {
        None
    };
    if action == "logs" && args.get(1).is_some_and(|a| a == "-f") {
        args.remove(1);
        args[0] = "follow".into();
        action = "follow";
    }
    if action == "inspect" && args.get(1).is_some_and(|a| a == "--json") && args.len() == 3 {
        args.swap(1, 2);
    }
    if action == "wait" {
        return wait(&args[1..], remote);
    }
    if action == "events" {
        return crate::events::command(&args[1..], remote.as_deref());
    }
    if action == "counts" {
        return crate::counts::command(&args[1..], remote.as_deref());
    }
    if action == "stats" {
        return crate::stats::command(&args[1..], remote.as_deref());
    }
    if action == "top" {
        return crate::top::command(&args[1..], remote.as_deref());
    }
    if action == "feed" && remote.is_none() && args.len() == 1 {
        return crate::top::feed::serve();
    }
    if action == "fetch" {
        return fetch(&args[1..], remote);
    }
    if matches!(action, "submit" | "sweep") {
        return submit(action, &args[1..], remote);
    }
    // Worker-wide controls can name one worker instead of the whole fleet.
    let mut worker = None;
    if matches!(action, "pause" | "resume" | "mode")
        && let Some(i) = args.iter().position(|arg| arg == "--host")
    {
        let host = args
            .get(i + 1)
            .and_then(|s| s.to_str())
            .ok_or_else(|| usage(topic))?;
        validate_name(host)?;
        if host.starts_with('-') || !(client || queue::scheduling()) {
            return Err(usage(topic).into());
        }
        worker = Some(host.to_owned());
        args.drain(i..i + 2);
    }
    let name = args
        .get(1)
        .map(|arg| arg.to_str().ok_or_else(|| usage(topic)))
        .transpose()?;
    let extra = args
        .get(2)
        .map(|s| s.to_str().ok_or_else(|| usage(topic)))
        .transpose()?;
    let queued = name.is_some_and(queue::is_id);
    let valid = match (action, name, extra) {
        ("clean", Some("--older-than"), Some(age)) => {
            crate::jobs::seconds(age).is_ok() && age.bytes().all(|b| b.is_ascii_alphanumeric())
        }
        ("clean", _, None) => queued,
        ("priority", _, Some("high" | "normal" | "low")) => queued,
        ("inspect", _, None | Some("--json")) => queued,
        ("restore", _, number) => queued && number.is_none_or(|n| n.parse::<u64>().is_ok()),
        ("ready" | "follow" | "checkpoint" | "retry" | "logs" | "cancel", _, None) => queued,
        ("snapshot", _, None | Some("--remove")) => queued,
        // A client names its own host, and the scheduler asks that worker.
        ("grant", _, host) => queued && host.is_none_or(|h| validate_name(h).is_ok()),
        (
            "mode",
            None
            | Some("background" | "quiet" | "idle-only" | "disabled" | "unlimited" | "default"),
            None,
        ) => true,
        ("nodes" | "status" | "pause" | "resume" | "load", None, None)
        | ("nodes", Some("--json"), None)
        | ("pause", Some("--gpu"), None)
        | ("wake", Some(_), None) => true,
        ("status" | "pause" | "resume", Some(_), None) => queued && worker.is_none(),
        ("drain", _, None) => !queued,
        _ => false,
    };
    if args.len() > 3 || !valid {
        return Err(usage(topic).into());
    }
    if let Some(name) = name {
        validate_name(name)?;
        if action == "drain" && name.starts_with('-') {
            return Err(usage(topic).into());
        }
    }

    // SSH invokes a shell. Forward only the fixed verbs and validated names.
    if let Some(host) = remote {
        return Err(on_scheduler(&host, action)
            .args(&args[1..])
            .args(worker.iter().flat_map(|w| ["--host", w]))
            .exec()
            .into());
    }

    if queue::scheduling() && crate::scheduler::route(action, name, &args, worker.as_deref())? {
        return Ok(());
    }
    if queue::scheduling() && action == "status" {
        return queue::status(name);
    }
    if action == "mode" {
        return crate::pressure::command(name);
    }
    if action == "clean" {
        return match (name, extra) {
            (Some(id), None) => {
                remove(id)?;
                println!("{id}");
                Ok(())
            }
            _ => crate::jobs::clean(extra.ok_or_else(|| usage(topic))?),
        };
    }
    if let ("wake", Some(target)) = (action, name) {
        return crate::wake::send(target);
    }

    if let Some(id) = name.filter(|id| queue::is_id(id)) {
        return match action {
            "ready" if queue::root().join(id).join("result").is_file() => Ok(()),
            "ready" => Err("result not collected yet".into()),
            "status" => queue::status(Some(id)),
            "logs" => queue::logs(id),
            "cancel" => queue::cancel(id),
            _ => crate::jobs::action(action, id, extra),
        };
    }
    match (action, name) {
        ("pause", mode) => queue::pause(Some(mode.unwrap_or(""))),
        ("resume", None) => queue::pause(None),
        ("drain", None) => queue::drain_worker(),
        ("load", None) => select::report(),
        ("status", None) if queue::available() => queue::status(None),
        ("status", None) => {
            println!("No queue on this host");
            Ok(())
        }
        _ => Err(usage(topic).into()),
    }
}

fn fetch(args: &[OsString], remote: Option<OsString>) -> Result<(), Box<dyn Error>> {
    let (mut clean, mut snapshot, mut input, mut rest) = (false, false, None, args);
    let (id, destination) = loop {
        rest = match rest {
            [flag, rest @ ..] if flag == "--clean" => {
                clean = true;
                rest
            }
            [flag, rest @ ..] if flag == "--snapshot" => {
                snapshot = true;
                rest
            }
            [flag, dir, rest @ ..] if flag == "--input" => {
                input = Some(Path::new(dir));
                rest
            }
            [id, destination] => break (id, destination),
            _ => return Err(usage("fetch").into()),
        };
    };
    // Cleaning needs a finished job, and a snapshot is for an unfinished one.
    if clean && snapshot {
        return Err(usage("fetch").into());
    }
    let id = id.to_str().ok_or_else(|| usage("fetch"))?;
    transfer::fetch(remote.as_deref(), id, destination.as_ref(), snapshot, input)?;
    if clean {
        // The fetched files are already synced, so a failed cleanup only warns.
        let removed = match &remote {
            Some(host) => on_scheduler(host, "clean")
                .arg(id)
                .stdout(Stdio::null())
                .status()?
                .success(),
            None => remove(id).map_err(|e| eprintln!("compute: {e}")).is_ok(),
        };
        if !removed {
            eprintln!(
                "fetched {id}, but cleanup failed. If compute status still lists it, \
                 run compute clean {id} later"
            );
        }
    }
    Ok(())
}

fn submit(action: &str, args: &[OsString], remote: Option<OsString>) -> Result<(), Box<dyn Error>> {
    let queue::Options {
        mut job,
        input,
        nix,
        host,
        wake,
        release,
        fork,
    } = queue::submit(action, args)?;
    let target = host
        .as_deref()
        .unwrap_or("auto".as_ref())
        .to_str()
        .ok_or_else(|| usage(action))?;
    validate_name(target)?;
    if target.starts_with('-') {
        return Err("invalid worker".into());
    }
    if job.meta.notify && remote.is_none() && !queue::scheduling() {
        return Err("--notify needs a scheduler, which records events".into());
    }
    let _root = if let Some((kind, spec)) = nix {
        let (guard, environment) =
            crate::nix::resolve(&kind, &spec, remote.as_deref(), &mut job.args)?;
        job.environment = Some(environment);
        Some(guard)
    } else {
        None
    };
    let data = job.encode();
    // The worker on this host takes a copy meanwhile, in case the job runs
    // here.
    let offer = input
        .as_ref()
        .filter(|_| remote.is_some())
        .and_then(|path| crate::offer::start(path.as_ref(), target));
    // A later submission of the same directory can go by these inputs, unless
    // the scheduler is to drop them.
    let source = input
        .as_ref()
        .filter(|_| remote.is_some() && !release)
        .and_then(|path| crate::offer::source(path.as_ref()));
    let mut upload = input
        .map(|path| transfer::stage(queue::SCHEDULER_ROOT, remote.as_deref(), path.as_ref()))
        .transpose()?;
    let offer = offer.and_then(crate::offer::Offer::settle);
    let Some(host) = remote else {
        let id = if queue::scheduling() {
            let mut lineage = Lineage::default();
            if let Some(source) = &fork {
                upload = Some(crate::scheduler::fork_input(source, target)?);
                lineage = Lineage::of(&queue::root().join(source));
            }
            let input = upload.as_deref().map(|key| lineage.input(key));
            crate::scheduler::hold(&data, input, target, wake, release)?
        } else if fork.is_some() {
            return Err("--input-from needs a scheduler".into());
        } else {
            queue::enqueue(&data, upload.as_deref())?
        };
        println!("{id}");
        return Ok(());
    };
    let mut ssh = Command::new("ssh");
    ssh.arg("-T").arg("--").arg(host).arg("compute");
    ssh.arg("queue-hold")
        .arg(target)
        .arg(if wake { "1" } else { "0" })
        // The scheduler clones a job's inputs in place of an upload.
        .args(upload.or(fork))
        .args(match &source {
            Some(source) => Some(format!("{}{source}", crate::offer::FROM)),
            None if release => Some("release".into()),
            None => offer.as_ref().map(|_| "keep".into()),
        })
        .args(offer);
    let mut ssh = ssh.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut stdin = ssh.stdin.take().unwrap();
    let sent = stdin
        .write_all(&(data.len() as u64).to_be_bytes())
        .and_then(|_| stdin.write_all(&data));
    drop(stdin);
    let output = ssh.wait_with_output()?;
    sent?;
    if !output.status.success() {
        return Err(format!(
            "submission failed ({}), check status before retrying",
            output.status
        )
        .into());
    }
    print!("{}", String::from_utf8_lossy(&output.stdout));
    Ok(())
}

fn remove(id: &str) -> Result<(), Box<dyn Error>> {
    if queue::scheduling() {
        crate::scheduler::clean(id)
    } else {
        crate::jobs::remove(id)
    }
}

// One connection waits for every job, so a driver need not hold one per job.
fn wait(args: &[OsString], remote: Option<OsString>) -> Result<(), Box<dyn Error>> {
    let (mut any, mut json, mut ids) = (false, false, Vec::new());
    for arg in args {
        match arg.to_str().ok_or_else(|| usage("wait"))? {
            "--any" => any = true,
            "--json" => json = true,
            id if queue::is_id(id) => {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            _ => return Err(usage("wait").into()),
        }
    }
    if ids.is_empty() {
        return Err(usage("wait").into());
    }
    if let Some(host) = remote {
        return Err(on_scheduler(&host, "wait")
            .args(any.then_some("--any"))
            .args(json.then_some("--json"))
            .args(&ids)
            .exec()
            .into());
    }
    std::process::exit(crate::jobs::wait(&ids, any, json)?)
}
