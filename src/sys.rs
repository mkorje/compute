//! What more than one module needs of the C library, declared once. compute
//! has no dependencies, so each module declares what it alone needs.
use std::ffi::{c_char, c_int, c_ulong, c_void};
use std::io;
use std::os::fd::RawFd;

/// What poll waits for on a descriptor, and what it found.
#[repr(C)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

unsafe extern "C" {
    pub fn close(fd: c_int) -> c_int;
    pub fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    pub fn kill(pid: c_int, signal: c_int) -> c_int;
    pub fn openat(dir: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    pub fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
    pub fn prctl(option: c_int, ...) -> c_int;
    pub fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize;
}

const F_SETFD: c_int = 2;
const FD_CLOEXEC: c_int = 1;

pub const O_WRONLY: c_int = 1;
pub const O_CLOEXEC: c_int = 0o2_000_000;
pub const O_PATH: c_int = 0o10_000_000;
// Shared by x86, Arm, RISC-V and PowerPC.
pub const O_NONBLOCK: c_int = 0o4000;
// Not every architecture shares the generic value.
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64"
))]
pub const O_NOFOLLOW: c_int = 0o100_000;
#[cfg(not(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64"
)))]
pub const O_NOFOLLOW: c_int = 0o400_000;

/// Choose whether programs that this process executes keep FD. It only makes a
/// system call, so it can run between fork and exec.
pub fn set_inherited(fd: RawFd, kept: bool) -> io::Result<()> {
    let flags = if kept { 0 } else { FD_CLOEXEC };
    // SAFETY: F_SETFD takes one integer argument, and fails unless FD is open.
    if unsafe { fcntl(fd, F_SETFD, flags) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
