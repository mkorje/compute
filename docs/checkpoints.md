# Checkpoints and recovery

compute saves running jobs to disk so they survive stops, reboots and
power cuts, without changes to the program. Ordinary jobs use
[DMTCP](https://github.com/dmtcp/dmtcp). Jobs submitted with `--criu`,
and GPU jobs, use [CRIU](https://criu.org), which can also save CUDA
state.

## When checkpoints happen

By default, how often a job is checkpointed depends on what that costs. The
job stands still while it is saved, and its image wears the disk, but a
crash or power cut loses all work since. So a small job is saved every 15
minutes, one that takes 5 seconds to save about once an hour, and a large
one every few hours, but at least every four. Until its first checkpoint,
which [tests a restore](#testing-a-restore-early) after ten minutes, compute
assumes an hour. Inspect reports the current choice as
`checkpoint_interval_s`.

`--interval SECONDS` sets a fixed interval instead, `compute checkpoint ID`
asks for a checkpoint now, and `--no-checkpoint` turns them off. A planned
stop or reboot first takes a fresh checkpoint, while power loss recovers the
last saved one. An interruption before the first checkpoint can leave the
job failed. A job without checkpoints is marked `interrupted` rather than
run again, so nothing replays without your say. For a program that saves its
own progress, [`--rerun`](#programs-that-save-their-own-progress) says so.

A job goes on only once all processes of its last attempt have ended, and its
status and log say so while it waits. After a crash of the worker's service,
systemd kills them within two and a half minutes, or twenty minutes on a worker
with `worker.criu.enable`. One that hangs in the kernel, as on a broken disk,
stays until the worker reboots.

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

## Programs that DMTCP cannot save

DMTCP works from a library that it loads into each process, and not every
program takes that:

- One whose glibc is older than the one DMTCP was built with, or that uses
  musl, cannot start with it.
- One that is statically linked, or built for 32 bits, runs on without it,
  and DMTCP cannot save it. If it only launches another program in its own
  place, DMTCP saves that one.

So the worker looks at the program before a job starts, or at the
interpreter if it is a script. If it finds one of these, and
`worker.criu.enable` is set, CRIU saves the job instead. Elsewhere the first
kind runs without checkpoints, as if submitted with `--no-checkpoint`, but
if a crash interrupts it, `--retries` still applies. After ten minutes such
a job has a [checkpoint error](#when-a-checkpoint-fails). The second kind
runs with DMTCP, and the [restore test](#testing-a-restore-early) finds out.
The job's log explains either, and inspect has `checkpoint_reason` for a job
whose engine the worker changed.

The worker looks only at the command itself, not at what else it starts,
such as a static program in a shell script. DMTCP takes no checkpoint until
that has ended. If that takes longer than a minute, the checkpoint fails
with an error that names it. Submit such a job with `--criu`.

A pseudo-terminal that a job opens itself comes back after a restore, but not
what was on its way through it at the checkpoint. If several processes have
opened its controlling end, as after a fork, each gets a terminal of its own.

A file that a job opens without a name, as with `tempfile.TemporaryFile`, also
comes back. If the job names it later with `linkat()` but keeps it open, the
open file and the named one are two files after a restore.

## Jobs that need a checkpoint

```sh
compute submit --require-checkpoint -- ./simulate
```

By default a job runs on if nothing can save it. With
`--require-checkpoint` it does not. If its program cannot start with DMTCP
and the worker offers no CRIU, the job goes to another worker, and after
three of them ends as `failed to start`. With only some workers that offer
CRIU, submit such a job with `--criu`, which goes straight to one of those.

If the job runs, but the checkpoint that [tests a
restore](#testing-a-restore-early) fails, the worker tries twice more within
a few minutes, in case a full disk or the like was to blame, and then ends
the job with `failed (no checkpoint could be saved: ...)`. That is how a
static program ends. Once the job has a checkpoint to go back to, a failure
only causes a [checkpoint error](#when-a-checkpoint-fails). The option works
only on workers that know it, and needs that test, so it cannot go with
`--no-preflight`.

## Programs that save their own progress

```sh
compute submit --rerun --gpu --vram 6G --input . -- python train.py
```

A training script that saves its weights now and then, or any other program
that finds out by itself how far it got, needs no checkpoints from compute.
With `--rerun` the job takes none. If a stop, reboot or crash interrupts it,
its worker runs the same command again in the same working tree, which holds
all that the job wrote until then. The program has to find its last save
there and go on from it. For one that does not, every interruption starts the
work over, on top of whatever files are there.

A save can be cut short too, so write it to another file first and then rename
that into place. With PyTorch, for example:

```python
state = {"step": 0}
if os.path.exists("last.pt"):
    state = torch.load("last.pt", map_location="cpu")
    model.load_state_dict(state["model"])
    optimizer.load_state_dict(state["optimizer"])

for step in range(state["step"], steps):
    train(step)
    if (step + 1) % 1000 == 0:
        state = {"step": step + 1, "model": model.state_dict(),
                 "optimizer": optimizer.state_dict()}
        with open("last.pt.new", "wb") as out:
            torch.save(state, out)
            out.flush()
            os.fsync(out.fileno())
        os.replace("last.pt.new", "last.pt")
```

In a planned stop or a reboot, the program receives SIGTERM and has 75
seconds to save once more, or ten minutes on a worker with
`worker.criu.enable`. That is optional: without it, the work since the last
save is lost. The signal can come twice, so let its handler only set a flag
that the loop looks at. A GPU job whose state is in host memory because of a
pause may not get to save, and then goes on from its last save. A [reboot for
updates](workers.md#rebooting-for-updates) does not wait for a `--rerun` job.

An interruption does not use up one of the job's `--retries`, which are for
a command that fails. A job that brings its worker down must not do so for
ever, so it ends as `interrupted` after three interruptions in a row that
nobody planned and that each came before the command had run for an hour. Those
during a pause do not count. To go on after that, fetch the results and
submit them again with `--input`, since `compute retry` starts from the
original inputs.

Inspect shows as `reruns` how often the command ran again. A pause only
suspends the job in memory, as for any job without checkpoints. The option
works only on workers that know it.

## Testing a restore early

Ten minutes into a checkpointed job, the worker takes a checkpoint, stops
the job and restores it, as a stop or reboot would. A job that fails soon
after this test fails with `failed (restore preflight, ...)` and a note in
its log, rather than at a stop days later. The restore passes once the job
has run again for ten seconds. Any earlier restore that the job survives
counts as the test. `--preflight DURATION` runs the test sooner or later,
and `--no-preflight` skips it. Inspect reports the outcome as `preflight`.

## Keeping older checkpoints

Each checkpoint is written beside the previous one and replaces it only once
it is complete and synced. The worker keeps the newest checkpoint and the one
before. Each also holds what the job had in files that it has deleted but
still has open, and with DMTCP in files that it maps to share its changes,
such as a writable `numpy.memmap`. Before a restore it checks the newest:
gzip's checksum covers DMTCP's compressed images, and CRIU's images carry
BLAKE2 checksums recorded when they were written. If they are damaged, the
job resumes from the checkpoint before, with its files, and the job's log
says so.

DMTCP or CRIU can also fail to restore the newest. The cause may pass, such
as a lack of memory or an NVIDIA driver that is not ready yet after a boot,
so the worker tries the same checkpoint again after 30 seconds. Another
waiting job can start in its place meanwhile. Only if that fails too, for
example because a file that the job had open in `/tmp` is gone, does the job
resume from the one before, which gets two tries as well. The job fails once
none is left. A job that runs again after a restore and then fails has failed
by itself, so it does not go back to an older checkpoint.

A restore can also hang, for example on a DMTCP image that was cut short
before it was compressed. If DMTCP or CRIU makes no progress for five minutes
of running time, compute ends the restore, which counts as a failed try.
Progress means reading an image or, with DMTCP, bringing back another
process. A slow restore, or one on a throttled worker, still reads, so it has
as long as it needs. compute cannot tell this for a DMTCP job submitted
before it counted restored processes, so cancel such a job if its restore
hangs.

Each checkpoint also records the kernel, NVIDIA driver, CPU features and
compute build that wrote it. A restore notes in the job's log whatever
differs, such as a kernel updated since, or CPU features the job may have
used that this CPU lacks. Such a restore may still work, so compute tries
it.

## When a checkpoint fails

A checkpoint that you ask for, or that a pause or restore test needs, fails
once it makes no progress for a minute or two, so a large job can take many
minutes. Progress means that DMTCP writes more of its images, or that the
worker copies more of the job's files. While the disk then takes that copy,
nobody can tell how far it is, so this may take as long as it needs. Only the
end of the job cuts it short, when you cancel it or its time limit runs out.
The checkpoint also fails once it has used up half of the [disk
reserve](resources.md#disk-space). A planned stop or shutdown does not wait
like that: it gives a DMTCP job a minute in all.

A job runs on if a checkpoint cannot be saved, for example because the disk
is too full, but a crash would then cost it more. The worker tries again
after an hour, or after the interval that you set. The job's log says each
time what went wrong, and the scheduler records a `checkpoint-error`
[event](jobs.md#events-and-notifications), which shows a notification for a
job submitted with `--notify`. It also does so when a restore has to fall
back to an older checkpoint, when a planned stop could not save the job, or
once a job that has run before [cannot start
again](jobs.md#time-limits-and-retries) after three attempts.

Errors that follow each other make one event, however often they repeat, and
so do checkpoints that fail only now and then. The job gets another event
for an error after checkpoints have worked for six hours, or once they have
failed for three hours in a row after one that worked. A job that cannot
start again gets an event each time, and another one if its checkpoints then
fail once it runs. A job that ends, for example since none of its checkpoints
can be restored, has the event of a finished job instead.

What fails a checkpoint of one element of an array, such as a full disk,
often fails those of the others. Each element has an event of its own, but
one notification covers all that begin to fail within three hours, and those
that then fail one after another. Another notification follows

- for the first error after the whole array has gone six hours without one,
- or once checkpoints have failed for three hours in at least twice as many
  elements as before. If all had worked again, one element is enough.

It says how many elements fail. If fewer join in, their errors show only in
`compute events`.

The scheduler asks about this whenever it polls a job. A worker from before
these events ignores that and reports nothing more, so upgrade workers to
hear of their jobs' errors.

## Going back to an older checkpoint

```sh
compute restore "$id"      # list the job's checkpoints
compute restore "$id" 4    # go back to checkpoint 4
```

Without a number, this lists the checkpoints that the worker keeps for an
unfinished job, usually the newest and the one before, with their age and
size. `compute inspect ID --json` has the same under `checkpoints`.

With a number, the worker first checks that checkpoint while the job runs
on. It then ends the job and restores it from there, with its paired files,
for example because the job went wrong after it. Everything since then is
lost, except the log and files elsewhere, as with any restore. The worker
takes no fresh checkpoint first, since that would replace the oldest one.
`compute pause` does take one, so go back from a running job without
pausing it, or the oldest checkpoint is gone. If the chosen checkpoint is
damaged, or the job replaces it meanwhile, the job goes on, and its log
says so. If the worker is short of disk space or memory as it goes back, the job
waits and tries again, like any [restore that cannot
begin](jobs.md#time-limits-and-retries). A job that is already paused goes
back once its pause ends.

Checkpoints newer than the chosen one stay until the job takes its next, so
`compute restore` can also return to them. If the chosen one cannot be
restored after all, the job returns to a newer one by itself. A number
always means the same checkpoint, so the job's next one gets a new number.

Running time still counts towards `--time-limit` from where it was. A
finished job cannot go back, since its result is final and other jobs may
have started from it. A worker or scheduler from before `compute restore`
refuses the command and changes nothing. So does a worker that was upgraded
while the job ran, until its queue service restarts.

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
fails, the previous pair remains, and the job has a [checkpoint
error](#when-a-checkpoint-fails).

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

- compute starts a CRIU job in its own session. A process whose parent exits,
  such as a daemon, becomes a child of the job's first process, so that
  checkpoints hold it too. As in a container without an init, the program may
  thus see children that it did not start, and those that it never waits for
  stay as zombies once they exit. If it turns this off, it gets no checkpoints
  while such a process runs, and its log says so.
- CRIU cannot bring back every arrangement of sessions. It always can if each
  process leads its own session or is in that of its parent. It also can for
  any child of the job's first process, such as a daemon, even if the leader
  of its session has exited. Any other process needs the leader of its session
  among its ancestors, and none of them may be a daemon whose session has lost
  its leader. A job gets no checkpoints while it has a process whose session
  CRIU could not restore, and its log names one.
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
