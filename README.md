# compute

Submit background jobs through one always-on scheduler. Only the scheduler
needs to reach workers. An offline worker can keep running or recovering
jobs independently. A scheduler outage temporarily prevents client commands.

```sh
compute nodes
id=$(compute submit --input . -- ./simulation)
compute status "$id"
compute wait "$id"
compute fetch "$id" ../results
```

## Configure the fleet

Use the same flake revision everywhere. Import
`inputs.compute.nixosModules.default` on the scheduler and each worker.
Enable OpenSSH, allow the relevant accounts through any SSH allowlist and
configure firewall access separately. The module manages system accounts
with login shells. Only grant access to trusted people and run trusted code.
SSH keys use `restrict`, which still allows arbitrary commands under that
account. Compute uses SSH commands, rsync and optionally Nix over ssh-ng.

On each worker, including the server if it should also execute jobs:

```nix
services.compute.worker = {
  enable = true;
  authorizedKeys = [ dispatchPublicKey ];
  automatic.enable = true;
};
```

Supply public keys as single lines without trailing newlines. The worker
accepts the scheduler's login key. Its SSH server identity is a separate key.
sshd ignores `~/.ssh/authorized_keys` for the `compute-worker` and
`compute-scheduler` accounts, so only these options grant a login. Neither
key opens a shell. Each runs only the compute commands its peer needs,
rsync limited to uploads and job results, and the Nix daemon for closure
transfers.
On the scheduler, add:

```nix
services.compute.scheduler = {
  enable = true;
  authorizedKeys = [ laptopPublicKey desktopPublicKey ];
  identityFile = "/etc/ssh/compute_dispatch_key";
  workers = {
    server = { local = true; publicKey = serverHostKey; };
    desktop = {
      hostName = "desktop.local";
      publicKey = desktopHostKey;
      wake = { mac = "02:00:00:00:00:02"; broadcast = "192.168.1.255"; };
    };
  };
};
```

A local target uses SSH to 127.0.0.1 with its pinned host key, through the
same delivery protocol as a remote worker. Omit it for a dedicated scheduler.
Each worker defaults to port 22 and user `compute-worker`. Like an OpenSSH
host key, the scheduler's dispatch key is generated at boot if missing, with
type `identityType` (ed25519 by default). Its owner becomes `compute-scheduler`
and its mode 0400. Keep it outside the store on persistent storage, in a
directory that account can traverse. Root must own that directory and every
one above it, and only root may write to them, or the key is refused. Authorize the public half from
`identityFile.pub` on each worker. The module writes a dedicated SSH config for its probes,
management, rsync and Nix transfers. It never needs a forwarded client agent.
For an optional wake target, set `wake` to the worker's Ethernet MAC and the
IPv4 broadcast address of its network. The scheduler must share that network.

On each client, choose an SSH alias for the scheduler. Home Manager installs
the CLI and sets `COMPUTE_SCHEDULER`. Configure SSH independently, including
the login identity, host verification and connection sharing.

```nix
{
  imports = [ inputs.compute.homeModules.default ];
  programs.compute = {
    enable = true;
    scheduler = "compute-server";
  };

  programs.ssh.enable = true;
  programs.ssh.settings.compute-server = {
    HostName = "server.example.org";
    User = "compute-scheduler";
    IdentityFile = "~/.ssh/compute-client";
    IdentitiesOnly = true;
  };
}
```

SSH, rsync and Nix use the same alias. A hardware key can authenticate
interactive commands. Without an existing shared connection, noninteractive
tools may fail to prompt. Run `compute status` first with SSH multiplexing
enabled to open a connection. After submission returns an ID, the scheduler
uses its own dispatch key and the client can disconnect.

Alternatively, set `COMPUTE_SCHEDULER` to an SSH alias configured for the
scheduler account. Clients have no worker inventory. All submissions wait
durably for capacity. Omit `--host` for automatic selection or constrain it
to a configured name. The scheduler holds each job, shown as `waiting`,
until a worker could start it at once. Among those, the shortest queue
wins, then for a job without `--gpu` a worker that offers no GPU, so that
CPU work leaves GPU workers' CPUs and memory for GPU jobs, then the lowest
load per CPU. Each dispatch pass probes every worker once and counts the
jobs it assigns against that worker's free capacity. Jobs are placed by
priority, then in submission order, and smaller jobs may start beside one
that waits. Once a job has been held for five minutes, it reserves the
eligible worker with the most free CPUs, then RAM: its request counts
against that worker in every pass, so later jobs cannot take what it waits
for, while jobs that fit in the rest still start. Its status adds `held
for this job`, and other jobs show `kept free for ID`.
A job that still waits unstarted two minutes after delivery, while another
eligible worker could start it, is withdrawn and placed again.
`compute status ID` explains a held job with each eligible worker's first
unmet condition, such as `waiting for auto (meness: 3 CPUs free, needs 4;
auseklis: unreachable)`. A worker whose monitor throttles or parks
compute starts only its first CPU job and reports `its monitor is
limiting CPU use`. Free CPUs, RAM, VRAM and disk, pauses, drains and
reachability can change. If every worker lacks enough CPUs, a GPU or CRIU,
status says no worker can run it, and the job waits until you cancel it or
the fleet changes. `compute inspect --json` lists the same reasons under
`waiting`, each with `lasting` set for those that do not change.
Use `compute submit --host desktop --wake --gpu -- ./train` to request wake
when no worker can start the job. Only unreachable workers are woken. Wake
attempts are spaced at least five minutes apart per job.
`compute wake desktop` sends one packet immediately. A worker that wakes
from hibernation or power off with an encrypted disk waits for its
passphrase, and the job waits with it.

Persist the following directories on impermanent machines, each with mode
0700 and the indicated owner and group:

| Role | Directory | Account |
|---|---|---|
| Scheduler | /var/lib/compute-scheduler | compute-scheduler |
| Worker | /var/lib/compute-queue | compute-worker |

A dual-role server needs both. The worker cannot read the dispatch key or
scheduler state. The scheduler keeps submitted files and collected results.
Budget disk for both copies and for the worker's active tree and checkpoints.
On upgrade, finish existing direct jobs under their original account first.
Old queues are not imported. Replace the old queue options with worker options,
remove client inventories and replace per-command scheduler flags with the
single client endpoint. A job ID is now the bare `q-...` printed on submission.

`compute status` lists the scheduler's records. Individual status, inspection,
logs and controls follow an active assignment. A disconnected worker can
delay control commands. Status and inspection fall back to the last scheduler
record. Wait finishes after result collection. Retry creates a new scheduled
job with the original placement constraint. Fleet pause, resume and mode
commands report unavailable workers. Reissue them if necessary once workers
return. `compute clean ID` also asks the worker to remove its copy. Age-based
cleanup on the scheduler and retention on workers are independent.

## Persistent queue

Install the executable on each worker. The scheduler stages data and Nix
environments before returning a durable ID. The client can then disconnect.

```sh
id=$(compute submit --host server --interval 300 -- python3 /srv/simulation.py)
compute status
compute logs -f "$id"
compute cancel "$id"
compute submit --no-checkpoint -- ffmpeg -i /srv/input.mp4 output.mkv
```

Install the executable on the worker's system PATH or use an absolute path.
Arguments are transferred over SSH as data. Use worker files or stage inputs with `--input`. Each job starts in `/var/lib/compute-queue/ID/work`, which also
holds relative outputs. Standard input is closed. Logs combine stdout and stderr.
HOME is the job's own writable `ID/home`, so tools can keep caches and
settings there. It survives restores and automatic retries but is neither
fetched nor rolled back with the work tree. A worker reclaims it with the
work tree after collection when disk space runs low.

Jobs start from an empty, read-only root directory. It holds only the Nix
store, `/etc`, the system profile, `/bin`, `/usr/bin`, the queue, private
`/tmp` and `/var/tmp`, `/dev`, `/proc` and `/sys`, plus the pressure
monitor's state and, for GPU jobs, the graphics driver. Home directories,
data disks, secrets under `/run` and the Nix daemon's socket are absent, so
a job cannot start builds outside its own limits. Jobs also see no other
users' processes. List worker files that jobs may read, such as `/srv` in
the example above, in `services.compute.worker.readablePaths`. A symlink in
a listed path leads nowhere unless its target is listed too.

Jobs have no network. Each worker service gets a private network namespace
with only a loopback interface, so a job can reach neither the LAN, the
internet nor services listening on the worker, and DMTCP still connects to
its coordinator. Stage inputs with `--input` and Nix environments with the
options below. Set `services.compute.worker.network.enable = true;` for jobs
that need the host's network.

Jobs run as the queue's account, which also owns the queue, every other job
and the job's own cgroup. compute therefore starts each job under a Landlock
ruleset that allows writes only inside its work and home trees, to its
progress file, and inside the worker's runtime directory, the service's
private `/tmp` and `/var/tmp`, and `/dev`. A checkpointed job also shares
its log and its engine's state with the engine, which keeps images and the
supervisor's markers there. Only the supervisor, compute's own code, writes
the rest of the job's directory, such as the record of the job's command
and resources, and a DMTCP job's supervisor gives that up before it starts
the job. A job cannot change the queue's markers, other jobs, its own
records and limits or the `/proc` settings of processes outside its
Landlock domain, which a DMTCP job shares with its supervisor. It may write
`/proc` entries inside that domain only because the worker service hides
every other process there, and the NVIDIA driver needs that to park a CUDA
job. Since Linux 6.12 it also cannot signal processes outside the domain,
such as the drain. Landlock blocks reading, executing and listing sibling
files, for CRIU jobs too. File metadata may still be visible. Workers need
a kernel with Landlock enabled, as NixOS kernels are by default. Elsewhere
jobs fail to start.

A systemd path unit activates the worker when jobs arrive and after boot.
The default configuration runs one queued CPU job at a time. Checkpointing defaults to once an hour.
A planned stop or reboot first requests a fresh checkpoint, while power loss
recovers the last saved one. An interruption before the first checkpoint can
leave the job failed.
A DMTCP checkpoint holds every process of the job, such as the commands a
shell script runs or the workers of Python's `subprocess` and
`multiprocessing`, and a restore brings back exactly those. Each checkpoint
keeps its images in a directory of its own, so an exited child's image is
never restored, and older checkpoints go once a newer one is complete. If
a process dies while writing its image, as on a full disk, compute ends the
whole job, which resumes from its last complete checkpoint. A job that
started under a version of compute from before this restores only while
it has a single process.
A restored job's monotonic and boot clocks continue from its last
checkpoint, as if no time had passed. A sleep or timeout that it was in
resumes where it stopped, even though the host's clocks restart at boot.
The worker runs the restored job in a time namespace for this. For DMTCP
jobs it creates one inside a user namespace of the job's own. The job
keeps its user and group IDs, but files owned by other users, such as
root, appear to belong to `nobody`. A CRIU worker's compute-keeper uses
CAP_SYS_ADMIN and CAP_SYS_TIME to create one without. Wall-clock time
follows the host. Images from before clocks were recorded restore with the
host's clocks, so a sleep that the job was in can last until the host's
uptime passes the job's old one.
Ten minutes into a checkpointed job, the worker takes a checkpoint, stops
the job and restores it, as a stop or reboot would. A job that fails soon
after this test restore fails with `failed (restore preflight, ...)` and a
note in its log, rather than at a stop days later. Any earlier restore that
the job survives counts as the test. `--preflight DURATION` runs the test
sooner or later, and `--no-preflight` skips it.
`--no-checkpoint` runs without DMTCP and marks interrupted commands instead
of replaying them. If SSH disconnects before an ID comes back, check status
before resubmitting. Keep completed directories or configure retention below.

### Resource requests

```sh
compute nodes
compute submit --cpus 4 --memory 8G --threads 4 --input . -- ./simulate
compute submit --gpu --vram 6G --input . -- python train.py
```

`compute nodes` probes the scheduler inventory. RAM is the smaller of available
system memory and remaining compute.slice capacity. ARCH and KERNEL identify
the host platform. ACCELERATOR shows worker policy, while VRAM depends on
a successful probe. VRAM is free memory on
the first NVIDIA GPU. Configured RAM and VRAM reserves reduce advertised
capacity. A parked GPU slot reports no available VRAM to automatic placement. A dash means GPU access is disabled
or nvidia-smi could not report it. Sizes use bytes or binary K, M, G, T.

FREE-CPUS and FREE-RAM-GiB are what running jobs and the queued jobs a
worker would start next leave, by the same calculation a worker uses before
starting a job: unclaimed cores, and RAM after the unused part of running
jobs' requests. A job without `--cpus` or `--memory` leaves nothing free.
RUNNING counts started jobs and QUEUED the rest. Workers recheck at launch,
since a probe can go stale. STATE is online, draining, paused or
unreachable, and a paused worker says why: `manual`, `manual, GPU jobs
only` or the monitor's reason, such as `monitor: io pressure`. Workers
running an older compute show no reason.
`compute nodes --json` prints one record per worker, with `host`, `state`,
`reason`, which is null unless the worker is paused, `cpus`, `free_cpus`, `load`, `memory_bytes`, `free_memory_bytes`,
`vram_bytes`, `gpu_running`, `criu`, `running`, `queued`, `arch`,
`accelerator`, `kernel` and `disk_bytes`. An unreachable worker has only
`host` and `state`, and older workers report null free capacity.

Automatic selection filters by requested resources and CRIU support before
ranking. Named workers also check requests on receipt. The NixOS queue
enforces `--memory` with cgroup v2 memory.max inside the shared compute.slice limit.
Include space for checkpoint helpers and file cache. A job that exceeds the
limit is killed at once, with no swapping first. `wait` returns 137 and its
result reads `failed (out of memory at the 16 GiB limit)`. Running queue-drain
manually outside the delegated service only checks RAM at admission.
A worker runs as many CPU jobs at once as fit, up to its number of CPUs and
`services.compute.worker.maxJobs` (default 16). Jobs with both `--cpus` and
`--memory` can overlap. The worker assigns disjoint logical CPUs. Available
memory already excludes what running jobs hold, so it subtracts only the
unused rest of their requests. Jobs omitting either request run
exclusively. Each running job has its own service, with its own private
`/tmp`, network namespace, cgroup and checkpoint runtime, so concurrent
jobs cannot reach each other's temporary files or coordinators. Idle slots
check the queue at most every five seconds. A shared lock protects
admission. A job lock protects execution. The old `parallelism` option is
an alias for `maxJobs`.

With `worker.automatic.enable`, the first CPU job and the GPU job start
whenever they fit. A further CPU job starts only when its CPUs fit beside
the CPUs that work outside compute has recently used and a reserve of
`worker.automatic.reserveCpuPercent` (default 10) of all cores, rounded to
whole cores. None start while the monitor throttles compute, and starts
are at least five seconds apart. Outside use counts at once when it rises
and fades over about half a minute, so a brief lull starts nothing. Running
jobs are never stopped to make room. Pressure handling still pauses them.

Enabling worker.gpu.enable adds a dedicated service allowed to use NVIDIA device
zero. CPU services cannot open GPU devices. Only one queued GPU job runs
at once, reserving the whole device among queue users. Foreground programs
can still consume VRAM. Use `--gpu` explicitly even with `--criu`.
At launch, GPU requests check VRAM again and set
CUDA_VISIBLE_DEVICES to a GPU UUID. A failed GPU check fails the job.
`--vram` implies `--gpu`, which requires worker.gpu.enable and uses CRIU unless
you pass `--no-checkpoint`. `--checkpoint auto` selects this default
or DMTCP for CPU jobs. It doesn't inspect the executable.

`--cpus N` sets initial Linux affinity to N allowed logical CPUs.
`--threads N` sets OMP_NUM_THREADS, OPENBLAS_NUM_THREADS, MKL_NUM_THREADS
and RAYON_NUM_THREADS. Applications may change these settings or need
their own flags. Neither option changes the worker's idle priority.

### Disk space

```sh
compute submit --disk 30G --memory 8G --input . -- ./simulate
compute nodes
```

`--disk` requests additional scratch and output space on the worker. In
this example placement budgets 30 GiB plus the input and three 8 GiB
images: the two newest checkpoints, which the worker keeps, and one being
written.
Checkpoint estimates use requested RAM plus VRAM. Unspecified amounts count
as zero. Before a managed dump the worker also checks the last image size.
Actual usage depends on compression, application writes and changed snapshot
extents. `--disk` is an admission request, not an enforced per-job limit.

`DISK-GiB` reports queue capacity after the reserve and active commitments.
`services.compute.storage.reserveMiB` applies to both roles. Its default
`null` keeps 5% of each destination filesystem free, bounded between 64 MiB
and 8 GiB. Zero removes this margin. Input staging, collection, fetch and Nix copies
probe the destination first. Receiving rsync processes also check during
the transfer. The Nix estimate includes the entire closure,
even paths already cached. Upgrade clients, scheduler and workers together
for the new SSH probes.

The drain samples free space about once per second. At the reserve it
stops the job in RAM without starting a dump, then resumes when space
returns. An interruption during this hold may lose progress since the
last good checkpoint. Check the job log and `compute status ID`. These
checks cannot prevent bursts, other writers or an in-flight transfer
from consuming the remaining space. Use a dedicated volume or quota
where a full filesystem would affect other services.

DMTCP ends a job whose image it cannot finish writing. The worker then
discards the partial image and resumes the job from its last complete
checkpoint once the disk has room, so work since then repeats. The job
fails instead if its first checkpoint fails, or after three failed dumps
without a newer image. The drain also waits for disk space before
recording how a job ended, rather than exiting.

Every five minutes the scheduler and worker check for abandoned uploads
older than 24 hours, skipping active receivers. Under disk pressure they
also discard redundant collection metadata on the scheduler and acknowledged
worker work trees and checkpoint directories. The scheduler keeps the
submitted input and collected result. Uncollected jobs and locked jobs
are skipped. Use `compute fetch --clean` for explicit cleanup.

#### Optional Btrfs storage

```nix
services.compute.worker = {
  snapshotWork = true;
  storage.backend = "btrfs";
  # Only after provisioning a dedicated parent qgroup for this queue
  storage.quota = { group = "1/42"; limitMiB = 102400; };
};
```

Both options are independent. The default backend `"auto"` probes native snapshot support at allocation with the worker account. It falls back to reflinks and then space-checked copies. Explicit choices are `"btrfs"`, `"reflink"` and `"copy"`. Pairing defaults to enabled in NixOS.
Native mode creates a work subvolume for each new worker job, including plain and GPU commands.
A saved generation has a read-only snapshot and a matching process image.
Restore clones the snapshot writable. Older ordinary directories continue
using reflinks. Do not nest other subvolumes inside work. Their contents
would be missing from snapshots. Process images still occupy separate space.
New paired CRIU jobs capture work in the post-dump hook before tasks resume.

Use a dedicated Btrfs filesystem with `user_subvol_rm_allowed` for native
mode. This mount option affects unprivileged deletion across the filesystem.
Keep it available through cleanup of the last native job. The module never
changes mount options or enables quota accounting.

For an aggregate limit, start with an empty queue at the root of a Btrfs
subvolume. Provision full quotas and assign that subvolume to an existing,
dedicated level-one qgroup before enabling `storage.quota`. Include any
pre-existing nested work and snapshot subvolumes in that group. The
`compute-quota` service verifies the queue membership and applies the
referenced-byte limit to the group. Compute adds new native trees to it.
The worker reads the kernel's group counters and leaves another 5% of
the limit (up to 64 MiB) for metadata. This limit covers the worker queue.
Scheduler storage and the Nix store need their own capacity. Removing the
option leaves the on-disk limit in place. An administrator must change or
remove it explicitly.

### Job arrays

`compute submit --array 0-99 --name simulation -- ./simulate` submits
100 independent jobs. The range includes both endpoints and accepts up to
10,000 nonnegative indices. Each job receives its own `COMPUTE_ARRAY_INDEX`,
working directory, log, resource budget and scheduler ID. Inputs are uploaded
once and cloned on the scheduler. Placement and transfers to workers happen
per element. The scheduler stages the whole array before dispatch.

Submission prints one ID per line in index order. Use the usual controls on
each ID or pass several to `compute wait`. Inspect reports `array_index` and
`array_id` (the ID of the first element). Retrying one element preserves
its index and creates an independent job.

### Dependencies and array joins

```sh
compute submit --name generate -- ./generate
compute submit --after generate --name samples --array 1-50 -- ./simulate
compute submit --after-all samples -- ./summarise
```

Use `--after ID` for one job or one array element. Use `--after-all ID`
with any element ID for the entire array. Both options also accept a unique
job or array name. Repeat them to require multiple successes. The scheduler
resolves names to existing IDs once at submission. It rejects unknown names,
ambiguous names and joins over partially cleaned arrays. Use IDs when
repeating an experiment with the same names. A submission can specify at
most one million dependency edges across all its elements.

Each job waits on the scheduler until every prerequisite has completed
successfully and its result has been collected. This consumes no worker slot.
`compute status` reports which job is blocking placement. `compute inspect --json ID`
includes the resolved `dependencies`. Cleanup preserves results
needed by waiting jobs until the scheduler has processed them.

Automatic retries count as part of the original job. A terminal failure,
timeout or cancellation makes dependent jobs finish with state
`dependency_failed` and a nonzero wait status. Sibling jobs continue.
Cancelling a dependent leaves its prerequisites alone. Manual retry creates
a new ID and cannot change an existing dependency. Resubmit a blocked or
skipped job with the replacement ID. A job that already passed its
dependencies can be retried even after its prerequisites have been cleaned.

Dependencies control execution order only. Each command starts in its own
workspace. Use `--input-from ID` to share the original inputs. To process
outputs from another job, wait for it, fetch its results and submit those
files with `--input`. In the example the summary command must already have
access to the data it needs.

### Managing jobs

Use the ID printed by submit.

```sh
id=$(compute submit --name trial --description "first run" \
  --priority normal --time-limit 8h --retries 1 --input . -- ./trial)
compute inspect "$id" --json
compute logs -f "$id"
compute checkpoint "$id"
compute pause "$id"
compute resume "$id"
compute priority "$id" high
compute wait "$id"
compute wait --any --json "$a" "$b" "$c"
compute retry "$id"
compute clean "$id"
compute clean --older-than 30d
```

Priority orders eligible pending work (high, normal, low), with FIFO ties.
It never preempts running jobs or raises OS priority. A job pause is
independent of queue-wide holds. Manual checkpoints are asynchronous.
Check the log for completion. Wait returns the job exit code, 124 for
a time limit, 125 when compute could not start it, 130 for cancellation
or 1 for a worker failure.

One `compute wait` can follow several jobs over a single connection. It
prints `ID RESULT` as each job finishes, or with `--json` one record per
line, and returns once all have finished. `--any` returns after the first,
reporting every job finished by then. Either way the status is the first
nonzero exit code among the reported jobs, in the order given, or 0.
A driver may stop a wait at any time and start another, since a finished
job is reported again. The command on the scheduler, and a `logs -f` on
the worker, ends within a second of its client disconnecting, even
through a shared SSH connection, rather than when the next job ends.

A failure before the job runs, such as a cgroup or sandbox error, does not
use a retry. The worker tries again after 2 and 10 seconds, and status
shows why it is waiting. After a third failure it hands the job back, and
the scheduler places it on a worker that has not failed to start it. After
three such handbacks the job fails to start. A job that has run before,
and would resume from its checkpoint, keeps trying every five minutes on
its worker instead. A job submitted straight to a worker fails to start
after its third failure.

Time limits count elapsed execution time across restores and attempts,
including suspension in memory. Enforcement occurs in the supervisor loop
and can be delayed during pauses or checkpoints. Durations accept integer
seconds or s, m, h and d suffixes. The default has no deadline or retries.
Automatic retries restart failed commands under the same ID in the existing
working tree. Manual retry creates a new scheduler job from the pristine submitted inputs and original command. The scheduler snapshots those inputs read-only on supported Btrfs mounts. No client upload is needed. Use retries only when replay is safe.
External side effects are not rolled back. Store dependencies must still
exist on the worker for manual retry.
Submit with `--input DIR --release-input` to let the scheduler drop its copy
of the inputs once the worker reports the job running, or once it finishes.
Until then a handback still needs the copy. Such a job cannot be retried
from its inputs, so resubmit it instead. The worker keeps its own working
tree as usual.

`compute submit --input-from ID [OPTIONS] -- COMMAND` starts a new job, with
its own ID and writable tree, from the original inputs of job ID instead of
an upload. The scheduler clones them as a retry does, whether ID is held,
running or finished, so many jobs can share one upload. A worker receives
the inputs that array elements, forks and retries share only once. It
keeps a copy hidden from jobs until an hour after the last job used it, or
until it runs short of space, and copies it locally for later jobs. A job
whose inputs were released cannot be forked.

Inspect reports logical work-tree bytes (including staged inputs), image
bytes and age, restore attempts, runtime and per-cgroup CPU and memory.
Stats are sampled and may lag. `compute wait --json ID` prints the same
record once the job ends, so scripts keep it after cleaning. For scripts,
the JSON form also has these fields:

| Field | Meaning |
|---|---|
| `state` | `waiting` or `assigned` on the scheduler, then `queued`, `running`, `retrying` between automatic retries, `paused`, `waiting_for_disk` or `cancelling`. Finally `completed`, `failed`, `failed_to_start`, `timed_out`, `interrupted` or `cancelled` |
| `exit_code`, `signal` | The command's exit status and any signal that ended it, or null |
| `oom` | `{"scope":"limit","limit_bytes":N}` or `{"scope":"host"}` after an out-of-memory kill, or null |
| `started`, `host` | Whether the job ever started, and the worker it was assigned to |
| `submitted_at`, `started_at`, `finished_at` | Unix times in seconds, or null |
| `start_error` | Why compute last failed to start the job, or null |
| `progress` | The last line the job reported, or null |
| `preflight` | Whether a restore from the job's checkpoint has worked: `pending`, `testing`, `passed` or `failed`, why it could not be tested, `off`, or `none` without checkpoints |

A job can report progress by writing lines to the file named in
`$COMPUTE_PROGRESS`, for example `echo "37 of 120" > "$COMPUTE_PROGRESS"`.
Status shows the last line after `running:` or `paused:`, with control
characters replaced and at most 80 characters. Plain jobs must write the
file in place, since they cannot replace it. The last line is kept with the
job's record after it finishes, and an automatic retry clears it.

Standalone drains without delegated cgroups
report zero for cgroup metrics. Cleaning deletes terminal jobs with their
records, logs and outputs. `compute clean ID` removes one job once its
worker has acknowledged collection, and asks that worker to remove its
copy. An unreachable worker keeps the copy until its retention removes it.
Set `services.compute.worker.retention = "30d";` for daily cleanup.
By default completed jobs remain available.

### Pause and cancel

Run `compute pause` to pause dispatch and reachable workers and `compute resume` to continue.
A paused worker requests a new checkpoint from a running checkpointed job,
then stops it, releasing its memory. Other jobs, or one whose checkpoint
fails, stay suspended in memory. The pause persists across reboots, and
no queued job starts until you resume. Stopping compute-queue.service is
not a pause: while jobs are pending, its path unit starts it again.

Add `--host WORKER` to `pause`, `resume` or `mode` to control one worker.
Dispatch continues, and automatic placement skips a paused worker.

```sh
compute pause --host desktop
compute mode --host desktop quiet
compute drain desktop
compute resume --host desktop
```

`compute drain WORKER` lets that worker finish every job it has started,
including ones resuming from a checkpoint or retrying, and start no others.
The scheduler takes back its unstarted jobs within a few seconds and places
them elsewhere. A job constrained to that worker waits on the scheduler,
and a paused job stays on the worker until you resume it. `compute nodes`
shows the worker as draining. Once nothing remains, the drain becomes a
manual pause, shown as `paused (manual)`, so the worker starts nothing new
until you resume it. Draining a worker without jobs pauses it at once.
`compute resume --host WORKER` ends a pause or a drain, and a fleet
`compute resume` ends both everywhere.

`compute cancel ID` stops a queued or running job and records it as
cancelled. Processes the job started, including daemons, are killed. The
working tree remains for `compute fetch`.

Use `compute pause --gpu` to keep a job in RAM and release supported CUDA
contexts without requesting a disk checkpoint. Resume with `compute resume`.
The request is asynchronous. Check `compute logs ID` for "released GPU state
to host memory". If the driver refuses, the CPU threads still pause and the
log records the failure.

Parking and CRIU dumps move a job's VRAM into host memory. The worker
measures each GPU job's VRAM every two seconds and keeps that much host
RAM, or `--vram` if larger, out of other jobs' admission. A GPU job's
memory limit grows by the same amount, so its own parked state cannot
exceed it. Before parking or dumping, the worker checks that the host can
take the state now, after the RAM reserve. If not, the job's CPU threads
stop but its state stays on the device, and `compute status` shows
`paused, GPU state on the device` with the shortfall. The worker retries
every five seconds while the pause lasts. A dump that does not fit is
skipped, and a planned stop then falls back as for any failed checkpoint.

Parked state, and the state of a restored CRIU image, returns to the
device only when it has free VRAM for the job's footprint. Until then the
job stays stopped in host memory, and `compute status` shows `GPU state in
host memory` with the reason. If the driver runs out of memory while
restoring, the worker stops the job again and retries with backoff, up to
every 30 seconds. Other driver errors fail the job. A waiting job can be
cancelled, and a planned stop saves it as it is.

This mode supports CUDA jobs submitted with `--criu` or `--no-checkpoint`.
DMTCP jobs suspend their CPU processes only. A planned shutdown still requests
a disk checkpoint for checkpointable jobs. For a paused CRIU job it saves
the parked state directly. An uncheckpointed job cannot survive shutdown.

### Automatic resource management

Enable the monitor on each worker that should adapt to local demand.
Its defaults let compute use nearly everything an idle machine has while
yielding to any other workload, so most workers need only this:

```nix
services.compute.worker.automatic.enable = true;
```

| Setting | Default with the monitor | Effect |
|---|---|---|
| `memoryHigh`, `memoryMax` | 80%, 90% of RAM (40%, 50% without) | Emergency limits for compute.slice |
| `reserveMemoryMiB` | A tenth of RAM, 512 MiB to 8 GiB | Kept free at admission, pause below it |
| `cpu`, `io`, `memory` | 40, 15, 5 | Pressure percentages that pause compute |
| `busy` | 50 | Other workloads' CPU share that throttles compute |
| `gpu.enable` | `worker.gpu.enable` | GPU telemetry and parking |
| `gpu.externalPercent`, `gpu.videoPercent` | 30, 30 | Other processes' five-second GPU use that parks GPU jobs |
| `gpu.reserveMiB` | A tenth of VRAM, 512 MiB to 2 GiB | VRAM kept free |
| `cooldown` | 30 | Seconds of relief before resuming |

Override any of them, or set a threshold to null to disable it. Name
games or other applications that should always park GPU work:

```nix
services.compute.worker.automatic = {
  enable = true;
  reserveMemoryMiB = 4096;
  gpuProcesses = [ "blender" ];
};
```

```sh
compute mode
compute mode quiet
compute mode default
```

Overrides persist in the worker queue until `mode default` clears them.
`mode` shows the requested mode and most recent readings. Changes take effect on the
next samples. All modes preserve nice 19, idle scheduling, hard limits,
manual pauses and configured temperature and memory safeguards.

| Mode | When clear | Under foreground load |
|---|---|---|
| background | All spare CPU | Throttle to 50%, or 25% when yielding the GPU |
| quiet | 25% of assigned CPU | Throttle to 10% |
| idle-only | Background policy while logind reports seat0 idle | Pause on an active or unreadable seat |
| disabled | Pause queued work | Remain paused |
| unlimited | All spare CPU | Ignore adaptive CPU, I/O and foreground triggers |

CPU quotas apply to each queued job's assigned logical CPUs via cgroup v2.
A four-CPU job at 25% gets one CPU's worth of time across its four CPUs.
The monitor sleeps one second between samples. NVIDIA polling adds latency.
Every workload outside `compute.slice` has priority: desktop sessions,
system services such as Frigate, Nix builds, virtual machines and any
slice added later. `busy` measures their combined CPU consumption as a
percentage of machine capacity. `cpu`, `io` and `memory` are
Linux pressure stall percentages (some avg10), taken from whichever
top-level cgroup outside `compute.slice` stalls most, so compute's own
stalls never pause it. CPU and I/O pressure throttle at half the threshold
and pause at the threshold. Missing PSI metrics are skipped.

Low available RAM or high memory pressure stops admissions and frees
only as much memory as the monitor asks for: what restores the reserve,
or the whole reserve while other work stalls on memory. The worker
checkpoints and requeues running jobs, lowest priority first, taking the
smallest job that covers the rest of the shortfall, or else the largest.
Other jobs keep running. If checkpoints cannot free enough, every
remaining job without one suspends in memory. After a job frees its
memory, the worker waits ten seconds for fresh readings before choosing
another. If another reason to pause applies at the same time, every job
pauses. Each job's log records when it was chosen.

A configured `maxCpuTempC` limit requests a checkpoint and pause of every
job. Jobs without checkpoints suspend in memory. The CPU sensor reads
coretemp, k10temp, zenpower and cpu_thermal hwmon inputs. If the temperature limit is set and no sensor is readable,
work stays paused. An enabled monitor that stops reporting also pauses
the queue. These controls supplement the host's thermal protection.

`gpuProcesses` matches exact Linux task names outside `compute.slice` (up to 15
characters). Even an idle match parks GPU jobs, while CPU jobs may still
run at reduced quota. Manual `pause --gpu` still applies queue-wide.
Each level clears after continuous relief for `cooldown` seconds.
Manual and automatic holds are independent. `resume` clears only the
manual hold. `compute status` shows why the queue and each paused job
are paused, such as `paused (manual)` or `paused (monitor: io pressure)`.
A manual pause wins when both apply, since only someone can end it.
During a hold for memory alone, jobs it did not choose show as running.
The monitor is disabled by default.

#### Yielding to other GPU users

With GPU jobs and the monitor enabled, the monitor also reads device zero.
Tune its thresholds from `compute mode`. The reader opens NVIDIA device
nodes and polling can keep a GPU awake.

```nix
services.compute.worker = {
  enable = true;
  gpu.enable = true;
  automatic = {
    enable = true;
    gpu.reserveMiB = 1024;
  };
};
```

The monitor reads free VRAM, GPU utilization, watts, temperature and
encoder and decoder load with nvidia-smi. It uses pmon to count processes
outside the GPU slot and sum their SM and video engine percentages.
Device-wide utilization alone does not trigger a pause. A busy compute
job contributes to that number. External activity can include the desktop
compositor, cameras and system services. Per-process readings depend on
driver support. A dash in pmon counts as zero for that engine.

External SM and video percentages are averaged over five samples, so a
brief spike from the desktop does not park a job, while a game does within
seconds. Each process's sample can cover a different moment, so the sum
never counts for more than the device's own utilization or its encoder
and decoder load. Set a threshold to null to disable it. `reserveMiB` reduces advertised VRAM and
parks GPU work if free memory falls below the reserve. The monitor tracks
the job's last measured footprint when parking to avoid immediately
reclaiming released memory. This estimate cannot enforce a hardware quota.
`maxWatts` parks GPU work. `maxTempC` checkpoints and pauses all slots.
These and the VRAM reserve remain active in unlimited mode. Missing
device readings trigger their configured safeguards. If pmon fails, an
enabled external activity threshold requests a GPU pause. A CPU-only
job can continue during GPU parking if the scheduler budgets permit it.

### Inputs and outputs

To copy a local directory to the worker and retrieve the working tree:

```sh
id=$(compute submit --input ./project --interval 300 -- python3 simulate.py)
compute status "$id"
compute wait "$id"
compute fetch "$id" ./results
```

The transfer includes hidden files and executable
permissions. Use a directory containing only what you intend to send. Rsync
skips links that point outside the tree. A failed fetch removes its partial
destination, so the same command can run again. A failed upload within one
host removes its partial copy. One abandoned across SSH stays as an
`.upload-*` directory until its host reclaims it a day later.
The worker queues a job only after rsync succeeds. Fetch copies the entire
collected working tree, including inputs. `compute fetch --clean ID DIR`
then runs `compute clean ID`. The files are synced first, so a failed
cleanup only prints a warning.

`compute fetch --snapshot ID DIR` also copies an unfinished job's working
tree as it is now. The worker takes a read-only copy beside its queue,
where jobs cannot write. On a native Btrfs workspace this is an atomic
snapshot. Other backends copy file by file, so the job's drain freezes the
job's cgroup until the copy is done, and the job pauses meanwhile. A
cancellation or a planned stop thaws it, as does a copy that takes ten
minutes. A drain that started under an older compute, or one without a
delegated cgroup, cannot freeze the job, and the copy then warns that files
the job wrote meanwhile may be torn. The worker opens the tree without following a symlink, so a
job cannot redirect the copy. The scheduler pulls the copy into the job's
`snapshot` directory, the worker removes its own copy, and the client
fetches from the scheduler. A later snapshot replaces the earlier one, and
collecting the result removes it. A worker reclaims a copy left behind for
an hour. For a finished job, the option fetches the result.

### GPU jobs and CRIU

DMTCP cannot restore CUDA state, but CRIU can when it holds two
capabilities. Both the worker and each job opt in:

```nix
services.compute.worker = {
  enable = true;
  criu.enable = true; # CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE for compute-keeper
  gpu.enable = true; # NVIDIA devices for queued jobs
};
```

```sh
compute submit --gpu --criu --interval 1800 -- python3 train.py
```

`worker.gpu.enable` opens only the NVIDIA device nodes. Leave it off on a worker
whose GPU serves other things. Jobs submitted with `--gpu --no-checkpoint` can use
the GPU without `worker.criu.enable`.

Before each dump, compute asks the CUDA driver to move the job's GPU memory
into host memory, then resumes it. The job pauses meanwhile. Images are
uncompressed and include the GPU memory, so they can be large. Stops may
take up to ten minutes.

Only compute-keeper, a small program that starts the queue's drain, holds
the capabilities. The drain, the supervisors and the jobs run without any,
so a bug in compute cannot reach them. For each CRIU job, the keeper starts
a warden inside the job's sandbox, which starts, dumps and restores the job
when its supervisor asks, and passes the capabilities to CRIU alone. The
supervisor is confined like the job, in a sandbox of its own, so the warden
also signals the job and moves its GPU state for it. The job cannot trace
the warden, which holds capabilities that the job lacks.
Restores run without CAP_SYS_PTRACE. A job can edit its own records, so the
warden dumps only its own child, and the drain refuses a job whose records
disagree on whether it uses CRIU. CRIU restores the capabilities recorded
in an image, so the keeper kills any restored process that holds one. The
keeper also holds CAP_SYS_ADMIN and CAP_SYS_TIME, which it uses only to
start a restore's warden in a time namespace, and which wardens drop. A
bug in the warden or CRIU's dump could still expose CAP_SYS_PTRACE to a
hostile job, and a bug in the keeper all four. As with the rest of the
queue, run only trusted commands. experiments/cuda records the reasoning.

- compute starts a CRIU job in its own session. Processes that leave the
  job's process tree are not saved.
- A restore needs the job's original process IDs. compute starts CRIU jobs
  at a random ID in the upper half of `kernel.pid_max`, so a clash after a
  reboot is unlikely. If one happens, the restore fails, and so does the job.
- CRIU refuses to restore files whose size changed after the dump, except
  files open for appending. After a crash, a job that holds other files
  open for writing may not resume. Appended output can repeat.
- Established TCP connections and files in the service's private /tmp do
  not survive a restore.
- Recovery rolls back only the paired work tree. Older unpaired CRIU jobs retain their original behaviour.

## Nix environments

Choose one environment per job. Pass `--input` separately for working files.

```sh
compute submit --devshell . --cpus 8 --memory 16G \
  --checkpoint auto --input . -- python experiment.py
compute submit --flake .#simulation -- --iterations 100000
compute submit --package nixpkgs#sage --input . -- sage calculation.sage
```

- `--flake` builds a package and runs its sole executable or the one
  matching the attribute after `#`. Use `--package` for ambiguous names.
  Flakes exposing only apps aren't supported. Keep the `--` even for zero arguments.
- `--package` prepends the built output's bin directory to PATH.
- `--devshell` resolves a Nix development shell profile locally. The worker
  generates its activation script offline during submission. Bash loads it
  in the job directory at launch, including its shell hook, then executes
  your command. Use shells you trust with noninteractive hooks.

The client builds for its own system, so choose a compatible worker.
It uses `nix copy` over ssh-ng with the same SSH alias before staging
inputs, and keeps its temporary root until submission returns. The scheduler and worker
must have Nix, nix-store and Bash available and accept the closure under
its store trust policy. For local builds, sign missing
paths with a key trusted by the worker before submission. Unsigned outputs
can be rejected even when SSH login succeeds. Compute
doesn't change this policy or configure signing. A failed copy stops
submission. The worker roots the output or profile until the job finishes.
Store transfer covers Nix references, so include other files with `--input`.
Flake evaluation follows Nix's usual source filtering. Untracked files in
a Git checkout can be staged as inputs while absent from the flake build.
The packaged client includes Bash from the same nixpkgs as DMTCP. Keep
your workload's glibc compatible as well, especially for development shells.

### Signing locally built closures

Compute leaves the store's trust policy to your Nix configuration. On each
client that builds, create a key once with
`nix-store --generate-binary-cache-key compute-1 PRIVATE PUBLIC`, keep PRIVATE
root-only outside the store and set `nix.settings.secret-key-files` to its
path. The daemon then signs every path it builds. Sign paths built earlier
once with `nix store sign --key-file PRIVATE --recursive STORE_PATH`. On the
scheduler and each worker add the contents of PUBLIC to
`nix.settings.trusted-public-keys`. Anyone holding PRIVATE can then add any
store path to those machines, so protect it like their root accounts.
Both the scheduler and worker must trust the original signer. The scheduler forwards signed paths unchanged.

Run `python3 tests/recovery.py NEW_BINARY OLD_BINARY` to interrupt a job
under the old package and restore it twice with the new package. This
checks one specific pair of builds. It cannot guarantee compatibility
with arbitrary library, kernel or DMTCP changes.

## Store paths and garbage collection

Jobs register Nix garbage collector roots for store paths in their arguments
and for the resolved executable. They hold them from submission, so
`nix-collect-garbage` keeps their programs and inputs while they wait or sit
between checkpoints. The roots are released when the job finishes or the
queue publishes its result. Running processes are always protected, but
paths a stopped job reaches only through environment variables or files
are not. Name them in the command instead.

### Recovery and delivery guarantees

The scheduler records the worker and a delivery identifier before sending
the command. If the connection drops, it checks that worker for a matching
receipt. It never submits an uncertain delivery to a second worker unless
the first one proves the job never reached its queue. The worker settles
that under the same lock as the delivery: if it still holds the staged
input for that delivery, or a copy that never joined the queue, it
discards them, so a late delivery fails, and the scheduler places the job
again. This counts as a failed start on that worker. Without such
evidence, as with an empty queue mounted in place of the real one, a
missing receipt still requires manual reconciliation. Check `compute
status`, the worker's queue and `journalctl -u compute-dispatch` before
retrying. A lost answer to a withdrawal is safe, since the worker gives
the same answer again. This protects against duplicate dispatch. Program side
effects can still repeat during a restore or an explicitly enabled retry.
The worker keeps an uncollected result until the scheduler acknowledges it.
`compute dispatch` runs one pass locally for testing and diagnosis.

## Checkpoint the working directory

For a queue on Btrfs or another filesystem with reflink support, opt in with
`services.compute.worker.snapshotWork = true;`. This applies to new
DMTCP jobs and CRIU jobs, including CUDA. Ordinary foreground commands and jobs submitted with
`--no-checkpoint` are unaffected.

A DMTCP plugin pauses the application while the worker pairs its new image
with a copy-on-write clone of `work`. The worker alternates between two
slots and publishes a pair only after the copy succeeds. Both engines keep
the checkpoint before the newest, and retire older ones once the new
pointer is durable. Before a restore the worker checks the newest images:
gzip's checksum covers DMTCP's compressed images, and CRIU's carry BLAKE2
checksums recorded when they were written. If they are damaged, the job
resumes from the checkpoint before, with its files, and the job log says
so. Each checkpoint also records the kernel, NVIDIA driver, CPU features
and compute build that wrote it. A restore notes in the job log whatever
differs, such as a kernel updated since, or CPU features the job may have
used and this CPU lacks. On recovery it restores the paired files before
resuming the process. The displaced tree
is retained in `compute/jobs/task/interrupted` inside the job directory
until the next restore. Allow space for the images and changed file data.

Only the worker should write the job directory. External files, logs and
network side effects can still reflect later progress. If a snapshot fails,
the job log records the failure and the previous pair remains available.
Recovery requires at least one complete pair and compatible binaries.

To exercise two simulated shutdowns and check output consistency, run
`nix build` followed by `python3 tests/recovery.py ./result/bin/compute`.

## Development

Use `nix develop` or review `.envrc` and run `direnv allow`. Run
`cargo clippy --offline -- -D warnings` and `nix flake check` before committing.
Use Python from `nix develop` for the DMTCP tests. They keep their queues
in `~/.cache`, or in `COMPUTE_TEST_DIR` if set, since jobs cannot write to
`/tmp` when the queue lives there. The recovery test needs a short,
reflink-capable path outside `/tmp`.
The SSH check boots three machines, dispatches to both loopback and remote
workers and reboots the scheduler while the remote worker runs a job.

The flake check boots NixOS VMs and needs KVM. It covers queue activation,
planned stops, a failed snapshot, simulated power loss and a planned reboot.
Run it alone with `nix build -L .#checks.x86_64-linux.vm`.

### GPU verification

- The CUDA experiment's `pause` arm exercises a real CUDA counter locally,
  checks release of NVIDIA descriptors and mappings and verifies all 100
  steps after resuming. It needs no capabilities, but jobs can name their
  threads, as the driver requires, only where `/proc` hides other
  processes. Run it in a transient unit with `ProtectProc=invisible`, as
  [experiments/cuda](experiments/cuda/README.md) shows.
- `nix build -L .#checks.x86_64-linux.gpu` runs a KVM guest with the
  device-restricted queue, real CRIU and a test double for the CUDA driver.
  It verifies automatic pause and resume, manual overrides, a shutdown while
  parked, and recovery after a fresh guest boot. It exercises the protocol
  and PID bookkeeping. CUDA memory and kernels require the hardware test.
- `nix run .#gpu-vm -- 0000:03:00.0` runs the same test with the actual
  CUDA counter and NVIDIA driver. Substitute the PCI address of a dedicated
  non-boot NVIDIA GPU already bound to `vfio-pci`. The runner checks the
  binding and never detaches devices. The host needs KVM, an accessible
  viable VFIO group and enough locked memory for the 8 GiB guest. The GPU
  must support the open NVIDIA driver, CUDA checkpointing and device reset.
  The test shuts down and starts the guest again on its persistent disk.
  The host remains running. This hardware test is separate from flake checks.
