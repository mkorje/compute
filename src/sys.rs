//! What more than one module needs of the C library, declared once. compute
//! has no dependencies, so each module declares what it alone needs.
use std::ffi::{c_char, c_int, c_ulong, c_void};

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
