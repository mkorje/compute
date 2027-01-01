//! What more than one module needs of the C library, declared once. compute
//! has no dependencies, so each module declares what it alone needs.
use std::ffi::{c_char, c_int, c_long, c_ulong, c_void};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

/// What poll waits for on a descriptor, and what it found.
#[repr(C)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

/// The C library's struct tm.
#[repr(C)]
pub struct Tm {
    pub second: c_int,
    pub minute: c_int,
    pub hour: c_int,
    pub day: c_int,
    pub month: c_int,
    pub year: c_int,
    pub weekday: c_int,
    yearday: c_int,
    dst: c_int,
    offset: c_long,
    zone: *const c_char,
}

unsafe extern "C" {
    pub fn close(fd: c_int) -> c_int;
    pub fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    fn getsockopt(
        socket: c_int,
        level: c_int,
        name: c_int,
        value: *mut c_void,
        length: *mut u32,
    ) -> c_int;
    pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    pub fn kill(pid: c_int, signal: c_int) -> c_int;
    fn localtime_r(time: *const i64, tm: *mut Tm) -> *mut Tm;
    pub fn openat(dir: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    pub fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
    pub fn prctl(option: c_int, ...) -> c_int;
    fn sched_getaffinity(pid: c_int, size: usize, mask: *mut usize) -> c_int;
    fn sched_setaffinity(pid: c_int, size: usize, mask: *const usize) -> c_int;
    pub fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize;
}

/// The bits in each word of a CPU mask.
const WORD: usize = usize::BITS as usize;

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

const SOL_SOCKET: c_int = 1;
#[cfg(any(target_arch = "powerpc", target_arch = "powerpc64"))]
const SO_PEERCRED: c_int = 21;
#[cfg(not(any(target_arch = "powerpc", target_arch = "powerpc64")))]
const SO_PEERCRED: c_int = 17;

/// The process that connected SOCKET, as the kernel recorded it then.
pub fn peer(socket: &UnixStream) -> io::Result<u32> {
    // The C library's struct ucred: a process, its user and its group.
    let mut peer = [0u32; 3];
    let mut length = size_of_val(&peer) as u32;
    // SAFETY: the kernel writes at most LENGTH bytes to PEER.
    let result = unsafe {
        getsockopt(
            socket.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            peer.as_mut_ptr().cast(),
            &mut length,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(peer[0])
}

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

/// The CPUs that this thread may run on.
pub fn cpus() -> io::Result<Vec<usize>> {
    let mut mask = [0usize; 128];
    // SAFETY: the kernel fills a writable bitset for the calling thread.
    if unsafe { sched_getaffinity(0, size_of_val(&mask), mask.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((0..mask.len() * WORD)
        .filter(|cpu| mask[cpu / WORD] & (1 << (cpu % WORD)) != 0)
        .collect())
}

/// Add CPU to MASK, a bitset for set_cpus.
pub fn add_cpu(mask: &mut Vec<usize>, cpu: usize) {
    if mask.len() <= cpu / WORD {
        mask.resize(cpu / WORD + 1, 0);
    }
    mask[cpu / WORD] |= 1 << (cpu % WORD);
}

/// Have this thread run only on the CPUs in MASK. It only makes a system call,
/// so it can run between fork and exec.
pub fn set_cpus(mask: &[usize]) -> io::Result<()> {
    // SAFETY: the mask is a live buffer of the given length.
    if unsafe { sched_setaffinity(0, size_of_val(mask), mask.as_ptr()) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// SECONDS since the epoch in this host's time zone.
pub fn local_time(seconds: i64) -> Option<Tm> {
    let mut tm = MaybeUninit::uninit();
    // SAFETY: localtime_r reads the time and fills the whole struct, unless
    // it returns null.
    unsafe {
        if localtime_r(&seconds, tm.as_mut_ptr()).is_null() {
            None
        } else {
            Some(tm.assume_init())
        }
    }
}
