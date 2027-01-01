# CUDA checkpoint experiments

Can compute recover a job whose state lives on an NVIDIA GPU? Short answer:
DMTCP cannot, but CRIU can when it holds two capabilities. These experiments
ran on a desktop (RTX 3060 Ti, driver 620.85.02, Linux 6.18, Yama
`ptrace_scope` 1) with DMTCP 4.1.1 and CRIU 4.3.1.

`counter.c` keeps its progress in device memory and verifies every element
after each step, so a bad restore is detected rather than silently wrong.
`toggle.c` calls the driver's checkpoint API (`cuCheckpointProcess*`), as
NVIDIA's cuda-checkpoint does. It moves another process's GPU state into
host memory and back. Neither program needs the CUDA toolkit.

```sh
nix run .#cuda-experiment -- 100
```

`run.py` runs the three DMTCP arms by default and exits 0 when the in-place
arm passes, which shows that the harness itself is sound. The criu arm needs
capabilities. Its docstring has the `systemd-run` command that grants them
to a transient unit running as the invoking user.

| Arm      | What happens                                           | Result |
|----------|--------------------------------------------------------|--------|
| control  | DMTCP checkpoints the live CUDA process                | The process dies during the checkpoint (`mmap failed` in `remapShmMaps`) |
| in-place | toggle suspends, DMTCP checkpoints, toggle resumes     | Passes: 29 MiB image, every step verified |
| restart  | As in-place, then kill everything and `dmtcp_restart`  | `cuCheckpointProcessRestore` fails with `CUDA_ERROR_OPERATING_SYSTEM` |
| criu     | toggle suspends, CRIU dumps and kills, CRIU restores under the same PID, toggle resumes | Passes: 175 MiB uncompressed image, every step verified |

## CRIU with scoped capabilities

The passing run gave the unit only CAP_CHECKPOINT_RESTORE and
CAP_SYS_PTRACE, with `NoNewPrivileges` and a matching bounding set. Each
process received only what it needed:

- The counter and toggle start with empty ambient and inheritable sets.
  systemd places ambient capabilities in the inheritable set too, and CRIU
  would restore that set from the image.
- `criu dump` receives both capabilities. CAP_CHECKPOINT_RESTORE alone fails
  because Yama lets a process trace only its descendants, and the job is
  CRIU's sibling.
- `criu restore --restore-detached` receives only CAP_CHECKPOINT_RESTORE.
  The job is recreated as CRIU's child, so Yama allows the restore. The
  caller is a subreaper and adopts the job when CRIU exits.
  `--restore-sibling` would need CAP_SYS_PTRACE (`Can't attach to init`).
- CRIU restores every capability set from the image without checking it
  (`restore_creds` in `criu/pie/restorer.c`). A tampered image could
  therefore hand the job whatever the restoring CRIU holds. With only
  CAP_CHECKPOINT_RESTORE, an image that asks for CAP_SYS_PTRACE fails with
  `Unable to restore capabilities`.
- `pre-resume.sh` closes the remaining gap. CRIU runs it after restoring
  credentials, while every task is still stopped. It kills the tree if any
  task holds any capability. A failing pre-resume script alone does not
  abort a restore, but the killed tasks do.

The capability handling was also tested with a CPU-only process in a user
and PID namespace, where Yama applies in the same way.

## Other findings

- While suspended, the process holds no `/dev/nvidia*` descriptors or
  mappings and no GPU memory. Resuming in place works. `compute pause --gpu`
  uses this to free the GPU for other services without killing a job. It
  needs no checkpoint at all.
- DMTCP's dlopen wrapper searches libdmtcp's RUNPATH, not the program's, so
  `dlopen("libcuda.so.1")` fails under DMTCP. `run.py` sets
  `LD_LIBRARY_PATH=/run/opengl-driver/lib`.
- The driver identifies the target process by its real PID. A toggle that
  joins the restarted DMTCP computation passes the old PID, and the driver
  finds no `/proc/<old pid>/task`. A toggle outside DMTCP passes the new PID
  and gets `CUDA_ERROR_NOT_INITIALIZED`.
- The original PID does not rescue DMTCP. Both phases ran in unprivileged
  PID namespaces (`unshare -Urpf --mount-proc`). Writing
  `/proc/sys/kernel/ns_last_pid` placed the restored counter on its original
  PID, but the driver still answered `CUDA_ERROR_NOT_INITIALIZED`. In four of
  five such attempts the namespace stalled before the driver could be
  queried. That cause was not isolated.
- CRIU without real capabilities cannot recover the job. In a user namespace
  it dumps the suspended counter, but restoring the original PID needs
  CAP_CHECKPOINT_RESTORE in the initial user namespace. Inside a new PID
  namespace the dump fails on shared anonymous mappings, which the driver
  keeps even while suspended.
- CRIU must not inherit a terminal on the job's stdin. It refuses to dump a
  pseudo-terminal slave without its master.
- CRIU's CUDA plugin was not used (`--libdir /var/empty`). It runs NVIDIA's
  cuda-checkpoint binary, and toggle does the same work explicitly.

## Integration

compute now follows this route for jobs submitted with `--criu` to a
worker with `services.compute.worker.criu.enable`. Run the `compute` arm to drive
the real queue with the counter, through a periodic checkpoint, a kill and
a restore. Grant the capabilities of the `criu` arm, and the two that
compute-keeper uses to continue the job's clocks:

```sh
nix build .#cuda-experiment --out-link result-cuda
caps="CAP_CHECKPOINT_RESTORE CAP_SYS_PTRACE CAP_SYS_ADMIN CAP_SYS_TIME"
sudo systemd-run --uid="$USER" --pipe --wait --collect --same-dir \
  -p NoNewPrivileges=yes -p ProtectProc=invisible \
  -p AmbientCapabilities="$caps" -p CapabilityBoundingSet="$caps" \
  "$PWD/result-cuda/bin/cuda-experiment" 100 criu pause compute
```

`ProtectProc=invisible` matches the worker service. libcuda names its
threads by writing `/proc/self/task/TID/comm` and ignores a failure, and
the driver's checkpoint API finds a process's CUDA state through those
threads. With `/proc` read-only, as in a compute job between 2026-12-22
and 2026-12-24, the driver reports the job as not using CUDA, and a pause
releases nothing. compute lets a job write `/proc` only where `/proc`
hides the processes it cannot trace.

On that desktop both arms passed. In the compute arm the job held no
capabilities. The queue stopped it after 31 of 100 steps, as ExecStop
would. The drain was then killed and restarted, and compute restored the
job from its last CRIU checkpoint. The job completed and printed every
step exactly once.

On 2026-12-24 the criu, pause and compute arms passed again on the desktop
with the command above. compute-keeper held the capabilities, and the
warden in the job's Landlock domain ran the CUDA helper and the restore.
The queue stopped the counter after 32 steps, and the restored job
continued its clocks in a time namespace and printed all 100 steps once.
Later that day all three arms passed again with compute's patched CRIU,
which opens directories it only resolves paths from with `O_PATH`, and
with the warden in the narrower domain that cannot write the job's
records. The CRIU image was 175.2 MiB, and the compute arm again
restored all 100 steps after a stop at 32.

Integrating it found more constraints:

- CRIU dumps whole sessions, so the job leads its own.
- systemd's `PrivateDevices` installs a seccomp filter, and CRIU cannot
  suspend seccomp without CAP_SYS_ADMIN. A CRIU worker uses
  `DevicePolicy=closed` instead, which keeps the device restriction.
- A restore reuses the job's PIDs, which a fresh boot hands out again.
  compute starts the job high in the PID range.
- The Nix linker wrapper drops runpaths outside the store, so the helper
  that calls the CUDA driver adds /run/opengl-driver/lib with patchelf.
- Unprivileged namespaces were not enough. In a user namespace alone,
  CRIU cannot choose PIDs. With a PID namespace as well, the dump of the
  CUDA counter failed on shared memory.

## What remains

The CRIU route works for a single CUDA process. A worker that offers it
must grant the queue service these two capabilities, and the two that
continue a restored job's clocks, so it is opt-in per worker and per job.
The residual risk is CRIU's dump, which holds CAP_SYS_PTRACE while it
parses state from the job it is dumping.

Both GPU runs restored within one boot, from a transient unit rather than
the worker service. A GPU restore after a real reboot is untested.

## In-memory pause

Run the `pause` arm as in the command above. It needs no capabilities,
only `ProtectProc=invisible`. This arm uses the CRIU supervisor with an hour-long dump interval. It
requires the driver's checkpoint API but performs no CRIU dump. While the
counter is stopped, the test inspects its device mappings and descriptors.
Querying the stopped process with cuCheckpointProcessGetState can hang.

On the desktop the RTX 3060 Ti released its devices and completed all 100
steps without capabilities. The separate `--no-checkpoint` path also
completed a 65-step counter. See [docs/development.md](../../docs/development.md#gpu-hardware) for the
two VM variants. A reboot with actual NVIDIA hardware still requires passthrough.
