//! Confine where a queued job can access with Landlock.
//!
//! Jobs run as the queue's user, which owns every job, the queue's own
//! markers and the delegated cgroup that limits the job. Landlock lets an
//! unprivileged process give up write access outside a few directories, for
//! itself and everything it starts. Read and execute access require explicit rules. From ABI 6 the job
//! also cannot signal, or reach abstract Unix sockets of, processes outside
//! its domain, such as the drain.
use std::ffi::{c_int, c_long, c_ulong};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

unsafe extern "C" {
    fn syscall(number: c_long, ...) -> c_long;
    fn prctl(option: c_int, ...) -> c_int;
}

// The same numbers on every architecture.
const CREATE_RULESET: c_long = 444;
const ADD_RULE: c_long = 445;
const RESTRICT_SELF: c_long = 446;
const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: c_int = 1;
const PR_SET_NO_NEW_PRIVS: c_int = 38;
const O_PATH: i32 = 0o10_000_000;

const LIST: u64 = 1 << 3;
const READ: u64 = 1 | (1 << 2) | LIST; // execute, read file, list directory
const WRITE_FILE: u64 = 1 << 1;
// REMOVE_DIR through MAKE_SYM.
const CHANGE_TREE: u64 = 0x1ff << 4;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1;
const SCOPE_SIGNAL: u64 = 2;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

pub struct Sandbox {
    ruleset: OwnedFd,
}

fn check(result: c_long) -> io::Result<c_long> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

impl Sandbox {
    /// Allow writes only beneath the directories in WRITABLE that exist,
    /// writes to existing files beneath UPDATABLE, reads and execution
    /// beneath READABLE too, and only listing beneath LISTABLE.
    pub fn new(
        writable: &[&Path],
        updatable: &[&Path],
        readable: &[&Path],
        listable: &[&Path],
    ) -> io::Result<Self> {
        // SAFETY: a null attribute with this flag only queries the ABI.
        let abi = check(unsafe {
            syscall(
                CREATE_RULESET,
                std::ptr::null::<RulesetAttr>(),
                0 as c_ulong,
                CREATE_RULESET_VERSION,
            )
        })
        .map_err(|err| io::Error::new(err.kind(), format!("Landlock is unavailable: {err}")))?;
        let mut handled = READ | WRITE_FILE | CHANGE_TREE;
        if abi >= 2 {
            handled |= REFER;
        }
        if abi >= 3 {
            handled |= TRUNCATE;
        }
        let attr = RulesetAttr {
            handled_access_fs: handled,
            handled_access_net: 0,
            scoped: if abi >= 6 {
                SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
            } else {
                0
            },
        };
        // SAFETY: attr outlives the call. Older kernels accept the larger
        // struct because the fields they lack are zero.
        let fd = check(unsafe {
            syscall(
                CREATE_RULESET,
                &attr as *const RulesetAttr,
                size_of::<RulesetAttr>() as c_ulong,
                0u32,
            )
        })?;
        // SAFETY: the kernel returned a new descriptor, opened close-on-exec.
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd as c_int) };
        for (path, access) in writable
            .iter()
            .map(|p| (p, handled))
            .chain(
                updatable
                    .iter()
                    .map(|p| (p, handled & (READ | WRITE_FILE | TRUNCATE))),
            )
            .chain(readable.iter().map(|p| (p, READ)))
            .chain(listable.iter().map(|p| (p, LIST)))
        {
            let dir = match File::options().read(true).custom_flags(O_PATH).open(path) {
                Ok(dir) => dir,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let rule = PathBeneath {
                allowed_access: if dir.metadata()?.is_dir() {
                    access
                } else {
                    access & (1 | WRITE_FILE | 4 | TRUNCATE)
                },
                parent_fd: dir.as_raw_fd(),
            };
            // SAFETY: rule outlives the call.
            check(unsafe {
                syscall(
                    ADD_RULE,
                    ruleset.as_raw_fd(),
                    RULE_PATH_BENEATH,
                    &rule as *const PathBeneath,
                    0u32,
                )
            })
            .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))?;
        }
        Ok(Self { ruleset })
    }

    /// The ruleset, for compute-keeper to confine a CRIU job's warden.
    pub fn into_fd(self) -> OwnedFd {
        self.ruleset
    }

    /// A ruleset that another process created. Entering it can only take
    /// rights away. Used by compute-keeper.
    #[allow(dead_code)]
    pub fn from_fd(ruleset: OwnedFd) -> Self {
        Self { ruleset }
    }

    /// Run between fork and exec. It neither allocates nor takes locks.
    pub fn enter(&self) -> io::Result<()> {
        // SAFETY: PR_SET_NO_NEW_PRIVS takes four further integer arguments.
        if unsafe {
            prctl(
                PR_SET_NO_NEW_PRIVS,
                1 as c_ulong,
                0 as c_ulong,
                0 as c_ulong,
                0 as c_ulong,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the ruleset descriptor stays open for as long as self.
        check(unsafe { syscall(RESTRICT_SELF, self.ruleset.as_raw_fd(), 0u32) })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    #[test]
    fn writes_stay_beneath_allowed_directories() {
        let root = std::env::temp_dir().join(format!("compute-landlock-{}", std::process::id()));
        let inside = root.join("inside");
        fs::create_dir_all(&inside).unwrap();
        fs::write(root.join("secret"), "hidden").unwrap();
        let sandbox = match Sandbox::new(
            &[&inside],
            &[Path::new("/proc")],
            &[
                Path::new("/nix/store"),
                Path::new("/usr"),
                Path::new("/bin"),
                Path::new("/lib"),
                Path::new("/lib64"),
            ],
            &[&root],
        ) {
            Ok(sandbox) => sandbox,
            // Nothing to test on a kernel without Landlock.
            Err(err) if err.to_string().contains("unavailable") => return,
            Err(err) => panic!("{err}"),
        };
        let mut child = Command::new("sh");
        child
            .arg("-c")
            .arg("echo ok > inside/file && ! echo no > outside && ! mv inside moved && ls | grep -qx secret && ! cat secret && echo renamed > /proc/self/comm && ! echo no > /proc/new")
            .current_dir(&root);
        // SAFETY: enter only makes system calls.
        unsafe { child.pre_exec(move || sandbox.enter()) };
        let status = child.status().unwrap();
        let wrote = fs::read_to_string(inside.join("file")).unwrap_or_default();
        let escaped = root.join("outside").exists() || root.join("moved").exists();
        fs::remove_dir_all(&root).unwrap();
        assert!(status.success());
        assert_eq!(wrote, "ok\n");
        assert!(!escaped);
    }
}
