//! What `compute top` shows, as a stream of lines over SSH.
//!
//! A worker prints a report on itself and its unfinished jobs every few
//! seconds. The scheduler follows all workers over one connection each, adds
//! what it knows itself and passes everything on to the client over another.
//! Each line has a kind and fields that newer versions can add to, and a line
//! `end` completes a report.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::jobs::{self, read};
use crate::{pressure, queue, scheduler, select};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const PERIOD: Duration = Duration::from_secs(2);
/// How long a finished job stays in view.
const RECENT: Duration = Duration::from_secs(600);
/// How many jobs that wait for a worker, or have finished, to send. There can
/// be ten thousand.
const MOST: usize = 200;
/// The exit status of a worker that would go to sleep if nobody watched it.
const LEAVE: i32 = 3;
/// The longest value to send.
const LONGEST: usize = 500;

/// One line of a report.
pub type Fields = BTreeMap<String, String>;

pub fn encode<'a>(kind: &str, fields: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut line = kind.to_owned();
    for (name, value) in fields {
        if value.is_empty() {
            continue;
        }
        let value: String = (value.chars().take(LONGEST))
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        line += &format!("\t{name}={value}");
    }
    line
}

/// The kind and the fields of LINE.
pub fn decode(line: &str) -> (&str, Fields) {
    let mut parts = line.trim_end_matches('\n').split('\t');
    let kind = parts.next().unwrap_or_default();
    let fields = parts.filter_map(|part| part.split_once('='));
    let fields = fields.map(|(name, value)| (name.to_owned(), value.to_owned()));
    (kind, fields.collect())
}

/// Print REPORT's lines every few seconds for as long as anyone reads them,
/// or until it says that they are the last.
fn repeat(mut report: impl FnMut() -> Result<(Vec<String>, bool)>) -> Result<()> {
    loop {
        let (lines, last) = report()?;
        let mut lines = lines.join("\n");
        lines += "\nend\n";
        let mut out = io::stdout().lock();
        out.write_all(lines.as_bytes())?;
        out.flush()?;
        drop(out);
        if last {
            std::process::exit(LEAVE);
        }
        let next = Instant::now() + PERIOD;
        while Instant::now() < next {
            if jobs::reader_gone() {
                std::process::exit(jobs::READER_GONE);
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
}

/// `compute scheduler feed` or `compute worker feed`.
pub fn serve() -> Result<()> {
    let root = queue::root();
    if !queue::scheduling() {
        let start = Instant::now();
        return repeat(|| {
            // A connection keeps a worker that compute woke from going back
            // to sleep, so end it once no job is left.
            let last = crate::power::may_return(&root) && queue::backlog()?.0 == 0;
            Ok((worker(&root, start.elapsed())?, last))
        });
    }
    let workers: Vec<_> = scheduler::workers()?.into_iter().map(follow).collect();
    let mut known = HashMap::new();
    repeat(|| Ok((central(&root, &workers, &mut known)?, false)))
}

/// The job's own figures from its directory, wherever it is.
fn figures(dir: &Path) -> Vec<(&'static str, String)> {
    let held = read(dir, jobs::HELD);
    vec![
        ("runtime_ms", read(dir, "runtime_ms")),
        ("cpu_us", read(dir, "cpu_us")),
        (
            "memory",
            if held.is_empty() {
                read(dir, "memory_bytes")
            } else {
                held
            },
        ),
        ("progress", jobs::progress(dir)),
        ("restores", read(dir, "restores")),
    ]
}

fn line(kind: &str, fields: &[(&str, String)]) -> String {
    encode(kind, fields.iter().map(|(name, value)| (*name, &value[..])))
}

/// This worker's report, UPTIME after the first.
fn worker(root: &Path, uptime: Duration) -> Result<Vec<String>> {
    let (queued, paused, draining) = queue::backlog()?;
    let cause = queue::pause_cause(root);
    let state = select::label(
        queued,
        paused,
        cause.as_deref(),
        draining,
        crate::reboot::pending(root),
    );
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let memory = |name: &str| {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(name));
        let kib = line.and_then(|line| line.split_whitespace().next()?.parse::<u64>().ok());
        kib.map_or_else(String::new, |kib| (kib << 10).to_string())
    };
    let cpus = thread::available_parallelism().map_or(1, |n| n.get());
    let cpu = pressure::usage(Path::new("/sys/fs/cgroup"));
    let disk = crate::storage::available(root).ok();
    let text = |n: Option<u64>| n.map_or_else(String::new, |n| n.to_string());
    let mut host = vec![
        ("at", uptime.as_millis().to_string()),
        ("state", state),
        ("cpus", cpus.to_string()),
        ("cpu_us", text(cpu)),
        ("memory", memory("MemTotal:")),
        ("available", memory("MemAvailable:")),
        ("disk", text(disk)),
    ];
    // The monitor writes a dash for what it cannot read.
    if pressure::enabled() {
        let summary = pressure::summary();
        for name in ["gpu_pct", "gpu_w", "gpu_c", "cpu_w", "cpu_c"] {
            let value = summary.split_whitespace().find_map(|field| {
                let value = field.strip_prefix(name)?.strip_prefix('=')?;
                value.parse::<f64>().ok()
            });
            host.push((name, value.map_or_else(String::new, |n| n.to_string())));
        }
    }
    let mut lines = vec![line("host", &host)];
    for id in queue::ids(root)? {
        let dir = root.join(&id);
        if dir.join("result").exists() || !root.join("pending").join(&id).exists() {
            continue;
        }
        // The scheduler may be delivering it, or removing it again.
        let Ok(job) = queue::load(&dir) else {
            continue;
        };
        let (bytes, saved) = jobs::checkpoint(&dir);
        let mut fields = vec![
            ("id", id),
            ("phase", jobs::phase(&dir, job.request.gpu).to_owned()),
            ("status", jobs::state(&dir, job.request.gpu)),
            ("priority", read(&dir, "priority")),
            ("engine", job.engine().to_owned()),
        ];
        fields.extend(figures(&dir));
        if let Some(saved) = saved {
            // How long ago, since the reader's clock can differ.
            let age = saved.elapsed().unwrap_or_default().as_secs();
            fields.push(("saved", age.to_string()));
            fields.push(("image", bytes.to_string()));
        }
        lines.push(line("job", &fields));
    }
    Ok(lines)
}

/// What a worker last reported, or why there is nothing.
enum Link {
    Report(Report),
    Without(&'static str),
}

/// A worker that is being followed.
struct Followed {
    host: String,
    link: Mutex<Link>,
    /// The jobs that the scheduler has placed there, with what it last heard
    /// about each.
    placed: Mutex<HashSet<(String, String)>>,
}

#[derive(Default)]
struct Report {
    host: Fields,
    jobs: HashMap<String, Fields>,
}

/// Follow worker HOST from now on.
fn follow(host: String) -> Arc<Followed> {
    let followed = Arc::new(Followed {
        host,
        link: Mutex::new(Link::Without("connecting")),
        placed: Mutex::default(),
    });
    let shared = followed.clone();
    thread::spawn(move || {
        let mut delay = 2;
        loop {
            let set = |link| *shared.link.lock().unwrap() = link;
            let mut heard = false;
            let before = shared.placed.lock().unwrap().clone();
            let status = listen(&shared.host, |report| {
                heard = true;
                set(Link::Report(report));
            });
            if matches!(status, Ok(Some(LEAVE))) {
                set(Link::Without("left alone to sleep"));
                // A finished job stays placed until the scheduler collects it,
                // so only news of one is a reason to look again.
                loop {
                    thread::sleep(PERIOD);
                    if !shared.placed.lock().unwrap().is_subset(&before) {
                        break;
                    }
                }
                continue;
            }
            // SSH itself fails with 255. A worker from before this refuses
            // the command, and asking often could keep it from its sleep.
            let refused = !heard && !matches!(status, Ok(Some(255)) | Err(_));
            set(Link::Without(if refused {
                "no live view"
            } else {
                "unreachable"
            }));
            delay = match (heard, refused) {
                (true, _) => 2,
                (_, true) => 600,
                _ => (delay * 2).min(30),
            };
            thread::sleep(Duration::from_secs(delay));
        }
    });
    followed
}

/// Pass on each report from HOST until the connection ends, and return the
/// exit status.
fn listen(host: &str, mut heard: impl FnMut(Report)) -> io::Result<Option<i32>> {
    // Notice a worker that has gone to sleep.
    let alive = ["ServerAliveInterval=5", "ServerAliveCountMax=2"];
    let mut ssh = scheduler::ssh_with(host, &alive)
        .args(["worker", "feed"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let output = BufReader::new(ssh.stdout.take().unwrap());
    let mut report = Report::default();
    // A connection that breaks can cut a line short, and no `end` follows.
    for text in output.lines().map_while(io::Result::ok) {
        let (kind, fields) = decode(&text);
        match kind {
            "host" => report.host = fields,
            "job" => {
                if let Some(id) = fields.get("id") {
                    report.jobs.insert(id.clone(), fields);
                }
            }
            "end" => heard(std::mem::take(&mut report)),
            _ => {}
        }
    }
    Ok(ssh.wait()?.code())
}

/// What stays the same about a job.
#[derive(Clone)]
struct Job {
    name: String,
    description: String,
    engine: &'static str,
    gpu: bool,
}

fn job(dir: &Path) -> Option<Job> {
    let job = queue::decode(&queue::read_job_file(&dir.join("command")).ok()?).ok()?;
    Some(Job {
        name: crate::events::title(&job),
        engine: job.engine(),
        description: job.meta.description,
        gpu: job.request.gpu,
    })
}

/// The scheduler's report. KNOWN keeps the jobs that it has read.
fn central(
    root: &Path,
    workers: &[Arc<Followed>],
    known: &mut HashMap<String, Job>,
) -> Result<Vec<String>> {
    let now = SystemTime::now();
    let paused = u8::from(queue::paused(root)).to_string();
    let mut lines = vec![line("scheduler", &[("paused", paused)])];
    let mut live = HashMap::new();
    for worker in workers {
        let host = &worker.host;
        let mut fields = Fields::from([("name".to_owned(), host.clone())]);
        match &*worker.link.lock().unwrap() {
            Link::Without(why) => {
                fields.insert("state".into(), (*why).into());
            }
            Link::Report(report) => {
                fields.extend(report.host.clone());
                for (id, job) in &report.jobs {
                    live.insert(id.clone(), (host.clone(), job.clone()));
                }
            }
        }
        lines.push(encode(
            "worker",
            fields.iter().map(|(name, value)| (&name[..], &value[..])),
        ));
    }
    let (mut placed, mut waiting, mut finished) = (Vec::new(), Vec::new(), Vec::new());
    for id in queue::ids(root)? {
        let dir = root.join(&id);
        if let Ok(result) = dir.join("result").metadata() {
            let ended = result.modified().unwrap_or(UNIX_EPOCH);
            if now.duration_since(ended).unwrap_or_default() < RECENT {
                finished.push((std::cmp::Reverse(ended), id));
            }
        } else if !dir.join("route").exists() {
            // Being submitted.
        } else if dir.join("assigned").exists() {
            placed.push(id);
        } else {
            waiting.push((queue::rank(&dir), id));
        }
    }
    waiting.sort();
    finished.sort();
    for worker in workers {
        let on = |id: &&String| jobs::host(&root.join(id)) == worker.host;
        let news = |id: &String| (id.clone(), read(&root.join(id), "progress"));
        *worker.placed.lock().unwrap() = placed.iter().filter(on).map(news).collect();
    }
    let more = waiting.len().saturating_sub(MOST);
    let shown: Vec<_> = placed
        .into_iter()
        .chain(waiting.into_iter().map(|(_, id)| id).take(MOST))
        .chain(finished.into_iter().map(|(_, id)| id).take(MOST))
        .collect();
    known.retain(|id, _| shown.contains(id));
    for id in shown {
        let dir = root.join(&id);
        if !known.contains_key(&id) {
            // Someone may have cleaned it meanwhile.
            let Some(job) = job(&dir) else { continue };
            known.insert(id.clone(), job);
        }
        let job = &known[&id];
        let mut fields: Fields = [
            ("id", id.clone()),
            ("name", job.name.clone()),
            ("description", job.description.clone()),
            // A worker may change it, which the result shows too.
            (
                "engine",
                queue::engine(&dir).unwrap_or(job.engine).to_owned(),
            ),
            ("host", jobs::host(&dir)),
            ("priority", read(&dir, "priority")),
            ("phase", jobs::phase(&dir, job.gpu).to_owned()),
            ("status", jobs::state(&dir, job.gpu)),
        ]
        .into_iter()
        .chain(figures(&dir))
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
        // Its worker knows better until the result is here.
        if let Some((host, job)) = live.remove(&id)
            && !dir.join("result").exists()
            && fields["host"] == host
        {
            fields.extend(job);
        }
        lines.push(encode(
            "job",
            fields.iter().map(|(name, value)| (&name[..], &value[..])),
        ));
    }
    if more > 0 {
        lines.push(line("more", &[("waiting", more.to_string())]));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_carries_any_text() {
        let name = "a=b\tc\nd \u{1b}[31m é";
        let line = encode("job", [("name", name), ("host", ""), ("id", "q-1")]);
        assert_eq!(line.lines().count(), 1);
        let (kind, fields) = decode(&line);
        assert_eq!(kind, "job");
        assert_eq!(fields["name"], "a=b c d  [31m é");
        assert_eq!(fields.len(), 2);
        assert_eq!(decode("end\n"), ("end", Fields::new()));
        let long = encode("job", [("name", &"x".repeat(9999)[..])]);
        assert_eq!(decode(&long).1["name"].len(), LONGEST);
    }

    #[test]
    fn a_worker_knows_its_jobs_better_than_the_scheduler() {
        let root = std::env::temp_dir().join(format!("compute-feed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let id = |n: u32| format!("q-{n:020}");
        let job = |n, files: &[(&str, &str)]| {
            let dir = root.join(id(n));
            fs::create_dir(&dir).unwrap();
            let args = ["--name", "sim", "--no-checkpoint", "--", "true"];
            let args = args.map(std::ffi::OsString::from);
            let job = queue::submit("submit", &args).unwrap().job;
            fs::write(dir.join("command"), job.encode()).unwrap();
            for (name, data) in files {
                fs::write(dir.join(name), data).unwrap();
            }
        };
        let route = ("route", "auto 0");
        let assigned = ("assigned", "server key");
        let told = ("progress", "queued");
        job(1, &[route, assigned, told]);
        job(2, &[route, assigned, told]);
        job(3, &[route, ("priority", "low")]);
        job(4, &[route, ("priority", "high")]);
        let changed = (queue::ENGINE, "criu\nit is static");
        let result = ("result", "completed");
        job(5, &[assigned, result, ("runtime_ms", "7"), changed]);
        // Not submitted completely.
        job(6, &[]);
        let live = |n: u32| {
            let fields = [
                ("id", &id(n)[..]),
                ("phase", "running"),
                ("runtime_ms", "9"),
            ];
            (id(n), decode(&encode("job", fields)).1)
        };
        let report = Report {
            host: Fields::from([("cpus".into(), "4".into())]),
            jobs: HashMap::from([live(1), live(5)]),
        };
        let workers = [
            ("server", Link::Report(report)),
            ("desktop", Link::Without("unreachable")),
        ]
        .map(|(host, link)| {
            Arc::new(Followed {
                host: host.to_owned(),
                link: Mutex::new(link),
                placed: Mutex::default(),
            })
        });
        let lines = central(&root, &workers, &mut HashMap::new()).unwrap();
        fs::remove_dir_all(&root).unwrap();
        let placed = workers.each_ref().map(|w| w.placed.lock().unwrap().clone());
        let queued = [1, 2].map(|n| (id(n), "queued".to_owned()));
        assert_eq!(placed, [HashSet::from(queued), HashSet::new()]);
        let of = |wanted: &str| {
            let lines = lines.iter().map(|line| decode(line));
            let fields = lines.filter(|(kind, _)| *kind == wanted);
            fields.map(|(_, fields)| fields).collect::<Vec<_>>()
        };
        let hosts = of("worker");
        assert_eq!(
            (&hosts[0]["name"][..], &hosts[0]["cpus"][..]),
            ("server", "4")
        );
        assert_eq!(hosts[1]["state"], "unreachable");
        let jobs = of("job");
        let order: Vec<_> = jobs.iter().map(|job| job["id"].clone()).collect();
        assert_eq!(order, [1, 2, 4, 3, 5].map(id));
        assert_eq!(jobs[0]["phase"], "running");
        assert_eq!(jobs[0]["name"], "sim");
        assert_eq!(
            (&jobs[1]["engine"][..], &jobs[4]["engine"][..]),
            ("none", "criu")
        );
        assert_eq!(jobs[4]["phase"], "completed");
        assert_eq!(jobs[4]["runtime_ms"], "7");
    }
}
