//! What earlier runs of a command used, so that a job without --cpus or
//! --memory need not run alone.
use crate::{jobs, queue, queue::Submission, resources, sweep};
use std::{
    fs, io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// One file per command in the scheduler's directory. They outlive the jobs.
const HISTORY: &str = "history";
/// How many runs a file keeps. The largest counts, so that one small run
/// does not hide what the others needed, while a program that has changed
/// is believed in the end.
const RUNS: usize = 10;
/// The same for the commands that differ only in their numbers, which share
/// a file. It must hold some of each part of a sweep.
const SIMILAR: usize = 64;
/// How many of those runs may be of one command.
const REPEATS: usize = 3;
/// Memory in bytes that may differ by chance between runs of a small job.
const CHANCE: u64 = 4 << 20;
/// A command with more numbers than this, such as a script, is no sweep.
const NUMBERS: usize = 32;
/// How long to keep a command that no longer runs.
const RETENTION: Duration = Duration::from_secs(90 * 86400);
/// Samples miss brief peaks, which matters in runs shorter than this many
/// milliseconds. The kernel's own peak stands in there. It includes page
/// cache, so it can only be too high.
const SAMPLED: u64 = 10_000;

/// What one finished job used. A job's own request says nothing about what
/// it would use without one, so either can be missing.
#[derive(Debug, PartialEq)]
struct Run {
    id: String,
    /// In percent of one CPU.
    cpu: Option<u64>,
    memory: Option<u64>,
    /// Apart from the memory, since the worker keeps room for it apart too.
    vram: Option<u64>,
    /// The disk space its files took beyond its inputs.
    disk: Option<u64>,
}

impl Run {
    /// What the job ID in DIR used, if that tells what others will.
    fn read(dir: &Path, id: &str, job: &Submission) -> Option<Self> {
        if jobs::read(dir, "result") != "completed" {
            return None;
        }
        let number = |name: &str| jobs::read(dir, name).parse::<u64>().ok();
        let brief = number("runtime_ms").is_none_or(|ms| ms < SAMPLED);
        // A job that others kept from the CPU would have used more.
        let starved = number(jobs::STARVED).is_some_and(|ms| {
            number("runtime_ms").is_some_and(|runtime| ms.saturating_mul(4) > runtime)
        });
        // Workers that delegate no cgroup measure neither.
        let held = number(jobs::PEAK_HELD);
        let run = Self {
            id: id.to_owned(),
            // --cpus also holds a job down to them.
            cpu: number(jobs::PEAK_CPU).filter(|_| job.request.cpus == 0 && !starved),
            memory: if brief {
                held.and_then(|held| Some(held.max(number("peak_bytes")?)))
            } else {
                held
            },
            vram: number(jobs::PEAK_VRAM),
            disk: number(jobs::TOOK),
        };
        (run.cpu.is_some() || run.memory.is_some()).then_some(run)
    }

    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split(' ');
        let (id, cpu, memory) = (fields.next()?, fields.next()?, fields.next()?);
        Some(Self {
            id: id.to_owned(),
            cpu: cpu.parse().ok(),
            memory: memory.parse().ok(),
            vram: fields.next().and_then(|vram| vram.parse().ok()),
            disk: fields.next().and_then(|disk| disk.parse().ok()),
        })
    }
}

impl std::fmt::Display for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = |n: Option<u64>| n.map_or_else(|| "-".to_owned(), |n| n.to_string());
        write!(f, "{} {} {}", self.id, text(self.cpu), text(self.memory))?;
        if self.vram.is_some() || self.disk.is_some() {
            write!(f, " {}", text(self.vram))?;
        }
        self.disk.map_or(Ok(()), |disk| write!(f, " {disk}"))
    }
}

/// ARG without the hashes of its store paths, which change with every build.
fn unhashed(arg: &[u8]) -> Vec<u8> {
    const STORE: &[u8] = b"/nix/store/";
    let mut out = Vec::new();
    let mut rest = arg;
    while let Some(&byte) = rest.first() {
        if let Some(path) = rest.strip_prefix(STORE)
            && path.get(32) == Some(&b'-')
            && path[..32].iter().all(u8::is_ascii_alphanumeric)
        {
            out.extend(STORE);
            rest = &path[33..];
        } else {
            out.push(byte);
            rest = &rest[1..];
        }
    }
    out
}

// The same command, arguments and environment count as the same work, and so
// do the elements of an array. The inputs do not, since a project that is
// run again has often changed a little.
fn file(root: &Path, job: &Submission) -> PathBuf {
    let args = job.args.iter().map(|arg| unhashed(arg.as_bytes()));
    root.join(HISTORY).join(format!("{:016x}", hash(job, args)))
}

// The file that the job shares with commands that differ only in the numbers
// among their arguments, and its own numbers, if it has any. A program with
// another number in its name is another program.
fn similar(root: &Path, job: &Submission) -> Option<(PathBuf, Vec<sweep::Number>)> {
    let mut numbers = Vec::new();
    let args = job.args.iter().enumerate().map(|(i, arg)| {
        let arg = unhashed(arg.as_bytes());
        if i == 0 {
            arg
        } else {
            sweep::split(&arg, &mut numbers)
        }
    });
    let name = format!("similar-{:016x}", hash(job, args));
    (1..=NUMBERS)
        .contains(&numbers.len())
        .then(|| (root.join(HISTORY).join(name), numbers))
}

fn hash(job: &Submission, args: impl Iterator<Item = Vec<u8>>) -> u64 {
    let request = &job.request;
    let mut key = format!("{} {}\0", request.gpu, request.threads).into_bytes();
    key.extend(unhashed(
        job.environment.as_deref().unwrap_or("").as_bytes(),
    ));
    for arg in args {
        key.push(0);
        key.extend(arg);
    }
    stable_hash(&key)
}

/// A hash of KEY for names that must stay the same for good, unlike what the
/// standard library makes, which can change with the compiler. This is FNV-1a,
/// whose collisions are too rare to matter.
pub fn stable_hash(key: &[u8]) -> u64 {
    key.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn runs(file: &Path) -> Vec<Run> {
    fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(Run::parse)
        .collect()
}

/// The runs in FILE of commands that differ only in their numbers, which come
/// first on each line.
fn similar_runs(file: &Path) -> Vec<(Vec<String>, Run)> {
    fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (numbers, run) = line.split_once(' ')?;
            let numbers = numbers.split(',').map(str::to_owned).collect();
            Some((numbers, Run::parse(run)?))
        })
        .collect()
}

/// Remember what the finished job ID used. A pass can repeat this.
pub fn learn(root: &Path, id: &str) -> Result<()> {
    let dir = root.join(id);
    let job = queue::decode(&queue::read_job_file(&dir.join("command"))?)?;
    let Some(run) = Run::read(&dir, id, &job) else {
        return Ok(());
    };
    append(&file(root, &job), "", &run.to_string(), RUNS)?;
    if let Some((file, numbers)) = similar(root, &job) {
        let numbers: Vec<_> = numbers.into_iter().map(|number| number.text).collect();
        append(
            &file,
            &format!("{} ", numbers.join(",")),
            &run.to_string(),
            SIMILAR,
        )?;
    }
    Ok(())
}

/// Add a line with RUN after its NUMBERS, if any, to FILE unless it is there.
/// Keep the last KEEP lines, and the last few with the same numbers, so that
/// a command that is often repeated leaves room for others.
fn append(file: &Path, numbers: &str, run: &str, keep: usize) -> Result<()> {
    let line = format!("{numbers}{run}");
    let text = fs::read_to_string(file).unwrap_or_default();
    let mut lines: Vec<_> = text.lines().collect();
    if lines.contains(&line.as_str()) {
        return Ok(());
    }
    if !numbers.is_empty() {
        let same = |line: &&str| line.starts_with(numbers);
        let mut spare =
            (lines.iter().filter(|line| same(line)).count() + 1).saturating_sub(REPEATS);
        lines.retain(|line| {
            let drop = spare > 0 && same(line);
            spare -= usize::from(drop);
            !drop
        });
    }
    lines.push(&line);
    let lines: Vec<_> = lines[lines.len().saturating_sub(keep)..]
        .iter()
        .map(|line| format!("{line}\n"))
        .collect();
    let parent = file.parent().ok_or("invalid history file")?;
    fs::create_dir_all(parent)?;
    let name = file.file_name().and_then(|name| name.to_str());
    let name = name.ok_or("invalid history file")?;
    Ok(queue::publish(parent, name, lines.concat().as_bytes())?)
}

/// Fill in what JOB will probably use, if it requests no CPUs or no memory
/// and earlier runs tell both. They may tell its VRAM as well. Its own
/// command's runs count first, and then those of commands that differ only in
/// their numbers, if they agree. The same goes for the disk space of a job
/// without --disk, whatever else it requests.
pub fn expect(root: &Path, job: &mut Submission) {
    if job.request.disk > 0 && !job.request.alone() {
        return;
    }
    let runs = runs(&file(root, job));
    let similar = similar(root, job).map(|(file, numbers)| (similar_runs(&file), numbers));
    let own = |used: fn(&Run) -> Option<u64>| runs.iter().filter_map(used).max();
    let sweep = |used: fn(&Run) -> Option<u64>, agree: fn(u64, u64) -> bool, steep| {
        let (runs, numbers) = similar.as_ref()?;
        let runs: Vec<_> = runs
            .iter()
            .filter_map(|(numbers, run)| Some((numbers.clone(), used(run)?)))
            .collect();
        sweep::expect(numbers, &runs, agree, steep)
    };
    // Any of them would have fitted the size that another alone suggests, or
    // nearly so for the CPUs, where a wrong guess does little harm.
    let cpu = own(|run| run.cpu).or_else(|| {
        let agree = |least, most| most <= least + least / 4 + 100;
        sweep(|run| run.cpu, agree, None)
    });
    let bytes = |used| {
        let agree = |least, most| most <= resources::with_headroom(least);
        sweep(used, agree, Some(CHANCE))
    };
    if job.request.disk == 0 {
        let disk = own(|run| run.disk).or_else(|| bytes(|run| run.disk));
        // Sweeps differ by chance, and any run can grow a little.
        job.request.expected_disk = disk.map_or(0, |disk| disk.saturating_add(disk / 4));
    }
    if !job.request.alone() {
        return;
    }
    let memory = own(|run| run.memory).or_else(|| bytes(|run| run.memory));
    let mut request = job.request;
    if request.cpus == 0
        && let Some(percent) = cpu
    {
        // Even an idle job needs a core to run on.
        request.expected_cpus = ((percent as usize + 50) / 100).max(1);
    }
    if request.memory == 0
        && let Some(bytes) = memory
    {
        request.expected_memory = resources::with_headroom(bytes);
    }
    if request.gpu && request.vram == 0 {
        // Drivers and frameworks take VRAM in steps, so it hardly varies
        // between runs of one command.
        let vram =
            own(|run| run.vram).or_else(|| bytes(|run| run.vram).map(resources::with_headroom));
        let told = |(runs, _): &(Vec<(_, Run)>, _)| runs.iter().any(|(_, run)| run.vram.is_some());
        // Others that disagree on it do not tell what this one needs.
        if vram.is_none() && runs.is_empty() && similar.as_ref().is_some_and(told) {
            return;
        }
        request.expected_vram = vram.unwrap_or(0);
    }
    if !request.alone() {
        job.request = request;
    }
}

/// Forget the commands that have not run for long.
pub fn expire(root: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(root.join(HISTORY)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let age = entry.metadata()?.modified()?.elapsed();
        if age.is_ok_and(|age| age > RETENTION) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submission(args: &[&str]) -> Submission {
        let args: Vec<_> = args.iter().map(std::ffi::OsString::from).collect();
        queue::submit("submit", &args).unwrap().job
    }

    // A scheduler's directory, removed after the test.
    struct Root(PathBuf);
    impl Root {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        /// Finish job NUMBER of ARGS, which left these RECORDS.
        fn finish(&self, number: u32, args: &[&str], records: &[(&str, u64)]) -> PathBuf {
            let id = format!("q-{number:020}");
            let dir = self.0.join(&id);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("command"), submission(args).encode()).unwrap();
            fs::write(dir.join("result"), "completed").unwrap();
            for (name, value) in records {
                fs::write(dir.join(name), value.to_string()).unwrap();
            }
            learn(&self.0, &id).unwrap();
            dir
        }

        /// The CPUs and MiB that a job of ARGS is expected to use.
        fn expected(&self, args: &[&str]) -> (usize, u64) {
            let mut job = submission(args);
            expect(&self.0, &mut job);
            (job.request.expected_cpus, job.request.expected_memory >> 20)
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const MIB: u64 = 1 << 20;

    fn used(cpu: u64, mib: u64) -> [(&'static str, u64); 3] {
        [
            ("runtime_ms", 60_000),
            ("peak_cpu_percent", cpu),
            ("peak_held_bytes", mib * MIB),
        ]
    }

    #[test]
    fn a_job_is_expected_to_use_what_earlier_runs_did() {
        let root = Root::new("expected");
        let run = ["--", "./simulate", "10"];
        assert_eq!(root.expected(&run), (0, 0));
        root.finish(1, &run, &used(390, 400));
        assert_eq!(root.expected(&run), (4, 628));
        root.finish(2, &run, &used(120, 800));
        assert_eq!(root.expected(&run), (4, 1128));
        // Other work tells nothing.
        assert_eq!(root.expected(&["--", "./simulate", "20"]), (0, 0));
        assert_eq!(root.expected(&["--gpu", "--", "./simulate", "10"]), (0, 0));
        // A name, an array and checkpoints make no difference.
        let array = ["--name", "x", "--array", "1-9", "--no-checkpoint"];
        assert_eq!(root.expected(&[&array[..], &run].concat()), (4, 1128));
        // Requests stay, and only what is missing is filled in.
        assert_eq!(
            root.expected(&[&["--cpus", "2"][..], &run].concat()),
            (0, 1128)
        );
        let both = ["--cpus", "2", "--memory", "1G"];
        assert_eq!(root.expected(&[&both[..], &run].concat()), (0, 0));
        // One that asked to run alone keeps that, though its runs count.
        let alone = [&["--alone"][..], &run].concat();
        assert_eq!(root.expected(&alone), (0, 0));
        assert_eq!(
            file(&root.0, &submission(&alone)),
            file(&root.0, &submission(&run))
        );
        // Repeating a pass changes nothing, and old runs are forgotten.
        let file = file(&root.0, &submission(&run));
        let before = fs::read_to_string(&file).unwrap();
        learn(&root.0, "q-00000000000000000002").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
        for number in 3..13 {
            root.finish(number, &run, &used(3, 40));
        }
        assert_eq!(root.expected(&run), (1, 178));
        assert_eq!(runs(&file).len(), RUNS);
        fs::File::options()
            .write(true)
            .open(&file)
            .and_then(|file| file.set_modified(std::time::UNIX_EPOCH))
            .unwrap();
        expire(&root.0).unwrap();
        assert_eq!(root.expected(&run), (0, 0));
    }

    #[test]
    fn disk_space_is_expected_whatever_else_a_job_requests() {
        let root = Root::new("disk");
        let run = ["--", "render", "a"];
        let disk = |mib| [&used(100, 400)[..], &[("disk_bytes", mib * MIB)]].concat();
        root.finish(1, &run, &disk(4000));
        root.finish(2, &run, &disk(2000));
        let expected = |args: &[&str], run: &[&str]| {
            let mut job = submission(&[args, run].concat());
            expect(&root.0, &mut job);
            (job.request.expected_disk / MIB, job.request.expected_memory)
        };
        assert_eq!(expected(&[], &run), (5000, 628 * MIB));
        assert_eq!(
            expected(&["--cpus", "2", "--memory", "1G"], &run),
            (5000, 0)
        );
        assert_eq!(expected(&["--alone"], &run).0, 5000);
        assert_eq!(expected(&["--disk", "1G"], &run), (0, 628 * MIB));
        assert_eq!(expected(&[], &["--", "render", "b"]), (0, 0));
        // Runs from before this say nothing about it.
        assert_eq!(Run::parse("q 1 2 3").unwrap().disk, None);
        let line = "q 1 2 - 4";
        let parsed = Run::parse(line).unwrap();
        assert_eq!((parsed.vram, parsed.disk), (None, Some(4)));
        assert_eq!(parsed.to_string(), line);
        assert_eq!(Run::parse("q 1 2").unwrap().to_string(), "q 1 2");
    }

    #[test]
    fn vram_is_expected_apart_from_memory() {
        let root = Root::new("vram");
        let train = ["--gpu", "--", "train"];
        let vram = |mib| [&used(100, 400)[..], &[("peak_vram_bytes", mib * MIB)]].concat();
        root.finish(1, &train, &vram(3000));
        root.finish(2, &train, &vram(5000));
        let request = |args: &[&str]| {
            let mut job = submission(args);
            expect(&root.0, &mut job);
            queue::decode(&job.encode()).unwrap().request
        };
        let sized = request(&train);
        assert_eq!(sized.expected_memory, 628 * MIB);
        assert_eq!(sized.expected_vram, 5000 * MIB);
        assert_eq!(sized.host_memory(), 5628 * MIB);
        assert_eq!(
            sized.expectation(),
            format!("1 {} {}", 628 * MIB, 5000 * MIB)
        );
        // It is no request, so any GPU will do, and an idle worker too.
        assert_eq!((sized.vram, sized.requested().host_memory()), (0, 0));
        // Requests win.
        let asked = request(&["--vram", "2G", "--", "train"]);
        assert_eq!((asked.expected_vram, asked.host_memory()), (0, 2676 * MIB));
        let both = [&["--cpus", "1", "--memory", "1G"][..], &train].concat();
        assert_eq!(request(&both).host_memory(), 1 << 30);
        // Lines from before this tell no VRAM.
        let line = format!("x 100 {}", 40 * MIB);
        let run = Run::parse(&line).unwrap();
        assert_eq!((run.memory, run.vram), (Some(40 * MIB), None));
        assert_eq!(run.to_string(), line);
        let run = Run {
            vram: Some(7),
            ..run
        };
        assert_eq!(Run::parse(&run.to_string()), Some(run));
    }

    #[test]
    fn a_sweep_tells_how_much_vram_the_next_needs() {
        let root = Root::new("sweep-vram");
        let finish = |number, args: &[&str], vram: u64| {
            let records = [&used(100, 400)[..], &[("peak_vram_bytes", vram * MIB)]].concat();
            root.finish(number, args, &records);
        };
        let request = |args: &[&str]| {
            let mut job = submission(args);
            expect(&root.0, &mut job);
            job.request
        };
        let train = |seed| ["--gpu", "--", "train", "--seed", seed];
        finish(1, &train("1"), 4000);
        finish(2, &train("2"), 4400);
        assert_eq!(request(&train("3")), submission(&train("3")).request);
        finish(3, &train("3"), 4200);
        let next = request(&train("4"));
        assert_eq!(next.expected_memory, 628 * MIB);
        assert_eq!(next.expected_vram, 5628 * MIB);
        // Its own runs come first here too.
        assert_eq!(request(&train("1")).expected_vram, 4000 * MIB);
        // Memory that agrees is not enough if VRAM grows.
        let batch = |size| ["--gpu", "--", "train", "--batch", size];
        for (number, size, vram) in [(4, "8", 100), (5, "16", 200), (6, "24", 400)] {
            finish(number, &batch(size), vram);
        }
        let next = batch("32");
        assert_eq!(request(&next), submission(&next).request);
        // A request settles it, and so does a run of its own.
        let asked = [&["--vram", "2G"][..], &next].concat();
        assert_eq!(request(&asked).expected_memory, 628 * MIB);
        root.finish(7, &next, &used(100, 400));
        assert_eq!(request(&next).expected_memory, 628 * MIB);
    }

    #[test]
    fn runs_that_differ_only_in_numbers_tell_what_the_next_needs() {
        let root = Root::new("sweep");
        let run = |seed: &str| {
            let args = ["--", "./sim2", "--seed", seed];
            args.map(str::to_owned)
        };
        let expected = |args: &[String]| {
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            root.expected(&args)
        };
        let finish = |number, seed: &str, records: &[(&str, u64)]| {
            let run = run(seed);
            root.finish(number, &run.each_ref().map(String::as_str), records);
        };
        finish(1, "1", &used(100, 400));
        finish(2, "2", &used(190, 500));
        assert_eq!(expected(&run("3")), (0, 0));
        finish(3, "3", &used(90, 440));
        assert_eq!(expected(&run("4")), (2, 753));
        assert_eq!(expected(&run("40")), (0, 0));
        // A command that has run goes by its own runs.
        assert_eq!(expected(&run("1")), (1, 628));
        // Repeating a pass adds nothing.
        let (file, _) = similar(&root.0, &submission(&["--", "./sim2", "--seed", "9"])).unwrap();
        learn(&root.0, "q-00000000000000000002").unwrap();
        assert_eq!(similar_runs(&file).len(), 3);
        // Another program, or other work, tells nothing.
        assert_eq!(root.expected(&["--", "./sim3", "--seed", "4"]), (0, 0));
        assert_eq!(
            root.expected(&["--threads", "2", "--", "./sim2", "--seed", "4"]),
            (0, 0)
        );
        // Once the sizes differ, each runs alone again.
        finish(4, "4", &used(100, 900));
        assert_eq!(expected(&run("5")), (0, 0));
        assert_eq!(expected(&run("4")), (1, 1253));
        // A command that is often repeated leaves the others in place.
        for number in 5..5 + SIMILAR as u32 {
            finish(number, "1", &used(100, 400));
        }
        let runs = similar_runs(&file);
        assert_eq!(runs.len(), 3 + REPEATS);
        assert!(runs.last().unwrap().1.id.ends_with("68"));
        // A script full of numbers is no sweep.
        let script = "1 ".repeat(NUMBERS + 1);
        assert!(similar(&root.0, &submission(&["--", "sh", "-c", &script])).is_none());
        fs::File::options()
            .write(true)
            .open(&file)
            .and_then(|file| file.set_modified(std::time::UNIX_EPOCH))
            .unwrap();
        expire(&root.0).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn only_runs_that_show_what_a_job_needs_count() {
        let root = Root::new("unfit");
        // A failed job may have stopped early.
        let dir = root.0.join("q-00000000000000000001");
        fs::create_dir(&dir).unwrap();
        let job = submission(&["--", "a"]);
        for (name, value) in used(100, 40) {
            fs::write(dir.join(name), value.to_string()).unwrap();
        }
        fs::write(dir.join("result"), "failed (exit status: 1)").unwrap();
        assert_eq!(Run::read(&dir, "x", &job), None);
        // An older worker, or one without cgroups, measures too little.
        root.finish(2, &["--", "b"], &[("runtime_ms", 60_000)]);
        assert_eq!(root.expected(&["--", "b"]), (0, 0));
        root.finish(
            3,
            &["--", "b"],
            &[("runtime_ms", 60_000), ("peak_held_bytes", MIB)],
        );
        assert_eq!(root.expected(&["--", "b"]), (0, 0));
        // --cpus limits what a job can use, but --memory only what it may.
        let capped = ["--cpus", "1", "--memory", "1G", "--", "c"];
        root.finish(4, &capped, &used(100, 400));
        assert_eq!(root.expected(&["--", "c"]), (0, 0));
        assert_eq!(root.expected(&["--cpus", "3", "--", "c"]), (0, 628));
        // Neither does a run that others kept from the CPU tell how much it
        // wants, unless that was brief.
        let starved = |ms| [&used(100, 400)[..], &[("cpu_starved_ms", ms)]].concat();
        root.finish(6, &["--", "e"], &starved(20_000));
        assert_eq!(root.expected(&["--", "e"]), (0, 0));
        assert_eq!(root.expected(&["--cpus", "3", "--", "e"]), (0, 628));
        root.finish(7, &["--", "e"], &starved(10_000));
        assert_eq!(root.expected(&["--", "e"]), (1, 628));
        // A sample every second says little about a short job.
        let brief = [
            ("runtime_ms", 900),
            ("peak_cpu_percent", 80),
            ("peak_held_bytes", 0),
            ("peak_bytes", 400 * MIB),
        ];
        root.finish(5, &["--", "d"], &brief);
        assert_eq!(root.expected(&["--", "d"]), (1, 628));
    }

    #[test]
    fn a_rebuilt_program_is_the_same_command() {
        let old = "/nix/store/0c4bn4jrz7rg4bvv9jpnyvyqm9l5a0aq-sim-1.0/bin/sim";
        let new = "--with=/nix/store/1c4bn4jrz7rg4bvv9jpnyvyqm9l5a0aq-sim-1.0/bin/sim";
        let name = |arg: &str| String::from_utf8(unhashed(arg.as_bytes())).unwrap();
        assert_eq!(name(old), "/nix/store/sim-1.0/bin/sim");
        assert_eq!(name(new), "--with=/nix/store/sim-1.0/bin/sim");
        for arg in ["/nix/store/short-name", "/nix/store/", "plain é", ""] {
            assert_eq!(name(arg), arg);
        }
        let root = Path::new("/");
        let key = |args: &[&str]| file(root, &submission(args));
        assert_eq!(
            key(&["--", old]),
            key(&["--", &old.replacen("0c4b", "9z9z", 1)])
        );
        assert_ne!(key(&["--", "a", "b"]), key(&["--", "ab"]));
    }
}
