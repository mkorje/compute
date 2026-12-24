# Working on compute

Read README.md for usage, then check `git status --short` and `git log -6 --oneline`.
The user wants small, focused, unsigned commits as work progresses. Use
`git commit --no-gpg-sign`. Keep CLAUDE.md a relative symlink to AGENTS.md.
The repository lives beside the user's dotfiles in ~/Documents/repositories.
Keep reusable NixOS and Home Manager modules in this flake and personal
host configuration in the dotfiles repo. No live deployment has been performed.

## Goals and design

Run arbitrary long computations on spare home machines, with minimal impact
on foreground compilations, cameras and AI services. Prefer simple Linux
tools and a small Rust CLI. The user wants transparent checkpointing wherever
practical and ordinary commands such as `compute status` over SSH.

- src/roots.rs registers indirect GC roots in job directories through
  nix-store and the daemon. Jobs are rooted when stored, since their
  sandbox hides the daemon.
- src/gate.rs is the forced command for client and dispatch keys. It runs
  only the compute verbs, rsync server paths and nix-daemon --stdio that
  the peer uses, without a shell. Extend it with any new remote command.
  A running job can swap its tree for a symlink, so never rsync from a
  live job tree. Snapshots copy through an O_NOFOLLOW handle instead.
  Without a native Btrfs snapshot, the copy locks the job's freeze file,
  and its drain freezes the job's cgroup until the lock is released.
- src/help.rs holds a help page for each user command. Give every new
  command or option one, since `compute help` lists only those pages.
- src/client.rs and transfer.rs handle client SSH and rsync.
  Preserve argument boundaries. Submission uses a length-prefixed payload.
  Clients use COMPUTE_SCHEDULER only. src/select.rs probes the scheduler inventory.
  All submissions print a scheduler ID. --host is a placement constraint.
- src/batch.rs expands arrays and resolves dependencies on the scheduler.
  Hold its lock while listing jobs for dispatch, staging a submission or
  removing results. A journal protects against dispatching a partial batch.
  The needs marker pins prerequisite results until the scheduler accepts
  them. Array elements are ordinary independent jobs after submission.
- src/queue.rs owns a persistent queue per host. A systemd path unit
  watches pending links. Publish results before unlinking. Keep uncheckpointed
  jobs from replaying after an interruption. The queue runs trusted commands
  as the configured login user. Pause and cancel are marker files, so they
  need no systemd privileges. A drain becomes a manual pause under the
  pending lock once its last job leaves. src/supervise.rs makes the drain a child
  subreaper so that they reach daemonized processes such as DMTCP's
  coordinator. The drain collects orphans that exit while the job runs,
  such as DMTCP's image compressors. Jobs can plant symlinks in their own directory, so open
  job files with open_job_file and replace them with publish. sshd reads
  only the module's keys for the dedicated accounts. Preflight stops each
  checkpointed job once, early, to test a restore through the pause path,
  and blames a failure soon after that restore on the checkpoint. Its
  submission field is sent only when set, since older workers reject it.
- src/landlock.rs confines each queued job's writes to its work, home and
  progress file, the runtime directory, temporary directories and /dev,
  and scopes its signals and abstract sockets. The drain enters the
  ruleset last before exec, after the cgroup move, and picks a CRIU job's
  PID range first. A checkpointed job's supervisor may write the whole job
  directory. The job and its engine get a domain that adds only the log
  and the engine's state, so the job cannot rewrite its command. DMTCP
  reads its parent's /proc entry, which Landlock hides from a nested
  domain, so a DMTCP job's supervisor enters the job's domain itself once
  it has restored the job's tree. A CRIU job's warden enters it too.
  libcuda names its threads through /proc, and the CUDA checkpoint API
  finds a process by those threads, so a job may write existing /proc
  files, but only where /proc hides processes it cannot trace, as with
  the worker's ProtectProc=invisible. Elsewhere it could change other
  processes of the queue's user, so /proc stays read-only and GPU parking
  finds no CUDA. nix/fake-cuda.c checks the names too. Jobs fail without
  Landlock.
- src/main.rs launches or resumes DMTCP jobs for the drain through the
  internal queue-task verb. Every job goes through the queue, so compute
  never runs one outside the worker sandbox. src/hook.c, loaded into every
  process of a DMTCP job, puts each checkpoint's images in a generation
  directory, since image names persist and an exited child's image would
  otherwise look live. DMTCP renames a generation's images together, so a
  finished image and no partial one mean a whole set, and DMTCP numbers
  generations on across restores. src/snapshot.rs restores the newest
  whole set that passes gzip's check, falling back to the one before,
  removes newer and partial sets before a restore and retires all but the
  last two whole sets once a newer one is durable. Paired jobs keep the
  pair before as previous, and CRIU jobs the generation before, with BLAKE2
  checksums that src/criu.rs checks before a restore. src/compat.rs records
  the host in each checkpoint and notes in the job log what differs at a
  restore. It only explains, and never refuses a restore. Jobs started under an older hook still write
  every image into the job's directory, where several images mean an
  unrestorable checkpoint. DMTCP syncs compressed images, but compute must
  sync its own job metadata before launch. DMTCP ends a job whose image it
  cannot finish, as on a full disk, so a partial image at exit resumes the
  job from the last one. The coordinator lets the other processes continue
  without one that died writing its image, so compute ends the job when a
  partial image outlasts its finished siblings.
  src/shutdown.rs requests a fresh image before planned stops.
  An image keeps absolute monotonic deadlines, but the clock restarts at
  boot. src/hook.c records the job's clocks before each image, and
  src/clock.rs restores it in user and time namespaces that continue them.
  The drain sets the offsets before it enters Landlock. For CRIU jobs,
  compute-keeper's warden records the clocks before each dump, and the
  keeper starts a restore's warden in a time namespace that continues
  them. That takes CAP_SYS_ADMIN and CAP_SYS_TIME, which wardens drop.
  DMTCP can acknowledge a checkpoint before the writer finishes. Wait for
  publication. It refuses requests during a periodic checkpoint, so retry.
- src/criu.rs checkpoints queued jobs submitted with --criu, and src/cuda.c
  moves CUDA state around each dump. The queue service then holds
  CAP_CHECKPOINT_RESTORE, CAP_SYS_PTRACE, CAP_SYS_ADMIN and CAP_SYS_TIME,
  but only src/bin/compute-keeper.rs keeps them. It starts the drain as its parent
  without them, then serves CRIU jobs' supervisors. The drain opens a
  session over src/keeper.rs's protocol for each supervisor, so a stale
  reply never reaches the next, as tests/keeper.rs checks. For each job the
  keeper starts a warden in the job's cgroup and Landlock domain that keeps
  the capabilities. CRIU must share the job's domain: Landlock allows
  ptrace only into the same or a nested domain, and the parasite's
  abstract socket only out to one. The job cannot trace the warden, which
  holds capabilities it lacks. compute clears every capability at startup.
  Only dumps keep CAP_SYS_PTRACE, which Yama requires because the job is
  CRIU's sibling. Restores recreate the job as CRIU's child for the warden,
  a subreaper, to adopt. The job can rewrite its recorded PID, so the
  warden dumps only its own live child. A CRIU job's supervisor runs in a
  Landlock domain of its own, since the job's symlinks could otherwise
  lead its file operations into other jobs. There /proc hides the job's
  processes and the CUDA driver refuses its requests, as a GPU experiment
  on auseklis showed, so the warden lists and signals the job's processes
  and runs the CUDA helper. compute refuses a job whose command and records
  disagree on whether it uses CRIU. CRIU restores image capabilities
  unchecked, so compute-keeper, run as the pre-resume script, kills
  restored processes that hold any. Jobs lead their own session and start
  at a random PID in the upper half of pid_max. A restore needs the same
  PIDs, which a fresh boot would otherwise have reused.
- src/hook.c and src/snapshot.rs implement opt-in paired working-tree recovery
  using a DMTCP RESUME hook, Unix socket and reflink copies. Only managed
  work directories may be rolled back. Preserve the last complete pair on
  failure. Logs and external effects can repeat. Check glibc compatibility.
- nix/nixos.nix defines worker limits, queued jobs and wake targets. Preserve idle CPU scheduling, nice 19, idle I/O, memory limits,
  GPU isolation and the private network by default. worker.criu.enable grants
  compute-keeper the capabilities, worker.gpu.enable opens only NVIDIA devices and
  worker.network.enable shares the host's network. Worker services start
  from an empty read-only root with only the store, /etc, the system
  profile, /bin, /usr/bin, the queue and worker.readablePaths. Keep the
  Nix daemon's socket out, since its builds escape the job's limits.
  Jobs see no other users' processes.
  Avoid directives that add a seccomp filter, which CRIU cannot dump.
  nix/home-manager.nix configures the client.
- HTCondor was marked broken in the original nixpkgs pin and a scoped linker
  workaround failed. The current backend uses systemd and SSH. Central
  scheduling is required for all client jobs. See TODO.md for the wider roadmap.
- src/resources.rs handles resource requests. src/select.rs compares them
  with availability before ranking workers. The worker checks admission
  too. The NixOS worker enforces requested RAM via a delegated cgroup
  under the service, with the drain in supervisor and the child in workload.
  Each CPU slot and the optional GPU slot has a separate service.
  The pending lock protects assignment and job directory locks track
  running jobs. GPU jobs require --gpu and reserve device zero exclusively
  among queued jobs.
- src/nix.rs builds one output or shell profile on the client, copies it
  via ssh-ng, then registers roots on both hops. Keep Bash and DMTCP on
  the same nixpkgs pin. Remote store trust is separate from SSH login.

- src/jobs.rs owns job controls, metrics and retention. Retry reuses
  the working tree. tests/control.rs covers local scheduling and controls.
- src/scheduler.rs handles durable dispatch. The scheduler owns /var/lib/compute-scheduler.
  compute-dispatch.service is sandboxed and can write only that directory.
  Loopback workers also use receipt-checked SSH under a separate account.
  The scheduler holds jobs until a probed worker can start them. Never
  reassign a job with an assignment record, unless the worker reports it
  withdrawn: while draining, after failed starts, or at the scheduler's
  request once another worker could start it. A job held for five
  minutes reserves a worker by counting its request there in each pass.
  The worker removes an
  unstarted job from its queue under the pending lock before answering a
  poll, and the scheduler clears the assignment only after that answer. `clean ID` waits for the
  worker to acknowledge collection, then asks it to remove its copy.
  With --release-input the scheduler drops its input copy once the worker
  reports the job running, so retry needs a new submission. Array
  elements, forks and retries record the job whose original inputs they
  copy. A worker keeps the first copy it receives of an origin's inputs,
  and the scheduler asks it to stage that before sending them again.
  Copies appear whole by rename and are renamed away before removal, so
  a kept tree is never partial.
  A worker voids a delivery that never reached its queue, under the
  pending lock, only when its staged input or a partial copy proves the
  delivery came. Otherwise a lost receipt requires investigation. The SSH
  VM covers loss of connectivity before and after dispatch, interrupted
  deliveries, lost withdrawal answers and central result collection.
  compute-dispatch-keygen.service creates a missing dispatch key as root
  and keeps it owned by compute-scheduler with mode 0400. Its chown follows
  symlinks, so it refuses directories that anyone but root can change.
- During development the live desktop had no /etc/compute configuration
  and meness rejected noninteractive hardware-key authentication. Signing
  and offline activation were verified in VMs only. No deployment or
  key provisioning on real hosts has been performed.

- src/pressure.rs samples demand, handles persistent mode overrides and
  writes an atomic state file in /run/compute-pressure. The worker reads
  it to adjust workload cpu.max and distinguish full holds from GPU-only
  auto pauses. Keep manual pauses independent. Missing or stale readings
  from an enabled monitor cause a hold. A hold for memory alone reports a
  shortfall, and the drains mark only enough running jobs to free it. src/pressure/gpu.rs reads device
  zero and uses the workload cgroup to exclude our own tasks from pmon.
  The collector was sampled on auseklis. The full control loop with
  simulated encoder pressure is tested in nix/gpu-test.nix.
- Everything outside compute.slice has priority, and compute's own stalls
  never pause it. worker.automatic.enable alone should give a sensible
  worker: the module defaults every threshold, and src/resources.rs
  derives the RAM and VRAM reserves from the host's totals at runtime.
  Admission and the monitor share those reserves.

## Development and verification

Use `nix develop` or the existing direnv setup. Keep nixos-unstable locked.
Run the relevant checks before committing.

```sh
cargo fmt --check
cargo clippy --offline --all-targets -- -D warnings
cargo test --offline
nixfmt --check flake.nix nix/*.nix
nix flake check
nix build
python3 tests/nix.py ./result/bin/compute
python3 tests/recovery.py ./result/bin/compute
```

auseklis is now a deployed worker. Tests that drain a queue set
COMPUTE_CAPACITY to an empty policy, or the host's monitor holds them.
The last test needs a short reflink-capable path outside /tmp, by default
~/.cache or COMPUTE_TEST_DIR, a compatible
Python runtime and local DMTCP sockets. It simulates two interruptions in
an isolated queue and a restore after a reboot, which needs unprivileged
user namespaces. It then interrupts a shell with a Python child twice,
and makes only the child's next image fail. nix develop turns off address
randomization, which crashes programs that a DMTCP job runs, so the test
turns it back on. The flake check builds generated units and the package,
then boots nix/vm-test.nix with KVM. That test puts the queue on Btrfs and
covers path activation, planned stops, a failed snapshot,
a forced crash and a planned reboot, with a job of two processes. Run it alone with
`nix build -L .#checks.x86_64-linux.vm`. nix/ssh-test.nix boots a client
and two workers to cover staging, fetching and automatic selection over
real SSH. It also transfers a signed client-only Nix package with an
ephemeral test key. tests/nix.py uses the live daemon and packaged binary
to run all three Nix modes with DMTCP. nix/criu-test.nix enables worker.criu.enable with Yama at 1 and covers
CRIU jobs without a GPU: capabilities, stops, a crash, a reboot, pause,
cancel and a tampered image. Nix may warn about the custom
homeModules output. Evaluate Home Manager separately with the
sibling dotfiles input.

## Host context and follow-up

- meness is a custom-built always-on server. Its dotfiles README hardware
  description is stale. The SSH alias targets 172.16.1.100 and uses admin
  with a hardware-backed key. Keep the GPU available for Frigate and AI.
  Selection probes use BatchMode, so a key that prompts for a PIN makes a
  worker look unreachable. Check this before relying on automatic placement.
- auseklis is the desktop. The user confirmed its LAN interface, now lan0,
  reports `Supports Wake-on: pumbg` and `Wake-on: g`. On 2026-12-23
  `--wake` woke it from sleep and from hibernation, which waits for the
  LUKS passphrase. It hibernates two hours after suspending.
  Tailscale was stopped on the desktop. A relay on meness can broadcast
  on the LAN. The laptop aizsaule uses the OPNsense subnet route and is client-only.
  Verify connectivity and SSH aliases before assuming access.
- Both main workers use impermanence. Persist /var/lib/compute-queue with
  mode 0700 and the correct user.
  The SSH VM test covers the client against real OpenSSH and rsync, but
  the real hosts, their aliases and hardware-backed keys remain unverified.
- While jobs are pending, compute-queue.path restarts a stopped worker.
  A paused drain therefore waits rather than exiting.
- experiments/cuda records the CUDA and CRIU experiments. Run them with
  `nix run .#cuda-experiment` on a GPU host. They are not part of flake
  check. DMTCP checkpoints a CUDA process only after the driver moves its
  state into host memory, and a restarted image cannot restore GPU state.
  CRIU restored a CUDA process on auseklis when the user granted a
  transient unit CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE. The user
  accepted this route if it stays safely scoped, and src/criu.rs follows
  it. The experiment's compute arm passed on auseklis: the real queue
  stopped, killed and restored the CUDA counter, which printed every step
  once. On 2026-12-24 it passed again through compute-keeper, its warden,
  the warden's CUDA helper and a time namespace, as did the pause arm.
  Both passed again with the patched CRIU and the narrower job domain.
  Those runs used a transient unit with ProtectProc=invisible within one
  boot, not the worker service, so a GPU restore after a real reboot is
  untested.
- `compute pause --gpu` parks CUDA state for CRIU and plain jobs. The
  CRIU supervisor serializes this with periodic and shutdown dumps. Keep
  the pause marker independent of the monitor in src/pressure.rs. The
  optional worker.automatic policy samples PSI and foreground task names.
- The pause arm passed on the desktop with zero job capabilities and no
  disk image. It needs ProtectProc=invisible, so run it as experiments/cuda
  describes. `nix/gpu-test.nix` exercises
  the real queue service across guest reboot. Flake checks inject a test
  driver, while `nix run .#gpu-vm -- PCI_ADDRESS` needs a spare NVIDIA
  GPU already bound to vfio-pci. The desktop's only GPU is its boot
  adapter. No physical GPU reboot has been verified. Coordinate any real
  suspend, reboot or deployment with the user.
