//! The only compute processes that hold a CRIU worker's capabilities.
//!
//! systemd runs `compute-keeper PROGRAM ARGS...` as a CRIU worker's queue
//! service, with CAP_CHECKPOINT_RESTORE, CAP_SYS_PTRACE, CAP_SYS_ADMIN and
//! CAP_SYS_TIME. It starts a keeper that holds them, then gives up every
//! capability and executes PROGRAM, the drain. Everything else compute runs is therefore
//! unprivileged. The keeper stays the drain's child, so a job it starts
//! remains below the drain. The drain's socket only opens sessions: for each
//! CRIU job, the drain sends the keeper one end of a new socket and passes
//! the other to the job's supervisor.
//!
//! For each job, the keeper starts a warden inside the job's cgroup and
//! Landlock domain, which still holds the capabilities. The warden starts or
//! restores the job and runs its dumps. CRIU must share the job's domain,
//! since Landlock lets it trace only processes in its own domain or below,
//! and lets the job's parasite connect back only to sockets in the job's
//! domain or below. The job cannot trace or read the warden, which holds
//! capabilities that it lacks. The supervisor runs in a domain of its own,
//! so the warden also lists and signals the job's processes and runs the
//! CUDA helper on them: outside the job's domain, /proc hides them and the
//! driver refuses requests.
//!
//! Both take every request to be hostile, so that a flaw in the drain or
//! supervisor gains no more than the queue's user already has:
//! - A job starts without capabilities, confined by the ruleset that its
//!   supervisor sends, which can only take rights away.
//! - A restore keeps CAP_CHECKPOINT_RESTORE alone, and kills restored
//!   processes that hold any capability before they run, since CRIU sets
//!   them from the image unchecked.
//! - The keeper alone uses CAP_SYS_ADMIN and CAP_SYS_TIME, to start a
//!   restore's warden in a time namespace that continues the job's clocks.
//!   Wardens hold neither. A record that the kernel would refuse leaves
//!   the host's clocks.
//! - A dump covers only the job that the warden started or restored. That
//!   stays its child, so its PID cannot pass to another process before the
//!   warden collects it. Signals and the CUDA helper reach only that job's
//!   processes, and the helper runs without capabilities.
//!
//! CRIU also runs this program as its action script.
use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString, c_char, c_int, c_ulong, c_void};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

#[path = "../caps.rs"]
mod caps;
// Shared with compute, which uses the rest.
#[allow(dead_code)]
#[path = "../clock.rs"]
mod clock;
#[path = "../keeper.rs"]
mod keeper;
// Shared with compute, which uses the rest.
#[allow(dead_code)]
#[path = "../landlock.rs"]
mod landlock;
#[path = "../stall.rs"]
mod stall;
#[allow(dead_code)]
#[path = "../supervise.rs"]
mod supervise;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

unsafe extern "C" {
    fn prctl(option: c_int, ...) -> c_int;
    fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    fn setsid() -> c_int;
    fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
    fn openat(dir: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn sched_setaffinity(pid: c_int, size: usize, mask: *const u8) -> c_int;
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

const PR_SET_PDEATHSIG: c_int = 1;
const F_SETFD: c_int = 2;
const POLLIN: i16 = 1;
const O_WRONLY: c_int = 1;
const O_CLOEXEC: c_int = 0o2_000_000;
const SIGKILL: c_ulong = 9;

fn check(result: c_int) -> io::Result<c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn invalid(what: &str) -> Box<dyn Error> {
    format!("invalid request: {what}").into()
}

fn main() -> ExitCode {
    if let Some(action) = env::var_os("CRTOOLS_SCRIPT_ACTION") {
        return hook(&action);
    }
    let mut args = env::args_os().skip(1);
    let result = match args.next() {
        Some(flag) if flag == "--serve" || flag == "--warden" => args
            .next()
            .ok_or_else(|| invalid("no program"))
            .and_then(|program| {
                if flag == "--serve" {
                    serve(program)
                } else {
                    guard(program)
                }
            }),
        Some(program) => Err(start(program, args.collect())),
        None => Err("usage: compute-keeper PROGRAM [ARGS...]".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("compute-keeper: {error}");
            ExitCode::FAILURE
        }
    }
}

// Let a descriptor survive exec. Runs between fork and exec, too.
fn inherit(fd: RawFd) -> io::Result<()> {
    // SAFETY: F_SETFD takes one integer argument.
    check(unsafe { fcntl(fd, F_SETFD, 0 as c_int) }).map(drop)
}

/// Start the keeper, then become PROGRAM without capabilities.
fn start(program: OsString, args: Vec<OsString>) -> Box<dyn Error> {
    let run = || -> Result<std::convert::Infallible> {
        let (drain, held) = UnixStream::pair()?;
        let fd = held.as_raw_fd();
        let mut server = Command::new(env::current_exe()?);
        server
            .arg("--serve")
            .arg(&program)
            .env(keeper::SOCKET, fd.to_string())
            .stdin(Stdio::null());
        // SAFETY: inherit only makes a system call.
        unsafe { server.pre_exec(move || inherit(fd)) };
        let child = server.spawn()?;
        drop(held);
        let fd = drain.into_raw_fd();
        inherit(fd)?;
        caps::clear()?;
        Err(Command::new(&program)
            .args(args)
            .env(keeper::SOCKET, fd.to_string())
            .env(keeper::PID, child.id().to_string())
            .exec()
            .into())
    };
    match run() {
        Err(error) => error,
    }
}

/// The socket that this process's parent passed down, unless the parent
/// has already gone. This process never outlives it.
fn parent_socket() -> Result<Option<UnixStream>> {
    let fd: RawFd = env::var(keeper::SOCKET)?.parse()?;
    // SAFETY: nothing else runs yet. Children must not see this.
    unsafe { env::remove_var(keeper::SOCKET) };
    // SAFETY: the parent started this process with the descriptor open.
    let socket = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: F_SETFD takes one integer argument.
    check(unsafe { fcntl(fd, F_SETFD, 1 as c_int) })?;
    let parent = std::os::unix::process::parent_id();
    // SAFETY: PR_SET_PDEATHSIG takes one integer argument.
    check(unsafe { prctl(PR_SET_PDEATHSIG, SIGKILL) })?;
    if std::os::unix::process::parent_id() != parent {
        return Ok(None);
    }
    Ok(Some(socket))
}

/// Wait up to TIMEOUT milliseconds, or forever if negative, until one of
/// SOCKETS has a message or has closed, and say which. poll skips a
/// negative descriptor.
fn ready<const N: usize>(sockets: [RawFd; N], timeout: c_int) -> io::Result<[bool; N]> {
    let mut entries = sockets.map(|fd| PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    });
    // SAFETY: entries holds N live entries.
    if unsafe { poll(entries.as_mut_ptr(), N as c_ulong, timeout) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(entries.map(|entry| entry.revents != 0))
}

/// What the keeper passes on to the job's warden.
const WARDEN_REQUESTS: [&[u8]; 5] = [b"dump", b"wait", b"tree", b"signal", b"cuda"];

fn error(error: Box<dyn Error>) -> Vec<Vec<u8>> {
    vec![b"error".to_vec(), error.to_string().into_bytes()]
}

/// The keeper, which opens sessions and starts a warden for each job.
struct Keeper {
    /// The drain's socket, which brings each supervisor's session.
    control: UnixStream,
    /// The current supervisor's session.
    session: Option<UnixStream>,
    /// compute, which handles CRIU's post-dump action.
    program: OsString,
    /// The socket of the current job's warden.
    warden: Option<UnixStream>,
}

fn serve(program: OsString) -> Result<()> {
    let Some(control) = parent_socket()? else {
        return Ok(());
    };
    // A job whose warden has died, and its orphans, come here.
    supervise::adopt_orphans()?;
    let mut state = Keeper {
        control,
        session: None,
        program,
        warden: None,
    };
    loop {
        supervise::reap();
        let session = state.session.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        // Collect a job and its orphans promptly, since the drain waits for
        // them after killing a job.
        let timeout = if state.warden.is_some() { 100 } else { -1 };
        let [control, session] = ready([state.control.as_raw_fd(), session], timeout)?;
        if session {
            state.converse();
        }
        // The drain has gone, or its stream is out of step.
        if control && !state.open_session()? {
            break;
        }
    }
    state.end_job();
    Ok(())
}

impl Keeper {
    /// Replace the session with the one the drain sends, so that a new
    /// supervisor never reads a reply meant for one that died waiting.
    /// False once the drain has closed its socket.
    fn open_session(&mut self) -> Result<bool> {
        let Some((fields, files)) = keeper::receive(&self.control)? else {
            return Ok(false);
        };
        match (fields.as_slice(), <[OwnedFd; 1]>::try_from(files)) {
            ([op], Ok([session])) if op == b"session" => {
                self.session = Some(UnixStream::from(session));
            }
            _ => eprintln!("compute-keeper: the drain sent an invalid message"),
        }
        Ok(true)
    }

    /// Answer one request from the supervisor, or close its session once it
    /// has gone or its stream is out of step.
    fn converse(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let (fields, files) = match keeper::receive(&session) {
            Ok(Some(message)) => message,
            Ok(None) => return,
            Err(error) => {
                eprintln!("compute-keeper: {error}");
                return;
            }
        };
        let reply = self.handle(fields, files);
        let reply: Vec<&[u8]> = reply.iter().map(Vec::as_slice).collect();
        match keeper::send(&session, &reply, &[]) {
            Ok(()) => self.session = Some(session),
            // The supervisor may have gone meanwhile.
            Err(error) => eprintln!("compute-keeper: cannot reply: {error}"),
        }
    }

    fn handle(&mut self, fields: Vec<Vec<u8>>, files: Vec<OwnedFd>) -> Vec<Vec<u8>> {
        let result = match fields.split_first() {
            Some((op, rest)) if op == b"launch" => self.launch(rest, files),
            Some((op, rest)) if op == b"restore" => self.restore(rest, files),
            Some((op, _)) if WARDEN_REQUESTS.contains(&op.as_slice()) => self.forward(&fields),
            _ => Err(invalid("unknown")),
        };
        result.unwrap_or_else(error)
    }

    /// Pass a request to the job's warden and return its reply.
    fn forward(&mut self, fields: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
        let Some(warden) = &self.warden else {
            return match fields {
                [op] if op == b"wait" => Ok(vec![b"idle".to_vec()]),
                [op, ..] if op == b"dump" => Err("no running job to checkpoint".into()),
                _ => Err("no running job".into()),
            };
        };
        let fields: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
        keeper::send(warden, &fields, &[])?;
        match keeper::receive(warden)? {
            Some((reply, _)) => Ok(reply),
            None => Err("the job's warden has exited".into()),
        }
    }

    /// Kill whatever remains of an earlier job, its warden and orphans.
    fn end_job(&mut self) {
        self.warden = None;
        for _ in 0..500 {
            let _ = supervise::signal_all(supervise::SIGKILL);
            supervise::reap();
            if supervise::tree(std::process::id()).is_ok_and(|tree| tree.len() == 1) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!("compute-keeper: processes of an earlier job survived SIGKILL");
    }

    /// Start a warden confined like the job, with the capabilities that
    /// CRIU uses. With OFFSETS, the warden and all it runs share a time
    /// namespace with those offsets.
    fn guard(
        &mut self,
        confinement: Arc<Confinement>,
        output: Option<(OwnedFd, OwnedFd)>,
        offsets: Option<String>,
    ) -> Result<()> {
        let (ours, theirs) = UnixStream::pair()?;
        let fd = theirs.as_raw_fd();
        let mut command = Command::new(env::current_exe()?);
        command
            .arg("--warden")
            .arg(&self.program)
            .env(keeper::SOCKET, fd.to_string())
            .stdin(Stdio::null());
        // A started job inherits the warden's output.
        if let Some((stdout, stderr)) = output {
            command.stdout(stdout).stderr(stderr);
        }
        // SAFETY: each step only makes system calls. The namespace takes
        // effect when the warden executes, and Landlock would forbid
        // writing its offsets.
        unsafe {
            command.pre_exec(move || {
                inherit(fd)?;
                if let Some(offsets) = &offsets {
                    clock::enter_offset(offsets)?;
                }
                caps::lower(caps::CAP_SYS_ADMIN)?;
                caps::lower(caps::CAP_SYS_TIME)?;
                confinement.enter()
            })
        };
        command.spawn()?;
        drop(theirs);
        self.warden = Some(ours);
        Ok(())
    }

    /// Start a job: CWD, the CPUs it may use, the number of arguments, then
    /// the arguments and its environment. The files are its standard output
    /// and error, its Landlock ruleset and optionally its cgroup.
    fn launch(&mut self, fields: &[Vec<u8>], files: Vec<OwnedFd>) -> Result<Vec<Vec<u8>>> {
        let [cwd, cpus, rest @ ..] = fields else {
            return Err(invalid("launch fields"));
        };
        let mut files = files.into_iter();
        let (Some(stdout), Some(stderr), Some(ruleset)) =
            (files.next(), files.next(), files.next())
        else {
            return Err(invalid("launch files"));
        };
        let confinement = Arc::new(Confinement::new(ruleset, files.next(), cpus)?);
        let mut request = vec![b"launch".to_vec(), cwd.clone()];
        request.extend_from_slice(rest);
        self.end_job();
        // The warden and job take the next PIDs.
        pick_high_pid();
        self.guard(confinement, Some((stdout, stderr)), None)?;
        self.forward(&request)
    }

    /// Restore the job whose images are in IMAGES and whose root process
    /// had PID, on the CPUs it may use, continuing the clocks in the
    /// image's clock RECORD unless empty. The files are its Landlock ruleset
    /// and optionally its cgroup. A note on the job's clocks may follow the
    /// warden's reply.
    fn restore(&mut self, fields: &[Vec<u8>], files: Vec<OwnedFd>) -> Result<Vec<Vec<u8>>> {
        let [images, pid, cpus, record] = fields else {
            return Err(invalid("restore fields"));
        };
        let mut files = files.into_iter();
        let Some(ruleset) = files.next() else {
            return Err(invalid("restore files"));
        };
        let confinement = Arc::new(Confinement::new(ruleset, files.next(), cpus)?);
        self.end_job();
        let request = [b"restore".to_vec(), images.clone(), pid.clone()];
        let mut note = None;
        let offsets = match clock::continuing(record)? {
            None if !record.is_empty() => {
                note =
                    Some("the job's clock record is invalid, so it keeps the host's clocks".into());
                None
            }
            offsets => offsets,
        };
        // Without CAP_SYS_ADMIN or time namespaces, the warden starts without one.
        match self.guard(confinement.clone(), None, offsets.clone()) {
            Err(error) if offsets.is_some() => {
                note = Some(format!(
                    "cannot continue the job's clocks, so it keeps the host's: {error}"
                ));
                self.guard(confinement, None, None)?;
            }
            started => started?,
        }
        let mut reply = self.forward(&request)?;
        reply.extend(note.map(String::into_bytes));
        Ok(reply)
    }
}

/// A warden, which holds the capabilities inside one job's sandbox.
struct Warden {
    /// The keeper's socket.
    socket: UnixStream,
    /// compute, which handles CRIU's post-dump action.
    program: OsString,
    job: Option<u32>,
    /// How the job ended, once collected.
    status: Option<i32>,
}

fn guard(program: OsString) -> Result<()> {
    let Some(socket) = parent_socket()? else {
        return Ok(());
    };
    // Restored jobs and the orphans of a job come here.
    supervise::adopt_orphans()?;
    let mut state = Warden {
        socket,
        program,
        job: None,
        status: None,
    };
    loop {
        state.reap();
        let timeout = if state.job.is_some() { 100 } else { -1 };
        if ready([state.socket.as_raw_fd()], timeout)? != [true] {
            continue;
        }
        // The keeper has closed the socket, or its stream is out of step.
        let Some((fields, _)) = keeper::receive(&state.socket)? else {
            break;
        };
        let reply = state.handle(fields);
        let reply: Vec<&[u8]> = reply.iter().map(Vec::as_slice).collect();
        keeper::send(&state.socket, &reply, &[])?;
    }
    supervise::signal_all(supervise::SIGKILL)?;
    Ok(())
}

impl Warden {
    fn handle(&mut self, fields: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        let result = match fields.split_first() {
            Some((op, rest)) if op == b"launch" => self.launch(rest),
            Some((op, rest)) if op == b"restore" => self.restore(rest),
            Some((op, rest)) if op == b"dump" => self.dump(rest),
            Some((op, [])) if op == b"wait" => Ok(self.wait()),
            Some((op, [])) if op == b"tree" => Ok(self.tree()),
            Some((op, [signal])) if op == b"signal" => self.signal(signal),
            Some((op, rest)) if op == b"cuda" => self.cuda(rest),
            _ => Err(invalid("unknown")),
        };
        result.unwrap_or_else(error)
    }

    /// The job's live processes, which only its own domain can see. That is
    /// everything below the warden, which waits for its helpers. A process that
    /// has lost its parent comes to the warden itself if the job's first
    /// process does not adopt it.
    fn job_tree(&mut self) -> Vec<u32> {
        if self.live_job().is_none() {
            return Vec::new();
        }
        let own = std::process::id();
        let mut tree = supervise::tree(own).unwrap_or_default();
        tree.retain(|&pid| pid != own);
        tree
    }

    fn tree(&mut self) -> Vec<Vec<u8>> {
        let mut reply = vec![b"pids".to_vec()];
        reply.extend(
            self.job_tree()
                .iter()
                .map(|pid| pid.to_string().into_bytes()),
        );
        reply
    }

    /// Stop, continue or kill the job's processes.
    fn signal(&mut self, signal: &[u8]) -> Result<Vec<Vec<u8>>> {
        let signal = match signal {
            b"stop" => supervise::SIGSTOP,
            b"continue" => supervise::SIGCONT,
            b"kill" => supervise::SIGKILL,
            _ => return Err(invalid("signal")),
        };
        supervise::signal(&self.job_tree(), signal);
        Ok(vec![b"signalled".to_vec()])
    }

    /// Run the CUDA helper with ACTION on those of the given PIDs that
    /// belong to the job, keeping any state in STATE. The driver accepts
    /// requests only from the job's Landlock domain.
    fn cuda(&mut self, fields: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
        let [action, state, pids @ ..] = fields else {
            return Err(invalid("cuda fields"));
        };
        if action != b"suspend" && action != b"resume" {
            return Err(invalid("cuda action"));
        }
        let Some(helper) = env::var_os("COMPUTE_CUDA_HELPER") else {
            return Ok(vec![b"none".to_vec()]);
        };
        let tree = self.job_tree();
        let mut command = Command::new(helper);
        command.arg(OsStr::from_bytes(action));
        for pid in pids {
            let pid: u32 = std::str::from_utf8(pid)?.parse()?;
            if tree.contains(&pid) {
                command.arg(pid.to_string());
            }
        }
        if !state.is_empty() {
            command.env("XDG_STATE_HOME", OsStr::from_bytes(state));
        }
        command.stdin(Stdio::null());
        // SAFETY: clear only makes system calls.
        unsafe { command.pre_exec(caps::clear) };
        let output = command.output()?;
        Ok(vec![
            b"ran".to_vec(),
            output.status.into_raw().to_string().into_bytes(),
            text(&output.stdout),
            text(&output.stderr),
        ])
    }

    fn reap(&mut self) {
        if let Some(status) = supervise::reap_until(self.job.unwrap_or(0)) {
            self.status = Some(status.into_raw());
        }
    }

    /// The job, if it has not ended. Until the warden collects it, its PID
    /// stays its own.
    fn live_job(&mut self) -> Option<u32> {
        self.reap();
        self.job
            .filter(|&pid| self.status.is_none() && supervise::is_child(pid))
    }

    fn wait(&mut self) -> Vec<Vec<u8>> {
        self.reap();
        match (self.job, self.status) {
            (Some(_), Some(status)) => vec![b"exited".to_vec(), status.to_string().into_bytes()],
            (Some(_), None) => vec![b"running".to_vec()],
            (None, _) => vec![b"idle".to_vec()],
        }
    }

    /// Start the job: CWD, the number of arguments, then the arguments and
    /// its environment. It writes to the warden's output.
    fn launch(&mut self, fields: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
        let [cwd, count, rest @ ..] = fields else {
            return Err(invalid("launch fields"));
        };
        if self.job.is_some() {
            return Err(invalid("a second job"));
        }
        let count: usize = std::str::from_utf8(count)?.parse()?;
        if count == 0 || count > rest.len() {
            return Err(invalid("argument count"));
        }
        let (argv, environment) = rest.split_at(count);
        let mut command = Command::new(OsStr::from_bytes(&argv[0]));
        command
            .args(argv[1..].iter().map(|arg| OsStr::from_bytes(arg)))
            .env_clear()
            .current_dir(OsStr::from_bytes(cwd))
            .stdin(Stdio::null());
        for entry in environment {
            match entry.iter().position(|&b| b == b'=') {
                Some(n) if n > 0 => command.env(
                    OsStr::from_bytes(&entry[..n]),
                    OsStr::from_bytes(&entry[n + 1..]),
                ),
                _ => return Err(invalid("environment")),
            };
        }
        // SAFETY: each only makes system calls. The job gives up the
        // capabilities, and CRIU dumps a whole session, so it leads its own
        // rather than sharing the worker's. It adopts its own orphans, since
        // CRIU saves only what is below it. That lasts through exec and
        // restores.
        unsafe {
            command.pre_exec(|| {
                caps::clear()?;
                check(setsid())?;
                supervise::adopt_orphans()
            })
        };
        let pid = command.spawn()?.id();
        self.job = Some(pid);
        Ok(vec![b"pid".to_vec(), pid.to_string().into_bytes()])
    }

    /// Restore the job whose images are in IMAGES and whose root process
    /// had PID.
    fn restore(&mut self, fields: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
        let [images, pid] = fields else {
            return Err(invalid("restore fields"));
        };
        if self.job.is_some() {
            return Err(invalid("a second job"));
        }
        let pid: u32 = std::str::from_utf8(pid)?.parse()?;
        let mut command = criu("restore", images)?;
        command
            .arg("--restore-detached")
            .arg("--action-script")
            .arg(env::current_exe()?);
        // SAFETY: lower only makes system calls.
        unsafe { command.pre_exec(|| caps::lower(caps::CAP_SYS_PTRACE)) };
        let (output, stuck) = patiently(&mut command)?;
        if stuck {
            // A CRIU that finished just then has lost its job all the same.
            return Ok(vec![
                b"done".to_vec(),
                supervise::SIGKILL.to_string().into_bytes(),
                b"CRIU stopped making progress".to_vec(),
            ]);
        }
        if output.status.success() {
            // CRIU has exited, so the restored job is the warden's child. The
            // job can rewrite its recorded PID, so check before trusting it.
            if !supervise::is_child(pid) {
                supervise::signal_all(supervise::SIGKILL)?;
                return Err("the recorded PID is not the restored job".into());
            }
            self.job = Some(pid);
        } else {
            supervise::signal_all(supervise::SIGKILL)?;
        }
        Ok(done(&output))
    }

    /// Dump the job into IMAGES, leaving it running if asked, and pairing
    /// it with a snapshot of its working tree if asked.
    fn dump(&mut self, fields: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
        let [images, leave_running, paired] = fields else {
            return Err(invalid("dump fields"));
        };
        let pid = self.live_job().ok_or("no running job to checkpoint")?;
        let tasks = self.job_tree();
        // Nothing collects the job after this, so its PID stays its own.
        if !tasks.contains(&pid) {
            return Err("no running job to checkpoint".into());
        }
        // CRIU would leave these out without a word.
        if tasks
            .iter()
            .any(|&task| task != pid && supervise::is_child(task))
        {
            return Err("CRIU cannot save a process of the job that has lost its parent".into());
        }
        for task in tasks {
            match caps::held(task) {
                Ok(false) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => return Err("a process of the job holds capabilities".into()),
            }
        }
        // A restore continues the job's clocks from here. The warden shares
        // the job's time namespace.
        let record = clock::record()?;
        fs::write(
            std::path::Path::new(OsStr::from_bytes(images)).join(clock::RECORD),
            record,
        )
        .map_err(|error| format!("cannot record the job's clocks: {error}"))?;
        let mut command = criu("dump", images)?;
        command.arg("--tree").arg(pid.to_string());
        if leave_running == b"1" {
            command.arg("--leave-running");
        }
        if paired == b"1" {
            command
                .arg("--action-script")
                .arg(env::current_exe()?)
                .env("COMPUTE_DUMP_SLOT", OsStr::from_bytes(images))
                .env("COMPUTE_PROGRAM", &self.program);
        }
        // Dumps alone keep CAP_SYS_PTRACE, which Yama requires, since the
        // job is CRIU's sibling.
        Ok(done(&command.output()?))
    }
}

/// Run CRIU's restore COMMAND to its end, and say whether it had to be
/// killed, with whatever it had restored, because it stopped reading images.
/// The processes it restores read their own memory.
fn patiently(command: &mut Command) -> Result<(Output, bool)> {
    let child = command.spawn()?;
    let own = std::process::id();
    let read = || {
        let tree = supervise::tree(own).ok()?;
        let restore = tree.into_iter().filter(|&pid| pid != own);
        restore.map(stall::bytes_read).sum()
    };
    let (running, ended) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let watch = scope.spawn(move || {
            let mut stall = stall::Stall::new();
            let mut stuck = false;
            while ended.recv_timeout(Duration::from_secs(1)) == Err(RecvTimeoutError::Timeout) {
                stuck = stuck || stall.stuck(read);
                if stuck {
                    let _ = supervise::signal_all(supervise::SIGKILL);
                }
            }
            stuck
        });
        let output = child.wait_with_output();
        drop(running);
        let stuck = watch.join().map_err(|_| "the restore's watch failed")?;
        Ok((output?, stuck))
    })
}

fn criu(action: &str, images: &[u8]) -> Result<Command> {
    if images.first() != Some(&b'/') {
        return Err(invalid("image directory"));
    }
    let mut command = Command::new("criu");
    command
        .arg(action)
        .arg("--unprivileged")
        .arg("--images-dir")
        .arg(OsStr::from_bytes(images))
        .arg("--log-file")
        .arg(format!("{action}.log"))
        // compute-cuda moves GPU state, so CRIU's CUDA plugin stays unloaded.
        .args(["--libdir", "/var/empty", "--manage-cgroups=ignore"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    Ok(command)
}

// A field cannot hold the protocol's separator.
fn text(output: &[u8]) -> Vec<u8> {
    output
        .iter()
        .map(|&b| if b == 0 { b' ' } else { b })
        .collect()
}

fn done(output: &Output) -> Vec<Vec<u8>> {
    vec![
        b"done".to_vec(),
        output.status.into_raw().to_string().into_bytes(),
        text(&output.stderr),
    ]
}

// CRIU restores a job under its original PIDs, which fail if taken. After a
// reboot, new processes take low PIDs again, so start the job high up.
// The warden cannot, since /proc is read-only in the job's sandbox.
fn pick_high_pid() {
    let Some(max) = fs::read_to_string("/proc/sys/kernel/pid_max")
        .ok()
        .and_then(|max| max.trim().parse::<u64>().ok())
        .filter(|&max| max / 2 > 65536)
    else {
        return;
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| u64::from(time.subsec_nanos()));
    let random = (nanos ^ u64::from(std::process::id())).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    // Leave room for the job's own children and threads below pid_max.
    let start = max / 2 + random % (max / 2 - 65536);
    let _ = fs::write("/proc/sys/kernel/ns_last_pid", start.to_string());
}

/// Where a job's warden runs: the supervisor's cgroup and CPUs, and the
/// job's Landlock ruleset.
struct Confinement {
    ruleset: landlock::Sandbox,
    cgroup: Option<OwnedFd>,
    cpus: Vec<u8>,
}

impl Confinement {
    fn new(ruleset: OwnedFd, cgroup: Option<OwnedFd>, cpus: &[u8]) -> Result<Self> {
        let mut mask = Vec::new();
        for cpu in std::str::from_utf8(cpus)?
            .split(',')
            .filter(|s| !s.is_empty())
        {
            let cpu: usize = cpu.parse()?;
            if cpu >= 1 << 16 {
                return Err(invalid("CPU"));
            }
            if mask.len() <= cpu / 8 {
                mask.resize(cpu / 8 + 1, 0);
            }
            mask[cpu / 8] |= 1 << (cpu % 8);
        }
        Ok(Self {
            ruleset: landlock::Sandbox::from_fd(ruleset),
            cgroup,
            cpus: mask,
        })
    }

    /// Run between fork and exec. It neither allocates nor takes locks.
    fn enter(&self) -> io::Result<()> {
        if let Some(cgroup) = &self.cgroup {
            // SAFETY: the path is a NUL-terminated literal.
            let procs = check(unsafe {
                openat(
                    cgroup.as_raw_fd(),
                    c"cgroup.procs".as_ptr(),
                    O_WRONLY | O_CLOEXEC,
                )
            })?;
            // SAFETY: the buffer is one live byte. Writing 0 moves this process.
            let written = unsafe { write(procs, b"0".as_ptr().cast(), 1) };
            let error = io::Error::last_os_error();
            // SAFETY: procs was opened above.
            unsafe { close(procs) };
            if written != 1 {
                return Err(error);
            }
        }
        if !self.cpus.is_empty() {
            // SAFETY: the mask is a live buffer of the given length.
            check(unsafe { sched_setaffinity(0, self.cpus.len(), self.cpus.as_ptr()) })?;
        }
        // Last, since the ruleset forbids writing to the cgroup.
        self.ruleset.enter()
    }
}

/// CRIU's action script. CRIU passes on its capabilities, which nothing
/// here needs.
fn hook(action: &OsStr) -> ExitCode {
    if let Err(error) = caps::clear() {
        eprintln!("compute: cannot give up capabilities: {error}");
        return ExitCode::FAILURE;
    }
    // post-dump runs while all tasks are still stopped, and compute pairs
    // the image with a snapshot of the working tree.
    if action == "post-dump" {
        let Some(program) = env::var_os("COMPUTE_PROGRAM") else {
            eprintln!("compute: missing program for the workspace snapshot");
            return ExitCode::FAILURE;
        };
        let error = Command::new(program).exec();
        eprintln!("compute: cannot run the workspace snapshot: {error}");
        return ExitCode::FAILURE;
    }
    if action != "pre-resume" {
        return ExitCode::SUCCESS;
    }
    // After credentials are restored and before any restored task runs, kill
    // them all if one holds a capability. Only a tampered image can arrange that.
    let Some(root) = env::var("CRTOOLS_INIT_PID")
        .ok()
        .and_then(|pid| pid.parse().ok())
    else {
        eprintln!("compute: CRIU did not name the restored process");
        return ExitCode::FAILURE;
    };
    let tasks = match supervise::tree(root) {
        Ok(tasks) => tasks,
        Err(error) => {
            eprintln!("compute: cannot inspect the restored processes: {error}");
            supervise::signal(&[root], supervise::SIGKILL);
            return ExitCode::FAILURE;
        }
    };
    // An unreadable task counts as privileged.
    if tasks
        .iter()
        .all(|&pid| caps::held(pid).is_ok_and(|held| !held))
    {
        return ExitCode::SUCCESS;
    }
    eprintln!("compute: a restored process holds capabilities, so it was killed");
    supervise::signal(&tasks, supervise::SIGKILL);
    ExitCode::FAILURE
}
