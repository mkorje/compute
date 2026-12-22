//! Keep a CRIU worker's capabilities away from the jobs it runs.
//!
//! A worker that checkpoints with CRIU holds CAP_CHECKPOINT_RESTORE and
//! CAP_SYS_PTRACE as ambient capabilities, which systemd also places in the
//! inheritable set. Children inherit both sets, and CRIU restores both from
//! an image, so jobs and helpers start without them.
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

/// Run between fork and exec, so the new program starts without capabilities.
/// It neither allocates nor takes locks.
pub fn drop_all() -> io::Result<()> {
    clear_ambient()?;
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let mut data = [Data::default(); 2];
    // SAFETY: version 3 reads and writes two Data entries.
    check(unsafe { capget(&mut header, data.as_mut_ptr()) })?;
    for half in &mut data {
        half.inheritable = 0;
    }
    // SAFETY: as above. Lowering the inheritable set needs no privilege.
    check(unsafe { capset(&mut header, data.as_ptr()) })
}

/// Give up every capability for good, in a process that will not use CRIU.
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

/// Run between fork and exec, so the new program does not receive CAP.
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
    })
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

    #[test]
    fn children_start_without_capabilities() {
        let mut child = Command::new("sleep");
        child.arg("5");
        // SAFETY: drop_all only makes system calls.
        unsafe { child.pre_exec(drop_all) };
        let mut child = child.spawn().unwrap();
        // Tests run unprivileged, so this mainly checks the calls succeed.
        let privileged = held(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!privileged.unwrap());
    }

    #[test]
    fn clearing_leaves_no_capabilities() {
        let mut child = Command::new("sleep");
        child.arg("5");
        // SAFETY: clear only makes system calls.
        unsafe { child.pre_exec(clear) };
        let mut child = child.spawn().unwrap();
        let privileged = held(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!privileged.unwrap());
    }
}
