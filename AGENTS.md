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

- src/client.rs and transfer.rs handle explicit host selection, SSH and rsync.
  Preserve argument boundaries. Submission uses a length-prefixed payload.
- src/queue.rs owns a persistent, serial queue per host. A systemd path unit
  watches pending links. Publish results before unlinking. Keep uncheckpointed
  jobs from replaying after an interruption. The queue runs trusted commands
  as the configured login user.
- src/main.rs launches or resumes single-process DMTCP jobs. src/shutdown.rs
  requests a fresh image before planned stops. DMTCP can acknowledge a
  checkpoint before the writer finishes. Wait for publication.
- src/hook.c and src/snapshot.rs implement opt-in paired working-tree recovery
  using a DMTCP RESUME hook, Unix socket and reflink copies. Only managed
  work directories may be rolled back. Preserve the last complete pair on
  failure. Logs and external effects can repeat. Check glibc compatibility.
- nix/nixos.nix defines worker limits, declared jobs, queued jobs and wake
  targets. Preserve idle CPU scheduling, nice 19, idle I/O, memory limits,
  and GPU isolation by default. nix/home-manager.nix configures the client.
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
an isolated queue. The flake check builds generated units and the package.
It does not boot a VM. Nix may warn about the custom homeManagerModules
output. Evaluate Home Manager separately with the sibling dotfiles input.

## Host context and follow-up

- meness is a custom-built always-on server. Its dotfiles README hardware
  description is stale. The SSH alias targets 172.16.1.100 and uses admin
  with a hardware-backed key. Keep the GPU available for Frigate and AI.
- auseklis is the desktop. The user confirmed enp7s0 reports
  `Supports Wake-on: pumbg` and `Wake-on: g`. A real wake cycle is untested.
  Tailscale was stopped on the desktop. A relay on meness can broadcast
  on the LAN. The laptop aizsaule should reach home through Tailscale.
  Verify connectivity and SSH aliases before assuming access.
- Both main workers use impermanence. Persist /var/lib/compute-queue with
  mode 0700 and the correct user, plus any declared job state directories.
  The transfer tests used real rsync with a stand-in for SSH. Live SSH,
  actual systemd stop/start and reboots remain unverified.
- Next, validate worker activation and shutdown in an isolated NixOS test,
  including recovery after one failed snapshot and repeated interruptions.
  Consider Nix GC roots for active jobs, cancellation, machine selection,
  and later optional CUDA/CRIU experiments. GPU recovery is unimplemented.
  Coordinate any real suspend, reboot or deployment with the user.

At handoff, commit 9e3fa42 passed Clippy, Cargo tests, nix flake check and
the packaged recovery test with two forced worker interruptions on Btrfs.
