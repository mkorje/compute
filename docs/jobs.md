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

Checkpoints are on by default, once an hour. `--interval SECONDS` changes
that, and `--no-checkpoint` turns them off. A job without checkpoints that
is interrupted is marked `interrupted` rather than run again. See
[checkpoints and recovery](checkpoints.md).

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

`compute fetch ID NEW_DIR` copies the collected working tree, inputs
included, into a directory that must not exist yet. A failed fetch
removes its partial copy, so the same command can run again.
`compute fetch --clean` then removes the job, as `compute clean` does. The
files are synced first, so a failed cleanup only warns.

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

`--release-input` lets the scheduler drop its copy of the inputs once the
worker reports the job running. Such a job cannot be retried from its
inputs or used with `--input-from`.

## Following a job

```sh
compute status            # every job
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
CPU and memory use. Measurements are sampled and may lag.
`compute wait --json` prints the same record when the job ends, so
scripts keep it after cleaning. For scripts, the JSON also has:

| Field | Meaning |
|---|---|
| `state` | `waiting` or `assigned` on the scheduler, then `queued`, `running`, `retrying` between automatic retries, `paused`, `waiting_for_disk` or `cancelling`. Finally `completed`, `failed`, `failed_to_start`, `timed_out`, `interrupted`, `cancelled` or `dependency_failed` |
| `exit_code`, `signal` | The command's exit status and any signal that ended it, or null |
| `oom` | `{"scope":"limit","limit_bytes":N}` or `{"scope":"host"}` after an out-of-memory kill, or null |
| `started`, `host` | Whether the job ever started, and the worker it was assigned to |
| `submitted_at`, `started_at`, `finished_at` | Unix times in seconds, or null |
| `start_error` | Why compute last failed to start the job, or null |
| `progress` | The last line the job reported, or null |
| `preflight` | Whether a restore from the job's checkpoint has worked: `pending`, `testing`, `passed` or `failed`, why it could not be tested, `off`, or `none` without checkpoints |
| `waiting` | For a held job, each worker's unmet condition, with `lasting` set for those that will not change by themselves |
| `dependencies`, `array_index`, `array_id` | See [arrays and dependencies](#arrays) |

## Controlling a job

```sh
compute checkpoint "$id"
compute pause "$id"
compute resume "$id"
compute priority "$id" high
compute cancel "$id"
compute retry "$id"
compute clean "$id"
compute clean --older-than 30d
```

Controls follow the job to its worker, so a disconnected worker can delay
them. A manual checkpoint is asynchronous. The job's log records when it
completes. A job's pause is independent of pauses of its worker.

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
time suspended in memory. Enforcement can lag during pauses and
checkpoints. Durations take seconds or an s, m, h or d suffix. By default
a job has no time limit and no retries.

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
worker instead.

### Cleaning up

`compute clean ID` deletes a finished job with its records, log and files
once its worker has acknowledged collection, and asks that worker to
remove its copy. An unreachable worker keeps the copy until its retention
removes it. `compute clean --older-than 30d` cleans every job that
finished longer ago on the scheduler. Set `worker.retention` for daily
cleanup on workers. By default finished jobs stay.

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
