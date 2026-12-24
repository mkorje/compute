# Checkpoints and recovery

compute saves running jobs to disk so they survive stops, reboots and
power cuts, without changes to the program. Ordinary jobs use
[DMTCP](https://github.com/dmtcp/dmtcp). Jobs submitted with `--criu`,
and GPU jobs, use [CRIU](https://criu.org), which can also save CUDA
state.

## When checkpoints happen

A job is checkpointed once an hour by default. `--interval SECONDS`
changes that, `compute checkpoint ID` asks for one now, and
`--no-checkpoint` turns them off. A planned stop or reboot first takes a
fresh checkpoint, while power loss recovers the last saved one. An
interruption before the first checkpoint can leave the job failed. A job
without checkpoints is marked `interrupted` rather than run again, so
nothing replays without your say.

## What a checkpoint holds

A DMTCP checkpoint holds every process of the job, such as the commands a
shell script runs or the workers of Python's `subprocess` and
`multiprocessing`, and a restore brings back exactly those. If a process
dies while writing its image, as on a full disk, compute ends the whole
job, which resumes from its last complete checkpoint.

A restored job's monotonic and boot clocks continue from its last
checkpoint, as if no time had passed. A sleep or timeout that the job was
in resumes where it stopped, even though the host's clocks restart at
boot. The worker restores the job in a time namespace for this. For a
DMTCP job that namespace sits inside a user namespace of the job's own,
so files owned by other users, such as root, appear to belong to
`nobody`. Wall-clock time follows the host.

## Testing a restore early

Ten minutes into a checkpointed job, the worker takes a checkpoint, stops
the job and restores it, as a stop or reboot would. A job that fails soon
after this test fails with `failed (restore preflight, ...)` and a note in
its log, rather than at a stop days later. Any earlier restore that the
job survives counts as the test. `--preflight DURATION` runs the test
sooner or later, and `--no-preflight` skips it. Inspect reports the
outcome as `preflight`.

## Keeping older checkpoints

Each checkpoint is written beside the previous one and replaces it only
once it is complete and synced. The worker keeps the newest checkpoint
and the one before. Before a restore it checks the newest: gzip's
checksum covers DMTCP's compressed images, and CRIU's images carry BLAKE2
checksums recorded when they were written. If they are damaged, the job
resumes from the checkpoint before, with its files, and the job's log
says so.

Each checkpoint also records the kernel, NVIDIA driver, CPU features and
compute build that wrote it. A restore notes in the job's log whatever
differs, such as a kernel updated since, or CPU features the job may have
used that this CPU lacks. Such a restore may still work, so compute tries
it.

## Restoring the working tree

With `worker.snapshotWork`, on by default, each checkpoint is paired with
a copy-on-write snapshot of the job's working directory. The worker
pauses the job, takes its image and a clone of `work`, and publishes the
pair only once both have succeeded. On recovery it restores the paired
files before resuming the process, so the job's files match the moment
of its image. The displaced tree stays in the job's directory, under
`compute/jobs/task/interrupted`, until the next restore. Allow space for
the images and changed file data. This needs Btrfs or another filesystem
with reflinks, and applies to DMTCP and CRIU jobs alike.

Only the job's working directory rolls back. Its log, files elsewhere and
network side effects can still reflect later progress. If a snapshot
fails, the log records it and the previous pair remains.

## GPU jobs and CRIU

DMTCP cannot restore CUDA state, but CRIU can. Both the worker and each
job opt in:

```nix
services.compute.worker = {
  enable = true;
  criu.enable = true;
  gpu.enable = true;
};
```

```sh
compute submit --gpu --interval 1800 -- python3 train.py
compute submit --criu -- ./cpu-program
```

`--gpu` uses CRIU unless the job runs without checkpoints. `--criu` uses
it for a CPU job too. `worker.gpu.enable` opens only the NVIDIA device
nodes, so leave it off on a worker whose GPU serves other things. Jobs
submitted with `--gpu --no-checkpoint` can use the GPU without
`worker.criu.enable`.

Before each dump, compute asks the CUDA driver to move the job's GPU
memory into host memory, then resumes it. The job pauses meanwhile.
Images are uncompressed and include the GPU memory, so they can be large,
and a stop may take up to ten minutes.

`worker.criu.enable` grants capabilities to one small program,
compute-keeper. The [security model](security.md#criu-and-capabilities)
explains how they are confined. CRIU has limits of its own:

- compute starts a CRIU job in its own session. Processes that leave the
  job's process tree are not saved.
- A restore needs the job's original process IDs. compute starts CRIU
  jobs at a random ID in the upper half of `kernel.pid_max`, so a clash
  after a reboot is unlikely. If one happens, the restore fails, and so
  does the job.
- CRIU refuses to restore files whose size changed after the dump, except
  files open for appending. After a crash, a job that holds other files
  open for writing may not resume. Appended output can repeat.
- Established TCP connections and files in the service's private `/tmp`
  do not survive a restore.

## Upgrades

DMTCP and CRIU restore the same programs and libraries they saved.
Packages built from this flake pin them together with Bash, and a job's
Nix environment stays rooted until it finishes. A job's own glibc must
stay compatible with DMTCP's, especially in development shells.
`python3 tests/recovery.py NEW OLD` checks that a job interrupted under
one build of compute restores under another. It checks only that pair.
