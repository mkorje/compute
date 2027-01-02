use crate::rollback::{self, NUMBER};
use crate::stall::{Stall, bytes_read};
use std::cell::Cell;
use std::error::Error;
use std::ffi::c_int;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant, SystemTime};

unsafe extern "C" {
    fn syncfs(fd: c_int) -> c_int;
}

/// How many entries of a tree to sync one by one.
const FEW: usize = 200;

// Persist file data and directory entries before publishing the slot. The job
// decides how deep its directories go, so keep only one of them open at a time.
// It stands still meanwhile, and one call for each of many files takes long. A
// sync of the whole FILESYSTEM does not, but waits for what anyone else has
// just written there, so leave that to larger trees. Open FILESYSTEM, any
// directory there, before the copy begins. The sync then fails if any write
// since has failed, as that of each file would.
fn sync_tree(path: &Path, filesystem: &File) -> io::Result<()> {
    let mut dirs = vec![path.to_owned()];
    let mut synced = 0;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            if synced == FEW {
                // SAFETY: the descriptor is open.
                if unsafe { syncfs(filesystem.as_raw_fd()) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            synced += 1;
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() {
                File::open(entry.path())?.sync_all()?;
            }
        }
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

fn clone_tree(source: &Path, target: &Path, readonly: bool) -> io::Result<()> {
    if target.try_exists()? {
        crate::btrfs::remove(target)?;
    }
    if crate::btrfs::native(source)? {
        return crate::btrfs::snapshot(source, target, readonly);
    }
    crate::btrfs::copy_running(source, target)
}

/// Copy the working tree SOURCE of a stopped job to TARGET and make the copy
/// durable. The caller syncs what else is in the directory that holds TARGET,
/// and keeps the handle of it that this returns until that is done. Its lock
/// says that the disk is at work, and no crash can leave it behind.
pub fn save_work(source: &Path, target: &Path) -> io::Result<File> {
    let slot = File::open(target.parent().unwrap())?;
    // Without the lock, a checkpoint that takes long only counts as one that
    // hangs.
    if crate::btrfs::native(source)? {
        // Btrfs has committed a snapshot, with all its data, once it exists.
        let _ = slot.lock();
        clone_tree(source, target, true)?;
    } else {
        clone_tree(source, target, true)?;
        let _ = slot.lock();
        sync_tree(target, &slot)?;
    }
    Ok(slot)
}

/// The working tree that the last restore replaced.
pub const INTERRUPTED: &str = "interrupted";

pub fn restore_work(dir: &Path, work: &Path) -> io::Result<()> {
    let current = dir.join("current");
    let restored = dir.join("restored");
    let previous = dir.join(INTERRUPTED);
    // The copy may need its room. Without a working tree, an earlier restore
    // ended halfway, and that is the tree it replaced.
    let replaces = work.try_exists()?;
    if replaces && previous.try_exists()? {
        crate::btrfs::remove(&previous)?;
    }
    if let Err(error) = clone_tree(&current.join("work"), &restored, false) {
        // A part of it must not fill the disk until the next attempt.
        let _ = crate::btrfs::remove(&restored);
        return Err(error);
    }
    // The job can replace the tree in its checkpoint with a symlink, which
    // the copy keeps. Its sandbox would then allow writes where that leads.
    if !restored.symlink_metadata()?.is_dir() {
        return Err(hopeless(
            "the working tree in the checkpoint is not a directory",
        ));
    }
    if replaces {
        crate::btrfs::move_dir(work, &previous)?;
    }
    crate::btrfs::move_dir(&restored, work)?;
    File::open(work.parent().unwrap())?.sync_all()
}

/// Published in a DMTCP job's directory once a checkpoint spans several
/// processes there. Only hooks from before generations wrote images there.
pub const MULTIPROCESS: &str = "multiprocess";

/// The hook puts each checkpoint's images in a directory of their own,
/// named after DMTCP's generation number.
const GENERATION: &str = "generation-";

/// A paired job's pair before its current one.
const PREVIOUS: &str = "previous";
/// Marks a slot whose pair is complete and durable, unlike one that an
/// interrupted save left behind.
const WHOLE: &str = "whole";
/// In a pair, what DMTCP saved of files that the job had open, in a directory
/// with the name of the generation where its images look for them. DMTCP does so
/// for a file that the job has deleted, or that it maps to share changes.
const DELETED: &str = "deleted";
/// In a checkpoint set aside, the generation that DMTCP knows it by. A job
/// restored from it saves the next one under the generation after that.
const ORIGIN: &str = "generation";
/// Exists once a restore needs another attempt, whose clocks continue from
/// the checkpoint that this one settled on.
const AGAIN: &str = "again";
/// A checkpoint on its way out. Removal can be interrupted, so it happens
/// only under this name.
const RETIRED: &str = ".retired";

/// Counts the processes of a DMTCP job that its last restore brought back,
/// a byte for each. The job's hook adds them, or removes the file if it
/// cannot. A job launched under a hook from before that has no such file.
const RESUMED: &str = "resumed";
/// Exists from the start of a restore until the job is back: once each
/// process has reported in `resumed`, or once CRIU has finished and the
/// job's GPU state has returned.
const RESTORING: &str = "restoring";
/// Names the checkpoint that the job's last restore failed on, if the next
/// attempt is to try that one again.
const FAILED: &str = "failed-restore";
/// The same once that attempt has begun, until the job is back. Another failure
/// rejects the checkpoint.
const FAILED_BEFORE: &str = "failed-restore-before";
/// In the job's own directory, which only the drain writes, says that the last
/// restore was killed.
const KILLED: &str = "restore-killed";
/// Names the checkpoint that the job's restores failed on, once another one
/// remains to try.
const REJECTED: &str = "rejected";
/// The same once the next restore has taken it, until another checkpoint is
/// in its place. That can take several attempts.
const REJECTED_TAKEN: &str = "rejected-taken";

/// In the unit's runtime directory, which a full disk does not affect, why a
/// restore ended before DMTCP or CRIU began it.
const POSTPONED: &str = "postponed";

/// The error of a restore that no later attempt could do better.
pub fn hopeless(why: impl Into<Box<dyn Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// Once a restore has failed with ERROR before its engine began, have the
/// drain try again later, as the job and its checkpoint had no part in that.
/// The system gives most such errors, as for a full disk. The job does fail
/// if compute itself found that it cannot be restored, or if something is
/// missing.
pub fn postpone(error: &(dyn Error + 'static)) {
    let lasting = error.downcast_ref::<io::Error>().is_none_or(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::NotFound
        )
    });
    if !lasting
        && let Some(runtime) = crate::shutdown::runtime()
        && let Err(failed) =
            crate::queue::publish(&runtime, POSTPONED, error.to_string().as_bytes())
    {
        eprintln!("compute: cannot ask for another attempt: {failed}");
    }
}

/// Why the restore that has just ended should be tried again later, if so.
pub fn take_postponed() -> Option<String> {
    let path = crate::shutdown::runtime()?.join(POSTPONED);
    // The job can write here too, so bound what the drain reads.
    let mut why = Vec::new();
    let read = crate::queue::open_job_file(&path, OpenOptions::new().read(true))
        .and_then(|file| file.take(4096).read_to_end(&mut why));
    // Left behind, it would speak for the slot's next job.
    let _ = fs::remove_file(&path);
    read.is_ok()
        .then(|| String::from_utf8_lossy(&why).into_owned())
}

/// Whether ERROR says that the system ran short of memory or open files, and
/// so nothing about the file that it is about.
pub fn shortage(error: &io::Error) -> bool {
    // ENFILE and EMFILE.
    error.kind() == io::ErrorKind::OutOfMemory || matches!(error.raw_os_error(), Some(23 | 24))
}

/// Whether ERROR can pass without anyone mending what it is about.
pub fn passing(error: &io::Error) -> bool {
    no_room(error) || shortage(error)
}

/// Whether ERROR says that the disk or a quota is full.
pub fn no_room(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// Prepare DIR for a new DMTCP job whose hook reports restores.
pub fn expect_reports(dir: &Path) -> io::Result<()> {
    crate::queue::publish(dir, RESUMED, b"")
}

/// Note that the checkpoint called NAME did not bring the job in DIR back. The
/// next attempt tries it once more, since what was wrong can pass, such as a
/// lack of memory. After that it tries the one before, if there are OTHERS.
/// Returns whether there is anything left to try.
pub fn failed(dir: &Path, name: &str, others: bool) -> io::Result<bool> {
    let before = dir.join(FAILED_BEFORE);
    if crate::queue::read_job_text(&before).is_ok_and(|failed| failed == name) {
        if others {
            crate::queue::publish(dir, REJECTED, name.as_bytes())?;
        }
        crate::queue::remove_if_exists(&before)?;
        return Ok(others);
    }
    crate::queue::publish(dir, FAILED, name.as_bytes())?;
    Ok(true)
}

/// Record that something killed the supervisor of the job in ROOT while it
/// restored the job, which it could not record by itself. The kernel does so
/// if the two take more than the job's memory limit.
pub fn restore_killed(root: &Path) -> io::Result<()> {
    crate::queue::publish(root, KILLED, b"")
}

/// Count that as a failure of the checkpoint that the job in ROOT, with its
/// engine's directory DIR, was being restored from.
pub fn blame_killed(root: &Path, dir: &Path) -> Result<(), Box<dyn Error>> {
    let killed = root.join(KILLED);
    if !killed.try_exists()? {
        return Ok(());
    }
    // Whatever it restored from is in place, unless it never got that far.
    let left = if dir.join("criu").exists() {
        crate::criu::blame(dir)?
    } else {
        let checkpoint = if dir.join("paired").exists() {
            dir.join("current")
        } else {
            first_choice(dir)?.unwrap_or_else(|| dir.to_owned())
        };
        blame(dir, &images(&checkpoint)?)?
    };
    fs::remove_file(killed)?;
    eprintln!("compute: something killed the last restore of the job");
    if left {
        Ok(())
    } else {
        Err("something killed compute twice while it restored the job".into())
    }
}

/// Whether the last restore of the job in DIR failed on a checkpoint that is
/// worth another try.
pub fn worth_another_try(dir: &Path) -> bool {
    let record = dir.join(FAILED).symlink_metadata();
    record.is_ok_and(|record| record.is_file())
}

/// Whether the last restore of the job in DIR rejected its checkpoint.
pub fn rejected(dir: &Path) -> bool {
    let record = dir.join(REJECTED).symlink_metadata();
    record.is_ok_and(|record| record.is_file())
}

/// The name of the checkpoint that the last restore rejected, until
/// `forget_rejected`. Taking it here means that the drain falls back once
/// more only after a restore that failed anew.
pub fn take_rejected(dir: &Path) -> io::Result<Option<String>> {
    let taken = dir.join(REJECTED_TAKEN);
    let absent = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    match fs::rename(dir.join(REJECTED), &taken) {
        Err(error) if !absent(&error) => return Err(error),
        _ => {}
    }
    match crate::queue::read_job_text(&taken) {
        Ok(name) => Ok(Some(name)),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Forget which checkpoint the last restore rejected, now that the job in DIR
/// has another in its place. A later one can get the same name.
pub fn forget_rejected(dir: &Path) -> io::Result<()> {
    crate::queue::remove_if_exists(&dir.join(REJECTED_TAKEN)).map(drop)
}

// DMTCP writes one image per process and renames each from a .temp file when complete.
pub fn images(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut images = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "dmtcp") {
            images.push(path);
        }
    }
    images.sort();
    Ok(images)
}

/// The generation directories in a DMTCP job's directory DIR, oldest first.
/// The job can write there, so only real directories count.
fn generations(dir: &Path) -> io::Result<Vec<(u32, PathBuf)>> {
    let mut generations = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let number = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(GENERATION))
            .and_then(|number| number.parse().ok());
        if let Some(number) = number
            && entry.file_type()?.is_dir()
        {
            generations.push((number, entry.path()));
        }
    }
    generations.sort();
    Ok(generations)
}

/// Whether the job in DIR has checkpointed into generations.
pub fn generational(dir: &Path) -> io::Result<bool> {
    Ok(!generations(dir)?.is_empty())
}

/// Whether every process of a checkpoint has finished its image. DMTCP
/// renames images only once all of them are written, so a finished image
/// and no temporary ones mean that the set is whole.
fn complete(generation: &Path) -> io::Result<bool> {
    Ok(!images(generation)?.is_empty() && temporary(generation)?.is_empty())
}

/// Check that IMAGES are whole, and say what is wrong with them if not. DMTCP
/// compresses images with gzip, whose trailer holds a checksum and the length
/// of the data, so a damaged or truncated image fails the test. Uncompressed
/// images go unchecked. An error means that there was no way to tell.
pub fn intact(images: &[PathBuf]) -> io::Result<Result<(), String>> {
    use std::io::Read;
    for image in images {
        let name = image.file_name().unwrap_or_default().to_string_lossy();
        let mut magic = [0; 2];
        let opened = crate::queue::open_job_file(image, fs::OpenOptions::new().read(true));
        if let Err(err) = opened.and_then(|mut file| file.read_exact(&mut magic)) {
            if shortage(&err) {
                return Err(err);
            }
            return Ok(Err(format!("{name}: {err}")));
        }
        if magic != [0x1f, 0x8b] {
            continue;
        }
        let tested = Command::new("gzip")
            .args(["-t", "--"])
            .arg(image)
            .stdin(std::process::Stdio::null())
            .output()?;
        // The kernel may have killed it to free memory, or a wrapper could not
        // start it.
        if tested.status.code().is_none_or(|code| code >= 126) {
            let status = tested.status;
            return Err(io::Error::other(format!("cannot test {name}: {status}")));
        }
        if !tested.status.success() {
            let why = String::from_utf8_lossy(&tested.stderr);
            return Ok(Err(format!("{name}: {}", why.trim())));
        }
    }
    Ok(Ok(()))
}

/// The images of the newest complete checkpoint in DIR, a DMTCP job's
/// directory or a paired slot. Empty before the first.
pub fn newest(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let generations = generations(dir)?;
    if generations.is_empty() {
        return images(dir);
    }
    for (_, generation) in generations.iter().rev() {
        // The job's supervisor retires older generations meanwhile.
        match complete(generation).and_then(|whole| whole.then(|| images(generation)).transpose()) {
            Ok(Some(images)) => return Ok(images),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Vec::new())
}

/// Check that the checkpoint called NAME, which holds IMAGES, can be
/// restored: that it is intact and not the one REJECTED by the last restore.
fn usable(
    name: &str,
    images: &[PathBuf],
    rejected: Option<&str>,
) -> io::Result<Result<(), String>> {
    if rejected == Some(name) {
        return Ok(Err("could not be restored".into()));
    }
    Ok(intact(images)?.map_err(|why| format!("is damaged ({why})")))
}

/// The images to restore the DMTCP job in DIR from: those of the newest
/// complete checkpoint that is intact and not REJECTED, falling back to the
/// one kept before it. Older hooks wrote every image into DIR itself, where
/// an exited child's image looks like a live one, so only a single image
/// counts there.
pub fn restore_point(dir: &Path, rejected: Option<&str>) -> io::Result<Vec<PathBuf>> {
    if !generational(dir)? && rollback::aside(dir)?.is_empty() {
        return Ok(vec![single_image(dir)?]);
    }
    let mut unusable = None;
    let mut failed: Vec<PathBuf> = Vec::new();
    for (number, generation) in generations(dir)?.into_iter().rev() {
        if !complete(&generation)? {
            continue;
        }
        let images = images(&generation)?;
        match usable(&format!("{GENERATION}{number}"), &images, rejected)? {
            Ok(()) => {
                if let Some(why) = unusable {
                    let goes_on = format!("the job resumes from checkpoint generation {number}");
                    eprintln!("compute: {goes_on}");
                    for failed in &failed {
                        discard(dir, failed)?;
                    }
                    // Only now, or an attempt that fails here would say so
                    // each time.
                    crate::faults::leave(&format!("checkpoint {why}, so {goes_on}"));
                }
                return Ok(images);
            }
            Err(why) => {
                eprintln!("compute: checkpoint generation {number} {why}");
                unusable.get_or_insert(format!("generation {number} {why}"));
                failed.push(generation);
            }
        }
    }
    // The job went back past a newer one, which beats losing the job.
    for (number, aside) in rollback::aside(dir)?.into_iter().rev() {
        if intact(&images(&aside)?)?.is_err() {
            continue;
        }
        let goes_on = format!("the job returns to checkpoint {number} instead");
        eprintln!("compute: {goes_on}");
        // Bring it back first, so that a crash never finds none.
        let generation = reinstate(dir, number, &aside)?;
        for failed in failed.iter().filter(|failed| **failed != generation) {
            discard(dir, failed)?;
        }
        if let Some(why) = &unusable {
            crate::faults::leave(&format!("checkpoint {why}, so {goes_on}"));
        }
        return images(&generation);
    }
    Err(hopeless(match unusable {
        Some(why) => format!("no usable checkpoint ({why})"),
        None => "no complete checkpoint".into(),
    }))
}

/// Make checkpoint NUMBER in ASIDE, which the unpaired job in DIR went back
/// past, the generation again that it was.
fn reinstate(dir: &Path, number: u64, aside: &Path) -> io::Result<PathBuf> {
    let origin = crate::jobs::read(aside, ORIGIN);
    let origin = origin.parse::<u32>().map_or(number, u64::from);
    let generation = dir.join(format!("{GENERATION}{origin}"));
    // Only a later dump that never finished, or that cannot be restored,
    // can have taken its place.
    if generation.symlink_metadata().is_ok() {
        discard(dir, &generation)?;
    }
    forget_rejected(dir)?;
    fs::rename(aside, &generation)?;
    File::open(dir)?.sync_all()?;
    Ok(generation)
}

/// Where the next checkpoint on its way out of the job's directory DIR goes,
/// once what an interrupted removal left there is gone.
fn retired(dir: &Path) -> io::Result<PathBuf> {
    let retired = dir.join(RETIRED);
    if retired.try_exists()? {
        crate::btrfs::remove(&retired)?;
    }
    Ok(retired)
}

/// Remove the checkpoint in PATH within the job's directory DIR. A partly
/// removed one could look complete with fewer processes, so rename it first.
pub fn discard(dir: &Path, path: &Path) -> io::Result<()> {
    let retired = retired(dir)?;
    fs::rename(path, &retired)?;
    crate::btrfs::remove(&retired)
}

/// The checkpoints that a DMTCP job in DIR could be restored from, by
/// number, not counting those it went back past.
pub fn kept(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    if dir.join("paired").exists() {
        return pairs(dir);
    }
    if !generational(dir)? {
        // An older hook keeps a single checkpoint, in place, and one of
        // several processes cannot be restored.
        let found = images(dir)?.len() == 1;
        return Ok(found.then(|| (1, dir.to_owned())).into_iter().collect());
    }
    let mut kept = Vec::new();
    for (natural, generation) in generations(dir)? {
        if complete(&generation)? {
            let number = rollback::number_of(dir, &generation, natural.into())?;
            kept.push((number, generation));
        }
    }
    Ok(kept)
}

/// Make checkpoint NUMBER of the stopped DMTCP job in DIR its last one, and
/// set newer ones aside. Returns false if there is no such checkpoint.
/// Repeating this after an interruption completes it.
pub fn go_back(dir: &Path, number: u64) -> io::Result<bool> {
    if dir.join("paired").exists() {
        return go_back_pair(dir, number);
    }
    let live = kept(dir)?;
    let aside = rollback::find_aside(dir, number)?;
    let found = live.iter().any(|(n, _)| *n == number);
    if !found && aside.is_none() {
        return Ok(false);
    }
    for (n, generation) in live.into_iter().filter(|(n, _)| *n > number) {
        let name = generation.file_name().and_then(|name| name.to_str());
        if let Some(origin) = name.and_then(|name| name.strip_prefix(GENERATION)) {
            crate::queue::publish(&generation, ORIGIN, origin.as_bytes())?;
        }
        rollback::set_aside(dir, n, &generation)?;
    }
    if let Some(aside) = aside.filter(|_| !found) {
        reinstate(dir, number, &aside)?;
    }
    Ok(true)
}

/// The free slot of a paired job, beside the one that `current` names.
fn free_slot(current: &Path) -> &'static str {
    if current == Path::new("a") { "b" } else { "a" }
}

/// Where the next pair of the job in DIR is saved.
fn next_slot(dir: &Path) -> PathBuf {
    dir.join(free_slot(
        &dir.join("current").read_link().unwrap_or_default(),
    ))
}

/// How much of the working tree has been copied for the next pair of the job in
/// DIR.
pub fn copied(dir: &Path) -> u64 {
    crate::jobs::size(&next_slot(dir).join("work"))
}

/// Whether the supervisor of the job in DIR waits for the disk to take its next
/// pair, which shows no progress.
pub fn syncing(dir: &Path) -> bool {
    crate::queue::open_job_dir(&next_slot(dir))
        .is_ok_and(|slot| matches!(slot.try_lock(), Err(fs::TryLockError::WouldBlock)))
}

/// The pairs of the job in DIR by number, the current one last. Pairs from
/// before they recorded their numbers count from their neighbour, or from 1.
fn pairs(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let current = match dir.join("current").read_link() {
        Ok(current) if current == Path::new("a") || current == Path::new("b") => current,
        Ok(_) => return Err(hopeless("invalid checkpoint pointer")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    // The supervisor may have been stopped, or be about, to rename it.
    let free = dir.join(free_slot(&current));
    let before = if free.join(WHOLE).is_file() {
        free
    } else {
        dir.join(PREVIOUS)
    };
    let current = dir.join(current);
    let before = before
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir())
        .then_some(before);
    let earlier = match &before {
        Some(slot) => rollback::number(slot, NUMBER)?,
        None => None,
    };
    let natural = earlier.map_or(1 + u64::from(before.is_some()), |n| n.saturating_add(1));
    let newest = rollback::number_of(dir, &current, natural)?;
    let earlier = earlier.unwrap_or(newest.saturating_sub(1));
    let mut pairs: Vec<_> = before.map(|slot| (earlier, slot)).into_iter().collect();
    pairs.push((newest, current));
    Ok(pairs)
}

/// A stop ends the supervisor as soon as its new pair is current, perhaps
/// before the pair before it became the previous one. Finish that.
fn adopt(dir: &Path) -> io::Result<()> {
    let free = dir.join(free_slot(&dir.join("current").read_link()?));
    if free.join(WHOLE).is_file() {
        Snapshots::keep_previous(dir, &free)?;
    }
    Ok(())
}

/// Make the pair in PATH the current one of the job in DIR. Returns the slot
/// of the one that was, for the caller to keep or remove.
fn point_to(dir: &Path, path: &Path) -> io::Result<PathBuf> {
    let slot = dir.join("current").read_link()?;
    let free = free_slot(&slot);
    let target = dir.join(free);
    if target.try_exists()? {
        discard(dir, &target)?;
    }
    fs::rename(path, &target)?;
    crate::queue::repoint(dir, "current", Path::new(free))?;
    forget_rejected(dir)?;
    Ok(dir.join(slot))
}

fn go_back_pair(dir: &Path, number: u64) -> io::Result<bool> {
    if pairs(dir)?.is_empty() {
        return Ok(false);
    }
    // Slots are about to change neighbours, so record what those imply.
    rollback::settle(dir)?;
    adopt(dir)?;
    let kept = pairs(dir)?;
    let (newest, _) = kept[kept.len() - 1];
    if newest != number {
        let chosen = match kept.into_iter().find(|(n, _)| *n == number) {
            Some((_, slot)) => slot,
            None => match rollback::find_aside(dir, number)? {
                Some(aside) => aside,
                None => return Ok(false),
            },
        };
        let old = point_to(dir, &chosen)?;
        if newest > number {
            rollback::set_aside(dir, newest, &old)?;
        } else {
            Snapshots::keep_previous(dir, &old)?;
        }
    }
    // An interruption can leave a newer pair as the previous one.
    for (n, slot) in pairs(dir)? {
        if n > number {
            rollback::set_aside(dir, n, &slot)?;
        }
    }
    Ok(true)
}

/// Prepare to count the processes that a restore of the job in DIR brings
/// back, if its hook reports them.
pub fn await_reports(dir: &Path) -> io::Result<()> {
    if dir.join(RESUMED).symlink_metadata().is_ok() {
        expect_reports(dir)?;
        begin(dir)?;
    }
    Ok(())
}

/// Record that the job in DIR is being restored, until `restored`.
pub fn begin(dir: &Path) -> io::Result<()> {
    crate::queue::publish(dir, RESTORING, b"")
}

/// Whether a restore of the job in DIR has yet to bring back every process.
pub fn restoring(dir: &Path) -> bool {
    dir.join(RESTORING).symlink_metadata().is_ok()
}

/// The same while DMTCP has not brought back a single process.
pub fn nothing_restored(dir: &Path) -> bool {
    restoring(dir) && reports(dir) == Some(0)
}

/// Record that the job in DIR is back, if it was being restored.
pub fn restored(dir: &Path) {
    for name in [FAILED_BEFORE, RESTORING] {
        if let Err(error) = crate::queue::remove_if_exists(&dir.join(name)) {
            eprintln!("compute: cannot record that the job is back: {error}");
        }
    }
}

/// Follows a restore until every process of the job is back.
struct Restore {
    processes: u64,
    stall: Stall,
}

impl Restore {
    /// Follow the restore of the job in DIR from IMAGES, unless the job's
    /// hook does not report one.
    fn follow(dir: &Path, images: &[PathBuf]) -> Option<Self> {
        restoring(dir).then(|| Self {
            processes: images.len() as u64,
            stall: Stall::new(),
        })
    }

    fn finished(&self, dir: &Path) -> bool {
        reports(dir).is_none_or(|back| back >= self.processes)
    }

    /// Why DMTCP will never finish the restore, once it has neither read
    /// nor brought back a process for too long. It may still be loading
    /// one process while others wait for it.
    fn stuck(&mut self, dir: &Path) -> Option<&'static str> {
        let progress = || {
            let read: Option<u64> = loaders().into_iter().map(bytes_read).sum();
            Some(read? + reports(dir)?)
        };
        if !self.stall.stuck(progress) {
            None
        } else if loaders().is_empty() {
            Some("DMTCP did not bring back every process of the checkpoint")
        } else {
            Some("DMTCP stopped reading the checkpoint before its end")
        }
    }
}

/// How many processes the restore in DIR has brought back, or None once a
/// process could not report. Its hook then removes the file, so that a
/// running job never passes for a restore that hangs.
fn reports(dir: &Path) -> Option<u64> {
    match dir.join(RESUMED).symlink_metadata() {
        Ok(reports) => Some(reports.len()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(0),
    }
}

/// DMTCP's loaders. A process keeps this name until its memory is back.
fn loaders() -> Vec<u32> {
    // The drain adopts restored processes that have lost their parent.
    let mut pids = crate::supervise::tree(std::os::unix::process::parent_id()).unwrap_or_default();
    pids.retain(|pid| {
        fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name == "mtcp_restart\n")
    });
    pids
}

/// Once a restore of IMAGES in DIR has failed with STATUS, blame their
/// checkpoint if DMTCP never brought back every process. A job that ran again
/// failed on its own.
pub fn judge(dir: &Path, images: &[PathBuf], status: ExitStatus) -> io::Result<()> {
    match dir.join(RESUMED).symlink_metadata() {
        // This is how `nice` says that it could not run DMTCP.
        Ok(resumed) if resumed.len() == 0 && matches!(status.code(), Some(126 | 127)) => {
            postpone(&io::Error::other(format!("cannot run DMTCP: {status}")));
            return Ok(());
        }
        Ok(resumed) if resumed.len() < images.len() as u64 => {}
        // Without a count, blame the job as before.
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => return Ok(()),
    }
    eprintln!("compute: DMTCP could not restore the job from its checkpoint");
    blame(dir, images).map(drop)
}

/// Note that the checkpoint with IMAGES did not bring the DMTCP job in DIR
/// back. Returns whether there is anything left to try.
fn blame(dir: &Path, images: &[PathBuf]) -> io::Result<bool> {
    let Some(checkpoint) = images.first().and_then(|image| image.parent()) else {
        return Ok(true);
    };
    let current = dir.join("current");
    let (name, mut others) = if checkpoint == current {
        (current.read_link()?, !previous_pair(dir)?.is_empty())
    } else {
        let mut older = false;
        for (_, generation) in generations(dir)? {
            if generation == checkpoint {
                break;
            }
            older |= complete(&generation)?;
        }
        (checkpoint.file_name().unwrap_or_default().into(), older)
    };
    others |= !rollback::aside(dir)?.is_empty();
    failed(dir, &name.to_string_lossy(), others)
}

/// The images of a paired job's pair before its current one, if any.
fn previous_pair(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let previous = dir.join(PREVIOUS);
    if previous.is_dir() {
        images(&previous)
    } else {
        Ok(Vec::new())
    }
}

/// Before a restore from the checkpoint holding KEEP, remove every newer or
/// incomplete generation, partial images and the hook's temporary clock
/// records. The restored job numbers its next checkpoint after the one it
/// came from, and a newer leftover would collide with it. Older complete
/// generations remain to fall back on.
pub fn tidy(dir: &Path, keep: &Path) -> io::Result<()> {
    let generations = generations(dir)?;
    let kept = generations
        .iter()
        .find(|(_, generation)| keep.starts_with(generation))
        .map(|(number, _)| *number);
    for (number, generation) in generations {
        if kept.is_some_and(|kept| number == kept) {
            continue;
        }
        if kept.is_none_or(|kept| number > kept) || !complete(&generation)? {
            discard(dir, &generation)?;
        }
    }
    // What an interrupted removal left only takes space.
    if let Err(error) = retired(dir) {
        eprintln!("compute: could not remove the rest of an old checkpoint: {error}");
    }
    for partial in partial_images(dir)? {
        fs::remove_file(partial)?;
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("clock.") && name.ends_with(".new"))
        {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Where DMTCP saves, beside IMAGE, the contents of files that its process has
/// deleted and still has open.
fn saved_files(image: &Path) -> PathBuf {
    let mut name = image.file_stem().unwrap_or_default().to_owned();
    name.push("_files");
    image.with_file_name(name)
}

/// The size of IMAGES in DIR, with the files that DMTCP saved with them. A pair
/// keeps those files apart.
pub fn bytes(dir: &Path, images: &[PathBuf]) -> u64 {
    let mut bytes = crate::jobs::size(&dir.join(DELETED));
    for image in images {
        for part in [image, &saved_files(image)] {
            bytes = bytes.saturating_add(crate::jobs::size(part));
        }
    }
    bytes
}

/// The files that DMTCP saved beside IMAGE, and their directory. Usually there
/// are none.
fn deleted_files(image: &Path) -> io::Result<Option<(PathBuf, Vec<PathBuf>)>> {
    let saved = saved_files(image);
    match saved.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => return Ok(None),
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(&saved)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.push(entry.path());
        }
    }
    Ok((!files.is_empty()).then_some((saved, files)))
}

/// Link what DMTCP saved beside IMAGES of deleted files into the directory TO,
/// if it did.
fn link_deleted_files(images: &[PathBuf], to: &Path) -> io::Result<()> {
    for image in images {
        let Some((saved, files)) = deleted_files(image)? else {
            continue;
        };
        fs::create_dir_all(to)?;
        let to = to.join(saved.file_name().unwrap_or_default());
        fs::create_dir(&to)?;
        for file in files {
            fs::hard_link(&file, to.join(file.file_name().unwrap_or_default()))?;
        }
    }
    Ok(())
}

/// Make what `link_deleted_files` put into DIR durable, if anything.
fn sync_deleted_files(dir: &Path) -> io::Result<()> {
    if !dir.symlink_metadata().is_ok_and(|dir| dir.is_dir()) {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_deleted_files(&entry.path())?;
        } else {
            crate::queue::open_job_file(&entry.path(), fs::OpenOptions::new().read(true))?
                .sync_all()?;
        }
    }
    crate::queue::sync_job_dir(dir)
}

/// Put what the pair in SLOT keeps of deleted files back where its images look
/// for it, in the job's directory DIR. That goes once the job has a newer
/// checkpoint, or before its next restore.
pub fn return_deleted_files(dir: &Path, slot: &Path) -> io::Result<()> {
    let kept = slot.join(DELETED);
    if !kept.symlink_metadata().is_ok_and(|kept| kept.is_dir()) {
        return Ok(());
    }
    for (_, generation) in generations(&kept)? {
        let to = dir.join(generation.file_name().unwrap_or_default());
        fs::create_dir(&to)?;
        for entry in fs::read_dir(&generation)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let to = to.join(entry.file_name());
            fs::create_dir(&to)?;
            for file in fs::read_dir(entry.path())? {
                let file = file?;
                fs::hard_link(file.path(), to.join(file.file_name()))?;
            }
        }
    }
    Ok(())
}

/// Make IMAGES and their directory entries durable, up to the job's
/// directory DIR.
pub fn sync_images(dir: &Path, images: &[PathBuf]) -> io::Result<()> {
    for image in images {
        crate::queue::open_job_file(image, fs::OpenOptions::new().read(true))?.sync_all()?;
        if let Some((saved, files)) = deleted_files(image)? {
            for file in files {
                crate::queue::open_job_file(&file, fs::OpenOptions::new().read(true))?
                    .sync_all()?;
            }
            crate::queue::sync_job_dir(&saved)?;
        }
    }
    if let Some(parent) = images.first().and_then(|image| image.parent())
        && parent != dir
    {
        crate::queue::sync_job_dir(parent)?;
    }
    crate::queue::sync_job_dir(dir)
}

/// The clock record in DIR, which the job can write, so bound its size.
fn clocks(dir: &Path) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut record = Vec::new();
    let path = dir.join(crate::clock::RECORD);
    match crate::queue::open_job_file(&path, fs::OpenOptions::new().read(true)) {
        Ok(file) => file.take(256).read_to_end(&mut record)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(record))
}

/// Keep the clocks that the job in DIR recorded for its last checkpoint
/// with that CHECKPOINT.
pub fn keep_clocks(dir: &Path, checkpoint: &Path) -> io::Result<()> {
    match clocks(dir)? {
        Some(record) => crate::queue::publish(checkpoint, crate::clock::RECORD, &record),
        None => Ok(()),
    }
}

/// Where the images are that a restore of the job in DIR tries first.
pub fn first_choice(dir: &Path) -> io::Result<Option<PathBuf>> {
    Ok(kept(dir)?.pop().map(|(_, path)| path))
}

/// The drain had to continue the clocks in the record of the job in DIR
/// before anything chose CHECKPOINT. If that one holds others, put them in
/// place and return true: only another attempt can continue those.
/// Otherwise the job's sleeps would end early, or last too long.
pub fn change_clocks(dir: &Path, checkpoint: &Path) -> io::Result<bool> {
    // An older hook writes its image beside the job's only record.
    if checkpoint == dir {
        return Ok(false);
    }
    let Some(record) = clocks(checkpoint)? else {
        return Ok(false);
    };
    if clocks(dir)?.as_ref() == Some(&record) {
        return Ok(false);
    }
    crate::queue::publish(dir, crate::clock::RECORD, &record)?;
    crate::queue::publish(dir, AGAIN, b"")?;
    Ok(true)
}

/// Whether the last attempt at the job in DIR asked for another.
pub fn again(dir: &Path) -> bool {
    let record = dir.join(AGAIN).symlink_metadata();
    record.is_ok_and(|record| record.is_file())
}

/// Forget that an earlier attempt asked for this one, but not the checkpoint
/// that it failed on.
pub fn begin_attempt(dir: &Path) -> io::Result<()> {
    crate::queue::remove_if_exists(&dir.join(AGAIN))?;
    match fs::rename(dir.join(FAILED), dir.join(FAILED_BEFORE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// When the last of IMAGES got its final name. DMTCP lets the job go on then.
fn last_change(images: &[PathBuf]) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let changed = |image: &PathBuf| {
        let metadata = image.symlink_metadata().ok()?;
        let seconds = u64::try_from(metadata.ctime()).ok()?;
        let time = Duration::new(seconds, metadata.ctime_nsec() as u32);
        Some(SystemTime::UNIX_EPOCH + time)
    };
    images.iter().filter_map(changed).max()
}

/// Record in the directory CHECKPOINT that the job stood still for it from
/// when DMTCP made the directory GENERATION until ENDED.
fn record_time(checkpoint: &Path, generation: &Path, ended: SystemTime) {
    // Not every filesystem knows when that was.
    let began = generation.symlink_metadata().and_then(|m| m.created());
    if let Some(froze) = began.ok().and_then(|t| ended.duration_since(t).ok()) {
        crate::pace::record(checkpoint, froze);
    }
}

/// Record the host, clocks and number of the newest complete generation in
/// DIR, unless it was RECORDED already.
fn record_host(dir: &Path, recorded: &mut Option<u32>) -> io::Result<()> {
    for (number, generation) in generations(dir)?.into_iter().rev() {
        if Some(number) == *recorded {
            return Ok(());
        }
        if complete(&generation)? {
            if !generation.join(crate::compat::RECORD).exists() {
                crate::compat::record(&generation)?;
            }
            // The next dump replaces the job's clock record.
            if !generation.join(crate::clock::RECORD).exists() {
                keep_clocks(dir, &generation)?;
            }
            if !generation.join(NUMBER).exists() {
                rollback::record(dir, &generation, number.into())?;
            }
            if !generation.join(crate::pace::RECORD).exists()
                && let Some(ended) = last_change(&images(&generation)?)
            {
                record_time(&generation, &generation, ended);
            }
            *recorded = Some(number);
            return Ok(());
        }
    }
    Ok(())
}

/// Once a newer checkpoint is complete, make it durable and remove the
/// generations before it, including any images of exited processes, but
/// keep the last complete one to fall back on if the newest is damaged. A
/// generation after RESUMED, the newest that the job in DIR started with,
/// also supersedes those that the job went back past.
fn retire(dir: &Path, resumed: Option<u32>) -> io::Result<()> {
    let generations = generations(dir)?;
    if generations.len() < 2 {
        return Ok(());
    }
    let mut whole = Vec::new();
    for (index, (_, generation)) in generations.iter().enumerate() {
        if complete(generation)? {
            whole.push(index);
        }
    }
    let Some(&newest) = whole.last() else {
        return Ok(());
    };
    let previous = whole.iter().rev().nth(1).copied();
    let stale: Vec<_> = generations[..newest]
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != previous)
        .map(|(_, (_, generation))| generation)
        .collect();
    let returned = Some(generations[newest].0) > resumed && !rollback::aside(dir)?.is_empty();
    if stale.is_empty() && !returned {
        return Ok(());
    }
    sync_images(dir, &images(&generations[newest].1)?)?;
    for old in stale {
        discard(dir, old)?;
    }
    if returned {
        rollback::forget_aside(dir)?;
    }
    Ok(())
}

pub fn single_image(dir: &Path) -> io::Result<PathBuf> {
    let mut images = images(dir)?;
    match images.len() {
        1 => Ok(images.remove(0)),
        0 => Err(hopeless("no checkpoint image")),
        n => Err(hopeless(format!(
            "found {n} process images, but compute restores only single-process DMTCP jobs"
        ))),
    }
}

fn temporary(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut partial = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".dmtcp.temp"))
        {
            partial.push(path);
        }
    }
    Ok(partial)
}

/// Images DMTCP began in the job's directory DIR or its generations but
/// never completed, and what it saved of deleted files before it began one.
/// DMTCP ends a job whose image it cannot finish writing, for example on a full
/// disk.
pub fn partial_images(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut partial = temporary(dir)?;
    for (_, generation) in generations(dir)? {
        partial.extend(temporary(&generation)?);
        // A restore put these back.
        let returned = dir
            .join("current")
            .join(DELETED)
            .join(generation.file_name().unwrap_or_default());
        if !images(&generation)?.is_empty() || returned.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&generation)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry.file_name().to_string_lossy().ends_with("_files")
            {
                for file in fs::read_dir(entry.path())? {
                    partial.push(file?.path());
                }
            }
        }
    }
    Ok(partial)
}

/// Whether the DMTCP job checkpointing into DIR has saved more than one
/// process there, as a hook from before generations does. The first time,
/// record it and explain the consequences in the job's log. Image names
/// persist across checkpoints, so the answer never reverts.
pub fn several_processes(dir: &Path) -> bool {
    if dir.join(MULTIPROCESS).exists() {
        return true;
    }
    if !images(dir).is_ok_and(|images| images.len() > 1) {
        return false;
    }
    if let Err(err) = crate::queue::publish(dir, MULTIPROCESS, b"") {
        eprintln!("compute: cannot record a multi-process checkpoint: {err}");
    }
    eprintln!(
        "compute: the job now has more than one process, which compute cannot restore \
         from this job's DMTCP checkpoints, since it started under an older version. \
         A pause keeps it in memory, and a stop or reboot may lose its progress."
    );
    true
}

// Only queue jobs have a managed work directory. Never roll back an arbitrary cwd.
pub struct Snapshots {
    dir: PathBuf,
    work: PathBuf,
    listener: UnixListener,
    /// The last generation paired, and whether that succeeded.
    paired: Cell<Option<(u32, bool)>>,
}

/// How long a checkpoint's finished images may wait beside a partial one.
/// DMTCP renames them all together once every image is written, so a
/// partial image left this long means that its process died writing it.
const STRAGGLER: Duration = Duration::from_secs(30);

/// Whether the newest checkpoint in DIR has kept a partial image beside
/// finished ones since SINCE first noticed it. The coordinator lets the
/// other processes continue without one that died writing its image.
fn broken(dir: &Path, since: &mut Option<(u32, Instant)>) -> io::Result<bool> {
    let newest = generations(dir)?.pop();
    let Some((number, generation)) = newest else {
        return Ok(false);
    };
    if images(&generation)?.is_empty() || temporary(&generation)?.is_empty() {
        *since = None;
        return Ok(false);
    }
    match since {
        Some((noticed, at)) if *noticed == number => Ok(at.elapsed() >= STRAGGLER),
        _ => {
            *since = Some((number, Instant::now()));
            Ok(false)
        }
    }
}

impl Snapshots {
    pub fn open(dir: &Path, work: PathBuf) -> io::Result<Self> {
        let path = dir.join("snapshot.sock");
        if path.try_exists()? {
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            dir: dir.into(),
            work,
            listener,
            paired: Cell::new(None),
        })
    }

    /// Hooks that have begun to wait for their checkpoint's pair, in
    /// processes below JOB. Landlock does not keep other jobs from a socket
    /// that has a name, so hang up on everyone else. Take only so many at a
    /// time, so that they can neither use up this process's descriptors nor
    /// keep it here.
    fn asked(&self, job: u32) -> io::Result<Vec<UnixStream>> {
        const MOST: usize = 256;
        let mut asking = Vec::new();
        while asking.len() < MOST {
            match self.listener.accept() {
                Ok((stream, _)) => asking.push(stream),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
        }
        if !asking.is_empty() {
            // Without a list, a pair is lost, but not the job.
            let processes = crate::supervise::tree(job).unwrap_or_default();
            asking.retain(|stream| {
                crate::sys::peer(stream).is_ok_and(|peer| processes.contains(&peer))
            });
        }
        Ok(asking)
    }

    /// Pair the newest checkpoint with a copy of the working tree, and say
    /// whether the hook may continue, or None while another process of the
    /// job is still renaming its image. Every process asks while all of them
    /// are stopped, so the first answer about a generation holds for all.
    fn pair(&self) -> Option<bool> {
        let report = |result: io::Result<()>| match result {
            Ok(()) => true,
            Err(error) => {
                eprintln!("compute: could not save snapshot: {error}");
                crate::faults::leave(&format!("could not copy the job's files: {error}"));
                false
            }
        };
        let newest = match generations(&self.dir) {
            Ok(generations) => generations.into_iter().last(),
            Err(error) => return Some(report(Err(error))),
        };
        // An older hook writes the only image into the job's directory.
        let Some((number, generation)) = newest else {
            return Some(report(
                single_image(&self.dir)
                    .and_then(|image| Self::save(&self.dir, &self.work, &[image])),
            ));
        };
        if let Some((paired, ok)) = self.paired.get()
            && paired == number
        {
            return Some(ok);
        }
        let ok = match complete(&generation) {
            Ok(false) => return None,
            Ok(true) => report(
                images(&generation).and_then(|images| Self::save(&self.dir, &self.work, &images)),
            ),
            Err(error) => report(Err(error)),
        };
        self.paired.set(Some((number, ok)));
        Some(ok)
    }

    fn save(dir: &Path, work: &Path, images: &[PathBuf]) -> io::Result<()> {
        let next = free_slot(&dir.join("current").read_link().unwrap_or_default());
        let slot = dir.join(next);
        let generation = images[0].parent().and_then(|parent| parent.file_name());
        let natural = generation
            .and_then(|name| name.to_str()?.strip_prefix(GENERATION)?.parse().ok())
            .unwrap_or_else(|| pairs(dir).map_or(1, |p| p.last().map_or(1, |(n, _)| n + 1)));
        let number = rollback::assign(dir, natural)?;
        if slot.try_exists()? {
            discard(dir, &slot)?;
        }
        fs::create_dir(&slot)?;
        for image in images {
            let name = image.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            fs::hard_link(image, slot.join(name))?;
        }
        if let Some(generation) = generation.filter(|_| images[0].parent() != Some(dir)) {
            link_deleted_files(images, &slot.join(DELETED).join(generation))?;
        }
        if let Err(err) = crate::compat::record(&slot) {
            eprintln!("compute: cannot record where the checkpoint was written: {err}");
        }
        // Every process is stopped, and has recorded its clocks.
        if let Err(err) = keep_clocks(dir, &slot) {
            eprintln!("compute: cannot keep the checkpoint's clocks: {err}");
        }
        let saved = save_work(work, &slot.join("work")).and_then(|syncing| {
            sync_deleted_files(&slot.join(DELETED))?;
            sync_images(&slot, &self::images(&slot)?)?;
            crate::queue::publish(&slot, NUMBER, number.to_string().as_bytes())?;
            crate::queue::publish(&slot, WHOLE, b"")?;
            Ok(syncing)
        });
        let _syncing = match saved {
            Ok(syncing) => syncing,
            Err(err) => {
                let _ = discard(dir, &slot);
                return Err(err);
            }
        };
        // An older hook writes the image into the job's directory.
        if let Some(generation) = images[0].parent().filter(|parent| *parent != dir) {
            record_time(&slot, generation, SystemTime::now());
        }
        crate::queue::repoint(dir, "current", Path::new(next))?;
        // Keep the pair before as the one to fall back on, once the pointer
        // is durable, and retire the one before that.
        let old = dir.join(if next == "a" { "b" } else { "a" });
        if old.exists()
            && let Err(err) = Self::keep_previous(dir, &old)
        {
            eprintln!("compute: could not retire old checkpoint: {err}");
        }
        if let Err(err) = rollback::forget_aside(dir) {
            eprintln!("compute: could not remove a checkpoint that was set aside: {err}");
        }
        Ok(())
    }

    // The drain may kill the supervisor at any point once the new pair is
    // current, so rename before removing, and a kept pair is never partial.
    fn keep_previous(dir: &Path, old: &Path) -> io::Result<()> {
        let previous = dir.join(PREVIOUS);
        let retired = retired(dir)?;
        if previous.try_exists()? {
            fs::rename(&previous, &retired)?;
        }
        fs::rename(old, previous)?;
        File::open(dir)?.sync_all()?;
        if retired.try_exists()? {
            crate::btrfs::remove(&retired)?;
        }
        Ok(())
    }

    /// The images of the current pair. If they are damaged or REJECTED, fall
    /// back to the pair before, or to one that the job went back past. The
    /// caller puts the working tree back, once this attempt goes ahead: each
    /// time, the tree it displaces replaces the one kept from the time before.
    pub fn choose(&self, rejected: Option<&str>) -> io::Result<Vec<PathBuf>> {
        let current = self.dir.join("current");
        let newest = images(&current)?;
        if newest.is_empty() {
            return Err(hopeless("no checkpoint image"));
        }
        let slot = current.read_link()?;
        adopt(&self.dir)?;
        if let Err(why) = usable(&slot.to_string_lossy(), &newest, rejected)? {
            let whole = |images: &[PathBuf]| -> io::Result<bool> {
                Ok(!images.is_empty() && intact(images)?.is_ok())
            };
            let goes_on;
            let other = if whole(&previous_pair(&self.dir)?)? {
                goes_on = format!(
                    "the newest checkpoint {why}, so the job resumes from the one before it"
                );
                self.dir.join(PREVIOUS)
            } else {
                let mut usable = None;
                for (number, slot) in rollback::aside(&self.dir)?.into_iter().rev() {
                    if let Ok(images) = images(&slot)
                        && whole(&images)?
                    {
                        usable = Some((number, slot));
                        break;
                    }
                }
                let Some((number, slot)) = usable else {
                    return Err(hopeless(format!("no usable checkpoint (the newest {why})")));
                };
                goes_on = format!(
                    "the chosen checkpoint {why}, so the job returns to checkpoint {number}"
                );
                slot
            };
            eprintln!("compute: {goes_on}");
            let old = point_to(&self.dir, &other)?;
            // Only now, or an attempt that fails here would say so each time.
            crate::faults::leave(&goes_on);
            discard(&self.dir, &old)?;
        }
        images(&current)
    }

    #[cfg(test)]
    fn restore(&self, rejected: Option<&str>) -> io::Result<Vec<PathBuf>> {
        let images = self.choose(rejected)?;
        restore_work(&self.dir, &self.work)?;
        Ok(images)
    }
}

/// Run a DMTCP job until it exits, serving SNAPSHOTS for a paired job,
/// retiring superseded checkpoints and watching DIR for a checkpoint that
/// compute could not restore. If COMMAND restores the job from the images in
/// RESTORED, end it should that hang.
pub fn run(
    dir: &Path,
    snapshots: Option<&Snapshots>,
    restored: Option<&[PathBuf]>,
    command: &mut Command,
) -> io::Result<ExitStatus> {
    let mut restore = restored.and_then(|images| Restore::follow(dir, images));
    let resumed = match snapshots {
        // Only a new pair supersedes others, and `save` sees to that.
        Some(_) => Some(u32::MAX),
        None => generations(dir)?.last().map(|(number, _)| *number),
    };
    let mut child = command.spawn().inspect_err(|error| {
        if restored.is_some() {
            postpone(error);
        }
    })?;
    let mut several = false;
    let mut retiring = true;
    let mut recording = snapshots.is_none();
    let mut recorded = None;
    let mut partial = None;
    // Hooks waiting for their checkpoint's pair, with the job stopped.
    let mut asking = Vec::new();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if let Some(following) = &mut restore {
            if following.finished(dir) {
                self::restored(dir);
                restore = None;
            } else if let Some(why) = following.stuck(dir) {
                eprintln!("compute: {why}");
                crate::supervise::signal_all(crate::supervise::SIGKILL)?;
                return child.wait();
            }
        }
        // Like DMTCP with a single process, end the job, and the drain
        // resumes it from its last complete checkpoint.
        if broken(dir, &mut partial)? {
            eprintln!("compute: a process of the job ended while writing its checkpoint image");
            crate::supervise::signal_all(crate::supervise::SIGKILL)?;
            return child.wait();
        }
        several = several || several_processes(dir);
        if let Some(snapshots) = snapshots {
            // The drain adopts processes of the job that lose their parent.
            match snapshots.asked(std::os::unix::process::parent_id()) {
                Ok(more) => asking.extend(more),
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(err);
                }
            }
            // A hook connects once its own process has renamed its image.
            let answer = if asking.is_empty() {
                None
            } else if several {
                Some(false)
            } else {
                snapshots.pair()
            };
            if let Some(paired) = answer {
                for mut stream in asking.drain(..) {
                    if paired {
                        let _ = stream.write_all(b"1");
                    }
                }
            }
        }
        // A paired job's pairs record their host as they are saved.
        if recording && let Err(error) = record_host(dir, &mut recorded) {
            eprintln!("compute: cannot record where the checkpoint was written: {error}");
            recording = false;
        }
        if retiring && let Err(error) = retire(dir, resumed) {
            // Older images only cost space, so say so once.
            eprintln!("compute: could not remove superseded checkpoints: {error}");
            retiring = false;
        }
        let pause = if asking.is_empty() { 100 } else { 10 };
        std::thread::sleep(Duration::from_millis(pause));
    }
}

impl Drop for Snapshots {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.dir.join("snapshot.sock"));
    }
}

/// The name that the directory open as DIR had when it was removed.
#[cfg(test)]
pub fn last_name(dir: &File) -> String {
    use std::os::fd::AsRawFd;
    let path = fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    name.strip_suffix(" (deleted)").unwrap().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::os::unix::process::ExitStatusExt;

    /// How a program ends with CODE.
    fn exit(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    /// Have two restores in a row of the job in DIR from IMAGES fail.
    fn fail_twice(dir: &Path, images: &[PathBuf]) {
        expect_reports(dir).unwrap();
        for first in [true, false] {
            begin_attempt(dir).unwrap();
            judge(dir, images, exit(1)).unwrap();
            assert_eq!(worth_another_try(dir), first);
        }
    }

    #[test]
    fn rotation_preserves_current_even_on_failure() {
        let dir = std::env::temp_dir().join(format!("compute-rotate-{}", std::process::id()));
        fs::create_dir_all(dir.join("work")).unwrap();
        let save = || Snapshots::save(&dir, &dir.join("work"), &[dir.join("test.dmtcp")]);
        fs::write(dir.join("test.dmtcp"), "image").unwrap();
        save().unwrap();
        save().unwrap();
        assert!(!dir.join("a").exists());
        fs::remove_dir(dir.join("work")).unwrap();
        assert!(save().is_err());
        assert!(!dir.join("a").exists());
        assert!(dir.join("current/work").exists());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_working_tree_that_forbids_changes_is_restored_as_it_was() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("compute-closed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (dir, work) = (root.join("task"), root.join("work"));
        fs::create_dir_all(dir.join("current")).unwrap();
        fs::create_dir(&work).unwrap();
        fs::write(work.join("data"), "saved").unwrap();
        let mode = |mode| fs::set_permissions(&work, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o555);
        save_work(&work, &dir.join("current/work")).unwrap();
        mode(0o755);
        fs::write(work.join("data"), "later").unwrap();
        // Each restore moves one such tree in, and the next one moves it away.
        let restored = [0o500, 0o555].map(|before| {
            mode(before);
            restore_work(&dir, &work).map_err(|err| err.to_string())
        });
        let found = (
            fs::read_to_string(work.join("data")).unwrap(),
            work.metadata().unwrap().permissions().mode() & 0o777,
        );
        crate::btrfs::remove(&root).unwrap();
        assert_eq!(restored, [Ok(()), Ok(())]);
        assert_eq!(found, ("saved".into(), 0o555));
    }

    #[test]
    fn a_copy_of_the_working_tree_can_have_the_room_of_the_one_replaced_before() {
        let root = std::env::temp_dir().join(format!("compute-replaced-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (dir, work) = (root.join("task"), root.join("work"));
        fs::create_dir_all(dir.join("interrupted")).unwrap();
        fs::write(dir.join("interrupted/mine"), "").unwrap();
        // An earlier restore ended before the new tree was in place, so this
        // is still what the job had. Nothing can be copied here.
        assert!(restore_work(&dir, &work).is_err());
        assert!(dir.join("interrupted/mine").exists());
        fs::create_dir(&work).unwrap();
        assert!(restore_work(&dir, &work).is_err());
        assert!(!dir.join("interrupted").exists() && work.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn each_checkpoint_restores_only_the_processes_it_saved() {
        let dir = std::env::temp_dir().join(format!("compute-generations-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let generation = |n: u32| dir.join(format!("generation-{n}"));
        for n in [1, 2] {
            fs::create_dir_all(generation(n)).unwrap();
        }
        fs::write(generation(1).join("ckpt_sh_1.dmtcp"), "image").unwrap();
        fs::write(generation(1).join("ckpt_sleep_2.dmtcp"), "image").unwrap();
        // The child that wrote sleep_2 has exited, and a new one is still saving.
        fs::write(generation(2).join("ckpt_sh_1.dmtcp"), "image").unwrap();
        fs::write(generation(2).join("ckpt_sleep_3.dmtcp.temp"), "image").unwrap();
        // The job can plant anything here.
        symlink(generation(1), dir.join("generation-9")).unwrap();
        File::create(dir.join("generation-8")).unwrap();
        assert_eq!(
            restore_point(&dir, None).unwrap(),
            [
                generation(1).join("ckpt_sh_1.dmtcp"),
                generation(1).join("ckpt_sleep_2.dmtcp")
            ]
        );
        assert_eq!(
            partial_images(&dir).unwrap(),
            [generation(2).join("ckpt_sleep_3.dmtcp.temp")]
        );
        retire(&dir, None).unwrap();
        assert!(generation(1).exists());
        fs::rename(
            generation(2).join("ckpt_sleep_3.dmtcp.temp"),
            generation(2).join("ckpt_sleep_3.dmtcp"),
        )
        .unwrap();
        let images = restore_point(&dir, None).unwrap();
        assert_eq!(
            images,
            [
                generation(2).join("ckpt_sh_1.dmtcp"),
                generation(2).join("ckpt_sleep_3.dmtcp")
            ]
        );
        retire(&dir, None).unwrap();
        // The checkpoint before the newest remains to fall back on.
        assert!(generation(1).exists());
        fs::create_dir(generation(3)).unwrap();
        fs::write(generation(3).join("ckpt_sh_1.dmtcp"), "image").unwrap();
        retire(&dir, None).unwrap();
        assert!(!generation(1).exists() && generation(2).exists());
        fs::remove_dir_all(generation(3)).unwrap();
        assert!(!several_processes(&dir));
        // A restore discards a newer partial checkpoint and stray records.
        fs::create_dir(generation(10)).unwrap();
        fs::write(generation(10).join("ckpt_sh_1.dmtcp.temp"), "image").unwrap();
        File::create(dir.join("clock.1.new")).unwrap();
        File::create(dir.join("clock")).unwrap();
        tidy(&dir, &images[0]).unwrap();
        assert!(!generation(10).exists());
        assert!(!dir.join("clock.1.new").exists());
        assert!(dir.join("clock").exists());
        assert_eq!(restore_point(&dir, None).unwrap(), images);
        assert!(dir.join("generation-9").is_symlink() && generation(1).symlink_metadata().is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    fn gzipped(path: &Path, text: &str) {
        let mut gzip = Command::new("gzip")
            .arg("-cn")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        gzip.stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        fs::write(path, gzip.wait_with_output().unwrap().stdout).unwrap();
    }

    // Change one byte in the middle of the file at PATH.
    fn damage(path: &Path) {
        let mut data = fs::read(path).unwrap();
        let middle = data.len() / 2;
        data[middle] ^= 0xff;
        fs::write(path, data).unwrap();
    }

    #[test]
    fn a_damaged_checkpoint_falls_back_to_the_one_before() {
        let dir = std::env::temp_dir().join(format!("compute-damaged-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let generation = |n: u32| dir.join(format!("generation-{n}"));
        let image = |n: u32| generation(n).join("ckpt_python3_1.dmtcp");
        for n in [4, 5] {
            fs::create_dir_all(generation(n)).unwrap();
            gzipped(&image(n), &format!("checkpoint {n} ").repeat(1000));
        }
        assert!(intact(&[image(4), image(5)]).unwrap().is_ok());
        assert_eq!(restore_point(&dir, None).unwrap(), [image(5)]);
        damage(&image(5));
        assert!(intact(&[image(5)]).unwrap().is_err());
        assert_eq!(restore_point(&dir, None).unwrap(), [image(4)]);
        // The restore removes the damaged checkpoint, which it replaces next.
        tidy(&dir, &image(4)).unwrap();
        assert!(!generation(5).exists() && generation(4).exists());
        damage(&image(4));
        assert!(restore_point(&dir, None).is_err());
        // Uncompressed images go unchecked.
        fs::write(image(4), "plain").unwrap();
        assert_eq!(restore_point(&dir, None).unwrap(), [image(4)]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_damaged_pair_falls_back_to_the_pair_before() {
        let dir = std::env::temp_dir().join(format!("compute-pair-damage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        let image = dir.join("ckpt_python3_1.dmtcp");
        for text in ["first", "second", "third"] {
            fs::write(dir.join("work/out"), text).unwrap();
            fs::remove_file(&image).ok();
            gzipped(&image, &text.repeat(1000));
            Snapshots::save(&dir, &dir.join("work"), std::slice::from_ref(&image)).unwrap();
        }
        // Only the current pair and the one before remain.
        let current = fs::read_link(dir.join("current")).unwrap();
        let slots = ["a", "b", PREVIOUS].map(|slot| dir.join(slot).exists());
        assert_eq!(slots.iter().filter(|&&kept| kept).count(), 2);
        assert!(dir.join(PREVIOUS).exists());
        let snapshots = Snapshots::open(&dir, dir.join("work")).unwrap();
        damage(&dir.join("current/ckpt_python3_1.dmtcp"));
        fs::write(dir.join("work/out"), "later").unwrap();
        let images = snapshots.restore(None).unwrap();
        assert_eq!(images, [dir.join("current/ckpt_python3_1.dmtcp")]);
        assert_eq!(fs::read_to_string(dir.join("work/out")).unwrap(), "second");
        assert_ne!(fs::read_link(dir.join("current")).unwrap(), current);
        assert!(!dir.join(PREVIOUS).exists() && !dir.join(&current).exists());
        // Without an intact pair, the restore fails.
        damage(&dir.join("current/ckpt_python3_1.dmtcp"));
        assert!(snapshots.restore(None).is_err());
        drop(snapshots);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_restore_that_never_ran_rejects_its_checkpoint() {
        let dir = std::env::temp_dir().join(format!("compute-reject-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let images = |n: u32| {
            ["ckpt_python3_1.dmtcp", "ckpt_sh_2.dmtcp"]
                .map(|name| dir.join(format!("generation-{n}")).join(name))
        };
        for n in [4, 5] {
            fs::create_dir_all(dir.join(format!("generation-{n}"))).unwrap();
            for image in images(n) {
                gzipped(&image, "image");
            }
        }
        // A job from before hooks reported restores takes the blame.
        await_reports(&dir).unwrap();
        judge(&dir, &images(5), exit(1)).unwrap();
        assert!(!rejected(&dir));
        expect_reports(&dir).unwrap();
        // As does one whose processes all came back.
        fs::write(dir.join(RESUMED), "11").unwrap();
        judge(&dir, &images(5), exit(1)).unwrap();
        assert!(!rejected(&dir));
        // And DMTCP has not tried if it could not even run.
        await_reports(&dir).unwrap();
        judge(&dir, &images(5), exit(127)).unwrap();
        assert!(!rejected(&dir));
        assert!(!worth_another_try(&dir));
        // A checkpoint gets a second try, unless the job came back in between.
        let fail = |n| {
            begin_attempt(&dir).unwrap();
            assert!(!worth_another_try(&dir));
            fs::write(dir.join(RESUMED), "1").unwrap();
            judge(&dir, &images(n), exit(1)).unwrap();
            (worth_another_try(&dir), rejected(&dir))
        };
        assert_eq!(fail(5), (true, false));
        begin_attempt(&dir).unwrap();
        restored(&dir);
        assert_eq!(fail(5), (true, false));
        // An attempt that never got as far as DMTCP does not count.
        begin_attempt(&dir).unwrap();
        assert_eq!(fail(5), (false, true));
        let name = take_rejected(&dir).unwrap();
        assert_eq!(name.as_deref(), Some("generation-5"));
        // The drain does not see it again, but the next attempt does.
        assert!(!rejected(&dir));
        assert_eq!(take_rejected(&dir).unwrap(), name);
        assert_eq!(restore_point(&dir, name.as_deref()).unwrap(), images(4));
        tidy(&dir, &images(4)[0]).unwrap();
        // Nothing older remains to try after the last one.
        forget_rejected(&dir).unwrap();
        assert_eq!(fail(4), (true, false));
        assert_eq!(fail(4), (false, false));
        assert!(restore_point(&dir, Some("generation-4")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_restore_lasts_until_every_process_reports() {
        let dir = std::env::temp_dir().join(format!("compute-restoring-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let images = ["ckpt_python3_1.dmtcp", "ckpt_sh_2.dmtcp"].map(PathBuf::from);
        // A hook from before restores were reported cannot end one.
        await_reports(&dir).unwrap();
        assert!(!restoring(&dir) && Restore::follow(&dir, &images).is_none());
        expect_reports(&dir).unwrap();
        fs::write(dir.join(RESUMED), "11").unwrap();
        await_reports(&dir).unwrap();
        assert!(restoring(&dir) && nothing_restored(&dir));
        let mut command = Command::new("sh");
        // The first restore ends after one report, and the second goes on.
        command.args(["-c", "printf 1 >> resumed; sleep 0.3"]);
        run(&dir, None, Some(&images), command.current_dir(&dir)).unwrap();
        // One process is back and can have work to lose, as can any whose
        // report is missing.
        assert!(restoring(&dir) && !nothing_restored(&dir));
        fs::rename(dir.join(RESUMED), dir.join("aside")).unwrap();
        assert!(restoring(&dir) && !nothing_restored(&dir));
        fs::rename(dir.join("aside"), dir.join(RESUMED)).unwrap();
        run(&dir, None, Some(&images), &mut command).unwrap();
        assert!(!restoring(&dir));
        // Without a report that a process could not make, the job counts as
        // back, and a failure after that as its own.
        await_reports(&dir).unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "rm resumed; sleep 0.3"]);
        run(&dir, None, Some(&images), command.current_dir(&dir)).unwrap();
        assert!(!restoring(&dir));
        judge(&dir, &images, exit(1)).unwrap();
        assert!(!rejected(&dir));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_rejected_pair_falls_back_to_the_pair_before() {
        let dir = std::env::temp_dir().join(format!("compute-pair-reject-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        let image = dir.join("ckpt_python3_1.dmtcp");
        for text in ["first", "second"] {
            fs::write(dir.join("work/out"), text).unwrap();
            fs::remove_file(&image).ok();
            gzipped(&image, text);
            Snapshots::save(&dir, &dir.join("work"), std::slice::from_ref(&image)).unwrap();
        }
        let snapshots = Snapshots::open(&dir, dir.join("work")).unwrap();
        for text in ["second", "first"] {
            let name = take_rejected(&dir).unwrap();
            let images = snapshots.restore(name.as_deref()).unwrap();
            assert_eq!(fs::read_to_string(dir.join("work/out")).unwrap(), text);
            fail_twice(&dir, &images);
        }
        // The pair before was the last one to try.
        assert!(!rejected(&dir));
        drop(snapshots);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stop_while_a_pair_is_published_keeps_the_one_before() {
        let dir = std::env::temp_dir().join(format!("compute-pair-stop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        let image = dir.join("ckpt_python3_1.dmtcp");
        for text in ["first", "second", "third"] {
            fs::write(dir.join("work/out"), text).unwrap();
            fs::remove_file(&image).ok();
            gzipped(&image, text);
            Snapshots::save(&dir, &dir.join("work"), std::slice::from_ref(&image)).unwrap();
        }
        // The supervisor had made the third pair current, and no more.
        let current = fs::read_link(dir.join("current")).unwrap();
        let free = dir.join(if current == Path::new("a") { "b" } else { "a" });
        fs::rename(dir.join(PREVIOUS), &free).unwrap();
        let snapshots = Snapshots::open(&dir, dir.join("work")).unwrap();
        snapshots.restore(None).unwrap();
        assert_eq!(fs::read_to_string(dir.join("work/out")).unwrap(), "third");
        assert!(dir.join(PREVIOUS).exists() && !free.exists());
        // A pair that was still being saved never replaces it.
        fs::create_dir_all(free.join("work")).unwrap();
        gzipped(&free.join("ckpt_python3_1.dmtcp"), "partial");
        snapshots.restore(current.to_str()).unwrap();
        assert_eq!(fs::read_to_string(dir.join("work/out")).unwrap(), "second");
        drop(snapshots);
        fs::remove_dir_all(dir).unwrap();
    }

    // Removal can stop after any file, and what is left could pass for a whole
    // checkpoint of fewer processes.
    #[test]
    fn a_checkpoint_goes_only_under_a_name_that_no_restore_looks_for() {
        let dir = std::env::temp_dir().join(format!("compute-removal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        let image = |n: u32| dir.join(format!("generation-{n}/ckpt_python3_1.dmtcp"));
        let write = |n: u32| {
            fs::create_dir_all(image(n).parent().unwrap()).unwrap();
            fs::write(image(n), "image").unwrap();
        };
        let mut gone = Vec::new();
        let mut watch = |path: &Path| gone.push((path.to_owned(), File::open(path).unwrap()));
        // A newer generation, and one that another process never finished.
        for n in [1, 2, 3] {
            write(n);
        }
        let partial = image(1).with_file_name("ckpt_sh_2.dmtcp.temp");
        fs::write(partial, "image").unwrap();
        for n in [1, 3] {
            watch(image(n).parent().unwrap());
        }
        // An earlier removal was interrupted.
        fs::create_dir(dir.join(RETIRED)).unwrap();
        tidy(&dir, &image(2)).unwrap();
        assert!(!dir.join(RETIRED).exists());
        let save = || Snapshots::save(&dir, &dir.join("work"), &[image(2)]);
        for _ in 0..3 {
            save().unwrap();
        }
        // A pair that has yet to become the previous one, when the next is saved.
        let free = || dir.join(free_slot(&fs::read_link(dir.join("current")).unwrap()));
        fs::rename(dir.join(PREVIOUS), free()).unwrap();
        watch(&free());
        save().unwrap();
        // The same when another takes its place.
        fs::create_dir(free()).unwrap();
        watch(&free());
        point_to(&dir, &dir.join(PREVIOUS)).unwrap();
        save().unwrap();
        // One that could not be restored.
        let slot = fs::read_link(dir.join("current")).unwrap();
        watch(&dir.join(&slot));
        let snapshots = Snapshots::open(&dir, dir.join("work")).unwrap();
        snapshots.choose(slot.to_str()).unwrap();
        let names: Vec<_> = gone
            .iter()
            .map(|(path, dir)| (path, last_name(dir)))
            .collect();
        drop(snapshots);
        fs::remove_dir_all(&dir).unwrap();
        for (path, name) in names {
            assert_eq!(name, RETIRED, "{}", path.display());
        }
    }

    // The numbers of the checkpoints kept in DIR, then of those set aside.
    fn numbers(dir: &Path) -> (Vec<u64>, Vec<u64>) {
        let (aside, kept): (Vec<_>, Vec<_>) =
            rollback::kept(dir).into_iter().partition(|c| c.aside);
        let numbers = |list: Vec<rollback::Checkpoint>| list.iter().map(|c| c.number).collect();
        (numbers(kept), numbers(aside))
    }

    #[test]
    fn going_back_keeps_the_newer_generation_until_the_next() {
        let dir = std::env::temp_dir().join(format!("compute-back-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let image = |n: u32| dir.join(format!("generation-{n}/ckpt_python3_1.dmtcp"));
        let write = |n: u32, text: &str| {
            fs::create_dir_all(image(n).parent().unwrap()).unwrap();
            gzipped(&image(n), text);
        };
        write(4, "fourth");
        write(5, "fifth");
        assert!(!go_back(&dir, 3).unwrap() && !go_back(&dir, 6).unwrap());
        assert_eq!(numbers(&dir), (vec![4, 5], vec![]));
        // Repeating a request, as after a crash, changes nothing more.
        for _ in 0..2 {
            assert!(go_back(&dir, 4).unwrap());
            assert_eq!(numbers(&dir), (vec![4], vec![5]));
        }
        assert_eq!(restore_point(&dir, None).unwrap(), [image(4)]);
        tidy(&dir, &image(4)).unwrap();
        retire(&dir, Some(4)).unwrap();
        // The user can return to the newer one.
        assert!(go_back(&dir, 5).unwrap());
        assert_eq!(numbers(&dir), (vec![4, 5], vec![]));
        assert!(go_back(&dir, 4).unwrap());
        // So does a restore that cannot use the chosen one, for either reason.
        fail_twice(&dir, &[image(4)]);
        let name = take_rejected(&dir).unwrap();
        assert_eq!(name.as_deref(), Some("generation-4"));
        assert_eq!(restore_point(&dir, name.as_deref()).unwrap(), [image(5)],);
        // One that returns can have had the same name.
        assert!(take_rejected(&dir).unwrap().is_none());
        assert_eq!(numbers(&dir), (vec![5], vec![]));
        write(4, "fourth");
        assert!(go_back(&dir, 4).unwrap());
        damage(&image(4));
        assert_eq!(restore_point(&dir, None).unwrap(), [image(5)]);
        assert_eq!(numbers(&dir), (vec![5], vec![]));
        // The job's next checkpoint supersedes it. DMTCP counts on from the
        // generation that it restored.
        write(4, "fourth");
        assert!(go_back(&dir, 4).unwrap());
        fs::create_dir(dir.join("generation-5")).unwrap();
        fs::write(image(5).with_extension("dmtcp.temp"), "partial").unwrap();
        retire(&dir, Some(4)).unwrap();
        assert_eq!(numbers(&dir), (vec![4], vec![5]));
        fs::remove_dir_all(dir.join("generation-5")).unwrap();
        write(5, "another");
        rollback::settle(&dir).unwrap();
        retire(&dir, Some(4)).unwrap();
        assert_eq!(numbers(&dir), (vec![4, 5], vec![]));
        assert!(rollback::aside(&dir).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_crash_while_a_restore_returns_to_a_newer_generation_keeps_it() {
        let dir = std::env::temp_dir().join(format!("compute-back-crash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let image = |n: u32| dir.join(format!("generation-{n}/ckpt_python3_1.dmtcp"));
        for n in [4, 5] {
            fs::create_dir_all(image(n).parent().unwrap()).unwrap();
            gzipped(&image(n), &n.to_string());
        }
        assert!(go_back(&dir, 4).unwrap());
        damage(&image(4));
        // Stopped once the newer one is back, before the damaged one is gone.
        let (number, aside) = rollback::aside(&dir).unwrap().remove(0);
        reinstate(&dir, number, &aside).unwrap();
        assert_eq!(restore_point(&dir, None).unwrap(), [image(5)]);
        // Even without any generation left, the one set aside counts.
        rollback::set_aside(&dir, 5, image(5).parent().unwrap()).unwrap();
        fs::remove_dir_all(image(4).parent().unwrap()).unwrap();
        assert_eq!(restore_point(&dir, None).unwrap(), [image(5)]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_restore_starts_over_only_to_change_the_clocks() {
        let dir = std::env::temp_dir().join(format!("compute-clocks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        fs::write(dir.join("paired"), "").unwrap();
        let clock = |path: &Path| fs::read_to_string(path.join(crate::clock::RECORD)).ok();
        for n in [1, 2] {
            let image = dir.join(format!("generation-{n}/ckpt_python3_1.dmtcp"));
            fs::create_dir_all(image.parent().unwrap()).unwrap();
            fs::write(&image, "image").unwrap();
            // The hook records the clocks before it writes the image.
            fs::write(dir.join(crate::clock::RECORD), format!("clocks {n}")).unwrap();
            Snapshots::save(&dir, &dir.join("work"), &[image]).unwrap();
        }
        let first = || first_choice(&dir).unwrap().unwrap();
        assert_eq!(clock(&first()).as_deref(), Some("clocks 2"));
        assert!(!change_clocks(&dir, &first()).unwrap() && !again(&dir));
        for (number, clocks) in [(1, "clocks 1"), (2, "clocks 2")] {
            assert!(go_back(&dir, number).unwrap());
            assert!(change_clocks(&dir, &first()).unwrap() && again(&dir));
            assert_eq!(clock(&dir).as_deref(), Some(clocks));
            begin_attempt(&dir).unwrap();
            assert!(!change_clocks(&dir, &first()).unwrap() && !again(&dir));
        }
        // One without a record keeps the clocks that the job has. Before a
        // restore, the last one takes them over.
        fs::remove_file(first().join(crate::clock::RECORD)).unwrap();
        assert!(!change_clocks(&dir, &first()).unwrap());
        rollback::settle(&dir).unwrap();
        assert_eq!(clock(&first()).as_deref(), Some("clocks 2"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn going_back_to_a_pair_takes_its_files_along() {
        let dir = std::env::temp_dir().join(format!("compute-pair-back-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        fs::write(dir.join("paired"), "").unwrap();
        let save = |n: u32| {
            let image = dir.join(format!("generation-{n}/ckpt_python3_1.dmtcp"));
            fs::create_dir_all(image.parent().unwrap()).unwrap();
            fs::remove_file(&image).ok();
            gzipped(&image, &n.to_string());
            fs::write(dir.join("work/out"), n.to_string()).unwrap();
            Snapshots::save(&dir, &dir.join("work"), &[image]).unwrap();
        };
        let snapshots = Snapshots::open(&dir, dir.join("work")).unwrap();
        let restored = |rejected: Option<&str>| {
            fs::write(dir.join("work/out"), "later").unwrap();
            snapshots.restore(rejected).unwrap();
            fs::read_to_string(dir.join("work/out")).unwrap()
        };
        assert!(!go_back(&dir, 1).unwrap());
        for n in [1, 2, 3] {
            save(n);
        }
        assert_eq!(numbers(&dir), (vec![2, 3], vec![]));
        assert!(!go_back(&dir, 1).unwrap());
        for _ in 0..2 {
            assert!(go_back(&dir, 2).unwrap());
            assert_eq!(numbers(&dir), (vec![2], vec![3]));
            assert_eq!(restored(None), "2");
        }
        // And on again, also from where a crash left the move half done.
        assert!(go_back(&dir, 3).unwrap());
        assert_eq!(numbers(&dir), (vec![2, 3], vec![]));
        assert_eq!(restored(None), "3");
        let current = fs::read_link(dir.join("current")).unwrap();
        let free = free_slot(&current);
        fs::rename(dir.join(PREVIOUS), dir.join(free)).unwrap();
        crate::queue::repoint(&dir, "current", Path::new(free)).unwrap();
        assert!(go_back(&dir, 2).unwrap());
        assert_eq!(numbers(&dir), (vec![2], vec![3]));
        assert_eq!(restored(None), "2");
        // A chosen pair that cannot be restored makes way for the newer one.
        fail_twice(&dir, &[dir.join("current/ckpt_python3_1.dmtcp")]);
        let name = take_rejected(&dir).unwrap();
        assert!(name.is_some());
        assert_eq!(restored(name.as_deref()), "3");
        assert!(take_rejected(&dir).unwrap().is_none());
        assert_eq!(numbers(&dir), (vec![3], vec![]));
        // The next pair supersedes one that was set aside.
        save(4);
        assert!(go_back(&dir, 3).unwrap());
        assert_eq!(numbers(&dir), (vec![3], vec![4]));
        save(4);
        // DMTCP uses the generation again, but its number is new.
        assert_eq!(numbers(&dir), (vec![3, 5], vec![]));
        assert_eq!(restored(None), "4");
        // Pairs from before they had numbers get them on the way.
        for slot in ["current", PREVIOUS] {
            fs::remove_file(dir.join(slot).join(NUMBER)).unwrap();
        }
        fs::remove_file(dir.join("highest")).unwrap();
        assert_eq!(numbers(&dir), (vec![1, 2], vec![]));
        assert!(go_back(&dir, 1).unwrap());
        assert_eq!(numbers(&dir), (vec![1], vec![2]));
        assert_eq!(restored(None), "3");
        drop(snapshots);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pairs_hold_every_process_once_per_checkpoint() {
        let dir = std::env::temp_dir().join(format!("compute-pairs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let generation = dir.join("generation-3");
        fs::create_dir_all(&generation).unwrap();
        fs::create_dir(dir.join("work")).unwrap();
        fs::write(dir.join("work/out"), "3").unwrap();
        fs::write(generation.join("ckpt_sh_1.dmtcp"), "image").unwrap();
        fs::write(generation.join("ckpt_python3_2.dmtcp.temp"), "image").unwrap();
        let snapshots = Snapshots::open(&dir, dir.join("work")).unwrap();
        // The first process to ask waits until the other has renamed its image.
        assert_eq!(snapshots.pair(), None);
        assert!(!dir.join("current").exists());
        fs::rename(
            generation.join("ckpt_python3_2.dmtcp.temp"),
            generation.join("ckpt_python3_2.dmtcp"),
        )
        .unwrap();
        assert_eq!(snapshots.pair(), Some(true));
        let slot = fs::read_link(dir.join("current")).unwrap();
        // The second process asks about the same checkpoint.
        fs::write(dir.join("work/out"), "changed").unwrap();
        assert_eq!(snapshots.pair(), Some(true));
        assert_eq!(fs::read_link(dir.join("current")).unwrap(), slot);
        let images = snapshots.restore(None).unwrap();
        assert_eq!(
            images,
            [
                dir.join("current/ckpt_python3_2.dmtcp"),
                dir.join("current/ckpt_sh_1.dmtcp")
            ]
        );
        assert_eq!(fs::read_to_string(dir.join("work/out")).unwrap(), "3");
        drop(snapshots);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_checkpoint_keeps_a_working_tree_of_any_depth() {
        let dir = std::env::temp_dir().join(format!("compute-depth-{}", std::process::id()));
        let _ = crate::btrfs::remove(&dir);
        // More levels than most processes may have open files.
        let bottom = Path::new(&"d/".repeat(1500)).join("data");
        let work = dir.join("work");
        fs::create_dir_all(work.join(&bottom).parent().unwrap()).unwrap();
        fs::write(work.join(&bottom), "kept").unwrap();
        save_work(&work, &dir.join("saved")).unwrap();
        let saved = fs::read_to_string(dir.join("saved").join(&bottom)).unwrap();
        crate::btrfs::remove(&dir).unwrap();
        assert_eq!(saved, "kept");
    }

    #[test]
    fn a_copy_of_a_deleted_file_without_its_image_is_partial() {
        let dir = std::env::temp_dir().join(format!("compute-copied-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let saved = |n: u32| dir.join(format!("generation-{n}/ckpt_sh_1_files"));
        for n in 1..=3 {
            fs::create_dir_all(saved(n)).unwrap();
            fs::write(saved(n).join("file"), "contents").unwrap();
        }
        // The last restore put back the second, whose image is in the pair.
        fs::write(dir.join("generation-1/ckpt_sh_1.dmtcp"), "image").unwrap();
        fs::create_dir_all(dir.join("a/deleted/generation-2")).unwrap();
        symlink("a", dir.join("current")).unwrap();
        assert_eq!(partial_images(&dir).unwrap(), [saved(3).join("file")]);
        fs::write(dir.join("generation-3/ckpt_sh_1.dmtcp"), "image").unwrap();
        assert!(partial_images(&dir).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pair_shows_that_the_disk_is_at_work_until_it_is_durable() {
        let dir = std::env::temp_dir().join(format!("compute-syncing-{}", std::process::id()));
        let _ = crate::btrfs::remove(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        assert!(!syncing(&dir));
        fs::create_dir(dir.join("a")).unwrap();
        assert!(!syncing(&dir));
        let saved = save_work(&dir.join("work"), &dir.join("a/work")).unwrap();
        assert!(syncing(&dir));
        drop(saved);
        // A program that another test starts may still be inheriting it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while syncing(&dir) {
            assert!(Instant::now() < deadline);
        }
        crate::btrfs::remove(&dir).unwrap();
    }

    #[test]
    fn only_the_job_itself_can_ask_for_a_pair() {
        use std::io::Read;
        let dir = std::env::temp_dir().join(format!("compute-asked-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let snapshots = Snapshots::open(&dir, dir.join("work")).unwrap();
        let connect = || UnixStream::connect(dir.join("snapshot.sock")).unwrap();
        let mut job = Command::new("sleep").arg("60").spawn().unwrap();
        // This process is not below that job, but below itself.
        let mut stranger = connect();
        let strangers = snapshots.asked(job.id()).unwrap().len();
        let answer = stranger.read(&mut [0]);
        let hooks = [connect(), connect()];
        let asked = snapshots.asked(std::process::id()).unwrap().len();
        job.kill().unwrap();
        job.wait().unwrap();
        drop((hooks, snapshots));
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(strangers, 0);
        // It learns at once that nobody will answer.
        assert_eq!(answer.unwrap(), 0);
        assert_eq!(asked, 2);
    }

    #[test]
    fn a_second_process_image_is_recorded_for_good() {
        let dir = std::env::temp_dir().join(format!("compute-images-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        assert!(!several_processes(&dir));
        fs::write(dir.join("ckpt_python3_1.dmtcp"), "image").unwrap();
        // DMTCP renames an image from .temp once it is complete.
        fs::write(dir.join("ckpt_sleep_2.dmtcp.temp"), "image").unwrap();
        assert!(!several_processes(&dir));
        assert!(single_image(&dir).is_ok());
        assert_eq!(
            partial_images(&dir).unwrap(),
            [dir.join("ckpt_sleep_2.dmtcp.temp")]
        );
        fs::rename(
            dir.join("ckpt_sleep_2.dmtcp.temp"),
            dir.join("ckpt_sleep_2.dmtcp"),
        )
        .unwrap();
        assert!(partial_images(&dir).unwrap().is_empty());
        assert!(several_processes(&dir));
        assert!(dir.join(MULTIPROCESS).exists());
        assert!(single_image(&dir).is_err());
        // The child's image is stale once it exits, but compute cannot tell.
        fs::remove_file(dir.join("ckpt_sleep_2.dmtcp")).unwrap();
        assert!(several_processes(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }
}
