use crate::{queue, select, transfer};
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use crate::{HELP, validate_name};

pub fn manage(mut args: Vec<OsString>) -> Result<(), Box<dyn Error>> {
    let mut host = if args.first().is_some_and(|arg| arg == "--host") {
        if args.len() < 3 {
            return Err(HELP.into());
        }
        let host = args.remove(1);
        args.remove(0);
        Some(host)
    } else {
        env::var_os("COMPUTE_HOST")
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
    // An automatic submission prints HOST:ID, which names the worker.
    let named = args
        .get(1)
        .and_then(|arg| arg.to_str())
        .and_then(|arg| arg.split_once(':'))
        .filter(|(worker, id)| !worker.is_empty() && queue::is_id(id))
        .map(|(worker, id)| (worker.to_owned(), id.to_owned()));
    if let Some((worker, id)) = named {
        host = Some(worker.into());
        args[1] = id.into();
    }
    if action == "nodes" && args.len() == 1 {
        return select::nodes();
    }
    let mut route = None;
    let mut prefix = String::new();
    let submission = if action == "submit" {
        let mut options = queue::submit(&args[1..])?;
        host = options.host.take().or(host);
        if let Some(hub) = options.scheduler.take() {
            let hub = hub.into_string().map_err(|_| HELP)?;
            let target = host
                .take()
                .unwrap_or_else(|| "auto".into())
                .into_string()
                .map_err(|_| HELP)?;
            for alias in [&hub, &target] {
                validate_name(alias)?;
                if alias.starts_with('-') {
                    return Err(HELP.into());
                }
            }
            if matches!(hub.as_str(), "auto" | "all") {
                return Err("name a scheduler".into());
            }
            route = Some((target, options.wake));
            prefix = format!("{hub}:");
            host = Some(hub.into());
        }
        Some(options)
    } else {
        None
    };
    if host
        .as_ref()
        .is_some_and(|host| host == "auto" || host == "all")
    {
        match action {
            "status" if args.len() == 1 => return select::status_all(),
            "submit" if host.as_ref().is_some_and(|host| host == "auto") => {
                let worker = select::auto(&submission.as_ref().unwrap().job)?;
                prefix = format!("{worker}:");
                host = Some(worker.into());
            }
            _ => return Err("name a worker with --host, or use the HOST:ID from submit".into()),
        }
    }
    let remote = host.filter(|host| host != "local");
    if action == "fetch" && args.len() == 3 {
        return transfer::fetch(
            remote.as_deref(),
            args[1].to_str().ok_or(HELP)?,
            args[2].as_ref(),
        );
    }
    if let Some(queue::Options {
        mut job,
        input,
        nix,
        ..
    }) = submission
    {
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
            .map(|path| transfer::stage(remote.as_deref(), path.as_ref()))
            .transpose()?;
        let Some(host) = remote else {
            let id = if let Some((target, wake)) = route {
                crate::scheduler::hold(&data, upload.as_deref(), &target, wake)?
            } else {
                queue::enqueue(&data, upload.as_deref())?
            };
            println!("{prefix}{id}");
            return Ok(());
        };
        let mut ssh = Command::new("ssh");
        ssh.arg("-T").arg("--").arg(host).arg("compute");
        if let Some((target, wake)) = route {
            ssh.arg("queue-hold")
                .arg(target)
                .arg(if wake { "1" } else { "0" })
                .args(upload);
        } else if let Some(token) = upload {
            ssh.arg("queue-import").arg(token);
        } else {
            ssh.arg("queue-receive");
        }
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
        print!("{prefix}{}", String::from_utf8_lossy(&output.stdout));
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
        ("follow" | "wait" | "checkpoint" | "retry", _, None) => queued,
        (
            "mode",
            None
            | Some("background" | "quiet" | "idle-only" | "disabled" | "unlimited" | "default"),
            None,
        ) => true,
        ("status", _, None)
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
            .args(["compute", "--host", "local"])
            .args(args)
            .exec()
            .into());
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
