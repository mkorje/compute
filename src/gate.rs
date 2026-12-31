//! The forced command for the scheduler's and workers' SSH keys.
//!
//! sshd runs `compute ssh-gate ROLE` for every login with such a key and
//! passes the requested command in SSH_ORIGINAL_COMMAND. Only the compute
//! commands the peer uses, rsync's server confined to upload and result
//! paths, and the Nix daemon run. None of them reach a shell. A key with
//! the role `events` may only read the scheduler's events and count its jobs.
use std::env;
use std::error::Error;
use std::os::unix::process::CommandExt;
use std::path::Path;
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
// fresh directory, or a download of a job or its working tree. Returns
// whether rsync sends, and the path below ROOT.
fn rsync_target<'a>(args: &[&'a str], root: &str) -> Option<(bool, &'a str)> {
    let (sender, rest) = match args {
        ["--sender", rest @ ..] => (true, rest),
        rest => (false, rest),
    };
    let [flags, options @ .., ".", path] = rest else {
        return None;
    };
    // The options the client sets, then the protocol capabilities after "e.".
    let (short, capabilities) = flags.strip_prefix('-')?.split_once("e.")?;
    // An upload may link files from the offer claimed for it, after comparing
    // checksums. A download may compare them with the receiver's files.
    let (options, offered) = match options {
        [rest @ .., "--link-dest", basis] if !sender => (rest, Some(*basis)),
        rest => (rest, None),
    };
    let flags: &[u8] = if sender || offered.is_some() {
        b"ltprc"
    } else {
        b"ltpr"
    };
    if short.is_empty()
        || !short.bytes().all(|b| flags.contains(&b))
        || (offered.is_some() && !short.contains('c'))
        || !capabilities.bytes().all(|b| b.is_ascii_alphabetic())
        || !options
            .iter()
            .all(|option| matches!(*option, "--safe-links" | "--fsync"))
        // A receiver keeps symlinks that point out of the upload otherwise.
        || (!sender && !options.contains(&"--safe-links"))
    {
        return None;
    }
    let relative = path.strip_prefix(root)?.strip_prefix('/')?;
    let valid = if sender {
        // A job, its working tree or snapshot, or a worker's copy of either a
        // snapshot or a job's original inputs.
        let id = relative.strip_suffix('/').unwrap_or_default();
        let id = (id.strip_suffix("/work"))
            .or_else(|| id.strip_suffix("/snapshot"))
            .or_else(|| id.strip_prefix(".snapshot-"))
            .or_else(|| id.strip_prefix(".input-")?.strip_suffix("/tree"))
            .unwrap_or(id);
        queue::is_id(id)
    } else {
        relative.strip_prefix(".upload-").is_some_and(|key| {
            hex32(key) && offered.is_none_or(|basis| basis == crate::offer::basis(key))
        })
    };
    valid.then_some((sender, relative))
}

// rsync follows a symlink given as its source, and a job can replace its own
// working tree with one. Before a worker publishes a result, it kills the
// job's whole cgroup, and results are collected only after publication, so
// nothing can swap a checked directory before rsync opens it.
fn on_disk(root: &Path, sender: bool, relative: &str) -> bool {
    let mut path = root.to_path_buf();
    if !sender {
        // Uploads go to a new directory.
        return path.join(relative).symlink_metadata().is_err();
    }
    relative.trim_end_matches('/').split('/').all(|part| {
        path.push(part);
        path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
    })
}

fn rsync_allowed(args: &[&str], root: &str) -> bool {
    rsync_target(args, root)
        .is_some_and(|(sender, relative)| on_disk(Path::new(root), sender, relative))
}

// The origin of the kept inputs that rsync sends, if it sends any.
fn kept_input<'a>(args: &[&'a str], root: &str) -> Option<&'a str> {
    let (_, relative) = rsync_target(args, root)?;
    relative.strip_prefix(".input-")?.strip_suffix("/tree/")
}

// What a client asks of `compute scheduler`, itself or for `compute top` and
// `compute fetch`. It submits with scheduler-space, rsync and queue-hold.
const SCHEDULER_ACTIONS: &[&str] = &[
    "cancel",
    "checkpoint",
    "clean",
    "counts",
    "drain",
    "events",
    "feed",
    "follow",
    "grant",
    "inspect",
    "load",
    "logs",
    "mode",
    "nodes",
    "pause",
    "priority",
    "ready",
    "restore",
    "resume",
    "retry",
    "snapshot",
    "stats",
    "status",
    "wait",
    "wake",
];

// What the scheduler asks of a whole worker.
const WORKER_ACTIONS: &[&str] = &["drain", "feed", "load", "mode", "pause", "resume"];

// What the scheduler asks about a job that it delivered.
const JOB_ACTIONS: &[&str] = &[
    "cancel",
    "checkpoint",
    "clean",
    "follow",
    "grant",
    "inspect",
    "logs",
    "pause",
    "priority",
    "restore",
    "resume",
    "snapshot",
    "status",
];

/// Whether a key with ROLE may run `compute` with ARGS. The command itself
/// checks what follows its action.
fn permitted(role: &str, args: &[&str]) -> bool {
    match (role, args) {
        ("events", ["scheduler", action, ..]) => matches!(*action, "events" | "counts"),
        ("scheduler", ["scheduler", action, ..]) => SCHEDULER_ACTIONS.contains(action),
        ("scheduler", ["scheduler-space" | "queue-hold", ..]) => true,
        ("worker", ["worker", action, ..]) => WORKER_ACTIONS.contains(action),
        ("worker", ["worker-control", _id, _receipt, action, ..]) => JOB_ACTIONS.contains(action),
        (
            "worker",
            [
                "queue-space" | "queue-deliver" | "queue-poll" | "queue-withdraw" | "queue-ack"
                | "queue-reuse" | "queue-claim" | "queue-keep" | "queue-woken",
                ..,
            ],
        ) => true,
        _ => false,
    }
}

/// Run the command a scheduler (ROLE worker) or client (ROLE scheduler)
/// requested, if it is one they need.
pub fn serve(role: &str) -> Result<()> {
    if role == "events" {
        let requested = env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
        return match &words(&requested)[..] {
            ["compute", args @ ..] if permitted(role, args) => {
                Err(Command::new(env::current_exe()?).args(args).exec().into())
            }
            _ => Err("this key can only follow compute events and counts".into()),
        };
    }
    let root = match role {
        "worker" => queue::DEFAULT_ROOT,
        "scheduler" => queue::SCHEDULER_ROOT,
        _ => return Err("unknown SSH gate role".into()),
    };
    let requested = env::var("SSH_ORIGINAL_COMMAND").map_err(|_| "this key cannot open a shell")?;
    let args = words(&requested);
    let mut command = match args.as_slice() {
        ["compute", rest @ ..] if permitted(role, rest) => {
            let mut command = Command::new(env::current_exe()?);
            command.args(rest);
            command
        }
        ["rsync", "--server", rest @ ..] if rsync_target(rest, root).is_some() => {
            if !rsync_allowed(rest, root) {
                let why = if rest.first() == Some(&"--sender") {
                    "no such directory"
                } else {
                    "the upload already exists"
                };
                return Err(format!("{why}: {requested}").into());
            }
            let mut command = Command::new("rsync");
            command.arg("--server").args(rest);
            if rest.first() != Some(&"--sender") {
                if role == "scheduler" {
                    queue::enter_scheduler();
                }
                let root = Path::new(root);
                let lock = crate::reclaim::upload_lock(root)?;
                lock.lock_shared()?;
                // The sender claimed its space over another connection.
                let claim = rest
                    .last()
                    .and_then(|path| path.rsplit_once(".upload-"))
                    .and_then(|(_, key)| crate::room::Claim::of(root, key));
                return crate::transfer::receive(&mut command, root, claim.as_ref());
            }
            // Reclaim leaves kept inputs alone meanwhile.
            if let Some(origin) = kept_input(rest, root) {
                let lock = crate::reclaim::upload_lock(Path::new(root))?;
                lock.lock_shared()?;
                let _ = crate::transfer::renew(origin);
                let status = command.status()?;
                if !status.success() {
                    return Err(format!("rsync failed ({status})").into());
                }
                return Ok(());
            }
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
    fn a_role_runs_only_the_commands_its_peer_sends() {
        let receipt = "a".repeat(32);
        let allowed = |role: &str, line: &str| permitted(role, &words(line));
        for line in [
            "scheduler-space closure",
            "queue-hold auto 0",
            "scheduler cancel ID",
            "scheduler checkpoint ID",
            "scheduler clean --older-than 7d",
            "scheduler clean ID",
            "scheduler counts --follow --json",
            "scheduler drain desk",
            "scheduler events --json --since 1h",
            "scheduler feed",
            "scheduler follow ID",
            "scheduler grant ID desk",
            "scheduler inspect ID --json",
            "scheduler load",
            "scheduler logs ID",
            "scheduler mode quiet --host desk",
            "scheduler nodes --json",
            "scheduler pause --gpu",
            "scheduler priority ID high",
            "scheduler ready ID",
            "scheduler restore ID 2",
            "scheduler resume --host desk",
            "scheduler retry ID",
            "scheduler snapshot ID",
            "scheduler stats --by worker",
            "scheduler status",
            "scheduler wait --any --json ID",
            "scheduler wake desk",
        ] {
            assert!(allowed("scheduler", line), "{line}");
            assert!(!allowed("worker", line), "{line}");
            let events = line.contains("events") || line.contains("counts");
            assert_eq!(allowed("events", line), events, "{line}");
        }
        for line in [
            "queue-space store closure",
            "queue-deliver ID KEY desk",
            "queue-poll ID KEY fault failing",
            "queue-withdraw ID KEY",
            "queue-ack ID KEY",
            "queue-reuse ID KEY",
            "queue-claim KEY KEY",
            "queue-keep ID KEY",
            "queue-woken 1 2",
            "worker drain",
            "worker feed",
            "worker load",
            "worker mode idle-only",
            "worker pause --gpu",
            "worker resume",
        ] {
            assert!(allowed("worker", line), "{line}");
            assert!(!allowed("scheduler", line), "{line}");
            assert!(!allowed("events", line), "{line}");
        }
        let control = |action: &str| format!("worker-control {ID} {receipt} {action}");
        for action in [
            "cancel ID",
            "checkpoint ID",
            "clean ID",
            "follow ID",
            "grant ID",
            "inspect ID --json",
            "logs ID",
            "pause ID",
            "priority ID low",
            "restore ID 2",
            "resume ID",
            "snapshot ID",
            "snapshot ID --remove",
            "status ID",
        ] {
            assert!(allowed("worker", &control(action)), "{action}");
            assert!(!allowed("scheduler", &control(action)), "{action}");
        }
        // Nobody sends these, whether or not compute knows them locally.
        for action in ["submit", "sweep", "fetch", "top", "help", "--help", "x", ""] {
            for line in [
                format!("scheduler {action}"),
                format!("worker {action}"),
                control(action),
                action.to_owned(),
            ] {
                for role in ["scheduler", "worker", "events"] {
                    assert!(!allowed(role, &line), "{role}: {line}");
                }
            }
        }
        for line in ["ssh-gate worker", "dispatch", "queue-task run", "status"] {
            assert!(!allowed("scheduler", line) && !allowed("worker", line));
        }
        assert!(!allowed(
            "worker",
            &format!("worker-control {ID} status {ID}")
        ));
        assert!(!allowed("other", "scheduler status"));
    }

    // A new command belongs in the scheduler's list, or here if clients never
    // send it under its own name.
    #[test]
    fn clients_can_send_every_command_that_the_scheduler_answers() {
        for page in crate::help::PAGES {
            let kept = matches!(
                page.name,
                "submit" | "sweep" | "fetch" | "top" | "scheduler" | "worker" | "dispatch" | "help"
            );
            let sent = permitted("scheduler", &["scheduler", page.name]);
            assert_ne!(sent, kept, "{}", page.name);
        }
    }

    #[test]
    fn rsync_reaches_only_uploads_and_results() {
        let root = queue::DEFAULT_ROOT;
        let upload = format!("{root}/.upload-{}", "a".repeat(32));
        let allowed = |line: &str| rsync_target(&words(line), root).is_some();
        assert!(allowed(&format!(
            "-ltpre.iLsfxCIvu --safe-links --fsync . {upload}"
        )));
        assert!(allowed(&format!(
            "--sender -ltpre.iLsfxCIvu --safe-links . {root}/{ID}/"
        )));
        // An upload links files only from its own offer, by checksum.
        let offer = format!("../.offer-{}", "a".repeat(32));
        assert!(allowed(&format!(
            "-ltprce.iLsfxCIvu --safe-links --fsync --link-dest {offer} . {upload}"
        )));
        for (flags, basis) in [
            ("-ltpre.iLsfxCIvu", offer.as_str()),
            ("-ltprce.iLsfxCIvu", "/home"),
            ("-ltprce.iLsfxCIvu", "../.offer-x"),
            (
                "-ltprce.iLsfxCIvu",
                &format!("../.offer-{}", "b".repeat(32)),
            ),
            ("-ltprce.iLsfxCIvu", &format!("../{ID}/work")),
        ] {
            assert!(!allowed(&format!(
                "{flags} --safe-links --fsync --link-dest {basis} . {upload}"
            )));
        }
        assert!(!allowed(&format!(
            "--sender -ltprce.iLsfxCIvu --safe-links --link-dest {offer} . {root}/{ID}/"
        )));
        assert!(allowed(&format!(
            "--sender -ltpre.iLsfxCIvu --safe-links . {root}/{ID}/work/"
        )));
        // The scheduler links the inputs that a job left as they were.
        assert!(allowed(&format!(
            "--sender -ltprce.iLsfxCIvu --safe-links . {root}/{ID}/work/"
        )));
        // A scheduler's snapshot of a running job, and a worker's copy.
        assert!(allowed(&format!(
            "--sender -ltpre.iLsfxCIvu --safe-links . {root}/{ID}/snapshot/"
        )));
        assert!(allowed(&format!(
            "--sender -ltpre.iLsfxCIvu --safe-links . {root}/.snapshot-{ID}/"
        )));
        // A worker's copy of the inputs, but not one that is incomplete.
        let sends = |path: &str| allowed(&format!("--sender -ltpre.iLsfxCIvu . {root}/{path}"));
        assert!(sends(&format!(".input-{ID}/tree/")));
        assert!(!sends(&format!(".input-{ID}/")));
        assert!(!sends(&format!(".input-{ID}.removed/tree/")));
        assert!(!sends(&format!("{ID}/tree/")));
        assert!(!allowed(&format!(
            "--sender -ltpre.iLsfxCIvu . {root}/.snapshot-{ID}/../"
        )));
        assert!(!allowed(&format!(
            "--sender -ltpre.iLsfxCIvu . {root}/.snapshot-x/"
        )));
        // Writing anywhere but a fresh upload, or keeping unsafe symlinks.
        assert!(!allowed(&format!(
            "-ltpre.iLsfxCIvu --safe-links . {root}/{ID}/"
        )));
        assert!(!allowed(&format!(
            "-ltpre.iLsfxCIvu --safe-links . {root}/.upload-x/../{ID}"
        )));
        assert!(!allowed(&format!("-ltpre.iLsfxCIvu --fsync . {upload}")));
        assert!(!allowed(&format!(
            "-ltprce.iLsfxCIvu --safe-links --fsync . {upload}"
        )));
        // Reading outside the queue's jobs.
        assert!(!allowed("--sender -ltpre.iLsfxCIvu . /etc/"));
        assert!(!allowed(&format!("--sender -ltpre.iLsfxCIvu . {root}/../")));
        assert!(!allowed(&format!(
            "--sender -ltpre.iLsfxCIvu . {root}/{ID}/../"
        )));
        // Options that write elsewhere, delete or follow links.
        assert!(!allowed(&format!(
            "-ltpre.iLsfxCIvu --safe-links --temp-dir=/tmp . {upload}"
        )));
        assert!(!allowed(&format!(
            "-ltpre.iLsfxCIvu --safe-links --remove-source-files . {upload}"
        )));
        assert!(!allowed(&format!(
            "-ltpTre.iLsfxCIvu --safe-links . {upload}"
        )));
        assert!(!allowed(&format!(
            "--sender -Lltpre.iLsfxCIvu . {root}/{ID}/"
        )));
        assert!(!allowed(&format!(
            "-ltpre.iLsfxCIvu --safe-links . {upload} {upload}"
        )));
    }

    #[test]
    fn rsync_never_follows_a_planted_symlink() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("compute-gate-{}", std::process::id()));
        let job = root.join(ID);
        std::fs::create_dir_all(job.join("work")).unwrap();
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        let checks = [
            on_disk(&root, true, &format!("{ID}/")),
            on_disk(&root, true, &format!("{ID}/work/")),
            on_disk(&root, false, &format!(".upload-{}", "a".repeat(32))),
        ];
        std::fs::remove_dir(job.join("work")).unwrap();
        symlink(root.join("elsewhere"), job.join("work")).unwrap();
        symlink(
            root.join("elsewhere"),
            root.join(format!(".upload-{}", "b".repeat(32))),
        )
        .unwrap();
        let planted = [
            on_disk(&root, true, &format!("{ID}/work/")),
            on_disk(&root, false, &format!(".upload-{}", "b".repeat(32))),
        ];
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(checks, [true; 3]);
        assert_eq!(planted, [false; 2]);
    }
}
