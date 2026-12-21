# CUDA checkpoint experiments

Can compute recover a job whose state lives on an NVIDIA GPU? Short answer:
not without root. These experiments ran on auseklis (RTX 3060 Ti, driver
620.85.02, Linux 6.18) with DMTCP 4.1.1 and CRIU 4.3.1, as an ordinary user.

`counter.c` keeps its progress in device memory and verifies every element
after each step, so a bad restore is detected rather than silently wrong.
`toggle.c` calls the driver's checkpoint API (`cuCheckpointProcess*`), as
NVIDIA's cuda-checkpoint does. It moves another process's GPU state into
host memory and back. Neither program needs the CUDA toolkit.

```sh
nix run .#cuda-experiment -- 100
```

`run.py` runs three arms. It exits 0 when the in-place arm passes, which
shows that the harness itself is sound.

| Arm      | What happens                                           | Result |
|----------|--------------------------------------------------------|--------|
| control  | DMTCP checkpoints the live CUDA process                | The process dies during the checkpoint (`mmap failed` in `remapShmMaps`) |
| in-place | toggle suspends, DMTCP checkpoints, toggle resumes     | Passes: 29 MiB image, every step verified |
| restart  | As in-place, then kill everything and `dmtcp_restart`  | `cuCheckpointProcessRestore` fails with `CUDA_ERROR_OPERATING_SYSTEM` |

## Findings

- While suspended, the process holds no `/dev/nvidia*` descriptors or
  mappings and no GPU memory. Resuming in place works. A future pause could
  use this to free the GPU for Frigate or AI services without killing a job.
  It needs no checkpoint at all.
- DMTCP's dlopen wrapper searches libdmtcp's RUNPATH, not the program's, so
  `dlopen("libcuda.so.1")` fails under DMTCP. `run.py` sets
  `LD_LIBRARY_PATH=/run/opengl-driver/lib`.
- The driver identifies the target process by its real PID. A toggle that
  joins the restarted computation passes the old PID, and the driver finds
  no `/proc/<old pid>/task`. A toggle outside DMTCP passes the new PID and
  gets `CUDA_ERROR_NOT_INITIALIZED`.
- The original PID does not help either. Both phases ran in unprivileged PID
  namespaces (`unshare -Urpf --mount-proc`). Writing
  `/proc/sys/kernel/ns_last_pid` placed the restored counter on its original
  PID, but the driver still answered `CUDA_ERROR_NOT_INITIALIZED`. The restored
  counter blocked in a futex. In four of five such attempts the namespace
  stalled before the driver could be queried. That cause was not isolated.
- Unprivileged CRIU cannot dump the process. In a user, PID and network
  namespace with loopback up, CRIU dumps private memory. It fails on any
  shared anonymous mapping, because reading `/proc/PID/map_files` needs
  CAP_CHECKPOINT_RESTORE in the initial user namespace. The driver keeps
  several shared `/dev/zero` mappings even while suspended. A plain Python
  process with one `MAP_SHARED` page reproduces the failure without a GPU.
  CRIU's CUDA plugin was not loaded, because toggle had already suspended
  the GPU state.

## What remains

NVIDIA supports CRIU with its cuda-checkpoint plugin. That route needs CRIU
as root, or wrapped with CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE (plus
CAP_NET_ADMIN for TCP). It was not tried. It would add privileged
checkpointing to a worker and would replace DMTCP for GPU jobs. Decide that
together with the owner of the worker. Until then, workers keep
`PrivateDevices`, and GPU jobs are not checkpointed.
