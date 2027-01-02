"""Exercise the packaged DMTCP hook on a reflink-capable filesystem."""

import argparse
import ctypes
import gzip
import json
import os
from pathlib import Path
import resource
import signal
import subprocess
import sys
import tempfile
import threading
import time


WORKLOAD = """
import time
for i in range(STEPS):
    with open("numbers", "a") as output:
        print(i, file=output)
    time.sleep(0.2)
"""


CLOCKS = """
import time
for i in range(STEPS):
    with open("clocks", "a") as output:
        print(time.monotonic(), time.clock_gettime(time.CLOCK_BOOTTIME), file=output)
    time.sleep(1)
"""


def ahead(seconds):
    """Run a process in user and time namespaces whose clocks lead the host's."""
    uid, gid = os.getuid(), os.getgid()

    def enter():
        os.unshare(os.CLONE_NEWUSER | os.CLONE_NEWTIME)
        for name, data in [
            ("setgroups", "deny"),
            ("uid_map", f"{uid} {uid} 1"),
            ("gid_map", f"{gid} {gid} 1"),
            ("timens_offsets", f"monotonic {seconds} 0\nboottime {seconds} 0"),
        ]:
            with open(f"/proc/self/{name}", "w") as file:
                file.write(data)

    return enter


def interrupt(executable, job, runtime, output="numbers", preexec_fn=None):
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
    process = subprocess.Popen(
        [executable, "queue-drain"], env=env, start_new_session=True, preexec_fn=preexec_fn
    )
    try:
        deadline = time.monotonic() + 8
        while not (runtime / "port").exists():
            if process.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError((job / "log").read_text())
            time.sleep(0.05)
        time.sleep(1)
        subprocess.run([executable, "checkpoint-active"], env=env, check=True, timeout=15)
        assert (job / "compute/jobs/task/current/work" / output).is_file(), (job / "log").read_text()
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
        process.wait()
    # A restored job's coordinator writes its restart script beside the images.
    scripts = list((job / "work").glob("dmtcp_restart_script*"))
    assert not scripts, scripts

    # A later writer must not affect the committed checkpoint.
    (job / "work" / output).write_text("stale")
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
        [*prefix, "submit", "--", sys.executable, "-c", WORKLOAD.replace("STEPS", "50")],
        text=True,
    ).strip()
    job = root / job_id
    interrupt(previous or executable, job, root / "first")
    interrupt(executable, job, root / "second")
    subprocess.run([executable, "queue-drain"], check=True, timeout=30)
    assert (job / "result").read_text() == "completed", (job / "log").read_text()
    assert not (job / "work/extra").exists()
    assert (job / "work/numbers").read_text().splitlines() == list(map(str, range(50)))


def test_clocks(executable, root):
    """A restored job's clocks continue from its checkpoint, even after a reboot."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", CLOCKS.replace("STEPS", "8")],
        text=True,
    ).strip()
    job = root / job_id
    # The first run stands in for a boot that lasted a day longer than the
    # host's current one. The checkpoint interrupts one of the job's sleeps.
    day = 86400
    interrupt(executable, job, root / "runtime", "clocks", ahead(day))
    log = lambda: (job / "log").read_text()
    assert (job / "compute/jobs/task/clock").is_file(), log()
    # On the host's clocks the interrupted sleep would last a day.
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    assert (job / "result").read_text() == "completed", log()
    assert "'s clocks" not in log(), log()
    lines = (job / "work/clocks").read_text().splitlines()
    samples = [tuple(map(float, line.split())) for line in lines]
    assert len(samples) == 8, lines
    for clock in zip(*samples):
        assert clock[0] > day, lines
        steps = [b - a for a, b in zip(clock, clock[1:])]
        assert all(0 < step < 5 for step in steps), lines


def test_child_processes(executable, root):
    """A job restores with every child it had at the checkpoint, and no exited one."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    # The shell forks a short-lived sleep at every step besides its Python child.
    family = (
        f'{sys.executable} -c "$1" & i=0; while [ $i -lt 30 ]; do'
        " i=$((i+1)); echo $i >> shell; sleep 0.2; done; wait"
    )
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", "sh", "-c", family, "sh", WORKLOAD.replace("STEPS", "40")],
        text=True,
    ).strip()
    job, task = root / job_id, root / job_id / "compute/jobs/task"
    log = lambda: (job / "log").read_text()
    interrupt(executable, job, root / "first", "shell")
    interrupt(executable, job, root / "second", "shell")
    # A restore starts from one checkpoint and keeps no other.
    assert len(list(task.glob("generation-*"))) <= 2, log()
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    assert (job / "result").read_text() == "completed", log()
    assert (job / "work/shell").read_text().splitlines() == list(map(str, range(1, 31))), log()
    assert (job / "work/numbers").read_text().splitlines() == list(map(str, range(40))), log()
    for message in ("more than one process", "could not save snapshot", "no confirmed"):
        assert message not in log(), log()


def wait(what, condition, timeout=30):
    deadline = time.monotonic() + timeout
    while not condition():
        if time.monotonic() >= deadline:
            raise RuntimeError(f"timed out waiting for {what}")
        time.sleep(0.1)


def is_workload(proc, marker):
    try:
        argv = (proc / "cmdline").read_bytes().split(b"\0")
    except OSError:
        return False
    return argv[0] == os.fsencode(sys.executable) and any(marker in arg for arg in argv)


def test_failed_dump(executable, root):
    """A job that DMTCP ends mid-dump resumes from its last complete pair."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    workload = WORKLOAD.replace("STEPS", "60") + "# failed-dump-test\n"
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", workload], text=True
    ).strip()
    job, task = root / job_id, root / job_id / "compute/jobs/task"
    log = lambda: (job / "log").read_text()
    runtime = root / "runtime"
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
    drain = subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
    try:
        wait("the job", lambda: (runtime / "port").exists())
        checkpoint = [executable, "worker", "checkpoint", job_id]
        subprocess.run(checkpoint, check=True)
        wait("the first pair", lambda: "manual checkpoint complete" in log())
        # Writing beyond this size fails, like a full disk, but only for the
        # job's process and the compressor it starts for the next dump.
        (pid,) = [
            int(proc.name)
            for proc in Path("/proc").glob("[0-9]*")
            if is_workload(proc, b"failed-dump-test")
        ]
        resource.prlimit(pid, resource.RLIMIT_FSIZE, (4096, 4096))
        subprocess.run(checkpoint, check=True)
        wait("the failed dump", lambda: "ended while writing a checkpoint" in log())
        drain.wait(timeout=60)
    finally:
        if drain.poll() is None:
            os.killpg(drain.pid, signal.SIGKILL)
        drain.wait()
    assert drain.returncode == 0, log()
    assert (job / "result").read_text() == "completed", log()
    assert (job / "work/numbers").read_text().splitlines() == list(map(str, range(60))), log()
    assert log().count("ended while writing a checkpoint") == 1, log()
    assert log().count("manual checkpoint complete") == 1, log()
    assert "manual checkpoint failed: the job ended while writing" in log(), log()
    assert not list(task.glob("**/*.temp")), log()


HOLDING = WORKLOAD.replace(
    "    time",
    """    import os
    if os.path.exists("fail"):
        os._exit(3)
    if os.path.exists("hold"):
        held = open(open("hold").read())
        os.remove("hold")
    time""",
).replace("STEPS", "50")


def check_pace(executable, job):
    """The JOB's last checkpoint took little time, so the next follows soon."""
    # The supervisor records the time once it notices the checkpoint.
    newest = lambda: max((job / "compute/jobs/task").glob("*/froze"), default=None,
                         key=lambda path: path.stat().st_mtime)
    wait("the time that a checkpoint took", newest)
    assert 0 < int(newest().read_text()) < 30_000, newest().read_text()
    record = json.loads(
        subprocess.check_output([executable, "worker", "inspect", job.name, "--json"])
    )
    assert 900 <= record["checkpoint_interval_s"] < 3600 * 3, record


def checkpoint_twice(executable, root):
    """Interrupt a job without paired files after two checkpoints, the second
    of which holds a file open that is gone since. Return its directory."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_CAPACITY="")
    os.environ.pop("COMPUTE_SNAPSHOT_WORK", None)
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", HOLDING], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    runtime = root / "runtime"
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
    held = Path(tempfile.gettempdir()) / f"compute-held-{job_id}"
    held.touch()
    drain = subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
    try:
        wait("the job", lambda: (job / "work/numbers").exists())
        for count in (1, 2):
            subprocess.run([executable, "worker", "checkpoint", job_id], check=True)
            wait("a checkpoint", lambda: "manual checkpoint" in log().splitlines()[-1]
                 and log().count("manual checkpoint") == count)
            assert log().count("manual checkpoint complete") == count, log()
            if count == 1:
                (job / "work/new").write_text(str(held))
                (job / "work/new").rename(job / "work/hold")
                wait("the open file", lambda: not (job / "work/hold").exists())
        check_pace(executable, job)
    finally:
        os.killpg(drain.pid, signal.SIGKILL)
        drain.wait()
        held.unlink()
    return job


def test_unpaired_checkpoint(executable, root):
    """Without paired files, a requested checkpoint is still made durable, and
    a restored job that fails by itself ends with its own exit status."""
    job = checkpoint_twice(executable, root)
    log = (job / "log").read_text
    # The restored job needs its open file again.
    held = Path(tempfile.gettempdir()) / f"compute-held-{job.name}"
    held.touch()
    (job / "work/fail").touch()
    try:
        subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    finally:
        held.unlink()
    assert (job / "result").read_text() == "failed (exit status: 3)", log()
    assert "could not" not in log(), log()
    assert len(list((job / "compute/jobs/task").glob("generation-*"))) == 2, log()


def test_unrestorable_checkpoint(executable, root):
    """A checkpoint that DMTCP cannot restore makes way for the one before it."""
    job = checkpoint_twice(executable, root)
    task, log = job / "compute/jobs/task", (job / "log").read_text
    # DMTCP cannot reopen a file to read that is gone, like one in the
    # private /tmp of a worker that has restarted.
    newer = max(task.glob("generation-*"))
    subprocess.run([executable, "queue-drain"], check=True, timeout=120)
    assert (job / "result").read_text() == "completed", log()
    rejection = f"checkpoint {newer.name.replace('-', ' ')} could not be restored"
    assert log().count(rejection) == 1, log()
    assert log().count("trying it again") == log().count("trying another") == 1, log()
    assert not newer.exists() and not (task / "rejected").exists(), log()
    assert (job / "work/numbers").read_text().splitlines()[-1] == "49", log()


def test_hung_restore(executable, root):
    """A restore that hangs ends, and makes way for the checkpoint before it."""
    job = checkpoint_twice(executable, root)
    task, log = job / "compute/jobs/task", (job / "log").read_text
    # DMTCP waits for ever at the end of an image that was cut short before
    # gzip compressed it, which gzip's own check cannot see.
    newer = max(task.glob("generation-*"))
    (image,) = newer.glob("*.dmtcp")
    data = gzip.decompress(image.read_bytes())
    image.write_bytes(gzip.compress(data[: len(data) // 2], 1))
    # Longer than a restored job must run to pass its restore test.
    env = dict(os.environ, COMPUTE_RESTORE_PATIENCE="12")
    subprocess.run([executable, "queue-drain"], env=env, check=True, timeout=120)
    assert (job / "result").read_text() == "completed", log()
    before, _, after = log().partition("DMTCP stopped reading the checkpoint")
    assert "survived a restore" not in before, log()
    rejection = f"checkpoint {newer.name.replace('-', ' ')} could not be restored"
    assert after.count(rejection) == 1, log()
    assert not newer.exists() and not (task / "restoring").exists(), log()
    assert (job / "work/numbers").read_text().splitlines()[-1] == "49", log()


def test_hung_reconnection(executable, root):
    """A restore that hangs once its image is loaded ends in the same way."""
    job = checkpoint_twice(executable, root)
    task, log = job / "compute/jobs/task", (job / "log").read_text
    newer = max(task.glob("generation-*"))
    # DMTCP waits for a writer when it reopens the job's file.
    held = Path(tempfile.gettempdir()) / f"compute-held-{job.name}"
    os.mkfifo(held)
    env = dict(os.environ, COMPUTE_RESTORE_PATIENCE="12")
    try:
        subprocess.run([executable, "queue-drain"], env=env, check=True, timeout=120)
    finally:
        held.unlink()
    assert (job / "result").read_text() == "completed", log()
    before, _, after = log().partition("DMTCP did not bring back every process")
    assert "survived a restore" not in before, log()
    rejection = f"checkpoint {newer.name.replace('-', ' ')} could not be restored"
    assert after.count(rejection) == 1, log()
    assert not newer.exists() and not (task / "restoring").exists(), log()
    assert (job / "work/numbers").read_text().splitlines()[-1] == "49", log()


def test_chosen_checkpoint(executable, root):
    """A job goes back to the checkpoint that the user chose, and returns to
    the newer one if it cannot."""
    for damaged in (False, True):
        queue = root / str(damaged)
        queue.mkdir()
        job = checkpoint_twice(executable, queue)
        task, log = job / "compute/jobs/task", (job / "log").read_text
        older, newer = sorted(
            int(path.name.removeprefix("generation-")) for path in task.glob("generation-*")
        )
        if damaged:
            (image,) = (task / f"generation-{older}").glob("*.dmtcp")
            image.write_bytes(image.read_bytes()[:-100])
        choose = [executable, "worker", "restore", job.name]
        assert "SIZE" in subprocess.check_output(choose, text=True)
        subprocess.run([*choose, str(older)], check=True)
        # The newer checkpoint needs this file, and the older one does not.
        held = Path(tempfile.gettempdir()) / f"compute-held-{job.name}"
        if damaged:
            held.touch()
        try:
            subprocess.run([executable, "queue-drain"], check=True, timeout=60)
        finally:
            held.unlink(missing_ok=True)
        assert (job / "result").read_text() == "completed", log()
        assert f"going back to checkpoint {older}, as requested" in log(), log()
        assert "could not be restored" not in log(), log()
        returned = f"the job returns to checkpoint {newer} instead"
        assert log().count(returned) == int(damaged), log()
        # Without another checkpoint, the newer one is still there.
        kept = task / (f"generation-{newer}" if damaged else f"aside-{newer}")
        assert kept.is_dir() and not (job / "restore_from").exists(), log()
        assert (job / "work/numbers").read_text().splitlines()[-1] == "49", log()


TICKING = """
import os, time
for i in range(80):
    with open(os.path.join(os.environ["HOME"], "ticks"), "a") as output:
        print(i, time.monotonic(), file=output)
    time.sleep(0.2)
"""


def test_choice_while_running(executable, root):
    """A running job goes on if the chosen checkpoint is damaged, and else
    goes back to it with the clocks that it had then."""
    for paired in (True, False):
        queue = root / str(paired)
        (queue / "pending").mkdir(parents=True)
        os.environ.update(COMPUTE_QUEUE_DIR=str(queue), COMPUTE_CAPACITY="")
        os.environ.pop("COMPUTE_SNAPSHOT_WORK", None)
        if paired:
            os.environ["COMPUTE_SNAPSHOT_WORK"] = "1"
        worker = lambda *args: subprocess.check_output([executable, "worker", *args], text=True)
        job_id = worker("submit", "--", sys.executable, "-c", TICKING).strip()
        job = queue / job_id
        task, log = job / "compute/jobs/task", lambda: (job / "log").read_text()
        kept = lambda: json.loads(worker("inspect", job_id, "--json"))["checkpoints"]
        ticks = lambda: [line.split() for line in (job / "home/ticks").read_text().splitlines()]

        def save(count):
            worker("checkpoint", job_id)
            wait("a checkpoint", lambda: log().count("manual checkpoint complete") == count)

        runtime = queue / "runtime"
        runtime.mkdir()
        env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
        drain = subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
        try:
            wait("the job", lambda: (job / "home/ticks").exists())
            save(1)
            # The job's only checkpoint is damaged, and the job must not end.
            (only,) = kept()
            (image,) = (task / "current" if paired else task / "generation-1").glob("*.dmtcp")
            whole, times = image.read_bytes(), image.stat()
            image.write_bytes(whole[:-100])
            os.utime(image, ns=(times.st_atime_ns, times.st_mtime_ns))
            worker("restore", job_id, str(only["number"]))
            wait("the refusal", lambda: "did not pass its check, so the job goes on" in log())
            assert "stopped" not in log() and not (job / "restore").exists(), log()
            image.write_bytes(whole)
            os.utime(image, ns=(times.st_atime_ns, times.st_mtime_ns))
            time.sleep(4)
            save(2)
            older, newer = (c["number"] for c in kept())
            # As on a full disk, the drain cannot hand the request over.
            (job / "restore_from").mkdir()
            worker("restore", job_id, str(older))
            wait("the second refusal", lambda: "cannot be handed over" in log())
            assert "stopped" not in log() and not (job / "restore").exists(), log()
            (job / "restore_from").rmdir()
            worker("restore", job_id, str(older))
            back = lambda: [
                (float(before[1]), float(after[1]))
                for before, after in zip(ticks(), ticks()[1:])
                if int(after[0]) <= int(before[0])
            ]
            wait("the job to go back", back)
            # Its clock is seconds behind where it was, not ahead of it.
            ((before, after),) = back()
            assert after < before - 2, (before, after)
            wait("the restore", lambda: not (task / "restoring").exists())
            save(3)
            numbers = [c["number"] for c in kept()]
            assert numbers == [older, newer + 1], numbers
        finally:
            os.killpg(drain.pid, signal.SIGKILL)
            drain.wait()
    os.environ.pop("COMPUTE_SNAPSHOT_WORK", None)


def test_damaged_newest(executable, root):
    """A job whose newest checkpoint is damaged keeps the files that it wrote
    since, though its restore starts over with the older one's clocks."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_CAPACITY="", COMPUTE_SNAPSHOT_WORK="1")
    (root / "pending").mkdir()
    submit = [executable, "worker", "submit", "--", sys.executable, "-c", TICKING]
    job = root / subprocess.check_output(submit, text=True).strip()
    task, log = job / "compute/jobs/task", (job / "log").read_text
    drains = []

    def drain(name):
        runtime = root / name
        runtime.mkdir()
        env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
        drains.append(subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True))

    try:
        drain("first")
        wait("the job", lambda: (job / "home/ticks").exists())
        for count in (1, 2):
            subprocess.run([executable, "worker", "checkpoint", job.name], check=True)
            wait("a checkpoint", lambda: log().count("manual checkpoint complete") == count)
        os.killpg(drains[0].pid, signal.SIGKILL)
        drains[0].wait()
        (image,) = (task / "current").glob("*.dmtcp")
        image.write_bytes(image.read_bytes()[:-100])
        (job / "work/unsaved").touch()
        drain("second")
        wait("the restore", lambda: "so the job resumes from the one before it" in log()
             and (task / "interrupted").exists() and not (task / "restoring").exists())
        assert (task / "clock").read_text() == (task / "current/clock").read_text(), log()
        assert (task / "interrupted/unsaved").exists(), log()
        assert not (job / "work/unsaved").exists(), log()
    finally:
        for process in drains:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
            process.wait()
        os.environ.pop("COMPUTE_SNAPSHOT_WORK", None)


def test_unreported_restore(executable, root):
    """A job that runs again but could not say so is left alone."""
    job = checkpoint_twice(executable, root)
    task, log = job / "compute/jobs/task", (job / "log").read_text
    held = Path(tempfile.gettempdir()) / f"compute-held-{job.name}"
    os.mkfifo(held)
    # Less than the job still has to run.
    env = dict(os.environ, COMPUTE_RESTORE_PATIENCE="3")
    drain = subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
    try:
        wait("the restore", (task / "restoring").exists)
        (task / "resumed").chmod(0)
        # DMTCP waits here until the file has a writer.
        writer = []
        opener = threading.Thread(target=lambda: writer.append(open(held, "w")), daemon=True)
        opener.start()
        opener.join(30)
        assert writer, log()
        drain.wait(timeout=60)
    finally:
        if drain.poll() is None:
            os.killpg(drain.pid, signal.SIGKILL)
        drain.wait()
        held.unlink()
    assert "cannot report the restored process" in log(), log()
    assert (job / "result").read_text() == "completed", log()
    assert "did not bring back" not in log() and "could not be restored" not in log(), log()
    assert (job / "work/numbers").read_text().splitlines()[-1] == "49", log()


def hold_back(root, done):
    """Let compressors that write below ROOT run for only a moment at a time."""
    turns = 0
    while not done.wait(0.02):
        turns += 1
        for proc in Path("/proc").glob("[0-9]*"):
            try:
                if (proc / "comm").read_text().endswith("gzip\n") and os.readlink(
                    proc / "fd/1"
                ).startswith(f"{root}/"):
                    os.kill(int(proc.name), signal.SIGSTOP if turns % 20 else signal.SIGCONT)
            except OSError:
                pass


def test_slow_dump(executable, root):
    """A checkpoint takes as long as it needs while DMTCP writes its image."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_CAPACITY="")
    os.environ.pop("COMPUTE_SNAPSHOT_WORK", None)
    (root / "pending").mkdir()
    # As with an image too large for the patience.
    workload = "import os; held = os.urandom(400 << 20)" + WORKLOAD.replace("STEPS", "100000")
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", workload], text=True
    ).strip()
    job, log = root / job_id, (root / job_id / "log").read_text
    runtime = root / "runtime"
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime), COMPUTE_CHECKPOINT_PATIENCE="4")
    done = threading.Event()
    threading.Thread(target=hold_back, args=(root, done), daemon=True).start()
    drain = subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
    try:
        wait("the job", lambda: (job / "work/numbers").exists())
        started = time.monotonic()
        subprocess.run([executable, "worker", "checkpoint", job_id], check=True)
        wait("the checkpoint", lambda: "manual checkpoint" in log(), 120)
        assert "manual checkpoint complete" in log(), log()
        took = time.monotonic() - started
        assert took > 5, "the image was no test of this"
        # Neither a cancellation nor a time limit waits for the next one.
        limited = subprocess.check_output(
            [executable, "worker", "submit", "--time-limit", "6s", "--preflight", "4s", "--"]
            + [sys.executable, "-c", workload],
            text=True,
        ).strip()
        subprocess.run([executable, "worker", "checkpoint", job_id], check=True)
        wait("the next image", lambda: list((job / "compute/jobs/task").glob("*/*.temp")))
        started = time.monotonic()
        subprocess.run([executable, "worker", "cancel", job_id], check=True)
        assert (job / "result").read_text() == "cancelled", log()
        assert time.monotonic() - started < took / 2, "the cancellation waited"
        drain.wait(timeout=60)
        assert (root / limited / "result").read_text() == "timed out"
        assert list((root / limited / "compute/jobs/task").glob("*/*.temp")), "it had no image to write"
        assert int((root / limited / "runtime_ms").read_text()) < 6000 + 1000 * took / 2
    finally:
        done.set()
        if drain.poll() is None:
            os.killpg(drain.pid, signal.SIGKILL)
        drain.wait()


def test_busy_shell(executable, root):
    """A job that keeps starting programs can be checkpointed again and again."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    submit = [executable, "worker", "submit", "--"]
    # With several processes, some run on before others after a checkpoint.
    # One program runs another here, and DMTCP must not lose track of any.
    family = 'for i in 1 2 3; do sh -c "$1" & "$2" -c "$3" "$4" & done; wait'
    busy = "until [ -e finish ]; do env env sleep 0.002; done"
    spawner = (
        "import os, subprocess, sys\n"
        "while not os.path.exists('finish'): subprocess.run([sys.executable, '-c', sys.argv[1]])"
    )
    tracked = "'libdmtcp' in open('/proc/self/maps').read() or open('lost', 'w')"
    job_id = subprocess.check_output(
        [*submit, "sh", "-c", family, "sh", busy, sys.executable, spawner, tracked], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    runtime = root / "runtime"
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
    drain = subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
    try:
        wait("the job", lambda: (runtime / "port").exists())
        # Without nix/dmtcp-fork.patch, most runs fail.
        for count in range(1, 31):
            subprocess.run([executable, "worker", "checkpoint", job_id], check=True, stdout=subprocess.DEVNULL)
            done = lambda: log().count("manual checkpoint complete") >= count
            deadline = time.monotonic() + 30
            while not done():
                assert drain.poll() is None and time.monotonic() < deadline, log()
                time.sleep(0.1)
        (job / "work/finish").touch()
        drain.wait(timeout=60)
    finally:
        if drain.poll() is None:
            os.killpg(drain.pid, signal.SIGKILL)
        drain.wait()
    assert (job / "result").read_text() == "completed", log()
    assert not (job / "work/lost").exists(), log()
    for message in ("without checkpoints", "Terminating"):
        assert message not in log(), log()


def test_replaced_program(executable, root):
    """A program does not lose memory to the one that it replaced in a process."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    # DMTCP reserves room for a restore, the only shared mapping without access.
    # If it takes the place of the last program's, it has unmapped what was there.
    reserved = (
        "import os, sys\n"
        "with open('reserved', 'a') as out:\n"
        "    for line in open('/proc/self/maps'):\n"
        "        if ' ---s ' in line: print(line.split('-')[0], file=out)\n"
        "if len(sys.argv) < 5: os.execv(sys.executable, sys.orig_argv + ['again'])"
    )
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", reserved], text=True
    ).strip()
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    job = root / job_id
    assert (job / "result").read_text() == "completed", (job / "log").read_text()
    places = (job / "work/reserved").read_text().split()
    assert len(places) == 5 and len(set(places)) == 5, places


FAILED_FORK = """
import errno, os, resource
limits = resource.getrlimit(resource.RLIMIT_NPROC)
resource.setrlimit(resource.RLIMIT_NPROC, (0, limits[1]))
try:
    if os.fork() == 0:
        os._exit(0)
    print("the fork went through")
except OSError as error:
    print(errno.errorcode[error.errno])
"""


def test_failed_fork(executable, root):
    """A job learns why it could not start a process."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", FAILED_FORK], text=True
    ).strip()
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    log = (root / job_id / "log").read_text()
    assert (root / job_id / "result").read_text() == "completed", log
    assert "EAGAIN" in log.split(), log


def test_forked_files(executable, root):
    """A process restores with the files that it opened itself, not with its siblings'."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    # Each process opens its file between its fork and the first checkpoint.
    writers = (
        "write() { exec 3>>$1; i=0; while [ $i -lt 30 ]; do"
        " i=$((i+1)); echo $1$i >&3; sleep 0.2; done; }; write a & write b & write c & wait"
    )
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", "sh", "-c", writers], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    interrupt(executable, job, root / "first", "a")
    interrupt(executable, job, root / "second", "b")
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    assert (job / "result").read_text() == "completed", log()
    for name in "abc":
        lines = (job / "work" / name).read_text().split()
        assert lines == [f"{name}{i}" for i in range(1, 31)], (name, lines, log())
    for message in ("could not save snapshot", "no confirmed"):
        assert message not in log(), log()


THREAD = """
import threading, time
def work():
    for i in range(30):
        with open("numbers", "a") as output:
            print(i, file=output)
        time.sleep(0.2)
threading.Thread(target=work).start()
"""


def test_join(executable, root):
    """A job that waits for one of its threads ends after a restore."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", THREAD], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    interrupt(executable, job, root / "first")
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    assert (job / "result").read_text() == "completed", log()
    numbers = (job / "work/numbers").read_text().splitlines()
    assert numbers == list(map(str, range(30))), (numbers, log())


WORKERS = """
import os, socket, time
def serve(end):
    while message := end.recv(99):
        end.send(message)
workers = []
for _ in range(2):
    ours, theirs = socket.socketpair()
    if os.fork() == 0:
        ours.close()
        for earlier in workers:
            earlier.close()
        serve(theirs)
        os._exit(0)
    theirs.close()
    workers.append(ours)
for i in range(30):
    for worker in workers:
        worker.send(b"%d\\n" % i)
    with open("numbers", "ab") as output:
        for worker in workers:
            output.write(worker.recv(99))
    time.sleep(0.2)
"""


def test_forked_workers(executable, root):
    """A job restores with processes that it forked and that each have a socket."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", WORKERS], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    for name in ("first", "second"):
        interrupt(executable, job, root / name)
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    assert (job / "result").read_text() == "completed", log()
    numbers = (job / "work/numbers").read_text().split()
    assert numbers == [str(i // 2) for i in range(60)], (numbers, log())


NAMELESS = """
import os, time
file = os.open("nameless", os.O_RDWR | os.O_CREAT)
os.unlink("nameless")
for i in range(30):
    os.write(file, b"%d\\n" % i)
    with open("numbers", "wb") as output:
        output.write(os.pread(file, 999, 0))
    time.sleep(0.2)
"""


def test_deleted_file(executable, root):
    """A job restores with the contents of a file that it has deleted."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", NAMELESS], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    for name in ("first", "second"):
        interrupt(executable, job, root / name)
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    assert (job / "result").read_text() == "completed", log()
    numbers = (job / "work/numbers").read_text().splitlines()
    assert numbers == list(map(str, range(30))), (numbers, log())
    assert not (job / "work/nameless").exists()


NEVER_NAMED = """
import fcntl, mmap, os, select, struct, tempfile, termios, time, tty
file = tempfile.TemporaryFile(dir=".", buffering=0)
shared = tempfile.TemporaryFile(dir=".", buffering=0)
shared.truncate(4096)
memory = mmap.mmap(shared.fileno(), 4096)
# Only another process shares memory with this one.
clock = tempfile.TemporaryFile(dir=".", buffering=0)
clock.truncate(4096)
ticker = os.fork()
if ticker == 0:
    ticks = mmap.mmap(clock.fileno(), 4096)
    while True:
        ticks[0] = (ticks[0] + 1) % 256
        time.sleep(0.01)
# Two files that had the same name. After a restore, the kernel can also give a
# nameless file the made-up name of an earlier one.
twins = [b"one", b"two"]
for i, text in enumerate(twins):
    twins[i] = text, open("twin", "w+b", buffering=0)
    os.unlink("twin")
    twins[i][1].write(text)
# The kernel uses the names of closed terminals again.
for _ in range(300):
    for end in os.openpty():
        os.close(end)
host, guest = os.openpty()
tty.setraw(guest)
fcntl.ioctl(guest, termios.TIOCSWINSZ, struct.pack("HHHH", 33, 77, 0, 0))
child, shell = os.forkpty()
if child == 0:
    script = "stty -echo -onlcr; while read -r line; do echo $line $line; done"
    os.execvp("sh", ["sh", "-c", script])
time.sleep(0.5)
for i in range(30):
    file.write(b"%d\\n" % i)
    os.write(host, b"%d\\n" % i)
    os.write(shell, b"%d\\n" % i)
    # A checkpoint does not save what is on its way through a terminal.
    heard = [os.read(fd, 99) for fd in (guest, shell) if select.select([fd], [], [], 2)[0]]
    size = os.get_terminal_size(host)
    memory[i] = 1
    if os.pread(shared.fileno(), i + 2, 0) != b"\\1" * (i + 1) + b"\\0":
        raise SystemExit("the file differs from the memory shared with it")
    with open("terminals", "a") as output:
        print(*heard, *size, file=output)
    with open("numbers", "wb") as output:
        output.write(os.pread(file.fileno(), 999, 0))
    if any(os.pread(twin.fileno(), 9, 0) != text for text, twin in twins):
        raise SystemExit("two files have become one")
    before = os.pread(clock.fileno(), 1, 0)
    time.sleep(0.2)
    if os.pread(clock.fileno(), 1, 0) == before:
        raise SystemExit("the file differs from the memory of the other process")
os.kill(ticker, 9)
"""


def test_never_named(executable, root):
    """A job restores with files that never had a name and with terminals."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", NEVER_NAMED], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    for name in ("first", "second"):
        interrupt(executable, job, root / name)
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    assert (job / "result").read_text() == "completed", log()
    numbers = (job / "work/numbers").read_text().splitlines()
    assert numbers == list(map(str, range(30))), (numbers, log())
    terminals = (job / "work/terminals").read_text().splitlines()
    expected = r"b'29\n' b'29 29\n' 77 33"
    assert len(terminals) == 30 and terminals[-1] == expected, (terminals, log())


def test_lost_deleted_file(executable, root):
    """A job that cannot save a file that it has deleted resumes from before."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    workload = NAMELESS + "# lost-file-test\n"
    workload = workload.replace("for i", "os.ftruncate(file, 1 << 20)\nfor i", 1)
    workload = workload.replace("999, 0)", "999, 0).rstrip(b'\\0')")
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", workload], text=True
    ).strip()
    job, task = root / job_id, root / job_id / "compute/jobs/task"
    log = lambda: (job / "log").read_text()
    runtime = root / "runtime"
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
    drain = subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
    try:
        wait("the job", lambda: (job / "work/numbers").exists())
        checkpoint = [executable, "worker", "checkpoint", job_id]
        subprocess.run(checkpoint, check=True)
        wait("the first pair", lambda: "manual checkpoint complete" in log())
        (pid,) = [
            int(proc.name)
            for proc in Path("/proc").glob("[0-9]*")
            if is_workload(proc, b"lost-file-test")
        ]
        # DMTCP copies the file before it begins an image.
        resource.prlimit(pid, resource.RLIMIT_FSIZE, (4096, 4096))
        subprocess.run(checkpoint, check=True)
        drain.wait(timeout=60)
    finally:
        if drain.poll() is None:
            os.killpg(drain.pid, signal.SIGKILL)
        drain.wait()
    assert (job / "result").read_text() == "completed", log()
    assert (job / "work/numbers").read_text().splitlines() == list(map(str, range(30))), log()
    assert log().count("ended while writing a checkpoint") == 1, log()
    assert not list(task.glob("**/*.temp")), log()


def test_lost_child_image(executable, root):
    """A job whose child dies writing its image resumes from its last complete pair."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    family = (
        f'{sys.executable} -c "$1" & i=0; while [ $i -lt 30 ]; do'
        " i=$((i+1)); echo $i >> shell; sleep 0.2; done; wait"
    )
    workload = WORKLOAD.replace("STEPS", "40") + "# lost-child-test\n"
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", "sh", "-c", family, "sh", workload], text=True
    ).strip()
    job, task = root / job_id, root / job_id / "compute/jobs/task"
    log = lambda: (job / "log").read_text()
    runtime = root / "runtime"
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
    drain = subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
    try:
        wait("the job", lambda: (runtime / "port").exists())
        wait("the child", lambda: (job / "work/numbers").exists())
        checkpoint = [executable, "worker", "checkpoint", job_id]
        subprocess.run(checkpoint, check=True)
        wait("the first pair", lambda: "manual checkpoint complete" in log())
        check_pace(executable, job)
        # Only the child's next image fails, and the shell's completes.
        (pid,) = [
            int(proc.name)
            for proc in Path("/proc").glob("[0-9]*")
            if is_workload(proc, b"lost-child-test")
        ]
        resource.prlimit(pid, resource.RLIMIT_FSIZE, (4096, 4096))
        subprocess.run(checkpoint, check=True)
        wait("the lost image", lambda: "ended while writing its checkpoint image" in log(), timeout=60)
        drain.wait(timeout=60)
    finally:
        if drain.poll() is None:
            os.killpg(drain.pid, signal.SIGKILL)
        drain.wait()
    assert drain.returncode == 0, log()
    assert (job / "result").read_text() == "completed", log()
    assert (job / "work/shell").read_text().splitlines() == list(map(str, range(1, 31))), log()
    assert (job / "work/numbers").read_text().splitlines() == list(map(str, range(40))), log()
    assert log().count("ended while writing a checkpoint") == 1, log()
    assert not list(task.glob("**/*.temp")), log()


LINKED = """
import mmap, os, time
file = os.open("name", os.O_RDWR | os.O_CREAT)
os.ftruncate(file, 4096)
memory = mmap.mmap(file, 4096)
os.link("name", "other")
os.unlink("name")
for i in range(1, 31):
    memory[i] = i
    with open("numbers", "a") as output:
        print(max(os.pread(file, 4096, 0)), file=output)
    time.sleep(0.2)
"""


def test_lost_name(executable, root):
    """A file that lost the name a job opened it by stays one with its memory."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", LINKED], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    for name in ("first", "second"):
        interrupt(executable, job, root / name)
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    assert (job / "result").read_text() == "completed", log()
    numbers = (job / "work/numbers").read_text().split()
    assert numbers == list(map(str, range(1, 31))), (numbers, log())


def test_full_pause_after_gpu_pause(executable, root):
    """A job that a GPU pause suspended is saved once the pause is a full one."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    worker = [executable, "worker"]
    job_id = subprocess.check_output(
        [*worker, "submit", "--", sys.executable, "-c", WORKLOAD.replace("STEPS", "50")], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    numbers = job / "work/numbers"
    lines = lambda: numbers.read_text().splitlines() if numbers.exists() else []
    runtime = root / "runtime"
    runtime.mkdir()
    env = dict(os.environ, COMPUTE_RUNTIME=str(runtime))
    drain = subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
    try:
        wait("the job", lambda: len(lines()) >= 5)
        subprocess.run([*worker, "pause", "--gpu"], check=True)
        wait("the GPU pause", lambda: "suspended in memory" in log())
        before = lines()
        time.sleep(2)
        assert lines() == before, log()
        assert "paused after a checkpoint" not in log(), log()
        subprocess.run([*worker, "pause"], check=True)
        wait("the checkpoint", lambda: "paused after a checkpoint" in log())
        assert not (job / "result").exists(), log()
        assert not (job / "gpu_wait").exists(), log()
        subprocess.run([*worker, "resume"], check=True)
        drain.wait(timeout=60)
    finally:
        if drain.poll() is None:
            os.killpg(drain.pid, signal.SIGKILL)
        drain.wait()
    assert (job / "result").read_text() == "completed", log()
    assert lines() == list(map(str, range(50))), log()


EXITED = """
import multiprocessing, os, subprocess, time
open("numbers", "w").close()
children = [
    subprocess.Popen(["sh", "-c", "exit 3"]),
    subprocess.Popen(["sleep", "99"], start_new_session=True),
    subprocess.Popen(["false"]),
]
children[1].kill()
worker = multiprocessing.get_context("fork").Process(target=os._exit, args=(4,))
worker.start()
for i in range(30):
    with open("numbers", "a") as output:
        print(i, file=output)
    time.sleep(0.2)
# This one must not get the process ID of another.
children.append(subprocess.Popen(["sh", "-c", "exit 5"]))
print("statuses", [child.wait() for child in children])
worker.join(10)
print("worker", worker.is_alive(), worker.exitcode)
"""


def test_exited_children(executable, root):
    """A job learns after a restore how children ended that it had not waited for."""
    os.environ.update(COMPUTE_QUEUE_DIR=str(root), COMPUTE_SNAPSHOT_WORK="1", COMPUTE_CAPACITY="")
    (root / "pending").mkdir()
    job_id = subprocess.check_output(
        [executable, "worker", "submit", "--", sys.executable, "-c", EXITED], text=True
    ).strip()
    job = root / job_id
    log = lambda: (job / "log").read_text()
    for name in ("first", "second"):
        interrupt(executable, job, root / name)
    subprocess.run([executable, "queue-drain"], check=True, timeout=60)
    assert (job / "result").read_text() == "completed", log()
    assert "statuses [3, -9, 1, 5]" in log(), log()
    assert "worker False 4" in log(), log()
    numbers = (job / "work/numbers").read_text().split()
    assert numbers == list(map(str, range(30))), (numbers, log())


def test_memory_eviction(executable, root):
    """A pause for memory alone checkpoints only the job chosen to free it."""
    monitor = root / "monitor"
    monitor.mkdir()
    (root / "pending").mkdir()
    os.environ.update(
        COMPUTE_QUEUE_DIR=str(root),
        COMPUTE_SNAPSHOT_WORK="1",
        COMPUTE_CAPACITY="automatic=1\ncpuReserve=0",
        COMPUTE_PRESSURE_DIR=str(monitor),
    )
    clear = "action=run mode=background reason=clear cpu_pct=100 other_cpus=0"
    state = [clear]
    stop = threading.Event()

    # Act as the monitor, whose state expires after 20 seconds.
    def publish():
        while not stop.is_set():
            (monitor / "state.new").write_text(state[0])
            os.replace(monitor / "state.new", monitor / "state")
            stop.wait(1)

    threading.Thread(target=publish, daemon=True).start()
    submit = [executable, "worker", "submit", "--cpus", "1", "--memory", "64M"]
    low = subprocess.check_output(
        [*submit, "--priority", "low", "--", sys.executable, "-c", WORKLOAD.replace("STEPS", "100")],
        text=True,
    ).strip()
    gate = "while ! test -f release; do echo >> beats; sleep 0.1; done"
    plain = subprocess.check_output(
        [*submit, "--no-checkpoint", "--", "sh", "-c", gate], text=True
    ).strip()
    low, plain = root / low, root / plain
    drains = []
    try:
        for slot in ("a", "b"):
            runtime = root / f"runtime-{slot}"
            runtime.mkdir()
            env = dict(os.environ, COMPUTE_SLOT="cpu", COMPUTE_RUNTIME=str(runtime))
            drains.append(
                subprocess.Popen([executable, "queue-drain"], env=env, start_new_session=True)
            )
        numbers = low / "work/numbers"
        count = lambda: len(numbers.read_text().splitlines()) if numbers.exists() else 0
        wait("the low-priority job", lambda: count() >= 5)
        wait("the plain job", lambda: (plain / "work/beats").exists())
        state[0] = "action=hold mode=background reason=memory-reserve cpu_pct=100 other_cpus=0 shortfall_mib=1"
        log = lambda: (low / "log").read_text()
        wait("the chosen job's checkpoint", lambda: "paused after a checkpoint" in log())
        assert "chosen to free memory" in log(), log()
        assert not (low / "result").exists(), log()
        before = (count(), (plain / "work/beats").stat().st_size)
        time.sleep(3)
        # The chosen job waits in the queue while the other keeps running.
        assert count() == before[0], log()
        assert (plain / "work/beats").stat().st_size > before[1]
        assert "suspended" not in (plain / "log").read_text()
        state[0] = clear
        wait("the restored job", lambda: (low / "result").exists(), timeout=60)
        (plain / "work/release").touch()
        for drain in drains:
            drain.wait(timeout=30)
    finally:
        stop.set()
        for drain in drains:
            if drain.poll() is None:
                os.killpg(drain.pid, signal.SIGKILL)
            drain.wait()
    assert (low / "result").read_text() == "completed", log()
    assert numbers.read_text().splitlines() == list(map(str, range(100))), log()
    assert (plain / "result").read_text() == "completed", (plain / "log").read_text()
    for key in ("COMPUTE_CAPACITY", "COMPUTE_PRESSURE_DIR"):
        del os.environ[key]


TESTS = [
    test_recovery,
    test_clocks,
    test_child_processes,
    test_failed_dump,
    test_unpaired_checkpoint,
    test_unrestorable_checkpoint,
    test_hung_restore,
    test_hung_reconnection,
    test_chosen_checkpoint,
    test_choice_while_running,
    test_damaged_newest,
    test_unreported_restore,
    test_slow_dump,
    test_busy_shell,
    test_replaced_program,
    test_failed_fork,
    test_forked_files,
    test_forked_workers,
    test_join,
    test_deleted_file,
    test_never_named,
    test_lost_deleted_file,
    test_lost_child_image,
    test_lost_name,
    test_full_pause_after_gpu_pause,
    test_exited_children,
    test_memory_eviction,
]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("compute", help="the build to test")
    parser.add_argument("previous", nargs="?", help="an earlier build to interrupt a job under")
    parser.add_argument(
        "--only",
        action="append",
        choices=[test.__name__ for test in TESTS],
        help="run just this test (repeatable)",
    )
    args = parser.parse_args()
    # Workers keep address space randomization, which nix develop turns off.
    # test_replaced_program depends on it, and so do DMTCP jobs of builds from
    # before nix/dmtcp-exec.patch, whose programs crash without it.
    libc = ctypes.CDLL(None)
    libc.personality(libc.personality(0xFFFFFFFF) & ~0x0040000)
    # Jobs cannot write to /tmp when the queue lives there, and DMTCP needs
    # it. Snapshots need a reflink-capable filesystem.
    base = os.environ.get("COMPUTE_TEST_DIR") or os.path.expanduser("~/.cache")
    os.environ.pop("TMPDIR", None)
    for test in TESTS:
        if args.only and test.__name__ not in args.only:
            continue
        with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
            if test is test_recovery and args.previous:
                test(args.compute, Path(tmp), args.previous)
            else:
                test(args.compute, Path(tmp))
        print(test.__name__, "passed", flush=True)
