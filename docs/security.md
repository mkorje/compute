# Security model

compute is built for one person or a small trusted group running their
own code on their own machines. It limits what a buggy or runaway job can
damage. It is not designed to contain a hostile user.

## Reporting a security problem

Report it [privately on GitHub](https://github.com/mkorje/compute/security/advisories/new),
not in a public issue or pull request. Say which revision of compute you run,
what someone needs in order to use the problem, such as a client key or a
running job, and what they gain.

## Who can do what

| Holder | Can |
|---|---|
| A client key in `scheduler.authorizedKeys` | Submit jobs, which run arbitrary code as the worker account on every worker, and control or delete any job |
| A key in `scheduler.eventKeys` | Read the scheduler's events, which describe jobs and workers, count its unfinished jobs, and nothing else |
| The scheduler's dispatch key | Deliver, control and collect jobs, and copy Nix closures, on every worker that lists it |
| A running job | Write only inside its own directory, as below |

The module creates two dedicated accounts, `compute-scheduler` and
`compute-worker`. sshd reads their authorized keys only from the module's
options, never from their home directories, which jobs and transfers can
write. Every key has OpenSSH's `restrict` option and a forced command,
`compute ssh-gate`, which runs only the compute commands, rsync paths and
`nix-daemon --stdio` that its holder needs. It also checks the action, such
as `status` in `compute scheduler status`. None opens a shell, and
arguments travel as data rather than through one.

Store paths copied to the scheduler and workers must still satisfy their
Nix trust policy, which compute leaves alone. See
[signing](nix.md#signing-locally-built-closures).

## The job sandbox

Each worker service starts from an empty, read-only root directory. It
holds only the Nix store, `/etc`, the system profile, `/bin`, `/usr/bin`,
the queue, a private `/tmp` and `/var/tmp`, `/dev`, `/proc` and `/sys`, the
monitor's state and, for GPU jobs, the graphics driver. Home directories,
data disks, secrets under `/run` and the Nix daemon's socket are absent,
so a job cannot start builds outside its own limits. List worker paths
that jobs may read in `worker.readablePaths`. A symlink in a listed path
leads nowhere unless its target is listed too. Jobs see no other users'
processes.

Jobs have no network. Each worker service has a private network namespace
with only a loopback interface, so a job can reach neither the local
network, the internet nor services listening on the worker. Set
`worker.network.enable` for jobs that need the host's network.

Jobs run as the worker account, which also owns the queue, every other
job and the job's own cgroup. So compute starts each job under a
[Landlock](https://docs.kernel.org/userspace-api/landlock.html) ruleset
that allows writes only inside its working and home directories, its
progress file, the service's runtime directory, its private `/tmp` and
`/var/tmp`, and `/dev`. A checkpointed job also shares its log and its
checkpoint engine's state with the engine. Only compute's supervisor
writes the rest of the job's directory, such as the record of its command
and resources. A job cannot change the queue's markers, other jobs, its
own records and limits, or the `/proc` settings of processes outside its
Landlock domain. Since Linux 6.12 it also cannot signal processes
outside that domain, such as the queue's supervisor. Landlock blocks
reading, executing and listing other jobs' files, though file metadata
may still be visible. It does not keep a job from connecting to a Unix
socket by its path, so the one where a DMTCP job asks for a copy of its
files answers only that job's own processes.

A job may write `/proc` entries inside its own domain only because the
worker hides every other process there. The NVIDIA driver needs that to
park a CUDA job. Workers need a kernel with Landlock enabled, as NixOS
kernels are by default. Elsewhere jobs fail to start.

Workers avoid systemd options that install a seccomp filter, since CRIU
cannot checkpoint a process under one.

Linux lets only root read the processors' energy counters, since quick
readings can reveal what other programs compute. For the [energy
figures](workers.md#energy) the module lets the group `compute-energy` read
them, which by default only the monitor's service has. Jobs run as the same
user, but not in that group. They can only see the monitor's averages over
about a second.

Only root may change the processors' power limits, so the [CPU power
limit](workers.md#cpu-power) has a root service of its own, without
capabilities or access to the network. It is also in that group, which then
lets it read the monitor's state. That state belongs to the user that runs
jobs, so it only decides when the configured limit applies.

## CRIU and capabilities

`worker.criu.enable` gives the queue service CAP_CHECKPOINT_RESTORE,
CAP_SYS_PTRACE, CAP_SYS_ADMIN and CAP_SYS_TIME. Only compute-keeper, a
small program that starts the queue's supervisor, keeps them. The
supervisor, the jobs and every other compute process clear them at
startup, so a bug in compute itself cannot reach them.

For each CRIU job the keeper starts a warden inside the job's cgroup and
Landlock domain, which starts, dumps and restores the job and passes the
first two capabilities to CRIU alone. CRIU must share the job's domain,
since Landlock allows tracing only into the same or a nested domain. The
job cannot trace the warden, which holds capabilities the job lacks. The
job's supervisor runs in a domain of its own, so the warden also signals
the job and moves its GPU state for it. Restores run without
CAP_SYS_PTRACE. CAP_SYS_ADMIN and CAP_SYS_TIME serve only to start a
restore's warden in a time namespace that continues the job's clocks,
and wardens drop them.

A job can edit its own records, so the warden dumps only its own child,
and compute refuses a job whose records disagree on whether it uses CRIU.
CRIU restores the capabilities recorded in an image, so the keeper kills
any restored process that holds one.

A bug in the warden or in CRIU's dump could still expose CAP_SYS_PTRACE to
a hostile job, and a bug in the keeper all four capabilities. As with the
rest of the queue, run only trusted code. The reasoning and experiments
are in [experiments/cuda](../experiments/cuda/README.md).

## Files shared with local users

A worker takes copies of inputs from any user on its own host through the
socket `/run/compute-offer`, so that a job submitted there need not receive
its input over the network. The client passes files that it has opened
itself, and the worker's account gains no other access to the user's files.
A copy waits under a random name that only its client and the scheduler
know, and rsync compares its checksums with the scheduler's copy before a
job uses it, so a user cannot change another's input. A user could fill up
to a quarter of the queue's free space until the copies are dropped.

Through the same socket a worker hands a result to a client on its host
that fetches it. The client must name a grant that works once, which the
worker issues at the scheduler's request and only a client of the scheduler
can ask for. It never appears in a command line, where other users could
read it. The client compares the files with the scheduler's copy.

Set `systemd.sockets.compute-offer.enable = false` to turn both off.

With each input a client sends the scheduler a hash of its host's name and
the directory's path, so that the scheduler can find earlier inputs from the
same place.

Local users can also read how many bytes each transfer to the host has yet
to receive, in `/run/compute-transfers`.

## Data on disk

Job directories have mode 0700 and belong to the worker account. The
scheduler keeps each job's inputs and results under
`/var/lib/compute-scheduler`, which the worker cannot read, until the job
is cleaned. The dispatch key is refused unless root owns every directory
above it.
