{
  pkgs,
  module,
  package,
}:
let
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
  worker = {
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
    worker1 = worker;
    worker2 = worker;
    client = {
      users.users.alice.isNormalUser = true;
      environment.systemPackages = [ package ];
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
