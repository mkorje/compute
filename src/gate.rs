//! The forced command for the scheduler's and workers' SSH keys.
//!
//! sshd runs `compute ssh-gate ROLE` for every login with such a key and
//! passes the requested command in SSH_ORIGINAL_COMMAND. Only the compute
//! commands the peer uses, rsync's server confined to upload and result
//! paths, and the Nix daemon run. None of them reach a shell.
use std::env;
use std::error::Error;
use std::os::unix::process::CommandExt;
use std::process::Command;

use crate::queue;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

// A client never quotes: every argument it sends is a single word.
fn words(command: &str) -> Vec<&str> {
    command.split_ascii_whitespace().collect()
}

fn hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// rsync's server arguments for the copies in transfer.rs: an upload into a
// fresh directory, or a download of a job or its working tree.
fn rsync_allowed(args: &[&str], root: &str) -> bool {
    let (sender, rest) = match args {
        ["--sender", rest @ ..] => (true, rest),
        rest => (false, rest),
    };
    let [flags, options @ .., ".", path] = rest else {
        return false;
    };
    // The options the client sets, then the protocol capabilities after "e.".
    let Some((short, capabilities)) = flags
        .strip_prefix('-')
        .and_then(|flags| flags.split_once("e."))
    else {
        return false;
    };
    if short.is_empty()
        || !short.bytes().all(|b| b"ltpr".contains(&b))
        || !capabilities.bytes().all(|b| b.is_ascii_alphabetic())
        || !options
            .iter()
            .all(|option| matches!(*option, "--safe-links" | "--fsync"))
    {
        return false;
    }
    let Some(relative) = path.strip_prefix(root).and_then(|p| p.strip_prefix('/')) else {
        return false;
    };
    if sender {
        let id = relative.strip_suffix('/').unwrap_or_default();
        let id = id.strip_suffix("/work").unwrap_or(id);
        queue::is_id(id)
    } else {
        relative.strip_prefix(".upload-").is_some_and(hex32)
    }
}

/// Run the command a scheduler (ROLE worker) or client (ROLE scheduler)
/// requested, if it is one they need.
pub fn serve(role: &str) -> Result<()> {
    let (root, verbs): (&str, &[&str]) = match role {
        "worker" => (
            queue::DEFAULT_ROOT,
            &[
                "queue-deliver",
                "queue-poll",
                "queue-ack",
                "worker-control",
                "worker",
            ],
        ),
        "scheduler" => (queue::SCHEDULER_ROOT, &["queue-hold", "scheduler"]),
        _ => return Err("unknown SSH gate role".into()),
    };
    let requested = env::var("SSH_ORIGINAL_COMMAND").map_err(|_| "this key cannot open a shell")?;
    let args = words(&requested);
    let mut command = match args.as_slice() {
        ["compute", verb, rest @ ..] if verbs.contains(verb) => {
            let mut command = Command::new(env::current_exe()?);
            command.arg(verb).args(rest);
            command
        }
        ["rsync", "--server", rest @ ..] if rsync_allowed(rest, root) => {
            let mut command = Command::new("rsync");
            command.arg("--server").args(rest);
            command
        }
        ["nix-daemon", "--stdio"] => {
            let mut command = Command::new("nix-daemon");
            command.arg("--stdio");
            command
        }
        _ => return Err(format!("command not allowed for this key: {requested}").into()),
    };
    Err(command.exec().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "q-01797914845536547937";

    #[test]
    fn rsync_reaches_only_uploads_and_results() {
        let root = queue::DEFAULT_ROOT;
        let upload = format!("{root}/.upload-{}", "a".repeat(32));
        let allowed = |line: &str| rsync_allowed(&words(line), root);
        assert!(allowed(&format!(
            "-ltpre.iLsfxCIvu --safe-links --fsync . {upload}"
        )));
        assert!(allowed(&format!(
            "--sender -ltpre.iLsfxCIvu --safe-links . {root}/{ID}/"
        )));
        assert!(allowed(&format!(
            "--sender -ltpre.iLsfxCIvu --safe-links . {root}/{ID}/work/"
        )));
        // Writing anywhere but a fresh upload.
        assert!(!allowed(&format!(
            "-ltpre.iLsfxCIvu --safe-links . {root}/{ID}/"
        )));
        assert!(!allowed(&format!(
            "-ltpre.iLsfxCIvu . {root}/.upload-x/../{ID}"
        )));
        // Reading outside the queue's jobs.
        assert!(!allowed("--sender -ltpre.iLsfxCIvu . /etc/"));
        assert!(!allowed(&format!("--sender -ltpre.iLsfxCIvu . {root}/../")));
        assert!(!allowed(&format!(
            "--sender -ltpre.iLsfxCIvu . {root}/{ID}/../"
        )));
        // Options that write elsewhere or delete.
        assert!(!allowed(&format!(
            "-ltpre.iLsfxCIvu --temp-dir=/tmp . {upload}"
        )));
        assert!(!allowed(&format!(
            "-ltpre.iLsfxCIvu --remove-source-files . {upload}"
        )));
        assert!(!allowed(&format!("-ltpTre.iLsfxCIvu . {upload}")));
        assert!(!allowed(&format!("-ltpre.iLsfxCIvu . {upload} {upload}")));
    }
}
