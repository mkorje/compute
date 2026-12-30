# Compute roadmap

The goal is to submit a project from a laptop, close the laptop and collect
results later. Workers should yield to foreground work and retain progress
through interruptions. All clients submit through one scheduler. Checked
items are implemented. Examples here describe the intended interface. See
[README.md](README.md) and [docs/](docs/) for current behaviour and
limitations, and [AGENTS.md](AGENTS.md) for how to work on the code.

## Target workflow

```sh
compute submit \
  --devshell . \
  --cpus 8 \
  --memory 16G \
  --checkpoint auto \
  --input . \
  -- python experiment.py
```

## Next priorities

Use spare capacity while keeping interactive work and system services responsive.
Before admitting a job, budget for the resources needed to pause and restore it.
Checked items track implementation. Hardware validation is tracked separately.

| Order | Next milestone | Where |
|---:|---|---|
| 1 | Run CUDA jobs through the deployed keeper, then restore one after a real reboot | §8.6 |
| 2 | Verify a real return to sleep after a wake | §6 |
| 3 | Measure desktop and server responsiveness, then tune CPU and GPU responses | §8.4–§8.6 |

All of them need real hardware and someone beside it, so code work can
continue between them. The scheduler withdraws unstarted jobs and the
worker evicts jobs for memory on its own, and the interruption tests guard
both against duplicate or lost jobs. Add regression tests with each change.
Power policies, migration and workload-specific helpers remain on the
broader roadmap below.

## Decisions

Do not reopen these without a new reason.

- **The monitor holds jobs for I/O pressure from any cause**, even when
  compute's own jobs do little I/O. Gating the hold on compute's I/O rate
  was too specific to one symptom. The kernel offers no better default:
  the `none` scheduler, usual on NVMe drives, ignores the jobs' idle I/O
  class, and iocost with only `enable=1` ignores latency in Linux 6.18.
  `worker.automatic.io` sets the threshold, or null turns the hold off.
- **A drain is a transient state** that becomes a manual pause once the
  worker's started jobs have left.
- **A woken worker returns to the state it left**, after a cooldown, and
  only if nobody used it. compute reads idleness from logind rather than
  from any one desktop's idle daemon.
- **CRIU's capabilities stay in a small separate helper**, compute-keeper,
  so that a bug in the drain cannot reach them.
- **Live tests are extras.** Every behaviour needs a test that the flake
  check runs.

## 1. Resource-aware scheduling · very high

```sh
compute submit --cpus 8 --memory 16G -- ./simulation
compute submit --gpu --vram 6G -- python train.py
compute submit --threads 4 -- ffmpeg ...
compute nodes
```

- [x] Probe workers, skip paused and unreachable hosts, prefer shorter queues and lower load per CPU.
- [x] Run each job in its own service under shared idle scheduling and memory limits.
- [x] Carry explicit CPU, RAM, GPU and VRAM requests through submission.
- [x] Advertise available CPU, memory, GPU policy, free VRAM and checkpoint support.
- [x] Filter workers before ranking by load. Check CPU count, available RAM, GPU eligibility, VRAM and CRIU support.
- [x] Show host state and resource availability with `compute nodes`.
- [x] Restrict jobs to their requested CPUs and support a separate thread-count hint.
- [x] Enforce hard per-job memory budgets inside the NixOS worker-wide limit.
- [x] Isolate CPU and GPU jobs and reserve the entire GPU for one queued job.
- [x] Run independent jobs concurrently when they fit available budgets.
- [x] Report architecture, kernel, accelerator policy and checkpoint support.
- [x] Share the worker admission calculation with scheduler probes. Report
  unreserved CPUs, RAM, VRAM and disk in `compute nodes`, and prefer
  workers that can start a job at once.
  Recheck locally at launch because the probe can go stale. Offer
  `compute nodes --json` with running and queued counts, so drivers can
  size their concurrency to the fleet.
- [x] Accept `--disk SIZE` and place jobs by free disk after the reserves
  in §8.1.
- [x] Replace `worker.parallelism` with `maxJobs`, a cap on concurrent CPU
  jobs (default 16) that admission fills dynamically. Each job keeps its own
  service, so concurrent jobs never share `/tmp`, a network namespace, a
  cgroup or a checkpoint runtime. The GPU service stays separate.
- [x] Start a further CPU job only when its CPUs fit beside smoothed
  external CPU use and a per-host reserve, by default 10% of cores. The
  first CPU job and the GPU job start whenever they fit. Memory must fit
  and the monitor must not be throttling or holding work. Start jobs one
  at a time, so each one's pressure shows before the next starts.
- [x] Size jobs that omit `--cpus` or `--memory` from measured use instead
  of running them alone, so that a small job does not block others. The
  scheduler remembers what earlier runs of a command used. The size only
  decides what runs beside a job, and one that outgrows it pauses until it
  can run alone. Suspended jobs without checkpoints keep their memory, so if
  several outgrow their sizes at once, the first to go on can run out. In the
  worst case it gets little more than its own share, such as a fifth of the
  worker beside seven others. `--memory`, `--alone` or checkpoints avoid
  that. The SSH VM test runs a pair side by side, makes a plain and a
  checkpointed job outgrow theirs, and then two at once.
- [x] Let a job ask to run alone with `--alone`, such as a benchmark.
- [x] Budget disk for the first checkpoint of a job sized from earlier runs
  by its expected memory. The guess only holds back other jobs: an idle
  worker with less space still takes the job, and still saves it.
- [x] Learn VRAM apart from host memory. `peak_held_bytes` leaves out what a
  dump or a pause moved there, and later runs keep room for it from the
  start. The GPU VM check measures a stand-in for parked state, since the
  test driver moves none. How soon a real driver gives that memory back
  after a resume is untested.
- [x] Expect a size for commands that differ only in their arguments, as in
  a sweep without `--array`. They may differ only in numbers, and three that
  line up with the new one must have used much the same. Other arguments,
  such as names of methods or files, still make another command.
- [x] Explain why a job is waiting, including which request each worker
  cannot satisfy and whether the constraint is temporary.
- [x] Rank eligible workers by resource fit as well as queue length and load.
  Test preserving scarce GPU capacity when a CPU job fits another worker.
- [x] Offer best-fit packing by free CPUs and RAM, which keeps whole
  workers free for large jobs at the cost of spreading load. Spreading stays
  the default, since large jobs gained only a few minutes in a simulation
  with guessed sizes. Jobs that run alone, and those with --no-checkpoint
  but no --memory, are spread in either case.
- [x] Assign a job only when a worker can start it now and hold it
  centrally otherwise. Subtract each assignment from the probed capacity
  within a dispatch pass. Withdraw a job left unstarted while another worker
  could run it, using the confirmed withdrawal protocol in §5. Respect
  explicit host constraints. Workers count the queued jobs they would
  start next, and `worker.maxJobs`, in what they report free.
- [x] Keep small jobs from starving a large or exclusive job that waits
  for a whole worker, for example by reserving the next worker to free up.
- [x] Let short jobs backfill a reserved worker when `--time-limit` shows
  they end before running work frees what the reservation waits for.
  Workers report when their jobs reach their limits and what that frees.

Target output with illustrative capacity after reserves and commitments

```text
HOST       STATE      CPU FREE/TOTAL   RAM FREE   VRAM FREE   DISK FREE   JOBS
server     online          22/24       33.8 GiB     1.4 GiB     300 GiB      1
desktop    online          14/16       16.9 GiB     5.7 GiB      40 GiB      1
vps        draining          1/2        1.0 GiB           -       8 GiB      1
```

The NixOS queue reserves the entire first NVIDIA device for one GPU
job at a time. This protects compute jobs from competing queue users.
Foreground applications remain outside this reservation.

## 2. Native Nix integration · very high

```sh
compute submit --flake .#simulation -- --iterations 100000
compute submit --devshell . -- python experiment.py
compute submit --package nixpkgs#sage -- sage calculation.sage
```

- [x] Stage working directories, including uncommitted edits, with rsync.
- [x] Keep referenced local store paths alive with indirect GC roots.
- [x] Resolve and build a flake executable on the submitting host.
- [x] Supply a development shell to a job without interactive setup on the worker.
- [x] Add a package's executables to the job environment.
- [x] Use `nix copy` to transfer missing closures before enqueueing.
- [x] Retain transferred environments for queued jobs and checkpoint recovery.
- [x] Configure signing for local builds and verify signed dev shells over SSH in VMs.
- [x] Verify signed closures end to end on real workers with signing and trust configured through `nix.settings`.
  A package built and signed on one host ran on three workers.
- [x] Restore a DMTCP job across two compute builds with compatible glibc. See tests/recovery.py. Arbitrary glibc upgrades remain unsupported.
- [ ] Exercise a real project with unpublished changes end to end.

## 3. Job management · high

```sh
compute wait 42
compute logs -f 42
compute inspect 42
compute retry 42
compute checkpoint 42
compute pause 42
compute resume 42
compute priority 42 high
compute clean --older-than 30d
```

- [x] Wait for completion and propagate the exit status.
- [x] Stream logs live and expose JSON output for scripting.
- [x] Inspect runtime, CPU time, memory, peak memory, checkpoint age and size, restore count and transfer sizes.
- [x] Report the memory a job holds apart from its page cache, for choosing
  `--memory`. The peak that inspect showed was the kernel's, which counts
  the cache: jobs that wrote large files all peaked at exactly their limit.
  The choice of jobs to evict under memory pressure counted the cache too,
  though the host already counts that memory as available.
- [x] Support job names, descriptions and time limits.
- [x] Pause and resume individual jobs alongside queue-wide controls.
- [x] Trigger a manual checkpoint.
- [x] Retry explicitly and automatically with a configurable limit.
- [x] Reorder the queue and set priorities.
- [x] Clean completed jobs and apply retention policies.
- [x] Remove individual finished jobs with `compute clean ID` and clean up
  after a successful transfer with `compute fetch --clean ID DIR`.
- [x] Run all submitted jobs through the sandboxed worker queue.
- [x] Keep a CRIU worker's capabilities in compute-keeper, a small helper
  that starts the drain without them, and in a warden it starts inside
  each CRIU job's sandbox to start, dump and restore the job, so that a bug
  in the drain or a supervisor cannot reach them.
- [x] Confine CRIU supervisors again, in a Landlock domain of their own.
  Their wardens signal the job and run the CUDA helper, since on real hardware
  the driver refused a helper in a sibling domain.
- [x] Report job-limit and host OOM kills separately and wait for killed
  processes to exit before reusing the slot.
- [x] Report structured fields in `inspect --json`: state, exit code or
  signal, the memory limit or host for an out-of-memory kill, whether and
  where the job started, and its submission, start and finish times.
  Distinguish a failed job from one compute could not start.
- [x] Print the final record with `wait --json`, so drivers keep peak
  memory, runtime, CPU time and host after cleaning a job.
- [x] Requeue a job that fails before it starts without using a retry.
  Hand it back to the scheduler after repeated failures, and finally
  report `failed to start` with exit code 125.
- [x] Wait for several jobs over one connection with `compute wait ID...`,
  or for the first of them with `--any`.
- [x] Show one line of job-reported progress, written to
  `$COMPUTE_PROGRESS`, in `compute status`.
- [x] Give each job a writable home inside its job directory.

```text
Job             simulation-42
Worker          desktop
Status          running
Runtime         7h 32m
CPU time        51h 16m
Memory          8.4 GiB
Peak memory     11.2 GiB
Checkpoint      CRIU
Last saved      12 minutes ago
Image size      9.1 GiB
Restores        2
Input size      340 MiB
Output size     1.8 GiB
```

## 4. Arrays and dependencies · implemented

```sh
compute submit --array 1-100 -- ./simulation
compute submit --name generate -- ./generate-data
compute submit --name process --after generate --array 1-50 -- ./process
compute submit --after-all process -- ./aggregate
```

- [x] Pass each array element its own `COMPUTE_ARRAY_INDEX`.
- [x] Distribute independent elements as workers become available.
- [x] Implement named dependencies and joins across arrays.
- [x] Specify failure, retry, cancellation and input handoff semantics.

See [docs/jobs.md](docs/jobs.md#dependencies) for success-only joins, per-element IDs and explicit data
handoff. tests/control.rs exercises submission recovery, worker execution,
cleanup, retries and failure propagation. nix/ssh-test.nix follows a named
dependency through an array and a join over SSH. The named three-element
SSH scenario passed. A local stress check resolved four concurrent arrays
of 100 elements each into one 400-job join.

## 5. Single central scheduling and offline workers · high

```mermaid
flowchart TD
    A[Laptop] --> M[Persistent queue on the server]
    B[Desktop] --> M
    M --> S{Eligible worker}
    S --> C[Server]
    S --> D[Desktop]
    S --> E[VPS]
    M -. Wake-on-LAN .-> D
    D -. Results .-> M
    C -. Results .-> M
```

- [x] Accept work while every eligible worker is offline.
- [x] Dispatch when the requested machine becomes available, even if the submitting laptop has gone to sleep.
- [x] Wake eligible workers on demand and redistribute pending jobs.
- [x] Detect vanished workers and avoid duplicate execution.
- [x] Collect results centrally and route live management through the scheduler.

```sh
compute submit --gpu --wake --input . -- python train.py
compute submit --host desktop --input . -- ./simulation
```

The scheduler uses a timer and a durable assignment per job.
Reconsider pending placements until dispatch. Keep uncertain assignments
on the original worker for reconciliation. The SSH VM tests both paths.

- [x] Target `pause`, `resume` and `mode` with `--host WORKER`.
- [x] Use `compute drain WORKER` to finish started work and return unstarted
  jobs. Clear an assignment only after the worker confirms withdrawal.
  Show `draining` in `compute nodes`. A finished drain becomes a manual
  pause, which resume ends.
- [x] Say why a worker or job is paused in `compute status` and
  `compute nodes`: manually, for GPU jobs only, or by the monitor.
- [x] Drop the scheduler's copy of a job's input once the worker reports
  that it started. A handback needs the copy until then. This is opt-in
  with `--release-input`, since manual retry and forks (storage steps 6
  and 8) otherwise need the worker that ran the job.
- [x] Avoid the second transfer when a job runs on the submitting host.
  Only the scheduler reaches workers, so its input crossed the network
  twice. The client now offers its input to the local worker as well, and
  the scheduler sends only what differs from its own copy. The SSH VM
  counts the bytes a worker receives and changes an offered file.
- [x] Leave out unchanged inputs when results return. Collection sent back
  the whole working tree. The scheduler now links the files whose
  checksums match its own copy of the inputs, also for a running job's
  snapshot. The SSH VM counts the bytes the scheduler receives, and
  changes an input without changing its size or time. A job submitted with
  `--release-input` still returns everything. On native Btrfs the inputs are a
  subvolume, which links cannot leave, so the scheduler links from a reflinked
  copy instead.
- [x] Budget only what collection will receive. The worker leaves out files
  whose change time is before the job arrived. It still counts an input
  that the job only renamed or linked, and those that restoring the tree
  copied where the queue lacks native Btrfs snapshots.
- [x] Leave the inputs that the client already has out of a fetch too.
  `compute fetch --input DIR` names them, since compute does not record
  where a submission came from. The SSH VM counts the bytes received.
- [x] Retry from the worker's pristine copy of the inputs when the scheduler
  has dropped its own. A worker with native workspaces keeps that copy, which
  shares its blocks with the job's files, until a day after collection. The
  SSH VM retries and forks a job submitted with `--release-input`.
- [ ] Decide whether the scheduler should drop its copy of the inputs by
  default. A retry would then need the worker that ran the job, awake and
  not short of space, and results would need another way to leave out
  unchanged inputs. The scheduler would save the space of one copy for each
  job until it is cleaned.
- [x] Fetch a result from the local worker when the job ran on the
  fetching host. The worker passes the client its files, and the scheduler
  sends only what differs from its own copy. The SSH VM counts the bytes the
  client receives, and changes and removes files in the worker's copy.
- [x] Test a lost withdrawal response and an interrupted delivery, as
  after a scheduler or worker restart mid-handoff. A worker now discards a
  delivery that never reached its queue when its staged input or a partial
  copy proves it came, so the scheduler can place the job again.
- [x] Cover pinned, paused, retrying and checkpointed jobs across the same
  interruptions. The SSH VM test loses a pinned job's withdrawal answer
  during a drain, drains workers holding a paused job and a checkpointed
  job that has run, and holds a job between retries while another worker
  is free. Each runs once on its own worker. A job between retries had
  reported itself queued, so the scheduler asked for a withdrawal the
  worker refused on every pass. It now reports retrying.
- [x] Exercise maintenance on a real worker. One drained, checkpointed its
  DMTCP job when it rebooted into a new build and resumed the job after
  boot, writing every step once. The first run showed that a restored job
  sat in a sleep it had begun before the reboot, since its image kept an
  absolute monotonic deadline and the clock restarts at boot. Restored
  jobs now continue their clocks.
- [x] Integrate scheduled updates with draining, checkpointing at the
  shutdown deadline and resuming after boot. Preserve manual pauses and
  report jobs that cannot survive reboot. `worker.rebootForUpdates` does it
  after `system.autoUpgrade` or any tool that starts
  `compute-reboot.service`. The `update` VM test covers DMTCP jobs and a
  stand-in for the upgrade. No real worker has rebooted this way yet, and
  neither a CRIU nor a GPU job has been through it.

## 6. Power-aware computing · high

- [x] Restrict laptop work to AC power or suspend below a battery threshold,
  with `worker.automatic.minBatteryPercent`. The `limits` VM test simulates
  the kernel's power supplies. No real laptop has run it yet.
- [x] Monitor CPU and GPU temperature and pause at configured thresholds.
- [x] Add hardware CPU power limits with `worker.automatic.maxCpuWatts`, beside
  the quiet profile, which limits CPU time. They hold only while jobs use the
  CPU and nothing else needs it. The `limits` VM test simulates the kernel's
  powercap files.
- [ ] Try the CPU power limit on a real Intel CPU: whether the firmware leaves
  it open, whether the CPU stays below it under full load, how the kernel
  rounds it, whether the machine's own limits are back after a sleep that began
  under it, how much power and time a job then takes, and whether other work
  near `busy` crosses it only because of the limit. A package whose limits are
  off is left alone. Linux offers no such limit for AMD CPUs through powercap,
  so look for another interface there.
- [x] Send a Wake-on-LAN packet through a configured relay.
- [x] Integrate automatic wake with submission.
- [x] Verify a real wake cycle. Jobs submitted with `--wake` woke a desktop
  from sleep and from hibernation. From sleep its queue started 4 seconds
  after resume. With an encrypted disk, hibernation resumes only after
  someone enters the passphrase.
- [x] Track who woke a machine. Only return it to sleep after remote work
  if compute woke it and nobody has started using it. See
  `worker.returnToSleep`, which repeats the operation the machine left
  with and waits longer before deeper states.
- [ ] Verify a real return to sleep on a desktop whose idle daemon sets
  logind's hints. `journalctl -u compute-return` says why it waits. Check
  whether the daemon reports activity merely because the machine woke. At
  a lock screen that only restarts the cooldown, but in an unlocked
  session it counts as use and keeps the machine up.
- [x] Offer idle-only execution based on the local seat's logind idle hint.
- [x] Add overnight scheduling windows. `worker.automatic.hours` limits a
  worker to times of the week by its own clock. Outside them it pauses its
  jobs, and the scheduler does not wake it. The `limits` VM test runs jobs
  across both ends of a window.
- [x] Wake a sleeping worker for the unfinished jobs it holds once its hours
  start, if they have `--wake`. A worker that went to sleep with jobs for any
  other reason stays asleep, since that may have been someone's choice, and
  `compute wake` still wakes it.

## 7. Checkpointing and recovery · medium–high

- [x] Preflight an early checkpoint and restore before committing days of work.
  Ten minutes into a checkpointed job, or after `--preflight DURATION`, the
  drain takes a checkpoint, stops the job and restores it through the usual
  path. A job that fails within ten seconds of that restore, plus the time
  to read its image, fails with a preflight result. Any restore it survives
  counts. The VM tests cover a passing and a failing DMTCP job and a
  passing CRIU job.
- [x] Check executable compatibility beyond the CPU/GPU choice in
  `--checkpoint auto`. DMTCP preloads a library, which keeps a program with an
  older glibc from starting, and which a static one ignores, so that it runs
  on unsaved. The worker now examines the program first. It uses CRIU where
  it offers that. Otherwise it runs the first kind without checkpoints, and
  leaves the second to DMTCP, since it may launch another program. The VM
  tests cover both on workers with and without CRIU.
- [x] Offer `--require-checkpoint` for jobs that must not run unsaved. One
  that DMTCP cannot save goes to another worker or fails to start, and one
  whose first checkpoint fails three times ends. The VM test covers both.
- [x] Retain multiple generations and fall back on corruption. Both
  engines keep the checkpoint before the newest, which placement budgets
  for. A restore falls back to it, with its paired files, when the newest
  images fail their check. Unit tests cover both engines and paired slots,
  and the VM tests damage a paused job's image.
- [x] Let users select an older generation to restore from.
  `compute restore ID` lists the checkpoints kept, and with a number goes
  back to one. Newer ones stay until the job's next checkpoint, so that the
  user can return to them and a choice that cannot be restored falls back
  to them. The worker checks a choice before it stops the job.
  Unit tests cover both engines, the VM tests go back with a running DMTCP
  and a CRIU job, and `tests/recovery.py` with a job without paired
  files.
- [x] Fall back when an intact image fails to restore, not only when its
  check fails. DMTCP's hook reports each restored process before its
  threads run, and CRIU's exit status covers the whole job, so a job that
  ran again takes the blame for its own failure. A job that crashes as
  soon as it runs again does not fall back.
- [x] Notice a restore that hangs. DMTCP 4.1.1's `mtcp_restart` spins
  forever on an image that was cut short before compression, which gzip's
  check cannot see. The restore test then recorded that the job survived,
  since it only checked that the process lived. It now waits until every
  process has reported, and the supervisor ends a restore that reads
  nothing for five minutes and falls back. `tests/recovery.py` and
  `nix/vm-test.nix` cut an image short.
- [x] Notice a restore that hangs elsewhere: in DMTCP once every image is
  loaded, such as while its processes reconnect, and under CRIU. Neither
  has been seen outside a test. The same five minutes apply, and a CRIU
  job's restore test now waits for CRIU too. `tests/recovery.py` and
  `nix/criu-test.nix` put FIFOs where a restore opens a file.
- [x] Verify integrity and record kernel, driver and environment compatibility.
  gzip's checksum covers DMTCP's images, and CRIU's images carry BLAKE2
  checksums written with them. Each checkpoint records the kernel, NVIDIA
  driver, CPU features and compute build, whose store path also names its
  DMTCP and CRIU. A restore notes what changed in the job log. The VM tests
  check a changed kernel.
- [x] Adapt intervals to cost and potential lost work. Each checkpoint
  records how long the job stood still for it. Without `--interval`, the next
  one follows after the interval that loses the least time overall, if a
  worker loses unsaved work once in two weeks, within 15 minutes and four
  hours. Unit tests cover the choice, and `tests/recovery.py` and the CRIU VM
  test the record. The two weeks are a guess.
- [x] Explore incremental images and CRIU compression (§8.1 phase 6).
  igzip writes DMTCP's images 4 to 19 times as fast as gzip and as small, so
  compute uses it. CRIU's LZ4 saves up to three quarters of an image but
  freezes the job up to four times as long, and incremental images save
  nearly everything or nothing, depending on the job, and need every image
  before them. Neither is worth it yet. [experiments/images](experiments/images/README.md)
  has the numbers and when to look again.
- [x] Pair DMTCP images with optional working-tree reflinks.
- [x] Continue a restored DMTCP job's monotonic and boot clocks from its
  last image in user and time namespaces.
- [x] Do the same for CRIU jobs. On 2026-12-23 a CRIU VM test job saved
  at an uptime of 84 seconds and restored after a crash at 6 seconds sat
  in its 0.1-second sleep for about 78 seconds, until the host's uptime
  caught up. Unprivileged CRIU skips the time namespace it would otherwise
  restore into. The warden now records the job's clocks before each dump,
  and compute-keeper, which alone holds CAP_SYS_ADMIN and CAP_SYS_TIME,
  starts a restore's warden in a time namespace that continues them, so
  that CRIU, later dumps and the job share it.
- [x] Detect a DMTCP checkpoint with more than one process, refuse checkpoint
  requests without waiting and explain the failure in the job log.
- [x] Restore multi-process DMTCP jobs. The hook puts each checkpoint's
  images in a generation directory, so a set holds exactly the processes
  alive at that checkpoint. compute restores and pairs the newest whole
  set and retires older ones. The coordinator lets the other processes
  continue without one that died writing its image, so compute then ends
  the job, which resumes from its last whole set. `tests/recovery.py`
  interrupts a shell with a Python child and loses only the child's image,
  and `nix/vm-test.nix` takes a two-process job through crashes, a failed
  dump and reboots. Jobs started under an older hook still restore only
  with one process.
- [ ] Capture a DMTCP hang seen once on a real worker if it recurs.
  A shell loop's forked child stalled as a periodic checkpoint began, and
  the job stopped without failing. Fifteen fast-forking trials with
  one-second checkpoints and six that cycled pause and resume all
  completed, and the journal kept no job log. Save the job log, `ps` and
  the coordinator's state next time. Multi-process jobs now keep their
  periodic checkpoints, so watch for it. The drain had also kept each
  dump's exited compressor as a zombie until the job ended, and now
  collects them.
  DMTCP 4.1.1 acknowledges `dmtcp_command --interval` but keeps the old
  interval.
- [x] Pair CRIU images with the working tree, captured after each dump
  before tasks resume.
- [x] Keep a parked job suspended when VRAM is insufficient. Show the
  reason in `compute status`, retry transient allocation failures with
  backoff and surface permanent restore errors. Test cancellation while
  waiting and successful restoration when memory becomes available.
- [ ] Verify real CUDA recovery across a guest or host reboot.
- [x] Investigate `compute migrate 42 server`. A copied DMTCP job goes on if
  the target has the same kernel, compute build, queue path and store paths,
  and a CPU with every feature of the first. CRIU jobs also need free PIDs, the same
  user number and, with CUDA, the same GPU.
  [experiments/migrate](experiments/migrate/README.md) has the design.
- [ ] Try a move by hand between two workers with different CPUs, then build
  `compute migrate` for DMTCP jobs if programs survive it.

## 8. Automatic resource management · critical safeguards first

- [x] Run jobs in `compute.slice` at idle CPU and I/O priority. Discover
  other top-level cgroups dynamically, including system services and VMs.
  Track aggregate external CPU use and the highest external pressure.
- [x] With automatic management enabled, use 80% / 90% soft and hard RAM
  limits and favour compute as the OOM victim. Reserve 10% of RAM
  (512 MiB–8 GiB) and monitored VRAM (512 MiB–2 GiB) by default.
- [x] Deduct only the unused part of running jobs’ RAM reservations.
- [x] Checkpoint and stop eligible jobs on memory pressure. Suspending a
  job in place after a failed or unsupported checkpoint still holds RAM.
- [x] Average external GPU compute and video activity over five samples.
  Track the parked job’s footprint when deciding whether it can resume.

- [x] Sample Linux pressure metrics and respond to configured foreground process names.
- [x] Release supported CUDA contexts into host memory on a GPU pause.
- [x] Introduce graduated responses and performance profiles.
- [x] Monitor free VRAM, GPU load, power, temperatures, external GPU processes and encoder/decoder activity.

| Foreground activity | Intended response |
|---|---|
| Machine unused | All spare resources |
| Browsing | Idle scheduling |
| Compilation | Reduce CPU allocation |
| Heavy compilation | Suspend CPU jobs if needed |
| Gaming | Release VRAM and reduce CPU use |
| Memory pressure | Checkpoint and evict only enough jobs |
| Critical temperature | Suspend work |

Implemented `compute mode` choices are `unlimited`, `background`, `quiet`, `idle-only` and `disabled`.

### 8.1. Disk space · critical

Phases 1–5 are implemented. [Phase 6](experiments/images/README.md) has been
investigated. See [Disk space](docs/resources.md#disk-space) for the CLI,
defaults and Btrfs prerequisites. Keep the reflink path available when
upgrading old queues. Phase 7 has been explored and left out, as the notes
below the table explain.

| Phase | Deliverable | Verification |
|---|---|---|
| 1 | Monitor usable bytes on the actual queue and scheduler filesystems | Report headroom after reserve in `compute nodes` |
| 2 | Admit `--disk` requests, budget transfers and checkpoints, pause writers under pressure | Test low space at each boundary and resume after recovery |
| 3 | Reclaim disposable data automatically | Protect uploads in progress, active jobs, last good pairs and uncollected results |
| 4 | Native Btrfs work subvolumes, read-only paired snapshots and writable rollback | Test reboot, rotation and deletion in an isolated guest |
| 5 | Optional kernel-enforced Btrfs quota | Bound storage without enabling quotas on an existing host filesystem automatically |
| 6 | Investigate incremental process images and compression | Measure physical bytes, dump latency and full restore integrity across generations |
| 7 | Explore incremental Btrfs send/receive for inputs, results and checkpoint replication | Validate the shared parent, isolate receive privileges, retain rsync fallback and test interrupted transfers |

File snapshots share unchanged extents. Independently written process images
still need a separate budget. Keep the last published pair until its
replacement is durable. Treat scheduler and worker storage independently,
including when both roles share a filesystem.

Incremental Btrfs send and receive would save little for what it needs, so
rsync stays the only way to copy trees between hosts. For a tree of 800 MiB in
which 8 of 800 files had changed by a byte, the stream took 34 KB and 20 ms on
one machine. rsync, comparing checksums with a copy that the receiver has,
exchanged 114 KB in 1.2 seconds.

- Sending needs CAP_SYS_ADMIN, and so does finding the parent of an
  incremental stream on the receiving host. The scheduler and every worker
  would need a helper with that capability, which is close to root, to read
  streams from the network. Without it, a user can only receive a full
  stream, and only of files that it owns.
- Both hosts need Btrfs and the same parent, which one must have received
  from the other as a stream. Workers now copy inputs into each job's tree
  from an upload instead.
- An interrupted transfer leaves a writable, partial subvolume and starts
  over.
- Process images are written anew for each checkpoint, so an increment holds
  all of them.

- [x] Measure usable space after the reserve on queue, staging, collection,
  fetch and store destinations. Report worker headroom and check requests
  at placement and launch. See `src/storage.rs` and `src/select.rs`.
- [x] Estimate scratch growth and three memory images from the job request:
  the two checkpoints kept and the one being written.
  Check prior image sizes before managed dumps, suspend writers under
  pressure and abort a receiving rsync if the destination crosses its margin.
- [x] Reclaim stale uploads with receiver locks and discard redundant copies
  only after collection. See `src/reclaim.rs` and `tests/control.rs`.
- [x] Rotate native DMTCP snapshots and restore writable trees. The Btrfs
  VM exercises failed publication, power loss, reboot and cleanup.
- [x] Verify an existing parent qgroup, apply an aggregate limit and include
  newly created work trees and snapshots. Test refusal at admission and a
  real kernel quota error in `nix/vm-test.nix`.
- [x] Support separate margins per mount. `storage.reserveMiBAt` sets them by
  directory, since a mount can appear elsewhere in a service's own root.
- [x] Track simultaneous transfers across roles on a shared filesystem. Each
  claims what it still needs, and other transfers and new jobs leave that
  alone. See `src/room.rs`. The SSH VM holds an upload halfway.
- [x] Estimate only missing Nix paths instead of the full closure. The
  receiving host says how much of a closure its store lacks.
- [x] Expect the disk space of a job without `--disk` from earlier runs of its
  command. What a run took includes the extents that its last checkpoints
  keep of files it has rewritten. See `src/footprint.rs`. The Btrfs VM
  rewrites a file after a checkpoint.
- [x] Count a job's checkpoints as they are saved. The first left space for
  only one of the two still to come. Images still count as large as the
  memory that a job requests or its command has used. That is too much for
  one that compresses well, but a guess from earlier images that proves too
  small would cost a checkpoint.
- [x] Consider per-job quotas alongside the worker cap. Only root can create
  or limit a Btrfs quota group, so each job would need a privileged helper to
  group its working tree and snapshots. A job at its limit would also fail
  where it now finds space that others leave. `--disk` stays a request, and
  the worker cap keeps jobs from filling the disk for other programs.
- [x] Inject exhaustion mid-dump. DMTCP ended the job, which compute then
  recorded as failed, and the drain exited on the quota error. The job now
  resumes from the surviving pair once there is room, as `nix/vm-test.nix`
  and `tests/recovery.py` check.
- [x] Inject exhaustion during collection. The SSH VM test fills the
  scheduler's disk before and then during a copy. Collection resumes once
  there is room, without rerunning the job.
- [x] Reclaim abandoned partial checkpoint generations after a crash. A
  restore removes newer and partial DMTCP generations first, and CRIU's
  supervisor removes them when it starts and after each dump. A job that
  never resumes keeps its partial images until it is cleaned.
- [x] Send only what changed when a new submission's inputs resemble those of
  an earlier one. The scheduler finds the last job whose inputs came from the
  same directory of the same host, and rsync compares checksums with them.
  Unchanged files are links to the earlier copy. A worker that still keeps the
  earlier inputs receives only the difference too. See `src/offer.rs`. The SSH
  VM submits a directory again after a change.

### 8.2. Host RAM for GPU parking and checkpoints · critical

- [x] Budget host memory for CUDA state alongside ordinary RAM requests.
  Workers measure each GPU job's VRAM and keep that much, or `--vram`,
  out of admission, and raise the job's memory limit to match.
- [x] Account for concurrent CPU and GPU jobs without charging already
  parked allocations twice. Recheck headroom before a dump or release.
- [x] Keep a job's state on the device when parking cannot fit, stop its
  CPU threads and report that it still holds VRAM. Retry while paused.
  The GPU VM test covers CRIU and plain jobs with a simulated footprint.
- [x] Report a process that `compute-cuda` leaves parked. If it cannot
  suspend one of a job's processes, it resumes the others, and names those
  that fail to resume, such as when their VRAM was taken meanwhile. They
  return like any other parked state.
- [x] Tell a device with less free VRAM than the reserve from one that says
  nothing. Parked state waits for room on the first.
- [x] Count what a job still holds on the device when its state waits to
  return, as when the driver restores a part and cannot park that again.
- [x] Go on after a stop that took too long. A CRIU job's supervisor completes
  the dump even after whoever asked gave up, and so ends the job. The drain
  then starts it again from that checkpoint.
- [ ] Measure CRIU's and the driver's temporary allocations during a dump
  on real hardware, and test a foreground allocation arriving mid-dump.
- [x] Free VRAM for the foreground when parking cannot fit. A CRIU job whose
  last image is less than `maxLossMinutes` old is killed and restored later.
  A job without one keeps its VRAM, and so does one that might not return.
- [ ] Do the same while host memory is below its reserve as well. The monitor
  then pauses all jobs, and one that cannot be saved keeps its VRAM.

### 8.3. Selective memory reclamation · very high

- [x] Stop new admissions first. Estimate the shortfall and checkpoint
  only enough jobs to cover it, by priority, checkpoint support and size.
- [x] Leave reclaimable page cache out of a job's size when choosing.
- [x] Also weigh age, checkpoint cost and available storage when choosing.
  The size of the next image stands for the cost, going by the last one and
  what the job has grown to since. Jobs whose image the disk could not take,
  or whose VRAM host memory could not, no longer count as freeing anything.
- [x] Confirm memory was released before choosing more jobs, and respect
  manual holds. Admissions resume only after the cooldown.
- [x] Suspend jobs that cannot checkpoint only when checkpoints cannot
  cover the shortfall. A failed dump suspends the job and counts nothing.
- [x] Test a failed dump and an OOM kill followed by successful work in
  the same slot. The CRIU VM test does so for both engines, and the VM test
  kills a DMTCP job for memory during a dump, after which it goes on from its
  last checkpoint. Its record then no longer says that it ran out of memory.
- [x] If the worker chooses a job that is already suspended because it
  outgrew its size and could not be saved, stop counting its memory as about
  to be freed.

### 8.4. CPU responsiveness

- [ ] Compare the fixed background quotas (100%, 50%, 25% while parking)
  and pause behaviour with gradual adjustments. Yield quickly under load,
  recover slowly and avoid repeated checkpoints for brief spikes.
- [x] Test competing desktop and system service loads, new cgroups appearing
  at runtime and simultaneous CPU, I/O and memory pressure. The pressure VM
  test runs a job with checkpoints and one without beside them.

### 8.5. GPU coexistence

- [x] Distinguish baseline activity, brief spikes and sustained external
  demand. React to sudden VRAM loss before the next averaged decision. A
  single high sample no longer parks a job on top of a busy desktop. While a
  job runs, `nvidia-smi --loop-ms` reports the free VRAM four times a second.
  Only a test double for it has run so far. If a real one held its readings
  back, the samples would decide alone, as before.
- [x] Handle missing or misleading per-process readings. Test a decoder
  busy at the device level while individual process counters report zero.
  Avoid pausing a job solely because of its own utilization. Video that no
  process claims parks a job that cannot use the decoder itself. A single
  failed reading parks nothing. On one desktop,
  104 of 138 external-GPU parks in one day logged a device utilization
  below the summed SM of desktop processes, for example 2% against 46%.
  The external estimate is now capped at the device's utilization. Such
  parks took 7% of that day, and between 0.2% and 2.1% of each of the five
  days after the cap was in use.
- [x] Explain in its log why a job stays parked that takes so much VRAM by
  itself that less than the reserve is left, as TensorFlow does by default.
- [ ] Validate CUDA parking and video workloads separately. Measure
  service latency before adding optional health signals or coordinating
  with a model server's loading. Start with a model that stays resident.

### 8.6. Verification

- [x] Cover system-service CPU throttling, simulated GPU contention,
  parking, resume and guest reboot in VM tests. Cover reservation accounting
  and short GPU spikes in unit tests. Exercise cleanup, OOM reporting and
  draining in the SSH VM suite.
- [x] Demonstrate real CUDA parking and same-boot checkpoint recovery in a
  transient unit. See [experiments/cuda](experiments/cuda/README.md).
- [x] Run DMTCP and CRIU jobs through a checkpoint, pause and restore with
  the deployed services. Each produced its output exactly once.
- [ ] Compare idle and loaded runs on a desktop. Record compilation time,
  desktop or game responsiveness, time to release VRAM and resume latency.
  Over 22 hours on one desktop the monitor let jobs run 71% of the time,
  parked for external GPU use 11%, held for I/O pressure 10%, throttled
  7% and held for CPU pressure 2%. A park also limits CPU jobs to 25% and
  starts no further CPU jobs.
- [ ] On a server that also runs cameras and a model server, compare
  dropped frames, decoder load and response latency with and without CPU
  and GPU jobs. Record peak RAM, VRAM, disk usage and failed allocations.
- [ ] Repeat the CUDA experiment's compute arm and `pause --gpu` with the
  deployed worker, now that compute-keeper's warden runs the CUDA helper
  and restores into a time namespace. Both pass in a transient unit.
- [ ] Run the actual worker service with its device restrictions through
  a real GPU reboot and restore. Check for lost or repeated output.
  Keep these results separate from simulated-driver VM coverage.

## 9. Notifications and desktop integration · medium

compute's own part stays general. It reports what happened and prints
figures, and leaves showing them to standard desktop interfaces rather than
to one bar or notification daemon.

- [x] Record finished jobs and arrays, and workers lost or back, as events
  on the scheduler. `compute events --exec` runs any command for each on a
  client, and catches up on those from while the client was away.
- [x] Let `submit --notify` mark the jobs that someone wants to hear about,
  so that a queue of small jobs stays quiet.
- [x] Show marked events as desktop notifications through Home Manager, with
  any daemon for the desktop notification specification.
- [x] Record checkpoint errors as events: checkpoints that could not be
  saved, and restores that fell back to an older one. The worker adds the
  last error to its answer to a poll. Errors that follow each other make one
  event, and an array asks for another notification once many more of its
  elements fail. The SSH VM makes a job's checkpoints fail repeatedly, and
  the CRIU VM fails one at a planned stop.
- [x] Add runtime and power statistics. `compute stats` adds up the running
  time, CPU time and energy of finished jobs from their events. Workers
  measure a job's energy from the processors' counters and `nvidia-smi`. The
  VM tests simulate both, so compare them with a real host's once.
- [x] Print counts such as “3 running · 2 queued” in a form that any status
  bar or widget can read. `compute counts` prints them as text or JSON, once
  or again with each change. The key for events can read them too. The SSH
  VM follows a job from the queue to its end.
- [x] Add an optional `compute top` TUI with interactive job controls, resource graphs, checkpoint status and live logs across hosts.
  The SSH VM drives it in tmux: it follows a job's log, pauses and resumes
  the job, and checks that nothing goes on asking the workers afterwards.

## 10. Workload-specific conveniences · lower priority

Keep special cases in small extensions where possible.

- [x] FFmpeg segmentation, recovery from the last complete segment,
  distributed encoding when appropriate, concatenation and validation.
  `ffmpeg-segments` is a script and a package of its own, which compute's
  own code knows nothing about. The elements of an array can each encode a
  share, but someone has to bring the segments together, since jobs do not
  receive each other's results.
- [ ] Resume training from the checkpoints that a model's own trainer writes.
  They are far smaller than an image of the process and its VRAM, and do not
  depend on the driver's version. GPU memory admission already works for
  training jobs with `--vram`. Without it, the VRAM that earlier runs used only
  keeps host memory free for parking. What is missing is general, for any
  program that saves its own progress: an option `--rerun` for jobs that
  compute itself does not checkpoint, as with `--no-checkpoint`. After an
  interruption, the worker runs the command again in the same working tree
  instead of ending the job as `interrupted`. It is the user's word that the
  program goes on from its own files, and an exception to the rule that such
  jobs never replay. Give up after three interruptions in a row that no one
  planned and that each came within an hour of the start, so that a job
  which brings its worker down stops doing so. Send such jobs only to
  workers that know the option.
  Leave out helpers for particular trainers. A script finds its own newest
  checkpoint in a few lines and reports its step through `COMPUTE_PROGRESS`,
  while what makes one complete differs between trainers.
- [x] Generate 300 independent jobs with `compute sweep --param n=1,2,3 --param seed=1-100 -- ./simulation`.
  The scheduler expands it like an array, so older workers run its jobs
  too, and each job's description lists its parameters.

## Automatic worker storage and workspace isolation

Track each step here alongside its implementation and regression coverage.
Keep old queues recoverable and leave quota provisioning explicit.

- [x] 1. Restrict reads across jobs and protect worker state. Test sibling reads, symlinks, configured inputs and checkpoint recovery. Cargo tests cover denied queue reads and symlinks. Checkpoint engines still share their image directory with the payload, but not the job's records.
- [x] 2. Probe native Btrfs create, snapshot and cleanup as the worker. Fall back to reflinks or checked copies automatically. Keep explicit overrides. Cargo clone test passed. Native VM now exercises automatic selection.
- [x] 3. Allocate native workspaces for every new worker job, including plain and GPU commands. Exercise cleanup. Cargo queue tests passed. Added plain-job inode check to the Btrfs VM.
- [x] 4. Pair CRIU and GPU process images with a consistent work tree, including rollback across reboots. Restore regression passed. The CRIU VM survives a guest crash and planned shutdown, and the GPU VM a guest shutdown, each with every output line exactly once. A physical GPU reboot remains unverified.
- [x] 5. Manage checkpoint space automatically. Protect the last good pair and reclaim obsolete generations. Rotation, interrupted dump cleanup and failed clone regressions pass.
- [x] 6. Preserve pristine inputs and support clean retries without uploading them again. Tested original data after modifying results. Automatic attempts keep their existing work tree.
- [x] 7. Collect running results from a stable read-only snapshot and clean up after failed transfers. `compute fetch --snapshot` copies a running job's tree through a handle that cannot follow a planted symlink. Native workers snapshot atomically, and other workers freeze the job's cgroup while they copy. Failed fetches and local uploads remove partial trees. Cargo tests cover the copy backend and the symlink. The Btrfs VM covers native snapshots and the SSH VM the scheduler path and a frozen copy.
- [x] 8. Fork jobs from shared inputs with independent writable workspaces and scheduler IDs. `compute submit --input-from ID` clones a held, running or finished job's original inputs on the scheduler. The SSH VM covers forks before and after the source's collection.
- [x] 9. Share inputs among jobs on the same worker, so that forks placed together transfer their inputs once. Array elements, forks and retries record their inputs' origin. A worker keeps the first copy it receives until an hour after its last use, or until space runs short, and stages later jobs from it. Older workers refuse the request and receive every copy. The SSH VM covers an array, a fork and a removed copy.
- [x] 10. Remove trees relative to directory descriptors. `btrfs::remove`
  checked that a path was not a symlink, then read it by path, so a
  running job that swapped a directory for a link in between could steer
  the removal of its own old checkpoints to other files in its directory.
  It now unlinks each name within its parent's open descriptor, opens only
  directories, without following links, and deletes native subvolumes by
  name within their parent. Cargo tests cover planted links, a FIFO and a
  swapped directory, and the Btrfs VM covers native subvolumes.
