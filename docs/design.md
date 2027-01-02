# Design decisions

The goal is to submit a project from a laptop, close the laptop and collect
results later:

```sh
compute submit \
  --devshell . \
  --cpus 8 \
  --memory 16G \
  --input . \
  -- python experiment.py
```

compute runs arbitrary long computations on spare home machines. Workers
should yield to foreground work, such as compilations, cameras and AI
services, and keep a job's progress through interruptions, with transparent
checkpoints wherever that is practical. All clients submit through one
scheduler.

Do not reopen the decisions below without a new reason. The linked issues say
more about each. [AGENTS.md](../AGENTS.md) records how the code keeps to them,
file by file.

## Yielding to other work

compute uses a machine's spare capacity while interactive work and system
services stay responsive:

| Foreground activity | Intended response |
|---|---|
| Machine unused | All spare resources |
| Browsing | Idle scheduling |
| Compilation | Reduce CPU allocation |
| Heavy compilation | Suspend CPU jobs if needed |
| Gaming | Release VRAM and reduce CPU use |
| Memory pressure | Checkpoint and evict only enough jobs |
| Critical temperature | Suspend work |

- **Before a worker admits a job, it budgets for what pausing and restoring
  the job needs too**, such as host memory for the state of a GPU job and disk
  space for checkpoints.
- **The monitor holds jobs for I/O pressure from any cause**, even when
  compute's own jobs do little I/O. Gating the hold on compute's I/O rate
  was too specific to one symptom. The kernel offers no better default:
  the `none` scheduler, usual on NVMe drives, ignores the jobs' idle I/O
  class, and iocost with only `enable=1` ignores latency in Linux 6.18.
  `worker.automatic.io` sets the threshold, or null turns the hold off.

## Workers

- **A drain is a transient state** that becomes a manual pause once the
  worker's started jobs have left ([#152]).
- **With `worker.returnToSleep`, a woken worker returns to the state it
  left**, after a cooldown, and only if nobody used it ([#173]). compute reads
  idleness from logind rather than from any one desktop's idle daemon.
- **Jobs spread over workers by default.** Packing them keeps whole workers
  free for large jobs, but large jobs gained only a few minutes in a
  simulation with guessed sizes, so it is an option ([#117]).
- **CRIU's capabilities stay in a small separate helper**, compute-keeper,
  so that a bug in the drain cannot reach them ([#133]).

## Disk space and copies

- **The last published checkpoint stays until its replacement is durable**,
  paired with its files. File snapshots share unchanged extents, but process
  images are written anew each time, so they need a budget of their own.
- **The scheduler and a worker each budget their own storage.** Where they
  share a filesystem, each leaves alone what the other's transfers still need
  ([#215]).
- **The scheduler keeps its copy of a job's inputs until the job is cleaned.**
  A retry can then use any worker, also while the one that ran the job sleeps
  or is short of space, and results leave out inputs that the job did not
  change. `--release-input` gives the space back earlier ([#160]).
- **rsync is the only way to copy trees between hosts.** Incremental Btrfs
  send and receive would save little, and needs a helper on every host that is
  close to root and reads streams from the network ([#274]).
- **Jobs have no disk quotas of their own.** Only root can create or limit a
  Btrfs quota group, and a job at its limit would fail where it now finds
  space that others leave. `--disk` is a request, and an optional quota for
  the whole worker protects other programs ([#219]).
- **Every checkpoint image is complete.** Incremental images save nearly
  everything or nothing, depending on the job, and need every image before
  them. DMTCP's images are compressed, since igzip is fast enough. CRIU's are
  not, since its compression freezes a job for longer ([#188]).
  [experiments/images](../experiments/images/README.md) says when to look
  again.

## Scope

- **compute is a small Rust CLI over simple Linux tools.** systemd and SSH do
  the work underneath, after a trial of HTCondor failed on packaging, and
  ordinary commands such as `compute status` work over SSH.
- **compute reports what happened and prints figures**, and leaves showing
  them to standard desktop interfaces rather than to one bar or notification
  daemon.
- **Special cases for one kind of job live in small extensions**, which
  compute's own code knows nothing about.
- **There are no helpers for particular trainers.** `--rerun` serves any
  program that saves its own progress. A script finds its own newest checkpoint
  in a few lines, while what makes one complete differs between trainers
  ([#262]).

[#117]: https://github.com/mkorje/compute/issues/117
[#133]: https://github.com/mkorje/compute/issues/133
[#152]: https://github.com/mkorje/compute/issues/152
[#160]: https://github.com/mkorje/compute/issues/160
[#173]: https://github.com/mkorje/compute/issues/173
[#188]: https://github.com/mkorje/compute/issues/188
[#215]: https://github.com/mkorje/compute/issues/215
[#219]: https://github.com/mkorje/compute/issues/219
[#262]: https://github.com/mkorje/compute/issues/262
[#274]: https://github.com/mkorje/compute/issues/274
