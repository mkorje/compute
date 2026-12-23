//! Give up a CRIU worker's capabilities.
//!
//! systemd grants a CRIU worker CAP_CHECKPOINT_RESTORE, CAP_SYS_PTRACE,
//! CAP_SYS_ADMIN and CAP_SYS_TIME as ambient capabilities, which it also
//! places in the inheritable set, and hands them to every process of the
//! unit. Only compute-keeper, its wardens and the CRIU dumps and restores
//! they run keep any, and only the keeper keeps the last two. compute
//! clears them all at startup.
use std::ffi::{c_int, c_ulong};
use std::fs;
use std::io;

#[repr(C)]
struct Header {
    version: u32,
    pid: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Data {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

unsafe extern "C" {
    fn prctl(option: c_int, ...) -> c_int;
    fn capget(header: *mut Header, data: *mut Data) -> c_int;
    fn capset(header: *mut Header, data: *const Data) -> c_int;
}

const PR_CAP_AMBIENT: c_int = 47;
const PR_CAP_AMBIENT_LOWER: c_ulong = 3;
const PR_CAP_AMBIENT_CLEAR_ALL: c_ulong = 4;
const VERSION_3: u32 = 0x2008_0522;
pub const CAP_SYS_PTRACE: c_ulong = 19;
#[allow(dead_code)]
pub const CAP_SYS_ADMIN: c_ulong = 21;
#[allow(dead_code)]
pub const CAP_SYS_TIME: c_ulong = 25;

fn check(result: c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn clear_ambient() -> io::Result<()> {
    // SAFETY: PR_CAP_AMBIENT takes three further integer arguments.
    check(unsafe {
        prctl(
            PR_CAP_AMBIENT,
            PR_CAP_AMBIENT_CLEAR_ALL,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    })
}

/// Give up every capability for good. It neither allocates nor takes locks,
/// so it can run between fork and exec.
pub fn clear() -> io::Result<()> {
    clear_ambient()?;
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let data = [Data::default(); 2];
    // SAFETY: version 3 reads two Data entries. Lowering needs no privilege.
    check(unsafe { capset(&mut header, data.as_ptr()) })
}

/// Give up CAP in every set, for this process and the programs it runs.
/// It neither allocates nor takes locks, so it can run between fork and exec.
pub fn lower(cap: c_ulong) -> io::Result<()> {
    // SAFETY: PR_CAP_AMBIENT takes three further integer arguments.
    check(unsafe {
        prctl(
            PR_CAP_AMBIENT,
            PR_CAP_AMBIENT_LOWER,
            cap,
            0 as c_ulong,
            0 as c_ulong,
        )
    })?;
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let mut data = [Data::default(); 2];
    // SAFETY: version 3 reads and writes two Data entries.
    check(unsafe { capget(&mut header, data.as_mut_ptr()) })?;
    let half = &mut data[cap as usize / 32];
    let bit = !(1u32 << (cap % 32));
    half.effective &= bit;
    half.permitted &= bit;
    half.inheritable &= bit;
    // SAFETY: as above. Lowering needs no privilege.
    check(unsafe { capset(&mut header, data.as_ptr()) })
}

/// Whether any thread of PID holds a capability in any set.
pub fn held(pid: u32) -> io::Result<bool> {
    for task in fs::read_dir(format!("/proc/{pid}/task"))? {
        let status = fs::read_to_string(task?.path().join("status"))?;
        for line in status.lines() {
            if let Some((key, value)) = line.split_once(':')
                && matches!(key, "CapInh" | "CapPrm" | "CapEff" | "CapAmb")
                && value.trim().bytes().any(|b| b != b'0')
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    // The capability sets of a child that ran CHANGE before exec.
    fn sets_after(change: fn() -> io::Result<()>) -> Vec<u64> {
        let mut child = Command::new("sleep");
        child.arg("5");
        // SAFETY: both changes only make system calls.
        unsafe { child.pre_exec(change) };
        let mut child = child.spawn().unwrap();
        let status = fs::read_to_string(format!("/proc/{}/status", child.id())).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        status
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| matches!(*key, "CapInh" | "CapPrm" | "CapEff" | "CapAmb"))
            .map(|(_, value)| u64::from_str_radix(value.trim(), 16).unwrap())
            .collect()
    }

    // Tests run unprivileged, so these mainly check that the calls succeed.
    #[test]
    fn clearing_leaves_no_capabilities() {
        assert!(sets_after(clear).iter().all(|&set| set == 0));
    }

    #[test]
    fn lowering_removes_the_capability_from_every_set() {
        let sets = sets_after(|| lower(CAP_SYS_PTRACE));
        assert_eq!(sets.len(), 4);
        assert!(sets.iter().all(|&set| set & (1 << CAP_SYS_PTRACE) == 0));
    }
}
