//! Expand a submission once on the scheduler. Each element subsequently
//! follows the ordinary placement, delivery, recovery and retention paths.
use crate::{queue, scheduler};
use std::{
    fs::{self, File},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn range(value: &str) -> Result<(u32, u32)> {
    let (lo, hi) = value.split_once('-').ok_or("expected --array FIRST-LAST")?;
    let lo = lo.parse::<u32>()?;
    let hi = hi.parse::<u32>()?;
    if hi < lo || hi - lo >= 10_000 {
        return Err("an array needs 1 to 10000 ascending indices".into());
    }
    Ok((lo, hi))
}

const JOURNAL: &str = ".submitting";

// A dispatch pass takes its list under this lock but never holds it for SSH.
// If the submitter died, none of the journalled IDs could have been sent.
pub fn lock(root: &Path) -> Result<File> {
    let guard = File::open(root)?;
    guard.lock()?;
    rollback(root)?;
    Ok(guard)
}

fn rollback(root: &Path) -> Result<()> {
    let path = root.join(JOURNAL);
    if path.try_exists()? {
        for id in fs::read_to_string(&path)?.lines() {
            if !queue::is_id(id) {
                return Err("invalid submission journal".into());
            }
            let dir = root.join(id);
            if dir.try_exists()? {
                crate::roots::release(&dir)?;
                crate::btrfs::remove(&dir)?;
            }
        }
        fs::remove_file(path)?;
        File::open(root)?.sync_all()?;
    }
    Ok(())
}

pub fn submit(
    data: &[u8],
    input: Option<&str>,
    target: &str,
    wake: bool,
    release: bool,
) -> Result<String> {
    let root = queue::root();
    let _guard = lock(&root)?;
    let mut job = queue::decode(data)?;
    let array = job.meta.array.take();
    let count = array.map_or(1, |(lo, hi)| hi - lo + 1);
    let start = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let ids: Vec<_> = (0..count)
        .map(|i| format!("q-{:020}", start + u128::from(i)))
        .collect();
    for id in &ids {
        if !queue::is_id(id) || root.join(id).try_exists()? {
            return Err("scheduler ID collision".into());
        }
    }
    // A manual retry retains the element's index, but doesn't join its old array.
    job.meta.group = if array.is_some() {
        ids[0].clone()
    } else {
        String::new()
    };
    job.meta.count = count;
    let list = ids.join("\n");
    queue::publish(&root, JOURNAL, list.as_bytes())?;
    let mut stage = || -> Result<()> {
        for (offset, id) in ids.iter().enumerate() {
            if let Some((first, _)) = array {
                job.meta.index = Some(first + offset as u32);
            }
            let token = if offset > 0 && input.is_some() {
                Some(scheduler::clone_input(&root.join(&ids[0]))?)
            } else {
                input.map(str::to_owned)
            };
            queue::store(
                &job.encode(),
                token.as_deref(),
                Some((target, wake, id)),
                None,
            )?;
            if release && input.is_some() {
                queue::publish(&root.join(id), scheduler::RELEASE, b"")?;
            }
        }
        Ok(())
    };
    if let Err(err) = stage() {
        rollback(&root)?;
        return Err(err);
    }
    fs::remove_file(root.join(JOURNAL))?;
    File::open(root)?.sync_all()?;
    Ok(list)
}
