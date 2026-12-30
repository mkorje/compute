//! How many jobs are at which stage, on one line for a status bar.
//!
//! Most bars and widgets either show the first line that a command prints or
//! follow the lines of one that keeps running. This prints both, as plain
//! text or as JSON with that text and each number, and leaves how it looks
//! to them.
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use crate::client::Stream;
use crate::jobs::{self, quote, read};
use crate::queue;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// What a follower shows while it has no connection to the scheduler.
const OFFLINE: &str = "scheduler unreachable";

/// The unfinished jobs of a scheduler.
#[derive(Debug, Default, PartialEq)]
struct Counts {
    running: usize,
    /// Held by the scheduler, or yet to start on a worker.
    queued: usize,
    paused: usize,
    /// On a worker that the scheduler could not reach, or whose result it
    /// could not collect, when it last tried.
    stalled: usize,
}

impl Counts {
    fn read(root: &Path) -> io::Result<Self> {
        let mut counts = Self::default();
        let held = queue::paused(root);
        for id in queue::ids(root)? {
            let dir = root.join(id);
            // A result waits only for the worker to acknowledge it.
            if !dir.join("route").exists() || dir.join("result").exists() {
                continue;
            }
            let number = if read(&dir, "assigned").contains(' ') {
                counts.reported(&read(&dir, "progress"))
            } else if held || dir.join("paused").exists() {
                &mut counts.paused
            } else {
                &mut counts.queued
            };
            *number += 1;
        }
        Ok(counts)
    }

    /// The number that counts a job whose PROGRESS is the state that its
    /// worker last reported, as from `jobs::state`, or else why the
    /// scheduler has none.
    fn reported(&mut self, progress: &str) -> &mut usize {
        let is = |states: &[&str]| states.iter().any(|state| progress.starts_with(state));
        if is(&["running", "cancelling"]) {
            &mut self.running
        } else if is(&["paused", "waiting for disk space to continue"]) {
            &mut self.paused
        } else if progress.is_empty()
            || is(&["accepted", "queued", "retrying", "waiting for disk space"])
        {
            &mut self.queued
        } else {
            &mut self.stalled
        }
    }

    fn all(&self) -> [(&'static str, usize); 4] {
        [
            ("running", self.running),
            ("queued", self.queued),
            ("paused", self.paused),
            ("stalled", self.stalled),
        ]
    }

    fn text(&self) -> String {
        let some = self.all().into_iter().filter(|(_, n)| *n > 0);
        let some: Vec<_> = some.map(|(stage, n)| format!("{n} {stage}")).collect();
        if some.is_empty() {
            "no jobs".into()
        } else {
            some.join(" · ")
        }
    }

    fn line(&self, json: bool) -> String {
        if json {
            record(&self.text(), self.all().map(|(stage, n)| (stage, Some(n))))
        } else {
            self.text()
        }
    }
}

fn record(text: &str, numbers: [(&str, Option<usize>); 4]) -> String {
    let numbers = numbers.map(|(stage, n)| {
        let n = n.map_or_else(|| "null".into(), |n| n.to_string());
        format!(",\"{stage}\":{n}")
    });
    format!("{{\"text\":{}{}}}", quote(text), numbers.concat())
}

/// The line that stands for numbers that nobody knows.
fn offline(json: bool) -> String {
    if json {
        record(
            OFFLINE,
            Counts::default().all().map(|(stage, _)| (stage, None)),
        )
    } else {
        OFFLINE.into()
    }
}

fn say(line: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{line}")?;
    out.flush()
}

/// `compute counts ARGS`, on the scheduler REMOTE or the one on this host.
pub fn command(args: &[OsString], remote: Option<&OsStr>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let (mut json, mut follow) = (false, false);
    for arg in args {
        match arg.to_str() {
            Some("--json") => json = true,
            Some("--follow" | "-f") => follow = true,
            _ => return Err(crate::help::usage("counts").into()),
        }
    }
    match remote {
        Some(host) if follow => {
            let host = host.to_str().ok_or("invalid scheduler alias")?;
            relay(host, json)
        }
        Some(host) => {
            // A bar may ask on a timer, with a key that can do little else.
            let mut ssh = crate::client::unattended(host, "counts");
            Err(ssh.args(args).exec().into())
        }
        None if !queue::scheduling() => Err("only a scheduler counts jobs".into()),
        None => show(&queue::root(), json, follow),
    }
}

/// Print the counts of the scheduler's jobs in ROOT, and with FOLLOW go on
/// with each change.
fn show(root: &Path, json: bool, follow: bool) -> Result<()> {
    let mut last = None;
    loop {
        let counts = Counts::read(root)?;
        if last.as_ref() != Some(&counts) {
            say(&counts.line(json))?;
            last = Some(counts);
        }
        if !follow {
            return Ok(());
        }
        if jobs::reader_gone() {
            std::process::exit(jobs::READER_GONE);
        }
        thread::sleep(Duration::from_secs(1));
    }
}

/// Print what `show` does on scheduler HOST, for as long as anyone reads it,
/// and say so when the connection is lost: a bar would otherwise go on
/// showing the last numbers.
fn relay(host: &str, json: bool) -> Result<()> {
    let args = &["--follow", "--json"][..1 + usize::from(json)];
    let second = Duration::from_secs(1);
    let mut delay = 5;
    let mut lost = false;
    loop {
        let mut stream = Stream::open(host, "counts", args, lost)?;
        let (send, lines) = mpsc::channel();
        if let Some(mut output) = stream.output.take() {
            thread::spawn(move || {
                let mut line = String::new();
                // A lost connection can cut a line short.
                while output.read_line(&mut line).is_ok() && line.ends_with('\n') {
                    if send.send(line.trim_end().to_owned()).is_err() {
                        break;
                    }
                    line.clear();
                }
            });
        }
        loop {
            match lines.recv_timeout(second) {
                Ok(line) => {
                    say(&line)?;
                    (delay, lost) = (5, false);
                }
                Err(RecvTimeoutError::Timeout) if jobs::reader_gone() => {
                    drop(stream);
                    std::process::exit(jobs::READER_GONE);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let status = stream.ssh.wait()?;
        // Also before giving up, since a bar may keep the last line.
        if !lost {
            say(&offline(json))?;
            lost = true;
        }
        // SSH itself fails with 255, and also when the scheduler shuts down.
        if status.code() != Some(255) {
            return Err(format!("{host} cannot follow counts ({status})").into());
        }
        for _ in 0..delay {
            if jobs::reader_gone() {
                std::process::exit(jobs::READER_GONE);
            }
            thread::sleep(second);
        }
        delay = (delay * 2).min(60);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn each_unfinished_job_counts_once() {
        let root = std::env::temp_dir().join(format!("compute-counts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let read = || Counts::read(&root).unwrap();
        assert_eq!(read().text(), "no jobs");
        let mut next = 0;
        let mut job = |files: &[(&str, &str)]| {
            next += 1;
            let dir = root.join(format!("q-{next:020}"));
            fs::create_dir(&dir).unwrap();
            for (name, data) in files {
                fs::write(dir.join(name), data).unwrap();
            }
        };
        let (route, assigned) = (("route", "auto 0"), ("assigned", "server key"));
        for progress in [
            "running / recovering",
            "running: 3 of 9, paused",
            "paused (manual)",
            "queued",
            "accepted",
            "retrying",
            "waiting for disk space",
            "waiting for disk space to continue",
            "worker unavailable or receipt missing, keeping assignment",
        ] {
            job(&[route, assigned, ("progress", progress)]);
        }
        // Its delivery is under way.
        job(&[route, assigned]);
        job(&[route]);
        job(&[route, ("paused", "")]);
        // One that has ended, and one whose worker has yet to hear that its
        // result has arrived.
        job(&[assigned, ("progress", "running"), ("result", "completed")]);
        job(&[
            route,
            assigned,
            ("progress", "running"),
            ("result", "completed"),
        ]);
        let counts = read();
        let text = "2 running · 6 queued · 3 paused · 1 stalled";
        assert_eq!(counts.line(false), text);
        assert_eq!(
            counts.line(true),
            format!(r#"{{"text":"{text}","running":2,"queued":6,"paused":3,"stalled":1}}"#)
        );
        // A pause of the whole fleet also holds back what has no worker yet.
        fs::write(root.join("paused"), "").unwrap();
        assert_eq!(read().text(), "2 running · 5 queued · 4 paused · 1 stalled");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_follower_knows_no_numbers_without_a_connection() {
        assert_eq!(
            offline(true),
            r#"{"text":"scheduler unreachable","running":null,"queued":null,"paused":null,"stalled":null}"#
        );
    }
}
