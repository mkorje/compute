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

pub fn manage(args: Vec<OsString>, client: bool) -> Result<(), Box<dyn Error>> {
    let action = args.first().and_then(|s| s.to_str()).unwrap_or_default();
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
    let remote = client.then(scheduler).transpose()?;
    // These read their arguments themselves, and forward what they need.
    let rest = &args[1..];
    match action {
        "wait" => return wait(rest, remote),
        "events" => return crate::events::command(rest, remote.as_deref()),
        "counts" => return crate::counts::command(rest, remote.as_deref()),
        "stats" => return crate::stats::command(rest, remote.as_deref()),
        "top" => return crate::top::command(rest, remote.as_deref()),
        "feed" if remote.is_none() && rest.is_empty() => return crate::top::feed::serve(),
        "fetch" => return fetch(rest, remote),
        "submit" | "sweep" => return submit(action, rest, remote),
        _ => {}
    }
    let command = Checked::read(args, client || queue::scheduling())?;
    match remote {
        Some(host) => Err(command.forward(&host).into()),
        None => command.run(),
    }
}

/// The SSH alias of the scheduler that this client uses.
fn scheduler() -> Result<OsString, Box<dyn Error>> {
    let name = env::var("COMPUTE_SCHEDULER")
        .map_err(|_| "set COMPUTE_SCHEDULER to the scheduler SSH alias")?;
    validate_name(&name)?;
    if name.starts_with('-') {
        return Err("invalid scheduler alias".into());
    }
    Ok(name.into())
}

/// A command for the scheduler or a worker that takes only what `read` lets
/// through: fixed words, checked names and numbers. So SSH may pass it on.
#[derive(Debug)]
struct Checked {
    /// Its verb, then its arguments.
    words: Vec<String>,
    /// The one worker that a control of whole workers is for.
    worker: Option<String>,
}

impl Checked {
    /// Check the verb and arguments in ARGS. HOSTS says whether they can name
    /// a worker with --host.
    fn read(mut args: Vec<OsString>, hosts: bool) -> Result<Self, Box<dyn Error>> {
        // Usage errors name the command as the user typed it.
        let topic = args[0].to_string_lossy().into_owned();
        let usage = || usage(&topic);
        if topic == "logs" && args.get(1).is_some_and(|a| a == "-f") {
            args.remove(1);
            args[0] = "follow".into();
        }
        if topic == "inspect" && args.get(1).is_some_and(|a| a == "--json") && args.len() == 3 {
            args.swap(1, 2);
        }
        // Worker-wide controls can name one worker instead of the whole fleet.
        let mut worker = None;
        if matches!(&*topic, "pause" | "resume" | "mode")
            && let Some(i) = args.iter().position(|arg| arg == "--host")
        {
            let host = args.get(i + 1).and_then(|s| s.to_str()).ok_or_else(usage)?;
            validate_name(host)?;
            if host.starts_with('-') || !hosts {
                return Err(usage().into());
            }
            worker = Some(host.to_owned());
            args.drain(i..i + 2);
        }
        let words = args.into_iter().map(OsString::into_string);
        let words: Vec<String> = words.collect::<Result<_, _>>().map_err(|_| usage())?;
        let command = Self { words, worker };
        let valid = match command.words()[..] {
            [
                "clean" | "ready" | "follow" | "checkpoint" | "retry" | "logs" | "cancel"
                | "inspect" | "restore" | "snapshot" | "grant",
                id,
            ]
            | ["priority", id, "high" | "normal" | "low"]
            | ["inspect", id, "--json"]
            | ["snapshot", id, "--remove"] => queue::is_id(id),
            ["restore", id, number] => queue::is_id(id) && number.parse::<u64>().is_ok(),
            // A client names its own host, and the scheduler asks that worker.
            ["grant", id, host] => queue::is_id(id) && validate_name(host).is_ok(),
            ["clean", "--older-than", age] => {
                crate::jobs::seconds(age).is_ok() && age.bytes().all(|b| b.is_ascii_alphanumeric())
            }
            ["nodes" | "status" | "pause" | "resume" | "mode" | "drain" | "load"]
            | ["nodes", "--json"]
            | ["pause", "--gpu"]
            | [
                "mode",
                "background" | "quiet" | "idle-only" | "disabled" | "unlimited" | "default",
            ] => true,
            ["status" | "pause" | "resume", id] => queue::is_id(id) && command.worker.is_none(),
            ["wake", target] => {
                validate_name(target)?;
                true
            }
            ["drain", worker] => {
                validate_name(worker)?;
                !worker.starts_with('-') && !queue::is_id(worker)
            }
            _ => false,
        };
        if valid {
            Ok(command)
        } else {
            Err(usage().into())
        }
    }

    fn words(&self) -> Vec<&str> {
        self.words.iter().map(String::as_str).collect()
    }

    /// Have the scheduler HOST run it in place of this process. Returns only
    /// if that fails.
    fn forward(&self, host: &OsStr) -> std::io::Error {
        on_scheduler(host, &self.words[0])
            .args(&self.words[1..])
            .args(self.worker.iter().flat_map(|w| ["--host", w]))
            .exec()
    }

    /// Run it on this host's scheduler or worker.
    fn run(&self) -> Result<(), Box<dyn Error>> {
        let words = self.words();
        if queue::scheduling() {
            if crate::scheduler::route(&words, self.worker.as_deref())? {
                return Ok(());
            }
            if let ["status", ref name @ ..] = words[..] {
                return queue::status(name.first().copied());
            }
        }
        match words[..] {
            ["mode", ref choice @ ..] => crate::pressure::command(choice.first().copied()),
            ["clean", "--older-than", age] => crate::jobs::clean(age),
            ["clean", id] => {
                remove(id)?;
                println!("{id}");
                Ok(())
            }
            ["wake", target] => crate::wake::send(target),
            ["ready", id] if queue::root().join(id).join("result").is_file() => Ok(()),
            ["ready", _] => Err("result not collected yet".into()),
            ["logs", id] => queue::logs(id),
            ["cancel", id] => queue::cancel(id),
            ["pause"] => queue::pause(Some("")),
            ["pause", "--gpu"] => queue::pause(Some("--gpu")),
            ["resume"] => queue::pause(None),
            ["drain"] => queue::drain_worker(),
            ["load"] => select::report(),
            ["status", id] => queue::status(Some(id)),
            ["status"] if queue::available() => queue::status(None),
            ["status"] => {
                println!("No queue on this host");
                Ok(())
            }
            [action, id, ref extra @ ..] if queue::is_id(id) => {
                crate::jobs::action(action, id, extra.first().copied())
            }
            // Only a scheduler knows the workers.
            _ => Err(usage(words[0]).into()),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "q-01797914845536547937";

    fn read(line: &str, hosts: bool) -> Result<Checked, String> {
        let args = line.split(' ').map(OsString::from).collect();
        Checked::read(args, hosts).map_err(|err| err.to_string())
    }

    #[test]
    fn only_checked_arguments_reach_a_shell() {
        let passes = |line: &str| {
            let line = line.replace("ID", ID);
            let Checked { mut words, worker } = read(&line, true).unwrap();
            words.extend(worker.map(|worker| format!("on {worker}")));
            words.join(" ").replace(ID, "ID")
        };
        for line in [
            "status",
            "status ID",
            "nodes --json",
            "pause --gpu",
            "drain desk",
            "clean --older-than 7d",
            "restore ID 3",
            "priority ID high",
            "grant ID laptop",
        ] {
            assert_eq!(passes(line), line);
        }
        assert_eq!(passes("logs -f ID"), "follow ID");
        assert_eq!(passes("inspect --json ID"), "inspect ID --json");
        assert_eq!(passes("mode --host desk quiet"), "mode quiet on desk");
        for line in [
            "status ID;reboot",
            "status --all",
            "pause ID --host desk",
            "pause --host desk --host lamp",
            "drain ID",
            "drain -v",
            "wake",
            "clean --older-than +7",
            "restore ID last",
            "grant ID $HOME",
            "priority ID high now",
            "submit true",
        ] {
            let refused = read(&line.replace("ID", ID), true).unwrap_err();
            let verb = line.split(' ').next().unwrap();
            assert!(refused.contains(&format!("compute {verb}")), "{refused}");
        }
        for line in ["wake a;b", "drain a;b", "mode --host a;b"] {
            assert!(read(line, true).unwrap_err().contains("use letters"));
        }
        // A worker knows no others.
        assert!(read("pause --host desk", false).is_err());
    }

    #[test]
    fn errors_name_the_command_as_it_was_typed() {
        let refused = |line: &str| read(line, true).unwrap_err();
        assert!(refused("logs -f").starts_with("usage: compute logs [-f] ID"));
        assert_eq!(refused("follow"), "invalid arguments for compute follow");
    }
}
