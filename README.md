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
Keep that directory persistent. Completed jobs retain their images until
you remove the job directory.

Use disposable or replay-safe outputs. A restore can repeat writes, and
files are not rolled back. The foreground wrapper holds an advisory lock.
If the wrapper alone dies, check the process has stopped before resuming.
This prototype supports one checkpoint image per job. Distributed submission,
automatic recovery at boot, GPU state and filesystem snapshots are future work.
