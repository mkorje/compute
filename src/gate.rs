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

/// Run the command a scheduler (ROLE worker) or client (ROLE scheduler)
/// requested, if it is one they need.
pub fn serve(role: &str) -> Result<()> {
    if role == "events" {
        let requested = env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
        let [
            "compute",
            "scheduler",
            verb @ ("events" | "counts"),
            rest @ ..,
        ] = &words(&requested)[..]
        else {
            return Err("this key can only follow compute events and counts".into());
        };
        let mut command = Command::new(env::current_exe()?);
        return Err(command.args(["scheduler", verb]).args(rest).exec().into());
    }
    let (root, verbs): (&str, &[&str]) = match role {
        "worker" => (
            queue::DEFAULT_ROOT,
            &[
                "queue-space",
                "queue-deliver",
                "queue-poll",
                "queue-withdraw",
                "queue-ack",
                "queue-reuse",
                "queue-claim",
                "queue-keep",
                "queue-woken",
                "worker-control",
                "worker",
            ],
        ),
        "scheduler" => (
            queue::SCHEDULER_ROOT,
            &["scheduler-space", "queue-hold", "scheduler"],
        ),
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
