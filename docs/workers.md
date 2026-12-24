# Managing workers

```sh
compute nodes
compute pause --host desktop
compute drain desktop
compute resume --host desktop
compute mode --host desktop quiet
compute wake desktop
```

## Pausing

`compute pause` pauses dispatch and every reachable worker, and
`compute resume` continues. `--host WORKER` limits either to one worker,
while dispatch continues and automatic placement skips the paused worker.
Commands for the whole fleet report workers they could not reach. Repeat
them once those workers return.

A paused worker asks each running checkpointed job for a fresh
checkpoint, then stops it, which frees its memory. Other jobs, and any
whose checkpoint fails, stay suspended in memory. The pause survives
reboots, and no queued job starts until you resume. Stopping
`compute-queue.service` is not a pause: while jobs are pending, its path
unit starts it again.

`compute pause --gpu` instead keeps jobs in RAM and moves supported CUDA
state off the GPU, without a disk checkpoint. The request is
asynchronous. `compute logs ID` says "released GPU state to host memory"
once it has happened. If the driver refuses, the CPU threads still pause
and the log records why. This works for CUDA jobs submitted with `--criu`
or `--no-checkpoint`. DMTCP jobs only stop their CPU processes. A planned
shutdown still checkpoints checkpointable jobs, saving a parked CRIU job's
state directly. A job without checkpoints cannot survive a shutdown.

## Draining

`compute drain WORKER` lets that worker finish every job it has started,
including ones resuming from a checkpoint or retrying, and start no
others. The scheduler takes back its unstarted jobs within a few seconds
and places them elsewhere. A job limited to that worker waits on the
scheduler, and a paused job stays on the worker until you resume it.
`compute nodes` shows the worker as draining. Once nothing remains, the
drain becomes a manual pause, shown as `paused (manual)`, so the worker
starts nothing new until `compute resume --host WORKER`. Draining an idle
worker pauses it at once. A fleet `compute resume` ends every pause and
drain.

## Waking workers

`compute wake WORKER` makes the scheduler send one Wake-on-LAN packet at
once, to the target configured in `scheduler.workers.WORKER.wake`. A job
submitted with `--wake` asks the scheduler to wake unreachable workers
when no worker can start it, at most once every five minutes per job. A
worker that wakes from hibernation or power-off with an encrypted disk
waits for its passphrase, and the job waits with it.

## Automatic resource management

The monitor keeps compute out of the way of everything else on a worker.
Its defaults let compute use nearly everything an idle machine has while
yielding to any other workload, so most workers need only:

```nix
services.compute.worker.automatic.enable = true;
```

Everything outside `compute.slice` has priority: desktop sessions, system
services, Nix builds, virtual machines and any slice added later. Even
without the monitor, jobs run at nice 19 with idle CPU and I/O scheduling
under shared memory limits. The monitor adds:

| Setting | Default | Effect |
|---|---|---|
| `memoryHigh`, `memoryMax` | 80%, 90% of RAM (40%, 50% without the monitor) | Limits shared by all of compute |
| `reserveMemoryMiB` | A tenth of RAM, 512 MiB to 8 GiB | Kept free at admission, and pause below it |
| `cpu`, `io`, `memory` | 40, 15, 5 | Pressure percentages that pause compute |
| `busy` | 50 | Other workloads' CPU share that throttles compute |
| `reserveCpuPercent` | 10 | Share of cores that further jobs leave free |
| `maxCpuTempC` | null | CPU temperature that checkpoints and pauses every job |
| `gpu.enable` | `worker.gpu.enable` | GPU telemetry and parking |
| `gpu.externalPercent`, `gpu.videoPercent` | 30, 30 | Other processes' GPU use that parks GPU jobs |
| `gpu.reserveMiB` | A tenth of VRAM, 512 MiB to 2 GiB | VRAM kept free |
| `gpu.maxWatts`, `gpu.maxTempC` | null | Power draw that parks GPU jobs, and temperature that pauses all |
| `gpuProcesses` | `[ ]` | Programs that always park GPU jobs |
| `cooldown` | 30 | Seconds of relief before resuming |
| `mode` | `"background"` | The mode until `compute mode` overrides it |

Override any of them, or set a threshold to null to turn it off. Name
games or other programs that should always park GPU work:

```nix
services.compute.worker.automatic = {
  enable = true;
  reserveMemoryMiB = 4096;
  gpuProcesses = [ "blender" ];
};
```

`busy` measures the combined CPU use of everything outside compute as a
share of the machine. `cpu`, `io` and `memory` are Linux pressure stall
percentages (some avg10), taken from whichever top-level cgroup outside
`compute.slice` stalls most, so compute's own stalls never pause it. CPU
and I/O pressure throttle at half the threshold and pause at it. The
monitor samples once a second. Each level clears after `cooldown`
seconds of continuous relief.

Low available RAM, or high memory pressure, stops new jobs and frees
only as much memory as the monitor asks for: enough to restore the
reserve, or the whole reserve while other work stalls on memory. The
worker checkpoints and requeues running jobs, lowest priority first,
taking the smallest job that covers the rest of the shortfall, or else
the largest. Other jobs keep running. If checkpoints cannot free enough,
every remaining job without one suspends in memory. Each job's log
records when it was chosen.

A configured temperature limit checkpoints and pauses every job. The CPU
reading comes from coretemp, k10temp, zenpower or cpu_thermal sensors. If
the limit is set and no sensor is readable, work stays paused. A monitor
that stops reporting also pauses the queue. These limits supplement the
host's own thermal protection.

Manual and automatic pauses are independent. `resume` ends only a manual
pause. `compute status` shows why the queue and each paused job are
paused, such as `paused (manual)` or `paused (monitor: io pressure)`.

### Modes

```sh
compute mode
compute mode quiet
compute mode default
```

`compute mode` shows each worker's mode and latest readings. A mode set
this way persists in the worker's queue until `compute mode default`.
Every mode keeps nice 19, idle scheduling, the hard limits, manual pauses
and the temperature and memory safeguards.

| Mode | When the machine is quiet | Under other load |
|---|---|---|
| background | All spare CPU | Throttle to 50%, or 25% while yielding the GPU |
| quiet | 25% of assigned CPUs | Throttle to 10% |
| idle-only | Background policy while the local seat is idle | Pause while the seat is active or unreadable |
| disabled | Pause queued work | Stay paused |
| unlimited | All spare CPU | Ignore CPU, I/O and foreground load |

CPU quotas apply to each job's assigned CPUs, so a four-CPU job at 25%
gets one CPU's worth of time across its four.

### Yielding the GPU

With GPU jobs and the monitor enabled, the monitor also reads NVIDIA
device zero with `nvidia-smi`: free VRAM, utilization, power, temperature
and encoder and decoder load. Its `pmon` readings count processes outside
compute and sum their compute and video engine use. Device-wide
utilization alone never parks a job, since a busy compute job contributes
to it.

Other processes' use is averaged over five samples, so a brief spike
from the desktop does not park a job, while a game does within seconds.
The sum never counts for more than the device's own utilization. Free
VRAM below `gpu.reserveMiB` parks GPU work, and `gpu.maxWatts` does too,
while `gpu.maxTempC` checkpoints and pauses everything. These and the VRAM
reserve stay active in unlimited mode. If `pmon` fails, an enabled
external threshold parks GPU work. A CPU job can keep running while the
GPU job is parked.

`gpuProcesses` matches exact Linux task names outside compute, up to 15
characters. Even an idle match parks GPU jobs, while CPU jobs may still
run at a reduced quota. Polling opens the NVIDIA device nodes and can
keep a GPU awake.
