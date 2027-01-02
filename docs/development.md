# Development

[CONTRIBUTING.md](../CONTRIBUTING.md) has the rules for a change and its pull
request. This page says how issues are sorted, where things are and how
compute is tested. Run the commands below in `nix develop`.

## Issues

The closed [issues](https://github.com/mkorje/compute/issues) include what was
finished before the roadmap moved there on 2026-12-31, and lead to the pull
request or commits that did it. Use GitHub's own structure where it has one,
and labels for the rest:

- **Type:** exactly one.
  - Bug: something does not work as it should.
  - Enhancement: a new feature or a better one.
  - Optimization: less time, memory or disk for the same result.
  - Documentation: new or corrected documentation.
  - Cleanup: upkeep that leaves behaviour unchanged, such as refactoring or CI.
  - Discussion: a question or decision to settle.
  - Investigation: research or an experiment to learn what to build.
  - Verification: a test or measurement to confirm that something works.
  - Tracking issue: a parent, with the issues of one subject as its sub-issues.
- **Priority and Effort:** on open issues, and a tracking issue has only a
  priority.
- **Needs:** what an open issue waits for, which is real hardware with someone
  beside it, a decision, or a way to reproduce a bug.
- **Relationships:** the issues that block this one, and others it relates to.
- **[Milestone](https://github.com/mkorje/compute/milestones):** what comes
  next. The descriptions say in which order.
- **[Labels](https://github.com/mkorje/compute/labels):** at least one area,
  such as `gpu` or `scheduling`, and where they fit:
  - `breaking change`: whoever updates has to change their setup.
  - `regression`: it used to work, and a later change broke it.
  - `good first issue` and `help wanted`: for contributors.
  - `dependencies`: on the pull requests of Dependabot and `update.yaml`.

## Checks

To run the checks locally:

```sh
cargo fmt --check
cargo clippy --offline --all-targets -- -D warnings
cargo test --offline
nixfmt --check flake.nix nix/*.nix tests/*.nix
nix flake check
```

The flake check covers every test, except for those on a live host or a real
GPU. Nix may warn about the custom `homeModules` output. Keep the flake
on nixos-unstable, locked in flake.lock.

Give each clone or worktree its own `CARGO_TARGET_DIR`. With a shared one,
cargo takes another tree's `tests/*.rs` binaries for fresh and runs those.

GitHub Actions runs all of these on pull requests and pushes to main, as
`.github/workflows/ci.yaml` describes. One job runs the formatters and
clippy in `nix develop`. The others build each package, whose build runs
the cargo tests, and each flake check, with KVM, in jobs of their own.
They read the lists from the flake, so a new check or package joins CI
without a change to the workflow. A last job, All checks, passes only when
every other job did, so it is the one check for main to require. A new push
to a pull request cancels its earlier run, but every run on main finishes.

Every Monday `update.yaml` opens a pull request that updates flake.lock and
starts CI on it. Where main requires a status check, it also turns on
auto-merge, so the update lands once CI passes. Dependabot opens pull
requests for the GitHub Actions and Cargo dependencies.

## Code scanning

`.github/workflows/codeql.yaml` scans main and pull requests with CodeQL, and
main once a week. All checks does not wait for it. Its threat model is
`remote`, but on its own CodeQL finds no remote input in compute, since it
knows nothing of sshd's forced commands or Unix sockets. With `local` added, it
distrusts every argument, variable and file, and opens over a thousand alerts.

The files in `.github/codeql/extensions/compute/` tell it what is what:

- **Sources:** the functions where input crosses a trust boundary, over SSH,
  through `/run/compute-offer` or in a file that a job can write.
- **Checks:** the functions that make such input safe, and for what. A check
  listed here hides every later use of the value from CodeQL, so list one
  only if it rules out everything that could go wrong.
- **Flow:** functions of the standard library that CodeQL loses track in.

CodeQL then opens an alert for a path or command made of such input without
a check. On a pull request it only shows those in lines that the pull request
changes, and the scan of main shows the rest. Keep the files true:

- Add a function that takes arguments from another host to the sources, and
  change its name or the order of its parameters there too. Nothing warns
  about a name that no longer exists.
- Check a value before it becomes part of a path, through an `if` of its own.
  CodeQL follows `if !queue::is_id(id)` where `id` is a `&str`, but not a check
  of `&id` for a `String`, nor one in the guard of another match arm. Where a
  check returns a `Result`, use the value that it returns, as with
  `let key = token(key)?`.

No alert is no proof, since CodeQL does not follow everything:

- the arguments of `compute scheduler` and `compute worker`, which
  `client::manage` takes and mostly checks all at once
- what is in a submission, once `queue::decode` has taken it apart
- most records of a job, which `jobs::read` returns
- requests to compute-keeper, past the point where it tells them apart
- the store paths that a peer lists for a disk probe
- what other hosts answer over SSH
- a symlink that a job planted

To try a change, install the CodeQL bundle, whose terms allow it for open
source code, and compare the alerts with and without a check. Without
`--rerun` it repeats the earlier results:

```sh
codeql database create /tmp/compute-db --overwrite \
  --language=rust --source-root=.
codeql database analyze /tmp/compute-db --rerun \
  --format=csv --output=/tmp/alerts.csv \
  --additional-packs=.github/codeql/extensions \
  --model-packs=mkorje/compute-models \
  codeql/rust-queries:codeql-suites/rust-code-scanning.qls
```

## Layout

| Path | Contents |
|---|---|
| `src/main.rs`, `src/help.rs` | Command dispatch and help |
| `src/client.rs`, `src/transfer.rs` | The client's SSH and rsync |
| `src/nix.rs`, `src/roots.rs` | Nix environments and garbage collector roots |
| `src/offer.rs` | Inputs and results handed between a client and the worker on its host, and earlier inputs to compare new ones with |
| `src/scheduler.rs`, `src/select.rs`, `src/batch.rs` | Dispatch, placement, arrays and dependencies |
| `src/params.rs` | The parameters of `compute sweep` |
| `src/counts.rs` | How many jobs are at which stage, for a status bar |
| `src/top.rs`, `src/top/` | The live view: the reports behind it, the terminal and what it shows |
| `src/history.rs` | What earlier runs of a command used |
| `src/footprint.rs` | The disk space that a finished job's files took |
| `src/sweep.rs` | What runs of commands that differ only in numbers tell about another |
| `src/events.rs` | What happened to jobs and workers, and running a command for it |
| `src/stats.rs` | What finished jobs used, added up |
| `src/faults.rs` | What went wrong with a job's checkpoints, or why it cannot start again |
| `src/queue.rs`, `src/supervise.rs`, `src/jobs.rs` | The worker's queue, its processes, job records and controls |
| `src/queue/drain.rs`, `src/queue/admit.rs` | Claiming, running and watching jobs, and what may start |
| `src/queue/pause.rs`, `src/queue/evict.rs` | Pausing, parking and freezing a job, and which jobs make way when memory runs short |
| `src/queue/sandbox.rs` | What a job, its engine and its supervisor may read and write |
| `src/room.rs` | The disk space that transfers under way still need |
| `src/resources.rs`, `src/storage.rs`, `src/reclaim.rs`, `src/btrfs.rs` | Admission, disk budgets, cleanup and job trees |
| `src/snapshot.rs`, `src/hook.c`, `src/shutdown.rs` | DMTCP checkpoints, their paired files and planned stops |
| `src/rollback.rs` | Going back to a checkpoint that the user chose |
| `src/pace.rs` | When a job is saved next |
| `src/program.rs` | Whether DMTCP can save a job's program |
| `src/criu.rs`, `src/cuda.c` | CRIU checkpoints and CUDA state |
| `src/clock.rs`, `src/compat.rs`, `src/sessions.rs`, `src/stall.rs` | A restored job's clocks, what changed on its host, which sessions come back, and restores that hang |
| `src/bin/compute-keeper.rs`, `src/keeper.rs`, `src/caps.rs` | The CRIU helper that holds capabilities |
| `src/sys.rs` | What several modules need of the C library |
| `src/landlock.rs`, `src/gate.rs` | The job sandbox and the SSH forced command |
| `src/pressure.rs`, `src/pressure/gpu.rs` | The resource monitor |
| `src/energy.rs` | The energy that a job uses |
| `src/hours.rs`, `src/battery.rs` | The hours in which a worker runs jobs, and the battery charge it needs |
| `src/powercap.rs` | The CPU power limit while jobs run |
| `src/wake.rs`, `src/power.rs` | Waking workers and returning them to sleep |
| `src/reboot.rs` | Rebooting a worker for an update once its jobs allow it |
| `.github/codeql/extensions/` | Which input CodeQL distrusts, and what makes it safe |
| `extensions/` | Programs for one kind of job, which only use what every job can |
| `nix/nixos.nix`, `nix/scheduler.nix`, `nix/home-manager.nix` | Modules |
| `nix/dmtcp-fork.patch`, `nix/dmtcp-exec.patch`, `nix/dmtcp-files.patch` | Fixes to DMTCP for jobs with several processes or programs |
| `nix/dmtcp-join.patch` | A fix to DMTCP for jobs that wait for a thread after a restore |
| `nix/dmtcp-threads.patch` | Fixes to DMTCP for jobs whose threads open files or start programs |
| `nix/dmtcp-fcntl.patch`, `nix/dmtcp-tmpfile.patch`, `nix/dmtcp-pty.patch` | Fixes to DMTCP for copied file descriptors, temporary files without a name and pseudo-terminals |
| `nix/*-test.nix`, `nix/check.nix` | NixOS virtual machine tests and the module check |
| `tests/control.rs`, `tests/queue.rs`, `tests/keeper.rs`, `tests/parking.rs`, `tests/cuda.rs`, `tests/events.rs`, `tests/counts.rs`, `tests/top.rs` | Local scheduling, queue, keeper, GPU parking, CUDA helper, event, count and live view tests |

[AGENTS.md](../AGENTS.md) records what each part has to keep to, and
[design.md](design.md) what has been decided.

## Tests

`cargo test` covers units and runs local queues in `tests/`. The package
build runs it again in the Nix sandbox.

The Python tests drive the packaged binary with DMTCP. The `local` virtual
machine test runs both as an ordinary user. You can also run them on a
development host, against its own kernel, filesystem and Nix daemon:

```sh
nix build
python3 tests/nix.py ./result/bin/compute
python3 tests/recovery.py ./result/bin/compute
```

Use Python from `nix develop`. The tests keep their queues in
`~/.cache`, or in `COMPUTE_TEST_DIR`, since jobs cannot write to `/tmp`
when the queue lives there. On a host that is itself a worker, tests that
drain a queue set `COMPUTE_CAPACITY` to an empty policy, or the host's
monitor holds them.

- `tests/nix.py` runs a checkpointed job in each of the three Nix modes,
  building the project in `tests/nix-project.nix`.
- `tests/recovery.py` needs a short, reflink-capable path outside `/tmp`,
  local DMTCP sockets and unprivileged user namespaces. In isolated queues,
  it interrupts jobs repeatedly, restores one after a simulated reboot with
  its clocks continued, and checks a job with a child process, one that
  keeps starting programs, one that replaces its program, one whose
  processes each write a file, one that has deleted an open file, a failed
  image, a child's lost image, an image that takes long, a job without
  paired files, a checkpoint that cannot be restored, going back to a
  chosen one, restores that hang while loading an image and after it, a
  restored job that cannot report itself, a pause of the GPU that becomes a
  full one and a memory hold that checkpoints only the chosen job.
  `--only test_clocks` runs just that part. `nix develop` turns off address
  randomization, which workers keep, so the test turns it back on. Given an
  earlier build as a second argument, it interrupts a job under that build
  and restores it under the first. Only a live run can do that.

## Virtual machine tests

`nix flake check` builds the package and generated units, then boots
NixOS virtual machines with KVM. Run one alone with
`nix build -L .#checks.x86_64-linux.NAME`.

| Check | Covers |
|---|---|
| `vm` | A queue on Btrfs: path activation, planned stops, failed snapshots and checkpoints, a job killed for memory during a dump, crashes, reboots, disk quotas, multi-process jobs, inputs kept for a scheduler, CPU and memory measurements, the job sandbox, restore tests, restores that fail or hang, falling back to an older checkpoint, going back to a chosen one, and programs that DMTCP cannot save or that launch others, also for jobs that need a checkpoint, and a program that saves its own progress and runs again |
| `criu` | CRIU jobs without a GPU, with Yama's `ptrace_scope` at 1: capabilities, stops, crashes, reboots, pause, cancel, tampered images and records, falling back to an older checkpoint when a restore fails or hangs, going back to a chosen one, saving a program that DMTCP cannot and processes whose parents have exited, and under both engines a job in the slot of one that could not be saved and then ran out of memory |
| `gpu` | The GPU queue with real CRIU and a test double for the CUDA driver, including automatic parking, a stop without disk space for the parked state and recovery after a fresh boot |
| `pressure` | A worker beside other work: load inside compute, a desktop and a system service together, a cgroup that appears at runtime, and CPU, I/O and memory pressure at once |
| `ssh` | A client and two workers, one of them also the scheduler, over real OpenSSH and rsync: staging, shared, offered and resubmitted inputs, results fetched from the local worker, unchanged inputs in results and the space they save, results that the worker cannot read, the space kept for an upload, inputs that the scheduler dropped, snapshots, arrays, dependencies, placement by spreading and by packing, jobs sized from earlier runs or kept alone, draining, lost connections, a full disk, events, checkpoint errors, key restrictions and a signed Nix package |
| `power` | Returning a worker that compute woke to power-off or suspension, with a job, a login, an inhibitor, a desktop session's hints and an RTC alarm |
| `limits` | Limits on when a worker runs jobs: its hours, by a clock that the test sets, and its battery, from files that stand in for the kernel's. The CPU power limit, with such files too |
| `local` | The Python tests as an ordinary user, with a queue that takes the reflink backend and the pinned nixpkgs offline |
| `update` | Reboots for updates after an upgrade that a stand-in runs: one that needs no reboot, a job that is waited for, others that go on, run again or start after the boot, a reboot called off, a manual pause and a deadline |
| `notify` | Desktop notifications from the Home Manager module's service, shown by mako under a headless compositor, also for jobs that finished after a logout |
| `ffmpeg` | `ffmpeg-segments`, without a virtual machine: a video encoded with an interruption and in shares, compared with its source frame by frame |
| `module` | Module evaluation and generated configuration |

`nix flake check --max-jobs 3 --keep-going -L` runs several at once and
prints their logs. The `ssh` check takes about 15 minutes, `power` 7, `vm` 4
and the others about 3 each. A change to the docs or Nix modules leaves the
package cached, and any check that does not use the module.

- Nix reads the tree when a check starts, and sees a new file only after
  `git add`. Commit first and pin a long check to the commit, so that later
  edits cannot change what it tests:

  ```sh
  nix build --no-link -L "git+file://$PWD?rev=$(git rev-parse HEAD)#checks.x86_64-linux.vm"
  ```

- A failed check can leave its output directory in the store. Ask
  `nix path-info` whether a check has passed, not whether the path exists.
- To repeat one part of the `ssh` check in about a minute, copy the clone, cut
  `nix/ssh-test.nix` down to its first subtest and the one you want, then
  `git add -A` and build the check there. The driver lints the script and
  rejects unused imports and a variable named `log`. Building
  `checks.x86_64-linux.ssh.driver` runs only the lint.
- `compute pause` from the `ssh` check's client pauses the workers too. To
  hold only dispatch, create `paused` in the scheduler's directory.
- The `notify` check evaluates the Home Manager module with stub options only,
  so also evaluate it in a configuration that imports it.

## GPU hardware

The flake checks never touch a real GPU.

- `nix run .#cuda-experiment` runs the CUDA and CRIU experiments in
  [experiments/cuda](../experiments/cuda/README.md) on a host with an
  NVIDIA GPU, within one boot and outside the worker service. Its `pause`
  arm needs no capabilities, but runs only where `/proc` hides other
  processes, so run it in a transient unit with `ProtectProc=invisible` as
  that page shows.
- `nix run .#gpu-vm -- 0000:03:00.0` runs the `gpu` test, which takes the
  queue service through a reboot of the guest, with the real CUDA counter and
  NVIDIA driver. Substitute the PCI address of a spare, non-boot NVIDIA GPU
  already bound to `vfio-pci`. The runner checks the binding and never
  detaches devices. The host needs KVM, a viable VFIO group and enough locked
  memory for an 8 GiB guest. The GPU must support the open NVIDIA driver, CUDA
  checkpoints and device reset.
