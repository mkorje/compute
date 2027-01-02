{ pkgs, module }:
let
  python = pkgs.lib.getExe pkgs.python3;
  # Appends consecutive integers until released, and so does a child it
  # starts, so every checkpoint holds two processes. Pairing images with the
  # wrong working tree leaves a gap or a duplicate line. The monotonic clock
  # must never run backwards, even when the guest's restarts lower.
  queued = pkgs.writeText "queued.py" ''
    import os, subprocess, sys, time
    child = sys.argv[2:] == ["child"]
    if not child:
        helper = subprocess.Popen([sys.executable, __file__, sys.argv[1], "child"])
    i = 0
    while not os.path.exists(sys.argv[1]):
        with open("children" if child else "numbers", "a") as output:
            print(i, file=output)
        if not child:
            with open("clocks", "a") as output:
                print(time.monotonic(), file=output)
        i += 1
        time.sleep(0.1)
    if not child:
        sys.exit(helper.wait())
  '';
  # Freezes a job's cgroup as soon as one of its processes starts writing a
  # checkpoint image, before most of the image reaches the disk.
  freezeOnDump = pkgs.writeText "freeze-on-dump.py" ''
    import os, sys, time
    task, control = sys.argv[1:]
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        for generation in os.scandir(task):
            if not generation.name.startswith("generation-"):
                continue
            try:
                names = os.listdir(generation.path)
            except OSError:
                continue
            if any(name.endswith(".temp") for name in names):
                with open(control, "w") as freeze:
                    freeze.write("1")
                sys.exit()
    sys.exit("no dump started")
  '';
  # Reports what a queued job can reach outside its own directory.
  # Flips a byte in the middle of each file, as a failing disk might.
  damage = pkgs.writeText "damage.py" ''
    import sys
    for path in sys.argv[1:]:
        with open(path, "r+b") as image:
            middle = image.seek(0, 2) // 2
            image.seek(middle)
            byte = image.read(1)[0]
            image.seek(middle)
            image.write(bytes([byte ^ 0xFF]))
  '';
  # Cuts each compressed image short and compresses the rest again, so that
  # gzip finds it whole. DMTCP hangs at its end.
  shorten = pkgs.writeText "shorten.py" ''
    import gzip, sys
    for path in sys.argv[1:]:
        with open(path, "rb") as image:
            data = gzip.decompress(image.read())
        with open(path, "wb") as image:
            image.write(gzip.compress(data[: len(data) // 2], 1))
  '';
  # Counts for a while. It fails once its home holds a file named fail, and
  # keeps a file in the worker's private /tmp open once it holds one named
  # hold. Its home survives restores, unlike its working tree.
  counter = pkgs.writeText "counter.py" ''
    import os, sys, time
    home, held = os.environ["HOME"], None
    for i in range(40):
        if os.path.exists(os.path.join(home, "fail")):
            sys.exit("told to fail")
        if held is None and os.path.exists(os.path.join(home, "hold")):
            open("/tmp/held", "w").close()
            held = open("/tmp/held")
            open(os.path.join(home, "holding"), "w").close()
        with open("count", "a") as out:
            print(i, file=out)
        time.sleep(0.5)
  '';
  # Connects to a Unix socket more often than a process may open files.
  crowd = pkgs.writeText "crowd.py" ''
    import resource, socket, sys
    resource.setrlimit(resource.RLIMIT_NOFILE, (4096, 4096))
    connections = []
    for _ in range(2000):
        connections.append(socket.socket(socket.AF_UNIX))
        connections[-1].connect(sys.argv[1])
  '';
  # Counts the steps of a training run that saves its own state once in a while
  # and when it is told to stop, and goes on from there.
  trainer = pkgs.writeText "trainer.py" ''
    import os, signal, time
    step = int(open("state").read()) if os.path.exists("state") else 0
    told = []
    def save(why):
        with open("state.tmp", "w") as out:
            out.write(str(step))
            out.flush()
            os.fsync(out.fileno())
        os.replace("state.tmp", "state")
        print(why, step, flush=True)
    signal.signal(signal.SIGTERM, lambda *_: told.append(True))
    print("starting at", step, flush=True)
    while not os.path.exists("finish"):
        time.sleep(0.1)
        step += 1
        if told:
            save("stopped at")
            raise SystemExit(1)
        if step % 10 == 0:
            save("saved")
  '';
  # Keeps one CPU busy, then holds 40 MiB while the page cache of its file
  # takes 60 MiB more.
  holder = pkgs.writeText "holder.py" ''
    import time
    start = time.monotonic()
    held = bytearray(b"x") * (40 << 20)
    while time.monotonic() < start + 4:
        pass
    with open("file", "wb") as out:
        for _ in range(60):
            out.write(bytes(1 << 20))
    time.sleep(1)
  '';
  # Counts for a tenth of a second per step, or runs another program in its
  # place. There is a static build, which DMTCP cannot enter, and one with its
  # own copy of glibc. That copy lacks a version of symbols that DMTCP needs,
  # like an older glibc, so build for a C standard whose atoi does without it.
  foreign = pkgs.runCommandCC "foreign" { nativeBuildInputs = [ pkgs.patchelf ]; } ''
    cat > count.c <<EOF
    #include <stdio.h>
    #include <stdlib.h>
    #include <unistd.h>
    int main(int argc, char **argv) {
        if (argc > 2)
            return execv(argv[1], argv + 1);
        for (int i = 0; i < atoi(argv[1]); i++) {
            printf("%d\\n", i);
            fflush(stdout);
            usleep(100000);
        }
        return 0;
    }
    EOF
    mkdir $out
    cc -std=gnu17 -O2 -static -L${pkgs.glibc.static}/lib count.c -o $out/static
    cc -std=gnu17 -O2 count.c -o $out/dated
    cp -L ${pkgs.glibc}/lib/{libc.so.6,ld-linux-x86-64.so.2} $out
    chmod u+w $out/*
    LC_ALL=C sed -i 's/GLIBC_2\.38/GLIBC_2.X8/g' $out/libc.so.6
    patchelf --set-interpreter $out/ld-linux-x86-64.so.2 --set-rpath $out $out/dated
    $out/static 1
    $out/dated 1
  '';
  # Writes two files of 8 MiB, and later one of them again in place.
  rewriter = pkgs.writeText "rewriter.py" ''
    import os, time
    def write(name, mode):
        with open(name, mode) as out:
            out.write(os.urandom(8 << 20))
    write("steady", "wb")
    write("changing", "wb")
    os.sync()
    open("written", "w").close()
    while not os.path.exists("again"):
        time.sleep(0.1)
    write("changing", "r+b")
  '';
  probe = pkgs.writeText "probe.py" ''
    import os, socket, sys
    print("interfaces", *sorted(name for _, name in socket.if_nameindex()))
    try:
        socket.create_connection(("127.0.0.1", 8123), timeout=5)
        print("host service reachable")
    except OSError:
        print("host service unreachable")
    cgroup = open("/proc/self/cgroup").read().strip().split("::")[1]
    targets = {
        "queue": f"{sys.argv[1]}/mode",
        "cgroup": f"/sys/fs/cgroup{cgroup}/memory.max",
        "own job": "../beside",
        "job record": "../command",
    }
    for name, path in targets.items():
        try:
            open(path, "a").close()
            print(name, "writable")
        except PermissionError:
            print(name, "protected")
    try:
        os.kill(os.getppid(), 0)
        print("drain reachable")
    except PermissionError:
        print("drain protected")
    try:
        open(f"/proc/{os.getppid()}/oom_score_adj", "w").write("1000")
        print("drain's proc writable")
    except OSError:
        print("drain's proc hidden")
    try:
        with open("/proc/self/oom_score_adj", "w") as score:
            score.write("-1000")
        print("oom score lowered")
    except PermissionError:
        pass
    print("oom score", open("/proc/self/oom_score_adj").read().strip())
    # As libcuda names its threads, which the CUDA checkpoint API needs.
    with open("/proc/self/comm", "w") as comm:
        comm.write("renamed")
    print("comm", open("/proc/self/comm").read().strip())
    readable = {
        "home": "/home/tester/notes",
        "unlisted": "/srv/private/notes",
        "listed": "/srv/shared/notes",
        "daemon": "/nix/var/nix/daemon-socket/socket",
    }
    for name, path in readable.items():
        print(name, "visible" if os.path.exists(path) else "hidden")
    open("/srv/shared/notes").read()
    print("init", "visible" if os.path.exists("/proc/1/stat") else "hidden")
    home = os.environ["HOME"]
    os.makedirs(f"{home}/.cache/probe")
    open(f"{home}/.cache/probe/entry", "w").write("cached")
    print("job home", "writable" if os.path.samefile(home, "../home") else home)
  '';
in
pkgs.testers.runNixOSTest {
  name = "compute";
  nodes.worker = {
    imports = [ module ];
    virtualisation = {
      # Register the scripts so jobs can root them.
      additionalPaths = [
        queued
        probe
        foreign
      ];
      memorySize = 2048;
      cores = 2;
      emptyDiskImages = [ 512 ];
      # Paired snapshots need reflinks, which the default ext4 root lacks.
      fileSystems."/var/lib/compute-queue" = {
        device = "/dev/vdb";
        fsType = "btrfs";
        options = [ "user_subvol_rm_allowed" ];
        autoFormat = true;
      };
    };
    # Test VMs panic even on an out-of-memory kill inside a job's cgroup.
    boot.kernel.sysctl."vm.panic_on_oom" = 1;
    systemd.services.compute-queue.environment = {
      # Give up soon on a restore that hangs, but after a test of one passes.
      COMPUTE_RESTORE_PATIENCE = "15";
      # Likewise on a checkpoint that DMTCP never begins.
      COMPUTE_CHECKPOINT_PATIENCE = "20";
    };
    # Only the disposable guest provisions filesystem-wide accounting.
    systemd.services.compute-quota.preStart = ''
      cd /var/lib/compute-queue
      if ! btrfs qgroup show . >/dev/null 2>&1; then
        btrfs quota enable .
        btrfs quota rescan -w .
        btrfs qgroup create 1/42 .
        btrfs qgroup assign 0/5 1/42 .
        btrfs filesystem sync .
        btrfs quota rescan -w .
      fi
    '';
    services.journald.settings.Journal.Storage = "persistent";
    users.users.tester.isNormalUser = true;
    # World-readable files that jobs see only when listed.
    systemd.tmpfiles.rules = [
      "f /srv/private/notes 0644 root root -"
      "f /srv/shared/notes 0644 root root -"
    ];
    services.compute = {
      worker.enable = true;
      # Planned stops target the first slot.
      worker.maxJobs = 1;
      worker.createUser = false;
      worker.user = "tester";
      worker.snapshotWork = true;
      worker.storage.quota = {
        group = "1/42";
        limitMiB = 192;
      };
      worker.readablePaths = [
        "/srv/shared"
        "/missing"
      ];
    };
  };

  testScript = ''
    import json

    queue = "/var/lib/compute-queue"
    release = f"{queue}/release"


    def lines():
        return int(worker.succeed(f"wc -l < {numbers}"))


    def wait_for_lines(minimum):
        try:
            worker.wait_until_succeeds(f"test $(wc -l < {numbers}) -ge {minimum}", timeout=120)
        except Exception:
            print(worker.execute(f"cat {job}/result; cat {job}/log")[1])
            raise
        return lines()


    def pair():
        return worker.succeed(f"readlink {task}/current && stat -L -c %i {task}/current/*.dmtcp")


    # A restored DMTCP process shows only its program's name, such as
    # [DMTCP:python3.1], so look for the job's processes in its cgroup.
    job_running = (
        "grep -qs . /sys/fs/cgroup$(systemctl show -P ControlGroup compute-queue.service)"
        "/workload/cgroup.procs"
    )


    def as_tester(command):
        return worker.succeed(f"runuser -u tester -- {command}")


    def stopped_cleanly(unit):
        # A failed ExecStop leaves Result=exit-code even though the unit stops.
        result = worker.succeed(f"systemctl show -P Result {unit}").strip()
        if result != "success":
            print(worker.execute(f"cat {job}/log")[1])
        t.assertEqual(result, "success", worker.succeed(f"journalctl -o cat -u {unit}"))


    start_all()
    worker.wait_for_unit("multi-user.target")

    with subtest("the queue waits for work"):
        worker.succeed(f"findmnt -no FSTYPE {queue} | grep -qx btrfs")
        worker.require_unit_state("compute-queue.path", "active")
        worker.require_unit_state("compute-queue.service", "inactive")

    with subtest("the kernel bounds queue writes"):
        worker.wait_for_unit("compute-quota.service")
        as_tester("compute worker load")
        worker.fail("runuser -u tester -- compute worker submit --disk 200M --no-checkpoint -- true")
        error = worker.fail(f"runuser -u tester -- dd if=/dev/zero of={queue}/large bs=1M count=220 conv=fsync 2>&1")
        t.assertIn("Disk quota exceeded", error)
        worker.succeed(f"rm -f {queue}/large", f"btrfs filesystem sync {queue}")

    with subtest("a submission activates the queue"):
        job_id = worker.succeed(
            f"runuser -u tester -- compute worker submit --interval 2 -- ${python} ${queued} {release}"
            " 2> /tmp/warnings"
        ).strip()
        worker.fail("grep 'not protected' /tmp/warnings")
        job = f"{queue}/{job_id}"
        task = f"{job}/compute/jobs/task"
        numbers = f"{job}/work/numbers"
        worker.wait_for_unit("compute-queue.service")
        worker.wait_until_succeeds(f"test -L {task}/current", timeout=60)
        worker.succeed(f"test $(stat -c %i {job}/work) = 256", f"test $(stat -c %i {task}/current/work) = 256")
        worker.fail(f"touch {task}/current/work/forged")
        for path in [f"{job}/work", f"{task}/current/work"]:
            root_id = worker.succeed(f"btrfs inspect-internal rootid {path}").strip()
            worker.succeed(f"btrfs qgroup show -p {queue} | grep -E '^0/{root_id} +.*1/42'")
        count = wait_for_lines(20)
        # A running job's tree can be copied from an atomic read-only snapshot.
        frozen = f"{queue}/.snapshot-{job_id}"
        as_tester(f"compute worker snapshot {job_id}")
        worker.succeed(f"test $(stat -c %i {frozen}) = 256")
        worker.fail(f"runuser -u tester -- touch {frozen}/forged")
        as_tester(f"compute worker snapshot {job_id} --remove")
        worker.succeed(f"test ! -e {frozen}")
        # A copy of a tree that forbids changes goes too, though it is read-only.
        as_tester(f"chmod 555 {job}/work")
        as_tester(f"compute worker snapshot {job_id}")
        as_tester(f"chmod 755 {job}/work")
        worker.succeed(f"test $(stat -c %a {frozen}) = 555")
        as_tester(f"compute worker snapshot {job_id} --remove")
        worker.succeed(f"test ! -e {frozen}")
        as_tester(f"compute worker fetch --snapshot {job_id} /tmp/early")
        worker.succeed("test -s /tmp/early/numbers", f"test ! -e {frozen}")
        environment = worker.succeed("tr '\\0' '\\n' < /proc/$(pgrep -nf '[q]ueued.py')/environ")
        t.assertIn(f"HOME={job}/home\n", environment)
        t.assertNotIn("XDG_STATE_HOME", environment)
        # Another slot would wait for these processes if the drain died.
        worker.succeed(f"grep -q '/workload$' {job}/group")
        as_tester(f"compute worker checkpoint {job_id}")
        worker.wait_until_succeeds(f"grep -q 'manual checkpoint complete' {job}/log", timeout=60)
        worker.succeed(f"test $(ls {task}/current/*.dmtcp | wc -l) = 2")
        worker.succeed(f"nix-store -q --roots ${queued} | grep -F {job}/roots/")
        worker.succeed(f"nix-store -q --roots ${python} | grep -F {job}/roots/")

    with subtest("a failed snapshot keeps the previous pair"):
        # A user can only take snapshots of subvolumes that they own. The mode
        # still lets the restore move this one away. No snapshot commits this
        # from now on, and it has to outlast the power loss below.
        worker.succeed(
            f"chown root {job}/work",
            f"chmod 777 {job}/work",
            f"touch {job}/work/blocker",
            f"btrfs filesystem sync {queue}",
        )
        worker.wait_until_succeeds(f"grep -q 'could not save snapshot' {job}/log", timeout=60)
        kept = pair()
        worker.wait_until_succeeds(
            f"test $(grep -c 'could not save snapshot' {job}/log) -ge 2", timeout=60
        )
        t.assertEqual(pair(), kept)
        worker.succeed(f"grep -q 'no confirmed filesystem snapshot' {job}/log")
        # The drain keeps both for the scheduler as one run, dated by the first.
        # It collects them a moment after they are in the log.
        worker.wait_until_succeeds(
            f"awk '$1 < $3' {job}/fault | grep -q \"could not copy the job's files\"", timeout=30
        )
        count = lines()

    with subtest("power loss recovers from the last complete pair"):
        worker.crash()
        worker.start()
        worker.wait_for_unit("compute-queue.service")
        worker.wait_until_succeeds(f"test -e {task}/interrupted/blocker", timeout=60)
        worker.succeed(f"test ! -e {job}/work/blocker")
        count = wait_for_lines(count + 20)

    with subtest("a dump that runs out of space resumes from the last complete pair"):
        filler = f"{queue}/filler"
        worker.succeed(job_running)
        # The job freezes as soon as a dump starts writing, and the test fills
        # the quota before thawing it. The drain stands still meanwhile, or it
        # could notice the full disk and suspend the job first.
        group = worker.succeed("systemctl show -P ControlGroup compute-queue.service").strip()
        freeze = f"/sys/fs/cgroup{group}/workload/cgroup.freeze"
        worker.succeed(f"systemd-run --unit=freeze-on-dump --collect ${python} ${freezeOnDump} {task} {freeze}")
        as_tester(f"compute worker checkpoint {job_id}")
        worker.wait_until_succeeds(f"grep -qx 'frozen 1' {freeze.removesuffix('freeze')}events", timeout=60)
        worker.wait_until_succeeds(f"test ! -e {job}/checkpoint", timeout=10)
        drain = worker.succeed("systemctl show -P MainPID compute-queue.service").strip()
        worker.succeed(
            f"kill -STOP {drain}",
            f"dd if=/dev/zero of={filler} bs=64k 2> /dev/null || true",
            f"echo 0 > {freeze}",
        )
        worker.wait_until_fails(job_running, timeout=15)
        worker.succeed(f"kill -CONT {drain}")
        count = lines()
        # The job waits for room, and its drain neither exits nor fails it.
        worker.sleep(3)
        worker.fail(job_running)
        worker.succeed("systemctl is-active compute-queue.service", f"test ! -e {job}/result")
        worker.succeed(f"rm -f {filler}", f"btrfs filesystem sync {queue}")
        # If a process other than the job's first ended, the others wait
        # half a minute for its image before the job ends.
        try:
            worker.wait_until_succeeds(
                f"grep -q 'ended while writing a checkpoint' {job}/log", timeout=90
            )
        except Exception:
            print(worker.execute(f"tail -n 20 {job}/log; ls -la {task}/generation-*")[1])
            raise
        count = wait_for_lines(count + 20)

    with subtest("a job killed for memory during a dump goes on from the last complete pair"):
        # Nothing asks for this dump, so the drain is free to notice the kill.
        worker.succeed(f"systemd-run --unit=freeze-on-dump --collect ${python} ${freezeOnDump} {task} {freeze}")
        worker.wait_until_succeeds(f"grep -qx 'frozen 1' {freeze.removesuffix('freeze')}events", timeout=60)
        count = lines()
        worker.succeed(f"echo 0 > /sys/fs/cgroup{group}/workload/memory.max")
        worker.wait_until_succeeds(
            f"test $(grep -c 'ended while writing a checkpoint' {job}/log) = 2", timeout=60
        )
        count = wait_for_lines(count + 20)
        worker.succeed(f"grep -q 'killed: out of memory' {job}/log")
        # It has not ended, so its record names no reason for that.
        t.assertIn('"oom":null', as_tester(f"compute worker inspect {job_id} --json"))

    with subtest("pausing checkpoints and stops the job, also across a reboot"):
        as_tester("compute worker pause")
        worker.wait_until_succeeds(f"grep -q 'paused after a checkpoint' {job}/log", timeout=90)
        worker.fail(job_running)
        t.assertIn(f"{job_id}  paused", as_tester("compute worker status"))
        count = lines()
        worker.succeed(f"echo stale >> {numbers}", f"touch {job}/work/extra2")
        worker.shutdown()
        worker.start()
        worker.wait_for_unit("compute-queue.service")
        worker.sleep(3)
        worker.fail(job_running)
        as_tester("compute worker resume")
        worker.wait_until_succeeds(f"test -e {task}/interrupted/extra2", timeout=60)
        count = wait_for_lines(count + 20)

    with subtest("released jobs complete with consistent output"):
        worker.succeed(f"touch {release}")
        worker.wait_until_succeeds(f"grep -qx completed {job}/result", timeout=60)
        worker.wait_until_fails("systemctl is-active compute-queue.service")
        output = worker.succeed(f"cat {numbers}").split()
        t.assertGreaterEqual(len(output), count)
        t.assertEqual(output, [str(i) for i in range(len(output))])
        # The child starts a moment after its parent.
        children = worker.succeed(f"cat {job}/work/children").split()
        t.assertGreaterEqual(len(children), len(output) - 10)
        t.assertEqual(children, [str(i) for i in range(len(children))])
        clocks = [float(value) for value in worker.succeed(f"cat {job}/work/clocks").split()]
        t.assertEqual(clocks, sorted(clocks))
        worker.succeed(f"test -s {task}/clock")
        worker.fail(f"grep -q \"'s clocks\" {job}/log")
        worker.fail(f"find {job}/work -name 'extra*' -o -name blocker | grep .")
        worker.fail(f"find {task} -name '*.temp' | grep .")
        # Superseded checkpoints, with any exited process's image, are gone,
        # but for the one kept to fall back on.
        worker.succeed(f"test $(find {task} -maxdepth 1 -name 'generation-*' | wc -l) -le 2")
        t.assertIn(f"{job_id}  completed", worker.succeed("runuser -u tester -- compute worker status"))
        worker.succeed(f"test ! -e {job}/roots", f"test ! -e {task}/roots")

    with subtest("cleanup removes native snapshots and rollback trees"):
        as_tester(f"compute worker clean {job_id}")
        worker.fail(f"test -e {job}")

    with subtest("a snapshot that nobody may enter goes with its job"):
        closed = as_tester(
            "compute worker submit --interval 2 -- sh -c 'chmod 600 . && exec sleep 600'"
        ).strip()
        task = f"{queue}/{closed}/compute/jobs/task"
        worker.wait_until_succeeds(f"find {task} -mindepth 2 -name work -perm 600 | grep .", timeout=60)
        as_tester(f"compute worker cancel {closed}")
        worker.wait_until_succeeds(f"grep -qx cancelled {queue}/{closed}/result", timeout=60)
        as_tester(f"compute worker clean {closed}")
        worker.succeed(f"test -z \"$(ls -d {queue}/{closed} {queue}/.cleaned-* 2>/dev/null)\"")

    with subtest("a planned shutdown checkpoints a job that has no checkpoint yet"):
        # Without periodic checkpoints, only a stop saves this job.
        worker.succeed(f"rm {release}")
        job_id = as_tester(
            f"compute worker submit --interval 3600 -- ${python} ${queued} {release}"
        ).strip()
        job = f"{queue}/{job_id}"
        task = f"{job}/compute/jobs/task"
        numbers = f"{job}/work/numbers"
        wait_for_lines(20)
        worker.fail(f"test -e {task}/current")
        # The service has stopped before during this boot.
        since = worker.succeed("date +%s").strip()
        worker.shutdown()
        worker.start()
        worker.wait_for_unit("multi-user.target")
        journal = worker.succeed(
            f"journalctl -b -1 --since @{since} -o cat -u compute-queue.service"
        )
        t.assertIn("Deactivated successfully", journal)
        t.assertNotIn("Failed with result", journal)
        worker.succeed(f"test -e {task}/current")
        # The restore sets aside the files as the shutdown left them.
        worker.wait_until_succeeds(f"test -d {task}/interrupted && test -s {numbers}", timeout=60)
        wait_for_lines(lines() + 20)
        output = worker.succeed(f"cat {numbers}").split()
        t.assertEqual(output, [str(i) for i in range(len(output))])

    with subtest("planned stops publish a fresh pair and roll back later writes"):
        for marker in ["extra0", "extra1"]:
            before = pair()
            # The path unit restarts the service while work is pending.
            worker.succeed("systemctl stop compute-queue.path compute-queue.service")
            stopped_cleanly("compute-queue.service")
            t.assertNotEqual(pair(), before)
            count = lines()
            worker.succeed(f"echo stale >> {numbers}", f"touch {job}/work/{marker}")
            worker.succeed("systemctl start compute-queue.path")
            worker.wait_for_unit("compute-queue.service")
            worker.wait_until_succeeds(f"test -e {task}/interrupted/{marker}", timeout=60)
            worker.succeed(f"test ! -e {job}/work/{marker}")
            count = wait_for_lines(count + 20)
        worker.succeed(f"touch {release}")
        worker.wait_until_succeeds(f"grep -qx completed {job}/result", timeout=60)
        worker.wait_until_fails("systemctl is-active compute-queue.service")
        output = worker.succeed(f"cat {numbers}").split()
        t.assertGreaterEqual(len(output), count)
        t.assertEqual(output, [str(i) for i in range(len(output))])
        worker.fail(f"find {job}/work -name 'extra*' | grep .")
        as_tester(f"compute worker clean {job_id}")

    with subtest("queued store paths survive garbage collection until the job ends"):
        payload = worker.succeed("echo hello > /tmp/payload && nix-store --add /tmp/payload").strip()
        as_tester("compute worker pause")
        held = as_tester(f"compute worker submit --no-checkpoint -- cat {payload}").strip()
        worker.fail(f"nix-store --delete {payload}")
        as_tester("compute worker resume")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{held}/result", timeout=60)
        t.assertEqual(worker.succeed(f"cat {queue}/{held}/log"), "hello\n")
        worker.succeed(f"nix-store --delete {payload}")

    with subtest("jobs have a private network, see few files and write only their own"):
        worker.succeed(
            "systemd-run --unit host-service -p StandardOutput=null -p StandardError=null"
            " ${python} -m http.server --bind 127.0.0.1 8123"
        )
        worker.wait_for_open_port(8123)
        worker.succeed("install -o tester -m 600 /dev/null /home/tester/notes")
        probed = as_tester(f"compute worker submit --no-checkpoint -- ${python} ${probe} {queue}").strip()
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{probed}/result", timeout=60)
        worker.succeed(f"test $(stat -c %i {queue}/{probed}/work) = 256")
        report = worker.succeed(f"cat {queue}/{probed}/log").splitlines()
        t.assertEqual(report, [
            "interfaces lo",
            "host service unreachable",
            "queue protected",
            "cgroup protected",
            "own job protected",
            "job record protected",
            "drain protected",
            "drain's proc hidden",
            "oom score 1000",
            "comm renamed",
            "home hidden",
            "unlisted hidden",
            "listed visible",
            "daemon hidden",
            "init hidden",
            "job home writable",
        ])
        worker.succeed(f"grep -qx cached {queue}/{probed}/home/.cache/probe/entry")
        worker.succeed(f"test ! -e {queue}/mode")

    with subtest("a worker keeps the inputs that a scheduler drops"):
        delivered, key = "q-00000000000000000001", "a" * 32
        as_tester(f"mkdir {queue}/.upload-{key}")
        as_tester(f"touch {queue}/.upload-{key}/input")
        as_tester(f"compute queue-keep {delivered} {key}")
        # A length and a command.
        payload = r"\000\000\000\000\000\000\000\0070\000true\000"
        worker.succeed(
            f"printf '{payload}' | runuser -u tester -- compute queue-deliver {delivered} {key} here {delivered}"
        )
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{delivered}/result", timeout=60)
        worker.succeed(f"grep -qx {delivered} {queue}/{delivered}/keeps_inputs")
        worker.succeed(f"test -e {queue}/.input-{delivered}/tree/input")
        as_tester(f"compute queue-ack {delivered} {key}")
        as_tester(f"compute worker clean {delivered}")
        worker.succeed(f"rm -r {queue}/.input-{delivered}")

    with subtest("a job's CPU use is reported, and its memory with and without page cache"):
        holding = as_tester("compute worker submit --memory 256M --no-checkpoint -- ${python} ${holder}").strip()
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{holding}/result", timeout=60)
        record = json.loads(as_tester(f"compute worker inspect {holding} --json"))
        t.assertGreaterEqual(record["peak_bytes"], 100 << 20)
        t.assertGreaterEqual(record["peak_held_bytes"], 40 << 20)
        t.assertLess(record["peak_held_bytes"], 60 << 20)
        t.assertGreater(record["peak_cpu_percent"], 40)
        t.assertLess(record["peak_cpu_percent"], 120)
        t.assertEqual(record["held_bytes"], 0)
        t.assertGreaterEqual(record["disk_bytes"], 60 << 20)
        t.assertLess(record["disk_bytes"], 62 << 20)
        # The cache it leaves behind takes nothing from the next job.
        shared = "/sys/fs/cgroup/compute.slice"
        limit, used = (int(worker.succeed(f"cat {shared}/memory.{name}")) for name in ["max", "current"])
        t.assertGreater(used, 60 << 20)
        report = as_tester("compute worker load").split()
        free = next(int(field.split("=")[1]) for field in report if field.startswith("free_memory="))
        t.assertGreater(free, limit - (30 << 20))
        as_tester(f"compute worker clean {holding}")
        # Six neighbours leave it a small part of a CPU. The kernel hardly
        # balances the load of an idle slice, so spread them by hand, or the
        # job can get a CPU almost to itself.
        for n in range(6):
            worker.succeed(f"systemd-run --unit hog{n} --slice compute.slice -p CPUAffinity={n % 2} -- sh -c 'while :; do :; done & while :; do :; done'")
        crowded = as_tester("compute worker submit --memory 256M --no-checkpoint -- ${python} ${holder}").strip()
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{crowded}/result", timeout=120)
        worker.succeed("systemctl stop 'hog*'")
        t.assertGreater(json.loads(as_tester(f"compute worker inspect {crowded} --json"))["cpu_starved_ms"], 1000)
        as_tester(f"compute worker clean {crowded}")

    with subtest("a scheduler on Btrfs shares inputs between jobs"):
        hub = f"{queue}/hub"
        as_tester(f"mkdir -p {hub}/pending")
        as_tester("sh -c 'mkdir -p /tmp/shared && echo data > /tmp/shared/input'")

        def schedule(command):
            settings = f"env COMPUTE_QUEUE_DIR={hub} COMPUTE_WORKERS=elsewhere"
            return as_tester(f"{settings} compute scheduler {command}").split()

        jobs = schedule("submit --array 1-2 --input /tmp/shared --no-checkpoint -- true")
        jobs += schedule(f"submit --input-from {jobs[1]} --no-checkpoint -- true")
        schedule(f"cancel {jobs[0]}")
        jobs += schedule(f"retry {jobs[0]}")
        t.assertEqual(len(set(jobs)), 4)
        for job in jobs:
            t.assertEqual(worker.succeed(f"cat {hub}/{job}/work/input"), "data\n")
            # Nobody may change them before their job is placed.
            worker.fail(f"touch {hub}/{job}/work/input")
        for job in jobs[1:]:
            schedule(f"cancel {job}")
        for job in jobs:
            schedule(f"clean {job}")
        worker.succeed(f"rm -r {hub}")

    with subtest("a job's disk use counts what a checkpoint keeps of a rewritten file"):
        rewriting = as_tester("compute worker submit -- ${python} ${rewriter}").strip()
        worker.wait_until_succeeds(f"test -e {queue}/{rewriting}/work/written", timeout=60)
        as_tester(f"compute worker checkpoint {rewriting}")
        worker.wait_until_succeeds(
            f"grep -q 'manual checkpoint complete' {queue}/{rewriting}/log", timeout=60
        )
        as_tester(f"touch {queue}/{rewriting}/work/again")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{rewriting}/result", timeout=60)
        took = json.loads(as_tester(f"compute worker inspect {rewriting} --json"))["disk_bytes"]
        # Both files, and the old version of one, but the other only once.
        t.assertGreaterEqual(took, 24 << 20)
        t.assertLess(took, 26 << 20)
        as_tester(f"compute worker clean {rewriting}")

    with subtest("a checkpointed job cannot write its records"):
        probed = as_tester(f"compute worker submit -- ${python} ${probe} {queue}").strip()
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{probed}/result", timeout=60)
        report = worker.succeed(f"cat {queue}/{probed}/log").splitlines()
        # Its parent is its supervisor, which shares its domain for DMTCP.
        for line in [
            "queue protected",
            "cgroup protected",
            "own job protected",
            "job record protected",
            "job home writable",
        ]:
            t.assertIn(line, report)
        worker.succeed(f"test ! -e {queue}/{probed}/beside")

    with subtest("only a job's own processes can ask for a copy of its files"):
        asked = as_tester("compute worker submit --interval 5 -- ${python} ${counter}").strip()
        asked_task = f"{queue}/{asked}/compute/jobs/task"
        # Before its first checkpoint, each question would be an error.
        worker.wait_until_succeeds(f"test -S {asked_task}/snapshot.sock", timeout=60)
        as_tester(f"${python} ${crowd} {asked_task}/snapshot.sock")
        worker.wait_until_succeeds(f"test -e {queue}/{asked}/result", timeout=120)
        report = worker.succeed(f"cat {queue}/{asked}/log")
        t.assertEqual(worker.succeed(f"cat {queue}/{asked}/result").strip(), "completed", report)
        t.assertNotIn("could not save snapshot", report)
        # The job itself still gets its answer.
        t.assertNotIn("no confirmed filesystem snapshot", report)
        worker.succeed(f"test -e {asked_task}/current/whole")

    with subtest("jobs that end at once never exhaust the queue's starts"):
        # The drain starts anew for each, more often than systemd's defaults
        # allow.
        worker.succeed(
            "for n in $(seq 8); do"
            " id=$(runuser -u tester -- compute worker submit --no-checkpoint -- true);"
            f" until grep -qsx completed {queue}/$id/result"
            " && ! systemctl is-active -q compute-queue.service; do sleep 0.1; done; done",
            timeout=60,
        )
        worker.require_unit_state("compute-queue.path", "active")

    with subtest("cancelling stops a checkpointed job and its coordinator"):
        port = "/run/compute/compute-queue/port"
        running = as_tester("compute worker submit -- sleep 600").strip()
        worker.wait_until_succeeds(f"test -e {port}", timeout=60)
        t.assertIn("cancelled", as_tester(f"compute worker cancel {running}"))
        worker.wait_until_fails("pgrep -u tester -f 'dmtcp_coordinator|sleep 600'", timeout=30)

    with subtest("cancelling a paused job finishes it without resuming"):
        stopped = as_tester("compute worker submit -- sleep 600").strip()
        worker.wait_until_succeeds(f"test -e {port}", timeout=60)
        as_tester(f"compute worker pause {stopped}")
        worker.wait_until_succeeds(
            f"grep -q 'paused after a checkpoint' {queue}/{stopped}/log", timeout=90
        )
        t.assertIn("cancelled", as_tester(f"compute worker cancel {stopped}"))
        as_tester("compute worker resume")
        worker.wait_until_fails("systemctl is-active compute-queue.service", timeout=30)
        worker.succeed(
            f"grep -qx cancelled {queue}/{stopped}/result", f"test ! -e {queue}/{stopped}/restores"
        )

    with subtest("an early restore test passes, or fails a job that cannot survive one"):
        tested = "stopped after a checkpoint to test a restore"
        survivor = as_tester("compute worker submit --preflight 3s -- ${python} ${counter}").strip()
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{survivor}/result", timeout=120)
        report = worker.succeed(f"cat {queue}/{survivor}/log")
        t.assertIn(tested, report)
        t.assertIn("the job survived a restore from its checkpoint", report)
        t.assertIn('"preflight":"passed"', as_tester(f"compute worker inspect {survivor} --json"))
        # The test restore neither loses nor repeats any of the job's work.
        counted = worker.succeed(f"cat {queue}/{survivor}/work/count").split()
        t.assertEqual(counted, [str(i) for i in range(40)])
        broken = as_tester("compute worker submit --preflight 3s -- ${python} ${counter}").strip()
        worker.wait_until_succeeds(f"grep -q '{tested}' {queue}/{broken}/log", timeout=60)
        worker.succeed(f"touch {queue}/{broken}/home/fail")
        worker.wait_until_succeeds(f"test -e {queue}/{broken}/result", timeout=60)
        t.assertIn("failed (restore preflight", worker.succeed(f"cat {queue}/{broken}/result"))
        t.assertIn("would not survive a stop or reboot", worker.succeed(f"cat {queue}/{broken}/log"))
        t.assertIn('"preflight":"failed"', as_tester(f"compute worker inspect {broken} --json"))

    with subtest("a program that cannot start with DMTCP runs without checkpoints"):
        why = "DMTCP cannot save ${foreign}/dated, which uses a glibc too old for DMTCP"
        dated = as_tester("compute worker submit --preflight 3s -- ${foreign}/dated 80").strip()
        worker.wait_until_succeeds(f"grep -qs 'runs without checkpoints' {queue}/{dated}/fault", timeout=60)
        t.assertIn(why, worker.succeed(f"cat {queue}/{dated}/log"))
        record = json.loads(as_tester(f"compute worker inspect {dated} --json"))
        t.assertEqual((record["checkpoint"], record["checkpoint_reason"]), ("none", why))
        worker.wait_until_succeeds(f"test -e {queue}/{dated}/result", timeout=60)
        t.assertEqual(worker.succeed(f"cat {queue}/{dated}/result"), "completed")

    with subtest("a crash reruns such a job if it may be retried"):
        lost = [
            as_tester(f"compute worker submit {retries} -- ${foreign}/dated 50").strip()
            for retries in ["--retries 0", "--retries 1"]
        ]
        for id in lost:
            worker.wait_until_succeeds(f"grep -qx 5 {queue}/{id}/log", timeout=60)
            worker.succeed("systemctl kill -s KILL compute-queue.service")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{lost[1]}/result", timeout=60)
        t.assertIn("interrupted", worker.succeed(f"cat {queue}/{lost[0]}/result"))

    with subtest("a job that saves its own progress runs again after stops and crashes"):
        training = as_tester("compute worker submit --rerun -- ${python} ${trainer}").strip()
        printed = f"{queue}/{training}/log"


        def saves(attempt):
            # Each starts where the last save before it left off.
            worker.wait_until_succeeds(f"test $(grep -c '^starting' {printed}) = {attempt}", timeout=60)
            report = worker.succeed(f"cat {printed}").splitlines()
            start = max(i for i, line in enumerate(report) if line.startswith("starting"))
            saved = [line for line in report[:start] if line.startswith(("saved", "stopped"))]
            step = saved[-1].split()[-1] if saved else "0"
            t.assertEqual(f"starting at {step}", report[start])
            worker.wait_until_succeeds(
                f"sed -n '{start + 1},$p' {printed} | grep -q '^saved'", timeout=60
            )


        def interruptions():
            return worker.succeed(f"cut -d ' ' -f 1,2 {queue}/{training}/rerun").strip()


        saves(1)
        worker.succeed("systemctl kill -s KILL compute-queue.service")
        saves(2)
        t.assertEqual("1 1", interruptions())
        # The program gets the time to save its last steps, and nobody blames it.
        worker.succeed("systemctl restart compute-queue.service")
        worker.succeed(f"grep -q '^stopped at' {printed}")
        saves(3)
        t.assertEqual("2 0", interruptions())
        # A crash of the drain alone is no planned stop either.
        worker.succeed("systemctl kill --kill-whom=main -s KILL compute-queue.service")
        saves(4)
        t.assertEqual("3 1", interruptions())
        worker.succeed(f"touch {queue}/{training}/work/finish")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{training}/result", timeout=60)
        # A copy of the job runs again too. It finds the same files, and ends.
        copy = as_tester(f"compute worker retry {training}").strip()
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{copy}/result", timeout=60)
        worker.succeed(f"grep -qx '0 0 0' {queue}/{copy}/rerun")

    with subtest("DMTCP saves what a static program starts in its place"):
        launched = as_tester(
            "compute worker submit --preflight 3s -- ${foreign}/static ${python} ${counter}"
        ).strip()
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{launched}/result", timeout=120)
        report = worker.succeed(f"cat {queue}/{launched}/log")
        t.assertIn("which is statically linked, and this worker offers no CRIU", report)
        t.assertIn("the job survived a restore", report)

    with subtest("a job that needs a checkpoint does not run without"):
        needy = "compute worker submit --require-checkpoint --preflight 3s --"
        refused = as_tester(f"{needy} ${foreign}/dated 80").strip()
        worker.wait_until_succeeds(f"test -e {queue}/{refused}/result", timeout=60)
        t.assertIn("failed to start (DMTCP cannot save", worker.succeed(f"cat {queue}/{refused}/result"))
        worker.succeed(f"test ! -e {queue}/{refused}/started")
        # Only its first checkpoint shows what a shell turns into.
        hidden = as_tester(f"{needy} sh -c 'exec ${foreign}/static 3000'").strip()
        worker.wait_until_succeeds(f"test -e {queue}/{hidden}/result", timeout=180)
        t.assertIn("failed (no checkpoint could be saved", worker.succeed(f"cat {queue}/{hidden}/result"))
        t.assertEqual(worker.succeed(f"grep -c 'cannot save the job yet' {queue}/{hidden}/log").strip(), "2")
        saved = as_tester(f"{needy} ${python} ${counter}").strip()
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{saved}/result", timeout=120)
        t.assertIn("the job survived a restore", worker.succeed(f"cat {queue}/{saved}/log"))

    with subtest("a damaged checkpoint falls back to the pair before it"):
        kept = as_tester("compute worker submit --interval 2 -- ${python} ${counter}").strip()
        ktask = f"{queue}/{kept}/compute/jobs/task"
        worker.wait_until_succeeds(f"test -d {ktask}/previous", timeout=60)
        as_tester(f"compute worker pause {kept}")
        worker.wait_until_succeeds(f"grep -q 'paused after a checkpoint' {queue}/{kept}/log", timeout=90)
        worker.succeed(f"${python} ${damage} {ktask}/current/*.dmtcp", f"touch {queue}/{kept}/work/unsaved")
        # Each pair records its host, and a restore says what changed since.
        worker.succeed(f"grep -qx \"kernel $(uname -r)\" {ktask}/current/host")
        worker.succeed(f"sed -i 's/^kernel .*/kernel 0.0.0/' {ktask}/previous/host")
        as_tester(f"compute worker resume {kept}")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{kept}/result", timeout=120)
        report = worker.succeed(f"cat {queue}/{kept}/log")
        t.assertIn("so the job resumes from the one before it", report)
        t.assertIn("so the job resumes from the one before it", worker.succeed(f"cat {queue}/{kept}/fault"))
        worker.succeed(f"test -e {ktask}/interrupted/unsaved")
        t.assertIn(f"written under kernel 0.0.0, and this host has {worker.succeed('uname -r').strip()}", report)
        # The pair before rolls the job's files back with it.
        counted = worker.succeed(f"cat {queue}/{kept}/work/count").split()
        t.assertEqual(counted, [str(i) for i in range(40)])

    with subtest("a running job goes back to the pair that the user chose, and on again"):
        chosen = as_tester("compute worker submit -- ${python} ${counter}").strip()
        cjob = f"{queue}/{chosen}"
        ctask = f"{cjob}/compute/jobs/task"

        def checkpoints():
            return json.loads(as_tester(f"compute worker inspect {chosen} --json"))["checkpoints"]

        worker.wait_until_succeeds(f"test -s {cjob}/work/count", timeout=60)
        for taken in [1, 2]:
            as_tester(f"compute worker checkpoint {chosen}")
            worker.wait_until_succeeds(
                f"test $(grep -c 'manual checkpoint complete' {cjob}/log) = {taken}", timeout=60
            )
            # Only the second pair holds this file.
            worker.succeed(f"touch {cjob}/work/later")
        older, newer = [c["number"] for c in checkpoints()]
        listed = as_tester(f"compute worker restore {chosen}").splitlines()
        t.assertEqual([line.split()[0] for line in listed], ["CHECKPOINT", str(older), str(newer)])
        as_tester(f"compute worker restore {chosen} {older}")
        worker.wait_until_succeeds(f"test -e {ctask}/interrupted/later && test ! -e {cjob}/work/later", timeout=60)
        report = worker.succeed(f"cat {cjob}/log")
        t.assertIn(f"stopped to go back to checkpoint {older}", report)
        # Nothing was saved on the way, which would have displaced the pair.
        t.assertNotIn("paused after a checkpoint", report)
        kept = checkpoints()
        t.assertEqual([(c["number"], c["aside"]) for c in kept], [(older, False), (newer, True)])
        t.assertTrue(all(c["files"] and c["bytes"] and c["taken_at"] for c in kept), kept)
        as_tester(f"compute worker restore {chosen} {newer}")
        worker.wait_until_succeeds(f"test -e {cjob}/work/later", timeout=60)
        t.assertEqual([(c["number"], c["aside"]) for c in checkpoints()], [(older, False), (newer, False)])
        # Back once more, this time for good. The next pair replaces the newer.
        as_tester(f"compute worker restore {chosen} {older}")
        worker.wait_until_succeeds(
            f"test $(grep -c 'going back to checkpoint {older}, as requested' {cjob}/log) = 2"
            f" && test ! -e {ctask}/restoring", timeout=60
        )
        as_tester(f"compute worker checkpoint {chosen}")
        worker.wait_until_succeeds(
            f"test $(grep -c 'manual checkpoint complete' {cjob}/log) = 3", timeout=60
        )
        worker.wait_until_fails(f"ls -d {ctask}/aside-*", timeout=10)
        t.assertEqual(len(checkpoints()), 2)
        worker.wait_until_succeeds(f"grep -qx completed {cjob}/result", timeout=120)
        worker.fail(f"test -e {cjob}/work/later")
        counted = worker.succeed(f"cat {cjob}/work/count").split()
        t.assertEqual(counted, [str(i) for i in range(40)])
        worker.fail(f"runuser -u tester -- compute worker restore {chosen} {older}")

    with subtest("a restore that hangs falls back to the pair before it"):
        hung = as_tester("compute worker submit --interval 2 -- ${python} ${counter}").strip()
        htask = f"{queue}/{hung}/compute/jobs/task"
        worker.wait_until_succeeds(f"test -d {htask}/previous", timeout=60)
        as_tester(f"compute worker pause {hung}")
        worker.wait_until_succeeds(f"grep -q 'paused after a checkpoint' {queue}/{hung}/log", timeout=90)
        worker.succeed(f"${python} ${shorten} {htask}/current/*.dmtcp")
        as_tester(f"compute worker resume {hung}")
        worker.wait_until_succeeds(f"test -e {queue}/{hung}/result", timeout=180)
        report = worker.succeed(f"cat {queue}/{hung}/log")
        t.assertEqual(worker.succeed(f"cat {queue}/{hung}/result"), "completed", report)
        # Only the third restore brings the job back.
        before, _, after = report.partition("DMTCP stopped reading the checkpoint before its end")
        t.assertNotIn("the job survived a restore", before)
        t.assertIn("the newest checkpoint could not be restored, so the job resumes", after)
        worker.fail(f"test -e {htask}/restoring")
        counted = worker.succeed(f"cat {queue}/{hung}/work/count").split()
        t.assertEqual(counted, [str(i) for i in range(40)])

    with subtest("a checkpoint that cannot be restored falls back to the pair before it"):
        lost = as_tester("compute worker submit -- ${python} ${counter}").strip()
        ltask = f"{queue}/{lost}/compute/jobs/task"
        worker.wait_until_succeeds(f"test -s {queue}/{lost}/work/count", timeout=60)
        as_tester(f"compute worker checkpoint {lost}")
        worker.wait_until_succeeds(f"grep -q 'manual checkpoint complete' {queue}/{lost}/log", timeout=60)
        worker.succeed(f"touch {queue}/{lost}/home/hold")
        worker.wait_until_succeeds(f"test -e {queue}/{lost}/home/holding", timeout=30)
        # The stop saves the job with the open file, which goes with the
        # worker's private /tmp.
        worker.succeed("systemctl restart compute-queue.service")
        worker.wait_until_succeeds(f"test -e {queue}/{lost}/result", timeout=180)
        report = worker.succeed(f"cat {queue}/{lost}/log")
        t.assertEqual(worker.succeed(f"cat {queue}/{lost}/result"), "completed", report)
        t.assertIn("DMTCP could not restore the job", report)
        t.assertIn("the newest checkpoint could not be restored, so the job resumes", report)
        t.assertEqual(report.count("trying it again"), 1, report)
        t.assertEqual(report.count("trying another"), 1, report)
        worker.fail(f"test -e {ltask}/rejected")
        counted = worker.succeed(f"cat {queue}/{lost}/work/count").split()
        t.assertEqual(counted, [str(i) for i in range(40)])
  '';
}
