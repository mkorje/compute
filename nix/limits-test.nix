{ pkgs, module }:
let
  inherit (pkgs) lib;
  # Counts until its working tree holds a file named finish.
  counter = pkgs.writeText "counter.py" ''
    import os
    import time

    step = 0
    while not os.path.exists("finish"):
        step += 1
        print(step, flush=True)
        time.sleep(0.2)
  '';
  count = "${lib.getExe pkgs.python3} ${counter}";
in
pkgs.testers.runNixOSTest {
  name = "compute-limits";
  nodes.machine = {
    imports = [ module ];
    time.timeZone = "Europe/Berlin";
    virtualisation = {
      additionalPaths = [ counter ];
      cores = 4;
      memorySize = 2048;
    };
    services.compute.worker = {
      enable = true;
      automatic = {
        enable = true;
        hours = [
          "Mon-Fri 22:00-07:00"
          "Sat,Sun 00:00-24:00"
        ];
        minBatteryPercent = 40;
        # Only the limits under test should pause jobs.
        cpu = null;
        io = null;
        memory = null;
        busy = 100;
        cooldown = 1;
      };
    };
    # The guest has no battery, so the test writes what the kernel would say.
    systemd.services.compute-pressure.environment.COMPUTE_POWER_SUPPLY = "/run/power-supply";
  };

  testScript = ''
    queue = "/var/lib/compute-queue"


    def compute(args):
        return machine.succeed(f"runuser -u compute-worker -- compute worker {args}").strip()


    def monitored(text, timeout=90):
        machine.wait_until_succeeds(
            f"grep -q '{text}' /run/compute-pressure/state", timeout=timeout
        )


    def said(job, text):
        machine.wait_until_succeeds(f"grep -qF '{text}' {queue}/{job}/log", timeout=60)


    def steps(job):
        # A job that has not started has no log.
        lines = machine.succeed(f"cat {queue}/{job}/log 2>/dev/null || true").splitlines()
        return max([int(line) for line in lines if line.isdigit()], default=0)


    def counts_on(job):
        # The whole line, since other lines of the log hold numbers too.
        target = steps(job) + 5
        machine.wait_until_succeeds(f"grep -qx {target} {queue}/{job}/log", timeout=60)


    def runtime(job):
        return int(machine.succeed(f"cat {queue}/{job}/runtime_ms"))


    def hours(windows):
        machine.succeed(f"sed -i 's/^hours=.*/hours={windows}/' /etc/compute/capacity")


    def epoch(time):
        return int(machine.succeed(f"date -d '{time}' +%s"))


    def closed():
        fields = dict(field.split("=", 1) for field in compute("load").split())
        return [
            [int(time) for time in stretch.split("-")]
            for stretch in fields["closed"].split(",")
        ]


    def supply(name, **attributes):
        directory = f"/run/power-supply/{name}"
        machine.succeed(
            f"mkdir -p {directory}",
            *(f"echo '{value}' > {directory}/{key}" for key, value in attributes.items()),
        )


    machine.wait_for_unit("multi-user.target")
    machine.wait_for_unit("compute-pressure.service")

    with subtest("no job starts before the worker's hours"):
        # A Wednesday, by the worker's own time zone. The clock moves only
        # before there are jobs, since the monitor's last report looks old
        # after a jump, and that pauses them too.
        machine.succeed("date -s '2026-12-30 21:59'", "rm -f /run/compute-pressure/state")
        monitored("action=hold mode=background reason=outside-hours ")
        t.assertEqual([0, epoch("2026-12-30 22:00")], closed()[0])
        saved = compute("submit --cpus 1 --memory 256M --interval 3600 -- ${count}")
        t.assertIn("paused (monitor: outside hours)", compute(f"status {saved}"))
        machine.sleep(5)
        machine.fail(f"test -e {queue}/{saved}/started")

    with subtest("jobs start once its hours begin"):
        monitored("action=run ")
        t.assertEqual("22:00", machine.succeed("date +%H:%M").strip())
        counts_on(saved)
        t.assertEqual([epoch("2026-12-31 07:00"), epoch("2026-12-31 22:00")], closed()[0])
        held = compute("submit --cpus 1 --memory 256M --no-checkpoint -- ${count}")
        counts_on(held)

    with subtest("its hours end with a checkpoint, or a job suspended in memory"):
        end = machine.succeed("date -d '2 minutes' +%H:%M").strip()
        hours(f"Mon-Fri 22:00-{end}")
        counts_on(held)
        machine.fail(f"grep -q -e paused -e suspended {queue}/{saved}/log {queue}/{held}/log")
        monitored("reason=outside-hours ", 150)
        t.assertEqual(end, machine.succeed("date +%H:%M").strip())
        said(saved, "paused after a checkpoint")
        said(held, "suspended in memory")
        t.assertEqual([0, epoch("2026-12-31 22:00")], closed()[0])
        before = steps(held)
        ran = runtime(held)
        machine.sleep(30)
        t.assertEqual(before, steps(held))

    with subtest("unlimited mode overrides the hours"):
        compute("mode unlimited")
        monitored("action=run mode=unlimited ")
        counts_on(held)
        # A time limit counts none of the wait.
        t.assertLess(runtime(held) - ran, 25000)
        counts_on(saved)
        t.assertNotIn("closed=", compute("load"))
        compute("mode default")
        monitored("reason=outside-hours ")

    with subtest("jobs go on when its hours come around again"):
        hours("Mon-Fri 22:00-07:00;Sat,Sun 00:00-24:00")
        monitored("action=run ")
        counts_on(held)
        counts_on(saved)
        for job in [held, saved]:
            machine.succeed(f"touch {queue}/{job}/work/finish")
            machine.wait_until_succeeds(f"grep -qx completed {queue}/{job}/result", timeout=60)

    with subtest("a low battery holds jobs until mains power is back"):
        compute("mode unlimited")
        # A mouse has a battery too, which never counts.
        supply("mouse", type="Battery", scope="Device", status="Discharging", capacity=5)
        supply("AC", type="Mains", online=1)
        supply("BAT0", type="Battery", status="Charging", capacity=30)
        monitored("action=run .* power=mains")
        saved = compute("submit --cpus 1 --memory 256M --interval 3600 -- ${count}")
        held = compute("submit --cpus 1 --memory 256M --no-checkpoint -- ${count}")
        counts_on(saved)
        counts_on(held)
        # Unplugged with charge to spare.
        supply("BAT0", capacity=41)
        supply("AC", online=0)
        supply("BAT0", status="Discharging")
        monitored("action=run .* power=battery battery_pct=41.0")
        counts_on(held)
        supply("BAT0", capacity=39)
        monitored("action=hold mode=unlimited reason=battery-low ")
        said(saved, "paused after a checkpoint")
        said(held, "suspended in memory")
        t.assertIn("paused (monitor: battery low)", compute("status"))
        before = steps(held)
        ran = runtime(held)
        # A battery can seem to recover without load.
        supply("BAT0", capacity=45)
        monitored("battery_pct=45.0")
        machine.sleep(20)
        t.assertEqual(before, steps(held))
        supply("AC", online=1)
        monitored("action=run .* power=mains")
        counts_on(held)
        t.assertLess(runtime(held) - ran, 17000)
        counts_on(saved)
        for job in [held, saved]:
            machine.succeed(f"touch {queue}/{job}/work/finish")
            machine.wait_until_succeeds(f"grep -qx completed {queue}/{job}/result", timeout=60)
  '';
}
