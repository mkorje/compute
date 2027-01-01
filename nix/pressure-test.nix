# What else runs on a worker while it has jobs: a desktop, system services and
# cgroups that appear only then.
{ pkgs, module }:
let
  python = pkgs.lib.getExe pkgs.python3;
  # Appends consecutive integers until its working directory holds a file
  # named stop.
  counting = pkgs.writeText "counting.py" ''
    import os, time
    i = 0
    while not os.path.exists("stop"):
        with open("numbers", "a") as output:
            print(i, file=output)
        i += 1
        time.sleep(0.1)
  '';
  # Six busy threads share the last two CPUs, so they wait for each other. The
  # jobs run on the first two, or saving them could take forever.
  crowd = pkgs.writeShellScript "crowd" ''
    for _ in 1 2 3 4 5 6; do
      ${pkgs.util-linux}/bin/taskset --cpu-list 2,3 ${pkgs.coreutils}/bin/yes > /dev/null &
    done
    wait
  '';
  # Keeps one CPU busy without waiting for it.
  spinner = pkgs.writeShellScript "spinner" ''
    exec ${pkgs.util-linux}/bin/taskset --cpu-list "$1" ${pkgs.coreutils}/bin/yes > /dev/null
  '';
  # Reads from the disk, which the service's bandwidth limit makes slow.
  reader = pkgs.writeShellScript "reader" ''
    while ${pkgs.coreutils}/bin/dd if=/dev/vda of=/dev/null iflag=direct bs=64k count=1024; do :; done
  '';
  # Holds more than its service's MemoryHigh and asks for new pages all the
  # time, so the kernel keeps it waiting.
  hoarder = pkgs.writeText "hoarder.py" ''
    import mmap
    held = bytearray(b"x") * (60 << 20)
    while True:
        with mmap.mmap(-1, 2 << 20) as more:
            more.write(b"x" * len(more))
  '';
in
pkgs.testers.runNixOSTest {
  name = "compute-pressure";
  nodes.worker = {
    imports = [ module ];
    virtualisation = {
      additionalPaths = [ counting ];
      memorySize = 2048;
      cores = 4;
    };
    users.users.tester.isNormalUser = true;
    services.compute.worker = {
      enable = true;
      createUser = false;
      user = "tester";
      maxJobs = 2;
      automatic = {
        enable = true;
        busy = 40;
        cooldown = 2;
      };
    };
  };

  testScript = ''
    queue = "/var/lib/compute-queue"
    state = "/run/compute-pressure/state"


    def as_tester(command):
        return worker.succeed(f"runuser -u tester -- compute worker {command}").strip()


    def wait(command, timeout=120):
        try:
            return worker.wait_until_succeeds(command, timeout=timeout)
        except Exception:
            print(worker.execute(
                f"cat {state}; grep . /sys/fs/cgroup/*/*.pressure; tail -n 20 {queue}/q-*/log;"
                " journalctl -o cat -u compute-pressure.service"
            )[1])
            raise


    def reading():
        fields = worker.succeed(f"cat {state}").split()
        return dict(field.split("=", 1) for field in fields)


    def wait_for(action, reason):
        # The monitor's log also has what lasted only for a moment.
        wait(f"grep -q 'action={action} .*reason={reason} ' {state}")


    def load(name, slice, command, *properties):
        options = " ".join(f"-p {option}" for option in properties)
        worker.succeed(f"systemd-run --unit={name} --slice={slice}.slice {options} -- {command}")


    def end(*names):
        for name in names:
            worker.succeed(f"systemctl stop {name}.service")


    def numbers(job):
        return [int(n) for n in worker.succeed(f"cat {job}/work/numbers").split()]


    def count(job, message):
        return int(worker.succeed(f"grep -c '{message}' {job}/log || true"))


    def go_on(*jobs):
        for job in jobs:
            seen = len(numbers(job))
            wait(f"test $(wc -l < {job}/work/numbers) -ge {seen + 10}")


    def stopped(paused, suspended):
        # Both have stopped once more than before, each in its own way.
        wait(f"test $(grep -c 'paused after a checkpoint' {saved}/log) -gt {paused}")
        wait(f"test $(grep -c 'suspended in memory' {plain}/log) -gt {suspended}")
        before = [numbers(job) for job in (saved, plain)]
        worker.sleep(2)
        t.assertEqual([numbers(job) for job in (saved, plain)], before)


    def stops():
        return count(saved, "paused after a checkpoint"), count(plain, "suspended in memory")


    start_all()
    worker.wait_for_unit("multi-user.target")
    worker.wait_for_unit("compute-pressure.service")
    # Booting is a load of its own.
    wait_for("run", "clear")

    with subtest("a job with checkpoints and one without run side by side"):
        saved, plain = (
            f"{queue}/" + as_tester(f"submit --cpus 1 --memory 64M {option} -- ${python} ${counting}")
            for option in ["", "--no-checkpoint"]
        )
        for job in (saved, plain):
            wait(f"test -s {job}/work/numbers")
        go_on(saved, plain)

    with subtest("compute's own load stops nothing"):
        load("own-load", "compute", "${crowd}")
        wait("awk -F'[= ]' '/^some/ { exit $3 < 50 }' /sys/fs/cgroup/compute.slice/own-load.service/cpu.pressure")
        go_on(saved, plain)
        t.assertEqual(stops(), (0, 0))
        t.assertLess(float(reading()["cpu_psi"]), 20)
        end("own-load")

    with subtest("a desktop and a system service count together"):
        wait_for("run", "clear")
        load("desktop", "user", "${spinner} 2")
        # A quarter of the machine is less than either limit.
        wait(f"awk '{{ for (i = 1; i <= NF; i++) if (sub(/^other_cpu_pct=/, \"\", $i)) exit $i + 0 < 20 }}' {state}")
        worker.sleep(3)
        t.assertEqual(reading()["action"], "run")
        load("service", "system", "${spinner} 3")
        wait_for("throttle", "foreground-load")
        t.assertGreaterEqual(float(reading()["other_cpu_pct"]), 40)
        # Both jobs go on with half of their CPU time.
        for group in worker.succeed("ls -d /sys/fs/cgroup/compute.slice/*/workload").split():
            wait(f"grep -qx '50000 100000' {group}/cpu.max")
        go_on(saved, plain)
        t.assertEqual(stops(), (0, 0))
        end("desktop", "service")
        wait_for("run", "clear")

    with subtest("a cgroup that appears while jobs run counts like any other"):
        worker.succeed("test ! -e /sys/fs/cgroup/surprise.slice")
        before = stops()
        load("surprise", "surprise", "${crowd}")
        wait_for("hold", "cpu-pressure")
        stopped(*before)
        end("surprise")
        worker.succeed("systemctl stop surprise.slice")
        worker.wait_until_fails("test -e /sys/fs/cgroup/surprise.slice", timeout=30)
        wait_for("run", "clear")
        go_on(saved, plain)

    with subtest("jobs wait until CPU, I/O and memory pressure have all gone"):
        before = stops()
        load("busy", "user", "${crowd}")
        load("disk", "system", "${reader}", "'IOReadBandwidthMax=/dev/vda 1M'")
        wait_for("hold", "cpu-pressure")
        load("memory", "surprise", "${python} ${hoarder}", "MemoryHigh=30M", "MemorySwapMax=0")
        limits = {"cpu_psi": 40, "io_psi": 15, "memory_psi": 5}
        for _ in range(120):
            now = reading()
            if all(now[key] != "-" and float(now[key]) >= least for key, least in limits.items()):
                break
            worker.sleep(1)
        else:
            raise Exception(f"not all pressure rose together: {now}")
        t.assertEqual((now["action"], now["reason"]), ("hold", "cpu-pressure"))
        stopped(*before)
        t.assertEqual(count(plain, "chosen to free memory"), 0)
        end("busy")
        wait_for("hold", "io-pressure")
        stopped(*before)
        end("disk")
        # Memory alone stops only what frees some. The job with a checkpoint
        # has done so already, and the other has to stop growing.
        wait_for("hold", "memory-pressure")
        wait(f"grep -q 'chosen to free memory' {plain}/log")
        kept = len(numbers(saved))
        worker.sleep(2)
        t.assertEqual(len(numbers(saved)), kept)
        end("memory")
        wait_for("run", "clear")
        go_on(saved, plain)

    with subtest("both jobs complete without a lost or repeated step"):
        for job in (saved, plain):
            worker.succeed(f"touch {job}/work/stop")
            wait(f"grep -qx completed {job}/result")
            t.assertEqual(numbers(job), list(range(len(numbers(job)))))

    with subtest("a monitor that fails again and again comes back"):
        # It cannot replace a directory with its state. By default systemd
        # gives up on the sixth start within ten seconds.
        worker.wait_until_succeeds(f"rm -f {state} && mkdir {state}", timeout=30)
        wait("test $(systemctl show -P NRestarts compute-pressure.service) -ge 8")
        worker.succeed(f"rmdir {state}")
        wait_for("run", "clear")
  '';
}
