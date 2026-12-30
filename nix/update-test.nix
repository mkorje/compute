{ pkgs, module }:
let
  inherit (pkgs) lib;
  # Writes each step to a file until its working tree holds one named finish.
  counter = pkgs.writeText "counter.py" ''
    import os
    import time

    step = 0
    while not os.path.exists("finish"):
        step += 1
        with open("steps", "a") as steps:
            print(step, file=steps)
        time.sleep(0.2)
  '';
  count = "${lib.getExe pkgs.python3} ${counter}";
in
pkgs.testers.runNixOSTest {
  name = "compute-update";
  nodes.machine = {
    imports = [ module ];
    virtualisation = {
      additionalPaths = [ counter ];
      cores = 3;
      memorySize = 2048;
    };
    services.journald.settings.Journal.Storage = "persistent";
    services.compute.worker = {
      enable = true;
      rebootForUpdates = {
        enable = true;
        deadline = "10m";
      };
    };
    system.autoUpgrade.enable = true;
    systemd.services.nixos-upgrade.script = lib.mkForce ''
      while test -e /run/upgrading; do sleep 1; done
      status=$(cat /run/status || echo 0)
      # Only one that fails early leaves the profile alone.
      system=/nix/var/nix/profiles/system
      test "$status" = 1 || ln -sfn "$(readlink "$system")" "$system"
      exit "$status"
    '';
    # Only the test upgrades the guest.
    systemd.timers.nixos-upgrade.enable = false;
  };

  testScript = ''
    queue = "/var/lib/compute-queue"
    profiles = "/nix/var/nix/profiles"


    def compute(args):
        return machine.succeed(f"runuser -u compute-worker -- compute worker {args}").strip()


    def boot():
        return machine.succeed("cat /proc/sys/kernel/random/boot_id").strip()


    def submit(options, command="${count}"):
        return compute(f"submit --memory 256M {options} -- {command}")


    def started(job):
        machine.wait_until_succeeds(f"test -e {queue}/{job}/started", timeout=60)


    def steps(job):
        lines = machine.succeed(f"cat {queue}/{job}/work/steps 2>/dev/null || true")
        return [int(line) for line in lines.splitlines()]


    def counts_on(job):
        target = len(steps(job)) + 5
        machine.wait_until_succeeds(f"grep -qx {target} {queue}/{job}/work/steps", timeout=90)


    def result(job, text):
        machine.wait_until_succeeds(f"grep -qx '{text}' {queue}/{job}/result", timeout=90)


    def finish(job):
        machine.succeed(f"touch {queue}/{job}/work/finish")
        result(job, "completed")


    def upgrade():
        machine.succeed("systemctl start nixos-upgrade.service")


    def journal(text):
        machine.wait_until_succeeds(
            f"journalctl -b -u compute-reboot.service | grep -qF '{text}'", timeout=60
        )


    def rebooted(before):
        # The test's shell ends with the shutdown and starts again after it.
        machine.connected = False
        machine.connect()
        machine.wait_for_unit("multi-user.target")
        t.assertNotEqual(before, boot())


    machine.start(allow_reboot=True)
    machine.wait_for_unit("multi-user.target")

    with subtest("an upgrade that keeps the kernel needs no reboot"):
        before = boot()
        machine.succeed(
            f"cp -a /run/current-system/. {profiles}/same",
            f"ln -sfn {profiles}/same {profiles}/system",
        )
        upgrade()
        journal("The installed system needs no reboot")
        machine.fail(f"test -e {queue}/rebooting")
        machine.wait_until_succeeds(
            "test $(systemctl is-active compute-reboot.service) = inactive", timeout=30
        )
        # From here on the installed system has another kernel.
        machine.succeed(
            f"cp -a {profiles}/same {profiles}/next",
            f"ln -sfn /run/next-kernel {profiles}/next/kernel",
            f"ln -sfn {profiles}/next {profiles}/system",
        )

    with subtest("a program that blocks shutdowns keeps the worker up and at work"):
        machine.succeed(
            "systemd-run --unit=blocker systemd-inhibit --what=shutdown --mode=block ${lib.getExe' pkgs.coreutils "sleep"} infinity"
        )
        machine.wait_until_succeeds("systemd-inhibit --list | grep -q shutdown", timeout=30)
        # Nor does the worker reboot into the middle of an upgrade.
        machine.succeed(
            "touch /run/upgrading",
            "systemctl start --no-block nixos-upgrade.service",
            "systemctl start --no-block compute-reboot.service",
        )
        journal("Waiting for an upgrade to finish")
        machine.fail(f"test -e {queue}/rebooting")
        machine.succeed("rm /run/upgrading")
        journal("Ready to reboot")
        machine.wait_until_succeeds("systemctl is-failed compute-reboot.service", timeout=30)
        machine.fail(f"test -e {queue}/rebooting")
        t.assertEqual(before, boot())
        machine.succeed("systemctl stop blocker.service")

    with subtest("an upgrade that failed starts a reboot only if it installed the system"):
        machine.succeed("echo 1 > /run/status")
        machine.fail("systemctl start nixos-upgrade.service")
        journal("The last upgrade failed")
        machine.succeed("echo 4 > /run/status")
        plain = submit("--cpus 1 --no-checkpoint")
        started(plain)
        machine.fail("systemctl start nixos-upgrade.service")
        machine.wait_until_succeeds(f"test -e {queue}/rebooting", timeout=30)
        machine.succeed("rm /run/status")

    with subtest("a worker resumed by someone does not reboot"):
        t.assertIn("does not reboot", compute("resume"))
        journal("Someone resumed this worker")
        machine.wait_until_succeeds(
            "test $(systemctl is-active compute-reboot.service) = inactive", timeout=30
        )
        t.assertEqual(before, boot())
        t.assertNotIn("draining", compute("status"))

    with subtest("a reboot waits for a job that it would lose, and the others go on after it"):
        saved = submit("--cpus 1 --interval 3600")
        # This one needs every core, so it starts last.
        later = submit("--cpus 3 --no-checkpoint", "touch ran")
        counts_on(saved)
        upgrade()
        machine.wait_until_succeeds(f"test -e {queue}/rebooting", timeout=30)
        t.assertIn("Queue draining (for a reboot)", compute("status"))
        machine.succeed(f"grep -q 'would not survive the reboot' {queue}/{plain}/log")
        # It asks the other job for its first checkpoint, and then stops waiting for it.
        machine.wait_until_succeeds(
            f"grep -q 'manual checkpoint complete' {queue}/{saved}/log", timeout=60
        )
        # A core is free, but this one would only be lost.
        waits = submit("--cpus 1 --no-checkpoint", "touch ran")
        counts_on(saved)
        machine.succeed(f"test ! -e {queue}/{waits}/started")
        t.assertEqual(before, boot())
        finish(plain)
        rebooted(before)
        machine.succeed("journalctl -b -1 -u compute-reboot.service | grep -qF 'Ready to reboot'")
        machine.fail("journalctl -b -1 -u compute-reboot.service | grep -qF 'is lost'")
        counts_on(saved)
        result(waits, "completed")
        machine.succeed(f"grep -qx 1 {queue}/{saved}/restores", f"test ! -e {queue}/{later}/started")
        finish(saved)
        numbers = steps(saved)
        t.assertEqual(list(range(1, len(numbers) + 1)), numbers)
        result(later, "completed")

    with subtest("a deadline ends a job that cannot be saved, and a manual pause outlasts the boot"):
        before = boot()
        plain = submit("--cpus 1 --no-checkpoint")
        started(plain)
        # This one goes on by itself, so nobody has to wait for it.
        again = submit("--cpus 1 --rerun")
        counts_on(again)
        compute("pause")
        override = "/run/systemd/system/compute-reboot.service.d/deadline.conf"
        condition = machine.succeed(
            "systemctl cat compute-reboot.service | grep ^ExecCondition="
        ).strip()
        text = f"[Service]\nExecCondition=\n{condition.replace('10m', '10s')}\n"
        machine.succeed(
            f"mkdir -p $(dirname {override})",
            f"cat > {override} <<'END'\n{text}END",
            f"grep -q -- '--deadline 10s' {override}",
            "systemctl daemon-reload",
        )
        upgrade()
        rebooted(before)
        machine.succeed(
            f"journalctl -b -1 -u compute-reboot.service | grep -qF '{plain} is lost'"
        )
        machine.fail(f"journalctl -b -1 -u compute-reboot.service | grep -qF {again}")
        t.assertIn("Queue paused (manual)", compute("status"))
        machine.sleep(5)
        machine.fail(f"test -e {queue}/{plain}/result")
        # Another upgrade meanwhile leaves the reason alone.
        machine.succeed(f"ln -sfn {profiles}/same {profiles}/system")
        upgrade()
        journal("The installed system needs no reboot")
        machine.wait_until_succeeds(
            "test $(systemctl is-active compute-reboot.service) = inactive", timeout=30
        )
        compute("resume")
        result(plain, "interrupted (the worker rebooted for an update)")
        machine.wait_until_succeeds(f"grep -q '^1 0 ' {queue}/{again}/rerun", timeout=60)
        finish(again)
  '';
}
