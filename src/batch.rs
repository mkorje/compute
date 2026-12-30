//! Expand a submission once on the scheduler. Each element subsequently
//! follows the ordinary placement, delivery, recovery and retention paths.
use crate::{
    params::{self, Sweep},
    queue,
    scheduler::{self, Input},
};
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
    if hi < lo || hi - lo >= params::JOBS {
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
    input: Option<Input>,
    target: &str,
    wake: bool,
    release: bool,
) -> Result<String> {
    let root = queue::root();
    let _guard = lock(&root)?;
    let mut job = queue::decode(data)?;
    let array = job.meta.array.take();
    let sweep = Sweep::parse(&std::mem::take(&mut job.meta.params))?;
    let (first, count) = match (array, &sweep) {
        (Some(_), Some(_)) => return Err("a submission is either an array or a sweep".into()),
        (Some((lo, hi)), None) => (Some(lo), hi - lo + 1),
        (None, Some(sweep)) => (Some(0), sweep.count),
        (None, None) => (None, 1),
    };
    if !job.meta.dependencies.is_empty() {
        return Err("expected unresolved dependencies".into());
    }
    job.meta.dependencies = resolve(&root, &job.meta.after)?;
    job.meta.after.clear();
    if job.meta.dependencies.len().saturating_mul(count as usize) > 1_000_000 {
        return Err("too many dependency edges in one submission".into());
    }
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
    job.meta.group = if first.is_some() {
        ids[0].clone()
    } else {
        String::new()
    };
    job.meta.count = count;
    let list = ids.join("\n");
    queue::publish(&root, JOURNAL, list.as_bytes())?;
    let command = job.args.clone();
    let description = job.meta.description.clone();
    let mut stage = || -> Result<()> {
        for (offset, id) in ids.iter().enumerate() {
            if let Some(first) = first {
                job.meta.index = Some(first + offset as u32);
            }
            if let Some(sweep) = &sweep {
                job.args = sweep.command(&command, offset as u32)?;
                job.meta.description = sweep.describe(offset as u32);
                if !description.is_empty() {
                    job.meta.description += &format!(" ({description})");
                }
            }
            let token = if offset > 0 && input.is_some() {
                Some(scheduler::clone_input(&root.join(&ids[0]))?)
            } else {
                input.map(|input| input.key.to_owned())
            };
            if let Err(err) = queue::store(
                &job.encode(),
                token.as_deref(),
                Some((target, wake, id)),
                None,
            ) {
                if offset > 0
                    && let Some(key) = token
                {
                    scheduler::discard_upload(&key);
                }
                return Err(err);
            }
            // Every element copies the first's inputs, which may themselves
            // copy another job's.
            if let Some(input) = input {
                let origin = input.origin.unwrap_or(&ids[0]);
                queue::publish(&root.join(id), scheduler::ORIGIN, origin.as_bytes())?;
                // Whichever element reaches the submitting host first takes it.
                if let Some(offer) = input.offer {
                    queue::publish(&root.join(id), scheduler::OFFER, offer.as_bytes())?;
                }
                if let Some(source) = input.source.filter(|s| crate::offer::is_source(s)) {
                    queue::publish(&root.join(id), crate::offer::SOURCE, source.as_bytes())?;
                }
                if let Some(origin) = input.resembled {
                    queue::publish(&root.join(id), scheduler::RESEMBLES, origin.as_bytes())?;
                }
            }
            if !job.meta.dependencies.is_empty() {
                queue::publish(
                    &root.join(id),
                    NEEDS,
                    job.meta.dependencies.join("\n").as_bytes(),
                )?;
            }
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

// Resolve once against older, fully submitted jobs. Forward references
// cannot enter the graph, so neither can cycles.
fn resolve(root: &Path, refs: &[(bool, String)]) -> Result<Vec<String>> {
    if refs.is_empty() {
        return Ok(vec![]);
    }
    let mut jobs = std::collections::BTreeMap::new();
    for id in queue::ids(root)? {
        let dir = root.join(&id);
        if !dir.join("route").try_exists()? && !dir.join("result").try_exists()? {
            continue;
        }
        let meta = queue::decode(&queue::read_job_file(&dir.join("command"))?)?.meta;
        jobs.insert(id, meta);
    }
    let mut ids = std::collections::BTreeSet::new();
    for (all, name) in refs {
        let mut matches = jobs.iter().filter(|(id, m)| {
            if queue::is_id(name) {
                *id == name
            } else {
                m.name == *name
            }
        });
        let (id, first) = matches
            .next()
            .ok_or_else(|| format!("unknown dependency: {name}"))?;
        if *all && !first.group.is_empty() {
            if matches.any(|(_, m)| m.group != first.group) {
                return Err(format!("ambiguous array name: {name}, use an element ID").into());
            }
            let group: Vec<_> = jobs
                .iter()
                .filter(|(_, m)| m.group == first.group)
                .map(|(id, _)| id.clone())
                .collect();
            if group.len() != first.count as usize {
                return Err(format!("incomplete array: {name}, some elements were removed").into());
            }
            ids.extend(group);
        } else {
            if matches.next().is_some() || (!queue::is_id(name) && first.count > 1) {
                return Err(
                    format!("ambiguous dependency: {name}, use an ID or --after-all").into(),
                );
            }
            ids.insert(id.clone());
        }
    }
    Ok(ids.into_iter().collect())
}

pub const NEEDS: &str = "needs";

// The separate marker is removed durably once all predecessors succeed.
// This permits cleaning old results without invalidating later handoffs.
pub fn ready(dir: &Path) -> Result<bool> {
    let marker = dir.join(NEEDS);
    if !marker.try_exists()? {
        return Ok(true);
    }
    let needs = fs::read_to_string(&marker)?;
    if needs.is_empty() {
        return Err("empty dependency record".into());
    }
    let mut waiting = false;
    for id in needs.lines() {
        if !queue::is_id(id) {
            return Err("invalid dependency record".into());
        }
        let parent = queue::root().join(id);
        if parent.join("result").try_exists()? {
            if queue::read_job_file(&parent.join("result"))? == b"completed" {
                continue;
            }
        } else if parent.join("command").try_exists()? {
            waiting = true;
            continue;
        }
        queue::conclude(dir, &format!("dependency failed ({id})"))?;
        crate::roots::release(dir)?;
        fs::remove_file(dir.join("route"))?;
        File::open(dir)?.sync_all()?;
        return Ok(false);
    }
    if waiting {
        return Ok(false);
    }
    fs::remove_file(marker)?;
    File::open(dir)?.sync_all()?;
    Ok(true)
}

// Called under the same lock as submit, before deleting terminal jobs.
pub fn pinned(root: &Path) -> Result<std::collections::HashSet<String>> {
    let mut ids = std::collections::HashSet::new();
    for id in queue::ids(root)? {
        let dir = root.join(id);
        if !dir.join("route").try_exists()? {
            continue;
        }
        match fs::read_to_string(dir.join(NEEDS)) {
            Ok(list) => ids.extend(list.lines().map(str::to_owned)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(ids)
}
