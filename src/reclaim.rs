//! Remove only abandoned uploads, copies already superseded by a durable result
//! and what is left of removed jobs.
use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn stale_upload(name: &str, changed: i64, now: i64) -> bool {
    name.strip_prefix(".upload-")
        .is_some_and(|t| t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()))
        && now.saturating_sub(changed) > 86400
}

// A scheduler removes a worker's snapshot copy once it has pulled it.
fn stale_snapshot(name: &str, changed: i64, now: i64) -> bool {
    name.strip_prefix(".snapshot-")
        .is_some_and(crate::queue::is_id)
        && now.saturating_sub(changed) > 3600
}

// Inputs a worker keeps for later jobs that share them, unused for an hour,
// or an interrupted copy or removal of them.
fn stale_input(name: &str, changed: i64, now: i64) -> bool {
    name.strip_prefix(".input-")
        .map(|rest| rest.split_once('.').map_or(rest, |(origin, _)| origin))
        .is_some_and(crate::queue::is_id)
        && now.saturating_sub(changed) > 3600
}

// An offer that no job claimed, or that was left behind by one that did.
fn stale_offer(name: &str, changed: i64, now: i64) -> bool {
    crate::offer::is_offer(name) && now.saturating_sub(changed) > 86400
}

// What is left of a job that was removed, named after it and a random token.
fn is_removed_job(name: &str) -> bool {
    name.strip_prefix(".cleaned-")
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(id, _)| crate::queue::is_id(id))
}

/// Remove the job in DIR, whose lock the caller holds. A removal that fails or
/// is interrupted could take the job's record and leave other files, so rename
/// the job out of the queue first. The next run removes what is left of it.
pub fn remove_job(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let id = dir.file_name().unwrap_or_default().to_string_lossy();
    let token = crate::transfer::upload_token()?;
    let removed = dir.with_file_name(format!(".cleaned-{id}.{token}"));
    fs::rename(dir, &removed).map_err(|err| format!("cannot remove {id}: {err}"))?;
    crate::btrfs::remove(&removed)
        .map_err(|err| format!("some files of {id} are left: {err}").into())
}

// Whether the removal of the job at PATH is still going on, or done by now.
fn being_removed(path: &Path) -> bool {
    match File::open(path) {
        Ok(dir) => dir.try_lock().is_err() || !path.exists(),
        Err(err) => err.kind() == io::ErrorKind::NotFound,
    }
}

// Rename kept inputs out of use before removing them, since an interrupted
// removal would otherwise leave a partial tree to serve later jobs.
fn retire_input(root: &Path, name: &str) -> io::Result<()> {
    let path = root.join(name);
    if name[".input-".len()..].contains('.') {
        return crate::btrfs::remove(&path);
    }
    let retired = root.join(format!("{name}.removed"));
    if retired.symlink_metadata().is_ok() {
        crate::btrfs::remove(&retired)?;
    }
    fs::rename(&path, &retired)?;
    crate::btrfs::remove(&retired)
}

// The origins of the inputs that this worker keeps for its jobs whose
// scheduler has dropped its own copy, each with whether one of those jobs has
// yet to end and be collected. A day after that, a job no longer keeps them:
// one that removed or rewrote its inputs leaves their space to this copy.
fn needed(root: &Path, now: i64) -> io::Result<HashMap<String, bool>> {
    let mut needed = HashMap::new();
    for id in crate::queue::ids(root)? {
        let dir = root.join(id);
        let origin = crate::jobs::read(&dir, crate::scheduler::KEEPS);
        let collected = dir.join("collected").symlink_metadata().ok();
        let age = collected.as_ref().map(|m| now.saturating_sub(m.mtime()));
        if !origin.is_empty() && age.is_none_or(|age| age <= 86400) {
            *needed.entry(origin).or_default() |= collected.is_none();
        }
    }
    Ok(needed)
}

fn is_needed(name: &str, needed: &HashMap<String, bool>) -> bool {
    name.strip_prefix(".input-")
        .is_some_and(|origin| needed.contains_key(origin))
}

pub fn upload_lock(root: &Path) -> io::Result<File> {
    crate::queue::open_job_file(
        &root.join(".uploads.lock"),
        fs::OpenOptions::new().create(true).append(true),
    )
}

// Whether the tree at PATH was REMOVED. One that cannot be must not keep others
// from making room, so say so and note it in FAILED.
fn removed(path: &Path, removed: io::Result<()>, failed: &mut bool) -> bool {
    if let Err(err) = &removed {
        eprintln!("compute: cannot remove {}: {err}", path.display());
        *failed = true;
    }
    removed.is_ok()
}

/// Remove what is abandoned, and under disk pressure what is safe elsewhere.
/// Fails at the end if any of it could not be removed.
pub fn run(root: &Path, scheduler: bool) -> io::Result<()> {
    let mut failed = false;
    make_room(root, scheduler, &mut failed)?;
    if failed {
        return Err(io::Error::other("some trees could not be removed"));
    }
    Ok(())
}

fn make_room(root: &Path, scheduler: bool, failed: &mut bool) -> io::Result<()> {
    if scheduler {
        crate::events::expire(root)?;
        crate::history::expire(root)?;
    }
    // Receivers hold this shared throughout rsync. The pending lock
    // serializes the subsequent upload rename into a job directory.
    let uploads = upload_lock(root)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    // Whether there was nothing else to remove. Btrfs tells only later how much
    // space a removal freed.
    let mut spent = false;
    if uploads.try_lock().is_ok() {
        spent = true;
        let pending = File::open(root.join("pending"))?;
        pending.lock()?;
        let needed = if scheduler {
            HashMap::new()
        } else {
            needed(root, now)?
        };
        // Retiring kept inputs renames them, so list the queue first.
        let entries = fs::read_dir(root)?.collect::<io::Result<Vec<_>>>()?;
        for entry in entries {
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let meta = match entry.metadata() {
                // Retiring kept inputs also removes what is left of earlier ones.
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            let (name, changed) = (entry.file_name(), meta.ctime());
            let (name, path) = (name.to_string_lossy(), entry.path());
            let gone = if stale_upload(&name, changed, now)
                || stale_offer(&name, changed, now)
                || !scheduler && stale_snapshot(&name, changed, now)
                || is_removed_job(&name) && !being_removed(&path)
            {
                crate::btrfs::remove(&path)
            } else if !scheduler && stale_input(&name, changed, now) && !is_needed(&name, &needed) {
                retire_input(root, &name)
            } else {
                continue;
            };
            if removed(&path, gone, failed) {
                spent = false;
            }
        }
        // Kept inputs and offers only save transfers, so they go first.
        if !scheduler && crate::storage::available(root)? == 0 {
            for entry in fs::read_dir(root)?.collect::<io::Result<Vec<_>>>()? {
                let (name, path) = (entry.file_name(), entry.path());
                let name = name.to_string_lossy();
                // Again, it may be gone by now.
                if !path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                    continue;
                }
                let gone = if stale_input(&name, 0, i64::MAX) && !is_needed(&name, &needed) {
                    retire_input(root, &name)
                } else if stale_offer(&name, 0, i64::MAX) {
                    crate::btrfs::remove(&path)
                } else {
                    continue;
                };
                if removed(&path, gone, failed) {
                    spent = false;
                }
            }
        }
    }
    uploads.unlock()?;
    if crate::storage::available(root)? > 0 {
        return Ok(());
    }
    for id in crate::queue::ids(root)? {
        let dir = root.join(&id);
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let lock = match File::open(&dir) {
            Ok(lock) => lock,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                eprintln!("compute: cannot open {}: {err}", dir.display());
                *failed = true;
                continue;
            }
        };
        if lock.try_lock().is_err()
            || root.join("pending").join(&id).exists()
            || dir.join("route").exists()
            || !dir.join("result").is_file()
        {
            continue;
        }
        let copies: &[&str] = if scheduler {
            // work is the fetched result. Preserve it, the log and the job record.
            &["received"]
        } else if dir.join("delivery").is_file() && dir.join("collected").is_file() {
            // Retain the receipt so a lost acknowledgement can be retried.
            &["compute", "work", "home"]
        } else {
            continue;
        };
        for name in copies {
            let path = dir.join(name);
            if path.symlink_metadata().is_ok_and(|m| m.is_dir())
                && removed(&path, crate::btrfs::remove(&path), failed)
            {
                spent = false;
            }
        }
        if crate::storage::available(root)? > 0 {
            return Ok(());
        }
    }
    // Nobody else has these inputs, so give what went before them until the
    // next run to help, and take no more than it needs. A job that has yet to
    // end most likely still shares them.
    if !scheduler && spent && uploads.try_lock().is_ok() {
        let mut kept = Vec::new();
        for (origin, in_use) in needed(root, now)? {
            let name = format!(".input-{origin}");
            if let Ok(meta) = root.join(&name).symlink_metadata() {
                kept.push((in_use, meta.ctime(), name));
            }
        }
        kept.sort();
        for (_, _, name) in kept {
            let gone = retire_input(root, &name);
            removed(&root.join(&name), gone, failed);
            crate::transfer::sync(root)?;
            if crate::storage::available(root)? > 0 {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kept_inputs_expire_after_an_hour_unused() {
        let name = "q-01797914845536547937";
        assert!(stale_input(&format!(".input-{name}"), 0, 3601));
        let key = "0123456789abcdef0123456789abcdef";
        assert!(stale_input(&format!(".input-{name}.{key}"), 0, 3601));
        assert!(stale_input(&format!(".input-{name}.removed"), 0, 3601));
        assert!(!stale_input(&format!(".input-{name}"), 1, 3601));
        assert!(!stale_input(".input-other", 0, 3601));
    }

    #[test]
    fn inputs_that_the_scheduler_dropped_stay_for_a_day() {
        let root = std::env::temp_dir().join(format!("compute-needed-{}", std::process::id()));
        let (id, other) = ("q-01797914845536547937", "q-01797914845536547938");
        for id in [id, other] {
            fs::create_dir_all(root.join(id)).unwrap();
        }
        let job = root.join(other);
        crate::queue::publish(&job, crate::scheduler::KEEPS, id.as_bytes()).unwrap();
        let running = needed(&root, i64::MAX).unwrap();
        crate::queue::publish(&job, "collected", b"").unwrap();
        let end = job.join("collected").metadata().unwrap().mtime();
        let collected = needed(&root, end + 86400).unwrap();
        let later = needed(&root, end + 86401).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert!(running[id] && !collected[id] && later.is_empty());
        assert!(is_needed(&format!(".input-{id}"), &running));
        assert!(!is_needed(&format!(".input-{other}"), &running));
        assert!(!is_needed(&format!(".input-{id}.removed"), &running));
    }

    #[test]
    fn only_what_is_left_of_a_removed_job_goes() {
        let left = ".cleaned-q-01797914845536547937.0123456789abcdef0123456789abcdef";
        assert!(is_removed_job(left));
        assert!(!is_removed_job(&left[".cleaned-".len()..]));
        assert!(!is_removed_job(
            ".cleaned-other.0123456789abcdef0123456789abcdef"
        ));
    }

    #[test]
    fn offers_expire_after_a_day() {
        let name = format!(".offer-{}", "a".repeat(32));
        assert!(stale_offer(&name, 0, 86401));
        assert!(stale_offer(&format!("{name}.partial"), 0, 86401));
        assert!(!stale_offer(&name, 1, 86401));
        assert!(!stale_offer(".offer-other", 0, 86401));
    }

    #[test]
    fn snapshot_copies_expire_after_an_hour() {
        let name = "q-01797914845536547937";
        assert!(stale_snapshot(&format!(".snapshot-{name}"), 0, 3601));
        assert!(!stale_snapshot(&format!(".snapshot-{name}"), 1, 3601));
        assert!(!stale_snapshot(".snapshot-other", 0, 3601));
    }

    #[test]
    fn upload_age_uses_local_change_time_and_exact_token() {
        let name = format!(".upload-{}", "a".repeat(32));
        assert!(stale_upload(&name, 0, 86401));
        assert!(!stale_upload(&name, 1, 86401));
        assert!(!stale_upload(".upload-other", 0, 86401));
    }
}
