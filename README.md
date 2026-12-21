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
GPU state and filesystem snapshots are future work.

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
compatible binaries and a persistent working directory. There is no final
checkpoint on shutdown. The example limits apply to all jobs combined.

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
The account needs journal access for logs and systemd authorization for starts.
The modules leave these permissions to the host. Each worker manages its own
declared jobs. Host selection is explicit and there is no central queue.

## Development

Use `nix develop` or review `.envrc` and run `direnv allow`. Run
`cargo clippy --offline -- -D warnings` and `nix flake check` before committing.
