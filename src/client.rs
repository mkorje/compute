use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::Command;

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
    if let Some(host) = host.filter(|host| host != "local") {
        return Err(Command::new("ssh")
            .arg("--")
            .arg(host)
            .args(["compute", "--host", "local"])
            .args(args)
            .exec()
            .into());
    }

    let mut command = match (action, name) {
        ("status", None) => {
            let jobs = std::fs::read_to_string("/etc/compute/jobs")?;
            if jobs.is_empty() {
                println!("No jobs configured");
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
