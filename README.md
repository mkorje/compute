# compute

Run a single CPU process in the foreground with periodic DMTCP checkpoints.
On x86_64 Linux, use a fresh job name and an interval in seconds (default 3600).

```sh
nix run . -- local run demo --interval 10 -- python3 -u -c '
import time
for i in range(60):
    print(i)
    time.sleep(1)'
```

After a checkpoint finishes, interrupt the job with Ctrl+C and run
`nix run . -- local resume demo` on the same machine. The original working
directory, dependencies and input files must still exist. Checkpoints live
under `$XDG_STATE_HOME/compute/jobs` (default `~/.local/state/compute/jobs`).
Keep that directory persistent. DMTCP loads libraries into the program, so
use compatible glibc builds. Prefer building jobs with the worker's nixpkgs
revision. For incompatible programs, queued jobs support `--no-checkpoint`. Completed jobs retain their images until
you remove the job directory.

Use disposable or replay-safe outputs. A restore can repeat writes, and
files are not rolled back. The foreground wrapper holds an advisory lock.
If the wrapper alone dies, check the process has stopped before resuming.
This prototype supports one checkpoint image per job. Only queued jobs
submitted with `--gpu` and CRIU keep GPU state. See GPU jobs and CRIU below.

## NixOS worker

Import the flake on each worker. Each job is a single run. Use a new name for a new command.

```nix
{ inputs, pkgs, ... }:
{
  imports = [ inputs.compute.nixosModules.default ];
  services.compute = {
    enable = true;
    memoryHigh = "40%";
    memoryMax = "50%";
    jobs.demo = {
      interval = 30;
      command = [ "${pkgs.coreutils}/bin/sleep" "300" ];
    };
  };
}
```

Jobs start at boot by default. Set `startAtBoot = false;` for manual starts.
Each service runs as the unprivileged compute account with private devices,
idle I/O scheduling, nice 19 and a shared idle CPU slice with swap disabled.
The writable working directory is `/var/lib/compute-NAME`. On impermanent
systems persist that directory for every job. Keep input files readable by
the compute account outside home directories.

On service start an existing job resumes from its last complete image.
A completed job is skipped. If interrupted before the first image, recovery
fails visibly and a fresh name is needed to start over. Boot recovery requires
compatible binaries and a persistent working directory. On planned service stops, systemd requests a final checkpoint and waits
up to 60 seconds for a new image, within a 75-second stop timeout.
A periodic checkpoint already in progress also counts.
Abrupt power loss can only recover a previously saved checkpoint. The example limits apply to all jobs combined.

## Persistent queue

Each worker has its own queue. Enable it for one trusted login account in
the NixOS module above. Use the same account for SSH submissions.

```nix
services.compute.queue.user = "admin";
```

On an impermanent host, persist `/var/lib/compute-queue` with owner
`admin` and mode `0700`. This directory contains pending commands, logs,
checkpoints and results. It must be on persistent storage before the first
submission. Jobs run as the selected user with the same CPU, memory and
device policy as declared jobs. They can read this account's files. Only
submit trusted code. The queue is separate from declared jobs.

```sh
id=$(compute --host meness submit --interval 300 -- python3 /srv/simulation.py)
compute --host meness status
compute --host meness logs "$id"
compute --host meness cancel "$id"
compute --host meness submit --no-checkpoint -- ffmpeg -i /srv/input.mp4 output.mkv
```

Install the executable on the worker's system PATH or use an absolute path.
Arguments are transferred over SSH as data. Use worker files or stage inputs with `--input`. Each job starts in `/var/lib/compute-queue/ID/work`, which also
holds relative outputs. The service sees the home directory read-only.
Standard input is closed. Logs combine stdout and stderr.

A systemd path unit activates the worker when jobs arrive and after boot.
The default configuration runs one queued CPU job at a time. Checkpointing defaults to once an hour.
An interruption before the first checkpoint can leave the job failed.
`--no-checkpoint` runs without DMTCP and marks interrupted commands instead
of replaying them. If SSH disconnects before an ID comes back, check status
before resubmitting. Keep completed directories or configure retention below.

### Resource requests

```sh
compute nodes
compute submit --host auto --cpus 4 --memory 8G --threads 4 --input . -- ./simulate
compute submit --host auto --gpu --vram 6G --input . -- python train.py
```

`compute nodes` probes COMPUTE_HOSTS. RAM is the smaller of available
system memory and remaining batch.slice capacity. ARCH and KERNEL identify
the host platform. ACCELERATOR shows worker policy, while VRAM depends on
a successful probe. VRAM is free memory on
the first NVIDIA GPU. Configured RAM and VRAM reserves reduce advertised
capacity. A parked GPU slot reports no available VRAM to automatic placement. A dash means GPU access is disabled
or nvidia-smi could not report it. Sizes use bytes or binary K, M, G, T.

Automatic selection filters by requested resources and CRIU support before
ranking. Named workers also check requests on receipt. The NixOS queue
enforces `--memory` with cgroup v2 memory.max inside the shared batch limit.
Include space for checkpoint helpers and file cache. Running queue-drain
manually outside the delegated service only checks RAM at admission.
Set `services.compute.queue.parallelism = 2;` for two CPU workers (default
one). Jobs with both `--cpus` and `--memory` can overlap when they fit.
The scheduler assigns disjoint logical CPUs and conservatively subtracts
active reservations from available memory. Jobs omitting either request
run exclusively. Each slot owns its own service, cgroup and checkpoint
runtime. A shared lock protects admission. A job lock protects execution.

Enabling queue.gpu adds a dedicated service allowed to use NVIDIA device
zero. CPU services cannot open GPU devices. Only one queued GPU job runs
at once, reserving the whole device among queue users. Foreground programs
can still consume VRAM. Use `--gpu` explicitly even with `--criu`.
At launch, GPU requests check VRAM again and set
CUDA_VISIBLE_DEVICES to a GPU UUID. A failed GPU check fails the job.
`--vram` implies `--gpu`, which requires queue.gpu and uses CRIU unless
you pass `--no-checkpoint`. `--checkpoint auto` selects this default
or DMTCP for CPU jobs. It doesn't inspect the executable.

`--cpus N` sets initial Linux affinity to N allowed logical CPUs.
`--threads N` sets OMP_NUM_THREADS, OPENBLAS_NUM_THREADS, MKL_NUM_THREADS
and RAYON_NUM_THREADS. Applications may change these settings or need
their own flags. Neither option changes the worker's idle priority.

### Managing jobs

Use the full queue ID or the HOST:ID returned by automatic submission.

```sh
id=$(compute submit --host auto --name trial --description "first run" \
  --priority normal --time-limit 8h --retries 1 --input . -- ./trial)
compute inspect "$id" --json
compute logs -f "$id"
compute checkpoint "$id"
compute pause "$id"
compute resume "$id"
compute priority "$id" high
compute wait "$id"
compute retry "$id"
compute --host local clean --older-than 30d
```

Priority orders eligible pending work (high, normal, low), with FIFO ties.
It never preempts running jobs or raises OS priority. A job pause is
independent of queue-wide holds. Manual checkpoints are asynchronous.
Check the log for completion. Wait returns the job exit code, 124 for
a time limit, 130 for cancellation or 1 for a worker failure.

Time limits count elapsed execution time across restores and attempts,
including suspension in memory. Enforcement occurs in the supervisor loop
and can be delayed during pauses or checkpoints. Durations accept integer
seconds or s, m, h and d suffixes. The default has no deadline or retries.
Automatic retries restart failed commands under the same ID in the existing
working tree. Manual retry creates a new job from the terminal job's final
working tree and original command. Use retries only when replay is safe.
External side effects are not rolled back. Store dependencies must still
exist on the worker for manual retry.

Inspect reports logical work-tree bytes (including staged inputs), image
bytes and age, restore attempts, runtime and per-cgroup CPU and memory.
Stats are sampled and may lag. Standalone drains without delegated cgroups
report zero for cgroup metrics. Cleaning deletes terminal jobs including
outputs. Set `services.compute.queue.retention = "30d";` for daily cleanup.
By default completed jobs remain available.

### Pause and cancel

Run `compute pause` to free the worker and `compute resume` to continue.
A paused worker requests a new checkpoint from a running checkpointed job,
then stops it, releasing its memory. Other jobs, or one whose checkpoint
fails, stay suspended in memory. The pause persists across reboots, and
no queued job starts until you resume. Stopping compute-queue.service is
not a pause: while jobs are pending, its path unit starts it again.

`compute cancel ID` stops a queued or running job and records it as
cancelled. Processes the job started, including daemons, are killed. The
working tree remains for `compute fetch`. Declared jobs are removed from
the configuration instead.

Use `compute pause --gpu` to keep a job in RAM and release supported CUDA
contexts without requesting a disk checkpoint. Resume with `compute resume`.
The request is asynchronous. Check `compute logs ID` for "released GPU state
to host memory". If the driver refuses, the CPU threads still pause and the
log records the failure. The worker needs enough RAM for the GPU allocation
and enough free VRAM to restore it. A failed restore fails the job.

This mode supports CUDA jobs submitted with `--criu` or `--no-checkpoint`.
DMTCP jobs suspend their CPU processes only. A planned shutdown still requests
a disk checkpoint for checkpointable jobs. For a paused CRIU job it saves
the parked state directly. An uncheckpointed job cannot survive shutdown.

### Automatic resource management

Enable the monitor on each worker that should adapt to local demand.
For example, these desktop settings keep RAM available and react to
pressure, CPU-heavy foreground work and named games or applications.

```nix
services.compute.queue.automatic = {
  enable = true;
  mode = "background";
  busy = 50;
  cpu = 40;
  io = 15;
  memory = 5;
  reserveMemoryMiB = 2048;
  gpuProcesses = [ "blender" ];
  cooldown = 30;
};
```

```sh
compute --host auseklis mode
compute --host auseklis mode quiet
compute --host auseklis mode default
```

Overrides persist in the worker queue until `mode default` clears them.
`mode` shows the requested mode and most recent readings. `status` shows
the applied action, the reason and the quota. Changes take effect on the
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
Declared services are unaffected. The monitor sleeps one second between samples. NVIDIA polling adds latency.
`busy` measures user.slice CPU consumption as a percentage of machine
capacity. `cpu`, `io` and `memory` are optional Linux pressure stall
percentages (some avg10). CPU and I/O pressure in user.slice throttle at
half the threshold and pause at the threshold. Memory pressure is system
wide. Missing PSI metrics are skipped.

Low available RAM, high memory pressure or a configured `maxCpuTempC`
limit requests a checkpoint and pause. Jobs without checkpoints suspend
in memory. The CPU sensor reads coretemp, k10temp, zenpower and cpu_thermal
hwmon inputs. If the temperature limit is set and no sensor is readable,
work stays paused. An enabled monitor that stops reporting also pauses
the queue. These controls supplement the host's thermal protection.

`gpuProcesses` matches exact Linux task names in user.slice (up to 15
characters). Even an idle match parks GPU jobs, while CPU jobs may still
run at reduced quota. Manual `pause --gpu` still applies queue-wide.
Each level clears after continuous relief for `cooldown` seconds.
Manual and automatic holds are independent. `resume` clears only the
manual hold. The monitor is disabled by default.

#### Yielding to other GPU users

On a desktop already configured for GPU jobs, enable the optional reader
for device zero. The values below illustrate thresholds for reserving
VRAM and reacting to other applications. Tune them from `compute mode`.
Leave GPU access and telemetry off on meness if Frigate and AI own the
device. The reader opens NVIDIA device nodes and polling can keep a GPU
awake.

```nix
services.compute.queue = {
  gpu = true;
  automatic = {
    enable = true;
    gpu = {
      enable = true;
      reserveMiB = 1024;
      externalPercent = 75;
      videoPercent = 15;
    };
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

All thresholds are optional. `reserveMiB` reduces advertised VRAM and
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
# Once the job completes, choose a new destination.
compute fetch "$id" ./results
```

The transfer includes hidden files and executable
permissions. Use a directory containing only what you intend to send. Rsync
skips links that point outside the tree. A failed transfer can leave a partial
`.upload-*` directory on the worker or an incomplete local destination.
The worker queues a job only after rsync succeeds. Fetch copies the entire
working tree at the time of the request, including inputs.

### GPU jobs and CRIU

DMTCP cannot restore CUDA state, but CRIU can when it holds two
capabilities. Both the worker and each job opt in:

```nix
services.compute.queue = {
  user = "alice";
  criu = true; # CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE for the queue
  gpu = true; # NVIDIA devices for queued jobs
};
```

```sh
compute submit --gpu --criu --interval 1800 -- python3 train.py
```

`queue.gpu` opens only the NVIDIA device nodes. Leave it off on a worker
whose GPU serves other things. Jobs submitted with `--gpu --no-checkpoint` can use
the GPU without `queue.criu`.

Before each dump, compute asks the CUDA driver to move the job's GPU memory
into host memory, then resumes it. The job pauses meanwhile. Images are
uncompressed and include the GPU memory, so they can be large. Stops may
take up to ten minutes.

The queue service holds the capabilities, and compute passes them to CRIU
alone. Jobs and helpers start without any, and restores run without
CAP_SYS_PTRACE. CRIU restores the capabilities recorded in an image, so a
hook kills any restored process that holds one. A bug in CRIU's dump could
still expose CAP_SYS_PTRACE to a hostile job. As with the rest of the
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
- Paired working-tree snapshots apply only to DMTCP jobs.

## Nix environments

Choose one environment per job. Pass `--input` separately for working files.

```sh
compute submit --host auto --devshell . --cpus 8 --memory 16G \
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
inputs, and keeps its temporary root until submission returns. The worker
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

On the building machine enable the NixOS module and set
`services.compute.signingKeyFile = "/run/secrets/compute-key";`.
Provision this root-only key outside the store before the daemon starts.
For example, use `nix-store --generate-binary-cache-key compute-1 PRIVATE PUBLIC`
once in a private directory and persist PRIVATE through the host's secrets
manager. On each receiving host add only the contents of PUBLIC to
`services.compute.trustedPublicKeys`. The trust applies system-wide.
The daemon signs new builds. Already built unsigned outputs need signing
separately with `nix store sign --key-file PRIVATE STORE_PATH`.
Use the same setup on a scheduler that receives locally built closures.

Run `python3 tests/recovery.py NEW_BINARY OLD_BINARY` to interrupt a job
under the old package and restore it twice with the new package. This
checks one specific pair of builds. It cannot guarantee compatibility
with arbitrary library, kernel or DMTCP changes.

## Store paths and garbage collection

Jobs register Nix garbage collector roots for store paths in their arguments
and for the resolved executable. Queued jobs hold them from submission, so
`nix-collect-garbage` keeps their programs and inputs while they wait or sit
between checkpoints. The roots are released when the job finishes or the
queue publishes its result. Running processes are always protected, but
paths a stopped job reaches only through environment variables or files
are not. Name them in the command instead. A declared job keeps its roots
until it completes. Remove its state directory to release them sooner.

## Optional scheduler

For a laptop that may disconnect, submit to an always-on host. Its queue
accepts the command, staged files and any Nix environment before returning
a job ID. It can then dispatch work while the laptop sleeps. Ordinary
`compute submit` still goes directly to a worker.

For example, on meness, assuming its queue account is admin and it has
an SSH alias called auseklis, configure the NixOS module as follows.

```nix
services.compute = {
  enable = true;
  queue.user = "admin";
  scheduler.workers = [ "local" "auseklis" ];
  # Leave queue.gpu off here to protect Frigate.
};
```

Use `local` for meness itself. Persist the queue as described above.
Configure SSH keys, known hosts and aliases for the service account on
meness. The timer runs without an interactive session or forwarded agent.
Choose a credential suitable for unattended use. Only run trusted jobs
under this account. For Nix submissions, both hops must accept the
closure's signatures. Use identical compute versions on all hosts.

```sh
id=$(compute submit --scheduler meness --host auto --input . \
  --cpus 4 --memory 8G --devshell . -- python experiment.py)
compute status "$id"
compute wait "$id"
compute fetch "$id" ./results
```

For an explicit worker, set Home Manager's
`programs.compute.scheduler = "meness";` or export
`COMPUTE_SCHEDULER=meness`. This default applies only when using
`--wait-for-host` or `--wake`. Explicit `--scheduler` always enables
durable scheduling. The target defaults to COMPUTE_HOST or auto.

```sh
compute submit --host auseklis --wait-for-host --input . -- ./simulation
compute submit --host auseklis --wake --gpu --input . -- python train.py
```

The timer runs about 15 seconds after the previous dispatch finishes.
Automatic placement reconsiders pending work at each pass. Named targets
wait for that specific machine. If none fits, `--wake` sends magic
packets for matching configured wake targets, at most every five minutes
per waiting job. Configure wakeTargets on the scheduler and use the
same names as its SSH aliases. A magic packet cannot guarantee a wake.

The returned ID names the scheduler. Use it for status, wait, inspection
and fetching. While waiting, jobs can be paused, reprioritized or cancelled
there. After assignment, use the worker alias with the same queue ID
for live logs, checkpoints and cancellation. Logs and results arrive on
the scheduler at completion. Both machines retain a copy until cleanup.

### Recovery and delivery guarantees

The scheduler records the worker and a delivery identifier before sending
the command. If the connection drops, it checks that worker for a matching
receipt. It never submits an uncertain delivery to a second worker.
A missing receipt can therefore require manual reconciliation. Check
`compute status`, the worker's queue and `journalctl -u compute-dispatch`
before retrying. This protects against duplicate dispatch. Program side
effects can still repeat during a restore or an explicitly enabled retry.
The worker keeps an uncollected result until the scheduler acknowledges it.
`compute dispatch` runs one pass locally for testing and diagnosis.

## Remote management

Import the Home Manager module on the laptop and use an existing SSH alias.

```nix
{
  imports = [ inputs.compute.homeManagerModules.default ];
  programs.compute = {
    enable = true;
    host = "meness";
  };
}
```

```sh
compute status
compute logs demo
compute start demo
compute --host local status
```

The client uses OpenSSH to invoke compute on the selected worker.
For declared jobs the account needs journal access for logs and systemd authorization for starts.
The modules leave these permissions to the host. Each worker manages its own
declared jobs and queue. There is no central queue.

### Choose a worker automatically

List the workers and make `auto` the default host.

```nix
programs.compute = {
  enable = true;
  host = "auto";
  hosts = [ "meness" "auseklis" ];
};
```

```sh
id=$(compute submit --input ./project -- python3 simulate.py)
compute status
compute logs "$id"
compute fetch "$id" ./results
```

An automatic submission asks every listed worker for its queue length
and load over SSH, in parallel and without prompts. It skips workers that
are unreachable, paused or without a queue. The shortest queue wins, then
the lowest load per CPU, then list order. It prints `HOST:ID`, and other
commands accept that in place of `--host` and an ID. `compute status`
then lists every worker. Probes need non-interactive SSH, such as keys in
an agent. A sleeping worker counts as unreachable, so wake it first.

## Checkpoint the working directory

For a queue on Btrfs or another filesystem with reflink support, opt in with
`services.compute.queue.snapshotWork = true;`. This applies to new single-process
DMTCP jobs. Ordinary foreground commands and jobs submitted with
`--no-checkpoint` are unaffected.

A DMTCP plugin pauses the application while the worker pairs its new image
with a copy-on-write clone of `work`. The worker alternates between two
slots and publishes a pair only after the copy succeeds. On recovery it
restores the paired files before resuming the process. The displaced tree
is retained in `compute/jobs/task/interrupted` inside the job directory
until the next restore. Allow space for the images and changed file data.

Only the worker should write the job directory. External files, logs and
network side effects can still reflect later progress. If a snapshot fails,
the job log records the failure and the previous pair remains available.
Recovery requires at least one complete pair and compatible binaries.

To exercise two simulated shutdowns and check output consistency, run
`nix build` followed by `python3 tests/recovery.py ./result/bin/compute`
with a short, reflink-capable temporary directory such as a Btrfs `/tmp`.

## Wake a sleeping worker

Choose an always-on LAN peer as a relay. In its NixOS configuration, declare
each target using the wired adapter's MAC and the LAN broadcast address.

```nix
services.compute = {
  enable = true;
  wakeTargets.desktop = {
    mac = "02:00:00:00:00:01";
    broadcast = "192.168.1.255";
  };
};
```

On the desktop, check firmware support and enable magic-packet wake for
the wired interface, for example `networking.interfaces.enp7s0.wakeOnLan.enable = true;`.
Verify that privileged `ethtool enp7s0` reports `g` in both the supported
and enabled wake modes. Test suspend and wake before relying on it remotely.

```sh
compute --host relay wake desktop
# Once the desktop accepts SSH
compute --host desktop status
```

The relay sends a UDP magic packet on port 9. Delivery is unacknowledged.
Use a reachable SSH alias for the desktop. A wake target alone doesn't
configure SSH access, DNS or network routes.

## Development

Use `nix develop` or review `.envrc` and run `direnv allow`. Run
`cargo clippy --offline -- -D warnings` and `nix flake check` before committing.
The flake check boots a NixOS VM and needs KVM. It covers queue activation,
planned stops, a failed snapshot, simulated power loss and a planned reboot.
Run it alone with `nix build -L .#checks.x86_64-linux.vm`.

### GPU verification

- `nix run .#cuda-experiment -- 100 pause` exercises a real CUDA counter
  locally, checks release of NVIDIA descriptors and mappings and verifies
  all 100 steps after resuming. This arm runs without elevated capabilities.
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
