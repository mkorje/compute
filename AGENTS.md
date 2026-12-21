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
  nix-store and the daemon. Declared job services need Nix on PATH.
- src/client.rs and transfer.rs handle host selection, SSH and rsync.
  Preserve argument boundaries. Submission uses a length-prefixed payload.
  src/select.rs probes COMPUTE_HOSTS for --host auto and --host all.
  Automatic submissions print HOST:ID, which other commands accept.
- src/queue.rs owns a persistent, serial queue per host. A systemd path unit
  watches pending links. Publish results before unlinking. Keep uncheckpointed
  jobs from replaying after an interruption. The queue runs trusted commands
  as the configured login user. Pause and cancel are marker files, so they
  need no systemd privileges. src/supervise.rs makes the drain a child
  subreaper so that they reach daemonized processes such as DMTCP's
  coordinator.
- src/main.rs launches or resumes single-process DMTCP jobs. DMTCP syncs
  compressed images, but compute must sync its own job metadata before
  launch. src/shutdown.rs requests a fresh image before planned stops.
  DMTCP can acknowledge a checkpoint before the writer finishes. Wait for
  publication. It refuses requests during a periodic checkpoint, so retry.
- src/criu.rs checkpoints queued jobs submitted with --criu, and src/cuda.c
  moves CUDA state around each dump. The queue service then holds
  CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE. src/caps.rs clears ambient and
  inheritable sets for every job and helper. Only dumps keep CAP_SYS_PTRACE,
  which Yama requires because the job is CRIU's sibling. Restores recreate
  the job as CRIU's child for the supervisor to adopt. CRIU restores image
  capabilities unchecked, so compute, run as the pre-resume script, kills
  restored processes that hold any. Jobs lead their own session and start
  at a random PID in the upper half of pid_max. A restore needs the same
  PIDs, which a fresh boot would otherwise have reused.
- src/hook.c and src/snapshot.rs implement opt-in paired working-tree recovery
  using a DMTCP RESUME hook, Unix socket and reflink copies. Only managed
  work directories may be rolled back. Preserve the last complete pair on
  failure. Logs and external effects can repeat. Check glibc compatibility.
- nix/nixos.nix defines worker limits, declared jobs, queued jobs and wake
  targets. Preserve idle CPU scheduling, nice 19, idle I/O, memory limits,
  and GPU isolation by default. queue.criu grants the capabilities and
  queue.gpu opens only NVIDIA devices. nix/home-manager.nix configures the
  client.
- HTCondor was marked broken in the original nixpkgs pin and a scoped linker
  workaround failed. The current backend uses systemd and SSH. Central
  scheduling and automatic placement remain open design questions.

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
python3 tests/recovery.py ./result/bin/compute
```

The last test needs a short reflink-capable temporary path, a compatible
Python runtime and local DMTCP sockets. It simulates two interruptions in
an isolated queue. The flake check builds generated units and the package,
then boots nix/vm-test.nix with KVM. That test puts the queue on Btrfs and
covers path activation, planned stops, a declared job, a failed snapshot,
a forced crash and a planned reboot. Run it alone with
`nix build -L .#checks.x86_64-linux.vm`. nix/ssh-test.nix boots a client
and two workers to cover staging, fetching and automatic selection over
real SSH. nix/criu-test.nix enables queue.criu with Yama at 1 and covers
CRIU jobs without a GPU: capabilities, stops, a crash, a reboot, pause,
cancel and a tampered image. Nix may warn about the custom
homeManagerModules output. Evaluate Home Manager separately with the
sibling dotfiles input.

## Host context and follow-up

- meness is a custom-built always-on server. Its dotfiles README hardware
  description is stale. The SSH alias targets 172.16.1.100 and uses admin
  with a hardware-backed key. Keep the GPU available for Frigate and AI.
  Selection probes use BatchMode, so a key that prompts for a PIN makes a
  worker look unreachable. Check this before relying on --host auto.
- auseklis is the desktop. The user confirmed enp7s0 reports
  `Supports Wake-on: pumbg` and `Wake-on: g`. A real wake cycle is untested.
  Tailscale was stopped on the desktop. A relay on meness can broadcast
  on the LAN. The laptop aizsaule should reach home through Tailscale.
  Verify connectivity and SSH aliases before assuming access.
- Both main workers use impermanence. Persist /var/lib/compute-queue with
  mode 0700 and the correct user, plus any declared job state directories.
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
  once. That ran in a transient unit within one boot, not in the worker
  service, so a GPU restore after a real reboot is untested.
- The driver's suspend alone frees the GPU without a checkpoint. A pause
  that releases the GPU for Frigate or AI is a possible follow-up.
  Coordinate any real suspend, reboot or deployment with the user.

At handoff, every item from the earlier follow-up list is done: GC roots,
cancel, pause, automatic machine selection and the CUDA/CRIU experiments.
Queued jobs can now use CRIU, which also keeps CUDA state. nix/criu-test.nix
found that PrivateDevices blocks CRIU and that a reboot reuses job PIDs.
Both are handled. nix flake check passed with all three VM tests. Neither
queue.criu nor queue.gpu is enabled on a real host. The compute arm
passed on auseklis, so whether and where to enable them is now the user's
decision. Keep the meness GPU free for Frigate and AI.
