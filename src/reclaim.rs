//! Remove only abandoned uploads and copies already superseded by a durable result.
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

pub fn upload_lock(root: &Path) -> io::Result<File> {
    crate::queue::open_job_file(
        &root.join(".uploads.lock"),
        fs::OpenOptions::new().create(true).append(true),
    )
}

pub fn run(root: &Path, scheduler: bool) -> io::Result<()> {
    // Receivers hold this shared throughout rsync. The pending lock
    // serializes the subsequent upload rename into a job directory.
    let uploads = upload_lock(root)?;
    if uploads.try_lock().is_ok() {
        let pending = File::open(root.join("pending"))?;
        pending.lock()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let (name, changed) = (entry.file_name(), entry.metadata()?.ctime());
            let name = name.to_string_lossy();
            if stale_upload(&name, changed, now) {
                crate::btrfs::remove(&entry.path())?;
            } else if !scheduler && stale_snapshot(&name, changed, now) {
                crate::transfer::discard(&entry.path())?;
            }
        }
    }
    drop(uploads);
    if crate::storage::available(root)? > 0 {
        return Ok(());
    }
    for id in crate::queue::ids(root)? {
        let dir = root.join(&id);
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let lock = File::open(&dir)?;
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
            if path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                crate::btrfs::remove(&path)?;
            }
        }
        if crate::storage::available(root)? > 0 {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
