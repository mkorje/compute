//! `compute top`: the workers and jobs of a scheduler on one screen, with
//! controls. A single connection brings what changes, and only actions and
//! logs open another.
pub mod feed;
mod screen;
mod view;

use std::ffi::c_int;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Duration;

use screen::{Key, Screen};
use view::{Action, App, Report, Request};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// What the threads that wait for something tell the one that draws.
enum Event {
    Keys(Vec<Key>),
    Report(Report),
    /// The connection ended, and why. Without any report yet, the first try
    /// has failed.
    Lost(String),
    Done(Action, String, Option<String>),
    /// Data of the log that was opened as this one, or None at its end.
    Log(usize, Option<Vec<u8>>),
}

/// `compute scheduler VERB` on the scheduler HOST or here. The screen leaves
/// no place for a prompt.
fn scheduler(host: Option<&OsStr>, verb: &str) -> Result<Command> {
    let mut command = match host {
        Some(host) => crate::client::unattended(host, verb),
        None => {
            let mut command = Command::new(std::env::current_exe()?);
            command.args(["scheduler", verb]).stdin(Stdio::null());
            command
        }
    };
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    Ok(command)
}

/// The last line that CHILD wrote to its standard error, or how it ended.
fn failure(mut child: Child) -> Option<String> {
    let mut errors = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut errors);
    }
    let status = match child.wait() {
        Ok(status) if status.success() => return None,
        Ok(status) => status.to_string(),
        Err(err) => err.to_string(),
    };
    let last = errors.lines().rfind(|line| !line.trim().is_empty());
    let last = last.map(|line| line.trim().trim_start_matches("compute: "));
    Some(last.map_or(status, str::to_owned))
}

/// Send what is typed until nothing more can be.
fn listen(send: SyncSender<Event>) {
    let mut input = [0; 1024];
    loop {
        let keys = match std::io::stdin().read(&mut input) {
            Ok(0) | Err(_) => vec![Key::Char('q')],
            Ok(n) => screen::keys(&input[..n]),
        };
        if send.send(Event::Keys(keys)).is_err() {
            return;
        }
    }
}

/// Send the scheduler's reports, and connect again when that ends.
fn follow(host: Option<OsString>, send: SyncSender<Event>) {
    loop {
        let why = match scheduler(host.as_deref(), "feed").and_then(|mut c| Ok(c.spawn()?)) {
            Err(err) => err.to_string(),
            Ok(mut child) => {
                let output = BufReader::new(child.stdout.take().unwrap());
                let mut report = Report::default();
                for line in output.lines().map_while(std::io::Result::ok) {
                    match feed::decode(&line) {
                        ("end", _) => {
                            let report = std::mem::take(&mut report);
                            if send.send(Event::Report(report)).is_err() {
                                return;
                            }
                        }
                        (kind, fields) => report.add(kind, fields),
                    }
                }
                failure(child).unwrap_or_else(|| "it ended".into())
            }
        };
        if send.send(Event::Lost(why)).is_err() {
            return;
        }
        thread::sleep(Duration::from_secs(5));
    }
}

/// Follows the log of a job until it is dropped, in a process group of its
/// own. On the scheduler's host it has started SSH itself.
struct Follower(Child);

impl Drop for Follower {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn kill(pid: c_int, signal: c_int) -> c_int;
        }
        // SAFETY: the child has not been waited for, so the group is its own.
        unsafe { kill(-(self.0.id() as c_int), crate::supervise::SIGKILL) };
        let _ = self.0.wait();
    }
}

impl Follower {
    /// Send what COMMAND prints as log NUMBER.
    fn open(command: &mut Command, number: usize, send: SyncSender<Event>) -> Result<Self> {
        let mut child = command.stderr(Stdio::null()).process_group(0).spawn()?;
        let mut output = child.stdout.take().unwrap();
        thread::spawn(move || {
            let mut data = vec![0; 1 << 16];
            while let Ok(n @ 1..) = output.read(&mut data) {
                if send
                    .send(Event::Log(number, Some(data[..n].to_vec())))
                    .is_err()
                {
                    return;
                }
            }
            let _ = send.send(Event::Log(number, None));
        });
        Ok(Self(child))
    }
}

/// `compute top`, for the scheduler HOST or the one on this host.
pub fn command(args: &[OsString], host: Option<&OsStr>) -> Result<()> {
    if !args.is_empty() {
        return Err(crate::help::usage("top").into());
    }
    if host.is_none() && !crate::queue::scheduling() {
        return Err("compute top shows a scheduler".into());
    }
    let screen = Screen::open()?;
    // Bounded, so that a long log waits for the screen.
    let (send, events) = mpsc::sync_channel(64);
    let (keys, reports, remote) = (send.clone(), send.clone(), host.map(OsStr::to_owned));
    thread::spawn(move || listen(keys));
    thread::spawn(move || follow(remote, reports));
    let mut app = App::new(host.map_or("this host".into(), |host| {
        host.to_string_lossy().into_owned()
    }));
    // Dropping one closes its connection.
    let mut follower: Option<Follower> = None;
    let mut opened = 0;
    let mut connected = false;
    let mut shown = None;
    loop {
        let size = Screen::size();
        if shown != Some(size) {
            screen.draw(&app.draw(size.0, size.1), size.0)?;
            shown = Some(size);
        }
        if screen::ended() {
            return Ok(());
        }
        let event = match events.recv_timeout(Duration::from_millis(200)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        shown = None;
        // Show what a busy log has sent so far, not every step.
        for event in std::iter::once(event).chain(events.try_iter().take(64)) {
            match event {
                Event::Report(report) => {
                    connected = true;
                    app.update(report);
                }
                // A scheduler from before this, or a wrong name.
                Event::Lost(why) if !connected => return Err(why.into()),
                Event::Lost(why) => app.lost = Some(why),
                Event::Done(action, id, error) => app.done(action, &id, error),
                Event::Log(number, data) if number == opened => {
                    if let Some(log) = &mut app.log {
                        match data {
                            Some(data) => log.add(&data),
                            None => log.end(),
                        }
                    }
                }
                Event::Log(..) => {}
                Event::Keys(keys) => {
                    for key in keys {
                        match app.press(key) {
                            None => {}
                            Some(Request::Quit) => return Ok(()),
                            Some(Request::CloseLog) => drop(follower.take()),
                            Some(Request::Open(id)) => {
                                opened += 1;
                                let mut command = scheduler(host, "follow")?;
                                let new = Follower::open(command.arg(id), opened, send.clone())?;
                                drop(follower.replace(new));
                            }
                            Some(Request::Do(action, id)) => {
                                act(host, action, id, send.clone())?;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Do ACTION to job ID, and tell how it went.
fn act(host: Option<&OsStr>, action: Action, id: String, send: SyncSender<Event>) -> Result<()> {
    let words = action.command(&id);
    let mut command = scheduler(host, words[0])?;
    command.args(&words[1..]).stdout(Stdio::null());
    thread::spawn(move || {
        let error = match command.spawn() {
            Ok(child) => failure(child),
            Err(err) => Some(err.to_string()),
        };
        let _ = send.send(Event::Done(action, id, error));
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn closing_a_log_ends_everything_behind_it() {
        let (send, events) = mpsc::sync_channel(4);
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 60 & echo $!; wait"]);
        let command = command.stdout(Stdio::piped());
        let follower = Follower::open(command, 7, send).unwrap();
        let Ok(Event::Log(7, Some(pid))) = events.recv() else {
            panic!("no output");
        };
        let pid = String::from_utf8(pid).unwrap();
        let status = format!("/proc/{}/status", pid.trim());
        assert!(std::fs::exists(&status).unwrap());
        drop(follower);
        assert!(matches!(events.recv(), Ok(Event::Log(7, None))));
        // It may stay a zombie where nothing adopts it.
        let ended = || std::fs::read_to_string(&status).map_or(true, |s| s.contains("\tZ ("));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ended() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
    }
}
