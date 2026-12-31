//! Continue a restored job's clocks from its last checkpoint.
//!
//! An image holds absolute CLOCK_MONOTONIC deadlines, such as an interrupted
//! sleep's, but the clock restarts near zero at boot. A job restored after a
//! reboot would wait until the host caught up with its old uptime. The job's
//! monotonic and boot clocks are recorded before each image: by the hook for
//! DMTCP and by compute-keeper's warden for CRIU. The job is restored in a
//! time namespace offset so that both clocks continue from that record, as
//! CRIU does for jobs that already have one. The drain creates a DMTCP
//! job's inside a user namespace of its own. compute-keeper creates a CRIU
//! job's, which needs CAP_SYS_ADMIN and CAP_SYS_TIME, since CRIU's
//! capabilities would not reach into a user namespace. Downtime passes like
//! a suspend that the job never sees, while CLOCK_REALTIME still follows
//! the host.
use std::ffi::{CStr, c_char, c_int, c_long};
use std::fmt::Write;
use std::io;

use crate::sys::{O_CLOEXEC, O_WRONLY, close, write};

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: c_long,
}

unsafe extern "C" {
    fn clock_gettime(clock: c_int, time: *mut Timespec) -> c_int;
    fn unshare(flags: c_int) -> c_int;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn getuid() -> u32;
    fn getgid() -> u32;
}

const CLOCK_MONOTONIC: c_int = 1;
const CLOCK_BOOTTIME: c_int = 7;
const CLONE_NEWTIME: c_int = 0x80;
const CLONE_NEWUSER: c_int = 0x1000_0000;
const NANOS: i128 = 1_000_000_000;
// The kernel keeps a namespace's clocks below half of KTIME_MAX.
const LIMIT: i128 = (i64::MAX as i128 / NANOS / 2) * NANOS;

/// The record's name, in a DMTCP job's task directory or a CRIU image.
pub const RECORD: &str = "clock";

const CLOCKS: [(&str, c_int); 2] = [("monotonic", CLOCK_MONOTONIC), ("boottime", CLOCK_BOOTTIME)];

/// CLOCK_MONOTONIC in microseconds, as logind reports its timestamps.
pub fn monotonic_us() -> io::Result<u64> {
    Ok((now(CLOCK_MONOTONIC)? / 1000) as u64)
}

fn now(clock: c_int) -> io::Result<i128> {
    let mut time = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the kernel fills the timespec.
    if unsafe { clock_gettime(clock, &mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(i128::from(time.tv_sec) * NANOS + i128::from(time.tv_nsec))
}

/// The record's clocks in nanoseconds, in the order of CLOCKS. The job can
/// rewrite it, so accept only values the kernel would.
fn parse(record: &[u8]) -> Option<[i128; 2]> {
    let text = std::str::from_utf8(record).ok()?;
    let mut lines = text.lines();
    let mut values = [0; 2];
    for ((name, _), value) in CLOCKS.iter().zip(&mut values) {
        let mut fields = lines.next()?.split(' ');
        if fields.next()? != *name {
            return None;
        }
        let seconds: i128 = fields.next()?.parse().ok()?;
        let nanos: i128 = fields.next()?.parse().ok()?;
        if fields.next().is_some() || !(0..NANOS).contains(&nanos) {
            return None;
        }
        *value = seconds * NANOS + nanos;
        if !(0..LIMIT).contains(value) {
            return None;
        }
    }
    lines.next().is_none().then_some(values)
}

/// The clocks now, as a record. Used by compute-keeper.
#[allow(dead_code)]
pub fn record() -> io::Result<String> {
    let mut text = String::new();
    for (name, clock) in CLOCKS {
        let now = now(clock)?;
        let _ = writeln!(text, "{name} {} {}", now / NANOS, now % NANOS);
    }
    Ok(text)
}

/// Offsets that continue the clocks of RECORD from now, in timens_offsets
/// format, or None for a record that the kernel would refuse.
pub fn continuing(record: &[u8]) -> io::Result<Option<String>> {
    let Some(saved) = parse(record) else {
        return Ok(None);
    };
    let host = [now(CLOCKS[0].1)?, now(CLOCKS[1].1)?];
    Ok(Some(offsets(saved, host)))
}

/// Give the programs that this process runs a time namespace with OFFSETS
/// from continuing. The process itself keeps its clocks until it executes
/// one. It needs CAP_SYS_ADMIN and CAP_SYS_TIME, and neither allocates nor
/// takes locks. Used by compute-keeper.
#[allow(dead_code)]
pub fn enter_offset(offsets: &str) -> io::Result<()> {
    // SAFETY: unshare takes only flags.
    if unsafe { unshare(CLONE_NEWTIME) } != 0 {
        return Err(io::Error::last_os_error());
    }
    write_file(c"/proc/self/timens_offsets", offsets.as_bytes())
}

/// Offsets that move the host's clocks to SAVED, in timens_offsets format.
fn offsets(saved: [i128; 2], host: [i128; 2]) -> String {
    let mut text = String::new();
    for ((name, _), (saved, host)) in CLOCKS.iter().zip(saved.into_iter().zip(host)) {
        let offset = saved - host;
        let _ = writeln!(
            text,
            "{name} {} {}",
            offset.div_euclid(NANOS),
            offset.rem_euclid(NANOS)
        );
    }
    text
}

/// What a restored job needs to enter its namespaces, prepared before fork.
pub struct Namespaces {
    uid_map: String,
    gid_map: String,
    offsets: String,
}

impl Namespaces {
    /// Namespaces whose clocks continue from RECORD, or None for a record
    /// that the kernel would refuse.
    pub fn continuing(record: &[u8]) -> io::Result<Option<Self>> {
        let Some(offsets) = continuing(record)? else {
            return Ok(None);
        };
        // SAFETY: neither call can fail.
        let (uid, gid) = unsafe { (getuid(), getgid()) };
        Ok(Some(Self {
            uid_map: format!("{uid} {uid} 1\n"),
            gid_map: format!("{gid} {gid} 1\n"),
            offsets,
        }))
    }

    /// Run between fork and exec, before entering Landlock. The program
    /// starts in the new namespaces as the same user, without capabilities.
    /// Where the kernel allows no user namespace, the job keeps the host's
    /// clocks. It neither allocates nor takes locks.
    pub fn enter(&self) -> io::Result<()> {
        // SAFETY: unshare takes only flags. One call creates both or neither.
        if unsafe { unshare(CLONE_NEWUSER | CLONE_NEWTIME) } != 0 {
            warn(
                b"compute: cannot create namespaces, so the restored job keeps the host's clocks\n",
            );
            return Ok(());
        }
        write_file(c"/proc/self/setgroups", b"deny")?;
        write_file(c"/proc/self/uid_map", self.uid_map.as_bytes())?;
        write_file(c"/proc/self/gid_map", self.gid_map.as_bytes())?;
        if write_file(c"/proc/self/timens_offsets", self.offsets.as_bytes()).is_err() {
            warn(b"compute: cannot set the restored job's clocks\n");
        }
        Ok(())
    }
}

fn warn(message: &[u8]) {
    // SAFETY: the buffer is valid for its length. The log is standard error.
    let _ = unsafe { write(2, message.as_ptr().cast(), message.len()) };
}

fn write_file(path: &CStr, data: &[u8]) -> io::Result<()> {
    // SAFETY: the path is NUL-terminated and the flags create nothing.
    let fd = unsafe { open(path.as_ptr(), O_WRONLY | O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // These files take their contents in a single write.
    // SAFETY: the buffer is valid for its length, and fd is ours to close.
    let written = unsafe { write(fd, data.as_ptr().cast(), data.len()) };
    let error = io::Error::last_os_error();
    // SAFETY: nothing else uses the descriptor.
    unsafe { close(fd) };
    if written != data.len() as isize {
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_parse_only_within_the_kernel_limits() {
        let record = b"monotonic 80193 531772871\nboottime 80200 5\n";
        assert_eq!(
            parse(record),
            Some([80_193_531_772_871, 80_200_000_000_005])
        );
        for bad in [
            &b"monotonic 1 0\n"[..],
            b"boottime 1 0\nmonotonic 1 0\n",
            b"monotonic -1 0\nboottime 1 0\n",
            b"monotonic 1 1000000000\nboottime 1 0\n",
            b"monotonic 1 0\nboottime 99999999999999 0\n",
            b"monotonic 1 0 2\nboottime 1 0\n",
            b"monotonic 1 0\nboottime 1 0\nextra\n",
        ] {
            assert_eq!(parse(bad), None, "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn records_parse() {
        let record = record().unwrap();
        let [monotonic, boottime] = parse(record.as_bytes()).unwrap();
        assert!(monotonic <= boottime);
        let offsets = continuing(record.as_bytes()).unwrap().unwrap();
        // Read moments later, so the host is barely ahead.
        assert!(offsets.starts_with("monotonic -1 ") || offsets.starts_with("monotonic 0 "));
    }

    #[test]
    fn offsets_continue_from_the_record() {
        let saved = [80_193_531_772_871, 80_200_000_000_000];
        // After a reboot the host is behind, and within one boot ahead.
        assert_eq!(
            offsets(saved, [62_195_586_119_027, 62_196_000_000_000]),
            "monotonic 17997 945653844\nboottime 18004 0\n"
        );
        assert_eq!(
            offsets(saved, [90_000_000_000_000, 90_000_000_000_001]),
            "monotonic -9807 531772871\nboottime -9801 999999999\n"
        );
    }
}
