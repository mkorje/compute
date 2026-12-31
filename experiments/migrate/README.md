# Moving a job to another worker

This records what `compute migrate ID WORKER` would take, as of 2026-12-30
([#198]). It is not built, and [#199] tracks the next steps. It can work for
DMTCP jobs between workers with the same compute build and kernel, to a CPU
that has all the features of the first. The code is worth writing once a move
between two real machines with different CPUs has been tried, as
[below](#before-building-it).

## What a move carries

A checkpoint is more than its image. The files, the log and the records in
the job's directory belong to it, and the image names them by path.

`move.py` copies the queue of a paused job without its inodes or hard links,
and resumes the job from the copy in another slot. This ran on one host,
with DMTCP:

| Files | Queue's path on the target | Result |
|---|---|---|
| Paired | The same | Completed, and wrote each line once |
| Unpaired | The same | Completed, and repeated what it wrote after the checkpoint, as any unpaired restore can |
| Either | Another | Failed: the job's directory is gone |

The NixOS module puts every queue in `/var/lib/compute-queue`, so the path
holds. What else must be the same on the target:

- **Store paths:** the job's own, which `src/nix.rs` can copy only for
  `--flake`, `--package` and `--devshell`, and those of DMTCP and its plugin,
  which an equal compute build implies.
- **Kernel:** `dmtcp_restart` gives up if the layout of the kernel's vDSO
  differs from the one in the image, as it can between versions. Only the same
  kernel is safe. That also holds for a restore after a worker's own upgrade.
- **CPU features:** glibc and many libraries choose their code for the CPU as
  a program starts, and an image keeps that choice. Without a feature, the
  job dies of an illegal instruction, perhaps hours later. Each checkpoint
  records its CPU's features in `host`, so this can be checked beforehand,
  but no worker's probe reports its own yet.
- **Files outside the job:** `worker.readablePaths`, which differ between
  workers, and `/tmp`, which no restore brings back.
- **Network access**, where `worker.network.enable` allows it.

DMTCP gives processes virtual PIDs, continues their clocks from the record in
the checkpoint, and does not keep the user's number, so these can differ.

CRIU is harder. It restores the same PIDs, which can be taken on the target,
or lie above its `pid_max`. An image holds the number of the queue's user,
which the module does not fix, and compute-keeper has no capability to change
to another. A CUDA job also saw one GPU by its UUID, and restores without a
way to map it to another. So CRIU jobs should stay out of a first version.

## What compute would need

- **Handing over.** The scheduler never takes back a job that has started,
  since only its worker can know that it is not running. A move needs a new
  answer from the worker, given under the queue's lock once the job is
  paused with a checkpoint: this job will not run here again. Only then may
  the scheduler assign it elsewhere. Until the target has confirmed that its
  copy is complete, the first worker keeps its own, and both must refuse to
  run it. Today a withdrawal cleans the worker's copy at once, which would
  delete the only checkpoint. A job runs only through its link in `pending`,
  which the target has to make last. The first worker cannot just drop its
  own, since the next poll would then take the job for one that never arrived.
- **Transfer.** Workers have no keys for each other, so everything passes
  through the scheduler. Its key can already read a job's directory, but
  nothing can place a checkpoint on a worker: that needs a verb in
  `src/gate.rs`. The copy must wait until the job has stopped, since a running
  one could swap its tree for a link. The rsync flags that the gate allows drop
  absolute links, which a job may need, and send a paired image once for each
  of its names and the files once for each checkpoint. So send only the newest
  checkpoint. Images hold the job's memory, which the scheduler has not stored
  so far, and need room there and on the target.
- **Records.** Runtime, CPU time, energy, peaks, retries, faults and the
  engine choice must go along, or time limits and retries would start over.
  Delivery receipts, garbage collection roots, cores, and pending requests
  must not. A restore starts from the checkpoint alone, so a job that arrives
  must also be marked as started, or it could be withdrawn and run anew.
- **History.** Peaks and energy would mix two machines. `compute stats`
  credits the last one.
- **Checks beforehand.** The probe already reports the kernel, but would have
  to report CPU features and the compute build. A mismatch should refuse the
  move, unlike a restore on the same worker, which only notes it, as nothing
  better is left. Of the features, only those that programs use should count.

## Without it

A program that writes its own checkpoints can already move, to any CPU and
any compute build: fetch its files with `compute fetch --snapshot`, cancel it,
and submit them as the `--input` of a new job on the other worker.

## Before building it

1. Move a job by hand between two workers with the same kernel, to an older
   CPU, to see which programs survive. Start one with
   `GLIBC_TUNABLES=glibc.cpu.hwcaps=-AVX512F,-AVX2` set as well. Submit it on
   the first worker itself with `compute worker submit`, since a scheduler
   would take a delivered job without its link for an interrupted delivery,
   delete it and start it anew. Pause it with `compute worker pause ID`. Copy
   its store paths, then `/var/lib/compute-queue/ID`, and give that to the
   queue's user. Remove `pending/ID` on the first worker, so that the job
   cannot run on both, link `ID/command` to `pending/ID` on the other, and run
   `compute worker resume ID` there.
2. Decide whether the scheduler may hold images of jobs' memory.
3. Decide who starts a move: only the user, or also a worker that drains.

[#198]: https://github.com/mkorje/compute/issues/198
[#199]: https://github.com/mkorje/compute/issues/199
