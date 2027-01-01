//! Command-line help: an overview, a page per command and short usage errors.

pub struct Page {
    pub name: &'static str,
    group: Group,
    summary: &'static str,
    usage: &'static str,
    details: &'static str,
}

#[derive(PartialEq)]
enum Group {
    Jobs,
    Workers,
    Hosts,
}

pub const PAGES: &[Page] = &[
    Page {
        name: "submit",
        group: Group::Jobs,
        summary: "Submit a command and print its job ID",
        usage: "compute submit [OPTIONS] -- COMMAND [ARG...]",
        details: "\
The scheduler stores the job and returns its ID at once, then holds it
until a worker can start it. COMMAND runs on the worker in the job's own
working directory, with no network and no standard input. Its output goes
to the job's log. Checkpointed jobs survive stops, reboots and power loss.
DMTCP takes the checkpoints. CRIU does for GPU jobs and, on workers that
offer it, for programs that DMTCP cannot save, such as static ones.

Placement:
  --host WORKER          Run only on WORKER instead of choosing automatically
  --wake                 Wake an unreachable worker when none can start the job,
                         or when the hours that stopped it there start again

Resources:
  --cpus N               Reserve N logical CPUs
  --memory SIZE          Reserve RAM and kill the job if it uses more
  --disk SIZE            Reserve scratch space on top of inputs and checkpoints
  --threads N            Set OMP_NUM_THREADS and similar thread counts to N
  --gpu                  Run on the worker's GPU, with CRIU checkpoints
  --vram SIZE            Require this much free GPU memory (implies --gpu)
  --alone                Run nothing else on the worker meanwhile

Inputs:
  --input DIR            Copy DIR into the job's working directory
  --input-from ID        Start from the original inputs of job ID instead
  --release-input        Let the scheduler drop its copy once the job runs

Environment (at most one):
  --flake INSTALLABLE    Build a flake package and run its executable,
                         with COMMAND's words as its arguments
  --package INSTALLABLE  Build a package and put its bin directory on PATH
  --devshell FLAKE       Run COMMAND inside the flake's development shell

Checkpoints:
  --interval SECONDS     Checkpoint this often (default: as suits the job)
  --no-checkpoint        Run without checkpoints
  --rerun                Take none, but run the command again after a stop or
                         crash, for a program that saves its own progress
  --require-checkpoint   Fail rather than run on if nothing can save the job
  --criu                 Checkpoint with CRIU, which also saves CUDA state
  --preflight DURATION   Test a restore this long into the job (default 10m)
  --no-preflight         Skip that test

Batches:
  --array FIRST-LAST     Submit one job per index, each with its own ID and
                         COMPUTE_ARRAY_INDEX
  --after ID|NAME        Start only after that job succeeds (repeatable)
  --after-all ID|NAME    Start only after every element of that array succeeds

Bookkeeping:
  --name NAME            Name the job, for --after and status listings
  --description TEXT     Describe the job
  --priority LEVEL       high, normal (default) or low
  --time-limit DURATION  Stop the job after this much running time. A
                         short job may start ahead of a large one
  --retries N            Rerun a failed job up to N times in the same tree
  --notify               Ask for a notification when the job or array ends

Without --cpus or --memory, a job runs alone until earlier runs of the same
command tell its size, or of three that differ from it only in numbers, as
in a sweep, if those used much the same. Several such jobs with
--no-checkpoint can run out of memory if they outgrow that together.
--memory or --alone avoids this.

SIZE takes bytes or a K, M, G or T suffix. DURATION takes seconds or an s,
m, h or d suffix. Write the job's progress to the file named by
$COMPUTE_PROGRESS to show it in status.

Examples:
  compute submit --input . --cpus 4 --memory 8G -- ./simulate
  compute submit --gpu --vram 6G --input . -- python train.py
  compute submit --array 1-50 --name sweep --input . -- ./run",
    },
    Page {
        name: "sweep",
        group: Group::Jobs,
        summary: "Submit a command once per combination of parameters",
        usage: "\
compute sweep [OPTIONS] --param NAME=VALUES... -- COMMAND [ARG...]",
        details: "\
Submit an array with one job for every combination of the parameters' values,
and print each job's ID. The last parameter changes first. The description
of each job lists its values, so status and inspect show them.

  --param NAME=VALUES    The values of one parameter (repeatable)

VALUES are separated by commas. FIRST-LAST stands for every whole number from
FIRST to LAST, and 01-10 keeps the leading zero.

Each {NAME} in COMMAND and its arguments becomes the parameter's value. If
there is none, the parameters follow the arguments as --NAME=VALUE.

A sweep has at most 10000 jobs. It takes the options of compute submit apart
from --array, and applies them to every job.

Examples:
  compute sweep --param n=1,2,3 --param seed=1-100 -- ./simulation
  compute sweep --param rate=0.1,0.01 --input . -- env RATE={rate} ./train",
    },
    Page {
        name: "status",
        group: Group::Jobs,
        summary: "List jobs, or explain one job's state",
        usage: "compute status [ID]",
        details: "\
Without an ID, list every job the scheduler knows with its state, name and
description. With an ID, show that job's state, its last progress line and,
for a waiting job, what each eligible worker still lacks.",
    },
    Page {
        name: "top",
        group: Group::Jobs,
        summary: "Watch and control jobs and workers on one screen",
        usage: "compute top",
        details: "\
Show each worker's CPU, memory and GPU use and every unfinished job, with
graphs of up to two minutes, and the checkpoint of the selected job.

  up, down, j, k  Select a job
  enter, l        Follow the job's log, and esc or q to come back
  p, r            Pause the job, or let it go on
  c               Take a checkpoint
  x               Cancel the job, after a question
  +, -            Raise or lower its priority
  ?, q            Show these keys, or quit

Finished jobs stay for ten minutes. A job's CPU is in percent of one CPU, and
a worker's of all of them. The SSH key must work without a prompt.",
    },
    Page {
        name: "counts",
        group: Group::Jobs,
        summary: "Count the running and queued jobs, for a status bar",
        usage: "compute counts [--follow] [--json]",
        details: "\
Print how many unfinished jobs are at each stage on one line, such as
\"3 running · 2 queued\", or \"no jobs\".

  --follow  Go on with a new line for each change, until nobody reads it
  --json    Print that text and each number as one JSON object per line

Stages without a job are left out of the text. Queued jobs include those
that wait for a worker, a dependency or a retry. Stalled jobs are on a
worker that the scheduler could not reach, or whose results it could not
collect, when it last tried. --follow reconnects by itself, and prints
\"scheduler unreachable\" meanwhile, with null for each number. The SSH key
must work without a prompt.",
    },
    Page {
        name: "inspect",
        group: Group::Jobs,
        summary: "Show a job's details and measurements",
        usage: "compute inspect ID [--json]",
        details: "\
Show the job's command, resources, placement, timing, disk and checkpoint
use, restore attempts and CPU and memory statistics. peak_held_bytes is the
most memory the job needed, for choosing --memory, while peak_bytes also
counts its files' page cache. peak_vram_bytes is the most VRAM it occupied.
peak_cpu_percent is the CPU use of its busiest ten seconds, where 100 is one
CPU. cpu_energy_j and gpu_energy_j are the energy it used in joules, if the
worker can measure that. disk_bytes is the space that its own files took, for
choosing --disk. --json prints one record for scripts.",
    },
    Page {
        name: "logs",
        group: Group::Jobs,
        summary: "Print or follow a job's log",
        usage: "compute logs [-f] ID",
        details: "\
Print the job's combined standard output and error. -f keeps following the
log until the job ends.",
    },
    Page {
        name: "wait",
        group: Group::Jobs,
        summary: "Wait for jobs to finish",
        usage: "compute wait [--any] [--json] ID...",
        details: "\
Print \"ID RESULT\" as each job finishes, once its result has been collected,
and return when all have finished. --any returns after the first. --json
prints one inspect record per job instead.

The exit status is the first nonzero status among the reported jobs, in
the order given, or 0. A job's status is its command's exit code, or 128
plus the signal that ended it, so 137 after running out of memory. It is
124 after a time limit, 125 if compute could not start the job, 130 if it
was cancelled and 1 if its worker failed.",
    },
    Page {
        name: "events",
        group: Group::Jobs,
        summary: "Show or act on finished jobs, errors and lost workers",
        usage: "\
compute events [--follow] [--json] [--since DURATION|CURSOR]
       compute events --exec COMMAND [ARG...]",
        details: "\
List what happened over the last 30 days: jobs and arrays that finished,
checkpoint errors of jobs that run on, and workers that held jobs while out
of reach for five minutes, and their return.

  --follow          Go on with new events until interrupted
  --json            Print one record per event for scripts
  --since DURATION  Leave out events from longer ago, such as 2h
  --since CURSOR    Leave out the event with this cursor and those before it

--exec runs COMMAND on this host for each new event, for ever, as a service
would. COMPUTE_EVENT holds its kind: finished, array-finished,
checkpoint-error, worker-lost or worker-back. COMPUTE_EVENT_TITLE and
COMPUTE_EVENT_TEXT describe it, and COMPUTE_EVENT_NOTIFY is 1 for jobs
submitted with --notify. Its JSON record is on standard input. Events that
happen while this host is asleep or offline follow once it is back. If
COMMAND fails, compute exits, and the next run starts with that event
again.",
    },
    Page {
        name: "stats",
        group: Group::Jobs,
        summary: "Add up what finished jobs used",
        usage: "compute stats [--by worker|name] [--since DURATION] [--json]",
        details: "\
Show how many jobs finished on each worker over the last 30 days, how many of
them completed, failed or were cancelled, how long they ran in total and the
energy they used, if their worker can measure it. Cleaned jobs still count.

  --by name         Add up the jobs with the same name instead
  --since DURATION  Count only jobs that finished more recently, such as 7d
  --json            Print one record per worker or name for scripts

Jobs without a name, or that never reached a worker, are counted under \"-\".",
    },
    Page {
        name: "fetch",
        group: Group::Jobs,
        summary: "Copy a job's working tree to a new directory",
        usage: "compute fetch [--clean|--snapshot] [--input DIR] ID NEW_DIR",
        details: "\
Copy the collected working tree of a finished job, inputs included, into
NEW_DIR, which must not exist yet. A job that has not finished is refused
without --snapshot. A failed fetch removes NEW_DIR. If the job ran on this
host, only what the worker here lacks crosses the network.

  --clean      Then remove the job, as compute clean does
  --snapshot   Copy an unfinished job's tree as it is now
  --input DIR  Copy files that DIR already holds, such as the job's inputs,
               from there instead of the network",
    },
    Page {
        name: "checkpoint",
        group: Group::Jobs,
        summary: "Request a checkpoint of a running job",
        usage: "compute checkpoint ID",
        details: "\
Ask the worker for a checkpoint now. The request is asynchronous. The job's
log records when it completes.",
    },
    Page {
        name: "pause",
        group: Group::Jobs,
        summary: "Pause a job, one worker or the whole fleet",
        usage: "compute pause ID\n       compute pause [--gpu] [--host WORKER]",
        details: "\
With an ID, pause that job until compute resume ID.

Otherwise pause dispatch and every reachable worker, or only WORKER with
--host. A paused worker checkpoints and stops its checkpointed jobs and
suspends the rest in memory. It starts nothing until resumed, even after a
reboot. --gpu instead keeps jobs in memory and moves their CUDA state off
the GPU. If the host's memory has no room for it, a job with a checkpoint of
the last few minutes stops, and later resumes from that.",
    },
    Page {
        name: "resume",
        group: Group::Jobs,
        summary: "Resume a job, one worker or the whole fleet",
        usage: "compute resume ID\n       compute resume [--host WORKER]",
        details: "\
Undo compute pause, or end a drain. A worker that drains to reboot for an
update stays up, until the next upgrade tries again. Pauses by a worker's
resource monitor are separate and end by themselves.",
    },
    Page {
        name: "restore",
        group: Group::Jobs,
        summary: "List a job's checkpoints, or go back to one",
        usage: "compute restore ID [CHECKPOINT]",
        details: "\
Without CHECKPOINT, list the checkpoints that the job could be restored from,
each with its number, when it was taken and its size. The worker keeps the
newest and the one before it.

With the number of one, check it, then end the job as it runs now and resume
it from there, with the files that belong to it. If it is damaged, the job
goes on. What the job did since then is lost, apart from its log. No new
checkpoint is taken first. A paused job goes back once its pause ends. The
job's log tells how it went.

Newer checkpoints stay until the job takes its next, so this command can
also undo going back. A finished job cannot be restored.",
    },
    Page {
        name: "cancel",
        group: Group::Jobs,
        summary: "Stop a job and record it as cancelled",
        usage: "compute cancel ID",
        details: "\
Stop a waiting, queued or running job, with every process it started. The
working tree stays for compute fetch.",
    },
    Page {
        name: "retry",
        group: Group::Jobs,
        summary: "Run a finished job again as a new job",
        usage: "compute retry ID",
        details: "\
Submit the job's original command again, from its original inputs and with
its original placement constraint, and print the new ID. The inputs of a job
submitted with --release-input come back from the worker that it ran on, if
that still has them.",
    },
    Page {
        name: "priority",
        group: Group::Jobs,
        summary: "Change a job's priority",
        usage: "compute priority ID high|normal|low",
        details: "\
Waiting jobs start in order of priority, then submission. Priority never
stops a running job or changes its CPU priority.",
    },
    Page {
        name: "clean",
        group: Group::Jobs,
        summary: "Remove finished jobs and their files",
        usage: "compute clean ID\n       compute clean --older-than DURATION",
        details: "\
Delete a finished job's record, log and files on the scheduler, and ask its
worker to remove its copy. --older-than removes every job that finished
longer ago, such as 30d.",
    },
    Page {
        name: "nodes",
        group: Group::Workers,
        summary: "Show each worker's capacity and state",
        usage: "compute nodes [--json]",
        details: "\
Probe every worker and show its free CPUs, RAM, VRAM and disk, its running
and queued jobs and whether it is online, draining, paused or unreachable,
with the reason for a pause. --json prints one record per worker.",
    },
    Page {
        name: "drain",
        group: Group::Workers,
        summary: "Let a worker finish its jobs, then pause it",
        usage: "compute drain WORKER",
        details: "\
Let WORKER finish every job it has started and start no others. The
scheduler places its unstarted jobs elsewhere. Once it is empty the worker
stays paused until compute resume --host WORKER.",
    },
    Page {
        name: "mode",
        group: Group::Workers,
        summary: "Show or set how much a worker yields to other work",
        usage: "compute mode [--host WORKER] [MODE]",
        details: "\
Without MODE, show each worker's mode and latest resource readings. Modes
persist until set to default:

  background  Use spare CPU, throttle under other load (the default)
  quiet       Use a quarter of the assigned CPUs, less under other load
  idle-only   Run only while the local seat is idle
  disabled    Pause queued work
  unlimited   Ignore the worker's hours and CPU, I/O and foreground load
  default     Return to the configured mode

Workers need services.compute.worker.automatic.enable.",
    },
    Page {
        name: "wake",
        group: Group::Workers,
        summary: "Send a Wake-on-LAN packet to a worker",
        usage: "compute wake WORKER",
        details: "\
Ask the scheduler to wake WORKER now, using the wake target in its
configuration. A worker with returnToSleep goes back to the state it left
once it has had no work for a while and nobody has used it.",
    },
    Page {
        name: "scheduler",
        group: Group::Hosts,
        summary: "Run a command against this host's scheduler",
        usage: "compute scheduler COMMAND [ARGS]",
        details: "\
Run a job or worker command directly against the scheduler state on this
host, as the scheduler's account, instead of through COMPUTE_SCHEDULER.",
    },
    Page {
        name: "worker",
        group: Group::Hosts,
        summary: "Run a command against this host's worker queue",
        usage: "compute worker COMMAND [ARGS]",
        details: "\
Run a job command directly against the worker queue on this host, as the
worker's account. COMPUTE_QUEUE_DIR selects another queue directory.",
    },
    Page {
        name: "dispatch",
        group: Group::Hosts,
        summary: "Run one scheduler dispatch pass",
        usage: "compute dispatch",
        details: "\
Place waiting jobs, collect results and settle assignments once, as the
scheduler's service does continually. Useful for testing and diagnosis.",
    },
    Page {
        name: "help",
        group: Group::Hosts,
        summary: "Show help for compute or one command",
        usage: "compute help [COMMAND]",
        details: "compute COMMAND --help shows the same page.",
    },
];

pub fn find(name: &str) -> Option<&'static Page> {
    PAGES.iter().find(|page| page.name == name)
}

pub fn overview() -> String {
    let mut text = String::from(
        "compute runs long jobs on spare machines through one scheduler.

Usage: compute COMMAND [ARGS]
       compute help COMMAND
",
    );
    for (group, title) in [
        (Group::Jobs, "Jobs"),
        (Group::Workers, "Workers"),
        (Group::Hosts, "On a scheduler or worker"),
    ] {
        text += &format!("\n{title}:\n");
        for page in PAGES.iter().filter(|page| page.group == group) {
            text += &format!("  {:<11} {}\n", page.name, page.summary);
        }
    }
    text += "
Set COMPUTE_SCHEDULER to the SSH alias of the scheduler's account. Every
job command takes the ID that compute submit printed.";
    text
}

pub fn page(page: &Page) -> String {
    format!(
        "{}\n\nUsage: {}\n\n{}",
        page.summary, page.usage, page.details
    )
}

/// The error for a command given the wrong arguments.
pub fn usage(name: &str) -> String {
    match find(name) {
        Some(page) => format!(
            "usage: {}\nRun 'compute help {name}' for details.",
            page.usage
        ),
        None => format!("invalid arguments for compute {name}"),
    }
}

pub fn unknown(name: &str) -> String {
    if name.is_empty() {
        "missing command, run 'compute help' for a list".into()
    } else {
        format!("unknown command '{name}', run 'compute help' for a list")
    }
}

/// Whether the arguments ask for help with a command, before any "--" or
/// "--exec" that starts a command of the user's own.
pub fn requested(args: &[&str]) -> bool {
    args.iter()
        .take_while(|arg| !matches!(**arg, "--" | "--exec"))
        .any(|arg| matches!(*arg, "--help" | "-h"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_is_listed_and_fits_a_terminal() {
        let overview = overview();
        for entry in PAGES {
            assert!(overview.contains(&format!("  {:<11} ", entry.name)));
            assert!(usage(entry.name).contains(entry.usage));
            for line in page(entry).lines() {
                assert!(line.chars().count() <= 80, "{line}");
            }
        }
        assert!(overview.lines().all(|line| line.chars().count() <= 80));
        assert!(unknown("frobnicate").starts_with("unknown command"));
    }

    #[test]
    fn help_stops_at_the_users_own_command() {
        assert!(requested(&["--gpu", "--help"]));
        assert!(requested(&["-h"]));
        assert!(!requested(&["--gpu", "--", "./run", "--help"]));
        assert!(!requested(&["--exec", "notify-send", "-h", "int:x:1"]));
        assert!(requested(&["--help", "--exec", "notify-send"]));
    }
}
