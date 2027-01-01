# compute

> [!WARNING]
> Most of this repository, including its code, tests and documentation,
> was written by AI coding agents under the direction of one person. It
> has been tested in NixOS virtual machines and on a small home fleet. It
> has had no independent review. Read the [security model](docs/security.md)
> before you give it a machine, and expect rough edges.

compute runs long computations on the spare capacity of Linux machines you
already own. Submit a command from a laptop and close the lid. One
always-on scheduler places the job on a worker that can run it. The worker
keeps the job going through foreground work, planned reboots and power
cuts. Collect the results later.

```sh
compute nodes                                 # what each worker has free
id=$(compute submit --input . --cpus 4 --memory 8G -- ./simulate)
compute status "$id"
compute wait "$id"
compute fetch "$id" ../results
```

## What it does

- **Durable submission.** `compute submit` returns once the scheduler has
  stored the job. The scheduler holds it until a worker has the requested
  CPUs, RAM, GPU and disk, and it can wake a sleeping worker.
- **Transparent checkpoints.** Jobs are checkpointed with DMTCP, or with
  CRIU for CUDA programs. They need no changes. A planned stop takes a
  fresh checkpoint first, and a crash resumes from the last one. Each job
  tests a restore early, so a checkpoint that does not work fails within
  minutes rather than days later.
- **Background only.** Jobs run at idle CPU and I/O priority under memory
  limits. An optional monitor throttles or pauses them when the machine's
  owner needs it, and parks GPU jobs when a game or video encoder starts.
- **Sandboxed.** Each job sees a read-only system, no network and no other
  users' processes. Landlock confines its writes to its own directory.
- **Notifications.** Submit with `--notify` to hear on your desktop when a
  job ends or cannot save a checkpoint, or run any command of your own for
  each event.
- **Ordinary tools.** It is a small Rust CLI over SSH, rsync, systemd and
  Nix. Run `compute status` from anywhere you can SSH to the scheduler, or
  show `compute counts` in a status bar.

## How it works

```
 laptop ──ssh──▶ scheduler ──ssh──▶ worker (systemd queue, DMTCP/CRIU)
                     │      ──ssh──▶ worker
                     └─ holds jobs, inputs and results
```

Clients talk only to the scheduler, using a restricted SSH account. The
scheduler copies each job's inputs and Nix closure to a worker, then
collects the result when the job ends. A worker that loses contact with
the scheduler keeps running and recovering its jobs on its own. Workers
and the scheduler are configured with the NixOS module in this flake, and
clients with its Home Manager module.

## Getting started

You need NixOS on the scheduler and workers, and Nix on clients. A
minimal worker:

```nix
{
  imports = [ inputs.compute.nixosModules.default ];
  services.compute.worker = {
    enable = true;
    authorizedKeys = [ schedulerDispatchKey ];
    automatic.enable = true;
  };
}
```

[docs/setup.md](docs/setup.md) walks through the scheduler, workers and
clients, including SSH keys and the directories to persist.

## Documentation

- [Setting up a fleet](docs/setup.md): NixOS and Home Manager modules, SSH
  keys, persistence and a reference of every option
- [Running jobs](docs/jobs.md): submitting, inputs and outputs, status,
  logs, waiting, events, retries, arrays, sweeps and dependencies
- [Resources and placement](docs/resources.md): resource requests, how the
  scheduler chooses a worker, GPUs and disk space
- [Managing workers](docs/workers.md): pausing, draining and waking
  workers, and the monitor that yields to other work
- [Checkpoints and recovery](docs/checkpoints.md): DMTCP, CRIU and CUDA,
  restore tests, working-tree snapshots and Btrfs storage
- [Nix environments](docs/nix.md): running flake packages and development
  shells, signing closures and garbage collection
- [Security model](docs/security.md): who can do what, the job sandbox and
  the capabilities CRIU needs
- [Design decisions](docs/design.md): what has been settled, and why
- [Contributing](CONTRIBUTING.md): issues, changes and pull requests
- [Development](docs/development.md): how issues are sorted, where things are
  in the source, tests and virtual machine checks

`compute help` lists every command, and `compute help COMMAND` describes
one. The roadmap is in the
[issues](https://github.com/mkorje/compute/issues), and its
[milestones](https://github.com/mkorje/compute/milestones) say what comes
next.

## Status

compute is experimental and maintained for one person's machines. Only
run trusted code. Anyone who can submit a job can run code as the
worker's account on every worker. Upgrade the scheduler, workers and
clients together.
