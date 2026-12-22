# Compute roadmap

The goal is to submit a project from a laptop at university, close the laptop
and collect results later. Workers should yield to foreground work and retain
progress through interruptions. All clients submit through one scheduler.
Checked items are implemented. Examples here describe the intended interface.
See [README.md](README.md) for current behaviour and limitations.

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

## Suggested order

Sections 1, 3 and 5 have implementations and automated coverage. Section 2 still needs real-host verification.

| Order | Feature | Complexity |
|---:|---|---|
| 1 | Inspection, live logs, wait, retry and cleanup | Low |
| 2 | CPU, memory and GPU requests | Medium |
| 3 | Resource-aware selection | Medium |
| 4 | Native Nix environment transfer | Medium |
| 5 | Checkpoint preflight and recovery | Medium |
| 6 | Power policies and automatic wake | Medium |
| 7 | Per-job isolation and parallel execution | Medium–high |
| 8 | Arrays and dependencies | Medium |
| 9 | Single central scheduler | High |
| 10 | Cross-machine migration | Very high |

## 1. Resource-aware scheduling · very high

```sh
compute submit --cpus 8 --memory 16G -- ./simulation
compute submit --gpu --vram 6G -- python train.py
compute submit --threads 4 -- ffmpeg ...
compute nodes
```

- [x] Probe workers, skip paused and unreachable hosts, prefer shorter queues and lower load per CPU.
- [x] Support a single CPU slot by default per worker under shared idle scheduling and memory limits.
- [x] Carry explicit CPU, RAM, GPU and VRAM requests through submission.
- [x] Advertise available CPU, memory, GPU policy, free VRAM and checkpoint support.
- [x] Filter workers before ranking by load. Exclude meness for GPU work when its GPU is reserved for Frigate. Exclude hosts without enough memory for a 32 GiB job.
- [x] Show host state and resource availability with `compute nodes`.
- [x] Restrict jobs to their requested CPUs and support a separate thread-count hint.
- [x] Enforce hard per-job memory budgets inside the NixOS worker-wide limit.
- [x] Isolate CPU and GPU jobs and reserve the entire GPU for one queued job.
- [x] Run independent jobs concurrently when they fit available budgets.
- [x] Report architecture, kernel, accelerator policy and checkpoint support.

Illustrative output:

```text
HOST       STATE    CPU      RAM          GPU          QUEUE
meness     online   12%      18/64 GiB    reserved         1
auseklis   online    4%      11/32 GiB    1.2/8 GiB        0
aizsaule   battery   8%       6/16 GiB    -                0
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
- [ ] Verify with the real workers after deploying public trust keys and provisioning the signing key. The desktop has no compute module deployed and meness requires interactive SSH authentication.
- [x] Restore a DMTCP job across two compute builds with compatible glibc. See tests/recovery.py. Arbitrary glibc upgrades remain unsupported.
- [ ] Exercise a university project with unpublished changes end to end.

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
- [x] Support job names, descriptions and time limits.
- [x] Pause and resume individual jobs alongside queue-wide controls.
- [x] Trigger a manual checkpoint.
- [x] Retry explicitly and automatically with a configurable limit.
- [x] Reorder the queue and set priorities.
- [x] Clean completed jobs and apply retention policies.

```text
Job             simulation-42
Worker          auseklis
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

## 4. Arrays and dependencies · high

```sh
compute submit --array 1-100 -- ./simulation
compute submit --name generate -- ./generate-data
compute submit --name process --after generate --array 1-50 -- ./process
compute submit --after-all process -- ./aggregate
```

- [ ] Pass each array element its own `COMPUTE_ARRAY_INDEX`.
- [ ] Distribute independent elements as workers become available.
- [ ] Implement named dependencies and joins across arrays.
- [ ] Specify failure, retry, cancellation and input handoff semantics.

## 5. Single central scheduling and offline workers · high

```mermaid
flowchart TD
    A[Laptop] --> M[Persistent queue on meness]
    B[Desktop] --> M
    M --> S{Eligible worker}
    S --> C[meness]
    S --> D[auseklis]
    S --> E[laima]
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
compute submit --host auseklis --input . -- ./simulation
```

The scheduler uses a timer and a durable assignment per job.
Reconsider pending placements until dispatch. Keep uncertain assignments
on the original worker for reconciliation. The SSH VM tests both paths.
Real hardware wake, SSH credentials and live deployment are outstanding.

## 6. Power-aware computing · high

- [ ] Restrict laptop work to AC power or suspend below a battery threshold.
- [x] Monitor CPU and GPU temperature and pause at configured thresholds.
- [ ] Add hardware CPU power limits. The current quiet profile limits CPU time.
- [x] Send a Wake-on-LAN packet through a configured relay.
- [x] Integrate automatic wake with submission.
- [ ] Verify a real wake cycle.
- [ ] Track who woke a machine. Only return it to sleep after remote work if compute woke it and nobody has started using it.
- [x] Offer idle-only execution based on the local seat's logind idle hint.
- [ ] Add overnight scheduling windows.

## 7. Checkpointing and recovery · medium–high

- [ ] Preflight an early checkpoint and restore before committing days of work.
- [ ] Select a compatible backend with `--checkpoint auto` and offer `--require-checkpoint`.
- [ ] Retain multiple selectable generations and fall back on corruption.
- [ ] Verify integrity and record kernel, driver and environment compatibility.
- [ ] Adapt intervals to cost and potential lost work.
- [ ] Explore incremental images, compression for CRIU and storage quotas.
- [x] Pair DMTCP images with optional working-tree reflinks.
- [x] Detect a DMTCP checkpoint with more than one process, refuse checkpoint
  requests without waiting and explain the failure in the job log.
- [ ] Restore multi-process DMTCP jobs. Image names persist across
  checkpoints, so an exited child's image stays beside the live ones. Find
  each generation's set from DMTCP's restart script or its unique-ckpt
  plugin, pass every image to `dmtcp_restart` and pair all of them with the
  working tree. Then retire the image of a child that has since exited.
- [ ] Investigate a DMTCP hang on auseklis on 2026-12-22. A shell loop's
  forked child stalled as a periodic checkpoint began, and the job stopped
  without failing. Consider stopping periodic checkpoints once a job is
  known to be unrestorable. DMTCP 4.1.1 acknowledges `dmtcp_command
  --interval` but keeps the old interval.
- [ ] Extend filesystem consistency to CRIU.
- [ ] Wait and retry when a GPU restore needs more free VRAM.
- [ ] Verify real CUDA recovery across a guest or host reboot.
- [ ] Investigate `compute migrate 42 meness`. Move the checkpoint, files and Nix closure and validate CPU features, kernel, PIDs, external resources and GPU compatibility before restoring.

## 8. Automatic resource management · medium–high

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
| Memory pressure | Checkpoint and evict |
| Critical temperature | Suspend work |

Implemented `compute mode` choices are `unlimited`, `background`, `quiet`, `idle-only` and `disabled`.

## 9. Notifications and desktop integration · medium

- [ ] Send desktop notifications on completion, failure, worker loss and checkpoint errors.
- [ ] Add completion hooks, runtime and power statistics.
- [ ] Expose counts such as “3 running · 2 queued” in Waybar through Home Manager.
- [ ] Open an optional `compute top` TUI from Waybar with interactive job controls, resource graphs, checkpoint status and live logs across hosts.

## 10. Workload-specific conveniences · lower priority

Keep special cases in small extensions where possible.

- [ ] FFmpeg segmentation, recovery from the last complete segment, distributed encoding when appropriate, concatenation and validation.
- [ ] Discover native model checkpoints, resume training and report metrics with GPU memory admission.
- [ ] Generate 300 independent jobs with `compute sweep --param n=1,2,3 --param seed=1-100 -- ./simulation`.
