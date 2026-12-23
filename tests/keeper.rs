//! compute-keeper's sessions, driven as the drain and supervisors drive them.
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Command;

#[allow(dead_code)]
#[path = "../src/keeper.rs"]
mod keeper;

unsafe extern "C" {
    fn fcntl(fd: i32, command: i32, ...) -> i32;
}

/// Ask the keeper for a session, as the drain does for each CRIU job.
fn session(control: &UnixStream) -> UnixStream {
    let (ours, theirs) = UnixStream::pair().unwrap();
    keeper::send(control, &[b"session"], &[theirs.as_fd()]).unwrap();
    ours
}

fn ask(session: &UnixStream, fields: &[&[u8]]) -> Vec<Vec<u8>> {
    keeper::send(session, fields, &[]).unwrap();
    keeper::receive(session).unwrap().unwrap().0
}

#[test]
fn each_supervisor_has_its_own_session() {
    let (control, theirs) = UnixStream::pair().unwrap();
    let fd = theirs.as_raw_fd();
    let mut command = Command::new(env!("CARGO_BIN_EXE_compute-keeper"));
    command
        .args(["--serve", "true"])
        .env(keeper::SOCKET, fd.to_string());
    // SAFETY: F_SETFD takes one integer argument.
    unsafe {
        command.pre_exec(move || match fcntl(fd, 2, 0) {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        })
    };
    let mut keeper = command.spawn().unwrap();
    drop(theirs);

    let first = session(&control);
    assert_eq!(ask(&first, &[b"wait"]), [b"idle"]);
    // A supervisor that dies while waiting leaves its request behind.
    keeper::send(&first, &[b"wait"], &[]).unwrap();
    let second = session(&control);
    // The next supervisor reads only its own replies.
    assert_eq!(
        ask(&second, &[b"dump", b"/images", b"0", b"0"]),
        [&b"error"[..], b"no running job to checkpoint"]
    );
    assert_eq!(
        ask(&second, &[b"chmod"]),
        [&b"error"[..], b"invalid request: unknown"]
    );
    assert_eq!(
        ask(&second, &[b"signal", b"kill"]),
        [&b"error"[..], b"no running job"]
    );
    assert_eq!(ask(&second, &[b"wait"]), [b"idle"]);
    // The keeper stops once the drain has gone.
    drop(control);
    assert!(keeper.wait().unwrap().success());
}
