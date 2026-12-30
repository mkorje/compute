//! How much disk space a finished job's files took beyond its inputs.
//!
//! A checkpoint keeps a copy of the working tree that shares its blocks with
//! the tree itself. A file that the job has rewritten since takes its space
//! again in each copy, though one that only grew does not. File sizes cannot
//! tell the two apart, so this asks the filesystem where each file's data
//! lies, and counts what several files share once.
use crate::queue::open_job_file;
use std::{
    collections::HashSet,
    ffi::{c_int, c_ulong},
    fs::{self, File},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

const FS_IOC_FIEMAP: c_ulong = 0xc020_660b;
/// Give new data its place first.
const FIEMAP_FLAG_SYNC: u32 = 1;
const FIEMAP_EXTENT_LAST: u32 = 1;
/// The data has no place of its own, such as that of a small file which
/// Btrfs keeps with its metadata.
const NOWHERE: u32 = 0x2 | 0x4 | 0x200;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Extent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

/// How many extents to ask for at once.
const BATCH: usize = 128;

#[repr(C)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped: u32,
    count: u32,
    reserved: u32,
    extents: [Extent; BATCH],
}

/// Where the data of some files lies, as starts and ends on the disk.
#[derive(Default)]
struct Places(Vec<(u64, u64)>);

impl Places {
    fn total(&mut self) -> u64 {
        self.0.sort_unstable();
        let mut end = 0;
        let mut total = 0u64;
        for &(from, to) in &self.0 {
            total = total.saturating_add(to.saturating_sub(end.max(from)));
            end = end.max(to);
        }
        total
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// The job left it alone.
    Input,
    Own,
    /// A checkpoint kept it.
    Checkpoint,
}

/// How to look at files.
struct Look<'a> {
    /// Whether to give new data its place first, which writes it out.
    settle: bool,
    late: &'a dyn Fn() -> bool,
}

/// What the files seen so far take.
#[derive(Default)]
struct Data {
    /// The data of the inputs that the job left alone.
    inputs: Places,
    /// That and the data of all other files.
    all: Places,
    /// The size of data without a place, or whose place nobody tells.
    other: u64,
    /// The files with several links that were counted by their size, since
    /// those share its data too.
    sized: HashSet<(u64, u64)>,
}

impl Data {
    fn total(&mut self) -> u64 {
        let rest = self.all.total().saturating_sub(self.inputs.total());
        rest.saturating_add(self.other)
    }

    // Add the file at PATH.
    fn add(&mut self, path: &Path, meta: &fs::Metadata, kind: Kind, look: &Look) {
        let (input, checkpoint) = (kind == Kind::Input, kind == Kind::Checkpoint);
        // The job may have left files that nobody may read.
        let placed = open_job_file(path, File::options().read(true))
            .and_then(|file| places(&file, look.settle, look.late))
            .ok();
        match placed {
            Some((places, other)) => {
                if input {
                    self.inputs.0.extend(&places);
                }
                self.all.0.extend(places);
                // Data without a place is small, and nothing tells whether a
                // checkpoint shares it.
                if !input && !checkpoint {
                    self.other = self.other.saturating_add(other.min(meta.len()));
                }
            }
            None if !input => self.size(meta),
            None => {}
        }
    }

    // Add a file by its size, but not for each link to it, nor the holes in
    // it.
    fn size(&mut self, meta: &fs::Metadata) {
        if meta.nlink() < 2 || self.sized.insert((meta.dev(), meta.ino())) {
            let size = meta.len().min(meta.blocks() * 512);
            self.other = self.other.saturating_add(size);
        }
    }
}

// Where the data of FILE lies, and the size of what lies nowhere, which with
// SETTLE is given a place first. Fails once it is LATE, since a large file can
// lie in very many places.
fn places(
    file: &File,
    settle: bool,
    late: &dyn Fn() -> bool,
) -> io::Result<(Vec<(u64, u64)>, u64)> {
    let mut found = Vec::new();
    let mut other = 0;
    let mut start = 0;
    loop {
        if late() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut map = Fiemap {
            start,
            length: u64::MAX - start,
            flags: if settle { FIEMAP_FLAG_SYNC } else { 0 },
            mapped: 0,
            count: BATCH as u32,
            reserved: 0,
            extents: [Extent::default(); BATCH],
        };
        // SAFETY: the kernel fills at most COUNT extents of this layout.
        if unsafe { ioctl(file.as_raw_fd(), FS_IOC_FIEMAP, &raw mut map) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let extents = &map.extents[..(map.mapped as usize).min(BATCH)];
        for extent in extents {
            if extent.flags & NOWHERE == 0 {
                found.push((
                    extent.physical,
                    extent.physical.saturating_add(extent.length),
                ));
            } else {
                other = extent.length.saturating_add(other);
            }
        }
        match extents.last() {
            Some(last) if last.flags & FIEMAP_EXTENT_LAST == 0 && last.length > 0 => {
                start = last.logical.saturating_add(last.length);
            }
            _ => return Ok((found, other)),
        }
    }
}

/// Tells a job's inputs from the files that it wrote.
#[derive(Clone, Copy)]
pub struct Inputs {
    /// Their size when the job arrived.
    bytes: u64,
    /// When they were in place. The job cannot give a file that it changes an
    /// earlier change time. None if a restore has copied the working tree,
    /// after which its inputs look like the job's files.
    ready: Option<(i64, i64)>,
}

impl Inputs {
    /// Those of the job in DIR, which was or is now being RESTORED or not.
    pub fn of(dir: &Path, restored: bool) -> Self {
        let number = |name| crate::jobs::read(dir, name).parse().unwrap_or(0);
        let copied = (restored || number("restores") > 0)
            && !crate::btrfs::native(&dir.join("work")).unwrap_or(false);
        Self {
            bytes: number("input_bytes"),
            // The queue writes the command once they are in place.
            ready: (dir.join("command").symlink_metadata().ok())
                .filter(|_| !copied)
                .map(|command| (command.mtime(), command.mtime_nsec())),
        }
    }

    fn unchanged(&self, file: &fs::Metadata) -> bool {
        self.ready
            .is_some_and(|ready| (file.ctime(), file.ctime_nsec()) < ready)
    }

    // What remains of TOTAL without them, if it still counts them.
    fn leave_out(&self, total: u64) -> u64 {
        match self.ready {
            Some(_) => total,
            None => total.saturating_sub(self.bytes),
        }
    }
}

// Pass the files below DIR to EACH. Fails once it is LATE. The job decides how
// deep its directories go, so keep only one of them open at a time.
fn walk(
    dir: &Path,
    late: &dyn Fn() -> bool,
    each: &mut impl FnMut(&Path, &fs::Metadata),
) -> Option<()> {
    let mut dirs = Vec::new();
    if dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        dirs.push(dir.to_owned());
    }
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if late() {
                return None;
            }
            // This does not follow links.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_file() {
                each(&entry.path(), &meta);
            } else if meta.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    (!late()).then_some(())
}

/// The trees that a job writes.
const TREES: [&str; 2] = ["work", "home"];

/// How many bytes the files of the running job in DIR take by now that are not
/// its INPUTS. None if that is not known before it is too LATE.
pub fn taken(dir: &Path, inputs: Inputs, late: &dyn Fn() -> bool) -> Option<u64> {
    let settle = false;
    placed(dir, inputs, &Look { settle, late })
}

/// How many bytes the files of the finished job in DIR take that are not its
/// inputs, with what its checkpoints keep of older versions of its files, but
/// without their images. If that takes longer than PATIENCE to tell, this
/// leaves out the checkpoints, or returns None.
pub fn measure(dir: &Path, patience: Duration) -> Option<u64> {
    let due = Instant::now() + patience;
    let dir = dir.to_owned();
    let (sender, results) = mpsc::channel();
    // The filesystem may first have to write out the data of a file, however
    // long that takes, so leave a slow one behind.
    let started = thread::Builder::new().spawn(move || {
        let late = || Instant::now() >= due;
        let inputs = Inputs::of(&dir, false);
        let Some(bytes) = sized(&dir, inputs, &late) else {
            return;
        };
        let _ = sender.send(bytes);
        let settle = true;
        let late = &late;
        if let Some(bytes) = placed(&dir, inputs, &Look { settle, late }) {
            let _ = sender.send(bytes);
        }
    });
    started.ok()?;
    let mut best = None;
    while let Ok(bytes) = results.recv_timeout(due.saturating_duration_since(Instant::now())) {
        best = Some(bytes);
    }
    best
}

// What the files in DIR take by their sizes alone, without the checkpoints.
fn sized(dir: &Path, inputs: Inputs, late: &dyn Fn() -> bool) -> Option<u64> {
    let mut data = Data::default();
    for tree in TREES {
        walk(&dir.join(tree), late, &mut |_, meta| {
            if !inputs.unchanged(meta) {
                data.size(meta);
            }
        })?;
    }
    Some(inputs.leave_out(data.other))
}

fn placed(dir: &Path, inputs: Inputs, look: &Look) -> Option<u64> {
    let mut data = Data::default();
    for tree in TREES {
        walk(&dir.join(tree), look.late, &mut |path, meta| {
            let kind = if inputs.unchanged(meta) {
                Kind::Input
            } else {
                Kind::Own
            };
            data.add(path, meta, kind, look);
        })?;
    }
    let task = dir.join("compute/jobs/task");
    let mut trees = vec![task.join(crate::snapshot::INTERRUPTED)];
    // CRIU's checkpoints lie in a directory of their own.
    for slots in [task.join("images"), task] {
        let slots = fs::read_dir(slots).into_iter().flatten().flatten();
        // The names current and previous can be links to slots.
        let slots = slots.filter(|slot| slot.file_type().is_ok_and(|kind| kind.is_dir()));
        trees.extend(
            slots
                .filter(|slot| slot.file_name() != crate::snapshot::INTERRUPTED)
                .map(|slot| slot.path().join("work")),
        );
    }
    for tree in trees {
        walk(&tree, look.late, &mut |path, meta| {
            data.add(path, meta, Kind::Checkpoint, look);
        })?;
    }
    Some(inputs.leave_out(data.total()))
}

/// Whether the filesystem tells what the new file at PATH takes.
#[cfg(test)]
pub fn exact(path: &Path) -> bool {
    File::open(path).is_ok_and(|file| places(&file, true, &|| false).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    #[test]
    fn shared_data_counts_once() {
        let places = [
            (100, 200),
            (0, 50),
            (150, 260),
            (120, 130),
            (40, 50),
            (300, 300),
        ];
        assert_eq!(Places(places.to_vec()).total(), 50 + 160);
    }

    #[test]
    fn a_job_took_what_it_wrote_and_what_its_checkpoints_kept() {
        let dir = std::env::temp_dir().join(format!("compute-footprint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let slot = dir.join("compute/jobs/task/0");
        for tree in [dir.join("work/deep"), dir.join("home"), slot.join("work")] {
            fs::create_dir_all(tree).unwrap();
        }
        // Some filesystems compress what they can.
        let write = |path: &Path, bytes: u64| {
            use io::Read;
            let mut data = Vec::new();
            let random = File::open("/dev/urandom").unwrap();
            random.take(bytes).read_to_end(&mut data).unwrap();
            fs::write(path, data).unwrap();
        };
        // Inputs, some of which a snapshot shares.
        write(&dir.join("work/input"), 2 * MIB);
        // Others, such as ZFS, tell what a file takes only later.
        if !exact(&dir.join("work/input")) {
            fs::remove_dir_all(&dir).unwrap();
            return;
        }
        for n in 0..500 {
            write(&dir.join(format!("work/small{n}")), 100);
            let copy = slot.join(format!("work/small{n}"));
            fs::hard_link(dir.join(format!("work/small{n}")), copy).unwrap();
        }
        let inputs = 2 * MIB + 50_000;
        fs::write(dir.join("input_bytes"), inputs.to_string()).unwrap();
        thread::sleep(Duration::from_millis(20));
        write(&dir.join("command"), 0);
        write(&dir.join("work/deep/output"), 3 * MIB);
        write(&dir.join("home/cache"), MIB);
        // A second name for a file, a link and a hole take nothing more.
        fs::hard_link(dir.join("work/deep/output"), dir.join("work/again")).unwrap();
        std::os::unix::fs::symlink("/usr", dir.join("work/usr")).unwrap();
        let sparse = File::create(dir.join("work/sparse")).unwrap();
        sparse.set_len(100 * MIB).unwrap();
        // An older version that a checkpoint kept does, but images are
        // budgeted apart.
        write(&slot.join("work/output"), MIB);
        // So does the tree that a restore replaced.
        fs::create_dir(slot.with_file_name("interrupted")).unwrap();
        write(&slot.with_file_name("interrupted/output"), MIB);
        let images = slot.with_file_name("images");
        fs::create_dir_all(images.join("2/work")).unwrap();
        write(&images.join("2/work/output"), MIB);
        write(&images.join("2/pages-1.img"), 9 * MIB);
        write(&slot.join("ckpt_x.dmtcp"), 9 * MIB);
        std::os::unix::fs::symlink("0", dir.join("compute/jobs/task/current")).unwrap();
        let patience = Duration::from_secs(30);
        let took = measure(&dir, patience).unwrap();
        let late = measure(&dir, Duration::ZERO);
        let so_far = taken(&dir, Inputs::of(&dir, false), &|| false).unwrap();
        // A restore that copied the tree makes everything look new.
        fs::write(dir.join("restores"), "1").unwrap();
        let restored = measure(&dir, patience).unwrap();
        let none = measure(&dir.join("nowhere"), patience);
        fs::remove_dir_all(&dir).unwrap();
        // Filesystems round up to blocks, and then those of the small inputs
        // look like the job's too.
        assert!((7 * MIB..7 * MIB + 65536).contains(&took), "{took}");
        assert!((7 * MIB..10 * MIB).contains(&restored), "{restored}");
        assert_eq!((so_far, late, none), (took, None, Some(0)));
    }
}
