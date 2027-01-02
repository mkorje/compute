{ pkgs, module }:
let
  python = pkgs.lib.getExe pkgs.python3;
  criu = pkgs.lib.getExe' pkgs.criu "criu";
  # Appends consecutive integers until released, syncing each one so that a
  # crash loses nothing written before the last checkpoint. It keeps a file
  # in the worker's private /tmp open once its home holds one named hold.
  counting = pkgs.writeText "counting.py" ''
    import os, sys, time
    home, held = os.environ["HOME"], None
    i = 0
    while not os.path.exists(sys.argv[1]):
        if held is None and os.path.exists(os.path.join(home, "hold")):
            open("/tmp/held", "w").close()
            held = open("/tmp/held")
            open(os.path.join(home, "holding"), "w").close()
        with open("numbers", "a") as output:
            print(i, file=output)
            output.flush()
            os.fsync(output.fileno())
        i += 1
        time.sleep(0.1)
  '';
  # Counts like counting.py, but as a static program, which DMTCP cannot enter.
  static = pkgs.runCommandCC "static" { buildInputs = [ pkgs.glibc.static ]; } ''
    cat > count.c <<EOF
    #include <stdio.h>
    #include <unistd.h>
    int main(int argc, char **argv) {
        for (int i = 0; access(argv[argc - 1], F_OK) != 0; i++) {
            FILE *numbers = fopen("numbers", "a");
            fprintf(numbers, "%d\\n", i);
            fclose(numbers);
            usleep(100000);
        }
        return 0;
    }
    EOF
    cc -O2 -static count.c -o $out
  '';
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
  # Counts until its working directory holds a file named stop. One named grow
  # makes it take more memory than any limit here.
  growing = pkgs.writeText "growing.py" ''
    import os, time
    i = 0
    while not os.path.exists("stop"):
        with open("numbers", "a") as output:
            print(i, file=output)
        i += 1
        if os.path.exists("grow"):
            hoard = bytearray(b"x") * (512 << 20)
        time.sleep(0.1)
  '';
  # Counts in its first process and in two whose parents have exited, one of
  # them in a session whose leader is gone too, until its working directory
  # holds a file named stop. Given stray, it does not adopt those two, as
  # compute has every CRIU job do. Given left, it also has a process whose
  # parent has left their session, and the leader of that is gone.
  orphans = pkgs.writeText "orphans.py" ''
    import ctypes, os, sys, time

    def count(name):
        i = 0
        while not os.path.exists("stop"):
            with open(name, "a") as output:
                print(i, file=output)
            i += 1
            time.sleep(0.1)

    def orphan(name, session, run=count):
        parent = os.fork()
        if parent != 0:
            os.waitpid(parent, 0)
            return
        if session:
            os.setsid()
        if os.fork() == 0:
            run(name)
        os._exit(0)

    def left(name):
        if os.fork() == 0:
            count(name)
            os._exit(0)
        os.setsid()
        count("leaver")

    if "stray" in sys.argv:
        PR_SET_CHILD_SUBREAPER = 36
        ctypes.CDLL(None).prctl(PR_SET_CHILD_SUBREAPER, 0, 0, 0, 0)
    orphan("plain", False)
    orphan("daemon", True)
    if "left" in sys.argv:
        orphan("left", True, left)
    count("numbers")
  '';
  # Counts until its working directory holds a file named stop, and never waits
  # for its children. Each has started a process in a session of its own, and
  # both have exited.
  zombies = pkgs.writeText "zombies.py" ''
    import os, time
    # CRIU's helpers take the first free IDs after this process. Leave some
    # that nothing else can take meanwhile.
    for _ in range(8):
        os.waitpid(os.fork() or os._exit(0), 0)
    for _ in range(4):
        if os.fork() == 0:
            os.setsid()
            os.fork()
            os._exit(0)
    i = 0
    while not os.path.exists("stop"):
        with open("numbers", "a") as output:
            print(i, file=output)
        i += 1
        time.sleep(0.1)
  '';
  # Marks a stored submission as a CRIU job, as the job itself could.
  flip = pkgs.writeText "flip.py" ''
    import sys
    header, rest = open(sys.argv[1], "rb").read().split(b"\0", 1)
    fields = header.split(b" ")
    fields.insert(1, b"criu")
    open(sys.argv[1], "wb").write(b" ".join(fields) + b"\0" + rest)
  '';
in
pkgs.testers.runNixOSTest {
  name = "compute-criu";
  nodes.worker = {
    imports = [ module ];
    virtualisation = {
      additionalPaths = [
        counting
        static
        flip
        growing
        orphans
        zombies
      ];
      memorySize = 2048;
      cores = 2;
    };
    # As on the desktop: without CAP_SYS_PTRACE, trace only descendants.
    boot.kernel.sysctl."kernel.yama.ptrace_scope" = 1;
    # Test VMs panic even on an out-of-memory kill inside a job's limit.
    boot.kernel.sysctl."vm.panic_on_oom" = 1;
    services.journald.settings.Journal.Storage = "persistent";
    users.users.tester.isNormalUser = true;
    services.compute = {
      worker.enable = true;
      # Stops and restores target the first slot.
      worker.maxJobs = 1;
      worker.createUser = false;
      worker.user = "tester";
      worker.criu.enable = true;
    };
    # Give up soon on a restore that hangs, but after a test of one passes.
    systemd.services.compute-queue.environment.COMPUTE_RESTORE_PATIENCE = "15";
  };

  testScript = ''
    import json

    queue = "/var/lib/compute-queue"
    runtime = "/run/compute/compute-queue"
    release = f"{queue}/release"
    none = ["0000000000000000"]
    # CAP_CHECKPOINT_RESTORE and CAP_SYS_PTRACE
    criu_caps = ["0000010000080000"]
    # Those, CAP_SYS_ADMIN and CAP_SYS_TIME
    keeper_caps = ["0000010002280000"]


    def as_tester(command):
        return worker.succeed(f"runuser -u tester -- {command}")


    def caps(pid):
        # The distinct inheritable, permitted, effective and ambient sets.
        return sorted(set(worker.succeed(
            f"grep -E '^Cap(Inh|Prm|Eff|Amb)' /proc/{pid}/status | cut -f2"
        ).split()))


    def wait(command, timeout=60):
        try:
            return worker.wait_until_succeeds(command, timeout=timeout)
        except Exception:
            print(worker.execute(
                f"cat {job}/result {job}/log; journalctl -o cat -u compute-queue.service;"
                f" grep -E 'Error|Warn' {task}/criu-dump.log"
            )[1])
            raise


    def keeper(role="serve"):
        return worker.succeed(f"pgrep -u tester -f 'compute-keeper(-wrapped)? --{role}'").strip()


    def parent(process):
        return worker.succeed(f"ps -o ppid= -p {process}").strip()


    def adopted():
        # CRIU restored the job under its PID, as a child of this boot's warden.
        wait(
            f"parent=$(ps -o ppid= -p {pid} | tr -d ' ') && test -n \"$parent\""
            " && test \"$parent\" = \"$(pgrep -u tester -f 'compute-keeper(-wrapped)? --warden')\""
        )
        t.assertEqual(caps(pid), none)
        t.assertEqual(caps(keeper("warden")), criu_caps)


    def clocks(process):
        # The offsets of its time namespace, in seconds.
        return {
            name: int(seconds)
            for name, seconds, _ in map(
                str.split, worker.succeed(f"cat /proc/{process}/timens_offsets").splitlines()
            )
        }


    def only_keepers_hold_capabilities():
        # The service may have stopped for want of work.
        held = worker.execute("pgrep -u tester -f 'compute-keeper(-wrapped)? --(serve|warden)'")[1].split()
        for other in worker.execute("pgrep -u tester")[1].split():
            if other in held:
                continue
            # A process can exit between pgrep and reading its status.
            status, found = worker.execute(
                f"grep -E '^Cap(Inh|Prm|Eff|Amb)' /proc/{other}/status | cut -f2"
            )
            if status != 0:
                worker.fail(f"test -e /proc/{other}")
                continue
            t.assertEqual(sorted(set(found.split())), none, worker.succeed(f"ps -o args= -p {other} || true"))


    def numbers():
        return [int(n) for n in worker.succeed(f"cat {output}").split()]


    def wait_for_numbers(minimum):
        wait(f"test $(wc -l < {output}) -ge {minimum}", timeout=120)
        return numbers()


    def stopped_cleanly(unit):
        result = worker.succeed(f"systemctl show -P Result {unit}").strip()
        t.assertEqual(result, "success", worker.succeed(f"journalctl -o cat -u {unit}"))


    start_all()
    worker.wait_for_unit("multi-user.target")

    with subtest("only compute-keeper and its warden hold the worker's capabilities"):
        worker.succeed("test $(cat /proc/sys/kernel/yama/ptrace_scope) = 1")
        job_id = as_tester(
            f"compute worker submit --criu --interval 2 -- ${python} ${counting} {release}"
        ).strip()
        job = f"{queue}/{job_id}"
        task = f"{job}/compute/jobs/task"
        output = f"{job}/work/numbers"
        wait(f"test -L {task}/current")
        pid = worker.succeed(f"cat {task}/pid").strip()
        t.assertEqual(caps(pid), none)
        # Far above the PIDs a fresh boot uses, so a restore finds it free.
        t.assertGreater(int(pid), int(worker.succeed("cat /proc/sys/kernel/pid_max")) // 2)
        drain = worker.succeed("systemctl show -P MainPID compute-queue.service").strip()
        t.assertEqual(caps(drain), none)
        t.assertEqual(caps(worker.succeed(f"cat {runtime}/criu").strip()), none)
        t.assertEqual(caps(keeper()), keeper_caps)
        t.assertEqual(parent(keeper()), drain)
        # The warden runs the job's dumps inside its sandbox.
        warden = keeper("warden")
        t.assertEqual(caps(warden), criu_caps)
        t.assertEqual(parent(warden), keeper())
        t.assertEqual(parent(pid), warden)
        workload = worker.succeed(f"cat /proc/{warden}/cgroup").strip()
        t.assertTrue(workload.endswith("/workload"), workload)
        only_keepers_hold_capabilities()
        wait_for_numbers(20)
        as_tester(f"compute worker checkpoint {job_id}")
        wait(f"grep -q 'manual checkpoint complete' {job}/log")

    with subtest("power loss resumes from the last periodic checkpoint, with the job's clocks"):
        # Lose enough uptime that a sleep spanning the restore would stand out.
        worker.wait_until_succeeds("awk '{exit $1 < 60}' /proc/uptime", timeout=90)
        worker.crash()
        worker.start()
        worker.wait_for_unit("compute-queue.service")
        adopted()
        # The job's clocks continue from its last image, far ahead of the
        # new boot's, so its sleeps end on time.
        saved = int(worker.succeed(f"head -1 {task}/current/clock | cut -d' ' -f2"))
        offsets = clocks(pid)
        uptime = float(worker.succeed("cut -d' ' -f1 /proc/uptime"))
        t.assertGreater(offsets["monotonic"], 30)
        t.assertGreater(offsets["boottime"], 30)
        t.assertGreaterEqual(uptime + offsets["monotonic"] + 1, saved)
        # Twenty numbers take seconds, not the uptime that the crash lost.
        wait(f"test $(wc -l < {output}) -ge {len(numbers()) + 20}", timeout=20)
        after = numbers()
        t.assertEqual(after, list(range(len(after))))

    with subtest("pausing saves and stops a CRIU job"):
        as_tester("compute worker pause")
        worker.wait_until_succeeds(f"grep -q 'paused after a checkpoint' {job}/log", timeout=90)
        worker.fail("pgrep -u tester -f ${counting}")
        as_tester("compute worker resume")
        worker.wait_until_succeeds("pgrep -u tester -f ${counting}", timeout=60)
        wait_for_numbers(len(numbers()) + 20)

    with subtest("a job goes on from a dump that took longer than anyone waited"):
        # Nobody waits for the answer to this request.
        as_tester(f"sh -c 'echo gone > {runtime}/stop'")
        wait(f"grep -q 'stopped by a checkpoint that took too long' {job}/log")
        after = wait_for_numbers(len(numbers()) + 20)
        t.assertEqual(after, list(range(len(after))))

    with subtest("the released job completes"):
        worker.succeed(f"touch {release}")
        worker.wait_until_succeeds(f"grep -qx completed {job}/result", timeout=60)
        final = numbers()
        t.assertEqual(final, list(range(len(final))))
        worker.succeed(f"test ! -e {job}/roots", f"test ! -e {task}/roots")

    with subtest("a planned shutdown saves a job that has no checkpoint yet"):
        # Without periodic checkpoints, only a stop saves this job.
        worker.succeed(f"rm {release}")
        job_id = as_tester(
            f"compute worker submit --criu --interval 3600 -- ${python} ${counting} {release}"
        ).strip()
        job = f"{queue}/{job_id}"
        task = f"{job}/compute/jobs/task"
        output = f"{job}/work/numbers"
        wait_for_numbers(20)
        pid = worker.succeed(f"cat {task}/pid").strip()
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
        worker.wait_for_unit("compute-queue.service")
        adopted()
        after = wait_for_numbers(len(numbers()) + 20)
        t.assertEqual(after, list(range(len(after))))

    with subtest("a planned stop saves the job, which resumes without repeating output"):
        before = worker.succeed(f"readlink {task}/current")
        # The path unit restarts the service while work is pending.
        worker.succeed("systemctl stop compute-queue.path compute-queue.service")
        stopped_cleanly("compute-queue.service")
        t.assertNotEqual(worker.succeed(f"readlink {task}/current"), before)
        worker.fail("pgrep -u tester -f ${counting}")
        saved = numbers()
        worker.succeed("systemctl start compute-queue.path")
        worker.wait_for_unit("compute-queue.service")
        adopted()
        current = wait_for_numbers(len(saved) + 20)
        t.assertEqual(current, list(range(len(current))))
        worker.succeed(f"touch {release}")
        wait(f"grep -qx completed {job}/result")
        final = numbers()
        t.assertEqual(final, list(range(len(final))))

    with subtest("other jobs on a CRIU worker run without capabilities"):
        plain = as_tester("compute worker submit -- sleep 600").strip()
        worker.wait_until_succeeds("pgrep -u tester -x sleep", timeout=60)
        only_keepers_hold_capabilities()
        t.assertIn("cancelled", as_tester(f"compute worker cancel {plain}"))

    with subtest("cancelling stops a CRIU job"):
        running = as_tester("compute worker submit --criu -- sleep 600").strip()
        worker.wait_until_succeeds(f"test -e {runtime}/criu", timeout=60)
        t.assertIn("cancelled", as_tester(f"compute worker cancel {running}"))
        worker.wait_until_fails("pgrep -u tester -x sleep", timeout=30)

    with subtest("a tampered image cannot give a job capabilities"):
        victim = as_tester(
            f"compute worker submit --criu --interval 2 -- ${python} ${counting} {queue}/never"
        ).strip()
        vtask = f"{queue}/{victim}/compute/jobs/task"
        worker.wait_until_succeeds(f"test -L {vtask}/current", timeout=60)
        as_tester("compute worker pause")
        worker.wait_until_succeeds(
            f"grep -q 'paused after a checkpoint' {queue}/{victim}/log", timeout=90
        )
        # Any process of the queue user could write an image of a process
        # holding the one capability CRIU keeps while restoring.
        worker.succeed(
            "systemd-run --unit privileged --uid=tester -p StandardOutput=null"
            " -p AmbientCapabilities=CAP_CHECKPOINT_RESTORE"
            " ${python} -c 'import time; time.sleep(600)'"
        )
        evil = worker.wait_until_succeeds(
            "systemctl show -P MainPID privileged | grep -vx 0"
        ).strip()
        t.assertEqual(caps(evil), ["0000010000000000"])
        worker.succeed(
            f"mkdir {vtask}/images/99",
            f"${criu} dump -t {evil} -D {vtask}/images/99 -L /var/empty --manage-cgroups=ignore",
            f"mkdir {vtask}/images/99/work",
            f"chown -R tester {vtask}/images/99",
            f"ln -sfn images/99 {vtask}/current",
            f"echo {evil} > {vtask}/pid",
        )
        as_tester("compute worker resume")
        worker.wait_until_succeeds(f"test -e {queue}/{victim}/result", timeout=180)
        t.assertIn("failed", worker.succeed(f"cat {queue}/{victim}/result"))
        t.assertIn("holds capabilities", worker.succeed(f"cat {queue}/{victim}/log"))
        worker.fail("pgrep -u tester -f time.sleep")

    with subtest("a tampered PID cannot aim a dump at another process"):
        worker.succeed(
            "systemd-run --unit secret -p StandardOutput=null -p StandardError=null"
            " ${python} -c 'import time; time.sleep(600)'"
        )
        secret = worker.wait_until_succeeds(
            "systemctl show -P MainPID secret | grep -vx 0"
        ).strip()
        aimed = as_tester(
            f"compute worker submit --criu --interval 2 -- ${python} ${counting} {queue}/never"
        ).strip()
        atask = f"{queue}/{aimed}/compute/jobs/task"
        worker.wait_until_succeeds(f"test -L {atask}/current", timeout=60)
        as_tester("compute worker pause")
        worker.wait_until_succeeds(
            f"grep -q 'paused after a checkpoint' {queue}/{aimed}/log", timeout=90
        )
        as_tester(f"sh -c 'echo {secret} > {atask}/pid'")
        as_tester("compute worker resume")
        try:
            worker.wait_until_succeeds(f"test -e {queue}/{aimed}/result", timeout=180)
        finally:
            print(worker.execute(f"cat {queue}/{aimed}/log; find {queue}/{aimed} -name '*.img'")[1])
        t.assertIn("failed", worker.succeed(f"cat {queue}/{aimed}/result"))
        worker.succeed(f"grep -q 'not the restored job' {queue}/{aimed}/log")
        worker.fail(f"find {queue}/{aimed} -name '*-{secret}.img' | grep .")
        worker.succeed(f"kill -0 {secret}")
        worker.fail("pgrep -u tester -f ${counting}")

    with subtest("a CRIU job can neither list the queue nor write its records"):
        nosy = as_tester(
            f"compute worker submit --criu -- sh -c '! ls {queue} && ! ls /"
            " && ! touch ../beside && ! echo x >> ../command && touch hidden'"
        ).strip()
        worker.wait_until_succeeds(f"test -e {queue}/{nosy}/result", timeout=60)
        worker.succeed(
            f"grep -qx completed {queue}/{nosy}/result",
            f"test -e {queue}/{nosy}/work/hidden",
            f"test ! -e {queue}/{nosy}/beside",
        )

    with subtest("a job's symlinks cannot lead its supervisor out of its directory"):
        worker.succeed(
            f"echo 'Error: secret of another job' > {queue}/secret",
            f"chown tester {queue}/secret",
        )
        lured = as_tester(
            f"compute worker submit --criu --interval 2 -- ${python} ${counting} {queue}/never"
        ).strip()
        ltask = f"{queue}/{lured}/compute/jobs/task"
        worker.wait_until_succeeds(f"test -L {ltask}/current", timeout=60)
        as_tester("compute worker pause")
        worker.wait_until_succeeds(
            f"grep -q 'paused after a checkpoint' {queue}/{lured}/log", timeout=90
        )
        # The job could plant this link in every checkpoint. CRIU cannot write
        # its log there, and the supervisor then quotes the log's errors in the
        # job's own log.
        for generation in worker.succeed(f"ls -d {ltask}/images/[0-9]*").split():
            as_tester(f"ln -sfn {queue}/secret {generation}/restore.log")
        as_tester("compute worker resume")
        worker.wait_until_succeeds(f"test -e {queue}/{lured}/result", timeout=180)
        told = worker.succeed(f"cat {queue}/{lured}/log")
        t.assertIn("criu restore failed", told)
        t.assertNotIn("secret", told)
        worker.succeed(f"grep -qx 'Error: secret of another job' {queue}/secret")

    with subtest("a link in a job's checkpoint cannot lead it into another job"):
        linked = as_tester(
            f"compute worker submit --criu --interval 2 -- ${python} ${counting} {queue}/never"
        ).strip()
        ltask = f"{queue}/{linked}/compute/jobs/task"
        worker.wait_until_succeeds(f"test -L {ltask}/current", timeout=60)
        as_tester("compute worker pause")
        worker.wait_until_succeeds(
            f"grep -q 'paused after a checkpoint' {queue}/{linked}/log", timeout=90
        )
        # The job could do this too. It would then count in the other one's
        # directory, and could replace that one's command.
        for generation in worker.succeed(f"ls -d {ltask}/images/[0-9]*").split():
            as_tester(
                f"sh -c 'mv {generation}/work {generation}/kept"
                f" && ln -s {queue}/{lured} {generation}/work'"
            )
        as_tester("compute worker resume")
        worker.wait_until_succeeds(f"test -e {queue}/{linked}/result", timeout=60)
        t.assertIn("failed", worker.succeed(f"cat {queue}/{linked}/result"))
        t.assertIn(
            "the working tree in the checkpoint is not a directory",
            worker.succeed(f"cat {queue}/{linked}/log"),
        )
        worker.succeed(f"test ! -L {queue}/{linked}/work", f"test ! -e {queue}/{lured}/numbers")

    with subtest("editing its command cannot make a DMTCP job a CRIU job"):
        flipped = as_tester(
            f"compute worker submit --interval 2 -- ${python} ${counting} {queue}/never"
        ).strip()
        worker.wait_until_succeeds(
            f"ls {queue}/{flipped}/compute/jobs/task/generation-*/*.dmtcp", timeout=60
        )
        as_tester("compute worker pause")
        worker.wait_until_succeeds(
            f"grep -q 'paused after a checkpoint' {queue}/{flipped}/log", timeout=90
        )
        as_tester(f"${python} ${flip} {queue}/{flipped}/command")
        as_tester("compute worker resume")
        # The worker refuses to hand it compute-keeper.
        worker.wait_until_succeeds(f"test -e {queue}/{flipped}/result", timeout=60)
        t.assertIn("failed", worker.succeed(f"cat {queue}/{flipped}/result"))
        t.assertIn("disagree", worker.succeed(f"cat {queue}/{flipped}/log"))
        only_keepers_hold_capabilities()

    with subtest("a CRIU job passes an early restore test"):
        tested = as_tester("compute worker submit --criu --preflight 3s -- ${python} ${counting} stop").strip()
        worker.wait_until_succeeds(
            f"grep -q 'survived a restore from its checkpoint' {queue}/{tested}/log", timeout=90
        )
        t.assertIn("stopped after a checkpoint to test a restore", worker.succeed(f"cat {queue}/{tested}/log"))
        record = json.loads(as_tester(f"compute worker inspect {tested} --json"))
        t.assertEqual(record["preflight"], "passed")
        # The next checkpoint follows by what this one cost.
        froze = int(worker.succeed(f"cat {queue}/{tested}/compute/jobs/task/current/froze"))
        t.assertIn(froze, range(1, 30_000))
        t.assertIn(record["checkpoint_interval_s"], range(900, 3 * 3600))
        worker.succeed(f"touch {queue}/{tested}/work/stop")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{tested}/result", timeout=60)
        counted = [int(n) for n in worker.succeed(f"cat {queue}/{tested}/work/numbers").split()]
        t.assertEqual(counted, list(range(len(counted))))
        only_keepers_hold_capabilities()

    with subtest("CRIU saves a program that DMTCP cannot"):
        odd = as_tester("compute worker submit --preflight 3s -- ${static} stop").strip()
        worker.wait_until_succeeds(
            f"grep -q 'survived a restore from its checkpoint' {queue}/{odd}/log", timeout=90
        )
        t.assertIn("is statically linked, so CRIU saves the job", worker.succeed(f"cat {queue}/{odd}/log"))
        record = json.loads(as_tester(f"compute worker inspect {odd} --json"))
        t.assertEqual(record["checkpoint"], "criu")
        t.assertIn("DMTCP cannot save", record["checkpoint_reason"])
        worker.succeed(f"touch {queue}/{odd}/work/stop")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{odd}/result", timeout=60)
        counted = [int(n) for n in worker.succeed(f"cat {queue}/{odd}/work/numbers").split()]
        t.assertEqual(counted, list(range(len(counted))))
        only_keepers_hold_capabilities()

    with subtest("a damaged CRIU checkpoint falls back to the one before"):
        kept = as_tester("compute worker submit --criu --interval 2 -- ${python} ${counting} stop").strip()
        ktask = f"{queue}/{kept}/compute/jobs/task"
        worker.wait_until_succeeds(f"test $(ls {ktask}/images | grep -cx '[0-9]*') -ge 2", timeout=90)
        as_tester(f"compute worker pause {kept}")
        worker.wait_until_succeeds(f"grep -q 'paused after a checkpoint' {queue}/{kept}/log", timeout=90)
        damaged = worker.succeed(f"readlink {ktask}/current").strip()
        worker.succeed(f"${python} ${damage} $(ls -S {ktask}/current/pages-*.img | head -1)")
        # Each generation records its host, and a restore says what changed since.
        worker.succeed(f"grep -qx \"kernel $(uname -r)\" {ktask}/current/host")
        previous = worker.succeed(f"ls {ktask}/images | grep -x '[0-9]*' | sort -n | head -1").strip()
        worker.succeed(f"sed -i 's/^kernel .*/kernel 0.0.0/' {ktask}/images/{previous}/host")
        as_tester(f"compute worker resume {kept}")
        worker.wait_until_succeeds(
            f"grep -q 'restored the job from its last CRIU checkpoint' {queue}/{kept}/log", timeout=60
        )
        report = worker.succeed(f"cat {queue}/{kept}/log")
        t.assertIn(f"generation {damaged.removeprefix('images/')} is damaged", report)
        # The drain collects this from the supervisor a moment later.
        worker.wait_until_succeeds(f"grep -q 'is damaged' {queue}/{kept}/fault", timeout=30)
        t.assertIn("written under kernel 0.0.0", report)
        worker.succeed(f"test ! -e {ktask}/{damaged}")
        worker.succeed(f"touch {queue}/{kept}/work/stop")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{kept}/result", timeout=60)
        counted = [int(n) for n in worker.succeed(f"cat {queue}/{kept}/work/numbers").split()]
        t.assertEqual(counted, list(range(len(counted))))
        only_keepers_hold_capabilities()

    with subtest("a planned stop that cannot save a CRIU job says why"):
        unsaved = as_tester("compute worker submit --criu -- ${python} ${counting} stop").strip()
        ujob = f"{queue}/{unsaved}"
        worker.wait_until_succeeds(f"test -s {ujob}/work/numbers", timeout=60)
        as_tester(f"compute worker checkpoint {unsaved}")
        worker.wait_until_succeeds(f"grep -q 'manual checkpoint complete' {ujob}/log", timeout=60)
        worker.fail(f"test -e {ujob}/fault")
        # The queue's user cannot read this file, so copying the job's files
        # fails, and with it the dump.
        worker.succeed(f"install -m 000 /dev/null {ujob}/work/blocker")
        worker.succeed("systemctl stop compute-queue.path compute-queue.service")
        report = worker.succeed(f"cat {ujob}/fault {ujob}/log")
        t.assertIn("the worker stopped without saving the job", report)
        # It goes on from the last checkpoint, whose files lack that one.
        worker.succeed("systemctl start compute-queue.path")
        worker.wait_until_succeeds(f"test ! -e {ujob}/work/blocker", timeout=60)
        worker.succeed(f"touch {ujob}/work/stop")
        worker.wait_until_succeeds(f"grep -qx completed {ujob}/result", timeout=60)
        counted = [int(n) for n in worker.succeed(f"cat {ujob}/work/numbers").split()]
        t.assertEqual(counted, list(range(len(counted))))

    with subtest("a paused or running CRIU job goes back to the checkpoint that the user chose"):
        chosen = as_tester("compute worker submit --criu -- ${python} ${counting} stop").strip()
        cjob = f"{queue}/{chosen}"
        ctask = f"{cjob}/compute/jobs/task"

        def checkpoints():
            record = json.loads(as_tester(f"compute worker inspect {chosen} --json"))
            return [(c["number"], c["aside"]) for c in record["checkpoints"]]

        worker.wait_until_succeeds(f"test -s {cjob}/work/numbers", timeout=60)
        as_tester(f"compute worker checkpoint {chosen}")
        worker.wait_until_succeeds(f"grep -q 'manual checkpoint complete' {cjob}/log", timeout=60)
        worker.succeed(f"touch {cjob}/work/later")
        as_tester(f"compute worker pause {chosen}")
        worker.wait_until_succeeds(f"grep -q 'paused after a checkpoint' {cjob}/log", timeout=90)
        (older, _), (newer, _) = checkpoints()
        t.assertIn("once the job's pause ends", as_tester(f"compute worker restore {chosen} {older}"))
        t.assertEqual(checkpoints(), [(older, False), (newer, False)])
        as_tester(f"compute worker resume {chosen}")
        worker.wait_until_succeeds(
            f"grep -q 'restored the job from its last CRIU checkpoint' {cjob}/log", timeout=60
        )
        t.assertEqual(worker.succeed(f"readlink {ctask}/current").strip(), f"images/{older}")
        t.assertEqual(checkpoints(), [(older, False), (newer, True)])
        worker.succeed(f"test ! -e {cjob}/work/later", f"test -e {ctask}/interrupted/later")
        # The job's next checkpoint replaces the one it went back past.
        worker.wait_until_succeeds(f"test ! -e {ctask}/restoring", timeout=30)
        as_tester(f"compute worker checkpoint {chosen}")
        worker.wait_until_succeeds(
            f"test $(grep -c 'manual checkpoint complete' {cjob}/log) = 2", timeout=60
        )
        worker.wait_until_fails(f"ls -d {ctask}/aside-*", timeout=10)
        (first, _), (second, _) = checkpoints()
        t.assertEqual(first, older)
        # A running job stops at once, with nothing saved on the way.
        worker.succeed(f"touch {cjob}/work/later")
        as_tester(f"compute worker restore {chosen} {older}")
        worker.wait_until_succeeds(
            f"test $(grep -c 'restored the job from its last CRIU checkpoint' {cjob}/log) = 2", timeout=60
        )
        t.assertEqual(checkpoints(), [(older, False), (second, True)])
        report = worker.succeed(f"cat {cjob}/log")
        t.assertEqual(report.count("paused after a checkpoint"), 1, report)
        worker.succeed(f"test ! -e {cjob}/work/later")
        # A damaged choice leaves the running job alone.
        before = worker.succeed(f"stat -c %y {ctask}/aside-{second}/pages-1.img").strip()
        worker.succeed(
            f"${python} ${damage} {ctask}/aside-{second}/pages-1.img",
            f"touch -d '{before}' {ctask}/aside-{second}/pages-1.img",
        )
        as_tester(f"compute worker restore {chosen} {second}")
        worker.wait_until_succeeds(
            f"grep -q 'checkpoint {second} did not pass its check, so the job goes on' {cjob}/log", timeout=60
        )
        worker.succeed(f"test $(grep -c 'stopped to go back' {cjob}/log) = 1", f"touch {cjob}/work/stop")
        worker.wait_until_succeeds(f"grep -qx completed {cjob}/result", timeout=60)
        counted = [int(n) for n in worker.succeed(f"cat {cjob}/work/numbers").split()]
        t.assertEqual(counted, list(range(len(counted))))
        only_keepers_hold_capabilities()

    with subtest("a CRIU restore that hangs falls back to the one before"):
        hung = as_tester("compute worker submit --criu --interval 2 -- ${python} ${counting} stop").strip()
        htask = f"{queue}/{hung}/compute/jobs/task"
        worker.wait_until_succeeds(f"test $(ls {htask}/images | grep -cx '[0-9]*') -ge 2", timeout=90)
        as_tester(f"compute worker pause {hung}")
        worker.wait_until_succeeds(f"grep -q 'paused after a checkpoint' {queue}/{hung}/log", timeout=90)
        stuck = worker.succeed(f"readlink {htask}/current").strip()
        # CRIU waits for a writer when it opens this image. Without checksums,
        # compute takes the images as they are.
        worker.succeed(f"cd {htask}/current && rm manifest inventory.img")
        as_tester(f"mkfifo {htask}/current/inventory.img")
        as_tester(f"compute worker resume {hung}")
        worker.wait_until_succeeds(f"test -e {htask}/restoring", timeout=60)
        # A pause while CRIU hangs ends the restore, and not the checkpoint.
        as_tester(f"compute worker pause {hung}")
        worker.wait_until_succeeds(
            f"grep -q 'paused while it was being restored' {queue}/{hung}/log", timeout=10
        )
        t.assertEqual(worker.succeed(f"readlink {htask}/current").strip(), stuck)
        as_tester(f"compute worker resume {hung}")
        worker.wait_until_succeeds(
            f"grep -q 'restored the job from its last CRIU checkpoint' {queue}/{hung}/log", timeout=150
        )
        report = worker.succeed(f"cat {queue}/{hung}/log")
        before, _, after = report.partition("CRIU stopped making progress")
        t.assertNotIn("the job survived a restore", before)
        t.assertIn(f"checkpoint generation {stuck.removeprefix('images/')} could not be restored", after)
        worker.fail(f"test -e {htask}/{stuck}")
        worker.wait_until_succeeds(f"test ! -e {htask}/restoring", timeout=30)
        worker.succeed(f"touch {queue}/{hung}/work/stop")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{hung}/result", timeout=60)
        counted = [int(n) for n in worker.succeed(f"cat {queue}/{hung}/work/numbers").split()]
        t.assertEqual(counted, list(range(len(counted))))
        only_keepers_hold_capabilities()

    with subtest("a CRIU checkpoint that cannot be restored falls back to the one before"):
        lost = as_tester("compute worker submit --criu -- ${python} ${counting} stop").strip()
        ltask = f"{queue}/{lost}/compute/jobs/task"
        worker.wait_until_succeeds(f"test -s {queue}/{lost}/work/numbers", timeout=60)
        as_tester(f"compute worker checkpoint {lost}")
        worker.wait_until_succeeds(f"test -L {ltask}/current", timeout=60)
        older = worker.succeed(f"readlink {ltask}/current").strip()
        worker.succeed(f"touch {queue}/{lost}/home/hold")
        worker.wait_until_succeeds(f"test -e {queue}/{lost}/home/holding", timeout=30)
        # The stop saves the job with the open file, which goes with the
        # worker's private /tmp.
        worker.succeed("systemctl restart compute-queue.service")
        worker.wait_until_succeeds(
            f"grep -q 'restored the job from its last CRIU checkpoint' {queue}/{lost}/log", timeout=150
        )
        report = worker.succeed(f"cat {queue}/{lost}/log")
        t.assertIn("criu restore failed", report)
        t.assertIn(f"could not be restored, so the job resumes from generation {older.removeprefix('images/')}", report)
        t.assertEqual(report.count("trying it again"), 1, report)
        t.assertEqual(report.count("trying another"), 1, report)
        t.assertEqual(worker.succeed(f"readlink {ltask}/current").strip(), older)
        worker.fail(f"test -e {ltask}/rejected")
        worker.succeed(f"touch {queue}/{lost}/work/stop")
        worker.wait_until_succeeds(f"grep -qx completed {queue}/{lost}/result", timeout=60)
        counted = [int(n) for n in worker.succeed(f"cat {queue}/{lost}/work/numbers").split()]
        t.assertEqual(counted, list(range(len(counted))))
        only_keepers_hold_capabilities()

    with subtest("CRIU restores zombies whose session leaders are zombies too"):
        idle = as_tester("compute worker submit --criu -- ${python} ${zombies}").strip()
        job, task = f"{queue}/{idle}", f"{queue}/{idle}/compute/jobs/task"
        output = f"{job}/work/numbers"
        wait(f"test -s {output}")
        pid = worker.succeed(f"cat {task}/pid").strip()
        processes = f"ps -o state=,pid=,sid= --ppid {pid} | sort"
        wait(f"test $({processes} | grep -c ^Z) = 8")
        before = worker.succeed(processes)
        # Without the patch in flake.nix, nearly every such restore hangs.
        for turn in (1, 2):
            as_tester(f"compute worker pause {idle}")
            wait(f"test $(grep -c 'paused after a checkpoint' {job}/log) = {turn}", timeout=90)
            saved = len(numbers())
            as_tester(f"compute worker resume {idle}")
            wait(f"test $(grep -c 'restored the job from its last CRIU checkpoint' {job}/log) = {turn}")
            wait_for_numbers(saved + 10)
            t.assertEqual(worker.succeed(processes), before)
        t.assertNotIn("stopped making progress", worker.succeed(f"cat {job}/log"))
        worker.succeed(f"touch {job}/work/stop")
        wait(f"grep -qx completed {job}/result")
        counted = numbers()
        t.assertEqual(counted, list(range(len(counted))))
        only_keepers_hold_capabilities()

    with subtest("CRIU saves processes whose parents have exited"):
        family = as_tester("compute worker submit --criu -- ${python} ${orphans}").strip()
        job, task = f"{queue}/{family}", f"{queue}/{family}/compute/jobs/task"
        counts = [f"{job}/work/{name}" for name in ("numbers", "plain", "daemon")]

        def grow():
            for path in counts:
                wait(f"test -s {path}")
                seen = int(worker.succeed(f"wc -l < {path}"))
                wait(f"test $(wc -l < {path}) -ge {seen + 10}")

        def children():
            pid = worker.succeed(f"cat {task}/pid").strip()
            return worker.succeed(f"ps -o pid=,sid= --ppid {pid} | sort -n").splitlines()

        grow()
        before = children()
        t.assertEqual(len(before), 2, before)
        # The second dump has to find them all again.
        for turn in (1, 2):
            as_tester(f"compute worker pause {family}")
            wait(f"test $(grep -c 'paused after a checkpoint' {job}/log) = {turn}", timeout=90)
            worker.fail("pgrep -u tester -f ${orphans}")
            as_tester(f"compute worker resume {family}")
            wait(f"test $(grep -c 'restored the job from its last CRIU checkpoint' {job}/log) = {turn}")
            grow()
            t.assertEqual(children(), before)
        worker.succeed(f"touch {job}/work/stop")
        wait(f"grep -qx completed {job}/result")
        for path in counts:
            counted = [int(n) for n in worker.succeed(f"cat {path}").split()]
            t.assertEqual(counted, list(range(len(counted))))
        only_keepers_hold_capabilities()

    for how, reason in [
        ("stray", "cannot save a process of the job that has lost its parent"),
        ("left", "could not restore the session of process"),
    ]:
        with subtest(f"a CRIU job with a process that no restore would bring back says so: {how}"):
            doomed = as_tester(f"compute worker submit --criu -- ${python} ${orphans} {how}").strip()
            job, task = f"{queue}/{doomed}", f"{queue}/{doomed}/compute/jobs/task"
            wait(f"test -s {job}/work/plain && test -s {job}/work/daemon")
            if how == "left":
                wait(f"test -s {job}/work/left && test -s {job}/work/leaver")
            as_tester(f"compute worker checkpoint {doomed}")
            wait(f"grep -q '{reason}' {job}/log")
            worker.fail(f"test -L {task}/current")
            t.assertIn("cancelled", as_tester(f"compute worker cancel {doomed}"))
            worker.wait_until_fails("pgrep -u tester -f ${orphans}", timeout=30)

    # Everything the first job leaves behind is gone before the next one runs.
    for engine, flag in [("DMTCP", ""), ("CRIU", "--criu")]:
        with subtest(f"a {engine} job runs in the slot of one that failed to save and ran out of memory"):
            submit = f"compute worker submit {flag} --memory 64M --interval 5 -- ${python} ${growing}"
            doomed, after = [f"{queue}/{as_tester(submit).strip()}" for _ in range(2)]
            job, task = doomed, f"{doomed}/compute/jobs/task"
            wait(f"test -L {task}/current")
            drain = worker.succeed("systemctl show -P MainPID compute-queue.service").strip()
            # The queue's user cannot read this file, so copying the job's
            # files fails, and with it the dump.
            worker.succeed(f"install -m 000 /dev/null {doomed}/work/blocker")
            wait(f"test -e {doomed}/fault")
            if engine == "CRIU":
                as_tester(f"compute worker pause {doomed.removeprefix(f'{queue}/')}")
                wait(f"grep -q 'cannot checkpoint for pause' {doomed}/log")
                wait(f"grep -q 'suspended in memory' {doomed}/log")
                count = f"wc -l < {doomed}/work/numbers"
                counted = worker.succeed("sleep 1", count)
                t.assertEqual(worker.succeed("sleep 2", count), counted)
                as_tester(f"compute worker resume {doomed.removeprefix(f'{queue}/')}")
                wait(f"grep -q 'compute: resumed' {doomed}/log")
            # Grow between two dumps, since a DMTCP job that is killed during
            # one goes on from its last checkpoint.
            failed = "could not save snapshot|checkpoint failed"
            seen = int(worker.succeed(f"grep -cE '{failed}' {doomed}/log"))
            wait(f"test $(grep -cE '{failed}' {doomed}/log) -gt {seen}")
            worker.succeed(f"test ! -e {after}/started", f"touch {doomed}/work/grow")
            wait(f"test -e {doomed}/result")
            t.assertEqual(
                worker.succeed(f"cat {doomed}/result"),
                "failed (out of memory at the 64 MiB limit)",
                worker.succeed(f"cat {doomed}/log"),
            )
            job, task = after, f"{after}/compute/jobs/task"
            wait(f"test -L {task}/current")
            t.assertEqual(worker.succeed("systemctl show -P MainPID compute-queue.service").strip(), drain)
            as_tester(f"compute worker pause {after.removeprefix(f'{queue}/')}")
            wait(f"grep -q 'paused after a checkpoint' {after}/log", timeout=90)
            saved = int(worker.succeed(f"wc -l < {after}/work/numbers"))
            as_tester(f"compute worker resume {after.removeprefix(f'{queue}/')}")
            wait(f"test $(wc -l < {after}/work/numbers) -ge {saved + 10}")
            worker.succeed(f"touch {after}/work/stop")
            wait(f"grep -qx completed {after}/result")
            counted = [int(n) for n in worker.succeed(f"cat {after}/work/numbers").split()]
            t.assertEqual(counted, list(range(len(counted))))
            only_keepers_hold_capabilities()
  '';
}
