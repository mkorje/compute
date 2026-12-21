use crate::queue;
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use crate::{HELP, validate_name};

pub fn manage(mut args: Vec<OsString>) -> Result<(), Box<dyn Error>> {
    let host = if args.first().is_some_and(|arg| arg == "--host") {
        if args.len() < 3 {
            return Err(HELP.into());
        }
        let host = args.remove(1);
        args.remove(0);
        Some(host)
    } else {
        env::var_os("COMPUTE_HOST")
    };
    let action = args.first().and_then(|s| s.to_str()).ok_or(HELP)?;
    let remote = host.filter(|host| host != "local");
    if action == "submit" {
        let data = queue::submit(&args[1..])?;
        let Some(host) = remote else {
            return queue::enqueue(&data);
        };
        let mut ssh = Command::new("ssh")
            .arg("-T")
            .arg("--")
            .arg(host)
            .args(["compute", "queue-receive"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut stdin = ssh.stdin.take().unwrap();
        let sent = stdin
            .write_all(&(data.len() as u64).to_be_bytes())
            .and_then(|_| stdin.write_all(&data));
        drop(stdin);
        let status = ssh.wait()?;
        sent?;
        if !status.success() {
            return Err(
                format!("submission failed ({status}), check status before retrying").into(),
            );
        }
        return Ok(());
    }
    let name = args
        .get(1)
        .map(|arg| arg.to_str().ok_or(HELP))
        .transpose()?;
    if args.len() > 2 || !matches!((action, name), ("status", _) | ("start" | "logs", Some(_))) {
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

    if let Some(id) = name.filter(|id| queue::is_id(id)) {
        return match action {
            "status" => queue::status(Some(id)),
            "logs" => queue::logs(id),
            _ => Err("queued jobs start automatically".into()),
        };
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
