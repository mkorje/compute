//! Which jobs make way when the worker runs short of memory.
use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::admit::{Queued, expected, queued, rank, survey};
use super::{GPU_PARKED, Result, ids, load, note, open_job, parking, publish, read_job_file};

/// Marks a running job chosen to free memory. It reads "suspended" once
/// the job waits in memory, which frees nothing.
pub const EVICT: &str = "evict";
/// When a chosen job last freed its memory, in milliseconds.
pub(super) const EVICTED: &str = "evicted";
/// Marks a job that outgrew the size it was expected to have, and so needs
/// the worker to itself like a job of unknown size. It reads "waiting" while
/// the job waits for that.
pub(super) const OUTGROWN: &str = "outgrown";
/// The RAM kept for a job that has grown past its expected size.
pub(super) const KEPT: &str = "kept_memory";
const WAITING: &[u8] = b"waiting";
/// How long the worker waits after freeing memory before it chooses more
/// jobs, so that the monitor's readings catch up.
const SETTLE: Duration = Duration::from_secs(10);

/// A running job that the worker could pause to free memory.
#[derive(Debug)]
pub struct Candidate {
    pub id: String,
    /// The memory it holds, or what it requested before a measurement. The
    /// shortfall already counts its page cache as free.
    pub memory: u64,
    pub rank: u8,
    /// Whether pausing it frees its memory through a checkpoint.
    pub frees: bool,
    pub chosen: bool,
    /// How large its next image may be, which is what saving and restoring it
    /// costs.
    pub image: u64,
    /// The disk space without which nobody would try to save it.
    pub space: u64,
    /// When it first started, in seconds since the epoch.
    pub started: u64,
}

/// Whether two amounts are so close that something else should decide.
fn alike(a: u64, b: u64) -> bool {
    a.max(b) - a.min(b) <= a.max(b) / 5
}

/// Choose the running jobs to pause to free SHORTFALL bytes, with DISK bytes
/// free for their images. Jobs already chosen count first. Checkpointed jobs
/// that fit on the disk follow, lowest priority first, taking the one that
/// covers the rest with the smallest image, or else the largest job. Of
/// several whose images are much the same, the one that started last goes, so
/// that the others finish. One that does not fit beside the images of others
/// waits for them. If all that cannot cover it, every other job is suspended
/// to stop its growth.
pub fn victims(jobs: &[Candidate], shortfall: u64, disk: u64) -> Vec<&str> {
    let (mut chosen, mut rest): (Vec<&Candidate>, Vec<_>) = jobs.iter().partition(|j| j.chosen);
    let saved = || chosen.iter().filter(|j| j.frees);
    let mut need = shortfall.saturating_sub(saved().map(|j| j.memory).sum());
    let images = saved().map(|j| j.image).sum();
    // What they have written so far is no longer free. It is again once they
    // are complete, if each replaces an older image.
    let later = disk.saturating_add(images);
    let mut disk = disk.saturating_sub(images);
    while need > 0 {
        let saving = chosen.iter().any(|j| j.frees);
        // How large an image gets is only a guess, which must not stop the
        // first. But a DMTCP job does not survive one that fills the disk.
        let fits = |j: &&&Candidate| j.frees && j.space < disk && (j.image < disk || !saving);
        let lowest = rest.iter().filter(fits).map(|j| j.rank).max();
        // While images are being written, the drains of other jobs would still
        // find space for theirs, and all would run out of it together. Those
        // wait for their turn, and no more important job stops in their place
        // if they can cover the rest.
        let waits = |j: &&&Candidate| j.frees && j.space < later && !fits(j);
        let waiting = rest.iter().filter(waits);
        let less = waiting.filter(|j| lowest.is_none_or(|rank| j.rank > rank));
        if less.map(|j| j.memory).sum::<u64>() >= need {
            break;
        }
        let Some(lowest) = lowest else {
            chosen.extend(rest.iter().filter(|j| !waits(j)));
            break;
        };
        let mut group: Vec<&Candidate> = rest
            .iter()
            .filter(fits)
            .filter(|j| j.rank == lowest)
            .copied()
            .collect();
        prefer(&mut group, |j| j.image < disk);
        if prefer(&mut group, |j| j.memory >= need) {
            let least = group.iter().map(|j| j.image).min().unwrap_or(0);
            group.retain(|j| alike(j.image, least));
        } else {
            // A smaller one could mean that yet another has to stop.
            let most = group.iter().map(|j| j.memory).max();
            group.retain(|j| Some(j.memory) == most);
        }
        let job = group.into_iter().max_by_key(|j| j.started);
        let job = job.expect("a job of the lowest rank");
        need = need.saturating_sub(job.memory);
        disk = disk.saturating_sub(job.image);
        rest.retain(|j| j.id != job.id);
        chosen.push(job);
    }
    chosen.into_iter().map(|j| j.id.as_str()).collect()
}

/// Leave only the jobs in GROUP for which GOOD holds, and return whether
/// there are any. Otherwise leave them all.
fn prefer(group: &mut Vec<&Candidate>, good: impl Fn(&Candidate) -> bool) -> bool {
    let any = group.iter().any(|j| good(j));
    group.retain(|j| !any || good(j));
    any
}

/// Whether host memory cannot take the GPU state of the job in DIR with
/// REQUEST now. A dump moves it there first, so the job's supervisor would
/// refuse to save it.
fn gpu_state_stays(dir: &Path, request: &crate::resources::Request) -> bool {
    !dir.join(GPU_PARKED).exists() && crate::resources::parking_room(parking(dir, request)).is_err()
}

/// Mark the running jobs that should pause to free SHORTFALL bytes. Each
/// job's drain then pauses its own.
fn choose_victims(root: &Path, shortfall: u64) -> Result<()> {
    let disk = crate::storage::available(root)?;
    let guard = File::open(root.join("pending"))?;
    guard.lock()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let freed = crate::jobs::read(root, EVICTED)
        .parse::<u128>()
        .unwrap_or(0);
    if now.saturating_sub(freed) < SETTLE.as_millis() {
        return Ok(());
    }
    let mut jobs = Vec::new();
    for id in ids(&root.join("pending"))? {
        let dir = root.join(&id);
        match open_job(&dir)?.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {}
            Ok(()) => continue,
            Err(e) => return Err(e.into()),
        }
        if !dir.join("cores").exists() || dir.join("paused").exists() {
            continue;
        }
        let job = load(&dir)?;
        let measured = crate::jobs::read(&dir, crate::jobs::HELD)
            .parse()
            .unwrap_or(0);
        let memory = if measured > 0 {
            measured
        } else {
            job.request.ram()
        };
        let mark = fs::read(dir.join(EVICT)).ok();
        let last = crate::jobs::checkpoint(&dir);
        // The drain of one that is already chosen says if it cannot be saved.
        let stuck = mark.is_none() && gpu_state_stays(&dir, &job.request);
        jobs.push(Candidate {
            memory,
            rank: rank(&dir),
            frees: job.interval != 0 && mark.as_deref() != Some(b"suspended") && !stuck,
            chosen: mark.is_some(),
            image: crate::jobs::next_image(&dir, last, memory),
            space: crate::storage::to_save(&job, last.0),
            started: crate::jobs::read(&dir, "started_at").parse().unwrap_or(0),
            id,
        });
    }
    for id in victims(&jobs, shortfall, disk) {
        let dir = root.join(id);
        if !dir.join(EVICT).exists() {
            publish(&dir, EVICT, b"")?;
        }
    }
    Ok(())
}

/// Whether the job in DIR outgrew its expected size and waits for the other
/// jobs to end.
pub fn outgrown(dir: &Path) -> bool {
    read_job_file(&dir.join(OUTGROWN)).is_ok_and(|state| state == WAITING)
}

/// A running job, as those beside it see it.
struct Neighbor {
    id: String,
    /// The host memory kept for it.
    kept: u64,
    /// It could outgrow its expected size, and keeps its memory while it
    /// waits, since it has no checkpoints.
    stays: bool,
}

/// How much a job that may outgrow its expected size can hold beside OTHERS.
/// Of the memory still AVAILABLE and that already TAKEN by jobs, it may use
/// what is kept for none of them. If several jobs that stay in memory filled
/// the worker together, none could go on, so all but the largest leave half
/// of the worker.
fn room(job: &Neighbor, others: &[Neighbor], available: u64, taken: u64) -> u64 {
    let kept = |sum: u64, job: &Neighbor| sum.saturating_add(job.kept);
    let requested = others.iter().fold(job.kept, kept);
    let unclaimed = crate::resources::unreserved(available, requested, taken);
    let first = !job.stays
        || others
            .iter()
            .all(|other| !other.stays || (other.kept, &job.id) < (job.kept, &other.id));
    job.kept.saturating_add(if first {
        unclaimed
    } else {
        unclaimed.saturating_sub(available.saturating_add(taken) / 2)
    })
}

/// Keep the job in DIR, whose size only earlier runs tell, from taking the
/// memory kept for others. It may use what nobody has claimed, and what it
/// grows into is kept for it from then on, so that no later job takes it.
/// Past that the kernel slows it down, and here it pauses until it can run
/// alone. That frees its memory if it has checkpoints, and otherwise ends
/// its growth.
pub(super) fn contain(root: &Path, dir: &Path, group: &crate::resources::Budget) -> Result<()> {
    use crate::resources::{gib, held, unslowed_memory, with_headroom};
    if dir.join(OUTGROWN).exists() {
        return Ok(group.brake(None)?);
    }
    let guard = File::open(root.join("pending"))?;
    guard.lock()?;
    let (mut own, mut others) = (None, Vec::new());
    for Queued { id, job, lock } in queued(root)? {
        if lock.is_some() {
            continue;
        }
        let other = root.join(&id);
        let request = expected(&other, &job.request);
        let neighbor = Neighbor {
            id,
            kept: request.host_memory(),
            stays: job.interval == 0 && request.may_outgrow(),
        };
        if other == dir {
            own = Some((neighbor, request.ram()));
        } else {
            others.push(neighbor);
        }
    }
    let Some((job, ram)) = own else {
        return Ok(());
    };
    let holding = group.held();
    let room = (!others.is_empty()).then(|| room(&job, &others, unslowed_memory(), held()));
    group.brake(room)?;
    if room.is_none_or(|room| holding < room / 10 * 9) {
        // Room to park its GPU state is kept beside this.
        let most = room.unwrap_or(u64::MAX).saturating_sub(job.kept - ram);
        let grown = crate::jobs::own(dir, group).map_or(0, |own| with_headroom(own).min(most));
        // Publishing syncs the disk, so follow in steps.
        if grown >= ram.saturating_add(16 << 20) {
            publish(dir, KEPT, grown.to_string().as_bytes())?;
        }
        return Ok(());
    }
    // Under the lock, so that no further job starts meanwhile.
    publish(dir, OUTGROWN, WAITING)?;
    group.brake(None)?;
    note(
        dir,
        &format!(
            "holds {}, more than its earlier runs, and other jobs need the rest, \
             so it waits to run alone",
            gib(holding)
        ),
    );
    Ok(())
}

/// Let the waiting job in DIR go on once the others have ended. If they all
/// wait too, the one that holds the most goes first, since what the rest
/// hold is out of its reach.
pub(super) fn let_go(root: &Path, dir: &Path) -> Result<()> {
    let guard = File::open(root.join("pending"))?;
    guard.lock()?;
    let holds = |dir: &Path| {
        crate::jobs::read(dir, crate::jobs::HELD)
            .parse::<u64>()
            .unwrap_or(0)
    };
    let own = holds(dir);
    let first = queued(root)?.iter().all(|other| {
        let path = root.join(&other.id);
        other.lock.is_some()
            || path == dir
            || (outgrown(&path) && (holds(&path), dir) < (own, &path))
    });
    if first && !survey(root)?.returning(root) {
        publish(dir, OUTGROWN, b"")?;
    }
    Ok(())
}

/// Take back that the running job in DIR was chosen to free memory if the
/// shortage ended before the job could pause. It would otherwise pause at once
/// at the next one, even if another is the better choice by then.
pub(super) fn forget_choice(dir: &Path) {
    // Look at the mark first, since the next shortage can bring a new one.
    let mark = dir.join(EVICT);
    if mark.exists() && crate::pressure::shortfall().is_none() {
        let _ = fs::remove_file(mark);
    }
}

/// Choose jobs to pause if the worker runs short of memory.
pub(super) fn relieve(root: &Path) {
    if let Some(shortfall) = crate::pressure::shortfall()
        && let Err(err) = choose_victims(root, shortfall)
    {
        eprintln!("compute: cannot choose jobs to free memory: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::VRAM_BYTES;
    use std::env;

    #[test]
    fn a_job_that_outgrows_its_size_leaves_others_their_memory() {
        let job = |id: &str, kept, stays| Neighbor {
            id: id.into(),
            kept,
            stays,
        };
        // Of 100, 60 are held and 70 promised, so 30 are left.
        let (available, taken) = (40, 60);
        let alone = job("a", 20, true);
        assert_eq!(room(&alone, &[job("b", 50, false)], available, taken), 50);
        // Beside others that would also stay, only the largest takes that,
        // or the oldest of equals. The rest keep what they have.
        let pair = [job("a", 35, true), job("b", 35, true)];
        assert_eq!(room(&pair[0], &pair[1..], available, taken), 65);
        assert_eq!(room(&pair[1], &pair[..1], available, taken), 35);
        let grown = job("b", 50, true);
        assert_eq!(room(&grown, &[job("a", 20, true)], available, taken), 80);
        assert_eq!(room(&alone, &[grown], available, taken), 20);
        // On a worker with room to spare, they can grow a little too.
        let small = [job("a", 10, true), job("b", 10, true)];
        assert_eq!(room(&small[1], &small[..1], 90, 10), 40);
        // One that frees its memory while it waits need not hold back.
        let frees = job("c", 20, false);
        assert_eq!(room(&frees, &[job("a", 50, true)], available, taken), 50);
        // A newcomer that took all the rest leaves it what is kept for it.
        assert_eq!(room(&alone, &[job("d", 80, false)], available, taken), 20);
    }

    #[test]
    fn only_enough_jobs_pause_to_cover_a_memory_shortfall() {
        const G: u64 = 1 << 30;
        let job = |id: &str, gib: u64, rank: u8, frees: bool| Candidate {
            id: id.into(),
            memory: gib * G,
            rank,
            frees,
            chosen: false,
            image: gib * G,
            space: 0,
            started: 0,
        };
        let jobs = [
            job("big", 8, 1, true),
            job("small", 2, 1, true),
            job("low", 1, 2, true),
            job("plain", 4, 2, false),
        ];
        // Low priority goes first, then the smallest job that covers the rest.
        assert_eq!(victims(&jobs, 0, u64::MAX), Vec::<&str>::new());
        assert_eq!(victims(&jobs, G / 2, u64::MAX), ["low"]);
        assert_eq!(victims(&jobs, 2 * G, u64::MAX), ["low", "small"]);
        assert_eq!(victims(&jobs, 4 * G, u64::MAX), ["low", "big"]);
        // Without a single job large enough, the largest goes next.
        assert_eq!(victims(&jobs, 10 * G, u64::MAX), ["low", "big", "small"]);
        // Checkpoints cannot free enough, so everything else stops.
        assert_eq!(
            victims(&jobs, 12 * G, u64::MAX),
            ["low", "big", "small", "plain"]
        );
        // A job already chosen counts first, and one that only waits in
        // memory frees nothing.
        let mut chosen = jobs;
        chosen[0].chosen = true;
        assert_eq!(victims(&chosen, 8 * G, u64::MAX), ["big"]);
        chosen[0].frees = false;
        assert_eq!(victims(&chosen, 2 * G, u64::MAX), ["big", "low", "small"]);
    }

    #[test]
    fn the_job_that_is_cheapest_to_save_pauses() {
        const G: u64 = 1 << 30;
        let job = |id: &str, memory: u64, image: u64, started: u64| Candidate {
            id: id.into(),
            memory: memory * G,
            rank: 1,
            frees: true,
            chosen: false,
            image: image * G,
            space: 0,
            started,
        };
        let mut jobs = vec![
            job("old", 6, 6, 10),
            job("new", 7, 7, 20),
            job("compact", 10, 2, 5),
        ];
        assert_eq!(victims(&jobs, 5 * G, 100 * G), ["compact"]);
        // Of two that cost much the same, the older one goes on.
        assert_eq!(victims(&jobs[..2], 5 * G, 100 * G), ["new"]);
        assert_eq!(victims(&jobs[..2], 9 * G, 100 * G), ["new", "old"]);
        // Its age spares it nothing if it has to stop anyway.
        let large = [
            job("old", 9, 9, 10),
            job("new", 8, 8, 20),
            job("tiny", 1, 1, 5),
        ];
        assert_eq!(victims(&large, 10 * G, 100 * G), ["old", "tiny"]);
        // One that covers only a part never replaces one that covers it all.
        jobs[2].memory = 4 * G;
        assert_eq!(victims(&jobs, 5 * G, 100 * G), ["new"]);
    }

    #[test]
    fn a_job_pauses_only_if_the_disk_can_take_its_image() {
        const G: u64 = 1 << 30;
        let job = |id: &str, memory: u64, space: u64, rank: u8| Candidate {
            id: id.into(),
            memory: memory * G,
            rank,
            frees: true,
            chosen: false,
            image: memory * G,
            space: space * G,
            started: 0,
        };
        // Nobody would even try to save the first with less than 16 GiB.
        let jobs = [job("asked", 4, 16, 2), job("other", 5, 0, 1)];
        assert_eq!(victims(&jobs, 3 * G, 20 * G), ["asked"]);
        assert_eq!(victims(&jobs, 3 * G, 10 * G), ["other"]);
        // Each image leaves less room for the next. One without room waits
        // until the others are complete.
        let jobs = [job("a", 8, 8, 1), job("b", 5, 5, 1), job("c", 2, 2, 1)];
        assert_eq!(victims(&jobs, 9 * G, 100 * G), ["a", "c"]);
        assert_eq!(victims(&jobs, 9 * G, 9 * G), ["a"]);
        // Half of the first image is on the disk already. Nothing has to stop
        // for want of space before it is complete.
        let mut jobs = [job("a", 8, 8, 1), job("b", 5, 5, 1), job("plain", 2, 0, 1)];
        jobs[0].chosen = true;
        jobs[2].frees = false;
        assert_eq!(victims(&jobs, 9 * G, 8 * G), ["a"]);
        assert_eq!(victims(&jobs, 9 * G, 20 * G), ["a", "b"]);
        assert_eq!(victims(&jobs, 14 * G, 20 * G), ["a", "b", "plain"]);
        // Two images are not enough here, so the job without one stops at
        // once. The other still waits for its turn.
        assert_eq!(victims(&jobs, 14 * G, 8 * G), ["a", "plain"]);
        // Nor is there any use in waiting for a job that can never be saved.
        jobs[1].space = 64 * G;
        assert_eq!(victims(&jobs, 9 * G, 8 * G), ["a", "b", "plain"]);
        // A more important job does not stop because a less important one has
        // to wait, unless both have to.
        let jobs = [job("a", 8, 0, 2), job("b", 5, 0, 2), job("c", 2, 0, 1)];
        assert_eq!(victims(&jobs, 9 * G, 12 * G), ["a"]);
        assert_eq!(victims(&jobs, 14 * G, 12 * G), ["a", "c"]);
        // What the first image has taken so far does not end the wait.
        let mut jobs = [job("a", 8, 0, 1), job("b", 8, 10, 1), job("c", 8, 0, 0)];
        jobs[0].chosen = true;
        jobs[0].image = 4 * G;
        assert_eq!(victims(&jobs, 12 * G, 12 * G), ["a"]);
        assert_eq!(victims(&jobs, 12 * G, 9 * G), ["a"]);
        // A guess that does not fit is only the second choice.
        let jobs = [job("a", 8, 0, 1), job("b", 5, 0, 1)];
        assert_eq!(victims(&jobs, 5 * G, 100 * G), ["b"]);
        assert_eq!(victims(&jobs, 8 * G, 5 * G + 1), ["b"]);
        assert_eq!(victims(&jobs, 5 * G, G), ["b"]);
        assert_eq!(victims(&jobs, 9 * G, G), ["a"]);
        // The last resort, once nothing can be saved, is to suspend all.
        let jobs = [job("a", 8, 8, 1), job("b", 5, 5, 1)];
        assert_eq!(victims(&jobs, 5 * G, 5 * G), ["a", "b"]);
    }

    #[test]
    fn a_job_whose_dump_would_be_refused_frees_no_memory() {
        let root = env::temp_dir().join(format!("compute-victims-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("pending")).unwrap();
        // The locks of drains that run the jobs.
        let mut drains = Vec::new();
        let mut run = |n: u32, request: &str, vram: &str| {
            let id = format!("q-{n:020}");
            let dir = root.join(&id);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("command"), format!("60 {request}\0true\0")).unwrap();
            fs::write(root.join("pending").join(&id), "").unwrap();
            for (name, text) in [("cores", "0"), ("held_bytes", "1000"), (VRAM_BYTES, vram)] {
                fs::write(dir.join(name), text).unwrap();
            }
            let drain = File::open(&dir).unwrap();
            drain.lock().unwrap();
            drains.push(drain);
            dir
        };
        let vast = (8191u64 << 40).to_string();
        let asked = run(1, "memory=8191T", "");
        let gpu = run(2, "criu gpu", &vast);
        let choose = || {
            choose_victims(&root, 1).unwrap();
            let chosen = [&asked, &gpu].map(|dir| dir.join(EVICT).exists());
            for dir in [&asked, &gpu] {
                let _ = fs::remove_file(dir.join(EVICT));
            }
            chosen
        };
        // The disk cannot take one's image, nor host memory the other's
        // VRAM, so both have to stop as they are.
        assert_eq!(choose(), [true, true]);
        // Once its GPU state is in host memory, a dump frees that too.
        fs::write(gpu.join(GPU_PARKED), "").unwrap();
        assert_eq!(choose(), [false, true]);
        // What it asked for counts too, also before it uses the device.
        fs::remove_file(gpu.join(GPU_PARKED)).unwrap();
        fs::remove_file(gpu.join(VRAM_BYTES)).unwrap();
        let mut request = crate::resources::Request {
            gpu: true,
            ..Default::default()
        };
        assert!(!gpu_state_stays(&gpu, &request));
        request.vram = 8191 << 40;
        assert!(gpu_state_stays(&gpu, &request));
        fs::remove_dir_all(&root).unwrap();
    }
}
