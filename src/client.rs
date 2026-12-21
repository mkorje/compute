use crate::{queue, select, transfer};
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use crate::{HELP, validate_name};

pub fn manage(mut args: Vec<OsString>, client: bool) -> Result<(), Box<dyn Error>> {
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
    if args.first().is_some_and(|a| a == "logs") && args.get(1).is_some_and(|a| a == "-f") {
        args.remove(1);
        args[0] = "follow".into();
    }
    if args.first().is_some_and(|a| a == "inspect")
        && args.get(1).is_some_and(|a| a == "--json")
        && args.len() == 3
    {
        args.swap(1, 2);
    }
    let action = args
        .first()
        .and_then(|s| s.to_str())
        .ok_or(HELP)?
        .to_owned();
    let action = action.as_str();
    if action == "fetch" && args.len() == 3 {
        return transfer::fetch(
            remote.as_deref(),
            args[1].to_str().ok_or(HELP)?,
            args[2].as_ref(),
        );
    }
    if action == "submit" {
        let queue::Options {
            mut job,
            input,
            nix,
            host,
            wake,
        } = queue::submit(&args[1..])?;
        let target = host
            .as_deref()
            .unwrap_or("auto".as_ref())
            .to_str()
            .ok_or(HELP)?;
        validate_name(target)?;
        if target.starts_with('-') {
            return Err("invalid worker".into());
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
        let upload = input
            .map(|path| transfer::stage(queue::SCHEDULER_ROOT, remote.as_deref(), path.as_ref()))
            .transpose()?;
        let Some(host) = remote else {
            let id = if queue::scheduling() {
                crate::scheduler::hold(&data, upload.as_deref(), target, wake)?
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
            .args(upload);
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
        return Ok(());
    }
    let name = args
        .get(1)
        .map(|arg| arg.to_str().ok_or(HELP))
        .transpose()?;
    let extra = args.get(2).map(|s| s.to_str().ok_or(HELP)).transpose()?;
    let queued = name.is_some_and(queue::is_id);
    let valid = match (action, name, extra) {
        ("clean", Some("--older-than"), Some(age)) => {
            crate::jobs::seconds(age).is_ok() && age.bytes().all(|b| b.is_ascii_alphanumeric())
        }
        ("priority", _, Some("high" | "normal" | "low")) => queued,
        ("inspect", _, None | Some("--json")) => queued,
        ("ready" | "follow" | "wait" | "checkpoint" | "retry", _, None) => queued,
        (
            "mode",
            None
            | Some("background" | "quiet" | "idle-only" | "disabled" | "unlimited" | "default"),
            None,
        ) => true,
        ("nodes", None, None)
        | ("status", _, None)
        | ("pause" | "resume" | "load", None, None)
        | ("pause", Some("--gpu"), None)
        | ("start" | "logs" | "wake" | "cancel", Some(_), None) => true,
        ("pause" | "resume", Some(_), None) => queued,
        _ => false,
    };
    if args.len() > 3 || !valid {
        return Err(HELP.into());
    }
    if let Some(name) = name {
        validate_name(name)?;
    }

    // SSH invokes a shell. Forward only the fixed verbs and validated job names.
    if let Some(host) = remote {
        return Err(Command::new("ssh")
            .arg("--")
            .arg(host)
            .args(["compute", "scheduler"])
            .args(args)
            .exec()
            .into());
    }

    if queue::scheduling() && crate::scheduler::route(action, name, &args)? {
        return Ok(());
    }
    if queue::scheduling() && action == "status" {
        return queue::status(name);
    }
    if action == "mode" {
        return crate::pressure::command(name);
    }
    if action == "clean" {
        return crate::jobs::clean(extra.ok_or(HELP)?);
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
        ("pause", mode) => return queue::pause(Some(mode.unwrap_or(""))),
        ("resume", None) => return queue::pause(None),
        ("load", None) => return select::report(),
        ("cancel", Some(_)) => {
            return Err(
                "only queued jobs can be cancelled. Remove declared jobs from the configuration"
                    .into(),
            );
        }
        _ => {}
    }
    let mut command = match (action, name) {
        ("status", None) => {
            let has_queue = queue::available();
            if has_queue {
                queue::status(None)?;
            }
            let jobs = match std::fs::read_to_string("/etc/compute/jobs") {
                Err(e) if has_queue && e.kind() == std::io::ErrorKind::NotFound => String::new(),
                other => other?,
            };
            if jobs.is_empty() {
                if !has_queue {
                    println!("No jobs configured");
                }
                return Ok(());
            }
            let mut cmd = Command::new("systemctl");
            cmd.args([
                "--no-pager",
                "show",
                "--property=Id,ActiveState,SubState,Result",
            ])
            .args(jobs.lines().map(|job| format!("compute-{job}.service")));
            cmd
        }
        ("logs", Some(job)) => {
            let mut cmd = Command::new("journalctl");
            cmd.args(["--no-pager", "-n", "100", "-u"])
                .arg(format!("compute-{job}.service"));
            cmd
        }
        (_, Some(job)) => {
            let mut cmd = Command::new("systemctl");
            cmd.args(["--no-pager", action])
                .arg(format!("compute-{job}.service"));
            cmd
        }
        _ => return Err(HELP.into()),
    };
    Err(command.exec().into())
}
