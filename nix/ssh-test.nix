{
  pkgs,
  module,
  package,
}:
let
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
  demo = pkgs.writeShellScriptBin "compute-demo" ''echo "$1" > answer'';
  worker = {
    nix.extraOptions = "!include /etc/compute-test-signing.conf";
    imports = [ module ];
    services.openssh.enable = true;
    users.users.tester = {
      isNormalUser = true;
      openssh.authorizedKeys.keys = [ keys.snakeOilPublicKey ];
    };
    services.compute = {
      enable = true;
      queue.user = "tester";
    };
  };
in
pkgs.testers.runNixOSTest {
  name = "compute-ssh";
  nodes = {
    worker1 = pkgs.lib.recursiveUpdate worker {
      services.compute.scheduler.workers = [ "local" ];
      virtualisation.cores = 1;
    };
    worker2 = pkgs.lib.recursiveUpdate worker {
      services.compute.queue.parallelism = 2;
      services.compute.queue.automatic = {
        enable = true;
        busy = 100;
        cooldown = 1;
      };
      virtualisation.cores = 2;
    };
    client = {
      imports = [ module ];
      services.compute = {
        enable = true;
        queue.user = "alice";
        scheduler.workers = [
          "worker1"
          "worker2"
        ];
        wakeTargets.worker2 = {
          mac = "02:00:00:00:00:02";
          broadcast = "255.255.255.255";
        };
        signingKeyFile = "/run/compute-signing-key";
      };
      virtualisation.additionalPaths = [ demo ];
      users.users.alice.isNormalUser = true;
      environment.systemPackages = [
        package
        pkgs.rsync
      ];
      programs.ssh.extraConfig = ''
        Host worker1 worker2
          User tester
          StrictHostKeyChecking no
          UserKnownHostsFile /dev/null
          LogLevel ERROR
      '';
    };
  };

  testScript = ''
    import shlex

    queue = "/var/lib/compute-queue"
    hosts = "COMPUTE_HOSTS='worker1 worker2'"


    def alice(command):
        return client.succeed(f"su -l alice -c {shlex.quote(command)}")


    def job_id(named):
        return named.split(":", 1)[1]


    start_all()
    for worker in [worker1, worker2]:
        worker.wait_for_unit("sshd.service")
        worker.wait_for_unit("compute-queue.path")
    client.wait_for_unit("multi-user.target")
    client.succeed(
        "install -d -o alice -m 700 /home/alice/.ssh",
        "install -o alice -m 600 ${keys.snakeOilPrivateKey} /home/alice/.ssh/id_ecdsa",
    )

    with subtest("inputs and outputs travel over SSH"):
        alice("mkdir project && echo data > project/input")
        job = alice(
            "compute --host worker1 submit --input project --no-checkpoint"
            " -- sh -c 'tr a-z A-Z < input > output'"
        ).strip()
        worker1.wait_until_succeeds(f"grep -qx completed {queue}/{job}/result", timeout=60)
        t.assertIn(f"{job}  completed", alice(f"compute --host worker1 status {job}"))
        alice(f"compute --host worker1 fetch {job} results")
        t.assertEqual(alice("cat results/output"), "DATA\n")

    with subtest("transfer a client-only Nix closure"):
        worker1.fail("nix-store --query --hash ${demo}")
        client.succeed(
            "nix-store --generate-binary-cache-key vm-test /run/compute-signing-key /root/public",
            "systemctl restart nix-daemon.service",
            "nix --extra-experimental-features nix-command store sign --key-file /run/compute-signing-key ${demo}",
        )
        key = client.succeed("cat /root/public").strip()
        worker1.succeed(
            f"echo extra-trusted-public-keys = {key} > /etc/compute-test-signing.conf",
            "systemctl restart nix-daemon.service",
        )
        job = alice("compute --host worker1 submit --package ${demo} --no-checkpoint -- compute-demo 'a b'").strip()
        worker1.wait_until_succeeds(f"grep -qx completed {queue}/{job}/result", timeout=60)
        t.assertEqual("a b", worker1.succeed(f"cat {queue}/{job}/work/answer").strip())

    with subtest("submit to a remote scheduler for its local worker"):
        remote = alice("compute submit --scheduler worker1 --host local --no-checkpoint -- echo queued").strip()
        t.assertTrue(remote.startswith("worker1:q-"), remote)
        worker1.succeed("systemctl start compute-dispatch.service")
        worker1.wait_until_succeeds(f"grep -qx completed {queue}/{job_id(remote)}/result", timeout=30)
        t.assertEqual("queued", alice(f"compute logs {remote}").strip())

    with subtest("the client daemon signs a new shell profile for offline activation"):
        flake = """
        { outputs = {self}: {
            devShells.x86_64-linux.default = builtins.derivation {
                name = "compute-signed-shell";
                outputs = [ "out" ];
                system = "x86_64-linux";
                builder = builtins.appendContext "${pkgs.bash}/bin/bash" {
                  "${pkgs.bash}" = { path = true; };
                };
                PATH = builtins.appendContext "${pkgs.coreutils}/bin" {
                  "${pkgs.coreutils}" = { path = true; };
                };
                shellHook = "export FROM_CLIENT=activated";
            };
        }; }
        """
        alice(f"mkdir shell && echo {shlex.quote(flake)} > shell/flake.nix")
        job = alice("compute --host worker1 submit --devshell ./shell --no-checkpoint -- printenv FROM_CLIENT").strip()
        worker1.wait_until_succeeds(f"grep -qx completed {queue}/{job}/result", timeout=45)
        worker1.succeed(f"grep -qx activated {queue}/{job}/log")

    with subtest("requests filter workers before ranking"):
        nodes = alice(f"{hosts} compute nodes")
        t.assertIn("worker2 online 2", nodes)
        t.assertIn("x86_64 disabled", nodes)
        selected = alice(f"{hosts} compute submit --host auto --cpus 2 --memory 64M --no-checkpoint -- sleep 10").strip()
        t.assertTrue(selected.startswith("worker2:q-"), selected)
        limit = "/sys/fs/cgroup/batch.slice/compute-*.service/workload/memory.max"
        worker2.wait_until_succeeds(f"grep -qx 67108864 {limit}", timeout=15)
        worker2.wait_until_succeeds(f"grep -qx completed {queue}/{job_id(selected)}/result", timeout=30)

    with subtest("mode changes adjust the quota of a running job"):
        alice("compute --host worker2 mode quiet")
        worker2.wait_until_succeeds("grep -q 'cpu_pct=25 ' /run/compute-pressure/state")
        job = alice("compute --host worker2 submit --cpus 1 --no-checkpoint -- sleep 90").strip()
        quota = "/sys/fs/cgroup/batch.slice/compute-*.service/workload/cpu.max"
        worker2.wait_until_succeeds(f"grep -qx '25000 100000' {quota}", timeout=20)
        alice("compute --host worker2 mode unlimited")
        worker2.wait_until_succeeds(f"grep -qx 'max 100000' {quota}", timeout=20)
        alice("compute --host worker2 mode disabled")
        worker2.wait_until_succeeds(f"grep -q 'suspended in memory' {queue}/{job}/log", timeout=20)
        alice("compute --host worker2 pause")
        alice("compute --host worker2 mode default")
        worker2.wait_until_succeeds("test ! -e /run/compute-pressure/paused")
        t.assertIn("Queue paused", alice("compute --host worker2 status"))
        alice("compute --host worker2 resume")
        worker2.wait_until_succeeds(f"grep -q resumed {queue}/{job}/log", timeout=20)
        alice(f"compute cancel worker2:{job}")

    with subtest("independent workers own disjoint CPUs and cancellation"):
        cmd = "compute --host worker2 submit --cpus 1 --memory 32M --no-checkpoint -- sleep 90"
        a, b = alice(cmd).strip(), alice(cmd).strip()
        worker2.wait_until_succeeds(f"test -e {queue}/{a}/started && test -e {queue}/{b}/started", timeout=25)
        t.assertNotEqual(worker2.succeed(f"cat {queue}/{a}/cores"), worker2.succeed(f"cat {queue}/{b}/cores"))
        alice(f"compute cancel worker2:{a}")
        worker2.fail(f"test -e {queue}/{b}/result")
        alice(f"compute cancel worker2:{b}")

    with subtest("automatic selection skips busy and paused workers"):
        busy = alice("compute --host worker1 submit --no-checkpoint -- sleep 600").strip()
        worker1.wait_until_succeeds(f"test -e {queue}/{busy}/started", timeout=60)
        chosen = alice(f"{hosts} compute --host auto submit --no-checkpoint -- true").strip()
        t.assertTrue(chosen.startswith("worker2:q-"), chosen)
        worker2.wait_until_succeeds(
            f"grep -qx completed {queue}/{job_id(chosen)}/result", timeout=60
        )
        t.assertIn("completed", alice(f"compute status {chosen}"))
        alice("compute --host worker2 pause")
        chosen = alice(f"{hosts} compute --host auto submit --no-checkpoint -- true").strip()
        t.assertTrue(chosen.startswith("worker1:q-"), chosen)
        alice("compute --host worker2 resume")

    with subtest("a durable scheduler waits for an offline worker and collects once"):
        client.succeed("systemctl stop compute-dispatch.timer compute-dispatch.service")
        # Start the five manual dispatches with a fresh systemd start counter.
        client.succeed("systemctl reset-failed compute-dispatch.service")
        worker2.succeed("systemctl stop sshd.service")
        named = alice(
            "compute submit --scheduler local --host worker2 --wake --wait-for-host --input project "
            "--no-checkpoint -- sh -c 'echo once >> runs; cat input; sleep 3'"
        ).strip()
        held = job_id(named)
        tick = "systemctl start compute-dispatch.service"
        client.succeed(tick, f"test ! -e {queue}/{held}/assigned", f"test -e {queue}/{held}/wake")
        client.succeed("journalctl -u compute-dispatch.service | grep -F 'Sent Wake-on-LAN packet for worker2'")
        t.assertIn("waiting for worker2", alice(f"compute status {named}"))
        worker2.succeed("systemctl start sshd.service")
        client.succeed(tick, f"test -e {queue}/{held}/assigned")
        worker2.succeed("systemctl stop sshd.service")
        client.succeed(tick, f"test ! -e {queue}/{held}/result")
        worker1.fail(f"test -e {queue}/{held}/started")
        worker2.succeed("systemctl start sshd.service")
        worker2.wait_until_succeeds(f"test -e {queue}/{held}/result", timeout=30)
        client.succeed(tick, tick, f"grep -qx completed {queue}/{held}/result")
        t.assertEqual("data", alice(f"compute logs {named}").strip())
        alice(f"compute fetch {named} collected")
        t.assertEqual("once", alice("cat collected/runs").strip())
        worker2.succeed(f"test -e {queue}/{held}/collected")

    with subtest("unreachable workers are skipped and reported"):
        worker2.succeed("systemctl stop sshd.service")
        chosen = alice(f"{hosts} compute --host auto submit --no-checkpoint -- true").strip()
        t.assertTrue(chosen.startswith("worker1:q-"), chosen)
        overview = alice(f"{hosts} compute --host all status")
        t.assertIn(f"{busy}  running", overview)
        t.assertRegex(overview, r"worker2:\n  unavailable")
        t.assertIn("cancelled", alice(f"compute cancel worker1:{busy}"))
        worker1.wait_until_succeeds(
            f"grep -qx completed {queue}/{job_id(chosen)}/result", timeout=60
        )
  '';
}
