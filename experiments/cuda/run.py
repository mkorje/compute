r"""Can DMTCP or CRIU checkpoint and restart a CUDA process?

control   DMTCP checkpoints the running counter, then restarts it.
in-place  The driver first moves GPU state into host memory and releases
          the GPU. DMTCP checkpoints, and the process resumes in place.
restart   As in-place, but everything is killed and DMTCP restarts the
          image. A toggle joined to the restarted computation then asks
          the driver to restore the GPU state under the original PID.
criu      The driver suspends the counter. CRIU dumps and kills it, then
          restores it under the same PID, and the driver resumes it.
pause     Park a queued CUDA counter in host RAM and resume it without a dump.
compute   compute's own queue runs the counter with --criu, checkpoints it
          periodically, stops it as ExecStop would, and resumes it.

A run passes only if the counter verifies its device memory at every
step, prints each step exactly once and exits successfully.

Usage: python3 run.py BUILD_DIR [STEPS] [ARM...]

The default arms need no privileges. The criu and compute arms need the ambient
capabilities CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE, and only the dump
receives both. Yama lets a process without CAP_SYS_PTRACE trace only its
descendants, and the counter is CRIU's sibling. The restore keeps only
CAP_CHECKPOINT_RESTORE. It recreates the counter as CRIU's child, which this
script adopts as a subreaper. CRIU restores capabilities from the image, so
pre-resume.sh kills any restored task that holds one before it runs. The
counter and toggle receive no capabilities. The compute arm also needs
CAP_SYS_ADMIN and CAP_SYS_TIME, which compute-keeper uses to continue a
restored job's clocks. The pause and compute arms need /proc to hide other
processes, as on the worker service, since only then can a job name its
threads, which the driver needs. Grant all of this to a transient unit that
runs as you:

  nix build .#cuda-experiment --out-link result-cuda
  caps="CAP_CHECKPOINT_RESTORE CAP_SYS_PTRACE CAP_SYS_ADMIN CAP_SYS_TIME"
  sudo systemd-run --uid="$USER" --pipe --wait --collect --same-dir \
    -p NoNewPrivileges=yes -p ProtectProc=invisible \
    -p AmbientCapabilities="$caps" -p CapabilityBoundingSet="$caps" \
    "$PWD/result-cuda/bin/cuda-experiment" 100 criu pause compute
"""

import ctypes
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# DMTCP's dlopen wrapper searches its own RUNPATH, not the program's.
DRIVER = os.environ.get("CUDA_DRIVER_LIB", "/run/opengl-driver/lib")
ENV = dict(os.environ, LD_LIBRARY_PATH=DRIVER)

LIBC = ctypes.CDLL(None, use_errno=True)
PR_SET_CHILD_SUBREAPER = 36
PR_CAP_AMBIENT, PR_CAP_AMBIENT_LOWER, PR_CAP_AMBIENT_CLEAR_ALL = 47, 3, 4
CAP_SYS_PTRACE, CAP_CHECKPOINT_RESTORE = 19, 40
CRIU_CAPS = (1 << CAP_SYS_PTRACE) | (1 << CAP_CHECKPOINT_RESTORE)


def prctl(*args):
    if LIBC.prctl(*args, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "cannot change ambient capabilities")


class CapHeader(ctypes.Structure):
    _fields_ = [("version", ctypes.c_uint32), ("pid", ctypes.c_int)]


class CapData(ctypes.Structure):
    _fields_ = [(name, ctypes.c_uint32) for name in ("effective", "permitted", "inheritable")]


def unprivileged():
    """Run before exec, so that the program starts without capabilities.

    systemd puts ambient capabilities in the inheritable set too. CRIU
    restores that set from the image, so clear it as well.
    """
    prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0)
    header, data = CapHeader(0x20080522, 0), (CapData * 2)()
    if LIBC.capget(ctypes.byref(header), data) != 0:
        raise OSError(ctypes.get_errno(), "capget")
    for half in data:
        half.inheritable = 0
    if LIBC.capset(ctypes.byref(header), data) != 0:
        raise OSError(ctypes.get_errno(), "cannot clear inheritable capabilities")


def without(*caps):
    """Remove only CAPS from the ambient set before exec."""
    def drop():
        for cap in caps:
            prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_LOWER, cap)
    return drop


def capabilities(pid="self", kind="CapEff"):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith(f"{kind}:"):
            return int(line.split()[1], 16)
    raise RuntimeError(f"no {kind} for {pid}")


def held(pid):
    """Every capability set of PID that is not empty."""
    sets = {kind: capabilities(pid, kind) for kind in ("CapInh", "CapPrm", "CapEff", "CapAmb")}
    return " ".join(f"{kind}={value:#x}" for kind, value in sets.items() if value) or "none"


def find_counter(session):
    """The real PID of the counter in SESSION. DMTCP renames restored ones."""
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            stat = (entry / "stat").read_text()
        except OSError:
            continue
        name = stat[stat.index("(") + 1 : stat.rindex(")")]
        fields = stat[stat.rindex(")") + 2 :].split()
        if name in ("counter", "DMTCP:counter") and fields[0] != "Z" and int(fields[3]) == session:
            return int(entry.name)
    return None


def wait(what, condition, timeout=60):
    deadline = time.monotonic() + timeout
    while not (value := condition()):
        if time.monotonic() >= deadline:
            raise TimeoutError(what)
        time.sleep(0.05)
    return value


def lines(path):
    return path.read_text().split() if path.exists() else []


def toggle(build, action, pid, join=None):
    command = [build / "toggle", action, str(pid)]
    if join:
        command = ["dmtcp_launch", "--join-coordinator", "--coord-port", join, *command]
    result = subprocess.run(
        command, capture_output=True, text=True, env=ENV, timeout=60, preexec_fn=unprivileged
    )
    if result.returncode != 0:
        detail = result.stderr.strip().splitlines() or [f"exit {result.returncode}"]
        raise RuntimeError(detail[-1])
    return result.stdout.strip()


def running(port):
    status = subprocess.run(
        ["dmtcp_command", "--coord-port", port, "--status"], capture_output=True, text=True
    )
    return "RUNNING=yes" in status.stdout


def checkpoint(work, images):
    port = (work / "port").read_text().strip()
    subprocess.run(
        ["dmtcp_command", "--coord-port", port, "--checkpoint"],
        check=True, capture_output=True,
    )
    image = wait("an image", lambda: next(images.glob("*.dmtcp"), None))
    return image


def run_arm(build, steps, name):
    work = Path(tempfile.mkdtemp(prefix=f"cuda-{name}-"))
    images = work / "images"
    images.mkdir()
    out, err = work / "out", work / "err"
    report = {"arm": name}
    processes = []
    with open(out, "a") as stdout, open(err, "a") as stderr:
        def start(command):
            process = subprocess.Popen(
                command, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
                start_new_session=True, env=ENV,
            )
            processes.append(process)
            return process

        try:
            launch = start(
                ["dmtcp_launch", "--new-coordinator", "--coord-port", "0",
                 "--port-file", work / "port", "--ckptdir", images,
                 build / "counter", str(steps)]
            )
            wait("progress", lambda: len(lines(out)) >= 20)
            pid = wait("the counter", lambda: find_counter(launch.pid))
            if name != "control":
                toggle(build, "suspend", pid)
                report["suspended"] = toggle(build, "state", pid)
            image = checkpoint(work, images)
            report["image MiB"] = round(image.stat().st_size / 2**20, 1)
            final = launch
            if name == "in-place":
                toggle(build, "resume", pid)
            else:
                # Lose the machine: kill everything and keep only the image.
                time.sleep(1)
                os.killpg(launch.pid, signal.SIGKILL)
                launch.wait()
                final = start(
                    ["dmtcp_restart", "--new-coordinator", "--coord-port", "0",
                     "--port-file", work / "port2", image]
                )
                if name == "restart":
                    wait("the restored counter", lambda: find_counter(final.pid))
                    join = wait("a coordinator", lambda: (work / "port2").exists()
                                and (work / "port2").read_text().strip())
                    wait("the restart to finish", lambda: running(join))
                    toggle(build, "resume", pid, join=join)
            report["exit"] = final.wait(timeout=120)
        except (TimeoutError, RuntimeError, subprocess.SubprocessError) as error:
            report["error"] = f"{type(error).__name__}: {error}"
        finally:
            for process in processes:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()
    printed = lines(out)
    report["steps printed"] = f"{len(printed)} of {steps}"
    report["passed"] = report.get("exit") == 0 and printed == [str(i) for i in range(1, steps + 1)]
    log = [line for line in err.read_text().splitlines() if "Error]" in line or "counter:" in line]
    if log:
        report["first error"] = log[0].split("REASON=")[-1][:160]
    shutil.rmtree(work)
    return report


def criu(work, action, *args, drop=()):
    log = work / f"{action}.log"
    command = ["criu", action, "--unprivileged", "--images-dir", work / "images",
               "--work-dir", work, "--log-file", log.name, "-v4",
               # toggle moves the GPU state, so CRIU needs no CUDA plugin.
               "--libdir", "/var/empty", "--manage-cgroups=ignore", *args]
    result = subprocess.run(
        command, capture_output=True, text=True, timeout=300, preexec_fn=without(*drop)
    )
    if result.returncode != 0:
        lines = log.read_text().splitlines() if log.exists() else []
        # The cause comes last. Earlier errors are often ones CRIU tolerates.
        errors = [line for line in lines if "Error" in line]
        detail = errors[-2:] or result.stderr.strip().splitlines()[-3:] or lines[-1:]
        raise RuntimeError(f"criu {action}: " + " | ".join(detail))


def reaped(pid):
    done, status = os.waitpid(pid, os.WNOHANG)
    return (os.waitstatus_to_exitcode(status),) if done else None


def run_criu(build, steps):
    report = {"arm": "criu", "passed": False}
    if CRIU_CAPS & ~capabilities(kind="CapAmb"):
        report["error"] = "needs ambient CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE"
        return report
    prctl(PR_SET_CHILD_SUBREAPER, 1, 0)
    work = Path(tempfile.mkdtemp(prefix="cuda-criu-"))
    (work / "images").mkdir()
    out, err = work / "out", work / "err"
    restored = None
    with open(out, "a") as stdout, open(err, "a") as stderr:
        # CRIU cannot dump a terminal without its master, so give no stdin.
        counter = subprocess.Popen(
            [build / "counter", str(steps)], stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
            start_new_session=True, env=ENV, preexec_fn=unprivileged,
        )
        try:
            wait("progress", lambda: len(lines(out)) >= 20)
            report["counter caps"] = held(counter.pid)
            toggle(build, "suspend", counter.pid)
            report["suspended"] = toggle(build, "state", counter.pid)
            criu(work, "dump", "--tree", str(counter.pid))
            counter.wait()
            report["image MiB"] = round(
                sum(f.stat().st_size for f in (work / "images").iterdir()) / 2**20, 1
            )
            # The restored counter is CRIU's child until CRIU exits and we
            # adopt it.
            criu(work, "restore", "--restore-detached",
                 "--action-script", build / "pre-resume", drop=(CAP_SYS_PTRACE,))
            restored = counter.pid
            report["restored caps"] = held(restored)
            report["restored state"] = toggle(build, "state", restored)
            toggle(build, "resume", restored)
            report["exit"] = wait("the restored counter", lambda: reaped(restored), 120)[0]
            restored = None
        except (TimeoutError, RuntimeError, OSError, subprocess.SubprocessError) as error:
            report["error"] = f"{type(error).__name__}: {error}"
        finally:
            if counter.poll() is None:
                os.killpg(counter.pid, signal.SIGKILL)
                counter.wait()
            if restored:
                try:
                    os.killpg(restored, signal.SIGKILL)
                    os.waitpid(restored, 0)
                except (ProcessLookupError, ChildProcessError):
                    pass
    printed = lines(out)
    report["steps printed"] = f"{len(printed)} of {steps}"
    report["passed"] = report.get("exit") == 0 and printed == [str(i) for i in range(1, steps + 1)]
    problems = [line for line in err.read_text().splitlines() if line.strip()]
    if problems:
        report["counter said"] = problems[0][:160]
    if report["passed"]:
        shutil.rmtree(work)
    else:
        report["logs kept in"] = str(work)
    return report


def holds_gpu(pid):
    # Calling cuCheckpointProcessGetState on a SIGSTOP'd task can block.
    proc = Path("/proc") / str(pid)
    return ("/dev/nvidia" in (proc / "maps").read_text() or
            any(os.readlink(fd).startswith("/dev/nvidia") for fd in (proc / "fd").iterdir()))


def hides_processes():
    for line in reversed(Path("/proc/self/mountinfo").read_text().splitlines()):
        fields = line.split(" - ")
        if line.split()[4] == "/proc" and len(fields) == 2:
            return any(option.startswith("hidepid=") and option != "hidepid=off"
                       for option in fields[1].split()[2].split(","))
    return False


def run_compute(build, steps, pause=False):
    report = {"arm": "pause" if pause else "compute", "passed": False}
    if not pause and CRIU_CAPS & ~capabilities(kind="CapAmb"):
        report["error"] = "needs ambient CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE"
        return report
    if not hides_processes():
        report["error"] = "needs /proc to hide other processes, as with ProtectProc=invisible"
        return report
    work = Path(tempfile.mkdtemp(prefix="cuda-compute-"))
    queue, runtime = work / "queue", work / "run"
    (queue / "pending").mkdir(parents=True)
    runtime.mkdir()
    # Like the worker service, but without the host's monitor. The binaries
    # find the driver themselves.
    env = dict(os.environ, COMPUTE_QUEUE_DIR=str(queue), COMPUTE_RUNTIME=str(runtime),
               COMPUTE_CAPACITY="")
    env.pop("LD_LIBRARY_PATH", None)
    drains = []

    def drain():
        # As on a CRIU worker, compute-keeper holds the capabilities.
        drains.append(subprocess.Popen(
            ["compute-keeper", "compute", "queue-drain"], env=env, stdin=subprocess.DEVNULL,
            start_new_session=True,
        ))

    try:
        submitted = subprocess.run(
            ["compute", "worker", "submit", "--criu", "--interval", "3600" if pause else "2", "--",
             build / "counter", str(steps)],
            env=env, capture_output=True, text=True, check=True,
        )
        job = queue / submitted.stdout.strip()
        task = job / "compute/jobs/task"
        log = job / "log"
        drain()
        if not pause:
            wait("a checkpoint", lambda: (task / "current").is_symlink(), 120)
        wait("progress", lambda: len(steps_in(log)) >= 30, 120)
        pid = int((task / "pid").read_text())
        report["job caps"] = held(pid)
        if pause:
            if not holds_gpu(pid):
                raise RuntimeError("counter has no observable NVIDIA devices")
            cli = ["compute", "worker"]
            subprocess.run([*cli, "pause", "--gpu"], env=env, check=True)
            try:
                wait("GPU pause", lambda: "suspended in memory" in log.read_text(), 60)
                report["GPU released"] = not holds_gpu(pid)
                if not report["GPU released"] or (task / "current").exists():
                    raise RuntimeError("expected parked CUDA state and no disk image")
            finally:
                subprocess.run([*cli, "resume"], env=env, check=True)
        else:
            stop = subprocess.run(["compute", "checkpoint-active"], env=env,
                                  capture_output=True, text=True, timeout=300)
            if stop.returncode != 0:
                raise RuntimeError(f"stop: {stop.stderr.strip()}")
            os.killpg(drains[-1].pid, signal.SIGKILL)
            drains[-1].wait()
            report["steps at stop"] = len(steps_in(log))
            for name in runtime.iterdir():
                name.unlink()
            drain()
        report["exit"] = drains[-1].wait(timeout=300)
        report["result"] = (job / "result").read_text()
        printed = steps_in(log)
        report["steps printed"] = f"{len(printed)} of {steps}"
        report["passed"] = (report["result"] == "completed"
                            and printed == [str(i) for i in range(1, steps + 1)])
        notes = [line for line in log.read_text().splitlines() if line.startswith("compute")]
        report["notes"] = " / ".join(notes)[:300]
    except (TimeoutError, RuntimeError, OSError, subprocess.SubprocessError) as error:
        report["error"] = f"{type(error).__name__}: {error}"
    finally:
        if not report["passed"] and drains and drains[-1].poll() is None:
            # The CRIU job leads its own session. Let the drain reap it before exiting.
            subprocess.run(["compute", "worker", "cancel", job.name],
                           env=env, capture_output=True)
        for process in drains:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
    if report["passed"]:
        shutil.rmtree(work)
    else:
        report["logs kept in"] = str(work)
    return report


def steps_in(log):
    return [line for line in log.read_text().split() if line.isdigit()] if log.exists() else []


def main():
    build = Path(sys.argv[1]).resolve()
    steps = int(sys.argv[2]) if len(sys.argv) > 2 else 100
    arms = sys.argv[3:] or ["control", "in-place", "restart"]
    special = {"criu": run_criu, "compute": run_compute,
               "pause": lambda build, steps: run_compute(build, steps, pause=True)}
    unknown = set(arms) - {"control", "in-place", "restart", *special}
    if unknown:
        sys.exit(f"unknown arms: {' '.join(sorted(unknown))}")
    results = [special[name](build, steps) if name in special else run_arm(build, steps, name)
               for name in arms]
    for report in results:
        print("; ".join(f"{key}: {value}" for key, value in report.items()))
    # Suspending must make an in-place checkpoint harmless, or the harness is
    # broken. The criu arm passes only if GPU state survives a restore.
    expected = [r["passed"] for r in results if r["arm"] in ("in-place", "criu", "compute", "pause")]
    sys.exit(0 if expected and all(expected) else 1)


if __name__ == "__main__":
    main()
