"""Can DMTCP checkpoint and restart a CUDA process?

control   DMTCP checkpoints the running counter, then restarts it.
in-place  The driver first moves GPU state into host memory and releases
          the GPU. DMTCP checkpoints, and the process resumes in place.
restart   As in-place, but everything is killed and DMTCP restarts the
          image. A toggle joined to the restarted computation then asks
          the driver to restore the GPU state under the original PID.

A run passes only if the counter verifies its device memory at every
step, prints each step exactly once and exits successfully.

Usage: python3 run.py BUILD_DIR [STEPS]
"""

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
    result = subprocess.run(command, capture_output=True, text=True, env=ENV, timeout=60)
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
                command, stdout=stdout, stderr=stderr, start_new_session=True, env=ENV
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


def main():
    build = Path(sys.argv[1]).resolve()
    steps = int(sys.argv[2]) if len(sys.argv) > 2 else 100
    results = [run_arm(build, steps, name) for name in ("control", "in-place", "restart")]
    for report in results:
        print("; ".join(f"{key}: {value}" for key, value in report.items()))
    # The harness is sound if suspending makes an in-place checkpoint harmless.
    sys.exit(0 if results[1]["passed"] else 1)


if __name__ == "__main__":
    main()
