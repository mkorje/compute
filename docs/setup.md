# Setting up a fleet

A fleet has one scheduler, any number of workers and any number of
clients. One machine can be both the scheduler and a worker. Use the same
flake revision everywhere.

Import `inputs.compute.nixosModules.default` on the scheduler and each
worker. Enable OpenSSH, let the relevant accounts through any SSH
allowlist and open the firewall separately. The module creates system
accounts with login shells. Grant access only to trusted people, and run
only trusted code. See the [security model](security.md).

## Workers

On each worker, including the scheduler if it should run jobs too:

```nix
services.compute.worker = {
  enable = true;
  authorizedKeys = [ dispatchPublicKey ];
  automatic.enable = true;
};
```

`authorizedKeys` holds the scheduler's dispatch key. Give public keys as
single lines without a trailing newline. sshd ignores
`~/.ssh/authorized_keys` for the `compute-worker` and `compute-scheduler`
accounts, so only these options grant a login. Neither key opens a shell.
Each runs only the compute commands its peer needs, rsync limited to
uploads and results, and the Nix daemon for closure transfers.

`automatic.enable` turns on the monitor that yields to other work. Its
defaults suit most machines. See [managing workers](workers.md). Enable
`criu.enable` and `gpu.enable` for GPU jobs, as
[checkpoints and recovery](checkpoints.md#gpu-jobs-and-criu) describes.

## The scheduler

```nix
services.compute.scheduler = {
  enable = true;
  authorizedKeys = [ laptopPublicKey desktopPublicKey ];
  identityFile = "/etc/ssh/compute_dispatch_key";
  workers = {
    server = { local = true; publicKey = serverHostKey; };
    desktop = {
      hostName = "desktop.local";
      publicKey = desktopHostKey;
      wake = { mac = "02:00:00:00:00:02"; broadcast = "192.168.1.255"; };
    };
  };
};
```

`authorizedKeys` lists the clients' keys. Each worker entry pins the
worker's SSH host key. A `local` worker is reached by SSH to 127.0.0.1,
through the same delivery protocol as a remote one. Leave it out for a
dedicated scheduler. Workers default to port 22 and user
`compute-worker`.

Like an OpenSSH host key, the dispatch key in `identityFile` is generated
at boot if it is missing, with type `identityType` (ed25519 by default). It
is then owned by `compute-scheduler` with mode 0400. Keep it outside the
store, on persistent storage, in a directory that account can traverse.
Root must own that directory and every one above it, and only root may
write to them, or the key is refused. Authorize the public half, from
`identityFile.pub`, on each worker. The module writes a dedicated SSH
configuration for the scheduler's probes, transfers and Nix copies, so it
never needs a forwarded agent.

For a Wake-on-LAN target, set `wake` to the worker's Ethernet MAC and the
IPv4 broadcast address of its network. The scheduler must be on that
network.

## Clients

Choose an SSH alias for the scheduler's account. Home Manager installs the
CLI and sets `COMPUTE_SCHEDULER`. Configure SSH itself separately,
including the login identity, host verification and connection sharing.

```nix
{
  imports = [ inputs.compute.homeModules.default ];
  programs.compute = {
    enable = true;
    scheduler = "compute-server";
  };

  programs.ssh.enable = true;
  programs.ssh.settings.compute-server = {
    HostName = "server.example.org";
    User = "compute-scheduler";
    IdentityFile = "~/.ssh/compute-client";
    IdentitiesOnly = true;
  };
}
```

Without Home Manager, install the package and set `COMPUTE_SCHEDULER` to
the alias yourself. SSH, rsync and Nix all use it. Clients keep no worker
inventory.

A hardware key can authenticate interactive commands. Without a shared
connection already open, noninteractive tools may fail to prompt, so with
SSH multiplexing enabled, run `compute status` first to open one. Once
submit has printed an ID, the scheduler uses its own dispatch key and the
client can disconnect.

A service that runs [`compute events --exec`](jobs.md#events-and-notifications)
has nobody there to touch a hardware key or type a passphrase, and it never
shares another command's connection. Give it a key of its own on the client,
such as one from `ssh-keygen -t ed25519 -N "" -f ~/.ssh/compute-events`, and
list its public half in `scheduler.eventKeys`. That key can read events and
[count jobs](jobs.md#counts-for-a-status-bar), and nothing else. Add an SSH alias that uses it:

```nix
programs.ssh.settings.compute-events = {
  HostName = "server.example.org";
  User = "compute-scheduler";
  IdentityFile = "~/.ssh/compute-events";
  IdentitiesOnly = true;
};
```

`COMPUTE_SCHEDULER=compute-events compute events --exec COMMAND` then
follows events unattended. A client key that needs nobody present works as
well.

### Desktop notifications

```nix
programs.compute.notifications = {
  enable = true;
  scheduler = "compute-events";
};
```

This shows a notification when a job submitted with `--notify` ends or has
a checkpoint error, and when a worker that holds one is lost or back. A user service runs
`compute events --exec` during the graphical session, with a script around
`notify-send`. Any daemon for the desktop notification specification, such
as mako or dunst, shows the result. Failures have critical urgency, which
most daemons keep on screen until dismissed. What happened while you were
logged out or asleep follows once you are back.

The icons are `dialog-information`, `dialog-warning` for a lost worker or a
checkpoint error, and `dialog-error`, which icon themes provide under these names. mako shows
them only if its `icon-path` names a theme's directory.

`notifications.scheduler` is the SSH alias to use, by default the client's
own. `notifications.command` replaces the script, for example to send
events to a phone, and runs for every event, marked or not. The session
must start systemd's `graphical-session.target`, as Home Manager's
compositor modules and UWSM do. `journalctl --user -u
compute-notifications` tells why nothing arrives.

## Persistent state

On machines with an ephemeral root, persist these directories, each with
mode 0700 unless shown, and the given owner and group:

| Role | Directory | Account |
|---|---|---|
| Scheduler | /var/lib/compute-scheduler | compute-scheduler |
| Worker | /var/lib/compute-queue | compute-worker |
| Worker that returns to sleep | /var/lib/compute-power, mode 0755 | root |

A machine with both roles needs both. The worker cannot read the dispatch
key or the scheduler's state. The scheduler keeps submitted inputs and
collected results, which share the files that a job left unchanged.
Budget disk for both, and on workers for each job's working tree and
checkpoints. See [disk space](resources.md#disk-space).

A client that follows events keeps its place in
`~/.local/state/compute/events`. Without it, the client starts again with
events from then on.

## Option reference

All options live under `services.compute`. The monitor's options are
described in [managing workers](workers.md#automatic-resource-management).

| Option | Default | Meaning |
|---|---|---|
| `worker.enable` | false | Run the persistent worker queue |
| `worker.authorizedKeys` | `[ ]` | Scheduler dispatch keys allowed to log in |
| `worker.user`, `worker.createUser` | `compute-worker`, true | The worker's account, and whether the module creates it |
| `worker.maxJobs` | 16 | Most CPU jobs that run at once, each in its own service |
| `worker.gpu.enable` | false | Let a dedicated service open NVIDIA devices for GPU jobs |
| `worker.criu.enable` | false | Allow CRIU checkpoints, which GPU jobs need |
| `worker.network.enable` | false | Give jobs the host's network instead of loopback only |
| `worker.readablePaths` | `[ ]` | Host paths that jobs may read, such as `/srv/datasets` |
| `worker.snapshotWork` | true | Pair each checkpoint with a snapshot of the job's files |
| `worker.storage.backend` | `"auto"` | `"btrfs"`, `"reflink"` or `"copy"` for job trees |
| `worker.storage.quota` | null | Limit for an existing Btrfs quota group |
| `worker.retention` | null | Remove finished jobs older than this, such as `"30d"` |
| `worker.returnToSleep.enable` | false | [Return a worker that compute woke](workers.md#returning-to-sleep) to the state it left |
| `worker.returnToSleep.sleep`, `.hibernate`, `.poweroff` | 600, 1800, 3600 | Seconds without work before each return |
| `worker.rebootForUpdates.enable` | false | [Reboot the worker](workers.md#rebooting-for-updates) when an installed update needs it and its jobs allow it |
| `worker.rebootForUpdates.deadline` | null | How long the reboot waits for jobs without checkpoints, such as `"4h"` |
| `worker.automatic.*` | | The [resource monitor](workers.md#automatic-resource-management) |
| `memoryHigh`, `memoryMax` | 40%, 50% (80%, 90% with the monitor) | Limits shared by all jobs in compute.slice |
| `storage.reserveMiB` | null (5%, 64 MiB to 8 GiB) | Free space to keep on each filesystem compute writes |
| `storage.reserveMiBAt` | `{ }` | Other margins for what lies below given directories, such as `{ "/nix" = 20480; }` |
| `scheduler.enable` | false | Run the scheduler |
| `scheduler.authorizedKeys` | `[ ]` | Client keys allowed to log in |
| `scheduler.eventKeys` | `[ ]` | Keys that can only read [events](jobs.md#events-and-notifications) and [counts](jobs.md#counts-for-a-status-bar) |
| `scheduler.identityFile` | | The dispatch key, generated if missing |
| `scheduler.identityType` | `"ed25519"` | Key type for a generated dispatch key |
| `scheduler.placement` | `"spread"` | Whether to [spread jobs or pack them](resources.md#spreading-or-packing-jobs) |
| `scheduler.workers.NAME` | | `hostName`, `port`, `user`, `local`, `publicKey` and `wake` for each worker |
| `package` | this flake's | The compute package |

The Home Manager module's options live under `programs.compute`.

| Option | Default | Meaning |
|---|---|---|
| `enable` | false | Install the client and set `COMPUTE_SCHEDULER` |
| `scheduler` | | The SSH alias of the scheduler |
| `notifications.enable` | false | Show [desktop notifications](#desktop-notifications) |
| `notifications.scheduler` | `scheduler` | The SSH alias to follow events through |
| `notifications.command` | a `notify-send` script | Program and arguments to run for every event |

## Upgrading

Upgrade clients, the scheduler and workers together, since the commands
they send each other change between versions. A switch that restarts a
worker's queue checkpoints its jobs first, as any planned stop does, and
they resume under the new build. Each checkpoint records the build that
wrote it, and a restore notes in the job's log what has changed since.
To avoid restoring across an upgrade at all, `compute drain WORKER` first
and upgrade once the worker has finished its jobs.

A new kernel only runs after a reboot. A worker can
[reboot by itself](workers.md#rebooting-for-updates) once its jobs allow it.
