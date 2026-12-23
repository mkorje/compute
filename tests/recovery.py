"""Exercise the packaged DMTCP hook on a reflink-capable filesystem."""

import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time


WORKLOAD = """
import time
for i in range(50):
    with open("numbers", "a") as output:
        print(i, file=output)
    time.sleep(0.2)
"""


def interrupt(executable, job, runtime):
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
    process = subprocess.Popen(
        [executable, "queue-drain"], env=env, start_new_session=True
    )
    try:
        deadline = time.monotonic() + 8
        while not (runtime / "port").exists():
            if process.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError((job / "log").read_text())
            time.sleep(0.05)
        time.sleep(1)
        subprocess.run([executable, "checkpoint-active"], env=env, check=True, timeout=15)
        assert (job / "compute/jobs/task/current/work/numbers").is_file(), (job / "log").read_text()
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
        process.wait()

    # A later writer must not affect the committed checkpoint.
    (job / "work/numbers").write_text("stale")
    (job / "work/extra").touch()


def test_recovery(executable, root, previous=None):
    # The host may be a deployed worker with its own policy and monitor.
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    binary = previous or executable
    # Older packages predate the internal worker entry point.
    help_text = subprocess.check_output([binary, "--help"], text=True)
    prefix = [binary, "worker"] if "COMPUTE_SCHEDULER" in help_text else [binary]
    job_id = subprocess.check_output(
        [*prefix, "submit", "--", sys.executable, "-c", WORKLOAD], text=True
    ).strip()
    job = root / job_id
    interrupt(previous or executable, job, root / "first")
    interrupt(executable, job, root / "second")
    subprocess.run([executable, "queue-drain"], check=True, timeout=30)
    assert (job / "result").read_text() == "completed", (job / "log").read_text()
    assert not (job / "work/extra").exists()
    assert (job / "work/numbers").read_text().splitlines() == list(map(str, range(50)))


def test_several_processes(executable, root):
    """compute restores one DMTCP process, so a job with a child cannot be saved."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--interval", "1", "--", "sh", "-c", "sleep 600 & wait"],
        text=True,
    ).strip()
    job = root / job_id
    runtime = root / "runtime"
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
    process = subprocess.Popen(
        [executable, "queue-drain"], env=env, start_new_session=True
    )
    try:
        deadline = time.monotonic() + 20
        while not (job / "compute/jobs/task/multiprocess").exists():
            if process.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError((job / "log").read_text())
            time.sleep(0.1)
        started = time.monotonic()
        request = subprocess.run(
            [executable, "checkpoint-active"], env=env, capture_output=True, text=True, timeout=30
        )
        assert request.returncode != 0, request
        assert "more than one process" in request.stderr, request
        # Without the marker this waited 60 seconds for a usable image.
        assert time.monotonic() - started < 5
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
        process.wait()
    log = (job / "log").read_text()
    assert log.count("now has more than one process") == 1, log
    assert "could not save snapshot" not in log, log
    subprocess.run([executable, "queue-drain"], check=True, timeout=30)
    log = (job / "log").read_text()
    assert (job / "result").read_text().startswith("failed"), log
    assert "cannot resume: the job had more than one process" in log, log


if __name__ == "__main__":
    # Jobs cannot write to /tmp when the queue lives there, and DMTCP needs
    # it. Snapshots need a reflink-capable filesystem.
    base = os.environ.get("COMPUTE_TEST_DIR") or os.path.expanduser("~/.cache")
    os.environ.pop("TMPDIR", None)
    with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
        test_recovery(sys.argv[1], Path(tmp), *sys.argv[2:])
    with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
        test_several_processes(sys.argv[1], Path(tmp))
