# Working on compute

Read README.md and docs/ for usage, docs/design.md for what has been
decided, and [CONTRIBUTING.md](CONTRIBUTING.md) before you change anything.
It has the rules for pull requests, commits, tests, dependencies and the
documentation to update, which hold for you too. Then check
`git status --short` and `git log -6 --oneline`.

If AGENTS.local.md or TODO.local.md exists, read it too. Git ignores both.
They hold what applies to one person's machines and habits, such as host
names, how to deploy and what has run on real hardware. Keep such notes
there and out of the repository, which should suit any fleet.

- Give an issue that you open a type and an area label, as
  [docs/development.md](docs/development.md#issues) describes.
- GitHub Actions runs the checks on each pull request, so read the result
  there rather than run them yourself. If you do run one, read
  [docs/development.md](docs/development.md#checks) first. Some take long, and
  some mislead with a shared build directory or an edited tree.
- Ask before suspending, rebooting or deploying to a real machine, and
  before commands that reach a whole fleet, such as `compute pause`
  without --host. If COMPUTE_SCHEDULER is set in your shell, a development
  build talks to that scheduler and can queue real jobs, so set it to
  something invalid first.

## How the code keeps to the design

### Client and scheduler

- src/client.rs and src/transfer.rs handle client SSH and rsync. Preserve
  argument boundaries. Submission uses a length-prefixed payload. Clients
  use COMPUTE_SCHEDULER only. All submissions print a scheduler ID, and
  --host is a placement constraint.
- src/help.rs holds a help page for each user command. Give every new
  command or option one, since `compute help` lists only those pages.
- A command that changes something finishes its work even if nobody reads its
  output any more, as with `| head -1`. src/main.rs therefore replaces
  `println!` and its like for every module. Where such a command writes to
  standard output in another way, ignore a broken pipe too.
- src/gate.rs is the forced command for client and dispatch keys. It runs
  only the compute commands, rsync server paths and nix-daemon --stdio that
  the peer uses, without a shell. It lists the actions of `scheduler`,
  `worker` and `worker-control` for each role, so extend it with any new
  remote command or action. Keys in scheduler.eventKeys have a role that can
  only read events and counts, since they lie unprotected on clients.
- CodeQL learns from .github/codeql/extensions which functions take input
  from another host, a local user or a job, and which checks make it safe.
  Update it with them, as docs/development.md#code-scanning describes, and
  check such input before it becomes part of a path or a command.
- src/batch.rs expands arrays and resolves dependencies on the scheduler.
  Hold its lock while listing jobs for dispatch, staging a submission or
  removing results. A journal protects against dispatching a partial
  batch. The needs marker pins prerequisite results until the scheduler
  accepts them. Array elements are ordinary independent jobs afterwards.
  src/params.rs turns a sweep's parameters into each element's command and
  description there, so that workers need to know nothing of them.
- src/scheduler.rs handles durable dispatch. The scheduler owns
  /var/lib/compute-scheduler, which its sandboxed compute-dispatch.service
  can write besides only its claims in /run/compute-transfers. Workers on the
  same host also use receipt-checked SSH under a separate account.
- src/history.rs keeps what the last completed runs of each command used, in
  files that outlive the jobs, and fills in what a job without --cpus or
  --memory is expected to use when it is placed. Workers from before this
  refuse a submission that says so, or that has --alone, so send either only
  to those whose probe reports `expects`. Learn CPU use only from runs
  without --cpus that got the CPU time they wanted. Any other would hold
  later ones down for good. VRAM is learned apart from memory, only to keep
  room for parking it, and only sent to workers that report `expects_vram`.
  src/sweep.rs says when runs of commands that differ only in numbers tell
  the size of another. Keep that strict: a small run must not put a large job
  beside others.
- src/footprint.rs measures what a completed job's files took on disk, for
  `history` to expect of later runs. It asks the filesystem where the data
  lies, so that what checkpoints share with the working tree counts once.
  Expected disk space follows the rules for an expected size: it keeps space
  beside other jobs, but never a job off an idle worker. A thread of the
  drain notes what a running job has written, so that it does not count
  twice. A worker keeps the expectation in a file beside the job's command,
  since a drain from before an upgrade reads the commands of all queued jobs.
- A worker's load report counts for nothing if any field that the scheduler
  knows is malformed, since the rest may be wrong too. It ignores fields that
  it does not know, so report something new in a field of its own rather than
  in new values of an old one. FIELDS and OPTIONAL_FIELDS in src/select.rs
  list them for both ends.
- The scheduler holds jobs until a worker probed by src/select.rs can
  start them. Never reassign a job with an assignment record, unless the
  worker reports it withdrawn: while draining, after failed starts, or at
  the scheduler's request once another worker could start it. The worker
  removes an unstarted job from its queue under the pending lock before
  answering a poll, and the scheduler clears the assignment only after
  that answer. A job held for five minutes reserves a worker by counting
  its request there in each pass. A later job may use what is kept only if
  its time limit ends before those of running jobs free enough. A running
  job without a limit never counts as ending, so the holder's start can
  only move earlier as short jobs come and go. Its files outlast it, so it
  never takes disk space that is kept.
- A result that its worker cannot read as a whole ends its job after three
  attempts over two minutes, or it would never end. Only what rsync says of
  its sender and of long paths counts: trouble on the scheduler, such as a
  full disk, must not cost a job its files. What did arrive becomes the
  result, and a completed job then fails.
- A worker voids a delivery that never reached its queue, under the
  pending lock, only when its staged input or a partial copy proves the
  delivery came. Otherwise a lost receipt requires investigation. The SSH
  VM covers loss of connectivity before and after dispatch, interrupted
  deliveries, lost withdrawal answers and central result collection.
- `clean ID` waits for the worker to acknowledge collection, then asks it
  to remove its copy. With --release-input the scheduler drops its input
  copy once the worker reports the job running. A retry or fork copies them
  back from the worker's kept inputs, into a fresh upload that is placed like
  any other. The delivery names their origin, so that a worker with native
  workspaces keeps them until a day after collection. Under pressure they go
  last, and only once nothing else is left to remove. The gate holds the
  upload lock while it sends them, which keeps reclaim away.
- Array elements, forks and retries record the job whose original inputs
  they copy. A worker keeps the first copy it receives of an origin's
  inputs, and the scheduler asks it to stage that before sending them
  again. Copies appear whole by rename and are renamed away before
  removal, so a kept tree is never partial.
- src/offer.rs hands a client's input to the worker on its own host while
  it uploads, over /run/compute-offer. The client passes open files, so
  the worker's account needs no access to its directories. The offer only
  saves a transfer, and the scheduler's copy stays the job's input: the
  worker renames the offer to the upload's key, so that no other upload
  can link its files, and rsync links those whose checksums match.
- The scheduler keeps with each upload a hash of the host and directory that
  it came from. Never change how that is made, or every directory seems new
  and crosses the network whole again. When it is asked for space for
  another one from there, it sets the inputs of the last such job aside as
  if they had been offered, and says so in its answer. These are links, so
  rsync shares unchanged files between jobs, whose trees nobody changes in
  place. scheduler::hold syncs them. It asks a worker the same with the
  origin of the last such job, whose inputs the worker may still keep. There
  a job may change its files, so the worker sets a copy aside.
- A fetch reverses this when the job ran on the client's host: the worker
  passes the open files of its result, and the client copies them for rsync
  to check against the scheduler's. The worker's copy may be partial, since
  reclaim can be interrupted, so never use it unchecked. Any local user can
  reach the socket, so the client names a one-time grant that comes from the
  worker through the scheduler. Pass it on standard output and the socket
  only. The delivery receipt cannot serve, since `ps` shows it.
- `fetch --input` copies matching files from the user's directory rather
  than linking them, since the user may edit either copy in place.
- Collected trees share unchanged files with the scheduler's copy of the
  inputs through hard links, or on native Btrfs with a reflinked copy of it
  that is made for the transfer, so never change either in place. rsync
  compares checksums, since a job can keep a file's size and time. It does
  not sync links, so transfer::pull syncs the filesystem before the result
  is published. A worker whose gate predates this refuses checksums, and
  the scheduler then copies everything.
- The disk check before that asks the worker for only the files whose ctime
  is no older than the job's command, which the queue writes once the
  inputs are in place. That is an estimate, and receive enforces the
  reserve during the transfer.
- src/events.rs records what happened to jobs and workers, in files that
  outlive the jobs. Their names are times that never go back, so a reader
  needs only the last one it saw. Record an event before marking it recorded,
  and an array's before its last element's mark, so that a crash can repeat
  an event but not lose one. Dispatch passes record them, and `cancel` does
  for a job that no worker has, so hold the lock on them from looking at an
  array's other elements to that mark. Whatever ends a job on the scheduler
  publishes its result and then calls scheduler::close, and the next pass
  does the rest if it gets no further.
- src/faults.rs passes on what goes wrong with a job's checkpoints while the
  job runs on. Only the drain records it. A supervisor cannot write the
  job's records once confined, and ExecStop must not follow the links that a
  job can plant, so both leave it in the unit's runtime directory. A busy
  DMTCP is no error. Errors that follow each other form a run that keeps the
  time of its first, and the scheduler announces each run once. Checkpoints
  that fail now and then must not flood anyone, nor hide it when they later
  fail for good. A job that cannot start again begins a run of its own each
  time, and neither kind hides the other. An array goes by how many of its
  elements' checkpoints fail, so that neither one that always fails nor one
  that ended hides it when the others begin to.
- The scheduler asks for them with more arguments to queue-poll, which
  workers have always ignored if they do not know them. An answer without
  those arguments must stay as it was, since an older scheduler takes all of
  it for the job's state, or knows no other word than `fault`.
- `compute events --exec` runs its command on the client only. Refuse it on
  the scheduler, where a client key would gain a shell. compute stays
  unaware of what the command does, such as showing a notification.
- src/counts.rs prints what a status bar shows, and knows of no particular
  bar. It reads the states that dispatch passes last recorded, and asks no
  worker. A follower must never leave old numbers standing: it says so when
  its connection is lost.
- A client's connection for either opts out of SSH multiplexing, since it
  can use a key of its own that other commands could not share, and of
  prompts. The client refuses field names other than lower-case letters,
  since they become variable names.
- src/top.rs draws what src/top/feed.rs sends: a report every two seconds from
  each worker to the scheduler, and from there to the client, over connections
  that stay open. Its lines have named fields, so add to them and never change
  one's meaning. The scheduler lets go of a worker that would otherwise return
  to sleep. Clean whatever a job wrote before it reaches the terminal.
- extensions/ holds programs for one kind of job, each a package of its own.
  They get by with what every job has, such as its array index and
  `COMPUTE_PROGRESS`, so compute's own code must not know of any.
- compute-dispatch-keygen.service creates a missing dispatch key as root
  and keeps it owned by compute-scheduler with mode 0400. Its chown
  follows symlinks, so it refuses directories that anyone but root can
  change.

### The worker's queue

- src/queue.rs owns a persistent queue per host. A systemd path unit
  watches pending links. Publish results before unlinking. Keep
  uncheckpointed jobs from replaying after an interruption, unless they
  were submitted with --rerun. Jobs are trusted commands and run as the
  queue's own account.
- The parts of the queue are in src/queue/. drain.rs claims, prepares, runs
  and watches jobs, admit.rs decides what may start, pause.rs pauses, parks
  and freezes a running job, evict.rs chooses jobs that make way when memory
  runs short, and sandbox.rs says what each process of a job may write. What
  other modules share, such as `publish` and `open_job_file`, stays in
  src/queue.rs, with the submission and the user's controls.
- src/rerun.rs counts the interruptions of a --rerun job, whose submitter
  says that it goes on from its own files, and ends one that keeps bringing
  its worker down. ExecStop marks a planned stop, which counts for nothing.
  systemd runs it after a crash of the drain too, but then sets no MAINPID.
  A --rerun job takes no checkpoints of ours, and only an interruption
  reruns it: never stop one to free memory, since that loses its work since
  its last save. Workers from before refuse the field, so send it only to
  those whose probe reports `reruns`, and keep it out of the command that a
  worker stores. A drain from before an upgrade ends such a job as interrupted.
- The processes of any job can outlive a drain by the time they get to save
  their work, so another slot's drain first waits until the cgroup of the last
  attempt is empty, and the job's status says so.
- Pause and cancel are marker files, so they need no systemd privileges.
  A drain becomes a manual pause under the pending lock once its last job
  leaves. src/supervise.rs makes the drain a child subreaper so that they
  reach daemonized processes such as DMTCP's coordinator. The drain also
  collects orphans that exit while the job runs, such as DMTCP's image
  compressors. While jobs are pending, compute-queue.path restarts a
  stopped worker, so a paused drain waits rather than exiting. Jobs that
  end at once restart the drain often, so its start limit is far above
  systemd's default, which would stop the path unit too.
- src/reboot.rs drains a worker before it reboots for an update. Its marker
  is a lease that names the boot and ends by itself, so neither a crash nor
  the reboot leaves the worker drained, and it stays apart from the user's
  drain, which would become a manual pause. Meanwhile only jobs that have run
  here, and take checkpoints or have --rerun, start again, such as retries.
  The probe reports it as a drain, with `reboot=1` for schedulers that know
  it.
  Resuming removes the marker, which tells the waiting process that the
  reboot is off. compute has no capabilities, so compute-reboot.service
  itself reboots, after conditions that skip it if no reboot is needed or
  it was called off.
- Jobs can plant symlinks in their own directory, so open job files with
  open_job_file, replace them with publish and remove trees with
  btrfs::remove, which works relative to open directories. A job also
  decides how deep its tree goes, so never keep a directory open for each
  level: removal lifts what lies deep up to the top of the tree. A directory
  whose mode forbids removal gets another through its open handle, never by
  path, and no helper program may have to enter it. A job can also take
  permissions away from its own directory and the files there, such as its log,
  which would keep them from the drain, the controls and collection. The drain
  takes them back while the job runs and once it has ended. Its drain may have
  died before that, so open a job's directory with open_job, which does so too.
  A running job can swap its tree for a symlink, so never rsync from a live job
  tree.
  Snapshots copy through an O_NOFOLLOW handle instead. Without a native
  Btrfs snapshot, the copy locks the job's freeze file, and its drain
  freezes the job's cgroup until the lock is released.
- src/resources.rs handles resource requests, admission and reserves.
  src/select.rs compares requests with availability before ranking
  workers, and the worker checks admission too. Spreading and packing
  only rank the workers that can start the job now, so neither makes it
  wait. Packing leaves out jobs that run alone, and those with
  --no-checkpoint but no --memory, which cannot give their memory back
  when they outgrow their sizes. The worker enforces requested RAM
  through a delegated cgroup under the service, with the drain in
  supervisor and the child in workload. Each CPU slot and the optional
  GPU slot has a separate service. The pending lock protects assignment,
  and job directory locks track running jobs. GPU jobs require --gpu and
  reserve device zero exclusively among queued jobs.
- Decide how a running job pauses from one reading of the markers and the
  monitor, as Pause::read in src/queue/pause.rs does. A pause can lift between
  two readings, and a GPU pause would then pass for a full one, which stops
  the job.
- A pause for the GPU alone can become a full one and the other way round. A
  suspended job with checkpoints then goes back to the watch loop, which
  decides anew, since only a full pause saves and stops it.
- If a full pause finds a checkpointed job whose engine has not started, let
  the job run until it has, but for a minute at most. Suspended before that, the
  engine could never start, and the job would hold its memory for as long as
  the pause lasts. A job that is being restored has nothing new to save until
  it runs, so end it and keep its checkpoint. Most pauses of the monitor are
  short, though, and a large restore might never get to its end if each had it
  start over. So they suspend it, and end it only after some minutes.
- What a job without --cpus or --memory is expected to use only decides
  what runs beside it. It never limits the job as a request does, since a
  guess must not kill one, so an idle worker takes it in any case. A job
  that grows past it may use memory that nobody has claimed, and
  `kept_memory` then keeps that for it, with headroom, so that no newcomer
  can take it. The drain keeps `memory.high` at the end of the unclaimed
  memory, where the kernel only slows a job, so that it cannot take what
  others requested before the next sample. Once it gets there beside other
  jobs, it is marked outgrown and pauses until it can run alone, like a job
  of unknown size. Count its room below compute.slice's own `memory.high`,
  or the kernel slows everything before it pauses.
- When memory is short, choose a job only if the disk and host memory can
  take its dump now. One that is refused leaves the job suspended with all
  its memory, and the worker then has to choose another. What an image may
  come to is only a guess, which must not stop the first. While images are
  being written, choose no other job that may not fit beside them. Its drain
  would only see the space that is still free, and a full disk ends DMTCP
  jobs. A job already chosen is judged by its drain, since its own
  half-written image takes the space it was chosen for. Its drain also takes
  the mark away if the shortage ends before the job has paused.
- Suspending a job without checkpoints frees nothing. If several outgrow
  their sizes, all but the largest leave half of the worker's memory
  unclaimed, and the largest of those that wait goes on first.
- Nothing new starts ahead of a job that waits to run alone. A job that has
  started but stopped, such as for its restore test, does, and those that
  wait for the worker wait for it too.
- src/jobs.rs owns job controls, metrics and retention. `held_bytes` leaves
  out the page cache that `memory_bytes` counts, as admission does. Use it
  wherever memory is compared with what the host has available. Automatic
  retries reuse the working tree. tests/control.rs covers local scheduling
  and controls.
- src/storage.rs budgets disk for requests, images and transfers. Margins go
  by directory rather than by mount, since a worker's service sees the queue
  through a bind mount in a root of its own. Images that only earlier runs
  suggest count against other jobs, but never keep a job off an idle worker
  or stop a dump.
- src/room.rs lets each transfer claim the space that it still needs. A claim
  is an empty file in /run/compute-transfers whose length says how much, and
  counts only while its process holds a lock on it, so that a crash frees it.
  A sender keeps its probe's connection open for that. Only what asks for
  space counts claims. A transfer or job that already runs must not make way
  for them, so it checks the free space alone. An offer claims nothing, since
  any local user could then keep all of it.
- src/reclaim.rs removes abandoned uploads, kept inputs and unused offers,
  and under pressure the copies of jobs whose results are collected. Remove a
  finished job only with its remove_job, which renames the job out of the
  queue first, so that none is ever left without part of its record. The
  next run removes what a failed or interrupted removal left.
  src/btrfs.rs snapshots, copies and removes trees.
- src/roots.rs registers indirect GC roots in job directories through
  nix-store and the daemon. Jobs are rooted when stored, since their
  sandbox hides the daemon.
- src/nix.rs builds one output or shell profile on the client, copies it
  via ssh-ng, then registers roots on both hops. Keep Bash and DMTCP on
  the same nixpkgs pin, and check glibc compatibility when it moves.
  Remote store trust is separate from SSH login.

### The job sandbox

- src/landlock.rs confines each queued job's writes to what
  src/queue/sandbox.rs lists: its work, home and progress file, the runtime
  directory, temporary directories and /dev. It also scopes the job's signals
  and abstract sockets. The drain enters the ruleset last before exec, after
  the cgroup move, and picks a CRIU job's PID range first. Jobs fail without
  Landlock. Its rules follow symlinks, so `confine` refuses one in place of
  the job's own trees, and a restore refuses a checkpoint whose working tree
  is one. A CRIU job's warden has no other domain around it.
- A checkpointed job's supervisor may write the whole job directory. The
  job and its engine get a domain that adds only the log and the engine's
  state, so the job cannot rewrite its command. DMTCP reads its parent's
  /proc entry, which Landlock hides from a nested domain, so a DMTCP
  job's supervisor enters the job's domain itself once it has restored
  the job's tree. A CRIU job's warden enters it too.
- The job can replace anything below its engine's state with a symlink, so
  the drain, ExecStop and the controls, which run outside its sandbox, only
  read there. They rename or remove that state as a whole. Leave every other
  change to the job's supervisor, which cannot write to other jobs.
- libcuda names its threads through /proc, and the CUDA checkpoint API
  finds a process by those threads, so a job may write existing /proc
  files, but only where /proc hides processes it cannot trace, as with
  the worker's ProtectProc=invisible. Elsewhere it could change other
  processes of the queue's user, so /proc stays read-only and GPU parking
  finds no CUDA. nix/fake-cuda.c checks the names too.

### DMTCP checkpoints

- src/main.rs launches or resumes DMTCP jobs for the drain through the
  internal queue-task verb. Every job goes through the queue, so compute
  never runs one outside the worker sandbox. DMTCP syncs compressed
  images, but compute must sync its own job metadata before launch.
- src/program.rs looks at a job's program before the job starts, from the
  sandbox of a job without checkpoints, since the job names the files and
  brings the loader. The drain then records another engine for the job, CRIU
  or none, in a file that the job cannot write. Read a job on its worker
  with queue::load, which applies that, rather than decode its submission.
  Only a job that has yet to run may change its engine.
- Choose none only for a program that cannot start with DMTCP. A static one
  may launch another that DMTCP saves, since that inherits the environment.
  When in doubt, find nothing, so that no job loses checkpoints that would
  have worked.
- Only the first checkpoint shows what else a job runs, so
  --require-checkpoint ends a job that its restore test cannot save. Workers
  from before refuse that field, so send it only to those whose probe reports
  `examines`.
- src/hook.c, loaded into every process of a DMTCP job, puts each
  checkpoint's images in a generation directory, since image names
  persist and an exited child's image would otherwise look live. DMTCP
  renames a generation's images together, so a finished image and no
  partial one mean a whole set, and DMTCP numbers generations on across
  restores. Jobs started under an older hook still write every image into
  the job's directory, where several images mean an unrestorable
  checkpoint.
- src/snapshot.rs restores the newest whole set that passes gzip's check,
  falling back to the one before. It removes newer and partial sets before
  a restore, and retires all but the last two whole sets once a newer one
  is durable. Rename a checkpoint before you remove it, as `discard` there and
  `discard_generation` in src/criu.rs do. A stop can interrupt the removal, and
  what is left could pass for a whole checkpoint of fewer processes.
- With worker.snapshotWork, on by default, it also pairs each image with a
  copy of the working tree, using a DMTCP RESUME hook, a Unix socket and
  reflinks or Btrfs snapshots. Roll back only managed work directories. DMTCP
  copies files that the job has deleted and still has open, or maps to share
  changes, beside its images, which look for them there again. So a pair
  keeps those copies and a restore puts them back. DMTCP writes them before
  it begins an image, so a full disk can leave them without one. Preserve the
  last complete pair on failure. Logs and external effects can repeat. The
  pair before the current one is kept as previous, but a stop can end the
  supervisor before it renames that pair, so a restore first adopts a free
  slot marked whole.
- Landlock does not keep a job from connecting to another's Unix socket that
  has a name, and /proc/net/unix lists those in its network namespace. So
  the supervisor answers only processes below its drain, and takes only so
  many connections at a time. Treat any other named socket the same way.
- A checkpoint that its engine cannot restore gets a second try half a minute
  later. If that fails too, it is rejected, and the drain starts a new attempt
  from the one before. The count starts over once the job is back, and a
  restore that ends before its engine begins does not count. If the supervisor
  is killed during a restore, as with the job by its memory limit, the drain
  records that in the job's own directory and the next supervisor counts it.
  GPU state that the driver refuses belongs to CRIU's restore. DMTCP's process
  becomes the job, so its exit status cannot say which of them failed. The
  hook therefore adds a byte to resumed for each restored process before its
  threads run, and a job that ran again takes the blame for its own failure.
  Jobs started under a hook from before this have no such file and never fall
  back this way. CRIU's exit status is enough. The rejection holds until
  another checkpoint is in place, which can take several attempts.
- A restore that fails before its engine begins says nothing about the job or
  its checkpoint. The supervisor then leaves the reason in the unit's runtime
  directory, and the drain tries again later, as after any failed start. Give
  an error that no later attempt can change, such as one for a job without a
  usable checkpoint, through snapshot::hopeless, or it would be tried forever.
- src/rollback.rs goes back to a checkpoint that the user chose. The drain
  checks it in a confined process of its own while the job runs on, then
  stops the job without a fresh checkpoint, which would replace the oldest.
  The request then changes its name as the next attempt starts, so that the
  drain does not stop that attempt for it too. The supervisor makes the
  choice the job's last checkpoint through renames that a crash can repeat,
  and restores as usual. A full disk or a lack of memory there keeps the
  request for another attempt, but any other error must not keep the job from
  its newest checkpoint. Keep newer checkpoints aside until the next one is
  durable: they are what a failed choice falls back to. They must make way,
  since DMTCP counts on from the generation it restored. So a DMTCP
  checkpoint records a number of its own, above every earlier one, and a
  request also names its checkpoint's time.
- A drain keeps running through an upgrade, so it marks each attempt whose
  requests it heeds. Refuse a request to a running job without that mark.
- The drain sets a DMTCP job's clocks before its supervisor chooses a
  checkpoint. Each checkpoint therefore keeps its clock record, and a
  supervisor that settles on one with other clocks puts its record in place
  and asks for another attempt.
- DMTCP ends a job whose image it cannot finish, as on a full disk, so a
  partial image at exit resumes the job from the last one. The coordinator
  lets the other processes continue without one that died writing its
  image, so compute ends the job when a partial image outlasts its
  finished siblings.
- src/shutdown.rs requests a fresh image before planned stops. DMTCP can
  acknowledge a checkpoint before the writer finishes, so wait for
  publication. It refuses requests during a periodic checkpoint, so retry.
  Wait for as long as the image grows, and then the copy of the working tree,
  except in a planned stop. The sync after that shows no progress, so the
  supervisor locks the slot while the disk is at work. The drain's watch loop
  stands still meanwhile, so `save` in src/queue/drain.rs keeps up what cannot
  wait that long: cancellation, the time limit, the disk reserve and memory.
- src/pace.rs spaces the periodic checkpoints of both engines. Each
  checkpoint records how long the job stood still for it, which its next
  interval follows unless the user set one. A plus sign before the interval
  marks a chosen 3600, since older versions of compute write that for every
  job that chose none, and parse the sign without a complaint. An older
  scheduler drops it. DMTCP only says that it begins a checkpoint, so one that
  leaves no image by the time the next is due has failed.
- Preflight stops each checkpointed job once, early, to test a restore
  through the pause path, and blames a failure soon after that restore on
  the checkpoint. Its submission field is sent only when set, since older
  workers reject it.
- An image keeps absolute monotonic deadlines, but the clock restarts at
  boot. src/hook.c records the job's clocks before each image, and
  src/clock.rs restores it in user and time namespaces that continue them.
  The drain sets the offsets before it enters Landlock.
- src/compat.rs records the host in each checkpoint and notes in the job
  log what differs at a restore. It only explains, and never refuses one.
- DMTCP 4.1.1 recreates a missing file at a restore if the job held it
  open only for writing, and fails if the job was reading it. It treats
  the end of an image as success, so `mtcp_restart` spins forever on one
  that was cut short before compression.
- The supervisor therefore ends a restore once src/stall.rs has seen no
  progress for five minutes, and rejects the checkpoint. Progress is a byte
  read by a process still named `mtcp_restart`, which lasts until its
  memory is back, or another report in resumed. src/stall.rs adds rchar,
  which misses a read in progress, to read_bytes, which misses pipes and
  cached files. It counts only its own running time, since pauses stop it
  too, and never time overall, since a throttled restore of a large image
  can take hours.
- A hook that cannot report removes resumed, and the job then counts as
  back. Otherwise compute would end a healthy job that restored on a full
  disk.
- The `restoring` file lasts until the job is back, under either engine,
  and no restore test passes before then. Tests shorten the wait with
  COMPUTE_RESTORE_PATIENCE.

### CRIU and CUDA

- src/criu.rs checkpoints queued jobs submitted with --criu, and
  src/cuda.c moves CUDA state around each dump. It keeps the generation
  before the current one and checks BLAKE2 checksums before a restore.
- The queue service then holds CAP_CHECKPOINT_RESTORE, CAP_SYS_PTRACE,
  CAP_SYS_ADMIN and CAP_SYS_TIME, but only src/bin/compute-keeper.rs keeps
  them. It starts the drain without them, then serves CRIU jobs'
  supervisors. src/caps.rs clears every capability when compute starts.
  The drain opens a session over src/keeper.rs's protocol for each
  supervisor, so a stale reply never reaches the next, as tests/keeper.rs
  checks.
- For each job the keeper starts a warden in the job's cgroup and Landlock
  domain that keeps the capabilities. CRIU must share the job's domain:
  Landlock allows ptrace only into the same or a nested domain, and the
  parasite's abstract socket only out to one. The job cannot trace the
  warden, which holds capabilities it lacks.
- Only dumps keep CAP_SYS_PTRACE, which Yama requires because the job is
  CRIU's sibling. Restores recreate the job as CRIU's child for the
  warden, a subreaper, to adopt. The job can rewrite its recorded PID, so
  the warden dumps only its own live child.
- The warden also ends a restore in which neither CRIU nor what it has
  restored reads anything for five minutes. The supervisor cannot, since
  /proc hides them from it, and it waits for the keeper's answer.
- A CRIU job's supervisor runs in a Landlock domain of its own, since the
  job's symlinks could otherwise lead its file operations into other jobs.
  There /proc hides the job's processes and the CUDA driver refuses its
  requests, as a GPU experiment showed, so the warden lists and signals
  the job's processes and runs the CUDA helper.
- The module's ProtectProc hides the keeper and wardens from the drain too,
  and with them the job below, so the drain's signals reach only the job's
  supervisor. Suspend a CRIU job by freezing its cgroup as well, and expect
  its processes to be gone only once the cgroup is.
- compute refuses a job whose command and records disagree on whether it
  uses CRIU. CRIU restores image capabilities unchecked, so
  compute-keeper, run as the pre-resume script, kills restored processes
  that hold any.
- Jobs lead their own session and start at a random PID in the upper half
  of pid_max. A restore needs the same PIDs, which a fresh boot would
  otherwise have reused.
- The warden records the job's clocks before each dump, and the keeper
  starts a restore's warden in a time namespace that continues them. That
  takes CAP_SYS_ADMIN and CAP_SYS_TIME, which wardens drop.
- A CRIU job's supervisor marks it as gpu_parked before its VRAM moves into
  host memory and until it is back, since room for that is kept apart. The
  drain goes on measuring meanwhile, and would otherwise take it for the
  job's own memory. For a plain job the drain itself parks, and measures
  nothing meanwhile.
- A supervisor completes a dump even if whoever asked for the stop gave up
  meanwhile, and CRIU then ends the job. The drain watches for that answer
  and starts the job again from the image. If that cannot be kept, as on a disk
  that it has filled, the answer is the same and the job resumes from the
  checkpoint before.
- If host memory cannot take the state, the supervisor says so in `gpu_held`,
  and the drain kills the job if its image is recent enough, is paired with
  its files and can fit in host memory later. Freeze the supervisor and look
  again first, since it may have parked the job by then. If memory is below
  its reserve too, the pause is a full one, and the drain has suspended the
  supervisor. It then compares the job's VRAM with the free memory itself, and
  lets the supervisor go on once only the GPU is wanted.
- The supervisor lists the processes whose state is in host memory until it
  is back on the device. A stop that fails must leave them on that list, or
  nothing would ever return their state. Whoever asked for the stop may want
  the GPU, and others may use it, so the state returns only once no pause
  holds the job and the device has room. A dump that moved the state tries
  at once, and leaves it on the list if its VRAM was taken. If the driver
  runs out of VRAM halfway, park all of the job's processes again.
- If the driver refuses one of a job's processes, some of the others can
  stay parked. Keep them in the list of what returns later, and park the
  rest before a dump, since CRIU cannot save state on the device.
- A process can exit while its state is parked. Drop it from the list and let
  the rest of the job go on. The driver refuses a process that is exiting
  before /proc shows that it is gone, so check for some seconds whether it goes
  before an error ends the job. A plain job's processes come to the drain when
  their parent exits, so look for them below the drain and not below the job.
- CRIU saves only what is below a job's first process. That process is a
  subreaper, so one whose parent exits stays below it, also after a restore
  by the CRIU that flake.nix patches. The program can turn this off until the
  next restore, and orphans then come to the warden. It parks and signals them
  with the job, but refuses to dump the job while there are any.
- CRIU dumps any arrangement of sessions, but restores only some of them. So
  before a dump, src/sessions.rs goes through the job's processes as CRIU
  does at a restore, and the warden refuses what would fail then. Compare it
  with prepare_pstree_ids when CRIU changes.
- The drain notes what each process of a GPU job holds on the device, beside
  the sum, so that a job waits for no VRAM of a process that has exited. So
  does the monitor, whose pause would otherwise wait for it too.
- The supervisor takes a `stop` file away just before it answers that the
  stop failed. The answer goes to everyone who had asked by then, and a file
  that comes later is a new request, which it must not ignore.
- `compute pause --gpu` parks CUDA state for CRIU and plain jobs. The CRIU
  supervisor serializes this with periodic and shutdown dumps. Keep the
  pause marker independent of the monitor in src/pressure.rs.
- A plain job parks for whoever wants the GPU, whatever else holds the job, and
  its drain stays in the pause until none holds it. Only there does the drain
  let a job go on that outgrew its size. Look for room in host memory before
  the job's threads run to park, or a paused job would run every few seconds.
- flake.nix patches DMTCP to compress images with igzip, which writes gzip's
  format 4 to 19 times as fast, while the job stands still. Restores and
  checks use gzip, and so do jobs whose image names an igzip that is gone.
  experiments/images has the measurements, also for CRIU's compression and
  for incremental images, which compute leaves alone.
- flake.nix patches CRIU to open some directories with O_PATH, so that the
  job sharing its Landlock domain need not list every directory. It also
  patches how a restore waits for zombies, or it could wait forever for one
  that has yet to come to its new parent.
- DMTCP checkpoints a CUDA process only after the driver moves its state
  into host memory, and a restarted image cannot restore GPU state. CRIU
  can. experiments/cuda records the evidence.

### The monitor and power

- src/pressure.rs samples demand, handles persistent mode overrides and
  writes an atomic state file in /run/compute-pressure. The worker reads
  it to adjust workload cpu.max and distinguish full holds from GPU-only
  automatic pauses. Keep manual pauses independent. Missing or stale
  readings from an enabled monitor cause a hold. Every reading looks stale just
  after a sleep or a jump of the clock, so a running job keeps to the last one
  until its drain has seen for a while that no other comes. A hold for memory
  alone reports a shortfall, and the drains mark only enough running jobs to
  free it. The action and reason tell only what holds the most, so a field of
  its own says that someone wants the GPU. What slows CPU jobs is a decision of
  its own too: others' use of the GPU, but not the VRAM that they hold.
- src/energy.rs gives each job its share of what the processors and the GPU
  draw. Only the monitor's group may read the processors' counters, which can
  reveal what other programs compute. Never give a job that group, nor publish
  quicker readings than the monitor's.
- src/pressure/gpu.rs reads device zero and uses the workload cgroup to
  exclude our own tasks from pmon. It was sampled on a real desktop GPU.
  nix/gpu-test.nix tests the full control loop with simulated video
  pressure. Counters can be empty for a process that keeps the device busy.
  Never park a job for use that may be its own. Video that no process claims
  counts as external only if the job is parked, or if none of its processes
  has had a video library loaded for several samples. The device's load
  outlasts a process, and is older than the list of them in the same sample.
- One sample of the processes' GPU use takes about a second. Between two of
  them the monitor follows only the free VRAM, and parks a job at once if
  other programs took it below the reserve. Never park early for what the job
  took itself, or its own short peaks would stop it. An early decision keeps
  the last sample and the job's footprint in it.
- A job that is too large beside what other programs held before it would stay
  parked without a reason that anyone sees. The monitor reports it in its
  state, and the job's drain explains it in the log. Leave out what others
  took later, such as a game, since the job returns after that.
- Everything outside compute.slice has priority, and compute's own stalls
  never pause it. worker.automatic.enable alone should give a sensible
  worker: the module defaults every threshold, and src/resources.rs
  derives the RAM and VRAM reserves from the host's totals at runtime.
  Admission and the monitor share those reserves.
- src/hours.rs limits a worker to times of the week, by its own clock and
  time zone. The monitor turns that into a pause like any other, which
  unlimited mode overrides. The worker reports when that is over at least the
  next week, and src/wake.rs remembers it, since a sleeping worker cannot say
  that it would only wake to wait. A job that such a pause stopped wakes its
  worker once the hours start. Never wake one that sleeps with jobs for any
  other reason, since that may have been someone's choice.
- src/battery.rs pauses a worker on battery power whose charge is too low, in
  every mode. A battery without load can seem to recover, so that ends only on
  mains power or with much more charge. A charger that shows only as USB may be
  too weak for jobs, so it has to last a while first. Batteries of peripherals
  never count. Waits for hours or for mains power can last a day, so
  pressure::off_duty keeps both out of time limits.
- src/powercap.rs limits the CPU's power while jobs run. Only root can, so
  a service of its own does, without capabilities, and trusts the monitor's
  state for nothing but when to apply it. A limit slows foreground work as
  much as jobs, so it makes way whenever the monitor does. It records the
  originals before each change and restores only values that are still its
  own, since firmware and other programs set the same files. The kernel saves
  the limits as a sleep begins and writes them again just after it, so look
  after a lifted one for a while.
- src/power.rs returns a worker that compute woke to the state it left. A
  systemd-sleep hook and a shutdown unit record that state as root in
  /var/lib/compute-power, with suspend-then-hibernate's phase. src/wake.rs
  notes each packet on the scheduler and confirms the wake to the worker
  once it answers, which starts compute-return.service as the queue's
  user.
- It returns only after a wake that compute caused, once the queue has been
  idle for that state's cooldown, and never after anyone logs in, unlocks
  or uses an unlocked session. Activity at a lock screen only restarts the
  cooldown. A polkit rule lets that account sleep and power off, but not
  past another user's blocking inhibitor. Pass no --check-inhibitors,
  since systemctl's own check refuses whenever anyone else is logged in.

### The NixOS and Home Manager modules

- nix/nixos.nix defines the worker and its queued jobs, nix/scheduler.nix
  the scheduler, its inventory and wake targets, and nix/home-manager.nix
  the client and its notification service. That service uses only
  notify-send, so that it suits any notification daemon.
- Preserve idle CPU scheduling, nice 19, idle I/O, memory limits, GPU
  isolation and the private network by default. worker.criu.enable grants
  compute-keeper its capabilities, worker.gpu.enable opens only NVIDIA
  devices and worker.network.enable shares the host's network.
- Worker services start from an empty read-only root with only the store,
  /etc, the system profile, /bin, /usr/bin, the queue and
  worker.readablePaths. Keep the Nix daemon's socket out, since its builds
  escape the job's limits. Jobs see no other users' processes. sshd reads
  only the module's keys for the dedicated accounts.
- Avoid directives that add a seccomp filter, which CRIU cannot dump.
