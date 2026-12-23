"""Exercise the packaged DMTCP hook on a reflink-capable filesystem."""

import ctypes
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
    assert not list(task.glob("*.temp")), log()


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


if __name__ == "__main__":
    # nix develop turns off address space randomization, without which a
    # program that a DMTCP job runs crashes as it starts. Workers keep it.
    libc = ctypes.CDLL(None)
    libc.personality(libc.personality(0xFFFFFFFF) & ~0x0040000)
    # Jobs cannot write to /tmp when the queue lives there, and DMTCP needs
    # it. Snapshots need a reflink-capable filesystem.
    base = os.environ.get("COMPUTE_TEST_DIR") or os.path.expanduser("~/.cache")
    os.environ.pop("TMPDIR", None)
    with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
        test_recovery(sys.argv[1], Path(tmp), *sys.argv[2:])
    with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
        test_clocks(sys.argv[1], Path(tmp))
    with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
        test_child_processes(sys.argv[1], Path(tmp))
    with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
        test_failed_dump(sys.argv[1], Path(tmp))
    with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
        test_lost_child_image(sys.argv[1], Path(tmp))
    with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
        test_memory_eviction(sys.argv[1], Path(tmp))
