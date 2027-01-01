# Running jobs

Every command takes the ID that `compute submit` printed. `compute help
COMMAND` lists each command's options.

## Submitting

```sh
id=$(compute submit --input ./project --interval 300 -- python3 simulate.py)
compute submit --no-checkpoint -- ffmpeg -i /srv/input.mp4 output.mkv
```

Submission returns once the scheduler has stored the job, together with
its inputs and any [Nix environment](nix.md). The client can then
disconnect. If SSH drops before an ID comes back, check `compute status`
before submitting again.

The command and its arguments travel as data, never through a shell on
the scheduler or worker. The program must exist on the worker: on its
system `PATH`, by absolute path, among the inputs or from a
[Nix environment](nix.md). Each job starts in its own working directory,
`/var/lib/compute-queue/ID/work`, which also holds relative outputs.
Standard input is closed, and the log combines standard output and error.
`HOME` is the job's own writable directory, so tools can keep caches and
settings there. It survives restores and automatic retries but is neither
fetched nor rolled back with the working tree.

A job sees a read-only system with no network. Use `--input` for its
files, a [Nix environment](nix.md) for its programs, and
`worker.readablePaths` for data that lives on the worker. The
[security model](security.md#the-job-sandbox) describes the sandbox.

Checkpoints are on by default, more often for a job that is quick to save.
`--interval SECONDS` sets a fixed interval, and `--no-checkpoint` turns them
off. Some programs, such as static ones, [need
CRIU](checkpoints.md#programs-that-dmtcp-cannot-save), which not every
worker offers, and `--require-checkpoint` keeps a job from running unsaved.
A job without checkpoints that is interrupted is marked `interrupted` rather
than run again, unless it was submitted with `--rerun`, for [programs that
save their own progress](checkpoints.md#programs-that-save-their-own-progress).
See [checkpoints and recovery](checkpoints.md).

Resource requests such as `--cpus`, `--memory` and `--gpu` decide where
and beside what a job runs. See [resources and placement](resources.md).

## Inputs and outputs

```sh
id=$(compute submit --input ./project -- python3 simulate.py)
compute wait "$id"
compute fetch "$id" ./results
```

`--input DIR` copies DIR, hidden files and permissions included, into the
job's working directory. Send a directory that holds only what the job
needs. rsync skips links that point outside the tree. The worker queues
the job only once the copy has succeeded.

If you submit the same directory again from the same host, only what has
changed crosses the network, as long as the scheduler has the inputs of an
earlier job from there. Files that are still the same then take no more
space on the scheduler either. The client reads every file to compare
checksums. The scheduler in turn sends a worker only what has changed if the
worker still keeps the earlier inputs, which it does for an hour. If those
were more than twice as large, the worker receives everything. Jobs with
`--release-input` profit from the scheduler's copy of earlier inputs, but not
later jobs from them.

When the job ends, the scheduler collects its working tree. Inputs that
the job left unchanged do not cross the network again: the scheduler
compares checksums and links those files from its own copy. With
`--release-input` it has no copy, so remove large inputs at the end of
such a job.

If the worker cannot read some of the files, such as one that the job left
without read permission, the scheduler tries for two minutes and then keeps
everything else. A job that completed counts as failed, so jobs that depend
on it do not run, and its status and log say what is missing. Those files
stay on the worker until it needs the space or removes the job.

rsync copies directories only about 1000 levels deep and paths of up to about
4000 bytes, so the same happens to anything beyond. What was collected of
such a tree may be too deep to fetch, but the job's log can be read and the
job cleaned.

`compute fetch ID NEW_DIR` copies the collected working tree, inputs
included, into a directory that must not exist yet. It refuses a job that
has not finished. A failed fetch removes its partial copy, so the same
command can run again. `compute fetch --clean` then removes the job, as
`compute clean` does. The files are synced first, so a failed cleanup only
warns.

If the job ran on the host that fetches its result, the files come from
the worker there, and only what differs from the scheduler's copy crosses
the network. This needs a worker whose name on the scheduler is its host
name, and a result of at least 4 MiB.

Elsewhere, `compute fetch --input DIR ID NEW_DIR` avoids receiving inputs
that this host still has. Files whose checksums match those at the same
path in DIR, usually the submitted project, are copied from there. DIR
may have changed since, and is never modified.

`compute fetch --snapshot ID NEW_DIR` copies an unfinished job's tree as
it is now. On a native Btrfs workspace this is an atomic snapshot. Other
storage copies file by file while the job is frozen, so the job pauses
for the copy. A copy that takes ten minutes, a cancellation or a planned
stop thaws it. A worker without a delegated cgroup cannot freeze the job,
and the copy then warns that files written meanwhile may be torn. The
worker opens the tree without following symlinks, so a job cannot
redirect the copy. A later snapshot replaces an earlier one. For a
finished job, `--snapshot` fetches the result.

`--input-from ID` starts a new job from the original inputs of job ID
instead of an upload, whether ID is waiting, running or finished, so many
jobs can share one upload. A worker receives inputs that jobs share only
once, and keeps a copy that jobs cannot see until an hour after the last
job used it, or until it runs short of space.

Submitting from a host that is itself a worker saves a transfer if the job
runs there. While the input uploads, the client also hands it to the local
worker, and the scheduler later sends only what differs from its own copy.
The two copies share their blocks where the filesystem can, as on Btrfs.
The worker declines if it is paused by hand or draining, or if such copies
would fill more than a quarter of its free space, and drops an unused one
after a day. Name workers after their hosts, since a job submitted with
`--host` for another name gets no local copy.

`--release-input` lets the scheduler drop its copy of the inputs once the
worker reports the job running. `compute retry` and `--input-from` then copy
them back from that worker, which must be reachable and still have them. A
worker with [native Btrfs workspaces](resources.md#btrfs-storage) keeps them
until a day after the job's result was collected. That takes no space of its
own until the job changes or removes its inputs. Clean the job to have the
worker drop them within the hour. Another worker keeps them only for an hour
after the last job that shares them was placed there, so a longer job cannot
be retried. Either may drop them sooner when its disk reaches the reserve. Then
submit the inputs again. Such a job's result returns with every input still in
the working tree.

## Following a job

```sh
compute status            # every job, with its description
compute status "$id"      # one job, and why it waits
compute logs -f "$id"
compute inspect "$id" --json
compute wait "$id"
```

`compute status` lists the scheduler's records. For one job it shows the
live state from its worker, or the scheduler's last record if the worker
is unreachable. A waiting job's status says what each eligible worker
still lacks, such as `waiting for auto (server: 3 CPUs free, needs 4;
desktop: unreachable)`.

A job can report progress by writing lines to the file named in
`$COMPUTE_PROGRESS`, for example `echo "37 of 120" > "$COMPUTE_PROGRESS"`.
Status shows the last line, at most 80 characters, after `running:` or
`paused:`. Jobs without checkpoints must write the file in place, since
they cannot replace it.

### Waiting

`compute wait` finishes once the job's result has been collected. One
wait can follow several jobs over a single connection. It prints
`ID RESULT` as each finishes, or with `--json` one inspect record per
line, and returns when all have finished. `--any` returns after the
first, reporting every job finished by then.

The exit status is the first nonzero status among the reported jobs, in
the order given, or 0. A job's status is its command's exit code, or 128
plus the signal that ended it, so 137 for an out-of-memory kill. compute
adds 124 for a time limit, 125 when it could not start the job, 130 for
cancellation and 1 for a worker failure. A driver may stop a wait at any
time and start another, since a finished job is reported again.

### Inspect records

`compute inspect ID` reports the job's working-tree size (inputs
included), checkpoint size and age, restore attempts, running time and
CPU and memory use. Measurements are sampled every second or so, so they
may lag or miss a brief peak. `compute wait --json` prints the same record
when the job ends, so scripts keep it after cleaning. For scripts, the
JSON also has:

| Field | Meaning |
|---|---|
| `state` | `waiting` or `assigned` on the scheduler, then `queued`, `running`, `retrying` between automatic retries, `paused`, `waiting_for_disk` or `cancelling`. Finally `completed`, `failed`, `failed_to_start`, `timed_out`, `interrupted`, `cancelled` or `dependency_failed` |
| `exit_code`, `signal` | The command's exit status and any signal that ended it, or null |
| `oom` | `{"scope":"limit","limit_bytes":N}` or `{"scope":"host"}` after an out-of-memory kill in the job's last attempt, or null. A job that was killed during a checkpoint and went on from the one before has null, and its log names the kill |
| `memory_bytes`, `peak_bytes` | The job's memory now and at its peak, including the page cache of its files, which can fill its limit |
| `held_bytes`, `peak_held_bytes` | The same without page cache, for [choosing `--memory`](resources.md#requests), or null if not measured. The peak leaves out [GPU state in host memory](resources.md#gpus) |
| `peak_vram_bytes` | The most VRAM that a GPU job occupied, for [choosing `--vram`](resources.md#requests), or null if not measured |
| `peak_cpu_percent` | The CPU use of the job's busiest ten seconds, or of a shorter job's whole run, for [choosing `--cpus`](resources.md#requests), or null if not measured. 100 is one CPU |
| `cpu_starved_ms` | How long other work kept the job from CPU time that it wanted, so that `peak_cpu_percent` may be too low, or null |
| `cpu_energy_j`, `gpu_energy_j` | The [energy](workers.md#energy) in joules that the job used on the processors and on the GPU, or null if not measured |
| `expected_cpus`, `expected_bytes`, `expected_vram_bytes` | The size that compute gave a job [without requests](resources.md#jobs-without-requests), or null |
| `disk_bytes` | The [disk space](resources.md#disk-space) that a completed job's files took, without its images and the inputs that it left alone, for choosing `--disk`, or null if not measured |
| `expected_disk_bytes` | What compute expected that to be for a job without `--disk`, or null |
| `started`, `host` | Whether the job ever started, and the worker it was assigned to |
| `submitted_at`, `started_at`, `finished_at` | Unix times in seconds, or null |
| `start_error` | Why compute last failed to start the job, or null |
| `progress` | The last line the job reported, or null |
| `preflight` | Whether a restore from the job's checkpoint has worked: `pending`, `testing`, `passed` or `failed`, why it could not be tested, `off`, or `none` without checkpoints |
| `checkpoint`, `checkpoint_reason` | What saves the job: `dmtcp`, `criu` or `none`, and why the worker chose another than usual, or null. See [programs that DMTCP cannot save](checkpoints.md#programs-that-dmtcp-cannot-save) |
| `reruns` | How often the command of a job with [`--rerun`](checkpoints.md#programs-that-save-their-own-progress) ran again after an interruption, or null for other jobs |
| `checkpoints` | The checkpoints that `compute restore` can go back to, oldest first, each with its `number`, `taken_at`, `bytes`, whether it holds `files`, and whether the job went back past it, as `aside` |
| `waiting` | For a held job, each worker's unmet condition, with `lasting` set for those that will not change by themselves |
| `dependencies`, `array_index`, `array_id` | See [arrays and dependencies](#arrays) |

### Events and notifications

```sh
compute submit --notify --name render --input . -- ./render
compute events --since 2h
compute events --exec ./tell-me
```

The scheduler records an event when a job or array finishes, and when a job
that runs on has a [checkpoint
error](checkpoints.md#when-a-checkpoint-fails). It also records when a
worker that holds unfinished jobs has been out of reach for five minutes,
and when that worker is back. Events last 30 days, even if
their jobs are cleaned. `compute events` lists them, `--follow` goes on
with new ones and `--json` prints one record per line.

`compute events --exec COMMAND` runs COMMAND on the client for each new
event, one at a time, until it is stopped. It notes the last event it
handled under `~/.local/state/compute/events`, so those that happen while
the client is asleep or offline follow once it is back. The first run
starts with events from then on. If COMMAND fails, compute exits, and the
next run repeats that event, so run it as a service that restarts. An event
can also repeat after a crash.

COMMAND gets the event's JSON record on standard input and these variables:

| Variable | Value |
|---|---|
| `COMPUTE_EVENT` | `finished`, `array-finished`, `checkpoint-error`, `worker-lost` or `worker-back` |
| `COMPUTE_EVENT_TITLE`, `COMPUTE_EVENT_TEXT` | A line to show, such as `render failed`, and its details |
| `COMPUTE_EVENT_NOTIFY` | 1 if someone asked to be told with `--notify`, otherwise 0 |
| `COMPUTE_EVENT_TIME`, `COMPUTE_EVENT_CURSOR` | When it was recorded, in Unix seconds, and its position for `--since` |
| `COMPUTE_EVENT_JOB`, `COMPUTE_EVENT_ARRAY` | The ID of the job or the finished array |
| `COMPUTE_EVENT_NAME`, `COMPUTE_EVENT_HOST` | The job's name, if it has one, and the worker |
| `COMPUTE_EVENT_STATE`, `COMPUTE_EVENT_RESULT` | The job's final `state` and result, such as `failed (exit status: 3)` |
| `COMPUTE_EVENT_ERROR` | What went wrong with a checkpoint |

Those that do not apply are unset or empty. The JSON record has the event's `job`,
as `compute inspect` reports it, or its `array` or `worker`, and the `error`
of a checkpoint.

`--notify` marks the events of a job that someone wants to hear about, so
that a queue of small jobs stays quiet. An array is marked once, when its
last element finishes, and a job that was cancelled is not marked. Of the
[checkpoint errors](checkpoints.md#when-a-checkpoint-fails) of an array's
elements, those are marked that say something new about the array. Events
of a worker are marked while it holds such a job. The Home Manager module
can show marked events as [desktop
notifications](setup.md#desktop-notifications).

### On one screen

`compute top` shows every worker's CPU, memory and GPU use, and every
unfinished job with its state, running time, CPU and memory use and progress.
Graphs go back up to two minutes. Below the list it says more about the
selected job, such as when it was last saved. A job stays for ten minutes after
it has finished.

| Key | Effect |
|---|---|
| Up, down, `j`, `k` | Select a job |
| Enter, `l` | Follow the job's log. Up scrolls back, `G` follows again, and Escape or `q` leaves it |
| `p`, `r` | Pause the job, or let it go on |
| `c` | Take a checkpoint |
| `x` | Cancel the job, after a question |
| `+`, `-` | Raise or lower its priority |
| `?`, `q` | Show the keys, or quit |

A job's CPU use is in percent of one CPU, and a worker's in percent of all of
them. Of the jobs that wait for a worker, the next 200 are listed.

The screen stays current over one SSH connection, whose key must work without
a prompt. Meanwhile the scheduler holds one to each worker. That would keep a
worker that compute woke from [going back to
sleep](workers.md#returning-to-sleep), so the scheduler leaves such a worker
alone while it has no jobs. Workers from before `compute top` show no figures
of their own.

### Counts for a status bar

```sh
compute counts                   # 3 running · 2 queued
compute counts --follow --json   # {"text":"3 running · 2 queued","running":3,...}
```

`compute counts` prints how many unfinished jobs are at each stage on one
line. A stage without a job is left out, and without any jobs the line is
`no jobs`. `--follow` keeps running and prints a new line for each change.
`--json` prints one object per line instead, with that line as `text` and
these numbers:

| Field | Jobs |
|---|---|
| `running` | Running on a worker |
| `queued` | Waiting for a worker, a dependency, a retry or their turn |
| `paused` | Paused by someone or by a worker's monitor, or stopped until a worker has disk space again |
| `stalled` | On a worker that the scheduler could not reach, or whose result it could not collect, when it last tried |

Some bars and widgets run a command on a timer, and others follow the lines
of one that keeps running. Either can show the plain line. Those that read
JSON can show `text`, as Waybar does by itself with `return-type` set to
`json`, or pick numbers of their own.

With `--follow`, changes arrive within seconds over a single connection. It
ends once nothing reads its output, and reconnects by itself. Meanwhile the
line is `scheduler unreachable`, and each number is null.

`compute counts` never prompts, and neither uses nor leaves a shared SSH
connection. Its key must therefore work with nobody present, as a [key for
events](setup.md#clients) does.

### Statistics

```sh
compute stats                      # by worker, over the last 30 days
compute stats --by name --since 7d
```

```text
WORKER   JOBS  COMPLETED  FAILED  CANCELLED  RUNTIME  CPU TIME    ENERGY
desktop    41         38       2          1  52h 16m   201h 3m   4.7 kWh
server    120        120       0          0  18h 40m   37h 12m  612.4 Wh
total     161        158       2          1  70h 56m  238h 15m   5.3 kWh
```

`compute stats` adds up the running time, CPU time and
[energy](workers.md#energy) of finished jobs, for each worker or, with
`--by name`, for each job name. The figures come from the
[events](#events-and-notifications) of those jobs, so they reach back 30 days
and still count jobs that have been cleaned. Jobs that never reached a worker,
or have no name, are counted under `-`.

`--json` prints one object per worker or name, with `worker` or `name`,
`jobs`, `completed`, `failed`, `cancelled`, `runtime_ms`, `cpu_us`,
`energy_j` and `measured`, the number of jobs whose energy that covers.
`energy_j` is null if that is none, and `worker` or `name` for the jobs
without one.

## Controlling a job

```sh
compute checkpoint "$id"
compute pause "$id"
compute resume "$id"
compute priority "$id" high
compute cancel "$id"
compute retry "$id"
compute restore "$id"
compute clean "$id"
compute clean --older-than 30d
```

Controls follow the job to its worker, so a disconnected worker can delay
them. A manual checkpoint is asynchronous. The job's log records when it
completes. A job's pause is independent of pauses of its worker.

`compute restore` lists a job's checkpoints, and with the number of one
goes [back to it](checkpoints.md#going-back-to-an-older-checkpoint).

Priority orders waiting jobs (high, normal, low), oldest first within a
level. It never stops a running job or raises its CPU priority.

`compute cancel` stops a waiting, queued or running job with every
process it started, daemons included, and records it as cancelled. The
working tree remains for `compute fetch`.

### Time limits and retries

```sh
compute submit --time-limit 8h --retries 1 --input . -- ./trial
```

A time limit counts running time across restores and attempts, including
time suspended in memory, except while a job waits to [run
alone](resources.md#jobs-without-requests), or for its worker's
[hours](workers.md#hours) or [mains power](workers.md#battery-power).
Enforcement can lag during pauses and checkpoints. Durations take seconds or
an s, m, h or d suffix. By default a job has no time limit and no retries. A
short limit can also start a job sooner, on a worker [kept for a larger
one](resources.md#how-the-scheduler-places-jobs).

`--retries N` reruns a failed command under the same ID, in its existing
working tree. Use it only when that is safe. External side effects are
not rolled back. `compute retry ID` instead submits a finished job again
as a new job, from its original inputs and command, with the same
placement constraint. The scheduler snapshots those inputs read-only on
Btrfs, so no new upload is needed.

A failure before the command runs, such as a sandbox error, uses no
retry. The worker tries again after 2 and 10 seconds, and status shows
why it is waiting. After a third failure it hands the job back, and the
scheduler places it on a worker that has not failed to start it. After
three such handbacks the job fails to start. A job that has run before
and would resume from a checkpoint keeps trying every five minutes on its
worker instead. This also covers a restore that fails before DMTCP or CRIU
begins it, for example because the disk has no room for a copy of the
working tree. From its third failure on, the scheduler announces that like a
[checkpoint error](checkpoints.md#when-a-checkpoint-fails). If no checkpoint is
left that could be restored, the job fails.

### Cleaning up

`compute clean ID` deletes a finished job with its records, log and files
once its worker has acknowledged collection, and asks that worker to
remove its copy. An unreachable worker keeps the copy until its retention
removes it. `compute clean --older-than 30d` cleans every job that
finished longer ago on the scheduler. If some files of a job cannot be
removed, it says so, goes on with the others and fails at the end. That job
is gone all the same, and the cleanup that runs every five minutes tries to
remove what is left. Set `worker.retention` for daily cleanup on workers. By
default finished jobs stay.

Under disk pressure, workers and the scheduler also discard working trees
and checkpoints of jobs whose results the scheduler has collected. The
scheduler always keeps each job's inputs and result until it is cleaned.

## Arrays

```sh
compute submit --array 0-99 --name simulation --input . -- ./simulate
```

This submits 100 independent jobs. The range includes both ends and
accepts up to 10,000 nonnegative indices. Each job gets its own
`COMPUTE_ARRAY_INDEX`, working directory, log, resources and ID, printed
one per line in index order. Inputs are uploaded once. Placement and
transfers to workers happen per element. Inspect reports `array_index`
and `array_id`, the ID of the first element. Retrying one element keeps
its index and creates an independent job.

### Sweeps

```sh
compute sweep --param n=1,2,3 --param seed=1-100 -- ./simulation
compute sweep --param rate=0.1,0.01 --input . -- env RATE={rate} ./train
```

`compute sweep` submits an array with one job for every combination of the
parameters' values, so the first example starts 300 jobs. Their IDs are
printed in order, with the last parameter changing first.

Values are separated by commas. `1-100` stands for every whole number from 1
to 100, and `01-10` keeps the leading zero. A value can therefore not hold a
comma, and one such as `1-2` always means a range.

Each `{name}` in the command and its arguments becomes the value of the
parameter with that name. A command that names one must name them all, and
other braces stay as they are. If it names none, the parameters follow its
arguments, as in `./simulation --n=1 --seed=1`.

The description of each job lists its values, such as `n=1 seed=4`, before
any that `--description` gives. `compute status` and `compute inspect` show
it. All else works as for `--array`, which a sweep takes the place of: the
other options of `compute submit` apply to every job, the scheduler stores
all jobs or none, `array_index` counts them from 0 and `--after-all` waits
for the whole sweep. A sweep needs a scheduler that knows it, but works with
older workers.

## Dependencies

```sh
compute submit --name generate -- ./generate
compute submit --after generate --name samples --array 1-50 -- ./simulate
compute submit --after-all samples -- ./summarise
```

`--after ID` waits for one job or array element, and `--after-all ID`,
given any element, for the whole array. Both also accept a unique job or
array name, which the scheduler resolves to IDs once, at submission.
Repeat them to require several jobs. Use IDs when repeating an experiment
with the same names. A submission can have at most one million
dependency edges across all its elements.

A dependent job waits on the scheduler, using no worker slot, until every
prerequisite has completed successfully and its result has been
collected. `compute status` names the job it waits for, and inspect lists
the resolved `dependencies`. Cleaning keeps results that waiting jobs
still need. If a prerequisite fails for good, times out or is cancelled,
its dependents finish as `dependency_failed` with a nonzero wait status.

Dependencies only order execution. Each job starts in its own working
directory. To use another job's outputs, fetch them and submit them with
`--input`, or share original inputs with `--input-from`.

## Encoding video

FFmpeg cannot go on with a file that it left unfinished. `ffmpeg-segments`,
a separate package in this flake, encodes a video a minute at a time and
keeps each complete segment:

```sh
compute submit --rerun --retries 2 --cpus 8 --input . \
  --flake github:mkorje/compute#ffmpeg-segments -- \
  talk.mp4 talk.mkv -c:v libx265 -crf 22 -- -c:a libopus -b:a 128k
```

It takes the input, the output and FFmpeg's options for the video, which have
to name a codec. Those after a second `--` are for joining the segments with
everything else, which is copied without them. Not every format can hold what
another one did: add `-c:s srt` there for an MP4 file with subtitles, for
instance, or `-map -1:a:1` to leave out the second sound track.

The result has every frame of the input at its time, which the program
checks. The options can therefore not change the frame rate, and a filter
sees each segment as a video of its own. It refuses inputs that do not say
when each frame is shown, such as some AVI files, recordings whose times
jump, and pictures that change their size, unless `-vf scale=W:H` sets one.
VP9 keeps its colours and HDR data only in Matroska and WebM outputs.

Until the end, `talk.mkv.parts` holds the segments, and for some formats such as
MPEG-TS a copy of the video. The same command goes on after the last complete
segment, which a job with `--rerun` does by itself after a stop or crash, and
one with `--retries` after a failure. For a job that ended all the same, submit
its results again:

```sh
compute fetch "$id" ./rest
compute submit ... --input ./rest --flake ... # and the same command
```

An array can share the work between workers. With `--of`, each element
encodes every so many segments, and without it the command joins them all:

```sh
ids=$(compute submit --array 0-3 ... -- --of 4 talk.mp4 talk.mkv -c:v libx265)
compute wait $ids
for id in $ids; do compute fetch "$id" "part-$id"; done
mkdir talk.mkv.parts && cp -n part-*/talk.mkv.parts/* talk.mkv.parts/
nix run github:mkorje/compute#ffmpeg-segments -- talk.mp4 talk.mkv -c:v libx265
```

This pays off for a long video and a slow encoder, since each element needs
the whole input. On one worker, a single job with more CPUs does as well.
`ffmpeg-segments --help` lists the options.

## Delivery guarantees

The scheduler records the worker and a delivery identifier before it
sends a job. If the connection drops, it asks that worker for a matching
receipt. It never sends an uncertain delivery to a second worker unless
the first proves that the job never reached its queue. The worker settles
that under the same lock as the delivery, so a late delivery then fails.
Without such evidence, a missing receipt needs a person: check
`compute status`, the worker's queue and `journalctl -u compute-dispatch`.
A worker keeps a result until the scheduler acknowledges it.

This prevents duplicate dispatch. Program side effects can still repeat
when a job restores from a checkpoint or retries.
