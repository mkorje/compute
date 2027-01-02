# Resources and placement

```sh
compute nodes
compute submit --cpus 4 --memory 8G --threads 4 --input . -- ./simulate
compute submit --gpu --vram 6G --input . -- python train.py
compute submit --disk 30G --memory 8G --input . -- ./simulate
```

## Requests

| Option | Effect |
|---|---|
| `--cpus N` | Reserves N logical CPUs and sets the job's affinity to them |
| `--memory SIZE` | Reserves RAM and kills the job if it uses more |
| `--threads N` | Sets OMP_NUM_THREADS, OPENBLAS_NUM_THREADS, MKL_NUM_THREADS and RAYON_NUM_THREADS |
| `--gpu` | Runs the job on the worker's GPU |
| `--vram SIZE` | Requires this much free VRAM, and implies `--gpu` |
| `--disk SIZE` | Reserves scratch and output space beside inputs and checkpoints |
| `--alone` | Keeps other jobs off the worker while it runs, as described [below](#running-a-job-alone) |

Sizes take bytes or a binary K, M, G or T suffix. Programs may change
their thread counts or need flags of their own. No request changes a
job's idle CPU priority.

`--memory` is enforced with a cgroup v2 `memory.max` inside the limit
shared by all of compute. Leave room for checkpoint helpers and some file
cache. A job that exceeds its limit is killed at once, without swapping
first. `wait` then returns 137 and the result reads
`failed (out of memory at the 16 GiB limit)`.

To choose a size, run the job once and read `peak_held_bytes` from `compute
inspect`, then add some headroom. The job's `peak_bytes` says little about
what it needs. It includes the page cache of files the job reads and writes,
which grows up to the limit and is given back when something else needs the
memory. `peak_vram_bytes` is the most VRAM that a GPU job occupied, for
choosing `--vram`. `peak_cpu_percent` is the CPU use of its busiest ten
seconds, so 390 suggests `--cpus 4`.

## Running jobs side by side

A worker runs as many CPU jobs at once as fit, up to its number of CPUs
and `worker.maxJobs`. A job shares a worker once compute knows its size,
from `--cpus` and `--memory` or from [earlier runs](#jobs-without-requests).
Until then, or with [`--alone`](#running-a-job-alone), it runs alone. Jobs
with `--cpus` get disjoint CPUs. Each running job has its own service, with
its own `/tmp`, network namespace, cgroup and checkpoint coordinator, so jobs
cannot reach each other's temporary files.

With the [monitor](workers.md#automatic-resource-management) enabled, the
first CPU job and the GPU job start whenever they fit. A further CPU job
starts only if its CPUs fit beside the CPUs that other work has recently
used and a reserve of `worker.automatic.reserveCpuPercent` of all cores.
None start while the monitor throttles compute, and starts are at least
five seconds apart. Outside use counts at once when it rises and fades
over about half a minute, so a brief lull starts nothing. Running jobs
are never stopped to make room, though pressure can pause them, and so can
outgrowing the size that earlier runs suggested.

## Jobs without requests

compute remembers how much CPU, memory and [disk space](#disk-space) each
command used, so a job that omits `--cpus` or `--memory` runs alone only the
first time, or the first three times in a [sweep](#sweeps):

```sh
compute submit --input . -- ./simulate   # alone, and measured
compute submit --input . -- ./simulate   # beside others
compute submit --array 1-50 -- ./sample  # side by side once one has finished
```

Runs count as the same work if their command, arguments, Nix environment,
`--gpu` and `--threads` agree. Rebuilding a program changes none of that, and
neither do the inputs, name, checkpoints or array index. The scheduler keeps
the last ten runs that completed, also after their jobs are cleaned, until
the command has not run for 90 days. It expects a job to use as many CPUs as
the busiest ten seconds of any of them, and a quarter more memory than the
largest held, plus 128 MiB. A run with `--cpus` says nothing about how many a
job would use without it, and neither does one that other work kept from the
CPU for a quarter of its time.

For a GPU job without `--vram`, it also expects as much VRAM as the most that
any of them occupied. The worker keeps host memory free to [park it](#gpus)
from the start. Unlike `--vram`, this does not make it check how much VRAM is
free.

That size decides where and beside what the job runs, but it is no limit.
The job sees every CPU, may use more than expected, and may grow into memory
that no other job has reserved, which is then kept for it. An idle worker
takes it whatever its size. If it grows further while other jobs run, the
kernel first slows it down, then the worker pauses it until those jobs have
ended, and it goes on alone. A checkpointed job stops meanwhile, which frees
its memory, and any other is suspended in memory. Its log says so and its
status reads `paused (waiting to run alone)`. The worker starts nothing new
before it, and the wait does not count towards `--time-limit`. The next runs
then expect the larger size. The size also tells how much [disk
space](#disk-space) to keep for a job's checkpoints beside others.

A job with neither checkpoints nor `--memory` can still fail this way. A
suspended job keeps the memory it holds, so if several such jobs outgrow
their sizes at once, the one that goes on has only what the others leave. The
largest goes first, and the others may outgrow their sizes only while more
than half of the worker's memory is unclaimed. That leaves the first at least
half of the worker if their expected sizes are small, but much less if those
fill the worker already. If eight jobs expected to use an eighth each all
outgrow that, the first gets about a fifth. If it needs more, it runs out of
memory and fails, or with the
[monitor](workers.md#automatic-resource-management) the worker stays paused
until you cancel a job. To avoid this, give such jobs `--memory` or
[`--alone`](#running-a-job-alone), or let them have checkpoints.

### Sweeps

A command that has not run yet can still get a size from others that differ
from it only in their numbers:

```sh
compute submit --input . -- ./simulate --seed 1 --out r1.csv   # alone
compute submit --input . -- ./simulate --seed 2 --out r2.csv   # alone
compute submit --input . -- ./simulate --seed 3 --out r3.csv   # alone
compute submit --input . -- ./simulate --seed 4 --out r4.csv   # beside others
```

A small run must not make a large one look small, so all of this has to hold:

- **Same command:** the program and everything but the numbers in its
  arguments agree, as do its environment, `--gpu` and `--threads`.
- **Three that line up:** at least three different commands have completed,
  and their numbers change in step with the new one's. Either one number
  changes, or several do together, such as a seed and a file name or the
  start and end of a range. If `--n 1000 --m 1` and `--n 1 --m 1000` were
  both small, that tells nothing about `--n 1000 --m 1000`.
- **Much the same size:** the largest used no more memory than a quarter over
  the smallest plus 128 MiB, and no more CPU than a quarter over plus one
  CPU. The same limit holds for VRAM as for memory.
- **No steep growth:** if memory or VRAM grew towards the new numbers, it would
  still fit after growing on at the same pace. That stops a sweep over
  `--qubits`, say, although its first runs are all small.
- **Not far away:** each number lies at most as far outside those seen as they
  lie apart, is at least half of the smallest and has the same sign. After
  seeds 1 to 3, that allows 4 and 5, then up to 9, then up to 17.
- **A number by itself:** at least one that changes is an argument of its own,
  such as `3` or `--seed=3`. Files that are only numbered, such as
  `part-3.csv`, can hold anything. If they go along with such a number, as in
  `--id 3 --in part-3.csv`, they still count as a sweep. Use `--memory` or
  [`--alone`](#running-a-job-alone) if such files differ much in size.
- **No sign of more:** no other run that lines up with the new command, or
  differs from it in one thing, suggests that it needs more. If `--method 1`
  to `3` are small with `--n 400`, but `--method 4` already took more with
  `--n 100`, then `--method 4 --n 400` runs alone.

The job then counts as large as the largest of those runs, with the same
headroom as above, which here goes on top of its VRAM too. It can still outgrow
that, such as when growth is too small at first to tell from chance, and then
waits to run alone like any other. Its own command's runs count instead as soon
as there are any. The scheduler keeps the last 64 runs of each set of such
commands, up to three of each command: a hash of the command, its numbers and
what it used.

### Seeing the size

`compute inspect` shows the size a job was given as `expected_cpus`,
`expected_bytes` and `expected_vram_bytes`. Workers from before this run such
jobs alone. To decide yourself, pass both `--cpus` and `--memory`.

## Running a job alone

`--alone` keeps every other job off the worker while the job runs, as a
benchmark needs, whatever its size and history. The job waits for an empty
worker, and after five minutes it [reserves
one](#how-the-scheduler-places-jobs). `--cpus` and `--memory` still limit
the job itself. Every element of an array has a worker to itself, and
`compute retry` keeps the choice, but a new job with `--input-from` makes its
own. Later runs without `--alone` go by what these used.

Other programs on the machine keep running. A worker from before this option
takes such a job only if it omits `--cpus` or `--memory`.

## How the scheduler places jobs

Clients name no workers. The scheduler holds each job, shown as
`waiting`, until some worker could start it at once: enough free CPUs,
RAM, VRAM and disk, a GPU or CRIU if the job needs one, and no pause or
drain. Among those workers it prefers the shortest queue, then for a job
without `--gpu` a worker without a GPU, so that CPU work leaves GPU
workers' CPUs and memory for GPU jobs, then the lowest load per CPU. It can
[pack jobs](#spreading-or-packing-jobs) onto few workers instead.

Each pass probes every worker once and counts the jobs it assigns against
that worker's free capacity. Jobs are placed by priority, then in
submission order, and smaller jobs may start beside one that waits. Once
a job has waited five minutes, it reserves the eligible worker with the
most free CPUs, then RAM. Its request then counts against that worker in
every pass, so later jobs cannot take what it waits for, while jobs that
fit in the rest still start. So do jobs whose `--time-limit` ends before
the running jobs' own limits free enough for the waiting job, if disk
space is left beside it. If those end early, a short job delays it by
its own limit at most. Its status adds `held for this job`, and other
jobs show `kept free for ID`. A job still unstarted two minutes after
delivery, while another worker could start it, is withdrawn and placed
again. Workers also check every request when a job arrives.

`--host WORKER` limits a job to one worker. If every worker lacks enough
CPUs, a GPU or CRIU, status says that no worker can run the job, and it
waits until you cancel it or the fleet changes.

`--wake` asks the scheduler to wake a worker by
[Wake-on-LAN](workers.md#waking-workers) when no worker can start the
job. If the end of a worker's hours stopped the job, it also asks to wake that
worker when they start again.

### Spreading or packing jobs

By default the scheduler spreads jobs over the workers, as described above. To
pack them instead, set this on the scheduler:

```nix
services.compute.scheduler.placement = "pack";
```

Among the workers that could start a job at once, it then prefers one without
a GPU if the job has no `--gpu`, then one that already has jobs, then the one
with the fewest CPUs that no job holds. Among workers with jobs, the least free
RAM comes next, and at last the lowest load per CPU. That leaves other workers
whole for large jobs. A change applies to jobs that are still waiting, and
moves none that a worker already has.

Two kinds of jobs go where spreading would put them all the same. One that
[runs alone](#running-a-job-alone), also because compute has not measured it
yet, shares its worker with nothing. One submitted with `--no-checkpoint` and
without `--memory` [can fail](#jobs-without-requests) if it and others like it
outgrow their expected sizes on the same worker. A program that [cannot be
saved](checkpoints.md#programs-that-dmtcp-cannot-save) runs the same risk, but
the scheduler cannot tell, so give it `--memory`.

Which one suits you depends on your jobs. A simulation of these rules, with
large jobs of 8 to 16 CPUs among many small ones on two or three workers, gave
packing a small advantage:

- **Large jobs:** they ended up to 5 minutes sooner on average, out of 1 to
  3 hours, and in some cases no sooner at all. When each had to run alone,
  they gained 3 to 10 minutes in nearly every case.
- **Small jobs:** they ended up to 2 minutes sooner on busy fleets. On quiet
  ones they took up to a minute longer, out of 25, if jobs on one worker slow
  each other down.
- **Workers without jobs:** on quiet fleets, workers had no job for about a
  third of the time, up from a quarter.

The sizes and rates of those jobs were guesses, and none had a GPU or a time
limit. The rule that a job reserves a worker after five minutes already covers
part of what packing gains. Some differences did not show in the simulation:

- **Sleep:** a worker that compute woke can [go back to
  sleep](workers.md#returning-to-sleep) once it has no jobs, and packing leaves
  more workers without any if all have a GPU or none does. It does not mind
  which: it goes on filling a worker that has jobs, and starts with the smallest
  when none has. A job without `--gpu` goes to an idle worker without a GPU even
  while a GPU worker has jobs, so with one of each, packing keeps the one
  without a GPU busy. Neither setting wakes a worker while another can start the
  job.
- **Bursts:** a worker starts further jobs at least five seconds apart, so many
  short jobs start more slowly on one worker than on several. What has not
  started there within two minutes moves to another that has room.
- **Jobs without `--memory`:** one that outgrows its expected size [waits to run
  alone](#jobs-without-requests), which is likelier and takes longer with more
  jobs on its worker.
- **Interruptions:** when a worker fails, reboots, reaches the end of its
  [hours](workers.md#hours) or runs [low on
  battery](workers.md#battery-power), or its
  [monitor](workers.md#automatic-resource-management) makes way for someone who
  uses it, packing has put more jobs on it. Both settings ignore how soon a
  worker's hours end.
- **Heat:** packing gives one machine most of the load while others idle.

So pack if large jobs often wait, or if you have several workers alike and want
some to have no jobs more often. Spread if most jobs are small or short, or
workers come and go.

## Reading compute nodes

`compute nodes` probes every worker. FREE-CPUS and FREE-RAM-GiB are what
running jobs, and the queued jobs a worker would start next, leave free,
by the same calculation a worker makes before it starts a job: unclaimed
cores, and RAM after the unused part of running jobs' requests or expected
sizes. A job of unknown size leaves nothing free. RAM is the smaller of
available memory and what compute's shared limit still allows. RUNNING
counts started jobs and QUEUED the rest. Workers check again at launch,
since a probe can go stale.

ARCH and KERNEL identify the platform. ACCELERATOR shows the worker's GPU
policy, and VRAM the free memory on its first NVIDIA GPU, or a dash if GPU
access is off or `nvidia-smi` could not report it. Configured RAM and VRAM
reserves reduce what is advertised, and a parked GPU offers no VRAM.
DISK-GiB is queue capacity after the reserve and active commitments.

STATE is online, draining, paused or unreachable. A paused worker says
why: `manual`, `manual, GPU jobs only` or the monitor's reason, such as
`monitor: io pressure`. One that drains [for an
update](workers.md#rebooting-for-updates) says `for a reboot`. A worker that
answers with a report that makes no sense, such as from a build that does not
match the scheduler's, shows as unreachable too. The command and the journal of
`compute-dispatch` then name the malformed field.

`compute nodes --json` prints one record per worker, with `host`, `state`,
`reason` (null unless paused or draining for a reboot), `cpus`, `free_cpus`, `load`,
`memory_bytes`, `free_memory_bytes`, `vram_bytes`, `gpu_running`, `criu`,
`running`, `queued`, `arch`, `accelerator`, `kernel` and `disk_bytes`. An
unreachable worker has only `host` and `state`.

## GPUs

`worker.gpu.enable` adds a dedicated service that may open NVIDIA device
zero. CPU services cannot open GPU devices. One queued GPU job runs at a
time and reserves the whole device among compute's jobs, though programs
outside compute can still use VRAM. At launch the worker checks VRAM
again and sets `CUDA_VISIBLE_DEVICES` to the GPU's UUID. A failed check
fails the job.

The [monitor](workers.md#yielding-the-gpu) keeps some VRAM free for other
programs. A job that takes so much that less is left is parked, and may
never go on if those programs hold as much as when it started. Its log then
says so. Cancel such a job and limit what its program takes. TensorFlow, for
example, takes nearly all free VRAM when it starts, unless
`TF_FORCE_GPU_ALLOW_GROWTH=true` is set.

`--gpu` jobs checkpoint with CRIU, which needs `worker.criu.enable`, unless
they are submitted with `--no-checkpoint`. See
[GPU jobs and CRIU](checkpoints.md#gpu-jobs-and-criu).

Parking a GPU job, or a CRIU dump of one, moves its VRAM into host memory.
The worker measures each GPU job's VRAM every two seconds and keeps that
much host RAM, or if larger `--vram` or what [earlier
runs](#jobs-without-requests) used, out of other jobs' admission. A GPU
job's memory limit grows by the same amount, so its own parked state cannot
exceed it, and `peak_held_bytes` leaves that state out. Before parking or
dumping, the worker checks that the host can take the state now. If not,
the job's CPU threads stop but its state stays on the device, and status
shows `paused, GPU state on the device` with the shortfall. The worker
retries every five seconds while the pause lasts. A dump that does not
fit is skipped, and a planned stop then falls back as for any failed
checkpoint.

To give the GPU to whoever asked for it even without that room, the worker
stops a job whose last checkpoint is less than
`worker.automatic.gpu.maxLossMinutes` old, 10 by default. After the pause,
the job resumes from that checkpoint as soon as host memory has room for its
RAM and its VRAM, and repeats what it did since. Another job can take the
room or the GPU first. A job keeps its VRAM if it might never resume, which
is when:

- its RAM and VRAM together come close to `memoryHigh` or to all of the
  host's RAM, or
- it runs without
  [`worker.snapshotWork`](checkpoints.md#restoring-the-working-tree).

The same happens to a job that could not be saved when the worker paused all
jobs, such as for high CPU pressure, or with host memory below its reserve,
when a GPU job usually cannot be saved. Any other such job keeps its VRAM until
that pause ends. One without checkpoints still moves its state into host memory
as soon as someone wants the GPU, if there is room.

If a stop finds the job's state already parked but cannot save it, for
example on a full disk, the state stays parked while the job is paused, and
returns as below once the pause ends.

Parked state returns to the device only when it has free VRAM for what the
job does not already hold there. If the driver refuses to park one of the
job's processes, others can stay parked, and return in the same way. Until
then the job stays stopped, and status shows `GPU state in host memory`
with the reason. If the driver runs out of memory while restoring, the
worker stops the job again and retries with backoff, up to every 30
seconds. A running job waits in the same way if another program takes its
VRAM during a dump.

If one of the job's processes exits while its state is parked, the rest of
the job goes on, as it would without a pause. The job then no longer waits for
the VRAM of that process, and for none if no other has parked state.
If its main process has exited, the job ends once the pause does.

## Disk space

`--disk` requests space beyond the job's inputs and checkpoints. With
`--disk 30G --memory 8G`, placement budgets 30 GiB, the inputs and three
8 GiB images: the two newest checkpoints, which the worker keeps, and one
being written. Checkpoint estimates use requested RAM plus VRAM, and
before each dump the worker also checks the last checkpoint's size. That
includes the files that DMTCP saves with an image: those that the job has
deleted but still has open, and those that it maps to share changes. A
checkpoint that has been saved no longer counts, since its space is not free
any more. Actual use depends on compression, the job's writes and changed
snapshot extents.
`--disk` is an admission request, not an enforced limit.

For a job without `--disk`, compute expects what [earlier
runs](#jobs-without-requests) of its command took, and a quarter more. That is
the most that the files of any of them took when it completed, without the
inputs that it left alone. An input that it changed counts in full. It
includes what the last checkpoints and the tree that the last restore replaced
still kept of files that the job had rewritten, which their snapshots do not
share. On a filesystem without snapshots or reflinks, those are copies of the
whole tree, inputs included, and count in full. `compute inspect` shows the
total as `disk_bytes`, for choosing `--disk`, and what a job was expected to
take as `expected_disk_bytes`. Files that a job removes before it ends do not
count, nor does what checkpoints kept if that takes more than ten seconds to
tell. If the job's own files take that long too, compute learns nothing from
the run. While a job runs, what it has written already no longer counts.

For a job without `--memory`, the images count as large as the size that
[earlier runs](#jobs-without-requests) suggest, or as what the job has grown
to. VRAM that this or an earlier run of a GPU job was seen to use counts as
well. Like the expected size, both only decide what runs beside the job. An
idle worker takes it with less space, and no dump is skipped for them. A
stopped job with a checkpoint needs only room for another as large to go on,
unless writing one has failed since. A job that nobody has measured runs
alone, with no space kept for its images.

`storage.reserveMiB` keeps space free on every filesystem compute writes,
on workers and the scheduler alike. By default it keeps 5%, between
64 MiB and 8 GiB. `storage.reserveMiBAt` sets another margin for what lies
below a directory:

```nix
services.compute.storage.reserveMiBAt = {
  "/nix" = 20480;
  "/var/lib/compute-queue" = 1024;
};
```

Null stands for the default 5%, and the innermost directory listed counts.
Name the directory that compute uses. A volume that is bind-mounted there has
no effect under its own path. A margin holds back only what compute writes
below its directory, so give directories that share a filesystem the same one.

Input staging, collection, fetches and Nix copies check the destination
first, and receiving rsync processes check during the transfer. Collection
leaves out inputs that the job did not touch, since the scheduler links its
own copy. A Nix copy needs room only for the store paths that the destination
lacks. Input staging and fetches count the whole tree.

While an upload, a collection or a Nix copy is on its way, its destination
keeps free what has yet to arrive. Other transfers and new jobs then count
with the rest only, also if the scheduler, the worker's queue and the store
share a filesystem. The numbers in `compute nodes` leave it out too. A store
path counts in full until it is complete. Fetches heed this on their own host,
but claim nothing. Btrfs subvolumes count as one filesystem, but ZFS datasets
as one each.

The worker checks free space about once a second. At the reserve it stops
the job in RAM, without starting a dump, and resumes it when space
returns. These checks cannot prevent bursts, other writers or a transfer
in flight from using up the rest. Use a dedicated volume or quota where a
full filesystem would harm other services.

If a checkpoint cannot be finished, as on a full disk, the worker discards
the partial image and later resumes the job from its last complete
checkpoint, so work since then repeats. The job fails instead if its
first checkpoint fails, or after three failed dumps without a newer
image.

Every five minutes the scheduler and workers remove abandoned uploads older
than a day, with what they were compared to, and what is left of jobs whose
removal failed or was interrupted. Workers also drop inputs kept for jobs
that share them, an hour after their last use, and [copies offered by local
clients](jobs.md#inputs-and-outputs) after a day. Under disk pressure both
of these go at once. If space is still short, working trees
and checkpoints of jobs whose results are safely collected go too. Inputs
that a worker keeps [longer](jobs.md#inputs-and-outputs) for a job
submitted with `--release-input` go only in a run that finds nothing else
to remove. What cannot be removed does not keep the rest: the journal of
`compute-reclaim`, or `compute-scheduler-reclaim`, names it.

### Btrfs storage

```nix
services.compute.worker = {
  snapshotWork = true;
  storage.backend = "btrfs";
  # Only after provisioning a dedicated parent qgroup for this queue
  storage.quota = { group = "1/42"; limitMiB = 102400; };
};
```

The default backend, `"auto"`, probes for native Btrfs snapshots, then
falls back to reflinks and then to checked copies. Native mode makes a
subvolume for each job's working tree, snapshots it with each checkpoint
and restores by cloning the snapshot. Do not nest other subvolumes inside
a job's tree, since snapshots would miss their contents. Native mode
needs a dedicated Btrfs filesystem mounted with `user_subvol_rm_allowed`,
which affects unprivileged deletion across that filesystem. The module
never changes mount options or enables quota accounting.

For an aggregate limit, start with an empty queue at the root of a Btrfs
subvolume. Enable quotas and assign that subvolume to an existing,
dedicated level-one qgroup before you set `storage.quota`. The
`compute-quota` service checks the queue's membership and applies the
limit to the group, and compute adds new job trees to it. The worker
reads the group's counters and keeps another 5% of the limit, up to
64 MiB, for metadata. The limit covers only the worker's queue. Removing
the option leaves the limit on disk until an administrator changes it.
