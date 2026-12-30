"""Copy a paused DMTCP job as if to another worker, and resume it there.

Usage: move.py COMPUTE paired|unpaired same|other, where COMPUTE is a packaged
build and the last argument says whether the queue has the same path there.
"""

import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

compute, files, path = sys.argv[1:]
STEPS = 60
WORKLOAD = f"""
import time
for i in range({STEPS}):
    with open("numbers", "a") as output:
        print(i, file=output)
    time.sleep(0.2)
"""


def wait(condition):
    end = time.monotonic() + 30
    while not condition():
        assert time.monotonic() < end, log.read_text()
        time.sleep(0.1)


# Paired files need a filesystem with reflinks.
base = Path(tempfile.mkdtemp(dir=os.environ.get("COMPUTE_TEST_DIR")))
queue = base / "queue"
(queue / "pending").mkdir(parents=True)
os.environ.update(COMPUTE_QUEUE_DIR=str(queue), COMPUTE_CAPACITY="")
if files == "paired":
    os.environ["COMPUTE_SNAPSHOT_WORK"] = "1"
job = subprocess.check_output(
    [compute, "worker", "submit", "--", sys.executable, "-c", WORKLOAD], text=True
).strip()
log = queue / job / "log"


def drain(slot):
    (base / slot).mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(base / slot))
    return subprocess.Popen([compute, "queue-drain"], env=env, start_new_session=True)


worker = drain("slot")
wait(lambda: (queue / job / "work/numbers").exists())
subprocess.run([compute, "worker", "pause", job], check=True)
wait(lambda: "paused after a checkpoint" in log.read_text())
os.killpg(worker.pid, signal.SIGKILL)
worker.wait()

# A copy over the network keeps neither inodes nor hard links.
moved = base / "moved"
subprocess.run(["cp", "-r", queue, moved], check=True)
queue.rename(base / "before")
if path == "same":
    moved.rename(queue)
    moved = queue
os.environ["COMPUTE_QUEUE_DIR"] = str(moved)
log = moved / job / "log"
subprocess.run([compute, "worker", "resume", job], check=True)
drain("another slot").wait(timeout=90)
print((moved / job / "result").read_text())
numbers = (moved / job / "work/numbers").read_text().split()
print("numbers as if never moved:", numbers == [str(i) for i in range(STEPS)])
print(log.read_text())
