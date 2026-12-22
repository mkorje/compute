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


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        test_recovery(sys.argv[1], Path(tmp), *sys.argv[2:])
