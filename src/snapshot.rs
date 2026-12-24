use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

// Persist file data and directory entries before publishing the slot.
fn sync_tree(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            File::open(entry.path())?.sync_all()?;
        }
    }
    File::open(path)?.sync_all()
}

fn clone_tree(source: &Path, target: &Path, readonly: bool) -> io::Result<()> {
    if target.try_exists()? {
        crate::btrfs::remove(target)?;
    }
    if crate::btrfs::native(source)? {
        return crate::btrfs::snapshot(source, target, readonly);
    }
    crate::btrfs::copy_tree(source, target)
}

pub fn save_work(source: &Path, target: &Path) -> io::Result<()> {
    clone_tree(source, target, true)?;
    sync_tree(target)
}

pub fn restore_work(dir: &Path, work: &Path) -> io::Result<()> {
    let current = dir.join("current");
    let restored = dir.join("restored");
    clone_tree(&current.join("work"), &restored, false)?;
    let previous = dir.join("interrupted");
    if work.try_exists()? {
        if previous.try_exists()? {
            crate::btrfs::remove(&previous)?;
        }
        fs::rename(work, previous)?;
    }
    fs::rename(restored, work)?;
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
/// A checkpoint on its way out. Removal can be interrupted, so it happens
/// only under this name.
const RETIRED: &str = ".retired";

// DMTCP writes one image per process and renames each from a .temp file when complete.
fn images(dir: &Path) -> io::Result<Vec<PathBuf>> {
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

/// Check that IMAGES are whole. DMTCP compresses images with gzip, whose
/// trailer holds a checksum and the length of the data, so a damaged or
/// truncated image fails the test. Uncompressed images go unchecked.
pub fn intact(images: &[PathBuf]) -> Result<(), String> {
    use std::io::Read;
    for image in images {
        let name = image.file_name().unwrap_or_default().to_string_lossy();
        let mut magic = [0; 2];
        let opened = crate::queue::open_job_file(image, fs::OpenOptions::new().read(true));
        if let Err(err) = opened.and_then(|mut file| file.read_exact(&mut magic)) {
            return Err(format!("{name}: {err}"));
        }
        if magic != [0x1f, 0x8b] {
            continue;
        }
        let tested = Command::new("gzip")
            .args(["-t", "--"])
            .arg(image)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|err| format!("cannot test {name}: {err}"))?;
        if !tested.status.success() {
            let why = String::from_utf8_lossy(&tested.stderr);
            return Err(format!("{name}: {}", why.trim()));
        }
    }
    Ok(())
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

/// The images to restore the DMTCP job in DIR from: those of the newest
/// complete checkpoint that is intact, falling back to the one kept before
/// it. Older hooks wrote every image into DIR itself, where an exited
/// child's image looks like a live one, so only a single image counts there.
pub fn restore_point(dir: &Path) -> io::Result<Vec<PathBuf>> {
    if !generational(dir)? {
        return Ok(vec![single_image(dir)?]);
    }
    let mut damaged = None;
    for (number, generation) in generations(dir)?.into_iter().rev() {
        if !complete(&generation)? {
            continue;
        }
        let images = images(&generation)?;
        match intact(&images) {
            Ok(()) => {
                if let Some(why) = damaged {
                    eprintln!(
                        "compute: a newer checkpoint is damaged ({why}), \
                         so the job resumes from generation {number}"
                    );
                }
                return Ok(images);
            }
            Err(why) => {
                eprintln!("compute: checkpoint generation {number} is damaged: {why}");
                damaged.get_or_insert(why);
            }
        }
    }
    Err(io::Error::other(match damaged {
        Some(why) => format!("no intact checkpoint ({why})"),
        None => "no complete checkpoint".into(),
    }))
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
            crate::btrfs::remove(&generation)?;
        }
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

// The job can replace a directory here with a symlink or a FIFO.
fn sync_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::queue::O_NOFOLLOW | crate::queue::O_NONBLOCK)
        .open(path)?;
    if !dir.metadata()?.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    dir.sync_all()
}

/// Make IMAGES and their directory entries durable, up to the job's
/// directory DIR.
pub fn sync_images(dir: &Path, images: &[PathBuf]) -> io::Result<()> {
    for image in images {
        crate::queue::open_job_file(image, fs::OpenOptions::new().read(true))?.sync_all()?;
    }
    if let Some(parent) = images.first().and_then(|image| image.parent())
        && parent != dir
    {
        sync_dir(parent)?;
    }
    sync_dir(dir)
}

/// Record the host in the newest complete generation in DIR, unless it was
/// RECORDED already.
fn record_host(dir: &Path, recorded: &mut Option<u32>) -> io::Result<()> {
    for (number, generation) in generations(dir)?.into_iter().rev() {
        if Some(number) == *recorded {
            return Ok(());
        }
        if complete(&generation)? {
            if !generation.join(crate::compat::RECORD).exists() {
                crate::compat::record(&generation)?;
            }
            *recorded = Some(number);
            return Ok(());
        }
    }
    Ok(())
}

/// Once a newer checkpoint is complete, make it durable and remove the
/// generations before it, including any images of exited processes, but
/// keep the last complete one to fall back on if the newest is damaged.
fn retire(dir: &Path) -> io::Result<()> {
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
    if stale.is_empty() {
        return Ok(());
    }
    sync_images(dir, &images(&generations[newest].1)?)?;
    // A partly removed generation could look complete with fewer processes.
    let retired = dir.join(RETIRED);
    for old in stale {
        if retired.try_exists()? {
            crate::btrfs::remove(&retired)?;
        }
        fs::rename(old, &retired)?;
        crate::btrfs::remove(&retired)?;
    }
    Ok(())
}

pub fn single_image(dir: &Path) -> io::Result<PathBuf> {
    let mut images = images(dir)?;
    match images.len() {
        1 => Ok(images.remove(0)),
        0 => Err(io::Error::other("no checkpoint image")),
        n => Err(io::Error::other(format!(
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
/// never completed. DMTCP ends a job whose image it cannot finish writing,
/// for example on a full disk.
pub fn partial_images(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut partial = temporary(dir)?;
    for (_, generation) in generations(dir)? {
        partial.extend(temporary(&generation)?);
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

    /// Pair the newest checkpoint with a copy of the working tree, and say
    /// whether the hook may continue, or None while another process of the
    /// job is still renaming its image. Every process asks while all of them
    /// are stopped, so the first answer about a generation holds for all.
    fn pair(&self) -> Option<bool> {
        let report = |result: io::Result<()>| match result {
            Ok(()) => true,
            Err(error) => {
                eprintln!("compute: could not save snapshot: {error}");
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
        let current = dir.join("current");
        let next = if current.read_link().ok().as_deref() == Some(Path::new("a")) {
            "b"
        } else {
            "a"
        };
        let slot = dir.join(next);
        if slot.try_exists()? {
            crate::btrfs::remove(&slot)?;
        }
        fs::create_dir(&slot)?;
        for image in images {
            let name = image.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            fs::hard_link(image, slot.join(name))?;
        }
        if let Err(err) = crate::compat::record(&slot) {
            eprintln!("compute: cannot record where the checkpoint was written: {err}");
        }
        if let Err(err) = clone_tree(work, &slot.join("work"), true).and_then(|_| sync_tree(&slot))
        {
            let _ = crate::btrfs::remove(&slot);
            return Err(err);
        }
        let link = dir.join("next");
        if link.is_symlink() {
            fs::remove_file(&link)?;
        }
        symlink(next, &link)?;
        fs::rename(link, current)?;
        File::open(dir)?.sync_all()?;
        // Keep the pair before as the one to fall back on, once the pointer
        // is durable, and retire the one before that.
        let old = dir.join(if next == "a" { "b" } else { "a" });
        if old.exists()
            && let Err(err) = Self::keep_previous(dir, &old)
        {
            eprintln!("compute: could not retire old checkpoint: {err}");
        }
        Ok(())
    }

    // The drain may kill the supervisor at any point once the new pair is
    // current, so rename before removing, and a kept pair is never partial.
    fn keep_previous(dir: &Path, old: &Path) -> io::Result<()> {
        let previous = dir.join(PREVIOUS);
        let retired = dir.join(RETIRED);
        if retired.try_exists()? {
            crate::btrfs::remove(&retired)?;
        }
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

    /// Put back the working tree of the current pair, and return its images.
    /// If they are damaged, fall back to the pair before.
    pub fn restore(&self) -> io::Result<Vec<PathBuf>> {
        let current = self.dir.join("current");
        let newest = images(&current)?;
        if newest.is_empty() {
            return Err(io::Error::other("no checkpoint image"));
        }
        if let Err(why) = intact(&newest) {
            let previous = self.dir.join(PREVIOUS);
            let older = if previous.is_dir() {
                images(&previous)?
            } else {
                Vec::new()
            };
            if older.is_empty() || intact(&older).is_err() {
                return Err(io::Error::other(format!("no intact checkpoint ({why})")));
            }
            eprintln!(
                "compute: the newest checkpoint is damaged ({why}), \
                 so the job resumes from the one before it"
            );
            // Name the previous pair as the free slot and point to it.
            let damaged = current.read_link()?;
            let free = if damaged == Path::new("a") { "b" } else { "a" };
            let slot = self.dir.join(free);
            if slot.try_exists()? {
                crate::btrfs::remove(&slot)?;
            }
            fs::rename(&previous, &slot)?;
            let link = self.dir.join("next");
            if link.is_symlink() {
                fs::remove_file(&link)?;
            }
            symlink(free, &link)?;
            fs::rename(link, &current)?;
            File::open(&self.dir)?.sync_all()?;
            crate::btrfs::remove(&self.dir.join(damaged))?;
        }
        restore_work(&self.dir, &self.work)?;
        images(&current)
    }
}

/// Run a DMTCP job until it exits, serving SNAPSHOTS for a paired job,
/// retiring superseded checkpoints and watching DIR for a checkpoint that
/// compute could not restore.
pub fn run(
    dir: &Path,
    snapshots: Option<&Snapshots>,
    command: &mut Command,
) -> io::Result<ExitStatus> {
    let mut child = command.spawn()?;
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
        // Like DMTCP with a single process, end the job, and the drain
        // resumes it from its last complete checkpoint.
        if broken(dir, &mut partial)? {
            eprintln!("compute: a process of the job ended while writing its checkpoint image");
            crate::supervise::signal_all(crate::supervise::SIGKILL)?;
            return child.wait();
        }
        several = several || several_processes(dir);
        if let Some(snapshots) = snapshots {
            loop {
                match snapshots.listener.accept() {
                    Ok((stream, _)) => asking.push(stream),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(err);
                    }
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
        if retiring && let Err(error) = retire(dir) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
            restore_point(&dir).unwrap(),
            [
                generation(1).join("ckpt_sh_1.dmtcp"),
                generation(1).join("ckpt_sleep_2.dmtcp")
            ]
        );
        assert_eq!(
            partial_images(&dir).unwrap(),
            [generation(2).join("ckpt_sleep_3.dmtcp.temp")]
        );
        retire(&dir).unwrap();
        assert!(generation(1).exists());
        fs::rename(
            generation(2).join("ckpt_sleep_3.dmtcp.temp"),
            generation(2).join("ckpt_sleep_3.dmtcp"),
        )
        .unwrap();
        let images = restore_point(&dir).unwrap();
        assert_eq!(
            images,
            [
                generation(2).join("ckpt_sh_1.dmtcp"),
                generation(2).join("ckpt_sleep_3.dmtcp")
            ]
        );
        retire(&dir).unwrap();
        // The checkpoint before the newest remains to fall back on.
        assert!(generation(1).exists());
        fs::create_dir(generation(3)).unwrap();
        fs::write(generation(3).join("ckpt_sh_1.dmtcp"), "image").unwrap();
        retire(&dir).unwrap();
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
        assert_eq!(restore_point(&dir).unwrap(), images);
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
        assert!(intact(&[image(4), image(5)]).is_ok());
        assert_eq!(restore_point(&dir).unwrap(), [image(5)]);
        damage(&image(5));
        assert!(intact(&[image(5)]).is_err());
        assert_eq!(restore_point(&dir).unwrap(), [image(4)]);
        // The restore removes the damaged checkpoint, which it replaces next.
        tidy(&dir, &image(4)).unwrap();
        assert!(!generation(5).exists() && generation(4).exists());
        damage(&image(4));
        assert!(restore_point(&dir).is_err());
        // Uncompressed images go unchecked.
        fs::write(image(4), "plain").unwrap();
        assert_eq!(restore_point(&dir).unwrap(), [image(4)]);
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
        let images = snapshots.restore().unwrap();
        assert_eq!(images, [dir.join("current/ckpt_python3_1.dmtcp")]);
        assert_eq!(fs::read_to_string(dir.join("work/out")).unwrap(), "second");
        assert_ne!(fs::read_link(dir.join("current")).unwrap(), current);
        assert!(!dir.join(PREVIOUS).exists() && !dir.join(&current).exists());
        // Without an intact pair, the restore fails.
        damage(&dir.join("current/ckpt_python3_1.dmtcp"));
        assert!(snapshots.restore().is_err());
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
        let images = snapshots.restore().unwrap();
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
