//! What happened to jobs and workers, for anyone who wants to know.
//!
//! The scheduler publishes each event as a file of `name=value` lines, named
//! after its time, in a directory of its state. The names order the events, so
//! a reader needs only the last one it saw to go on from there, and events
//! outlive their jobs. `compute events --exec` runs a command for each, on the
//! client. What that does, such as showing a desktop notification, is not
//! compute's concern.
use crate::faults::{CALM, Fault, LASTING};
use crate::jobs::{self, quote, read};
use crate::queue::{self, Submission, publish};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Where the scheduler keeps its events, below its state directory.
const EVENTS: &str = "events";
/// Marks a finished job whose event is recorded.
const ANNOUNCED: &str = "announced";
/// Names the last run of an unfinished job's checkpoint errors that has an
/// event.
const FAULTED: &str = "announced_fault";
/// Marks an element whose checkpoints fail, if its array asks for
/// notifications, and says for how long they had when the last one did. It
/// stays if the element ends like that.
const FAILING: &str = "checkpoints_failing";
/// Holds a file for each such array with what `Told` says of it.
const FAULTED_ARRAYS: &str = "faulted_arrays";
/// Holds a file for each worker that did not answer when last asked about a
/// job it holds. The file says so once an event has.
const UNREACHABLE: &str = "unreachable";
/// How long a worker may be out of reach before that is worth an event. A
/// reboot takes less.
const LOST: Duration = Duration::from_secs(300);
/// How long the scheduler keeps events.
const RETENTION: Duration = Duration::from_secs(30 * 86400);

fn is_cursor(name: &str) -> bool {
    name.len() == 20 && name.bytes().all(|b| b.is_ascii_digit())
}

/// The names of the events in DIR after CURSOR, oldest first.
fn after(dir: &Path, cursor: &str) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut names = Vec::new();
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if is_cursor(&name) && name.as_str() > cursor {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn cursor(nanos: u128) -> String {
    format!("{nanos:020}")
}

/// The scheduler's events, locked to record more. A dispatch pass and a cancel
/// can do so at once, and a reader that has seen the later of two would miss
/// the other.
struct Log {
    dir: PathBuf,
    _lock: File,
}

impl Log {
    /// Lock the events under ROOT, once nobody else holds them.
    fn open(root: &Path) -> Result<Self> {
        let dir = root.join(EVENTS);
        fs::create_dir_all(&dir)?;
        let lock = File::open(&dir)?;
        lock.lock()?;
        Ok(Self { dir, _lock: lock })
    }
}

/// An event about to be recorded.
struct Event {
    kind: &'static str,
    /// Whether someone asked to be told.
    notify: bool,
    title: String,
    text: String,
    /// What else a command may want to know, one line each.
    fields: Vec<(&'static str, String)>,
    /// The same for programs, as the names and values of JSON members.
    details: Vec<(&'static str, String)>,
}

impl Event {
    fn record(self, log: &Log) -> Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        // Readers would miss an event before one they have seen, even if the
        // clock went back.
        let newest = after(&log.dir, "")?.pop();
        let newest = newest.map_or(Ok(0), |name| name.parse::<u128>())?;
        let cursor = cursor(now.as_nanos().max(newest + 1));
        let time = now.as_secs().to_string();
        let (title, text) = (line(&self.title), line(&self.text));
        let mut out = String::new();
        for (name, value) in [
            ("event", self.kind),
            ("time", &time),
            ("notify", if self.notify { "1" } else { "0" }),
            ("title", &title),
            ("text", &text),
        ]
        .into_iter()
        .chain(self.fields.iter().map(|(name, value)| (*name, &value[..])))
        {
            out += &format!("{name}={}\n", line(value));
        }
        let details = self.details.iter();
        let details: String = details.map(|(k, v)| format!(",\"{k}\":{v}")).collect();
        out += &format!(
            "json={{\"event\":{},\"cursor\":{},\"time\":{time},\"notify\":{},\"title\":{},\"text\":{}{details}}}\n",
            quote(self.kind),
            quote(&cursor),
            self.notify,
            quote(&title),
            quote(&text),
        );
        Ok(publish(&log.dir, &cursor, out.as_bytes())?)
    }
}

/// S on one line, without anything a terminal would act on.
fn line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// What to call JOB: its name, or else the start of its command.
fn label(job: &Submission) -> String {
    label_with(job, &job.args)
}

/// What to call JOB's array. The commands of a sweep differ, so without a name
/// it goes by the words that they share.
fn array_label(root: &Path, job: &Submission) -> Result<String> {
    let mut shared: Vec<_> = job.args.iter().map(Some).collect();
    if job.meta.name.is_empty() {
        for id in elements(job)? {
            let Ok(other) = submission(&root.join(id)) else {
                continue;
            };
            for (word, theirs) in shared.iter_mut().zip(&other.args) {
                *word = word.filter(|word| *word == theirs);
            }
        }
    }
    let shared: Vec<_> = shared.into_iter().flatten().cloned().collect();
    Ok(match label_with(job, &shared) {
        label if label.is_empty() => "a sweep".into(),
        label => label,
    })
}

/// What to call JOB if its command is ARGS.
fn label_with(job: &Submission, args: &[OsString]) -> String {
    const LONGEST: usize = 48;
    let mut label = if job.meta.name.is_empty() {
        let words: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
        words.join(" ")
    } else {
        job.meta.name.clone()
    };
    if label.chars().count() > LONGEST {
        label = label.chars().take(LONGEST - 1).collect();
        label.push('…');
    }
    label
}

/// The same, with the index of an array's element.
pub fn title(job: &Submission) -> String {
    match job.meta.index {
        Some(index) => format!("{}[{index}]", label(job)),
        None => label(job),
    }
}

/// The IDs of the elements of JOB's array.
fn elements(job: &Submission) -> Result<impl Iterator<Item = String> + Clone> {
    let first = job.meta.group.strip_prefix("q-").ok_or("invalid array")?;
    let first: u128 = first.parse()?;
    Ok((0..u128::from(job.meta.count)).map(move |i| format!("q-{:020}", first + i)))
}

/// MS milliseconds in words.
pub fn span(ms: u64) -> String {
    match ms / 1000 {
        s @ 0..60 => format!("{s}s"),
        s @ 60..3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3600, s % 3600 / 60),
    }
}

fn submission(dir: &Path) -> Result<Submission> {
    queue::decode(&queue::read_job_file(&dir.join("command"))?)
}

/// Record once that job ID under ROOT has finished, and that its array has
/// once no other element is left. An element asks for no notification of
/// its own, since its array does.
pub fn finished(root: &Path, id: &str) -> Result<()> {
    let dir = root.join(id);
    if dir.join(ANNOUNCED).exists() {
        return Ok(());
    }
    // Two elements that end at once would each wait for the other, and nobody
    // would announce their array.
    let log = Log::open(root)?;
    let job = submission(&dir)?;
    let state = jobs::phase(&dir, false);
    let result = read(&dir, "result");
    let host = jobs::host(&dir);
    let element = !job.meta.group.is_empty();
    let outcome = match state {
        "completed" => "completed",
        "failed_to_start" => "could not start",
        "timed_out" => "timed out",
        "interrupted" => "was interrupted",
        "cancelled" => "was cancelled",
        "dependency_failed" => "did not run",
        _ => "failed",
    };
    let mut text = Vec::new();
    if !matches!(state, "completed" | "cancelled" | "timed_out") {
        text.push(result.clone());
    }
    if !host.is_empty() {
        text.push(format!("on {host}"));
    }
    if let Ok(ms @ 1..) = read(&dir, "runtime_ms").trim().parse() {
        text.push(format!("after {}", span(ms)));
    }
    text.push(id.to_owned());
    Event {
        kind: "finished",
        // Whoever cancelled the job knows.
        notify: job.meta.notify && !element && state != "cancelled",
        title: format!("{} {outcome}", title(&job)),
        text: text.join(", "),
        fields: vec![
            ("job", id.to_owned()),
            ("name", job.meta.name.clone()),
            ("host", host),
            ("state", state.to_owned()),
            ("result", result),
        ],
        details: vec![("job", jobs::record(&dir, id)?)],
    }
    .record(&log)?;
    // Announce the array first. A crash can then repeat an event, but not
    // lose one.
    if element {
        array(root, id, &job, &log)?;
    }
    Ok(publish(&dir, ANNOUNCED, b"")?)
}

/// What the notifications of an array have told about its checkpoint errors.
/// The times are in milliseconds since the epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Told {
    /// When the last notification was, or 0 once most of the elements that
    /// it told of save checkpoints again.
    at: u64,
    /// How many elements' checkpoints failed then or soon after.
    known: usize,
    /// Since when at least twice as many have failed, or 0.
    more: u64,
    /// When a checkpoint last failed.
    last: u64,
}

impl Told {
    fn read(text: &str) -> Option<Self> {
        let mut parts = text.split(' ');
        Some(Self {
            at: parts.next()?.parse().ok()?,
            known: parts.next()?.parse().ok()?,
            more: parts.next()?.parse().ok()?,
            last: parts.next()?.parse().ok()?,
        })
    }

    /// What follows an error at NOW, when the checkpoints of FAILING elements
    /// fail after those of BEFORE. If `at` is new, it asks for a notification.
    ///
    /// One notification covers the elements that begin to fail within three
    /// hours. Later ones are news once at least twice as many fail. That has
    /// to last, unless there were no errors for a while, since errors can
    /// come and go for days. The number that is known falls with those that
    /// fail, or a second full disk would go unnoticed.
    fn next(self, now: u64, before: usize, failing: usize) -> Self {
        let passed =
            |since: u64, time: Duration| u128::from(now.saturating_sub(since)) >= time.as_millis();
        let mut told = Self { last: now, ..self };
        if before * 2 <= told.known {
            told.known = before;
            told.at = 0;
        }
        if !passed(told.at, LASTING) {
            told.known = told.known.max(failing);
            return told;
        }
        if failing < told.known * 2 {
            told.more = 0;
            return told;
        }
        if told.more == 0 || before < (told.known * 2).max(1) {
            told.more = now;
        }
        if passed(told.more, LASTING) || (before == 0 && passed(self.last, CALM)) {
            (told.at, told.known, told.more) = (now, failing, 0);
        }
        told
    }
}

impl std::fmt::Display for Told {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} {} {}", self.at, self.known, self.more, self.last)
    }
}

/// Record that a checkpoint of unfinished job ID under ROOT failed, once for
/// each run of faults.
///
/// What fails a checkpoint of one element of an array often fails those of
/// the others, so the array as a whole decides which errors ask for a
/// notification.
pub fn checkpoint_error(root: &Path, id: &str, fault: &Fault) -> Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    checkpoint_error_at(root, id, fault, now.as_millis() as u64)
}

fn checkpoint_error_at(root: &Path, id: &str, fault: &Fault, now: u64) -> Result<()> {
    let dir = root.join(id);
    let run = fault.since.to_string();
    let new = read(&dir, FAULTED) != run;
    let marker = dir.join(FAILING);
    if fault.failing.is_none() && marker.exists() {
        fs::remove_file(&marker)?;
    }
    let lasted = fault.failing.map(|lasted| lasted.to_string());
    // Polls repeat the last error until there is another.
    if !new && lasted.as_ref().is_none_or(|l| *l == read(&dir, FAILING)) {
        return Ok(());
    }
    let job = submission(&dir)?;
    let mut notify = job.meta.notify;
    let mut others = 0;
    // Only an array that wants a notification needs to know more.
    let array = if notify && !job.meta.group.is_empty() {
        let (running, ended) = others_fail(root, id, &job, now)?;
        let before = running + ended + usize::from(marker.exists());
        let arrays = root.join(FAULTED_ARRAYS);
        let last = Told::read(&read(&arrays, &job.meta.group)).unwrap_or_default();
        let told = last.next(now, before, running + 1);
        notify = told.at != 0 && told.at != last.at;
        others = running;
        Some((arrays, told))
    } else {
        None
    };
    if new || (array.is_some() && notify) {
        let what = if new {
            "had a checkpoint error"
        } else {
            "still saves no checkpoints"
        };
        let host = jobs::host(&dir);
        let mut text = vec![fault.why.clone()];
        if !host.is_empty() {
            text.push(format!("on {host}"));
        }
        if notify && others > 0 {
            text.push(match others {
                1 => "1 other element fails too".to_owned(),
                _ => format!("{others} other elements fail too"),
            });
        }
        text.push(id.to_owned());
        Event {
            kind: "checkpoint-error",
            notify,
            title: format!("{} {what}", title(&job)),
            text: text.join(", "),
            fields: vec![
                ("job", id.to_owned()),
                ("name", job.meta.name.clone()),
                ("host", host),
                ("error", fault.why.clone()),
            ],
            details: vec![
                ("error", quote(&fault.why)),
                ("job", jobs::record(&dir, id)?),
            ],
        }
        .record(&Log::open(root)?)?;
    }
    if let Some((arrays, told)) = array {
        if !arrays.is_dir() {
            fs::create_dir(&arrays)?;
        }
        publish(&arrays, &job.meta.group, told.to_string().as_bytes())?;
        if let Some(lasted) = lasted {
            publish(&dir, FAILING, lasted.as_bytes())?;
        }
    }
    if new {
        publish(&dir, FAULTED, run.as_bytes())?;
    }
    Ok(())
}

/// How many elements of JOB's array other than ID have checkpoints that fail
/// at NOW, and how many ended a while ago after theirs had long failed. The
/// next elements often fail like those, but have yet to take their first
/// checkpoint. An element that ends soon after an error says nothing of the
/// others.
fn others_fail(root: &Path, id: &str, job: &Submission, now: u64) -> Result<(usize, usize)> {
    let (mut running, mut ended) = (0, 0);
    for other in elements(job)?.filter(|other| other != id) {
        let dir = root.join(other);
        let Ok(lasted) = read(&dir, FAILING).parse() else {
            continue;
        };
        let end = dir.join("result").metadata().and_then(|m| m.modified());
        match end.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
            None => running += 1,
            Some(end) => {
                let since = Duration::from_millis(now).saturating_sub(end);
                ended += usize::from(Duration::from_millis(lasted) >= LASTING && since < CALM);
            }
        }
    }
    Ok((running, ended))
}

/// Record that the array of JOB has finished, unless an element other than
/// LAST is still to be announced.
fn array(root: &Path, last: &str, job: &Submission, log: &Log) -> Result<()> {
    let group = &job.meta.group;
    let elements = elements(job)?.map(|id| (root.join(&id), id == last));
    // Only a finished job can have been removed, perhaps just now, so look for
    // the directory last.
    if elements
        .clone()
        .any(|(dir, last)| !last && !dir.join(ANNOUNCED).exists() && dir.exists())
    {
        return Ok(());
    }
    let (mut completed, mut cancelled, mut failed, mut removed) = (0, 0, 0, 0);
    for (dir, _) in elements {
        let number = if !dir.exists() {
            &mut removed
        } else {
            match jobs::phase(&dir, false) {
                "completed" => &mut completed,
                "cancelled" => &mut cancelled,
                _ => &mut failed,
            }
        };
        *number += 1;
    }
    let count = job.meta.count;
    let mut text = Vec::new();
    for (number, what) in [
        (completed, "completed"),
        (failed, "failed"),
        (cancelled, "cancelled"),
        (removed, "already removed"),
    ] {
        if number > 0 {
            text.push(format!("{number} {what}"));
        }
    }
    text.push(group.clone());
    let (state, title) = match (failed, cancelled) {
        (0, 0) => ("completed", "completed".to_owned()),
        (0, n) if n == count => ("cancelled", "was cancelled".to_owned()),
        (0, _) => ("cancelled", "was cancelled in part".to_owned()),
        _ => (
            "failed",
            format!("finished with {failed} of {count} failed"),
        ),
    };
    Event {
        kind: "array-finished",
        notify: job.meta.notify && cancelled < count,
        title: format!("{} {title}", array_label(root, job)?),
        text: text.join(", "),
        fields: vec![
            ("array", group.clone()),
            ("name", job.meta.name.clone()),
            ("state", state.to_owned()),
        ],
        details: vec![(
            "array",
            format!(
                "{{\"id\":{},\"name\":{},\"count\":{count},\"completed\":{completed},\
                 \"failed\":{failed},\"cancelled\":{cancelled},\"removed\":{removed}}}",
                quote(group),
                quote(&job.meta.name),
            ),
        )],
    }
    .record(log)
}

/// Which workers hold unfinished jobs, and whether they answered during a
/// dispatch pass.
#[derive(Default)]
pub struct Contact(BTreeMap<String, Holder>);

#[derive(Default)]
struct Holder {
    jobs: Vec<String>,
    /// Unknown if the pass did not get to ask.
    answered: Option<bool>,
}

impl Contact {
    pub fn holds(&mut self, host: &str, id: &str) {
        let holder = self.0.entry(host.to_owned()).or_default();
        holder.jobs.push(id.to_owned());
    }

    pub fn answered(&mut self, host: &str, answered: bool) {
        let holder = self.0.entry(host.to_owned()).or_default();
        holder.answered = Some(answered || holder.answered == Some(true));
    }

    /// Whether HOST has answered nothing in this pass, though it was asked.
    pub fn silent(&self, host: &str) -> bool {
        self.0.get(host).is_some_and(|h| h.answered == Some(false))
    }

    /// Record workers that have been out of reach for a while, and those
    /// that are back.
    pub fn settle(self, root: &Path) -> Result<()> {
        let dir = root.join(UNREACHABLE);
        if !dir.is_dir() {
            fs::create_dir(&dir)?;
        }
        for (host, holder) in &self.0 {
            let path = dir.join(host);
            let since = path.metadata().and_then(|m| m.modified()).ok();
            let told = read(&dir, host);
            match (holder.answered, since) {
                (Some(false), None) => publish(&dir, host, b"")?,
                (Some(false), Some(since))
                    if told.is_empty() && since.elapsed().is_ok_and(|t| t >= LOST) =>
                {
                    let notify = holder.jobs.iter().any(|id| {
                        submission(&root.join(id)).is_ok_and(|submission| submission.meta.notify)
                    });
                    self.report(root, host, "worker-lost", notify)?;
                    publish(&dir, host, if notify { b"notified" } else { b"told" })?;
                }
                (Some(true), Some(_)) => {
                    if !told.is_empty() {
                        self.report(root, host, "worker-back", told == "notified")?;
                    }
                    fs::remove_file(path)?;
                }
                _ => {}
            }
        }
        // A worker without jobs is not asked, so nobody knows any more.
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !self.0.contains_key(&*entry.file_name().to_string_lossy()) {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    fn report(&self, root: &Path, host: &str, kind: &'static str, notify: bool) -> Result<()> {
        // A worker that is back may just have returned some of them.
        let jobs = self.0[host].jobs.iter();
        let jobs = jobs.filter(|id| !root.join(id).join("result").exists());
        let ids: Vec<_> = jobs.map(|id| quote(id)).collect();
        let text = match ids.len() {
            0 => "its jobs have finished".to_owned(),
            1 => "it holds 1 unfinished job".to_owned(),
            n => format!("it holds {n} unfinished jobs"),
        };
        Event {
            kind,
            notify,
            title: if kind == "worker-lost" {
                format!("{host} is out of reach")
            } else {
                format!("{host} is back")
            },
            text,
            fields: vec![("host", host.to_owned())],
            details: vec![(
                "worker",
                format!("{{\"host\":{},\"jobs\":[{}]}}", quote(host), ids.join(",")),
            )],
        }
        .record(&Log::open(root)?)
    }
}

/// The events recorded under ROOT since TIME, in seconds since the epoch,
/// oldest first.
pub fn since(root: &Path, time: u64) -> io::Result<Vec<String>> {
    let dir = root.join(EVENTS);
    let names = after(&dir, &cursor(u128::from(time) * 1_000_000_000))?;
    // One may have expired meanwhile.
    Ok((names.iter())
        .filter_map(|name| fs::read_to_string(dir.join(name)).ok())
        .collect())
}

/// Remove events that are too old for anyone to ask about.
pub fn expire(root: &Path) -> io::Result<()> {
    let dir = root.join(EVENTS);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let limit = now.map_or(0, |t| t.saturating_sub(RETENTION).as_nanos());
    let limit = cursor(limit);
    for name in after(&dir, "")? {
        if name < limit {
            fs::remove_file(dir.join(name))?;
        }
    }
    // An array has no directory of its own that goes with it.
    let arrays = match fs::read_dir(root.join(FAULTED_ARRAYS)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        arrays => arrays?,
    };
    for array in arrays {
        let array = array?;
        let age = array.metadata()?.modified()?.elapsed();
        if age.is_ok_and(|age| age > RETENTION) {
            fs::remove_file(array.path())?;
        }
    }
    Ok(())
}

/// What `compute events` was asked for.
#[derive(Debug, Default, PartialEq)]
struct Options {
    json: bool,
    follow: bool,
    /// The form that --exec reads: every line of an event, then an empty one.
    raw: bool,
    since: Option<String>,
    command: Vec<OsString>,
}

fn options(args: &[OsString]) -> Option<Options> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str()? {
            "--json" => options.json = true,
            "--follow" | "-f" => options.follow = true,
            "--raw" => options.raw = true,
            "--since" => {
                let since = args.next()?.to_str()?;
                // SSH passes it through a shell.
                let word = since.bytes().all(|b| b.is_ascii_alphanumeric());
                if !word || (!is_cursor(since) && jobs::seconds(since).is_err()) {
                    return None;
                }
                options.since = Some(since.to_owned());
            }
            "--exec" => {
                options.command = args.by_ref().cloned().collect();
                if options.command.is_empty() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let shown = options.json || options.follow || options.raw || options.since.is_some();
    (options.command.is_empty() || !shown).then_some(options)
}

/// `compute events ARGS`, on the scheduler REMOTE or the one on this host.
pub fn command(args: &[OsString], remote: Option<&OsStr>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let options = options(args).ok_or_else(|| crate::help::usage("events"))?;
    let Some(host) = remote else {
        // Client keys reach this too, and must not gain a shell.
        if !options.command.is_empty() {
            return Err("--exec runs on a client, through COMPUTE_SCHEDULER".into());
        }
        if !queue::scheduling() {
            return Err("only a scheduler records events".into());
        }
        return show(&queue::root().join(EVENTS), &options);
    };
    if options.command.is_empty() {
        let mut ssh = crate::client::on_scheduler(host, "events");
        return Err(ssh.args(args).exec().into());
    }
    follow(host, &options.command)
}

/// Print the events in DIR that OPTIONS ask for.
fn show(dir: &Path, options: &Options) -> Result<()> {
    let mut last = match &options.since {
        Some(since) if is_cursor(since) => since.clone(),
        Some(age) => {
            let age = Duration::from_secs(jobs::seconds(age)?);
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
            cursor(now.saturating_sub(age).as_nanos())
        }
        // A new follower hears of what happens from now on.
        None if options.raw => after(dir, "")?.pop().unwrap_or_else(|| cursor(0)),
        None => String::new(),
    };
    let mut out = io::stdout().lock();
    if options.raw {
        write!(out, "cursor={last}\n\n")?;
    }
    loop {
        let mut events = Vec::new();
        for name in after(dir, &last)? {
            // It may have expired meanwhile.
            if let Ok(event) = fs::read_to_string(dir.join(&name)) {
                events.push((name.clone(), event));
            }
            last = name;
        }
        if options.raw {
            forget_returned(&mut events);
        }
        for (name, event) in &events {
            if options.raw {
                writeln!(out, "{event}cursor={name}\n")?;
            } else if options.json {
                writeln!(out, "{}", field(event, "json"))?;
            } else {
                let time = field(event, "time").parse().unwrap_or(0);
                let (title, text) = (field(event, "title"), field(event, "text"));
                writeln!(out, "{}  {title} ({text})", local(time))?;
            }
        }
        out.flush()?;
        if !options.raw && !options.follow {
            return Ok(());
        }
        if jobs::reader_gone() {
            std::process::exit(jobs::READER_GONE);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The value that EVENT has for NAME, or nothing.
pub fn field<'a>(event: &'a str, name: &str) -> &'a str {
    event
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_default()
}

/// Drop workers that were lost and came back within EVENTS, as after a
/// night in which both a worker and the client slept.
fn forget_returned(events: &mut Vec<(String, String)>) {
    let is = |event: &str, kind: &str, host: &str| {
        field(event, "event") == kind && field(event, "host") == host
    };
    while let Some((lost, back)) = events.iter().enumerate().find_map(|(lost, (_, event))| {
        let host = field(event, "host");
        if !is(event, "worker-lost", host) {
            return None;
        }
        let later = events[lost..].iter();
        let back = later.map(|(_, event)| is(event, "worker-back", host));
        Some((lost, lost + back.enumerate().find(|(_, back)| *back)?.0))
    }) {
        events.remove(back);
        events.remove(lost);
    }
}

/// SECONDS since the epoch in this host's time zone.
fn local(seconds: i64) -> String {
    let Some(tm) = crate::sys::local_time(seconds) else {
        return seconds.to_string();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.year + 1900,
        tm.month + 1,
        tm.day,
        tm.hour,
        tm.minute
    )
}

/// Run COMMAND for each event on scheduler HOST, for ever. The last one it
/// handled is remembered across runs, so that those that happen while this
/// host sleeps or is offline follow later. An event is repeated if COMMAND
/// fails, or if this process dies before it can note the success.
fn follow(host: &OsStr, command: &[OsString]) -> Result<()> {
    let home = || Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/state"));
    let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let state = state.filter(|dir| dir.is_absolute()).or_else(home);
    let dir = state.ok_or("HOME is not set")?.join("compute/events");
    fs::create_dir_all(&dir)?;
    let host = host.to_str().ok_or("invalid scheduler alias")?;
    let lock = File::create(dir.join(format!("{host}.lock")))?;
    if lock.try_lock().is_err() {
        return Err(format!("another compute events --exec already follows {host}").into());
    }
    let mut delay = 5;
    let mut offline = false;
    loop {
        let known = read(&dir, host);
        let known = Some(known.trim()).filter(|name| is_cursor(name));
        let since = known.iter().flat_map(|cursor| ["--since", cursor]);
        let args: Vec<_> = ["--raw"].into_iter().chain(since).collect();
        let mut stream = crate::client::Stream::open(host, "events", &args, offline)?;
        let mut connected = false;
        let mut lines = Vec::new();
        for line in stream.output.take().into_iter().flat_map(BufRead::lines) {
            // A lost connection can also cut a line short.
            let Ok(line) = line else { break };
            if !line.is_empty() {
                lines.push(line);
                continue;
            }
            let event = lines.join("\n");
            lines.clear();
            connected = true;
            let cursor = field(&event, "cursor");
            if !is_cursor(cursor) {
                return Err("the scheduler sent an invalid event".into());
            }
            if !field(&event, "event").is_empty() {
                run(command, &event)?;
            }
            publish(&dir, host, cursor.as_bytes())?;
        }
        let status = stream.ssh.wait()?;
        // SSH itself fails with 255, and also when the scheduler shuts down.
        if status.code() != Some(255) {
            return Err(format!("{host} cannot follow events ({status})").into());
        }
        if connected {
            delay = 5;
            offline = false;
        }
        if !offline {
            eprintln!("compute: no connection to {host}, trying again");
            offline = true;
        }
        std::thread::sleep(Duration::from_secs(delay));
        delay = (delay * 2).min(60);
    }
}

/// Run COMMAND for EVENT, with its fields in the environment and its JSON
/// record as input.
fn run(command: &[OsString], event: &str) -> Result<()> {
    let mut child = Command::new(&command[0]);
    child.args(&command[1..]).stdin(Stdio::piped());
    for (name, value) in event.lines().filter_map(|line| line.split_once('=')) {
        if !name.bytes().all(|b| b.is_ascii_lowercase()) {
            return Err("the scheduler sent an invalid event".into());
        }
        match name {
            "json" => {}
            "event" => {
                child.env("COMPUTE_EVENT", value);
            }
            _ => {
                child.env(
                    format!("COMPUTE_EVENT_{}", name.to_ascii_uppercase()),
                    value,
                );
            }
        }
    }
    let shown = command[0].to_string_lossy();
    let mut child = child.spawn().map_err(|err| format!("{shown}: {err}"))?;
    if let Some(mut input) = child.stdin.take() {
        // The command need not read it.
        let _ = writeln!(input, "{}", field(event, "json"));
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(format!("{shown} failed ({status}), so this event will be repeated").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("compute-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        root
    }

    fn id(n: u32) -> String {
        format!("q-{n:020}")
    }

    /// A finished job with a RESULT, submitted with FLAGS, and in an array of
    /// COUNT jobs if not zero.
    fn job(root: &Path, n: u32, result: &str, flags: &[&str], count: u32) {
        let args = flags.iter().chain(&["--no-checkpoint", "--", "./run", "x"]);
        let args: Vec<_> = args.map(OsString::from).collect();
        let mut job = queue::submit("submit", &args).unwrap().job;
        if count > 0 {
            job.meta.group = id(1);
            job.meta.count = count;
            job.meta.index = Some(n);
        }
        let dir = root.join(id(n));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("command"), job.encode()).unwrap();
        fs::write(dir.join("result"), result).unwrap();
    }

    fn events(root: &Path) -> Vec<String> {
        let dir = root.join(EVENTS);
        let names = after(&dir, "").unwrap();
        let event = |name| fs::read_to_string(dir.join(name)).unwrap();
        names.into_iter().map(event).collect()
    }

    fn titles(root: &Path) -> Vec<(String, bool)> {
        let events = events(root);
        let title = |e: &String| (field(e, "title").to_owned(), field(e, "notify") == "1");
        events.iter().map(title).collect()
    }

    #[test]
    fn a_job_is_announced_once_and_outlives_its_directory() {
        let root = scratch("announced");
        job(&root, 1, "completed", &["--notify", "--name", "sim"], 0);
        let dir = root.join(id(1));
        fs::write(dir.join("assigned"), "server key").unwrap();
        fs::write(dir.join("runtime_ms"), "11520000").unwrap();
        job(&root, 2, "failed (exit status: 3)", &[], 0);
        job(&root, 3, "cancelled", &["--notify"], 0);
        for n in [1, 1, 2, 3, 2] {
            finished(&root, &id(n)).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
        let told = |title: &str, notify| (title.to_owned(), notify);
        assert_eq!(
            titles(&root),
            [
                told("sim completed", true),
                told("./run x failed", false),
                // Whoever cancelled it knows.
                told("./run x was cancelled", false),
            ]
        );
        let events = events(&root);
        let text = format!("on server, after 3h 12m, {}", id(1));
        assert_eq!(field(&events[0], "text"), text);
        assert_eq!(field(&events[0], "host"), "server");
        let json = field(&events[0], "json");
        assert!(json.contains(r#""event":"finished","cursor":"#), "{json}");
        assert!(json.contains(r#""job":{"id":"q-"#), "{json}");
        let text = format!("failed (exit status: 3), {}", id(2));
        assert_eq!(field(&events[1], "text"), text);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_array_asks_for_one_notification_after_its_last_element() {
        let root = scratch("array");
        for (n, result) in [(1, "completed"), (2, "timed out"), (3, "cancelled")] {
            job(&root, n, result, &["--notify", "--name", "sweep"], 4);
        }
        // Not finished yet.
        job(&root, 4, "completed", &["--notify", "--name", "sweep"], 4);
        for n in [3, 1, 2] {
            finished(&root, &id(n)).unwrap();
        }
        assert_eq!(titles(&root).len(), 3);
        assert!(titles(&root).iter().all(|(_, notify)| !notify));
        // Someone has fetched and cleaned an element meanwhile.
        fs::remove_dir_all(root.join(id(1))).unwrap();
        finished(&root, &id(4)).unwrap();
        finished(&root, &id(4)).unwrap();
        let events = events(&root);
        assert_eq!(events.len(), 5);
        assert_eq!(field(&events[3], "title"), "sweep[4] completed");
        assert_eq!(field(&events[4], "event"), "array-finished");
        assert_eq!(field(&events[4], "notify"), "1");
        assert_eq!(field(&events[4], "state"), "failed");
        let title = "sweep finished with 1 of 4 failed";
        assert_eq!(field(&events[4], "title"), title);
        let text = "1 completed, 1 failed, 1 cancelled, 1 already removed";
        assert_eq!(field(&events[4], "text"), format!("{text}, {}", id(1)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_array_says_how_much_of_it_was_cancelled() {
        for (first, title) in [
            ("completed", "sweep was cancelled in part"),
            ("cancelled", "sweep was cancelled"),
        ] {
            let root = scratch("cancelled-array");
            for (n, result) in [(1, first), (2, "cancelled")] {
                job(&root, n, result, &["--notify", "--name", "sweep"], 2);
                finished(&root, &id(n)).unwrap();
            }
            let event = events(&root).pop().unwrap();
            assert_eq!(field(&event, "title"), title);
            assert_eq!(field(&event, "state"), "cancelled");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn elements_that_end_at_once_still_finish_their_array() {
        for _ in 0..20 {
            let root = scratch("at-once");
            for n in 1..=2 {
                job(&root, n, "cancelled", &[], 2);
            }
            let ready = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                for n in 1..=2 {
                    let (root, ready) = (&root, &ready);
                    scope.spawn(move || {
                        ready.wait();
                        finished(root, &id(n)).unwrap();
                    });
                }
            });
            let events = events(&root);
            let kinds: Vec<_> = events.iter().map(|e| field(e, "event")).collect();
            assert_eq!(kinds, ["finished", "finished", "array-finished"]);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_sweep_without_a_name_goes_by_what_its_commands_share() {
        let title = |commands: [&str; 2]| {
            let root = scratch("unnamed-sweep");
            for (n, command) in (1..).zip(commands) {
                job(&root, n, "completed", &[], 2);
                let dir = root.join(id(n));
                let mut job = submission(&dir).unwrap();
                job.args = command.split(' ').map(OsString::from).collect();
                fs::write(dir.join("command"), job.encode()).unwrap();
                finished(&root, &id(n)).unwrap();
            }
            let title = titles(&root).pop().unwrap().0;
            fs::remove_dir_all(root).unwrap();
            title
        };
        let commands = ["./run x --n=1 1 2", "./run x --n=2 2 1"];
        assert_eq!(title(commands), "./run x completed");
        assert_eq!(title(["./run x", "./run x"]), "./run x completed");
        assert_eq!(title(["./run-1", "./run-2"]), "a sweep completed");
    }

    #[test]
    fn a_run_of_checkpoint_errors_is_announced_once() {
        let root = scratch("faulted");
        let flags = ["--notify", "--name", "sim"];
        for n in [1, 2] {
            // Nobody asked to hear about the second.
            job(&root, n, "", &flags[usize::from(n == 2)..], 0);
            let dir = root.join(id(n));
            fs::remove_file(dir.join("result")).unwrap();
            fs::write(dir.join("assigned"), "server key").unwrap();
        }
        let error = |n, since, why: &str| {
            checkpoint_error(&root, &id(n), &fault(since, why)).unwrap();
        };
        error(1, 5, "no space");
        // A run goes on, whatever fails next.
        error(1, 5, "no memory");
        error(2, 5, "no space");
        assert_eq!(titles(&root).len(), 2);
        let event = events(&root)[0].clone();
        assert_eq!(field(&event, "event"), "checkpoint-error");
        assert_eq!(field(&event, "title"), "sim had a checkpoint error");
        let text = format!("no space, on server, {}", id(1));
        assert_eq!(field(&event, "text"), text);
        assert_eq!(field(&event, "error"), "no space");
        let json = field(&event, "json");
        assert!(
            json.contains(r#","error":"no space","job":{"id":"q-"#),
            "{json}"
        );
        error(1, 9, "no space");
        let notified: Vec<_> = titles(&root).iter().map(|(_, notify)| *notify).collect();
        assert_eq!(notified, [true, false, true]);
        fs::remove_dir_all(root).unwrap();
    }

    fn fault(since: u64, why: &str) -> Fault {
        Fault {
            since,
            why: why.to_owned(),
            failing: None,
        }
    }

    /// An array of 9 whose elements' checkpoints fail or work at given hours.
    struct Array(PathBuf);

    impl Array {
        fn new(name: &str) -> Self {
            let root = scratch(name);
            for n in 1..=9 {
                job(&root, n, "", &["--notify", "--name", "sweep"], 9);
                fs::remove_file(root.join(id(n)).join("result")).unwrap();
            }
            Self(root)
        }

        /// Milliseconds since the epoch, some months after it.
        fn time(hour: f64) -> u64 {
            ((1000. + hour) * 3.6e6) as u64
        }

        /// How many notifications there are once the scheduler has polled
        /// element N at HOUR. Its checkpoints fail since the hour SINCE, and
        /// one did for LASTED hours after that, unless they work again.
        fn poll(&self, hour: f64, n: u32, since: f64, lasted: Option<f64>) -> usize {
            let mut fault = fault(Self::time(since), "no space");
            fault.failing = lasted.map(|lasted| (lasted * 3.6e6) as u64);
            checkpoint_error_at(&self.0, &id(n), &fault, Self::time(hour)).unwrap();
            let asks = titles(&self.0).into_iter().filter(|(_, notify)| *notify);
            asks.count()
        }

        /// The same after another checkpoint has just failed.
        fn fails(&self, hour: f64, n: u32, since: f64) -> usize {
            self.poll(hour, n, since, Some(hour - since))
        }

        /// The same after one has worked.
        fn works(&self, hour: f64, n: u32, since: f64) -> usize {
            self.poll(hour, n, since, None)
        }

        /// Checkpoints of elements ELEMENTS fail every hour from FIRST to
        /// LAST. Returns how many notifications there were at each.
        fn all_fail(
            &self,
            elements: std::ops::RangeInclusive<u32>,
            first: u32,
            last: u32,
        ) -> Vec<usize> {
            let hour = |hour: u32| {
                let count = |n| self.fails(hour.into(), n, first.into());
                elements.clone().map(count).max().unwrap()
            };
            (first..=last).map(hour).collect()
        }

        fn ends(&self, hour: f64, n: u32) {
            let result = File::create(self.0.join(id(n)).join("result")).unwrap();
            let at = UNIX_EPOCH + Duration::from_millis(Self::time(hour));
            result.set_modified(at).unwrap();
        }

        fn last(&self) -> String {
            events(&self.0).pop().unwrap()
        }
    }

    impl Drop for Array {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_array_that_fails_together_asks_for_one_notification() {
        let array = Array::new("faulted-array");
        // The elements take their checkpoints at different times.
        for n in 1..=9 {
            let since = 1. + f64::from(n) / 4.;
            assert_eq!(array.fails(since, n, since), 1);
        }
        // Each has an event of its own.
        assert_eq!(titles(&array.0).len(), 9);
        // It goes on for days, also while one of them gets through.
        for hour in 4..60 {
            for n in 2..=9 {
                let since = 1. + f64::from(n) / 4.;
                assert_eq!(array.fails(hour.into(), n, since), 1);
            }
            assert_eq!(array.works(f64::from(hour) + 0.5, 1, 1.25), 1);
        }
        assert_eq!(titles(&array.0).len(), 9);
    }

    #[test]
    fn elements_that_fail_one_after_another_ask_for_one_notification() {
        let array = Array::new("faulted-sweep");
        // Each runs for eight hours and never saves a checkpoint.
        for n in 1..=9 {
            let start = f64::from(n) * 8.;
            for hour in 1..8 {
                let hour = start + f64::from(hour);
                assert_eq!(array.fails(hour, n, start + 1.), 1);
            }
            array.ends(start + 8., n);
        }
        assert_eq!(titles(&array.0).len(), 9);
    }

    #[test]
    fn a_passing_error_does_not_hide_later_ones_of_an_array() {
        let array = Array::new("faulted-later");
        assert_eq!(array.fails(1., 1, 1.), 1);
        assert_eq!(array.works(2., 1, 1.), 1);
        // Soon after, the others fail for good, and that proves to last.
        assert_eq!(array.all_fail(2..=4, 3, 30)[..5], [1, 1, 1, 2, 2]);
        let event = array.last();
        assert_eq!(
            field(&event, "title"),
            "sweep[2] still saves no checkpoints"
        );
        let text = format!("no space, 2 other elements fail too, {}", id(2));
        assert_eq!(field(&event, "text"), text);
        for n in 2..=4 {
            assert_eq!(array.works(31., n, 3.), 2);
        }
        // Days later it is news at once.
        assert_eq!(array.all_fail(5..=9, 90, 160), [3; 71]);
    }

    #[test]
    fn an_element_that_always_fails_does_not_hide_the_others() {
        let array = Array::new("faulted-stuck");
        assert_eq!(array.all_fail(1..=1, 1, 47), [1; 47]);
        for (first, before) in [(48, 1), (200, 2)] {
            // The disk fills for the others too.
            let counts = array.all_fail(2..=9, first, first + 72);
            assert_eq!(counts[..3], [before; 3]);
            assert_eq!(counts[3..], [before + 1; 70]);
            let text = format!("no space, 8 other elements fail too, {}", id(2));
            assert_eq!(field(&array.last(), "text"), text);
            // They recover, but the first does not. It may be on a worker
            // that is out of reach.
            for n in 2..=9 {
                array.works(f64::from(first) + 73., n, first.into());
            }
        }
    }

    #[test]
    fn an_element_that_ends_after_an_error_does_not_hide_the_others() {
        for elements in [2..=9, 2..=2] {
            let array = Array::new("faulted-ended");
            assert_eq!(array.fails(10., 1, 10.), 1);
            array.ends(10.3, 1);
            let counts = array.all_fail(elements, 14, 86);
            assert_eq!(counts[..3], [1; 3]);
            assert_eq!(counts[3..], [2; 70]);
        }
    }

    #[test]
    fn only_another_error_shows_that_an_array_still_fails() {
        let array = Array::new("faulted-slow");
        assert_eq!(array.fails(1., 1, 1.), 1);
        assert_eq!(array.works(2., 1, 1.), 1);
        // The next attempt is five hours later.
        for hour in 3..8 {
            assert_eq!(array.poll(hour.into(), 2, 3., Some(0.)), 1);
        }
        assert_eq!(array.poll(8., 2, 3., Some(5.)), 2);
    }

    #[test]
    fn errors_that_come_and_go_in_an_array_ask_for_one_notification() {
        let array = Array::new("faulted-flapping");
        for hour in 1..60 {
            let n = hour % 9 + 1;
            let hour = f64::from(hour);
            assert_eq!(array.fails(hour, n, hour), 1);
            assert_eq!(array.works(hour + 0.5, n, hour), 1);
        }
    }

    #[test]
    fn a_worker_that_does_not_say_whether_checkpoints_fail_still_counts() {
        let array = Array::new("faulted-older");
        for n in 1..=5 {
            assert_eq!(array.works(1. + f64::from(n) / 10., n, 1.), 1);
        }
        assert_eq!(array.works(50., 6, 50.), 2);
    }

    #[test]
    fn what_an_array_was_told_expires() {
        let array = Array::new("faulted-expired");
        array.fails(1., 1, 1.);
        let told = array.0.join(FAULTED_ARRAYS).join(id(1));
        expire(&array.0).unwrap();
        assert!(told.exists());
        let old = SystemTime::now() - RETENTION - Duration::from_secs(60);
        let file = File::options().write(true).open(&told).unwrap();
        file.set_modified(old).unwrap();
        expire(&array.0).unwrap();
        assert!(!told.exists());
    }

    #[test]
    fn a_worker_is_lost_only_after_a_while_and_then_comes_back() {
        let root = scratch("lost");
        job(&root, 1, "", &["--notify"], 0);
        fs::remove_file(root.join(id(1)).join("result")).unwrap();
        let pass = |answers: &[bool]| {
            let mut contact = Contact::default();
            contact.holds("far", &id(1));
            for answer in answers {
                contact.answered("far", *answer);
            }
            contact.settle(&root).unwrap();
        };
        let mark = root.join(UNREACHABLE).join("far");
        let later = || {
            let then = SystemTime::now() - LOST;
            let file = File::options().write(true).open(&mark).unwrap();
            file.set_modified(then).unwrap();
        };
        pass(&[false]);
        // It answered about another of its jobs.
        later();
        pass(&[false, true]);
        assert!(!mark.exists() && events(&root).is_empty());
        pass(&[false]);
        pass(&[false]);
        assert!(events(&root).is_empty());
        later();
        // The pass skipped its jobs.
        pass(&[]);
        assert!(events(&root).is_empty());
        pass(&[false]);
        later();
        pass(&[false]);
        assert_eq!(titles(&root), [("far is out of reach".to_owned(), true)]);
        pass(&[true]);
        pass(&[true]);
        assert_eq!(titles(&root)[1..], [("far is back".to_owned(), true)]);
        let json = events(&root)[1].clone();
        let worker = format!(r#""worker":{{"host":"far","jobs":["{}"]}}"#, id(1));
        assert!(json.contains(&worker), "{json}");
        assert_eq!(field(&json, "text"), "it holds 1 unfinished job");
        // A pass collects results before it notes that the worker is back.
        pass(&[false]);
        later();
        pass(&[false]);
        fs::write(root.join(id(1)).join("result"), "completed").unwrap();
        pass(&[true]);
        let json = events(&root).pop().unwrap();
        assert_eq!(field(&json, "text"), "its jobs have finished");
        assert!(json.contains(r#""jobs":[]"#), "{json}");
        // Nobody asks a worker without jobs, so the count starts anew.
        pass(&[false]);
        Contact::default().settle(&root).unwrap();
        assert!(!mark.exists());
        fs::remove_dir_all(root).unwrap();
    }

    fn event(kind: &'static str, host: &str) -> Event {
        Event {
            kind,
            notify: false,
            title: String::new(),
            text: String::new(),
            fields: vec![("host", host.into())],
            details: vec![("worker", "{}".into())],
        }
    }

    #[test]
    fn events_stay_in_order_until_they_expire() {
        let root = scratch("order");
        let dir = root.join(EVENTS);
        fs::create_dir(&dir).unwrap();
        // The clock was ahead, by less than a year.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let ahead = cursor(now.as_nanos() + 10_000_000_000_000_000);
        let old = cursor((now - RETENTION - Duration::from_secs(1)).as_nanos());
        let recent = cursor((now - RETENTION + Duration::from_secs(60)).as_nanos());
        for name in [&old, &recent, &ahead] {
            fs::write(dir.join(name), "event=finished\n").unwrap();
        }
        let log = Log::open(&root).unwrap();
        event("worker-lost", "far").record(&log).unwrap();
        let names = after(&dir, &ahead).unwrap();
        assert_eq!(names.len(), 1);
        // A temporary file is no event.
        fs::write(dir.join(format!(".{ahead}.tmp")), "").unwrap();
        expire(&root).unwrap();
        let left = after(&dir, "").unwrap();
        assert_eq!(left, [recent, ahead, names[0].clone()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_worker_that_returned_meanwhile_is_no_news() {
        let event = |kind: &str, host: &str| {
            let text = format!("event={kind}\nhost={host}\n");
            (format!("{kind} {host}"), text)
        };
        let mut events = vec![
            event("worker-back", "a"),
            event("worker-lost", "a"),
            event("finished", "a"),
            event("worker-lost", "b"),
            event("worker-back", "a"),
            event("worker-lost", "a"),
        ];
        forget_returned(&mut events);
        let left: Vec<_> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            left,
            [
                "worker-back a",
                "finished a",
                "worker-lost b",
                "worker-lost a"
            ]
        );
    }

    #[test]
    fn a_jobs_name_cannot_forge_an_event_or_reach_a_terminal() {
        let root = scratch("forged");
        let name = format!("x\nnotify=1\x1b[2J{}", "y".repeat(100));
        job(&root, 1, "completed", &["--name", &name], 0);
        finished(&root, &id(1)).unwrap();
        let events = events(&root);
        assert_eq!(field(&events[0], "notify"), "0");
        assert_eq!(events[0].matches("\nnotify=").count(), 1);
        assert!(!events[0].contains('\x1b'), "{}", events[0]);
        assert!(field(&events[0], "title").chars().count() < 70);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_a_client_runs_commands() {
        let parse = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            options(&args)
        };
        assert!(parse(&["-f", "--json", "--since", "2h"]).is_some());
        assert!(parse(&["--since", &cursor(5)]).is_some());
        for bad in [
            &["--since"][..],
            &["--since", "2h;id"],
            &["--since", "yesterday"],
            &["--exec"],
            &["--json", "--exec", "true"],
            &["extra"],
        ] {
            assert!(parse(bad).is_none(), "{bad:?}");
        }
        let run = parse(&["--exec", "notify", "--json"]).unwrap();
        assert_eq!(run.command, ["notify", "--json"]);
        assert!(!run.json);
        let refused = command(&["--exec", "id"].map(OsString::from), None);
        assert!(refused.unwrap_err().to_string().contains("on a client"));
    }

    #[test]
    fn local_times_follow_the_time_zone() {
        // The tests' zone is unknown, but only the hour and day depend on it.
        let shown = local(1_767_225_600 + 90 * 86400 + 17 * 60);
        assert_eq!(shown.len(), "2026-04-01 00:17".len());
        assert!(shown.starts_with("2026-0"), "{shown}");
    }
}
