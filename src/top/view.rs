//! What the screen shows, line by line, from what the scheduler reported.
use std::collections::{HashMap, VecDeque};

use super::feed::Fields;
use super::screen::{Key, Line, Style, columns, hidden, left, right};
use crate::events::span;

/// How many readings the graphs go back. They come every two seconds.
const HISTORY: usize = 60;
const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// A report of the scheduler.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub scheduler: Fields,
    pub workers: Vec<Fields>,
    pub jobs: Vec<Fields>,
    /// How many more jobs wait.
    pub more: u64,
}

impl Report {
    pub fn add(&mut self, kind: &str, fields: Fields) {
        match kind {
            "scheduler" => self.scheduler = fields,
            "worker" => self.workers.push(fields),
            "job" => self.jobs.push(fields),
            "more" => self.more = number(&fields, "waiting").unwrap_or(0.) as u64,
            _ => {}
        }
    }
}

fn text<'a>(fields: &'a Fields, name: &str) -> &'a str {
    fields.get(name).map_or("", |value| &value[..])
}

fn number(fields: &Fields, name: &str) -> Option<f64> {
    let number = fields.get(name)?.parse::<f64>().ok();
    number.filter(|n| n.is_finite() && *n >= 0.)
}

/// The latest readings of a worker or a job.
#[derive(Default)]
struct Graph {
    /// When a worker took the last reading, by its own clock.
    at: Option<f64>,
    /// Milliseconds and microseconds of CPU time at the last reading.
    last: Option<(f64, f64)>,
    /// In percent of one CPU.
    cpu: VecDeque<f64>,
    memory: VecDeque<f64>,
}

fn push(readings: &mut VecDeque<f64>, reading: f64) {
    if readings.len() == HISTORY {
        readings.pop_front();
    }
    readings.push_back(reading);
}

impl Graph {
    /// Add a reading of the CPU microseconds used by MS and the MEMORY then,
    /// as far as they were measured.
    fn add(&mut self, ms: f64, cpu: Option<f64>, memory: Option<f64>) {
        if let Some(cpu) = cpu
            && let Some((before, was)) = self.last.replace((ms, cpu))
        {
            let time = ms - before;
            // It starts over when the connection does, or when a job moves.
            if time > 0. && cpu >= was {
                push(&mut self.cpu, (cpu - was) / time / 10.);
            }
        }
        if let Some(memory) = memory {
            push(&mut self.memory, memory);
        }
    }

    fn cpu(&self) -> Option<f64> {
        self.cpu.back().copied()
    }
}

/// The last WIDTH of READINGS as a graph from zero to MOST.
fn graph(readings: &VecDeque<f64>, most: f64, width: usize) -> String {
    let skipped = readings.len().saturating_sub(width);
    let bars = readings.iter().skip(skipped).map(|reading| {
        let level = (reading / most.max(f64::MIN_POSITIVE)).clamp(0., 1.);
        BARS[(level * 7.).round() as usize]
    });
    let bars: String = bars.collect();
    right(&bars, width)
}

fn bytes(n: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut n = n;
    let mut unit = 0;
    while n >= 1000. && unit + 1 < UNITS.len() {
        n /= 1024.;
        unit += 1;
    }
    let digits = usize::from(unit > 0 && n < 99.95);
    format!("{n:.digits$} {}", UNITS[unit])
}

/// A stage of a job, in the order in which they are listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Running,
    Paused,
    Placed,
    Waiting,
    Finished,
}

fn stage(job: &Fields) -> Stage {
    match text(job, "phase") {
        "running" | "cancelling" => Stage::Running,
        "paused" | "waiting_for_disk" => Stage::Paused,
        "assigned" | "queued" | "retrying" => Stage::Placed,
        "waiting" => Stage::Waiting,
        _ => Stage::Finished,
    }
}

/// What an action does to a job.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Pause,
    Resume,
    Checkpoint,
    Cancel,
    Priority(&'static str),
}

impl Action {
    /// The command that does it to job ID.
    pub fn command(self, id: &str) -> Vec<&str> {
        match self {
            Action::Pause => vec!["pause", id],
            Action::Resume => vec!["resume", id],
            Action::Checkpoint => vec!["checkpoint", id],
            Action::Cancel => vec!["cancel", id],
            Action::Priority(level) => vec!["priority", id, level],
        }
    }

    fn done(self) -> String {
        match self {
            Action::Pause => "Paused".into(),
            Action::Resume => "Resumed".into(),
            Action::Checkpoint => "Asked for a checkpoint of".into(),
            Action::Cancel => "Cancelled".into(),
            Action::Priority(level) => format!("Set to {level} priority:"),
        }
    }
}

/// What a key asks the program to do.
#[derive(Debug, PartialEq)]
pub enum Request {
    Quit,
    Do(Action, String),
    /// Follow the log of this job.
    Open(String),
    CloseLog,
}

/// A log that is being followed.
#[derive(Default)]
pub struct Log {
    name: String,
    lines: VecDeque<String>,
    /// The start of a line that has not ended.
    partial: Vec<u8>,
    /// How many lines there have been, with those that are no longer kept.
    count: usize,
    /// How many lines below the shown ones are hidden.
    behind: usize,
    /// How many lines fitted on the screen.
    page: usize,
    ended: bool,
}

/// How much of a log to keep, in lines and in bytes per line.
const LINES: usize = 5000;
const LINE: usize = 4096;

/// A line of a log as a terminal would have left it.
fn clean(line: &[u8]) -> String {
    let line = String::from_utf8_lossy(line);
    // Progress bars return to the start of the line.
    let line = line.trim_end_matches('\r');
    let line = line.rsplit('\r').next().unwrap_or_default();
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => {
                    chars.find(|c| ('@'..='~').contains(c));
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                // The choice of a character set, which `tput sgr0` makes too.
                Some('(' | ')') => {
                    chars.next();
                }
                _ => {}
            },
            '\t' => out += &" ".repeat(8 - columns(&out) % 8),
            c if hidden(c) => {}
            c => out.push(c),
        }
    }
    out
}

impl Log {
    pub fn add(&mut self, data: &[u8]) {
        let before = self.count + self.unfinished();
        for &byte in data {
            if byte == b'\n' {
                let line = clean(&std::mem::take(&mut self.partial));
                if self.lines.len() == LINES {
                    self.lines.pop_front();
                }
                self.lines.push_back(line);
                self.count += 1;
            } else {
                // A return starts a long line over once something follows it,
                // since it can also belong to the end of the line.
                let returned = self.partial.last() == Some(&b'\r');
                if self.partial.len() >= LINE && returned && byte != b'\r' {
                    self.partial.clear();
                }
                if self.partial.len() < LINE || (byte == b'\r' && !returned) {
                    self.partial.push(byte);
                }
            }
        }
        // Stay at the same lines while someone reads them.
        if self.behind > 0 {
            let added = (self.count + self.unfinished()).saturating_sub(before);
            self.scroll(added as isize);
        }
    }

    /// One if there is a line that has not ended.
    fn unfinished(&self) -> usize {
        usize::from(!self.partial.is_empty())
    }

    pub fn end(&mut self) {
        self.ended = true;
    }

    fn scroll(&mut self, up: isize) {
        let shown = self.page.max(1);
        let most = (self.lines.len() + self.unfinished()).saturating_sub(shown);
        self.behind = self.behind.saturating_add_signed(up).min(most);
    }

    fn draw(&mut self, height: usize) -> Vec<Line> {
        self.page = height;
        self.scroll(0);
        let partial = clean(&self.partial);
        let partial = (self.unfinished() > 0).then_some(&partial);
        let last = self.lines.len() + self.unfinished() - self.behind;
        let first = last.saturating_sub(height);
        let lines = self.lines.iter().chain(partial);
        let lines = lines.skip(first).take(last - first);
        let mut lines: Vec<_> = lines
            .map(|line| Line::default().add(Style::Plain, line))
            .collect();
        lines.resize(height, Line::default());
        lines
    }
}

/// Everything that decides what is on the screen.
#[derive(Default)]
pub struct App {
    /// The scheduler's name.
    host: String,
    report: Report,
    /// Why there are no new reports.
    pub lost: Option<String>,
    /// What the last action came to, and whether it failed.
    message: Option<(String, bool)>,
    pub log: Option<Log>,
    workers: HashMap<String, Graph>,
    jobs: HashMap<String, Graph>,
    selected: Option<String>,
    /// Where the selected job was when it left the list.
    place: usize,
    /// The job that a yes would cancel.
    confirm: Option<String>,
    /// How many jobs above the shown ones are hidden.
    scroll: usize,
    /// How many jobs fitted on the screen.
    page: usize,
    help: bool,
}

const HELP: &str = "
  up, down, j, k    Select a job
  enter, l          Follow the job's log, and esc or q to come back
  p, r              Pause the job, or let it go on
  c                 Take a checkpoint
  x                 Cancel the job, after a question
  +, -              Raise or lower its priority
  q                 Quit

Finished jobs stay for ten minutes. Graphs cover up to two minutes.
A job's CPU is in percent of one CPU, and a worker's of all of them.";

const HINTS: &str = "enter log  p pause  r resume  c save  x cancel  +- priority  ? help  q quit";

impl App {
    pub fn new(host: String) -> Self {
        Self {
            host,
            ..Self::default()
        }
    }

    /// Show a new REPORT.
    pub fn update(&mut self, mut report: Report) {
        self.lost = None;
        report.jobs.sort_by_key(|job| {
            let stage = stage(job);
            let id = text(job, "id").to_owned();
            // The scheduler sends those that wait or have finished in order.
            let id = if stage < Stage::Waiting {
                id
            } else {
                String::new()
            };
            (stage, id)
        });
        for worker in &report.workers {
            let graph = self.workers.entry(text(worker, "name").to_owned());
            let graph = graph.or_default();
            let read = |name| number(worker, name);
            // The scheduler repeats a report until there is another.
            if let Some(at) = read("at")
                && graph.at != Some(at)
            {
                graph.at = Some(at);
                let memory = read("memory").zip(read("available"));
                let used = memory.map(|(all, free)| (all - free).max(0.));
                graph.add(at, read("cpu_us"), used);
            }
        }
        for job in &report.jobs {
            if stage(job) > Stage::Placed {
                continue;
            }
            let graph = self.jobs.entry(text(job, "id").to_owned()).or_default();
            let read = |name| number(job, name);
            let runtime = read("runtime_ms").unwrap_or(0.);
            // It can be the same reading again, or a job that stands still.
            if graph.last.is_none_or(|(last, _)| last != runtime) {
                graph.add(runtime, read("cpu_us"), read("memory"));
            }
        }
        let ids: Vec<_> = report.jobs.iter().map(|job| text(job, "id")).collect();
        self.jobs.retain(|id, _| ids.contains(&&id[..]));
        match self.selected.as_deref() {
            // A key that is pressed just now was not meant for the next job.
            Some(id) if !ids.contains(&id) => {
                self.place = self.position(id).unwrap_or(0);
                self.selected = None;
            }
            None if self.report.jobs.is_empty() => {
                self.selected = ids.first().map(|id| (*id).to_owned());
            }
            _ => {}
        }
        self.report = report;
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.report
            .jobs
            .iter()
            .position(|job| text(job, "id") == id)
    }

    fn job(&self, id: &str) -> Option<&Fields> {
        self.position(id).map(|i| &self.report.jobs[i])
    }

    fn name(&self, id: &str) -> String {
        let name = self.job(id).map(|job| text(job, "name"));
        name.unwrap_or(id).to_owned()
    }

    /// Say how ACTION on job ID went.
    pub fn done(&mut self, action: Action, id: &str, error: Option<String>) {
        let name = self.name(id);
        self.message = Some(match error {
            None => (format!("{} {name}", action.done()), false),
            Some(error) => (format!("{name}: {error}"), true),
        });
    }

    fn select(&mut self, by: isize) {
        let last = self.report.jobs.len().saturating_sub(1);
        let next = match self.selected.as_deref().and_then(|id| self.position(id)) {
            Some(now) => now.saturating_add_signed(by),
            // The next job is where the selected one was.
            None => self.place.saturating_add_signed(by - isize::from(by > 0)),
        };
        let next = next.min(last);
        if let Some(job) = self.report.jobs.get(next) {
            self.selected = Some(text(job, "id").to_owned());
        }
    }

    /// What KEY asks for, if this cannot do it alone.
    pub fn press(&mut self, key: Key) -> Option<Request> {
        self.message = None;
        if let Some(log) = &mut self.log {
            match key {
                Key::Char('q') | Key::Escape => {
                    self.log = None;
                    return Some(Request::CloseLog);
                }
                Key::Up | Key::Char('k') => log.scroll(1),
                Key::Down | Key::Char('j') => log.scroll(-1),
                Key::PageUp => log.scroll(log.page as isize),
                Key::PageDown | Key::Char(' ') => log.scroll(-(log.page as isize)),
                Key::Home | Key::Char('g') => log.scroll(isize::MAX),
                Key::End | Key::Char('G') => log.behind = 0,
                _ => {}
            }
            return None;
        }
        if let Some(id) = self.confirm.take() {
            return matches!(key, Key::Char('y' | 'Y')).then_some(Request::Do(Action::Cancel, id));
        }
        if std::mem::take(&mut self.help) {
            return None;
        }
        let page = self.page.max(1) as isize;
        match key {
            Key::Char('q') => return Some(Request::Quit),
            Key::Char('?' | 'h') => self.help = true,
            Key::Up | Key::Char('k') => self.select(-1),
            Key::Down | Key::Char('j') => self.select(1),
            Key::PageUp => self.select(-page),
            Key::PageDown | Key::Char(' ') => self.select(page),
            Key::Home | Key::Char('g') => self.select(isize::MIN),
            Key::End | Key::Char('G') => self.select(isize::MAX),
            _ => {}
        }
        let Some(id) = self.selected.clone() else {
            let acts = matches!(key, Key::Enter | Key::Char('l' | 'p' | 'r' | 'c' | 'x'))
                || matches!(key, Key::Char('+' | '=' | '-'));
            if acts && !self.report.jobs.is_empty() {
                self.message = Some(("Select a job first.".into(), true));
            }
            return None;
        };
        let job = self.job(&id)?;
        let action = match key {
            Key::Enter | Key::Char('l') => {
                self.log = Some(Log {
                    name: text(job, "name").to_owned(),
                    ..Log::default()
                });
                return Some(Request::Open(id));
            }
            Key::Char('p') => Action::Pause,
            Key::Char('r') => Action::Resume,
            Key::Char('c') => Action::Checkpoint,
            Key::Char('x') => Action::Cancel,
            Key::Char(sign @ ('+' | '=' | '-')) => {
                Action::Priority(match (text(job, "priority"), sign) {
                    ("low", '+' | '=') | ("high", '-') => "normal",
                    (_, '-') => "low",
                    _ => "high",
                })
            }
            _ => return None,
        };
        if stage(job) == Stage::Finished {
            self.message = Some(("The job has finished.".into(), true));
            return None;
        }
        if action == Action::Cancel {
            self.confirm = Some(id);
            return None;
        }
        Some(Request::Do(action, id))
    }

    /// The whole screen, WIDTH columns and HEIGHT lines.
    pub fn draw(&mut self, width: usize, height: usize) -> Vec<Line> {
        let mut lines = vec![self.title()];
        let foot = self.foot();
        let room = height.saturating_sub(2);
        if let Some(log) = &mut self.log {
            lines.extend(log.draw(room));
        } else if self.help {
            let help = HELP
                .lines()
                .map(|line| Line::default().add(Style::Plain, line));
            lines.extend(help.take(room));
        } else {
            lines.extend(self.overview(width, room));
        }
        lines.resize((height.max(1)) - 1, Line::default());
        lines.push(foot);
        lines
    }

    fn title(&self) -> Line {
        let line = Line::default().add(Style::Bold, "compute");
        if let Some(log) = &self.log {
            let line = line.add(Style::Plain, format!("  log of {}", log.name));
            return match (log.behind, log.ended) {
                (0, false) => line.add(Style::Dim, "  following"),
                (0, true) => line.add(Style::Dim, "  ended"),
                (n, _) => line.add(Style::Dim, format!("  {n} more lines below")),
            };
        }
        let line = line.add(Style::Dim, format!("  {}  ", self.host));
        if let Some(why) = &self.lost {
            return line.add(Style::Bad, format!("no connection, trying again ({why})"));
        }
        if self.report.scheduler.is_empty() {
            return line.add(Style::Dim, "connecting");
        }
        let count = |stages: &[Stage]| {
            let jobs = self.report.jobs.iter();
            jobs.filter(|job| stages.contains(&stage(job))).count()
        };
        let jobs = self.report.jobs.iter();
        let assigned = jobs.filter(|job| text(job, "phase") == "assigned").count();
        let queued = (count(&[Stage::Placed, Stage::Waiting]) - assigned) as u64;
        let queued = queued + self.report.more;
        let mut counts = format!("{} running · {queued} queued", count(&[Stage::Running]));
        if assigned > 0 {
            counts += &format!(" · {assigned} assigned");
        }
        let paused = count(&[Stage::Paused]);
        if paused > 0 {
            counts += &format!(" · {paused} paused");
        }
        let line = line.add(Style::Plain, counts);
        if text(&self.report.scheduler, "paused") == "1" {
            return line.add(Style::Warn, "  dispatch paused");
        }
        line
    }

    fn foot(&self) -> Line {
        if let Some(id) = &self.confirm {
            let question = format!("Cancel {}? Press y to do it.", self.name(id));
            return Line::default().add(Style::Bad, question);
        }
        match (&self.message, &self.log) {
            (Some((message, true)), _) => Line::default().add(Style::Bad, message),
            (Some((message, false)), _) => Line::default().add(Style::Good, message),
            (None, Some(_)) => {
                Line::default().add(Style::Dim, "up/down scroll  G follow  esc back")
            }
            (None, None) => Line::default().add(Style::Dim, HINTS),
        }
    }

    fn overview(&mut self, width: usize, room: usize) -> Vec<Line> {
        // The jobs matter most, and a small screen has no room for the rest.
        let mut detail = self.detail(width);
        let most = (room / 3).max(1);
        let mut lines = self.workers(width);
        if lines.len() > most + 1 {
            let hidden = lines.len() - most;
            lines.truncate(most);
            let note = format!("and {hidden} more workers");
            lines.push(Line::default().add(Style::Dim, note));
        }
        if lines.len() + detail.len() + 5 > room {
            detail.clear();
        }
        lines.push(Line::default());
        lines.push(columns_of_jobs(width));
        let room = room.saturating_sub(lines.len() + detail.len());
        lines.extend(self.list(width, room));
        lines.extend(detail);
        lines
    }

    fn workers(&self, width: usize) -> Vec<Line> {
        let name = self.report.workers.iter().map(|w| columns(text(w, "name")));
        let name = name.max().unwrap_or(0);
        // The state has to fit, so a small screen gets shorter graphs and only
        // what tells the most.
        let wide = width >= 100;
        let name = name.clamp(6, if wide { 16 } else { 12 });
        let small = width < name + 2 + 56 + 8;
        let (cpus, memories) = match (small, wide) {
            (true, _) => (0, 0),
            (_, false) => (8, 0),
            _ => (15, 8),
        };
        let mut head = left("WORKER", name) + "  " + &left("CPU", cpus + 8);
        if !small {
            head += &left("MEMORY", memories + 22);
            head += &(left("GPU", 12) + "JOBS  ");
        }
        let mut lines = vec![Line::default().add(Style::Dim, head + "STATE")];
        for worker in &self.report.workers {
            let host = text(worker, "name");
            let state = text(worker, "state");
            let style = match state {
                "online" => Style::Good,
                "unreachable" => Style::Bad,
                _ => Style::Warn,
            };
            let line = Line::default().add(Style::Bold, left(host, name) + "  ");
            let read = |name| number(worker, name);
            let none = Graph::default();
            let graphs = self.workers.get(host).unwrap_or(&none);
            let (Some(cores), Some(memory)) = (read("cpus"), read("memory")) else {
                lines.push(line.add(style, state));
                continue;
            };
            let share = |used: f64| match used {
                90.0.. => Style::Bad,
                70.0.. => Style::Warn,
                _ => Style::Good,
            };
            let cpu = graphs.cpu().map(|cpu| (cpu / cores).min(100.));
            let percent = cpu.map_or_else(|| "    -  ".into(), |cpu| format!("{cpu:>5.0}%  "));
            let line = line
                .add(
                    share(cpu.unwrap_or(0.)),
                    graph(&graphs.cpu, cores * 100., cpus),
                )
                .add(Style::Plain, left(&percent, 8));
            if small {
                lines.push(line.add(style, state));
                continue;
            }
            let used = graphs.memory.back().copied().unwrap_or(0.);
            let amount = format!("{} of {}", bytes(used), bytes(memory));
            let space = if wide { " " } else { "" };
            let gpu = read("gpu_pct").map(|pct| {
                let watts = read("gpu_w").map(|w| format!(" {w:>3.0} W"));
                (pct, format!("{pct:>3.0}%{}", watts.unwrap_or_default()))
            });
            let (load, gpu) = gpu.unwrap_or((0., "-".into()));
            let on = |job: &&Fields| text(job, "host") == host && stage(job) < Stage::Placed;
            let jobs = self.report.jobs.iter().filter(on).count();
            let line = line
                .add(
                    share(used * 100. / memory.max(1.)),
                    graph(&graphs.memory, memory, memories),
                )
                .add(Style::Plain, left(&format!("{space}{amount}"), 22))
                .add(share(load), left(&gpu, 12))
                .add(Style::Plain, format!("{jobs:>4}  "))
                .add(style, state);
            lines.push(line);
        }
        lines
    }

    fn list(&mut self, width: usize, room: usize) -> Vec<Line> {
        let jobs = &self.report.jobs;
        self.page = room;
        if jobs.is_empty() {
            let none = if self.report.scheduler.is_empty() {
                ""
            } else {
                "no jobs"
            };
            let mut lines = vec![Line::default().add(Style::Dim, none)];
            lines.resize(room, Line::default());
            return lines;
        }
        // The last line may have to say how many more there are.
        let more = self.report.more > 0;
        let rows = room.saturating_sub(usize::from(more)).max(1);
        let selected = self.selected.as_deref().and_then(|id| self.position(id));
        let place = selected.unwrap_or(self.place).min(jobs.len() - 1);
        self.scroll = (self.scroll)
            .min(jobs.len().saturating_sub(rows))
            .clamp((place + 1).saturating_sub(rows), place);
        let mut lines = Vec::new();
        for (i, job) in jobs.iter().enumerate().skip(self.scroll).take(rows) {
            let mut line = self.row(job, width);
            line.selected = selected == Some(i);
            lines.push(line);
        }
        if more && self.scroll + rows >= jobs.len() {
            let note = format!("and {} more that wait", self.report.more);
            lines.push(Line::default().add(Style::Dim, note));
        }
        lines.resize(room, Line::default());
        lines
    }

    fn row(&self, job: &Fields, width: usize) -> Line {
        let [name, host] = widths(width);
        let phase = text(job, "phase").replace('_', " ");
        let style = match (stage(job), &phase[..]) {
            (Stage::Running, _) | (_, "completed") => Style::Good,
            (Stage::Paused, _) | (_, "cancelled" | "retrying") => Style::Warn,
            (Stage::Finished, _) => Style::Bad,
            _ => Style::Dim,
        };
        let running = stage(job) < Stage::Placed;
        let dash = || "-".to_owned();
        let graph = self.jobs.get(text(job, "id"));
        let cpu = graph.filter(|_| stage(job) == Stage::Running);
        let cpu = cpu.and_then(Graph::cpu);
        let memory = number(job, "memory").filter(|_| running);
        let runtime = number(job, "runtime_ms").filter(|ms| *ms > 0.);
        let progress = match text(job, "progress") {
            // The state says why it waits or how it ended.
            _ if stage(job) >= Stage::Waiting => text(job, "status"),
            "" if stage(job) > Stage::Running => text(job, "status"),
            progress => progress,
        };
        Line::default()
            .add(style, left(&phase, 11) + " ")
            .add(Style::Plain, left(text(job, "name"), name) + " ")
            .add(Style::Dim, left(text(job, "host"), host) + " ")
            .add(
                Style::Plain,
                right(&runtime.map_or_else(dash, |ms| span(ms as u64)), 8)
                    + &right(&cpu.map_or_else(dash, |cpu| format!("{cpu:.0}%")), 7)
                    + &right(&memory.map_or_else(dash, bytes), 11)
                    + "  ",
            )
            .add(Style::Dim, progress)
    }

    /// More about the selected job.
    fn detail(&self, width: usize) -> Vec<Line> {
        let Some(job) = self.selected.as_deref().and_then(|id| self.job(id)) else {
            return Vec::new();
        };
        let get = |name| text(job, name);
        let mut first = Line::default()
            .add(Style::Bold, get("name"))
            .add(Style::Dim, format!("  {}", get("id")));
        if !get("description").is_empty() {
            first = first.add(Style::Plain, format!("  {}", get("description")));
        }
        if matches!(get("priority"), "high" | "low") {
            first = first.add(Style::Plain, format!("  {} priority", get("priority")));
        }
        let mut lines = vec![
            Line::default(),
            first,
            Line::default().add(Style::Plain, get("status")),
        ];
        if stage(job) < Stage::Placed
            && let Some(graphs) = self.jobs.get(get("id"))
        {
            let room = (width.saturating_sub(40) / 2).clamp(5, HISTORY);
            let most = |readings: &VecDeque<f64>| readings.iter().copied().fold(0., f64::max);
            let cpu = graphs.cpu().filter(|_| stage(job) == Stage::Running);
            let cpu = cpu.map_or("-".into(), |cpu| format!("{cpu:.0}%"));
            let memory = graphs.memory.back().map_or("-".into(), |n| bytes(*n));
            lines.push(
                Line::default()
                    .add(Style::Dim, "CPU ")
                    .add(
                        Style::Accent,
                        graph(&graphs.cpu, most(&graphs.cpu).max(100.), room),
                    )
                    .add(Style::Plain, format!(" {cpu}   "))
                    .add(Style::Dim, "memory ")
                    .add(
                        Style::Accent,
                        graph(&graphs.memory, most(&graphs.memory), room),
                    )
                    .add(Style::Plain, format!(" {memory}")),
            );
        }
        let engine = match get("engine") {
            "criu" => "CRIU checkpoints",
            "dmtcp" => "DMTCP checkpoints",
            _ => "no checkpoints",
        };
        let mut parts = vec![engine.to_owned()];
        if let Some(saved) = number(job, "saved") {
            let age = span(saved as u64 * 1000);
            let image = number(job, "image").map_or_else(String::new, bytes);
            parts.push(format!("last saved {age} ago, {image}"));
        } else if get("engine") != "none" && stage(job) < Stage::Placed {
            parts.push("none saved yet".into());
        }
        if let Some(n) = number(job, "restores").filter(|n| *n > 0.) {
            let times = if n == 1. {
                "once"
            } else {
                &format!("{n} times")
            };
            parts.push(format!("restored {times}"));
        }
        lines.push(Line::default().add(Style::Plain, parts.join(" · ")));
        lines
    }
}

/// The columns for the name and the worker of a job.
fn widths(width: usize) -> [usize; 2] {
    let name = (width / 4).clamp(10, 40);
    [name, (width / 10).clamp(7, 16)]
}

fn columns_of_jobs(width: usize) -> Line {
    let [name, host] = widths(width);
    let head = format!(
        "{} {} {} {}{}{}  PROGRESS",
        left("STATE", 11),
        left("NAME", name),
        left("WORKER", host),
        right("RUNTIME", 8),
        right("CPU", 7),
        right("MEMORY", 11),
    );
    Line::default().add(Style::Dim, head)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::feed::decode;

    fn report(lines: &[&str]) -> Report {
        let mut report = Report::default();
        for line in lines {
            let (kind, fields) = decode(line);
            report.add(kind, fields);
        }
        report
    }

    fn screen(app: &mut App, width: usize, height: usize) -> Vec<String> {
        let lines = app.draw(width, height);
        assert_eq!(lines.len(), height);
        let lines = lines.iter().map(|line| line.text().trim_end().to_owned());
        lines.collect()
    }

    const FLEET: [&str; 8] = [
        "scheduler\tpaused=0",
        "worker\tname=desktop\tstate=unreachable",
        "worker\tname=server\tstate=online\tat=2000\tcpus=4\tcpu_us=4000000\tmemory=17179869184\tavailable=8589934592",
        "job\tid=q-3\tname=later\tphase=waiting\tstatus=waiting for auto\tpriority=low",
        "job\tid=q-1\tname=sim\thost=server\tphase=running\tstatus=running: 3 of 9\tprogress=3 of 9\truntime_ms=60000\tcpu_us=90000000\tmemory=1073741824\tengine=dmtcp\tsaved=120\timage=2147483648\trestores=2",
        "job\tid=q-2\tname=held\thost=server\tphase=paused\tstatus=paused (manual)\tengine=none\truntime_ms=7000",
        "job\tid=q-4\tname=done\thost=server\tphase=failed\tstatus=failed (exit status: 3)\truntime_ms=3600000",
        "more\twaiting=9",
    ];

    fn app() -> App {
        let mut app = App::new("server".into());
        app.update(report(&FLEET));
        // Two seconds later, with half of the worker's CPUs busy.
        let next = FLEET.map(|line| {
            line.replace("at=2000", "at=4000")
                .replace("cpu_us=4000000", "cpu_us=8000000")
                .replace("runtime_ms=60000", "runtime_ms=62000")
                .replace("cpu_us=90000000", "cpu_us=93000000")
        });
        app.update(report(&next.each_ref().map(|line| &line[..])));
        app
    }

    #[test]
    fn the_overview_shows_workers_jobs_and_the_selected_one() {
        let mut app = app();
        let lines = screen(&mut app, 100, 20);
        let text = lines.join("\n");
        assert_eq!(
            lines[0],
            "compute  server  1 running · 10 queued · 1 paused"
        );
        assert!(lines[2].starts_with("desktop  unreachable"), "{text}");
        assert!(lines[3].contains("▅   50%"), "{text}");
        assert!(lines[3].contains("8.0 GiB of 16.0 GiB"), "{text}");
        assert!(lines[3].ends_with("2  online"), "{text}");
        assert_eq!(
            lines[6],
            "running     sim                       server        1m 2s   150%    1.0 GiB  3 of 9"
        );
        assert!(lines[7].starts_with("paused      held "), "{text}");
        assert!(lines[7].ends_with("-  paused (manual)"), "{text}");
        assert!(lines[8].ends_with("-  waiting for auto"), "{text}");
        assert!(lines[9].ends_with("-  failed (exit status: 3)"), "{text}");
        assert_eq!(lines[10], "and 9 more that wait");
        assert!(text.contains("sim  q-1"), "{text}");
        assert!(text.contains("150%   memory"), "{text}");
        let saved = "DMTCP checkpoints · last saved 2m 0s ago, 2.0 GiB · restored 2 times";
        assert!(text.contains(saved), "{text}");
        assert_eq!(lines[19], HINTS);
    }

    #[test]
    fn any_size_of_screen_works() {
        let mut app = app();
        for width in [0, 1, 20, 59, 80, 300] {
            for height in [1, 2, 5, 12, 60] {
                screen(&mut app, width, height);
            }
        }
        app.press(Key::Char('?'));
        assert!(screen(&mut app, 80, 24)[2].starts_with("  up, down"));
        app.press(Key::Char('?'));
        // The selected job stays on a small screen.
        for (key, name) in [(Key::End, "done"), (Key::Home, "sim"), (Key::Down, "held")] {
            app.press(key);
            let lines = app.draw(80, 8);
            let selected = lines.iter().find(|line| line.selected).unwrap();
            assert!(selected.text().contains(name));
        }
    }

    #[test]
    fn keys_control_the_selected_job() {
        let mut app = app();
        let id = |id: &str| id.to_owned();
        assert_eq!(
            app.press(Key::Char('c')),
            Some(Request::Do(Action::Checkpoint, id("q-1")))
        );
        app.press(Key::Down);
        assert_eq!(
            app.press(Key::Char('r')),
            Some(Request::Do(Action::Resume, id("q-2")))
        );
        app.press(Key::Down);
        let raised = Action::Priority("normal");
        assert_eq!(
            app.press(Key::Char('+')),
            Some(Request::Do(raised, id("q-3")))
        );
        assert_eq!(raised.command("q-3"), ["priority", "q-3", "normal"]);
        // A cancellation takes a yes, for the job that it named.
        assert_eq!(app.press(Key::Char('x')), None);
        let foot = screen(&mut app, 80, 24).pop().unwrap();
        assert_eq!(foot, "Cancel later? Press y to do it.");
        assert_eq!(app.press(Key::Char('n')), None);
        assert_eq!(app.press(Key::Char('y')), None);
        app.press(Key::Char('x'));
        let others = FLEET.iter().filter(|line| !line.contains("q-1"));
        app.update(report(&others.copied().collect::<Vec<_>>()));
        assert_eq!(
            app.press(Key::Char('y')),
            Some(Request::Do(Action::Cancel, id("q-3")))
        );
        app.press(Key::Down);
        assert_eq!(app.press(Key::Char('p')), None);
        assert!(screen(&mut app, 80, 24)[23].contains("has finished"));
        app.done(Action::Pause, "q-2", Some("job already finished".into()));
        assert_eq!(screen(&mut app, 80, 24)[23], "held: job already finished");
        assert_eq!(app.press(Key::Char('q')), Some(Request::Quit));
    }

    #[test]
    fn no_key_acts_on_another_job_when_the_selected_one_goes() {
        let mut app = app();
        app.press(Key::Down);
        let others = FLEET.iter().filter(|line| !line.contains("q-2"));
        let others = others.copied().collect::<Vec<_>>();
        app.update(report(&others));
        app.update(report(&others));
        assert_eq!(app.press(Key::Char('p')), None);
        assert_eq!(screen(&mut app, 80, 24)[23], "Select a job first.");
        // Its place is where the next key goes on from.
        app.press(Key::Down);
        assert_eq!(app.selected.as_deref(), Some("q-3"));
        app.update(Report::default());
        assert_eq!(app.press(Key::Char('x')), None);
        assert_eq!(app.press(Key::Down), None);
        assert_eq!(app.selected, None);
        app.update(report(&FLEET));
        assert_eq!(app.selected.as_deref(), Some("q-1"));
    }

    #[test]
    fn a_reading_that_is_repeated_does_not_count() {
        let mut app = app();
        let again = app.report.clone();
        app.update(again);
        assert_eq!(app.jobs["q-1"].cpu, [150.]);
        assert_eq!(app.workers["server"].cpu, [200.]);
    }

    #[test]
    fn the_state_of_a_worker_fits() {
        let mut app = app();
        let line = |app: &mut App, width| screen(app, width, 24)[3].clone();
        let wide = line(&mut app, 100);
        assert!(wide.contains("▅   50%"), "{wide}");
        let line80 = line(&mut app, 80);
        assert!(line80.contains("▅   50%  8.0 GiB of 16.0 GiB"), "{line80}");
        assert!(line80.ends_with("   2  online"), "{line80}");
        for width in [40, 60, 70] {
            assert_eq!(line(&mut app, width), "server      50%  online");
        }
    }

    #[test]
    fn a_log_follows_its_end_until_someone_scrolls() {
        let mut app = app();
        assert_eq!(app.press(Key::Enter), Some(Request::Open("q-1".into())));
        let add = |app: &mut App, data: &[u8]| app.log.as_mut().unwrap().add(data);
        add(&mut app, b"one\ntwo\nthree\n10%\r20%");
        let lines = screen(&mut app, 80, 5);
        assert_eq!(lines[0], "compute  log of sim  following");
        assert_eq!(lines[1..4], ["two", "three", "20%"]);
        // There is one line above.
        app.press(Key::Up);
        app.press(Key::Up);
        add(&mut app, b"\nfive\nsix");
        let lines = screen(&mut app, 80, 5);
        assert_eq!(lines[0], "compute  log of sim  3 more lines below");
        assert_eq!(lines[1..4], ["one", "two", "three"]);
        app.press(Key::End);
        assert_eq!(screen(&mut app, 80, 5)[1..4], ["20%", "five", "six"]);
        app.log.as_mut().unwrap().end();
        assert!(screen(&mut app, 80, 5)[0].ends_with("ended"));
        app.press(Key::Escape);
        assert!(app.log.is_none());
    }

    #[test]
    fn a_log_cannot_control_the_terminal() {
        assert_eq!(
            clean(b"\x1b[31mred\x1b[0m \x1b]0;title\x07ok\x08"),
            "red ok"
        );
        assert_eq!(clean(b"\x1b(B\x1b[mok"), "ok");
        assert_eq!(clean("a\u{202e}b".as_bytes()), "ab");
        assert_eq!(clean(b"a\tb\r"), "a       b");
        assert_eq!(clean(b"\x1b]0;x\x1b\\y\x1b"), "y");
        assert_eq!(clean(b"50%\r100%\r"), "100%");
        let mut log = Log::default();
        log.add(&vec![b'x'; 3 * LINE]);
        assert_eq!(log.partial.len(), LINE);
        log.add(b"\rnew\n");
        assert_eq!(log.lines, ["new"]);
        log.add("x".repeat(3 * LINE).as_bytes());
        log.add(b"\r");
        log.add(b"\n");
        assert_eq!(log.lines, ["new", &"x".repeat(LINE)]);
        log.add("y\n".repeat(LINES + 5).as_bytes());
        assert_eq!(log.lines.len(), LINES);
    }

    #[test]
    fn sizes_are_short() {
        assert_eq!(bytes(0.), "0 B");
        assert_eq!(bytes(999.), "999 B");
        assert_eq!(bytes(1000.), "1.0 KiB");
        assert_eq!(bytes(1023. * 1024.), "1.0 MiB");
        assert_eq!(bytes(200. * 1024. * 1024.), "200 MiB");
    }
}
