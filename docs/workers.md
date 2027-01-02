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
whose checkpoint fails, stay suspended in memory. One that has only just
started runs on until DMTCP or CRIU can save it. If that takes more than a
minute, it is suspended too. One that is still being restored stops at once
and keeps the checkpoint that it comes from. If the worker's monitor pauses it
for something that may soon end, such as I/O pressure, it only stops after five
minutes. The pause survives reboots, and no queued job starts until you
resume. Stopping `compute-queue.service` is not a pause: while jobs are
pending, its path unit starts it again.

`compute pause --gpu` instead keeps jobs in RAM and moves supported CUDA
state off the GPU, without a disk checkpoint. The request is
asynchronous. `compute logs ID` says "released GPU state to host memory"
once it has happened. If the driver refuses, the CPU threads still pause
and the log records why. This works for CUDA jobs submitted with `--criu`
or `--no-checkpoint`. DMTCP jobs only stop their CPU processes. If a full
pause follows, of one job or of all, from you or from the worker's monitor, a
job with checkpoints is saved and stopped after all. A planned shutdown
still checkpoints checkpointable jobs, saving a parked CRIU job's state
directly. A job without checkpoints cannot survive a shutdown. If host
memory has no room for the state, a job with a recent checkpoint [stops
instead](resources.md#gpus) and later resumes from it.

One submitted with `--rerun` ends there too, but its command [runs
again](checkpoints.md#programs-that-save-their-own-progress) once the worker
is back.

`compute pause --gpu` also reaches a GPU job without checkpoints that is
already paused for another reason, such as `compute pause ID`. Its state
returns to the GPU once no pause holds the job.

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

### Rebooting for updates

A worker with `worker.rebootForUpdates.enable` reboots by itself when an
installed update needs that, which means a new kernel, initrd or kernel
modules. Set it beside `system.autoUpgrade`, whose own `allowReboot` must
stay off:

```nix
system.autoUpgrade = {
  enable = true;
  flake = "github:you/dotfiles";
  rebootWindow = { lower = "01:00"; upper = "06:00"; };
};
services.compute.worker.rebootForUpdates = {
  enable = true;
  deadline = "4h";
};
```

Any other update tool can start `compute-reboot.service` once it has installed
a new system, with `systemctl start --no-block`, since the service runs until
the reboot. It waits while `nixos-upgrade.service` runs, though not for a
`nixos-rebuild` by hand. If that unit failed before the bootloader had the new
system, it gives up until the next upgrade. It does reboot if the system is
installed but, say, a service could not start with it. After a repair by hand,
`systemctl reset-failed nixos-upgrade.service` clears the failure. If the
installed system needs no reboot, the service ends at once, as it does later if
someone goes back to the running system meanwhile. A new `deadline` or window
counts from the next start.

Until the reboot, the worker starts no new jobs, and `compute nodes` shows it
as `draining (for a reboot)`. The scheduler places the jobs that had not
started elsewhere. A service that still runs an older build, from before you
set this, may start some more until it ends. The worker does not wait for every
job:

- A job with a checkpoint goes on running. The shutdown saves it once more
  and it resumes after the boot.
- A job that has not saved its first checkpoint yet is asked for one, and the
  worker waits until it has.
- A job without checkpoints would be lost, so the worker waits for it to
  finish. If it fails and has retries left, the next try waits for after the
  boot.
- A job submitted with `--rerun` is not waited for either, and runs its
  command again after the boot.

`deadline` limits that wait, and a job that still runs then is lost. The
default, null, sets no limit. The job's log says from the start of the wait
that it would not survive the reboot and how long the worker waits. A lost job
ends as `interrupted (the worker rebooted for an update)` and is not retried,
unless it was to have checkpoints and no [engine](checkpoints.md) could save
its program. `journalctl -u compute-reboot` names it too, and says whether it
has no checkpoints or has saved none yet. One that takes checkpoints but could
not save its first in time ends as `failed (the worker rebooted for an update
before the first checkpoint)`, unless it has a retry left. A job without a
checkpoint that is paused, by you or by the worker's hours, can neither finish
nor save one, so without a deadline the worker waits for that as well.

If `system.autoUpgrade.rebootWindow` is set, the worker drains and reboots only
within it. If it closes before the jobs allow the reboot, the worker goes back
to normal and tries again in the next one. The deadline then starts anew, so
choose one shorter than the window. Without a deadline, a job that outlasts
every window keeps the worker from rebooting, and from starting other jobs in
each of them. Logged-in users do not hold the reboot back, so choose a window
in which nobody uses the machine. A program that blocks shutdowns, as with
`systemd-inhibit`, does: the service then fails, and the worker goes on with
its jobs until the next upgrade tries again.

While the worker drains, `compute resume --host WORKER` calls the reboot off,
as does a fleet `compute resume`. Before the window, stop
`compute-reboot.service` on the worker instead, which then shows as failed. The
update stays installed, and the next upgrade tries again. Your own pauses and
drains stay as they are, also after the boot, so a paused worker reboots and
comes back paused. A worker that compute woke stays up after such a reboot,
since it no longer knows what to return to.

An upgrade also replaces drivers while the old kernel still runs, and programs
that then start on an NVIDIA GPU can fail until the reboot.
`system.autoUpgrade.operation = "boot"` leaves the running system alone, but
then an update that needs no reboot waits for the next one too. If the worker
is also the scheduler, the whole fleet waits while it reboots.

## Waking workers

`compute wake WORKER` makes the scheduler send one Wake-on-LAN packet at
once, to the target configured in `scheduler.workers.WORKER.wake`. A job
submitted with `--wake` asks the scheduler to wake unreachable workers
when no worker can start it, at most once every five minutes per job. If the
end of a worker's [hours](#hours) stopped the job there, it also asks to wake
that worker when they start again. A worker that wakes from hibernation or
power-off with an encrypted disk waits for its passphrase, and the job waits
with it.

### Returning to sleep

With `worker.returnToSleep.enable`, a worker that compute woke goes back
to the state it left once it has nothing more to do:

| It left with | It returns with | After this long without work |
|---|---|---|
| `suspend`, `hybrid-sleep` | the same | `returnToSleep.sleep`, 10 minutes |
| `suspend-then-hibernate`, still suspended | `suspend-then-hibernate`, which starts its delay afresh | `returnToSleep.sleep` |
| `hibernate`, or `suspend-then-hibernate` after it hibernated | `hibernate` | `returnToSleep.hibernate`, 30 minutes |
| `poweroff` | `poweroff` | `returnToSleep.poweroff`, 1 hour |

The cooldown starts once no job runs or waits and the scheduler has
collected every result, and starts again with any new work, so a
following submission finds the worker awake. A longer cooldown for deeper
states keeps a busy fleet from cycling power.

A systemd-sleep hook records each sleep, including which step of
`suspend-then-hibernate` was under way, and a unit records whether each
shutdown powers off or restarts. The scheduler notes when it sends
packets, and tells the worker once it answers. The worker returns only
if it came back within ten minutes of those packets, so a wake by a
timer, a key press or a restart is never undone.

The worker also stays up for good, until it next sleeps, once anyone
logs in after the wake, an unlocked session becomes active, or a locked
session is unlocked. Activity at a lock screen only holds the cooldown
until the session is idle again. Until it returns, every local session
must report itself idle or locked to logind. Desktops differ here:
swayidle's `idlehint` sets the idle hint, and other idle daemons can call
logind's `SetIdleHint` or `SetLockedHint` on the session, for example with
`busctl call org.freedesktop.login1 /org/freedesktop/login1/session/auto
org.freedesktop.login1.Session SetIdleHint b true`. A session that
reports neither keeps the worker awake. logind takes these hints only
from graphical sessions, and calls a text console idle only when
`IdleAction` or `StopIdleSessionSec` is set in logind.conf, so a console
login left open otherwise keeps the worker awake too. The journal of
`compute-return.service` says what the worker is waiting for. A desktop
that went to sleep unlocked is also unlocked after a wake, so lock it
first.

The return runs as the worker's account, which a polkit rule allows to
suspend, hibernate and power off. It never overrides another user's
blocking inhibitor, and retries a minute later. Jobs cannot reach the
system bus. On a machine with an ephemeral root, persist
`/var/lib/compute-power` too, as described in
[setup](setup.md#persistent-state), or a worker that compute woke from
power-off stays up.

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
| `minBatteryPercent` | null | Battery charge below which every job pauses until [mains power](#battery-power) is back |
| `maxCpuWatts` | null | [Power limit](#cpu-power) for each CPU package while jobs run |
| `gpu.enable` | `worker.gpu.enable` | GPU telemetry and parking |
| `gpu.externalPercent`, `gpu.videoPercent` | 30, 30 | Other processes' GPU use that parks GPU jobs |
| `gpu.reserveMiB` | A tenth of VRAM, 512 MiB to 2 GiB | VRAM kept free |
| `gpu.maxLossMinutes` | 10 | Minutes of work that a GPU job may lose to free its VRAM if host memory cannot take it |
| `gpu.maxWatts`, `gpu.maxTempC` | null | Power draw that parks GPU jobs, and temperature that pauses all |
| `gpuProcesses` | `[ ]` | Programs that always park GPU jobs |
| `cooldown` | 30 | Seconds of relief before resuming |
| `mode` | `"background"` | The mode until `compute mode` overrides it |
| `hours` | `[ ]` | [Windows](#hours) in which the worker runs jobs |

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
seconds of continuous relief. A shortage of memory clears apart from them,
and ends none of them early.

Low available RAM, or high memory pressure, stops new jobs and frees only
as much memory as the monitor asks for: enough to restore the reserve, or
the whole reserve while other work stalls on memory. The worker checkpoints
and requeues running jobs, lowest priority first, taking the job that
covers the rest of the shortfall with the smallest image, or else the
largest job. Of several with images of much the same size, the one that
first started last goes, so that older jobs finish. A job counts only if
its checkpoint would fit: on the disk beside those of the other chosen
jobs, and for a GPU job also in host memory, where a dump moves its VRAM
first. The size of its last image tells how large the next may get, in
proportion to what the job has grown to since. Without one, the memory it
holds counts in full. If nothing else is being saved, this estimate alone
keeps no job from being tried. A job's page cache does not count, since the
reserve treats it as free already.

A job whose image may not fit on the disk beside the others waits until
those are complete. Other jobs keep running. If checkpoints cannot free
enough, every job that is not waiting to be saved suspends in memory. Each
job's log records when it was chosen.

A configured temperature limit checkpoints and pauses every job. The CPU
reading comes from coretemp, k10temp, zenpower or cpu_thermal sensors. If
the limit is set and no sensor is readable, work stays paused. These limits
supplement the host's own thermal protection.

If the monitor has not reported for 20 seconds, no further job starts. Running
jobs pause too once this has lasted for ten more, so that a worker that wakes
from sleep has time for its first report. What the monitor said before the
sleep holds until then.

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
and the temperature, battery and memory safeguards.

| Mode | When the machine is quiet | Under other load |
|---|---|---|
| background | All spare CPU | Throttle to 50%, or 25% while others [use the GPU](#yielding-the-gpu) |
| quiet | 25% of assigned CPUs | Throttle to 10% |
| idle-only | Background policy while the local seat is idle | Pause while the seat is active or unreadable |
| disabled | Pause queued work | Stay paused |
| unlimited | All spare CPU | Ignore the worker's [hours](#hours) and CPU, I/O and foreground load |

CPU quotas apply to each job's assigned or expected CPUs, so a four-CPU
job at 25% gets one CPU's worth of time across its four.

### Energy

With the monitor, a worker also measures the energy that each job uses.
`compute inspect` shows it, and `compute stats` [adds it
up](jobs.md#statistics).

- **Processors:** Intel and AMD processors count the energy that they use as a
  whole. A job is charged a share of it by its part of all CPU time used on the
  worker, so one that runs by itself also pays for what the processor draws
  when idle.
- **GPU:** a GPU job is charged all that the GPU draws while the job runs, as
  `nvidia-smi` reports it. That includes what other programs use at the time.

Memory, disks, fans and losses in the power supply are left out, so a meter at
the wall shows more. Virtual machines and most ARM boards have no such counter.
Readings are averages over about a second.

### Hours

`hours` limits a worker to some times of the day, such as when power is
cheap or nobody hears its fans:

```nix
services.compute.worker.automatic.hours = [
  "Mon-Fri 22:00-07:00"
  "Sat,Sun 00:00-24:00"
];
```

Each window has an optional list of days and a start and end time. The days
say when it starts, and one that ends no later than it starts ends on the
next day, so the first example lasts until Saturday at 07:00. Windows add up.
They follow the worker's own clock and `time.timeZone`, not the client's or
the scheduler's. When daylight saving starts or ends, a window keeps its
wall-clock times: that night is an hour shorter or longer, a window within
the skipped hour does not open, and one that starts or ends within the
repeated hour opens twice.

Outside its hours a worker is `paused (monitor: outside hours)` and starts
nothing. A running job pauses as for `compute pause`: with checkpoints it
saves one and stops, which frees its memory, and otherwise it stays suspended
in memory until the next window. That wait does not count towards
`--time-limit`. The worker resumes after the usual `cooldown`. To use it at
another time, set `compute mode --host WORKER unlimited`, and `default` to
return to its hours.

The scheduler places jobs on other workers meanwhile. While a job with
`--wake` waits for a worker, it does not wake one that sleeps outside its
hours, but does once they start. It goes by what the worker reported when the
scheduler last tried to place a job on it, or within an hour of its sleep if it
holds a job with `--wake` that waits for them. That covers at least the next
week. A worker that went to sleep before it ever reported its hours is woken
once, and then waits. If you change its hours or mode just before it sleeps,
the scheduler may still go by the old ones, so use `compute wake`, which wakes
a worker at any time.

If a job with `--wake` has stopped because the hours ended and the worker then
goes to sleep, the scheduler wakes it once they start again, and the job goes
on. A manual pause before it sleeps, even of GPU jobs alone, prevents that. A
worker that went to sleep while the job still ran, or waited for another
reason, is left asleep, also when its hours next start: the scheduler cannot
tell whether a person or an idle timer did it. Nor does it wake one for jobs
without `--wake`. Jobs do not keep a worker from going to sleep, so turn off
automatic suspend during its hours. A worker that compute woke stays up while
it holds unfinished jobs, also outside its hours.

### Battery power

A laptop can compute while it is plugged in, and stop before its battery runs
down:

```nix
services.compute.worker.automatic.minBatteryPercent = 40;
```

On battery power with less charge than this, jobs pause as they do outside a
worker's [hours](#hours), and the wait does not count towards `--time-limit`
either. A charge that cannot be read counts as too low. Once the charge has
fallen short, jobs wait for mains power, even if the battery seems to recover
a little without load. They also go on once it has enough charge again and at
least 10 points more, as when it was charged during a sleep. At 100, they run
only on mains power. This applies in every mode, and by default compute
ignores the battery.

`compute status` and `compute nodes` then show `paused (monitor: battery low)`,
or `paused (monitor: on battery)` at 100. A job without checkpoints stays in
memory, so it is lost if the battery runs out or the laptop shuts down, unless
it was submitted with `--rerun`.

The monitor reads `/sys/class/power_supply` every five seconds:

- **Batteries:** several count together. Those of mice, headsets and other
  devices, including most USB power backups, do not count, and a machine
  without one of its own is always on mains power.
- **Mains adapter:** while one is online, the laptop is on mains power, even if
  its battery drains because the adapter is too weak. Many laptops report
  charging over USB-C this way too.
- **Other chargers:** if only a USB port is online, or the battery says that it
  charges, the laptop is on mains power unless the battery drains. That can
  mean a weak charger, or a port that charges a phone. After a pause, such a
  charger has to last for five minutes before jobs go on.

A laptop that reports no charger at all once its battery is full, or has
reached a charge limit, counts as on battery power, so keep the minimum below
that charge. The scheduler cannot tell whether a sleeping laptop is plugged
in. While a job with `--wake` waits for a worker, or for the hours of the one
that holds it, it can wake one on its battery every five minutes, and one that
holds unfinished jobs then stays awake. Leave out the laptop's `wake` target if
it may sleep unplugged.

### CPU power

Quiet mode limits the CPU time of jobs, so fewer cores work, but each can still
run at its highest clock. A power limit makes the whole CPU run slower
instead, which usually takes less energy for the same work and keeps the fans
down with every core in use:

```nix
services.compute.worker.automatic.maxCpuWatts = 45;
```

The hardware enforces it for each CPU package, and also over short bursts if
the firmware limits those at all. It cannot tell jobs from other programs, so
it holds only while jobs use the CPU and nothing else needs it. When the
monitor slows jobs on the CPU, also for a program that uses the GPU, other
work gets the machine's own limits back within seconds, and keeps them until
shortly after the monitor's `cooldown`. Jobs then draw what their CPU time
allows. Lighter use, below `busy`, does run under the limit. The two combine:
in quiet mode jobs get a quarter of their CPU time and the limit. Unlimited
mode ignores other work, so there the limit holds whenever jobs run.

The root service `compute-power-limit` sets the limit through
`/sys/class/powercap` and restores the machine's own once jobs stop or it
does. It never raises a limit. If the firmware or another program changes one
meanwhile, that becomes the machine's own, and compute keeps to the lower of
the two. A program that manages the same limits, such as thermald, can in turn
take compute's for the machine's own and restore that later, so do not
combine them.

This needs an Intel CPU whose limits are on and open to change. A package whose
firmware locked them or turned them off is left alone, since turning them on
and off again could also turn off others that protect the machine. Linux only
reads the energy use of AMD CPUs this way and cannot limit it. If there is
nothing to set, or the service fails otherwise, its journal says why, and jobs
run without a limit until it starts again.

### Yielding the GPU

With GPU jobs and the monitor enabled, the monitor also reads NVIDIA
device zero with `nvidia-smi`: free VRAM, utilization, power, temperature
and encoder and decoder load. Its `pmon` readings count processes outside
compute and sum their compute and video engine use. Device-wide
utilization alone never parks a job, since a busy compute job contributes
to it.

For some processes, such as a browser that decodes video, the driver can
count nothing although the encoder or decoder is busy. Such use counts as
external, unless a process claims some of it or the GPU job itself has
loaded one of the driver's video libraries.

Other processes' use is averaged over five samples and has to reach the
threshold in at least two of them, so a brief spike does not park a job
whatever else the desktop does, while a game does within seconds. The sum
never counts for more than the device's own utilization. `external_demand`
in `compute mode` calls the current use `baseline`, a `spike` or
`sustained`, of which only the last parks a job, or `unknown` if `pmon`
fails. Such a sample counts as full use: a single one parks nothing by itself,
but an enabled external threshold parks GPU work if it goes on.

Free VRAM below `gpu.reserveMiB` parks GPU work. While a GPU job runs, the
monitor reads the free VRAM four times a second, so that it need not wait
for the next sample when other programs suddenly take VRAM. A job that grows
by itself waits for that sample, and one that [takes nearly all
VRAM](resources.md#gpus) may stay parked for good. `gpu.maxWatts` parks GPU
work too, while `gpu.maxTempC` checkpoints and pauses everything. These and
the VRAM reserve stay active in unlimited mode.

CPU jobs run on while GPU work is parked. They slow down, and no further ones
start, only while someone seems to be at the machine: while a program in
`gpuProcesses` runs, or while others use the GPU for longer than a spike. A
model server that stays loaded only holds VRAM, so they keep their speed
beside it, as they do under `gpu.maxWatts` and always in unlimited mode.

A game that starts can slow down the CPU and need VRAM at once. `compute mode`
then shows the reason to pause every job, and `gpu_wanted=yes` if GPU jobs
have to leave the device too. A job that is only suspended [frees its
VRAM](resources.md#gpus) in that case where it can.

`gpuProcesses` matches exact Linux task names outside compute, up to 15
characters. Even an idle match parks GPU jobs, while CPU jobs may still
run at a reduced quota. Polling opens the NVIDIA device nodes and can
keep a GPU awake.
