{
  pkgs,
  module,
  package,
}:
let
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
  demo = pkgs.writeShellScriptBin "compute-demo" ''echo "$1" > answer'';
  # A worker gate that refuses only the scheduler's request to remove a copy.
  refuseClean = pkgs.writeShellScript "refuse-clean" ''
    case "$SSH_ORIGINAL_COMMAND" in
      *" clean "*) exit 1 ;;
    esac
    exec ${package}/bin/compute ssh-gate worker
  '';
  # A worker gate that injects the fault named in /tmp/compute-fault once.
  faulty = pkgs.writeShellScript "faulty" ''
    fault=/tmp/compute-fault
    case "$(cat $fault 2>/dev/null):$SSH_ORIGINAL_COMMAND" in
      refuse-delivery:*" queue-deliver "*)
        exit 1 ;;
      refuse-checksums:*" --sender -ltprc"*)
        exit 1 ;;
      lose-withdrawal:*" queue-withdraw "*)
        : > $fault
        ${package}/bin/compute ssh-gate worker > /dev/null
        exit 1 ;;
      lose-poll:*" queue-poll "*)
        : > $fault
        ${package}/bin/compute ssh-gate worker > /dev/null
        exit 1 ;;
    esac
    exec ${package}/bin/compute ssh-gate worker
  '';
  python = pkgs.lib.getExe pkgs.python3;
  # A single process that DMTCP can checkpoint. It records each fresh start.
  beats = pkgs.writeText "beats.py" ''
    import os, time
    with open("ran", "a") as output:
        print("ran", file=output)
    while not os.path.exists("finish"):
        with open("beats", "a") as output:
            print("beat", file=output)
        time.sleep(0.2)
  '';
  # Holds as many MiB as its input says, a little more at a time but not
  # while a file named wait is there, and ends once one named finish is. It
  # records each fresh start.
  grow = pkgs.writeText "grow.py" ''
    import os, time
    with open("ran", "a") as output:
        print("ran", file=output)
    held = []
    while os.path.exists("wait"):
        time.sleep(0.1)
    while len(held) * 16 < int(open("size").read()):
        held.append(bytearray(b"x") * (16 << 20))
        time.sleep(0.2)
    open("grown", "w").close()
    while not os.path.exists("finish"):
        time.sleep(0.2)
  '';
  # A user who submits through worker1.
  submitter = {
    users.users.alice.isNormalUser = true;
    programs.ssh.knownHosts.worker1.publicKey = keys.snakeOilEd25519PublicKey;
    programs.ssh.extraConfig = ''
      Host worker1
        User compute-scheduler
        StrictHostKeyChecking yes
    '';
  };
  worker = {
    nix.extraOptions = "!include /etc/compute-test-signing.conf";
    imports = [ module ];
    services.openssh = {
      enable = true;
      hostKeys = [
        {
          path = "/run/host-key";
          type = "ed25519";
        }
      ];
    };
    system.activationScripts.testKey.text = ''
      install -m600 ${keys.snakeOilEd25519PrivateKey} /run/host-key
    '';
    services.compute.worker = {
      enable = true;
      automatic = {
        enable = true;
        busy = 100;
        cooldown = 1;
      };
      authorizedKeys = [ keys.snakeOilEd25519PublicKey ];
    };
  };
in
pkgs.testers.runNixOSTest {
  name = "compute-ssh";
  nodes = {
    worker1 = pkgs.lib.recursiveUpdate worker {
      services.compute.scheduler = {
        enable = true;
        authorizedKeys = [ keys.snakeOilPublicKey ];
        eventKeys = [ keys.snakeOilEd25519PublicKey ];
        identityFile = "/run/dispatch-key";
        workers = {
          worker1 = {
            local = true;
            publicKey = keys.snakeOilEd25519PublicKey;
          };
          worker2 = {
            publicKey = keys.snakeOilEd25519PublicKey;
            wake = {
              mac = "02:00:00:00:00:02";
              broadcast = "255.255.255.255";
            };
          };
        };
      };
      systemd.tmpfiles.rules = [
        "C /run/dispatch-key 0644 root - - ${keys.snakeOilEd25519PrivateKey}"
      ];
      systemd.services.compute-dispatch.startLimitIntervalSec = 0;
      # Test VMs panic on any out-of-memory kill, even one inside a job's limit.
      boot.kernel.sysctl."vm.panic_on_oom" = 0;
      virtualisation.cores = 1;
      virtualisation.additionalPaths = [ beats ];
      # A filesystem of its own lets the scheduler run out of space.
      virtualisation.emptyDiskImages = [ 512 ];
      virtualisation.fileSystems."/var/lib/compute-scheduler" = {
        device = "/dev/vdb";
        fsType = "ext4";
        autoFormat = true;
      };
    };
    worker2 = pkgs.lib.recursiveUpdate worker {
      imports = [
        module
        submitter
      ];
      services.compute.worker.maxJobs = 2;
      services.compute.worker.returnToSleep.enable = true;
      # A processor that draws 20 W, since the guest's has no counter.
      systemd.services.compute-pressure.environment.COMPUTE_POWERCAP = "/run/powercap";
      systemd.services.energy-counter = {
        wantedBy = [ "multi-user.target" ];
        script = ''
          mkdir -p /run/powercap/intel-rapl:0
          cd /run/powercap/intel-rapl:0
          echo package-0 > name
          for second in $(seq 100000); do
            echo $((second * 20000000)) > next
            mv next energy_uj
            sleep 1
          done
        '';
      };
      # Further jobs need room beside the guest's own activity.
      virtualisation.cores = 4;
      virtualisation.memorySize = 2048;
      virtualisation.additionalPaths = [
        refuseClean
        faulty
        beats
        grow
      ];
    };
    client = {
      imports = [ submitter ];
      nix.settings.secret-key-files = [ "/run/compute-signing-key" ];
      virtualisation.additionalPaths = [ demo ];
      environment.systemPackages = [
        package
        pkgs.rsync
        pkgs.tmux
      ];
      environment.variables.COMPUTE_SCHEDULER = "worker1";
    };
  };

  testScript = ''
    import json
    import shlex

    queue = "/var/lib/compute-queue"
    central = "/var/lib/compute-scheduler"
    tick = "systemctl start compute-dispatch.service"
    # Stopping worker2's slots leaves delivered jobs waiting there.
    paths = "compute-queue.path compute-slot-2.path"
    drains = f"{paths} compute-queue.service compute-slot-2.service"


    def alice(command):
        return client.succeed(f"su -l alice -c {shlex.quote(command)}")


    def nodes():
        # Columns are padded to line up, so collapse the padding.
        lines = alice("compute nodes").splitlines()
        return "\n".join(" ".join(line.split()) for line in lines)


    start_all()
    for worker in [worker1, worker2]:
        worker.wait_for_unit("sshd.service")
        worker.wait_for_unit("compute-queue.path")
    # A worker starts no more drains than it has cores.
    worker1.wait_for_unit("multi-user.target")
    worker1.succeed(
        "systemctl show -P ConditionTimestampMonotonic compute-slot-2.path | grep -vx 0",
        "test $(systemctl show -P ConditionResult compute-slot-2.path) = no",
    )
    worker2.wait_for_unit("compute-slot-2.path")
    client.wait_for_unit("multi-user.target")
    for host in [client, worker2]:
        host.succeed(
            "install -d -o alice -m 700 /home/alice/.ssh",
            "install -o alice -m 600 ${keys.snakeOilPrivateKey} /home/alice/.ssh/id_ecdsa",
        )

    with subtest("scheduler and worker have separate credentials and state"):
        worker1.wait_for_unit("compute-dispatch-keygen.service")
        key_owner = "stat -c '%U %a' /run/dispatch-key"
        t.assertEqual("compute-scheduler 400", worker1.succeed(key_owner).strip())
        worker1.fail("runuser -u compute-worker -- cat /run/dispatch-key")
        worker1.fail(f"runuser -u compute-worker -- ls {central}")
        worker1.fail(f"runuser -u compute-scheduler -- ls {queue}")
        # Even a key that opens the account does not run this command, so look
        # for a login that failed.
        login = "su -l alice -c 'ssh -o BatchMode=yes compute-worker@worker1 true' 2>&1"
        t.assertIn("Permission denied", client.fail(login))
        # A key the account itself could add to its home never opens it.
        home = "/var/lib/compute-worker/.ssh"
        worker1.succeed(
            f"install -d -o compute-worker -m 700 {home}",
            f"echo '${keys.snakeOilPublicKey}' > {home}/authorized_keys",
            f"chown compute-worker {home}/authorized_keys",
        )
        t.assertIn("Permission denied", client.fail(login))

    with subtest("inputs and outputs travel over SSH"):
        alice("mkdir project && echo data > project/input")
        job = alice(
            "compute submit --host worker1 --input project --no-checkpoint"
            " -- sh -c 'tr a-z A-Z < input > output'"
        ).strip()
        worker1.wait_until_succeeds(f"grep -qx completed {queue}/{job}/result", timeout=60)
        t.assertIn(f"{job}  completed", alice(f"compute status {job}"))
        alice(f"compute wait {job}")
        alice(f"compute fetch {job} results")
        t.assertEqual(alice("cat results/output"), "DATA\n")
        alice(f"compute fetch --clean {job} cleaned")
        t.assertEqual(alice("cat cleaned/output"), "DATA\n")
        worker1.succeed(f"test ! -e {central}/{job}", f"test ! -e {queue}/{job}")
        client.fail(f"su -l alice -c 'compute status {job}'")

    with subtest("named dependencies gate a distributed array and join"):
        first = alice(
            "compute submit --name generate --host worker1 --no-checkpoint"
            " -- sh -c 'while ! test -e release; do sleep 1; done'"
        ).strip()
        members = alice(
            "compute submit --name samples --array 3-5 --after generate --input project"
            " --no-checkpoint -- sh -c 'echo $COMPUTE_ARRAY_INDEX > index; cat input'"
        ).splitlines()
        t.assertEqual(len(members), 3)
        last = alice("compute submit --after-all samples --no-checkpoint -- true").strip()
        worker1.wait_until_succeeds(f"test -e {queue}/{first}/started", timeout=60)
        worker1.succeed(tick)
        for element in members + [last]:
            worker1.succeed(f"test ! -e {central}/{element}/assigned")
        t.assertEqual(json.loads(alice(f"compute inspect --json {last}"))["dependencies"], members)
        worker1.succeed(f"touch {queue}/{first}/work/release")
        alice(f"timeout 150 compute wait {last}")
        for index, element in enumerate(members, 3):
            alice(f"compute fetch {element} sample{index}")
            t.assertEqual(alice(f"cat sample{index}/index").strip(), str(index))
            t.assertIn("data", alice(f"compute logs {element}"))

    with subtest("a sweep runs its command once for each combination"):
        jobs = alice(
            "compute sweep --param n=1,2 --param 'word=a b,c' --input project --no-checkpoint"
            " -- sh -c 'cat input; echo \"$@\"' sh {n} {word}"
        ).splitlines()
        alice(f"timeout 150 compute wait {' '.join(jobs)}")
        swept = [json.loads(alice(f"compute inspect --json {job}"))["description"] for job in jobs]
        t.assertEqual(swept, ["n=1 word=a b", "n=1 word=c", "n=2 word=a b", "n=2 word=c"])
        for job, words in zip(jobs, ["1 a b", "1 c", "2 a b", "2 c"], strict=True):
            t.assertEqual(alice(f"compute logs {job}"), f"data\n{words}\n")
            alice(f"compute clean {job}")

    with subtest("a client hears of finished jobs, also of those it missed"):
        # Notes each event, and keeps the last record.
        handler = 'read -r json; echo "$json" > record; echo "$COMPUTE_EVENT $COMPUTE_EVENT_NOTIFY $COMPUTE_EVENT_TITLE" >> heard'
        listen = shlex.join([
            "systemd-run", "--unit=listen", "--collect", "--uid=alice",
            "--working-directory=/home/alice", "--setenv=HOME=/home/alice",
            "--setenv=PATH=/run/current-system/sw/bin", "--setenv=COMPUTE_SCHEDULER=worker1",
            "compute", "events", "--exec", "sh", "-c", handler,
        ])
        client.succeed(listen)
        client.wait_until_succeeds("test -s /home/alice/.local/state/compute/events/worker1", timeout=30)
        told = alice("compute submit --notify --name told --no-checkpoint -- sh -c 'exit 3'").strip()
        client.wait_until_succeeds("test -s /home/alice/heard", timeout=60)
        t.assertEqual("finished 1 told failed\n", alice("cat heard"))
        record = json.loads(alice("cat record"))
        t.assertEqual((told, "failed", 3), tuple(record["job"][key] for key in ["id", "state", "exit_code"]))
        client.succeed("systemctl stop listen.service")
        sweep = alice(
            "compute submit --notify --name sweep --array 1-2 --no-checkpoint -- true"
        ).split()
        alice(f"compute wait {' '.join(sweep)}")
        # Events outlive their jobs.
        alice(f"compute clean {told}")
        t.assertIn("told failed (failed (exit status: 3), on worker", alice("compute events"))
        t.assertEqual("finished 1 told failed\n", alice("cat heard"))
        client.succeed(listen)
        client.wait_until_succeeds("grep -q ^array /home/alice/heard", timeout=30)
        t.assertEqual(
            ["array-finished 1 sweep completed", "finished 0 sweep[1] completed", "finished 0 sweep[2] completed"],
            sorted(alice("tail -n +2 heard").splitlines()),
        )
        client.succeed("systemctl stop listen.service")
        # On the scheduler, a command would be a way around the key's limits.
        t.assertIn("runs on a client", client.fail(
            "su -l alice -c 'ssh -T worker1 compute scheduler events --exec touch /tmp/ran' 2>&1"
        ))

    with subtest("statistics still count a job that was cleaned"):
        rows = alice("compute stats --by name --since 1h --json").splitlines()
        by_name = {row["name"]: row for row in map(json.loads, rows)}
        outcomes = ["jobs", "completed", "failed"]
        t.assertEqual([1, 0, 1], [by_name["told"][key] for key in outcomes])
        t.assertEqual([2, 2, 0], [by_name["sweep"][key] for key in outcomes])
        t.assertRegex(alice("compute stats"), r"(?m)^worker[12] +\d+ ")

    with subtest("the energy that a job used is measured where the worker can"):
        spin = "sh -c 'timeout 5 sh -c \"while :; do :; done\"; true'"
        options = "--name burn --cpus 1 --no-checkpoint"
        burn = alice(f"compute submit --host worker2 {options} -- {spin}").strip()
        other = alice(f"compute submit --host worker1 {options} -- true").strip()
        alice(f"compute wait {burn} {other}")
        joules = json.loads(alice(f"compute inspect --json {burn}"))["cpu_energy_j"]
        assert 10 <= joules <= 200, joules
        t.assertIsNone(json.loads(alice(f"compute inspect --json {other}"))["cpu_energy_j"])
        rows = alice("compute stats --by name --since 1h --json").splitlines()
        total = next(row for row in map(json.loads, rows) if row["name"] == "burn")
        t.assertEqual([2, 1, joules], [total[key] for key in ["jobs", "measured", "energy_j"]])

    with subtest("a client follows how many jobs there are"):
        t.assertEqual("no jobs\n", alice("compute counts"))
        client.succeed(shlex.join([
            "systemd-run", "--unit=counts", "--collect", "--uid=alice",
            "--working-directory=/home/alice", "--setenv=HOME=/home/alice",
            "--setenv=PATH=/run/current-system/sw/bin", "--setenv=COMPUTE_SCHEDULER=worker1",
            "sh", "-c", "exec compute counts --follow > counted",
        ]))
        counted = alice(
            "compute submit --host worker1 --no-checkpoint"
            " -- sh -c 'while ! test -e finish; do sleep 1; done'"
        ).strip()
        client.wait_until_succeeds("grep -qx '1 running' /home/alice/counted", timeout=60)
        t.assertEqual(
            {"text": "1 running", "running": 1, "queued": 0, "paused": 0, "stalled": 0},
            json.loads(alice("compute counts --json")),
        )
        worker1.succeed(f"touch {queue}/{counted}/work/finish")
        client.wait_until_succeeds("tail -n 1 /home/alice/counted | grep -qx 'no jobs'", timeout=60)
        client.succeed("systemctl stop counts.service")
        # The scheduler's end of the connection goes too.
        worker1.wait_until_fails("pgrep -f '[s]cheduler counts --follow'", timeout=30)

    with subtest("the scheduler can release its input copy once a job starts"):
        held = "sh -c 'cp input copied; while ! test -e finish; do sleep 1; done'"
        job = alice(
            "compute submit --host worker1 --input project --release-input"
            f" --no-checkpoint -- {held}"
        ).strip()
        worker1.wait_until_succeeds(f"test -e {central}/{job}/input_released", timeout=60)
        worker1.succeed(f"test ! -e {central}/{job}/work", f"test -e {queue}/{job}/started")
        worker1.succeed(f"touch {queue}/{job}/work/finish")
        alice(f"compute wait {job}")
        alice(f"compute fetch {job} released")
        t.assertEqual(alice("cat released/copied"), "data\n")
        worker1.succeed(f"test ! -e {central}/{job}/submitted")
        # Their worker still has the inputs, for a retry and for a fork that
        # runs elsewhere.
        retried = alice(f"compute retry {job}").strip()
        worker1.wait_until_succeeds(f"test -e {central}/{retried}/input_released", timeout=60)
        worker1.succeed(f"touch {queue}/{retried}/work/finish")
        forked = alice(f"compute submit --host worker2 --input-from {job} --no-checkpoint -- cat input").strip()
        alice(f"compute wait {retried} {forked}")
        alice(f"compute fetch {retried} retried")
        t.assertEqual(alice("cat retried/copied"), "data\n")
        t.assertEqual(alice(f"compute logs {forked}").strip(), "data")
        worker1.succeed(f"rm -r {queue}/.input-{job}")
        uploads = f"find {central} -maxdepth 1 -name '.upload-*' | wc -l"
        before = worker1.succeed(uploads)
        for again in [f"retry {job}", f"submit --input-from {job} -- true"]:
            t.assertIn("--release-input", client.fail(f"su -l alice -c 'compute {again}' 2>&1"))
        t.assertEqual(worker1.succeed(uploads), before)
        alice(f"compute clean {job}")
        alice(f"compute clean {retried}")
        alice(f"compute clean {forked}")
        t.assertIn("needs --input", client.fail("su -l alice -c 'compute submit --release-input -- true' 2>&1"))

    with subtest("forks start from another job's original inputs"):
        source = alice(
            "compute submit --host worker1 --input project --no-checkpoint"
            " -- sh -c 'echo changed > input'"
        ).strip()
        early = alice(f"compute submit --host worker2 --input-from {source} --no-checkpoint -- cat input").strip()
        alice(f"compute wait {source}")
        late = alice(f"compute submit --input-from {source} --no-checkpoint -- cat input").strip()
        t.assertEqual(len({source, early, late}), 3)
        alice(f"compute wait {early} {late}")
        for fork in [early, late]:
            t.assertEqual(alice(f"compute logs {fork}").strip(), "data")
        alice(f"compute fetch {source} changed")
        t.assertEqual(alice("cat changed/input"), "changed\n")
        for job in [source, early, late]:
            alice(f"compute clean {job}")

    with subtest("top shows jobs and workers as they are and controls them"):
        watched = alice(
            "compute submit --host worker2 --name watched --no-checkpoint"
            " -- sh -c 'echo hello; while ! test -e finish; do sleep 1; done'"
        ).strip()
        worker2.wait_until_succeeds(f"test -e {queue}/{watched}/started", timeout=60)
        alice("tmux new-session -d -s top -x 120 -y 30 'compute top'")

        def shows(pattern):
            command = f"tmux capture-pane -p -t top | grep -E {shlex.quote(pattern)}"
            client.wait_until_succeeds(f"su -l alice -c {shlex.quote(command)}", timeout=60)

        shows("^worker1 .* of .*iB .*online")
        shows("^running +watched +worker2 ")
        alice("tmux send-keys -t top Enter")
        shows("^hello$")
        alice("tmux send-keys -t top q")
        shows("^running +watched +worker2 ")
        alice("tmux send-keys -t top p")
        shows("^paused +watched .*manual")
        worker2.succeed(f"test -e {queue}/{watched}/paused")
        alice("tmux send-keys -t top r")
        shows("^running +watched ")
        worker2.succeed(f"touch {queue}/{watched}/work/finish")
        shows("^completed +watched ")
        alice("tmux send-keys -t top q")
        client.wait_until_fails("su -l alice -c 'tmux has-session -t top'", timeout=30)
        # Nothing goes on asking the workers.
        for machine in [worker1, worker2]:
            machine.wait_until_fails("pgrep -f '[w]orker feed|[s]cheduler feed'", timeout=30)
        alice(f"compute wait {watched}")
        alice(f"compute clean {watched}")

    with subtest("jobs that share inputs transfer them to a worker once"):
        members = alice(
            "compute submit --array 1-3 --host worker2 --input project --no-checkpoint -- cat input"
        ).splitlines()
        alice(f"timeout 150 compute wait {' '.join(members)}")
        origin = members[0]
        dispatched = worker1.succeed("journalctl -u compute-dispatch.service -o cat")
        t.assertEqual(dispatched.count(f"reuses the inputs of {origin} already on worker2"), 2)
        kept = f"{queue}/.input-{origin}/tree/input"
        # A fork shares the origin of the job it copies. Changing the kept
        # copy shows that the worker used it instead of receiving another.
        worker2.succeed(f"echo kept > {kept}")
        fork = alice(f"compute submit --host worker2 --input-from {members[1]} --no-checkpoint -- cat input").strip()
        alice(f"compute wait {fork}")
        t.assertEqual(alice(f"compute logs {fork}").strip(), "kept")
        # Without a kept copy, the scheduler sends the inputs again.
        worker2.succeed(f"rm -r {queue}/.input-{origin}")
        again = alice(f"compute submit --host worker2 --input-from {fork} --no-checkpoint -- cat input").strip()
        alice(f"compute wait {again}")
        t.assertEqual(alice(f"compute logs {again}").strip(), "data")
        t.assertEqual(worker2.succeed(f"cat {kept}"), "data\n")
        for job in members + [fork, again]:
            alice(f"compute clean {job}")

    with subtest("a job that runs where it was submitted receives only what differs"):
        def local(command):
            return worker2.succeed(f"su -l alice -c {shlex.quote(f'COMPUTE_SCHEDULER=worker1 {command}')}").strip()

        received = "cat /sys/class/net/eth1/statistics/rx_bytes"
        local("mkdir -p big/sub && head -c 16M /dev/urandom > big/sub/data && echo data > big/input")
        local("sh -c 'echo cat input > big/run && chmod 750 big/run && ln -s input big/link'")
        digest = local("sha256sum big/sub/data").split()[0]
        # Only a job that may run here is worth a copy. Hold both jobs on the
        # scheduler meanwhile, since a pause would reach the worker too.
        worker1.succeed(f"touch {central}/paused")
        away = local("compute submit --host worker1 --input big --no-checkpoint -- true")
        worker2.fail(f"ls -d {queue}/.offer-*")
        # The job changes one input, but not its size or time.
        steps = "./run; cat link; sha256sum sub/data; touch -r input /tmp/time; echo fake > input; touch -r /tmp/time input"
        here = local(f"compute submit --host worker2 --input big --no-checkpoint -- sh -c '{steps}'")
        offer = worker2.succeed(f"ls -d {queue}/.offer-*").strip()
        t.assertEqual(worker2.succeed(f"stat -c '%U %a' {offer}/run").strip(), "compute-worker 750")
        worker2.fail(f"su -l alice -c 'ls {offer}'")
        # The scheduler's copy decides, even if a file looks unchanged.
        worker2.succeed(
            f"touch -r {offer}/input /tmp/time",
            f"echo fake > {offer}/input",
            f"touch -r /tmp/time {offer}/input",
        )
        before = [int(host.succeed(received)) for host in [worker1, worker2]]
        worker1.succeed(f"rm {central}/paused", tick)
        alice(f"timeout 150 compute wait {here}")
        # Nor do the inputs that the job left alone travel back.
        for host, count in zip([worker1, worker2], before):
            t.assertLess(int(host.succeed(received)) - count, 4 << 20)
        worker1.succeed(
            f"cd {central}/{here} && test submitted/sub/data -ef work/sub/data",
            f"grep -qx data {central}/{here}/submitted/input",
            f"grep -qx fake {central}/{here}/work/input",
        )
        # A fetch on that host takes the files from its worker, but the
        # scheduler's copy decides again.
        copy = f"{queue}/{here}/work"
        worker2.succeed(
            f"touch -r {copy}/input /tmp/time",
            f"echo evil > {copy}/input",
            f"touch -r /tmp/time {copy}/input",
        )
        before = int(worker2.succeed(received))
        t.assertEqual(local(f"compute fetch {here} back && sha256sum back/sub/data").split()[0], digest)
        t.assertLess(int(worker2.succeed(received)) - before, 4 << 20)
        t.assertEqual(local("cat back/input back/link").split(), ["fake", "fake"])
        t.assertEqual(local("stat -c '%U %a %h' back/run back/sub/data").splitlines()[0], "alice 750 1")
        t.assertEqual(local("ls -A back").split(), ["input", "link", "run", "sub"])
        worker2.succeed(f"test ! -e {queue}/{here}/grant")
        # Files that the worker no longer has come from the scheduler, as
        # does everything for a client elsewhere.
        worker2.succeed(f"rm {copy}/sub/data")
        t.assertEqual(local(f"compute fetch {here} again && sha256sum again/sub/data").split()[0], digest)
        t.assertEqual(alice(f"compute fetch {here} far && sha256sum far/sub/data").split()[0], digest)
        # Without the worker's copy, only the inputs that the client lacks
        # or has changed cross the network.
        worker2.succeed(f"rm -r {copy}")
        local("sh -c 'echo edited > big/run'")
        before = int(worker2.succeed(received))
        t.assertEqual(local(f"compute fetch --input big {here} spared && sha256sum spared/sub/data").split()[0], digest)
        t.assertLess(int(worker2.succeed(received)) - before, 4 << 20)
        t.assertEqual(local("cat spared/input spared/run big/run").splitlines(), ["fake", "cat input", "edited"])
        local("test ! spared/sub/data -ef big/sub/data")
        t.assertEqual(alice(f"compute logs {here}").split(), ["data", "data", digest, "sub/data"])
        worker1.succeed(
            f"journalctl -u compute-dispatch.service -o cat | grep -F '{here} was submitted on worker2'"
        )
        # The copy that later jobs reuse replaces it.
        worker2.fail(f"ls -d {queue}/.offer-*")
        t.assertEqual(worker2.succeed(f"cat {queue}/.input-{here}/tree/input"), "data\n")
        alice(f"timeout 150 compute wait {away}")
        for job in [away, here]:
            alice(f"compute clean {job}")

    with subtest("a directory that is submitted again sends only what changed"):
        alice("mkdir -p again/sub && head -c 16M /dev/urandom > again/sub/data && echo data > again/input")

        def resubmit(options=""):
            return alice(f"compute submit --host worker2 {options} --input again --no-checkpoint -- cat input").strip()

        def traffic(machine, kind):
            return int(machine.succeed(f"cat /sys/class/net/eth1/statistics/{kind}_bytes"))

        # The scheduler's copies stay where they are until their jobs are placed.
        worker1.succeed(f"touch {central}/paused")
        first = resubmit()
        before = traffic(client, "tx")
        alice("sh -c 'echo edited > again/input && echo new > again/more'")
        second = resubmit()
        # A file has its own time and mode, whatever the earlier copy has.
        alice("sh -c 'rm again/more && chmod 600 again/sub/data && touch -d @1000000000 again/sub/data'")
        third = resubmit("--release-input")
        t.assertLess(traffic(client, "tx") - before, 4 << 20)
        tree = {job: f"{central}/{job}/work" for job in [first, second, third]}
        worker1.succeed(
            f"test {tree[first]}/sub/data -ef {tree[second]}/sub/data",
            f"cmp {tree[first]}/sub/data {tree[third]}/sub/data",
            f"test ! -e {tree[third]}/more",
        )
        worker1.fail(f"ls -d {central}/.offer-*")
        described = worker1.succeed(f"stat -c '%a %Y' {tree[third]}/sub/data {tree[second]}/sub/data").splitlines()
        t.assertEqual(described[0], "600 1000000000")
        t.assertTrue(described[1].startswith("644 ") and described[1] != "644 1000000000", described)
        worker1.succeed(f"rm {central}/paused", tick)
        alice(f"timeout 150 compute wait {first} {second} {third}")
        # The worker still keeps the second job's inputs. The scheduler has
        # dropped those of the third.
        before = traffic(worker2, "rx")
        fourth = resubmit()
        alice(f"timeout 150 compute wait {fourth}")
        t.assertLess(traffic(worker2, "rx") - before, 4 << 20)
        worker2.fail(f"ls -d {queue}/.offer-*")
        worker1.succeed(
            f"journalctl -u compute-dispatch.service -o cat | grep -F '{fourth} resembles the inputs of {second}'"
        )
        for job, output in [(first, "data"), (second, "edited"), (third, "edited"), (fourth, "edited")]:
            t.assertEqual(alice(f"compute logs {job}").strip(), output)
            alice(f"compute clean {job}")

    with subtest("a running job's working tree can be fetched from a snapshot"):
        steps = "echo half > partial; while ! test -e finish; do sleep 1; done; echo whole > partial"
        job = alice(f"compute submit --host worker2 --input project --no-checkpoint -- sh -c '{steps}'").strip()
        worker2.wait_until_succeeds(f"grep -qx half {queue}/{job}/work/partial", timeout=60)
        alice(f"compute fetch --snapshot {job} early")
        t.assertEqual(alice("cat early/partial"), "half\n")
        worker1.succeed(f"grep -qx half {central}/{job}/snapshot/partial")
        worker1.succeed(f"cd {central}/{job} && test work/input -ef snapshot/input")
        worker2.succeed(f"test ! -e {queue}/.snapshot-{job}")
        worker2.succeed(f"touch {queue}/{job}/work/finish")
        # The worker's measurements reach the scheduler with the result.
        record = json.loads(alice(f"compute wait --json {job}"))
        t.assertGreater(record["peak_held_bytes"], 0)
        worker1.succeed(f"test ! -e {central}/{job}/snapshot")
        alice(f"compute fetch --snapshot {job} late")
        t.assertEqual(alice("cat late/partial"), "whole\n")
        alice(f"compute clean {job}")

    with subtest("a copied snapshot freezes the job, so its files agree"):
        # Each pass writes its number to f0 to f49 in turn.
        steps = (
            "i=0; while ! test -e finish; do i=$((i+1)); n=0;"
            " while [ $n -lt 50 ]; do echo $i > f$n; n=$((n+1)); done; done"
        )
        job = alice(f"compute submit --host worker2 --no-checkpoint -- sh -c '{steps}'").strip()
        worker2.wait_until_succeeds(f"test -s {queue}/{job}/work/f49", timeout=60)
        alice(f"compute fetch --snapshot {job} still")
        values = alice('cd still && for n in $(seq 0 49); do echo "$(cat f$n)"; done').split("\n")[:50]
        # The file being written when the job froze may be empty.
        t.assertLessEqual(values.count(""), 1)
        numbers = [int(value) for value in values if value]
        t.assertEqual(numbers, sorted(numbers, reverse=True))
        t.assertLessEqual(numbers[0] - numbers[-1], 1)
        worker2.wait_until_succeeds(f"test ! -e {queue}/{job}/frozen", timeout=10)
        worker2.succeed(f"touch {queue}/{job}/work/finish")
        alice(f"compute wait {job}")
        alice(f"compute clean {job}")

    with subtest("an out-of-memory kill is named and the next job still starts"):
        # tail buffers the newline-free stream until the limit kills it.
        hungry = alice(
            "compute submit --host worker1 --memory 64M --no-checkpoint"
            " -- sh -c 'head -c 512M /dev/zero | tail'"
        ).strip()
        after = alice("compute submit --host worker1 --no-checkpoint -- true").strip()
        # One connection waits for both and returns the failure's status.
        waited = alice(f"compute wait {after} {hungry}; echo $?").splitlines()
        t.assertEqual(sorted(waited[:2]), sorted([
            f"{after} completed",
            f"{hungry} failed (out of memory at the 64 MiB limit)",
        ]))
        t.assertEqual(waited[2:], ["137"])
        t.assertIn("failed (out of memory at the 64 MiB limit)", alice(f"compute status {hungry}"))
        t.assertIn("compute: killed: out of memory at the 64 MiB limit", alice(f"compute logs {hungry}"))
        record = alice(f"compute wait --json {hungry}; true")
        t.assertIn('"state":"failed"', record)
        t.assertIn('"exit_code":137,"signal":9,"oom":{"scope":"limit","limit_bytes":67108864},"started":true', record)
        t.assertIn('"host":"worker1"', record)

    with subtest("transfer a client-only Nix closure"):
        worker1.fail("nix-store --query --hash ${demo}")
        client.succeed(
            "nix-store --generate-binary-cache-key vm-test /run/compute-signing-key /root/public",
            "systemctl restart nix-daemon.service",
            "nix --extra-experimental-features nix-command store sign --key-file /run/compute-signing-key ${demo}",
        )
        key = client.succeed("cat /root/public").strip()
        for machine in [worker1, worker2]:
            machine.succeed(
                f"echo extra-trusted-public-keys = {key} > /etc/compute-test-signing.conf",
                "systemctl restart nix-daemon.service",
            )
        # Only what the store lacks needs space there.
        known = worker1.succeed("readlink -f /run/current-system").strip()
        asked = f"printf '5 ${demo}\\n70 {known}\\n\\n' | ssh -T worker1 compute scheduler-space store closure"
        room = alice(asked).split()
        t.assertEqual("5", room[1])
        t.assertGreater(int(room[0]), 0)
        client.fail("su -l alice -c 'echo 5 --version | ssh -T worker1 compute scheduler-space store closure'")
        job = alice("compute submit --host worker2 --package ${demo} --no-checkpoint -- compute-demo 'a b'").strip()
        worker2.wait_until_succeeds(f"grep -qx completed {queue}/{job}/result", timeout=60)
        t.assertEqual("a b", worker2.succeed(f"cat {queue}/{job}/work/answer").strip())

    with subtest("live logs and controls are routed by receipt and retry is scheduled"):
        remote = alice(
            "compute submit --host worker2 --no-checkpoint"
            " -- sh -c 'echo 1 of 2 > \"$COMPUTE_PROGRESS\"; echo live; sleep 150'"
        ).strip()
        t.assertTrue(remote.startswith("q-"), remote)
        worker2.wait_until_succeeds(f"grep -qx live {queue}/{remote}/log", timeout=45)
        t.assertIn("live", alice(f"compute logs {remote}"))
        live = alice(f"compute inspect --json {remote}")
        t.assertIn('"state":"running"', live)
        t.assertIn('"host":"worker2","progress":"1 of 2"', live)
        # Dispatch polls the worker's state, which carries the job's progress.
        client.wait_until_succeeds(
            f"su -l alice -c 'compute status' | grep -F '{remote}  assigned to worker2 (running: 1 of 2)'",
            timeout=30,
        )
        refused = alice(f"compute checkpoint {remote} 2>&1; test $? -ne 0")
        t.assertIn("expected a running checkpointable job", refused)
        alice(f"compute pause {remote}")
        worker2.wait_until_succeeds(f"test -e {queue}/{remote}/paused")
        alice(f"compute resume {remote}")
        alice(f"compute cancel {remote}")
        worker1.wait_until_succeeds(f"test -e {central}/{remote}/result", timeout=40)
        new = alice(f"compute retry {remote}").strip()
        t.assertNotEqual(remote, new)
        worker1.succeed(f"grep -qx 'worker2 0' {central}/{new}/target")
        alice(f"compute cancel {new}")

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
        job = alice("compute submit --host worker1 --devshell ./shell --no-checkpoint -- printenv FROM_CLIENT").strip()
        worker1.wait_until_succeeds(f"grep -qx completed {queue}/{job}/result", timeout=45)
        worker1.succeed(f"grep -qx activated {queue}/{job}/log")

    with subtest("requests filter workers before ranking"):
        listed = nodes()
        t.assertIn("worker2 online 4", listed)
        t.assertIn("x86_64 disabled", listed)
        records = [json.loads(line) for line in alice("compute nodes --json").splitlines()]
        record = next(r for r in records if r["host"] == "worker2")
        t.assertEqual(record["state"], "online")
        t.assertEqual(record["running"], 0)
        t.assertEqual((record["cpus"], record["free_cpus"]), (4, 4))
        t.assertGreater(record["free_memory_bytes"], 0)
        selected = alice("compute submit --cpus 2 --memory 64M --no-checkpoint -- sleep 10").strip()
        t.assertTrue(selected.startswith("q-"), selected)
        limit = "/sys/fs/cgroup/compute.slice/compute-*.service/workload/memory.max"
        worker2.wait_until_succeeds(f"grep -qx 67108864 {limit}", timeout=15)
        worker2.wait_until_succeeds(f"grep -qx completed {queue}/{selected}/result", timeout=30)
        # The scheduler holds a job no worker can run and says why.
        huge = alice("compute submit --cpus 64 --memory 64M --no-checkpoint -- true").strip()
        # A start request joins a pass that may have begun before the submission.
        worker1.wait_until_succeeds(f"test -s {central}/{huge}/waiting", timeout=30)
        status = alice(f"compute status {huge}")
        t.assertIn("waiting for auto: no worker can run it", status)
        t.assertIn("worker2: only 4 CPUs", status)
        record = json.loads(alice(f"compute inspect --json {huge}"))
        t.assertIn({"host": "worker2", "reason": "only 4 CPUs", "lasting": True}, record["waiting"])
        # A dispatch pass may hold the job's lock for a moment.
        cancel = shlex.quote(f"compute cancel {huge}")
        client.wait_until_succeeds(f"su -l alice -c {cancel}", timeout=30)

    with subtest("mode changes adjust the quota of a running job"):
        alice("compute mode quiet")
        worker2.wait_until_succeeds("grep -q 'cpu_pct=25 ' /run/compute-pressure/state")
        job = alice("compute submit --host worker2 --cpus 1 --no-checkpoint -- sleep 90").strip()
        quota = "/sys/fs/cgroup/compute.slice/compute-*.service/workload/cpu.max"
        worker2.wait_until_succeeds(f"grep -qx '25000 100000' {quota}", timeout=20)
        alice("compute mode unlimited")
        worker2.wait_until_succeeds(f"grep -qx 'max 100000' {quota}", timeout=20)
        alice("compute mode disabled")
        worker2.wait_until_succeeds(f"grep -q 'suspended in memory' {queue}/{job}/log", timeout=20)
        alice("compute pause")
        alice("compute mode default")
        worker2.wait_until_succeeds(
            "grep -qE '^action=(run|throttle) mode=background ' /run/compute-pressure/state"
        )
        t.assertIn("Queue paused", alice("compute status"))
        # The job would go on within a second of that.
        worker2.succeed("sleep 3", f"tail -n 1 {queue}/{job}/log | grep 'suspended in memory'")
        alice("compute resume")
        worker2.wait_until_succeeds(f"grep -q resumed {queue}/{job}/log", timeout=20)
        alice(f"compute cancel {job}")

    with subtest("independent workers own disjoint CPUs and cancellation"):
        cmd = "compute submit --host worker2 --cpus 1 --memory 32M --no-checkpoint -- sleep 90"
        a, b = alice(cmd).strip(), alice(cmd).strip()
        worker2.wait_until_succeeds(f"test -e {queue}/{a}/started && test -e {queue}/{b}/started", timeout=25)
        t.assertNotEqual(worker2.succeed(f"cat {queue}/{a}/cores"), worker2.succeed(f"cat {queue}/{b}/cores"))
        alice(f"compute cancel {a}")
        worker2.fail(f"test -e {queue}/{b}/result")
        alice(f"compute cancel {b}")

    with subtest("a drained worker finishes started jobs and hands back queued ones"):
        alice("compute pause --host worker1")
        worker1.succeed(f"test -e {queue}/paused", f"test ! -e {central}/paused")
        t.assertIn("worker1 paused (manual)", nodes())
        hold = "sh -c 'while ! test -e finish; do sleep 1; done'"
        worker2.succeed(f"systemctl stop {drains}")
        first = alice(f"compute submit --cpus 1 --memory 32M --no-checkpoint -- {hold}").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/pending/{first}", timeout=45)
        moved = alice("compute submit --cpus 1 --memory 32M --no-checkpoint -- echo moved").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/pending/{moved}", timeout=45)
        # One slot starts the first job, and the second waits behind it.
        worker2.succeed("systemctl start compute-queue.path")
        worker2.wait_until_succeeds(f"test -e {queue}/{first}/started", timeout=45)
        worker2.succeed(f"test ! -e {queue}/{moved}/started")
        alice("compute resume --host worker1")
        alice("compute drain worker2")
        worker1.wait_until_succeeds(f"grep -q ^worker1 {central}/{moved}/assigned", timeout=45)
        worker1.succeed(f"journalctl -u compute-dispatch.service | grep -F '{moved}: returned by worker2'")
        worker2.succeed(f"test ! -e {queue}/{moved}")
        alice(f"compute wait {moved}")
        t.assertEqual("moved", alice(f"compute logs {moved}").strip())
        t.assertIn("worker2 draining", nodes())
        alice("compute mode --host worker2 quiet")
        worker2.succeed(f"grep -qx quiet {queue}/mode")
        worker1.succeed(f"test ! -e {queue}/mode")
        alice("compute mode --host worker2 default")
        worker2.succeed(f"touch {queue}/{first}/work/finish")
        alice(f"compute wait {first}")
        # Once its jobs have gone, the drain becomes a manual pause.
        t.assertIn("worker2 paused (manual)", nodes())
        worker2.succeed(f"test -e {queue}/paused", f"test ! -e {queue}/draining")
        alice("compute resume --host worker2")
        t.assertIn("worker2 online", nodes())
        worker2.succeed(f"systemctl start {paths}")

    with subtest("a copy left behind by a handback is replaced when the job returns"):
        # As if the scheduler stopped after clearing the assignment.
        keys = "/etc/ssh/authorized_keys.d/compute-worker"
        worker2.succeed(
            f"cp -L {keys} /root/keys && rm {keys}",
            f"sed 's|command=\"[^\"]*\"|command=\"${refuseClean}\"|' /root/keys > {keys}",
        )
        alice("compute pause --host worker1")
        worker2.succeed(f"systemctl stop {drains}")
        back = alice("compute submit --cpus 1 --memory 32M --no-checkpoint -- echo back").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/pending/{back}", timeout=45)
        alice("compute drain worker2")
        worker1.wait_until_succeeds(f"test ! -e {central}/{back}/assigned", timeout=45)
        worker2.succeed(f"grep -qx withdrawn {queue}/{back}/result", f"test -e {queue}/{back}/collected")
        t.assertIn("waiting for auto", alice(f"compute status {back}"))
        worker2.succeed(f"cp /root/keys {keys}", f"systemctl start {paths}")
        alice("compute resume --host worker2")
        worker1.wait_until_succeeds(f"grep -q ^worker2 {central}/{back}/assigned", timeout=45)
        alice(f"compute wait {back}")
        t.assertEqual("back", alice(f"compute logs {back}").strip())
        alice("compute resume --host worker1")

    with subtest("a job one worker cannot start runs on another"):
        alice("compute pause --host worker1")
        worker2.succeed(f"systemctl stop {drains}")
        stuck = alice("compute submit --cpus 1 --memory 32M --no-checkpoint -- echo ran").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/pending/{stuck}", timeout=45)
        # A directory where the log belongs stops worker2 starting the job.
        worker2.succeed(f"mkdir {queue}/{stuck}/log")
        alice("compute resume --host worker1")
        worker2.succeed(f"systemctl start {paths}")
        worker1.wait_until_succeeds(f"grep -q ^worker1 {central}/{stuck}/assigned", timeout=90)
        worker1.succeed("journalctl -u compute-dispatch.service | grep -F 'worker2 could not start it'")
        alice(f"compute wait {stuck}")
        record = alice(f"compute inspect --json {stuck}")
        t.assertIn('"state":"completed"', record)
        t.assertIn('"start_error":"Is a directory (os error 21)","host":"worker1"', record)

    with subtest("a job left waiting on one worker moves to another that can start it"):
        alice("compute pause --host worker1")
        worker2.succeed(f"systemctl stop {drains}")
        late = alice("compute submit --cpus 1 --memory 32M --no-checkpoint -- echo late").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/pending/{late}", timeout=45)
        alice("compute resume --host worker1")
        worker1.wait_until_succeeds(f"grep -qx queued {central}/{late}/progress", timeout=30)
        worker1.succeed(f"test -e {central}/{late}/assigned")
        # As if it had waited unstarted for several minutes.
        worker1.succeed(f"touch -d '-5 min' {central}/{late}/assigned")
        worker1.wait_until_succeeds(f"grep -q ^worker1 {central}/{late}/assigned", timeout=45)
        worker1.succeed(
            "journalctl -u compute-dispatch.service"
            f" | grep -F '{late}: still waiting on worker2 while worker1 can start it'"
        )
        # The scheduler removed the copy that never started.
        worker2.succeed(f"test ! -e {queue}/{late}")
        alice(f"compute wait {late}")
        t.assertEqual("late", alice(f"compute logs {late}").strip())
        worker2.succeed(f"systemctl start {paths}")

    with subtest("a job that has waited long keeps its worker from later jobs"):
        hold = "sh -c 'while ! test -e finish; do sleep 1; done'"
        small = alice(f"compute submit --host worker2 --cpus 1 --memory 32M --time-limit 1h --no-checkpoint -- {hold}").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/{small}/started", timeout=45)
        big = alice("compute submit --host worker2 --cpus 4 --memory 32M --no-checkpoint -- echo big").strip()
        worker1.wait_until_succeeds(f"test -e {central}/{big}/held_since", timeout=30)
        # As if it had waited for several minutes.
        worker1.succeed(f"touch -d '-10 min' {central}/{big}/held_since")
        later = alice("compute submit --host worker2 --cpus 1 --memory 32M --no-checkpoint -- echo later").strip()
        worker1.succeed(tick, tick, f"test ! -e {central}/{later}/assigned")
        t.assertIn(f"worker2: kept free for {big}", alice(f"compute status {later}"))
        t.assertIn("held for this job", alice(f"compute status {big}"))
        # A job that ends before the running one must can start meanwhile.
        brief = alice("compute submit --host worker2 --cpus 1 --memory 32M --time-limit 5m --no-checkpoint -- echo brief").strip()
        alice(f"timeout 150 compute wait {brief}")
        worker1.succeed(f"test ! -e {central}/{big}/assigned", f"test ! -e {central}/{later}/assigned")
        worker2.succeed(f"touch {queue}/{small}/work/finish")
        alice(f"compute wait {big} {later}")
        worker2.succeed(f"test {queue}/{later}/started -nt {queue}/{big}/started")
        worker1.succeed(f"test ! -e {central}/{big}/held_since")

    with subtest("the scheduler spreads jobs, or packs them if asked to"):
        # CPU or I/O pressure on a worker would send the jobs to the other one.
        alice("compute mode unlimited")
        for worker in [worker1, worker2]:
            worker.wait_until_succeeds(
                "grep -q 'action=run mode=unlimited' /run/compute-pressure/state", timeout=30
            )
        environment = "systemctl show -P Environment compute-dispatch.service"
        t.assertIn("COMPUTE_PLACEMENT=spread", worker1.succeed(environment))
        first = alice(f"compute submit --host worker2 --cpus 1 --memory 32M --no-checkpoint -- {hold}").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/{first}/started", timeout=45)
        spread = alice("compute submit --cpus 1 --memory 32M --no-checkpoint -- true").strip()
        worker1.wait_until_succeeds(f"grep -qx completed {queue}/{spread}/result", timeout=60)
        unit = "/run/systemd/system/compute-dispatch.service.d"
        worker1.succeed(
            f"mkdir -p {unit}",
            f"printf '[Service]\\nEnvironment=COMPUTE_PLACEMENT=pack\\n' > {unit}/pack.conf",
            "systemctl daemon-reload",
        )
        packed = alice("compute submit --cpus 1 --memory 32M --no-checkpoint -- true").strip()
        worker2.wait_until_succeeds(f"grep -qx completed {queue}/{packed}/result", timeout=60)
        worker2.succeed(f"touch {queue}/{first}/work/finish")
        alice(f"compute wait {first} {spread} {packed}")
        worker1.succeed(f"rm -r {unit}", "systemctl daemon-reload")
        alice("compute mode default")
        for worker in [worker1, worker2]:
            worker.wait_until_succeeds(
                "grep -q mode=background /run/compute-pressure/state", timeout=30
            )

    with subtest("jobs without requests share a worker once one like them has run"):
        alice(
            "mkdir small large && echo 16 | tee small/size && echo 640 > large/size"
            " && cp -r small brief && touch brief/finish"
        )

        def inspect(job):
            return json.loads(alice(f"compute inspect --json {job}"))

        def free_mib():
            records = map(json.loads, alice("compute nodes --json").splitlines())
            return next(r["free_memory_bytes"] for r in records if r["host"] == "worker2") >> 20

        def tree(name, mib, *files):
            alice(f"cp -r small {name} && echo {mib} > {name}/size")
            for file in files:
                alice(f"touch {name}/{file}")

        def finish(job):
            worker2.succeed(f"touch {queue}/{job}/work/finish")

        def sized(tree, options, args=""):
            return alice(
                f"compute submit --host worker2 --input {tree} {options} -- ${python} ${grow} {args}"
            ).split()

        first = sized("brief", "--no-checkpoint")[0]
        alice(f"compute wait {first}")
        t.assertIsNone(inspect(first)["expected_bytes"])
        pair = sized("small", "--no-checkpoint --array 1-2")
        for job in pair:
            worker2.wait_until_succeeds(f"test -e {queue}/{job}/work/grown", timeout=60)
        for job in pair:
            record = inspect(job)
            t.assertEqual((record["state"], record["expected_cpus"]), ("running", 1))
            t.assertGreater(record["expected_bytes"], 128 << 20)
            t.assertLess(record["expected_bytes"], 256 << 20)
            t.assertGreater(record["expected_disk_bytes"], 0)
            worker2.succeed(f"touch {queue}/{job}/work/finish")
        alice(f"compute wait {' '.join(pair)}")

    with subtest("a sweep shares a worker once its first commands have run"):

        def step(tree, seed):
            return sized(tree, "--no-checkpoint --threads 5", f"--seed {seed}")[0]

        alice(f"compute wait {' '.join(step('brief', seed) for seed in [1, 2, 3])}")
        pair = [step("small", seed) for seed in [4, 5]]
        for job in pair:
            worker2.wait_until_succeeds(f"test -e {queue}/{job}/work/grown", timeout=60)
        for job in pair:
            record = inspect(job)
            t.assertEqual((record["state"], record["expected_cpus"]), ("running", 1))
            t.assertLess(record["expected_bytes"], 256 << 20)
            finish(job)
        alice(f"compute wait {' '.join(pair)}")

    with subtest("jobs that ask to run alone share no worker"):
        pair = sized("small", "--no-checkpoint --alone --array 1-2")
        worker2.wait_until_succeeds(f"test -e {queue}/{pair[0]}/work/grown", timeout=60)
        worker1.succeed(tick, tick, f"test ! -e {central}/{pair[1]}/assigned")
        t.assertIn("worker2: busy, and the job asked to run alone", alice(f"compute status {pair[1]}"))
        t.assertIsNone(inspect(pair[0])["expected_bytes"])
        for job in pair:
            worker2.wait_until_succeeds(f"test -e {queue}/{job}/work/grown", timeout=60)
            worker2.succeed(f"touch {queue}/{job}/work/finish")
        alice(f"compute wait {' '.join(pair)}")

    with subtest("a job that outgrows its expected size waits to run alone"):
        # The flag of each round makes it another command.
        for options, held in [
            ("--no-checkpoint", "suspended in memory"),
            ("--threads 1", "paused after a checkpoint"),
        ]:
            alice(f"compute wait {sized('brief', options)[0]}")
            # The neighbour uses nearly all that it asked for.
            memory = free_mib() - 448
            tree(f"beside{len(held)}", memory - 64)
            other = sized(f"beside{len(held)}", f"--threads 9 --cpus 1 --memory {memory}M --no-checkpoint")[0]
            worker2.wait_until_succeeds(f"test -e {queue}/{other}/work/grown", timeout=60)
            large = sized("large", options)[0]
            output = f"{queue}/{large}/log"
            worker2.wait_until_succeeds(f"grep -q '{held}' {output}", timeout=90)
            worker2.succeed(f"grep -q 'so it waits to run alone' {output}", f"test ! -e {queue}/{large}/work/grown")
            t.assertIn("paused (waiting to run alone)", alice(f"compute status {large}"))
            # The job that asked for its memory runs on, and nothing joins it.
            worker2.succeed(f"test ! -e {queue}/{other}/result")
            record = next(
                r for r in map(json.loads, alice("compute nodes --json").splitlines()) if r["host"] == "worker2"
            )
            t.assertEqual((record["free_cpus"], record["free_memory_bytes"]), (0, 0))
            finish(other)
            worker2.wait_until_succeeds(f"test -e {queue}/{large}/work/grown", timeout=90)
            # The worker samples what the job holds once a second.
            worker2.wait_until_succeeds(
                f"test $(cat {queue}/{large}/peak_held_bytes) -gt {600 << 20}", timeout=30
            )
            finish(large)
            alice(f"compute wait {other} {large}")
            worker1.succeed(f"test $(grep -c ran {central}/{large}/work/ran) -eq 1")
            t.assertGreater(inspect(large)["peak_held_bytes"], 600 << 20)
        # The next run is expected to need as much.
        last = sized("brief", "--no-checkpoint")[0]
        alice(f"compute wait {last}")
        t.assertGreater(inspect(last)["expected_bytes"], 750 << 20)

    with subtest("jobs without checkpoints that outgrow their sizes together all finish"):
        options = "--no-checkpoint --threads 2"
        alice(f"compute wait {sized('brief', options)[0]}")
        # Either fits alone, but not beside half of the other.
        tree("wide", free_mib() * 64 // 100, "wait", "finish")
        pair = sized("wide", f"{options} --array 1-2")
        for job in pair:
            worker2.wait_until_succeeds(f"test -e {queue}/{job}/work/ran", timeout=60)
        worker2.succeed(*(f"rm {queue}/{job}/work/wait" for job in pair))
        alice(f"compute wait {' '.join(pair)}")
        logs = [worker1.succeed(f"cat {central}/{job}/log") for job in pair]
        t.assertTrue(any("so it waits to run alone" in output for output in logs), logs)

    with subtest("a newcomer does not pause a job that has grown past its expected size"):
        options = "--no-checkpoint --threads 3"
        alice(f"compute wait {sized('brief', options)[0]}")
        tree("medium", 320)
        medium = sized("medium", options)[0]
        worker2.wait_until_succeeds(f"test -e {queue}/{medium}/work/grown", timeout=60)
        t.assertLess(inspect(medium)["expected_bytes"], 256 << 20)
        worker2.wait_until_succeeds(f"test $(cat {queue}/{medium}/kept_memory) -gt {400 << 20}")
        # It takes all that is left, and uses it.
        memory = free_mib() - 32
        tree("newcomer", memory - 64)
        other = sized("newcomer", f"--threads 9 --cpus 1 --memory {memory}M --no-checkpoint")[0]
        worker2.wait_until_succeeds(f"test -e {queue}/{other}/work/grown", timeout=60)
        worker2.sleep(3)
        worker2.succeed(f"test ! -e {queue}/{medium}/outgrown")
        for job in [medium, other]:
            finish(job)
        alice(f"compute wait {medium} {other}")

    with subtest("a job that waits to run alone waits for one whose restore is tested"):
        options = "--no-checkpoint --threads 4"
        alice(f"compute wait {sized('brief', options)[0]}")
        # Compute may use more than this, but the kernel slows it down there.
        line = free_mib() // 2
        worker2.succeed(f"systemctl set-property --runtime compute.slice MemoryHigh={line}M")
        tree("tested", 96)
        tested = sized("tested", "--threads 9 --cpus 1 --memory 192M --preflight 45")[0]
        worker2.wait_until_succeeds(f"test -e {queue}/{tested}/work/grown", timeout=60)
        tree("larger", line - 64)
        larger = sized("larger", options)[0]
        output = f"{queue}/{larger}/log"
        worker2.wait_until_succeeds(f"grep -q 'suspended in memory' {output}", timeout=60)
        worker2.succeed(f"test ! -e {queue}/{tested}/preflight")
        worker2.wait_until_succeeds(f"grep -qx passed {queue}/{tested}/preflight", timeout=120)
        worker2.succeed(f"grep -qx waiting {queue}/{larger}/outgrown", f"test ! -e {queue}/{larger}/work/grown")
        finish(tested)
        worker2.wait_until_succeeds(f"test -e {queue}/{larger}/work/grown", timeout=60)
        finish(larger)
        alice(f"compute wait {tested} {larger}")
        worker1.succeed(f"test $(grep -c ran {central}/{tested}/work/ran) -eq 1")
        worker2.succeed("systemctl set-property --runtime compute.slice MemoryHigh=80%")

    with subtest("a remote wait or follower ends once its client goes"):
        hold = "sh -c 'echo waiting; while ! test -e finish; do sleep 1; done; echo finished'"
        job = alice(f"compute submit --host worker2 --cpus 1 --memory 32M --no-checkpoint -- {hold}").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/{job}/started", timeout=45)
        # A shared connection keeps the channel's files open in its master.
        mux = "-o ControlPath=/tmp/compute-mux"
        alice(f"ssh {mux} -o ControlMaster=yes -o ControlPersist=yes -fN worker1")
        for options in ["", mux]:
            for verb in ["wait", "follow"]:
                remote = f"ssh {options} worker1 compute scheduler {verb} {job}"
                waiter = alice(f"{remote} > /dev/null 2>&1 & echo $!").strip()
                pattern = shlex.quote(f"[s]cheduler {verb} {job}")
                worker1.wait_until_succeeds(f"pgrep -f {pattern}", timeout=30)
                # A follower on the scheduler also follows on the worker.
                following = f"pgrep -f '[w]orker-control {job}'"
                if verb == "follow":
                    worker2.wait_until_succeeds(following, timeout=45)
                client.succeed(f"kill {waiter}")
                worker1.wait_until_fails(f"pgrep -f {pattern}", timeout=15)
                worker2.wait_until_fails(following, timeout=15)
        alice(f"ssh {mux} -O exit worker1")
        # The client's own follower prints the log until the job ends.
        follower = alice(
            f"(compute logs -f {job} > followed; echo $? > followed-status) > /dev/null 2>&1 & echo $!"
        ).strip()
        client.wait_until_succeeds("grep -qx waiting /home/alice/followed", timeout=30)
        client.succeed(f"kill -0 {follower}")
        worker2.succeed(f"touch {queue}/{job}/work/finish")
        alice(f"compute wait {job}")
        client.wait_until_succeeds("test -s /home/alice/followed-status", timeout=30)
        t.assertEqual("0", client.succeed("cat /home/alice/followed-status").strip())
        followed = client.succeed("cat /home/alice/followed").splitlines()
        t.assertLess(followed.index("waiting"), followed.index("finished"), followed)

    with subtest("interrupted handoffs neither lose nor repeat a job"):
        keys = "/etc/ssh/authorized_keys.d/compute-worker"
        worker2.succeed(
            f"cp -L {keys} /root/keys && rm {keys}",
            f"sed 's|command=\"[^\"]*\"|command=\"${faulty}\"|' /root/keys > {keys}",
            "install -m 666 /dev/null /tmp/compute-fault",
        )
        count = "sh -c 'echo ran >> count'"
        # The worker never stores a delivery whose connection fails, and
        # discards its staged input when the scheduler asks.
        worker2.succeed("echo refuse-delivery > /tmp/compute-fault")
        alice("compute pause --host worker1")
        lost = alice(f"compute submit --cpus 1 --memory 32M --no-checkpoint -- {count}").strip()
        worker1.wait_until_succeeds(f"grep -q ^worker2 {central}/{lost}/assigned", timeout=45)
        key = worker1.succeed(f"cut -d' ' -f2 {central}/{lost}/assigned").strip()
        worker1.wait_until_succeeds(f"test ! -e {central}/{lost}/assigned", timeout=45)
        worker1.succeed(
            "journalctl -u compute-dispatch.service"
            f" | grep -F '{lost}: worker2 discarded an interrupted delivery'"
        )
        worker2.succeed(f"test ! -e {queue}/{lost}", f"test ! -e {queue}/.upload-{key}")
        worker2.succeed(": > /tmp/compute-fault")
        alice("compute resume --host worker1")
        alice(f"compute wait {lost}")
        worker1.succeed(f"grep -q ^worker1 {central}/{lost}/assigned")
        worker1.succeed(f"test $(grep -c ran {central}/{lost}/work/count) -eq 1")
        # The scheduler repeats a withdrawal whose answer was lost, and the
        # worker answers it again without running the job.
        alice("compute pause --host worker1")
        worker2.succeed(f"systemctl stop {drains}")
        late = alice(f"compute submit --cpus 1 --memory 32M --no-checkpoint -- {count}").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/pending/{late}", timeout=45)
        worker2.succeed("echo lose-withdrawal > /tmp/compute-fault")
        alice("compute resume --host worker1")
        worker1.wait_until_succeeds(f"grep -qx queued {central}/{late}/progress", timeout=30)
        worker1.succeed(f"touch -d '-5 min' {central}/{late}/assigned")
        worker2.wait_until_succeeds("test ! -s /tmp/compute-fault", timeout=45)
        worker1.wait_until_succeeds(
            f"journalctl -u compute-dispatch.service | grep -F '{late}: returned by worker2'",
            timeout=45,
        )
        # Either worker may now run it, but only once.
        worker2.succeed(f"systemctl start {paths}")
        alice(f"compute wait {late}")
        worker1.succeed(f"test $(grep -c ran {central}/{late}/work/count) -eq 1")
        # A worker that refuses to compare files sends them all, as one from
        # before results were linked does.
        worker2.succeed("echo refuse-checksums > /tmp/compute-fault")
        old = alice(
            "compute submit --host worker2 --cpus 1 --memory 32M --input project --no-checkpoint -- cat input"
        ).strip()
        alice(f"compute wait {old}")
        worker1.succeed(
            f"cmp {central}/{old}/submitted/input {central}/{old}/work/input",
            f"cd {central}/{old} && ! test submitted/input -ef work/input",
        )
        worker2.succeed(": > /tmp/compute-fault")
        worker2.succeed(f"cp /root/keys {keys}")

    with subtest("a pinned job returned during a drain waits for its own worker"):
        worker2.succeed(
            f"cp -L {keys} /root/keys && rm {keys}",
            f"sed 's|command=\"[^\"]*\"|command=\"${faulty}\"|' /root/keys > {keys}",
            "install -m 666 /dev/null /tmp/compute-fault",
            f"systemctl stop {drains}",
        )
        pinned = alice(
            f"compute submit --host worker2 --cpus 1 --memory 32M --no-checkpoint -- {count}"
        ).strip()
        worker2.wait_until_succeeds(f"test -e {queue}/pending/{pinned}", timeout=45)
        # The worker hands it back, but the scheduler never hears the answer.
        worker2.succeed("echo lose-poll > /tmp/compute-fault")
        alice("compute drain worker2")
        worker2.wait_until_succeeds("test ! -s /tmp/compute-fault", timeout=45)
        worker1.wait_until_succeeds(f"test ! -e {central}/{pinned}/assigned", timeout=45)
        worker1.succeed(tick, tick, f"test ! -e {central}/{pinned}/assigned")
        t.assertIn("waiting for worker2", alice(f"compute status {pinned}"))
        alice("compute resume --host worker2")
        worker2.succeed(f"systemctl start {paths}", f"cp /root/keys {keys}")
        alice(f"compute wait {pinned}")
        worker1.succeed(f"grep -q ^worker2 {central}/{pinned}/assigned")
        worker1.succeed(f"test $(grep -c ran {central}/{pinned}/work/count) -eq 1")
        worker1.fail(f"test -e {queue}/{pinned}")

    with subtest("a paused job stays on a draining worker until it is resumed"):
        alice("compute pause --host worker1")
        worker2.succeed(f"systemctl stop {drains}")
        parked = alice(f"compute submit --cpus 1 --memory 32M --no-checkpoint -- {count}").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/pending/{parked}", timeout=45)
        alice(f"compute pause {parked}")
        worker2.succeed(f"test -e {queue}/{parked}/paused")
        alice("compute resume --host worker1")
        alice("compute drain worker2")
        # As if it had waited unstarted for several minutes.
        worker1.succeed(f"touch -d '-5 min' {central}/{parked}/assigned", tick, tick)
        worker1.succeed(f"grep -q ^worker2 {central}/{parked}/assigned")
        worker2.succeed(f"test -e {queue}/pending/{parked}", f"test ! -e {queue}/{parked}/result")
        alice(f"compute resume {parked}")
        worker1.wait_until_succeeds(f"grep -q ^worker1 {central}/{parked}/assigned", timeout=45)
        alice(f"compute wait {parked}")
        worker1.succeed(f"test $(grep -c ran {central}/{parked}/work/count) -eq 1")
        alice("compute resume --host worker2")
        worker2.succeed(f"systemctl start {paths}")

    with subtest("a checkpointed job that has run resumes only on its own worker"):
        alice("compute pause --host worker1")
        saved = alice(
            "compute submit --interval 60 -- ${python} ${beats}"
        ).strip()
        worker2.wait_until_succeeds(f"test -s {queue}/{saved}/work/beats", timeout=60)
        t.assertIn("checkpoint requested", alice(f"compute checkpoint {saved}"))
        worker2.wait_until_succeeds(
            f"grep -q 'manual checkpoint complete' {queue}/{saved}/log", timeout=60
        )
        alice(f"compute pause {saved}")
        worker2.wait_until_succeeds(
            f"grep -q 'paused after a checkpoint' {queue}/{saved}/log", timeout=90
        )
        alice("compute resume --host worker1")
        alice("compute drain worker2")
        worker1.succeed(f"touch -d '-5 min' {central}/{saved}/assigned", tick, tick)
        worker1.succeed(f"grep -q ^worker2 {central}/{saved}/assigned")
        worker2.succeed(f"test -e {queue}/pending/{saved}", f"test ! -e {queue}/{saved}/result")
        beats_before = int(worker2.succeed(f"wc -l < {queue}/{saved}/work/beats"))
        # The client reaches the worker's checkpoints through the scheduler.
        kept = json.loads(alice(f"compute inspect {saved} --json"))["checkpoints"]
        listed = alice(f"compute restore {saved}").splitlines()[1:]
        t.assertEqual([line.split()[0] for line in listed], [str(c["number"]) for c in kept])
        t.assertEqual(len(kept), 2)
        oldest = kept[0]["number"]
        t.assertIn(f"going back to checkpoint {oldest}", alice(f"compute restore {saved} {oldest}"))
        alice(f"compute resume {saved}")
        worker2.wait_until_succeeds(
            f"test $(wc -l < {queue}/{saved}/work/beats) -gt {beats_before + 5}", timeout=60
        )
        worker2.succeed(f"grep -q 'going back to checkpoint {oldest}, as requested' {queue}/{saved}/log")
        worker2.succeed(f"touch {queue}/{saved}/work/finish")
        alice(f"compute wait {saved}")
        t.assertIn("already finished", alice(f"compute restore {saved} {oldest} 2>&1; test $? -ne 0"))
        worker1.succeed(
            f"test $(grep -c ran {central}/{saved}/work/ran) -eq 1",
            f"test $(cat {central}/{saved}/restores) -ge 1",
        )
        worker1.fail(f"test -e {queue}/{saved}")
        alice("compute resume --host worker2")

    with subtest("failed checkpoints are announced once while their job runs on"):
        troubled = alice(
            "compute submit --host worker2 --notify --name troubled --array 7-7 --interval 3"
            " -- ${python} ${beats}"
        ).strip()
        worker2.wait_until_succeeds(f"test -s {queue}/{troubled}/work/beats", timeout=60)
        # The queue's user cannot read this file, so copying the job's files
        # fails.
        blocker = f"{queue}/{troubled}/work/blocker"
        worker2.succeed(f"install -m 000 /dev/null {blocker}")
        worker1.wait_until_succeeds(f"{tick} && test -e {central}/{troubled}/announced_fault", timeout=60)
        failures = f"grep -c 'could not save snapshot' {queue}/{troubled}/log"
        failed = int(worker2.succeed(failures))
        worker2.wait_until_succeeds(f"test $({failures}) -ge {failed + 2}", timeout=60)
        # The oldest schedulers ask for no errors, and take the answer for the
        # job's state.
        key = worker1.succeed(f"cut -d ' ' -f 2 {central}/{troubled}/assigned").strip()
        poll = f"runuser -u compute-worker -- compute queue-poll {troubled} {key}"
        t.assertEqual("pending running / recovering\n", worker2.succeed(poll))
        t.assertIn("\nfault ", worker2.succeed(f"{poll} faults"))
        t.assertIn("\nfailing ", worker2.succeed(f"{poll} faults failing"))
        worker1.succeed(tick, f"test -e {central}/{troubled}/checkpoints_failing")
        t.assertEqual("running / recovering", worker1.succeed(f"cat {central}/{troubled}/progress"))
        events = [json.loads(line) for line in alice("compute events --json").splitlines()]
        errors = [e for e in events if e["event"] == "checkpoint-error" and e["job"]["id"] == troubled]
        t.assertEqual(len(errors), 1, errors)
        t.assertEqual((errors[0]["title"], errors[0]["notify"]), ("troubled[7] had a checkpoint error", True))
        t.assertIn("could not copy the job's files", errors[0]["error"])
        t.assertIn("Permission denied", errors[0]["error"])
        # The next checkpoint works, and the scheduler hears of that too.
        worker2.succeed(f"rm {blocker}")
        worker1.wait_until_succeeds(f"{tick} && test ! -e {central}/{troubled}/checkpoints_failing", timeout=60)
        worker2.succeed(f"touch {queue}/{troubled}/work/finish")
        alice(f"compute wait {troubled}")

    with subtest("collection that runs out of space resumes without rerunning the job"):
        worker1.succeed(
            "systemctl stop compute-dispatch.timer compute-dispatch.service",
            "systemctl reset-failed compute-dispatch.service",
        )
        big = alice(
            "compute submit --host worker2 --cpus 1 --memory 32M --no-checkpoint"
            " -- sh -c 'echo ran >> count; head -c 100M /dev/zero > out'"
        ).strip()
        worker1.succeed(tick)
        worker2.wait_until_succeeds(f"test -e {queue}/{big}/result", timeout=60)
        filler = f"{central}/filler"
        free = f"$(( $(stat -f -c '%a*%S' {central}) ))"
        # Too little room is refused before anything is copied. The
        # scheduler holds 64 MiB back, so 50 MiB remain for the job's 100 MiB.
        worker1.succeed(f"fallocate -l $(( {free} - (114 << 20) )) {filler}", tick)
        worker1.succeed(
            f"test ! -e {central}/{big}/result",
            f"test ! -e {central}/{big}/received-result",
            f"grep -q 'insufficient disk space' {central}/{big}/progress",
        )
        # Then the space runs out while the work tree is copied. Hold the
        # sender until the rest of the filesystem is taken.
        worker1.succeed(f"rm {filler}")
        sender = f"[r]sync --server --sender.*{big}/work"
        worker2.succeed(
            f"systemd-run --unit=hold-sender -E PATH=/run/current-system/sw/bin sh -c \"until pkill -STOP -f '{sender}'; do :; done\""
        )
        worker1.succeed("systemctl start --no-block compute-dispatch.service")
        worker2.wait_until_succeeds("test $(systemctl show -P ActiveState hold-sender) = inactive", timeout=60)
        # ext4 keeps some free blocks for its own metadata.
        worker1.succeed(f"fallocate -l $(( {free} - (1 << 20) )) {filler}")
        worker2.succeed(f"pkill -CONT -f '{sender}'")
        worker1.wait_until_succeeds(
            "systemctl show -P ActiveState compute-dispatch.service | grep -Eqx 'inactive|failed'",
            timeout=60,
        )
        worker1.succeed(f"test ! -e {central}/{big}/result", f"test -e {central}/{big}/received-result")
        worker2.succeed(f"test ! -e {queue}/{big}/collected")
        worker1.succeed(f"rm {filler}", tick)
        worker1.succeed(
            f"grep -qx completed {central}/{big}/result",
            f"test $(grep -c ran {central}/{big}/work/count) -eq 1",
            f"test $(stat -c %s {central}/{big}/work/out) -eq {100 << 20}",
        )
        worker2.succeed(f"test -e {queue}/{big}/collected")

    with subtest("collection needs no room for the inputs it links"):
        alice("mkdir bulky && head -c 40M /dev/urandom > bulky/data")
        bulky = "compute submit --host worker2 --cpus 1 --memory 32M --input bulky --no-checkpoint"

        def return_with_little_room(script):
            job = alice(f"{bulky} -- sh -c '{script}'").strip()
            worker1.succeed(tick)
            worker2.wait_until_succeeds(f"test -e {queue}/{job}/result", timeout=60)
            # Beyond the 64 MiB held back, 20 MiB remain.
            worker1.succeed(f"fallocate -l $(( {free} - (84 << 20) )) {filler}", tick)
            return job

        same = return_with_little_room("cksum < data > sum")
        worker1.succeed(
            f"grep -qx completed {central}/{same}/result",
            f"cd {central}/{same} && test submitted/data -ef work/data && test -s work/sum",
            f"rm {filler}",
        )
        edited = return_with_little_room("echo >> data")
        worker1.succeed(
            f"test ! -e {central}/{edited}/received-result",
            f"grep -q 'insufficient disk space' {central}/{edited}/progress",
            f"rm {filler}",
            tick,
            f"grep -qx completed {central}/{edited}/result",
            f"test $(stat -c %s {central}/{edited}/work/data) -eq {(40 << 20) + 1}",
        )
        worker1.succeed("systemctl start compute-dispatch.timer")

    with subtest("a job ends without the files that its worker cannot read"):
        steps = "echo kept > kept; echo lost > lost; chmod 0 lost"
        lossy = alice(f"compute submit --host worker2 --no-checkpoint -- sh -c '{steps}'").strip()
        after = alice(f"compute submit --after {lossy} --no-checkpoint -- true").strip()
        # Attempts count only a minute apart, so let it pass.
        tries = f"{central}/{lossy}/unreadable"
        worker1.wait_until_succeeds(
            f"touch -c -d '1 hour ago' {tries}; test -e {central}/{lossy}/result", timeout=90
        )
        client.fail(f"su -l alice -c 'compute wait {lossy}'")
        reason = "lost: Permission denied (13)"
        worker1.succeed(f"grep -qxF 'failed to collect {reason}' {central}/{lossy}/result")
        t.assertIn(f"compute: could not collect {reason}", alice(f"compute logs {lossy}"))
        client.fail(f"su -l alice -c 'compute wait {after}'")
        t.assertIn("dependency failed", alice(f"compute status {after}"))
        # The rest has arrived, and the job can go everywhere.
        alice(f"compute fetch --clean {lossy} lossy")
        t.assertEqual(alice("ls lossy && cat lossy/kept"), "kept\nkept\n")
        worker1.succeed(f"test ! -e {central}/{lossy}")
        worker2.wait_until_succeeds(f"test ! -e {queue}/{lossy}", timeout=30)

    with subtest("an upload keeps the space that it still needs"):
        # Passes on 20 MiB, then waits. rsync keeps the pipe open until SSH
        # ends, so nothing may wait for the end of that pipe.
        slow = [
            "#!/run/current-system/sw/bin/bash",
            'exec ssh "$@" < <(stdbuf -o0 head -c 20971520; until test -e /tmp/go-on; do sleep 0.2; done; exec cat)',
        ]
        client.succeed(f"printf '%s\\n' {shlex.join(slow)} > /tmp/slow", "chmod +x /tmp/slow")
        alice("mkdir heavy && head -c 60M /dev/urandom > heavy/data")
        client.succeed(shlex.join([
            "systemd-run", "--unit=upload", "--collect", "--uid=alice",
            "--working-directory=/home/alice", "--setenv=HOME=/home/alice",
            "--setenv=PATH=/run/current-system/sw/bin", "--setenv=COMPUTE_SCHEDULER=worker1",
            "--setenv=RSYNC_RSH=/tmp/slow",
            "sh", "-c", "compute submit --host worker1 --input heavy --no-checkpoint -- true > heavy-job",
        ]))
        claims = "/run/compute-transfers/scheduler"
        # Some 40 MiB have yet to come.
        worker1.wait_until_succeeds(
            f"left=$(stat -c %s {claims}/*) && test $left -gt 30000000 && test $left -lt 50000000",
            timeout=30,
        )
        left = int(worker1.succeed(f"stat -c %s {claims}/*"))
        room = int(alice("ssh -T worker1 compute scheduler-space queue < /dev/null"))
        rest = int(worker1.succeed(f"echo {free}")) - (64 << 20) - left
        t.assertLess(abs(room - rest), 4 << 20)
        client.succeed("touch /tmp/go-on")
        client.wait_until_succeeds("test -s /home/alice/heavy-job", timeout=30)
        worker1.wait_until_succeeds(f"test -z \"$(ls {claims})\"", timeout=60)
        alice("compute wait $(cat heavy-job)")
        worker1.fail("journalctl -o cat -u compute-dispatch.service | grep 'cannot claim space'")

    with subtest("a job between retries stays with the worker that ran it"):
        alice("compute pause --host worker1")
        # With one drain, worker2 runs one job at a time.
        worker2.succeed("systemctl stop compute-slot-2.path compute-slot-2.service")
        flaky = "sh -c 'echo ran >> count; while ! test -e fail; do sleep 1; done; test $(wc -l < count) -ge 2'"
        retried = alice(
            f"compute submit --retries 1 --cpus 1 --memory 32M --no-checkpoint -- {flaky}"
        ).strip()
        worker2.wait_until_succeeds(f"test -e {queue}/{retried}/started", timeout=45)
        hold = "sh -c 'while ! test -e finish; do sleep 1; done'"
        urgent = alice(
            f"compute submit --host worker2 --priority high --cpus 1 --memory 32M --no-checkpoint -- {hold}"
        ).strip()
        worker2.wait_until_succeeds(f"test -e {queue}/pending/{urgent}", timeout=45)
        # The failed attempt frees the drain, which starts the urgent job first.
        worker2.succeed(f"touch {queue}/{retried}/work/fail")
        worker2.wait_until_succeeds(f"test -e {queue}/{urgent}/started", timeout=45)
        worker2.succeed(f"test -e {queue}/{retried}/retries", f"test ! -e {queue}/{retried}/started")
        alice("compute resume --host worker1")
        worker1.succeed(f"touch -d '-5 min' {central}/{retried}/assigned", tick, tick)
        worker1.succeed(f"grep -q ^worker2 {central}/{retried}/assigned")
        worker1.fail(f"journalctl -u compute-dispatch.service | grep -F '{retried}: still waiting'")
        t.assertIn("retrying", alice(f"compute status {retried}"))
        worker2.succeed(f"touch {queue}/{urgent}/work/finish")
        alice(f"compute wait {retried} {urgent}")
        worker1.succeed(f"test $(grep -c ran {central}/{retried}/work/count) -eq 2")
        worker2.succeed("systemctl start compute-slot-2.path")

    with subtest("a job that ran again after a stop says so once its result is back"):
        # Its shell ends at once, but what that started takes its time.
        slow = "trap : TERM; while ! test -e saved; do sleep 1; done"
        once_more = f"sh -c 'echo ran >> count; test -e saved || {{ ({slow}) & wait; }}'"
        job = alice(f"compute submit --host worker2 --cpus 1 --memory 32M --rerun -- {once_more}").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/{job}/work/count", timeout=45)
        worker2.succeed("systemctl stop --no-block compute-queue.service compute-slot-2.service")
        # The other slot is back first, and must not run the job beside itself.
        worker2.wait_until_succeeds(
            "systemctl show -P ActiveState compute-queue.service compute-slot-2.service"
            " | sort | tr -d '\\n' | grep -qx activedeactivating",
            timeout=30,
        )
        worker2.sleep(10)
        worker2.succeed(f"test $(grep -c ran {queue}/{job}/work/count) -eq 1", f"touch {queue}/{job}/work/saved")
        record = json.loads(alice(f"compute wait --json {job}"))
        t.assertEqual(("completed", 1), (record["result"], record["reruns"]))
        worker1.succeed(f"test $(grep -c ran {central}/{job}/work/count) -eq 2")

    with subtest("automatic selection skips busy and paused workers"):
        busy = alice("compute submit --host worker1 --no-checkpoint -- sleep 600").strip()
        worker1.wait_until_succeeds(f"test -e {queue}/{busy}/started", timeout=60)
        chosen = alice("compute submit --no-checkpoint -- true").strip()
        alice(f"compute wait {chosen}")
        worker2.wait_until_succeeds(
            f"grep -qx completed {queue}/{chosen}/result", timeout=60
        )
        t.assertIn("completed", alice(f"compute status {chosen}"))
        worker2.succeed("runuser -u compute-worker -- compute worker pause")
        # Neither worker can start it now, so the scheduler holds it.
        chosen = alice("compute submit --no-checkpoint -- echo unknown").strip()
        worker1.succeed(tick, tick, f"test ! -e {central}/{chosen}/assigned")
        status = alice(f"compute status {chosen}")
        t.assertIn("waiting for auto (worker1: busy, and a job without", status)
        t.assertIn("worker2: paused (manual)", status)
        alice("compute resume --host worker2")
        worker1.wait_until_succeeds(f"grep -q ^worker2 {central}/{chosen}/assigned", timeout=45)
        alice(f"compute wait {chosen}")

    with subtest("a durable scheduler waits for an offline worker and collects once"):
        worker1.succeed("systemctl stop compute-dispatch.timer compute-dispatch.service")
        # Start the five manual dispatches with a fresh systemd start counter.
        worker1.succeed("systemctl reset-failed compute-dispatch.service")
        worker2.succeed("systemctl stop sshd.service")
        named = alice(
            "compute submit --host worker2 --wake --input project --notify "
            "--no-checkpoint -- sh -c 'echo once >> runs; cat input; sleep 3'"
        ).strip()
        held = named
        worker1.succeed(tick, f"test ! -e {central}/{held}/assigned", f"test -e {central}/{held}/wake")
        worker1.succeed("journalctl -u compute-dispatch.service | grep -F 'Sent Wake-on-LAN packet for worker2'")
        t.assertIn("waiting for worker2", alice(f"compute status {named}"))
        # The scheduler tells the worker about the wake once it answers.
        worker1.succeed(f"test -e {central}/woken/worker2")
        worker2.succeed("systemctl start sshd.service")
        worker1.succeed(tick, f"test -e {central}/{held}/assigned", f"test ! -e {central}/woken/worker2")
        # worker2 never slept, so it stays up.
        worker2.wait_until_succeeds(
            "journalctl -u compute-return.service | grep -qF 'No record of the state this machine left'",
            timeout=30,
        )
        worker2.wait_until_fails(f"test -e {queue}/woken", timeout=30)
        worker2.succeed("systemctl stop sshd.service")
        worker1.succeed(tick, f"test ! -e {central}/{held}/result")
        # A short absence, as for a reboot, is no news.
        t.assertNotIn("out of reach", alice("compute events"))
        worker1.succeed(f"touch -d '-5 min' {central}/unreachable/worker2", tick, tick)
        worker1.fail(f"test -e {queue}/{held}/started")
        t.assertIn("assigned to worker2",alice(f"compute status {held}"))
        worker2.succeed("systemctl start sshd.service")
        worker2.wait_until_succeeds(f"test -e {queue}/{held}/result", timeout=30)
        worker1.succeed(tick, tick, f"grep -qx completed {central}/{held}/result")
        events = [json.loads(line) for line in alice("compute events --json --since 1h").splitlines()]
        t.assertEqual(
            [("worker-lost", True, "worker2", [held]), ("worker-back", True, "worker2", [])],
            [(e["event"], e["notify"], *e["worker"].values()) for e in events if "worker" in e],
        )
        t.assertIn(held, [e["job"]["id"] for e in events if "job" in e])
        t.assertIn("worker2 is back (its jobs have finished)", alice("compute events"))
        t.assertEqual("data", alice(f"compute logs {named}").strip())
        alice(f"compute fetch {named} collected")
        t.assertEqual("once", alice("cat collected/runs").strip())
        worker2.succeed(f"test -e {queue}/{held}/collected")
        # A wake asked for by hand is noted the same way.
        t.assertIn("Sent Wake-on-LAN packet for worker2", alice("compute wake worker2"))
        worker1.succeed(
            f"test -e {central}/woken/worker2",
            "systemctl reset-failed compute-dispatch.service",
            tick,
            f"test ! -e {central}/woken/worker2",
        )
        client.fail("su -l alice -c 'compute wake nowhere'")
        worker1.fail(f"test -e {central}/woken/nowhere")

    with subtest("a worker that sleeps outside its hours is not woken"):
        # Open only on the day after tomorrow.
        day = worker2.succeed("LC_ALL=C date -d '2 days' +%a").strip()
        capacity = "/etc/compute/capacity"
        worker2.succeed(f"sed -i 's/^hours=.*/hours={day} 12:00-13:00/' {capacity}")
        worker2.wait_until_succeeds("grep -q 'reason=outside-hours ' /run/compute-pressure/state")
        t.assertIn("worker2 paused (monitor: outside hours)", nodes())
        worker1.succeed("systemctl reset-failed compute-dispatch.service")
        nightly = alice("compute submit --host worker2 --wake --no-checkpoint -- true").strip()
        worker1.succeed(tick, f"test ! -e {central}/{nightly}/assigned")
        worker2.succeed("systemctl stop sshd.service")
        worker1.succeed(tick, f"test ! -e {central}/{nightly}/wake")
        t.assertIn("worker2: unreachable, outside its hours", alice(f"compute status {nightly}"))
        # Its hours have come once this time has passed.
        worker1.succeed(
            f"echo 0-1 > {central}/hours/worker2", tick, f"test -e {central}/{nightly}/wake"
        )
        worker2.succeed("systemctl start sshd.service", f"sed -i 's/^hours=.*/hours=/' {capacity}")
        worker2.wait_until_succeeds("grep -q 'action=run ' /run/compute-pressure/state")
        worker1.succeed(
            tick,
            f"test -e {central}/{nightly}/assigned",
            f"test ! -e {central}/hours/worker2",
        )
        worker2.wait_until_succeeds(f"grep -qx completed {queue}/{nightly}/result", timeout=30)

    with subtest("a worker is woken for the jobs it holds once its hours start"):
        submit = "compute submit --host worker2 --cpus 1 --memory 64M --no-checkpoint"
        stopped = alice(f"{submit} --wake -- sleep 600").strip()
        # Nobody asked to wake a worker for this one.
        unasked = alice(f"{submit} -- sleep 600").strip()
        for job in [stopped, unasked]:
            # The worker's own load may leave no room for both at once.
            worker1.wait_until_succeeds(f"{tick} && test -e {central}/{job}/assigned", timeout=60)
            worker2.wait_until_succeeds(f"test -e {queue}/{job}/started", timeout=30)
        # Putting a worker to sleep while it works may be someone's choice.
        worker1.succeed(tick)
        worker2.succeed("systemctl stop sshd.service")
        worker1.succeed(tick, f"test ! -e {central}/{stopped}/wake")
        worker2.succeed("systemctl start sshd.service")
        day = worker2.succeed("LC_ALL=C date -d '2 days' +%a").strip()
        worker2.succeed(f"sed -i 's/^hours=.*/hours={day} 12:00-13:00/' {capacity}")
        worker2.wait_until_succeeds("grep -q 'reason=outside-hours ' /run/compute-pressure/state")
        worker1.succeed(tick)
        t.assertIn("paused (monitor: outside hours)", alice(f"compute status {stopped}"))
        # The scheduler learns the hours though it has no job to place.
        worker1.succeed(f"test -e {central}/hours/worker2")
        worker2.succeed("systemctl stop sshd.service")
        worker1.succeed(
            tick,
            f"test ! -e {central}/{stopped}/wake",
            f"echo 0-1 > {central}/hours/worker2",
            tick,
            f"test -e {central}/{stopped}/wake",
            f"test -e {central}/woken/worker2",
            f"test ! -e {central}/{unasked}/wake",
        )
        worker2.succeed("systemctl start sshd.service", f"sed -i 's/^hours=.*/hours=/' {capacity}")
        worker2.wait_until_succeeds("grep -q 'action=run ' /run/compute-pressure/state")
        worker1.succeed(tick, f"test ! -e {central}/{stopped}/off_hours")
        for job in [stopped, unasked]:
            alice(f"compute cancel {job}")
            worker2.wait_until_succeeds(f"test -e {queue}/{job}/result", timeout=30)

    with subtest("unreachable workers are skipped and reported"):
        worker1.succeed("systemctl start compute-dispatch.timer")
        worker2.succeed("systemctl stop sshd.service")
        chosen = alice("compute submit --no-checkpoint -- true").strip()
        worker1.succeed(tick, tick, f"test ! -e {central}/{chosen}/assigned")
        overview = alice("compute status")
        t.assertIn(f"{busy}  assigned to worker1", overview)
        t.assertIn(f"{chosen}  waiting for auto", overview)
        t.assertIn("worker2 unreachable", nodes())
        t.assertIn("until a later cleanup", alice(f"compute clean {named} 2>&1"))
        worker1.succeed(f"test ! -e {central}/{named}")
        worker2.succeed(f"test -e {queue}/{named}/collected")
        t.assertIn("cancelled", alice(f"compute cancel {busy}"))
        worker1.wait_until_succeeds(f"grep -q ^worker1 {central}/{chosen}/assigned", timeout=45)
        worker1.wait_until_succeeds(
            f"grep -qx completed {queue}/{chosen}/result", timeout=60
        )
    with subtest("a scheduler reboot leaves a running remote job alone"):
        worker2.succeed("systemctl start sshd.service")
        job = alice("compute submit --host worker2 --no-checkpoint -- sh -c 'echo once >> runs; while ! test -e finish; do sleep 1; done'").strip()
        worker2.wait_until_succeeds(f"test -e {queue}/{job}/work/runs", timeout=60)
        worker1.shutdown()
        worker2.succeed(f"touch {queue}/{job}/work/finish")
        worker2.wait_until_succeeds(f"test -e {queue}/{job}/result", timeout=30)
        worker1.start()
        worker1.wait_for_unit("sshd.service")
        worker1.wait_until_succeeds(f"grep -qx completed {central}/{job}/result", timeout=60)
        alice(f"compute fetch {job} recovered")
        t.assertEqual("once", alice("cat recovered/runs").strip())

    with subtest("SSH keys run only the commands compute needs"):
        refusal = "not allowed for this key"
        for command in ["true", "sh -c id", "compute worker status", "compute scheduler submit -- true",
                        "rsync --server --sender -ltpre.iLsfxCIvu . /etc/"]:
            t.assertIn(refusal, client.fail(
                f"su -l alice -c {shlex.quote('ssh -T worker1 ' + command)} < /dev/null 2>&1"
            ))
        t.assertIn(refusal, client.fail(
            "su -l alice -c 'rsync worker1:/etc/hostname /tmp/stolen' < /dev/null 2>&1"
        ))
        # A key for events reads those and counts jobs, and nothing else.
        client.succeed(
            "install -o alice -m 600 ${keys.snakeOilEd25519PrivateKey} /home/alice/.ssh/events"
        )
        limited = "ssh -T -i .ssh/events -o IdentitiesOnly=yes worker1"
        t.assertIn("finished", alice(f"{limited} compute scheduler events --json"))
        t.assertIn('"running":', alice(f"{limited} compute scheduler counts --json"))
        for command in ["", "true", "compute scheduler status", "compute scheduler", "nix-daemon --stdio",
                        "compute scheduler-space",
                        f"rsync --server --sender -ltpre.iLsfxCIvu . {central}/{job}/work/"]:
            t.assertIn("only follow compute events and counts", client.fail(
                f"su -l alice -c {shlex.quote(f'{limited} {command}')} < /dev/null 2>&1"
            ))
        t.assertIn("runs on a client", client.fail(
            f"su -l alice -c '{limited} compute scheduler events --exec id' < /dev/null 2>&1"
        ))
        dispatch = "runuser -u compute-scheduler -- ssh -F /etc/compute/ssh_config"
        for command in ["true", "rsync --server --sender -ltpre.iLsfxCIvu . /etc/",
                        "compute worker submit -- true"]:
            t.assertIn(refusal, worker1.fail(f"{dispatch} worker2 {command} < /dev/null 2>&1"))
        worker1.succeed(f"{dispatch} worker2 compute worker load < /dev/null")
        # A job can replace its own working tree with a symlink.
        fetch = f"runuser -u compute-scheduler -- rsync -e 'ssh -F /etc/compute/ssh_config' -rltp --safe-links worker2:{queue}/{job}/work/"
        worker1.succeed(f"{fetch} /tmp/fetched")
        worker2.succeed(
            f"mv {queue}/{job}/work {queue}/{job}/kept",
            f"runuser -u compute-worker -- ln -s /etc {queue}/{job}/work",
        )
        t.assertIn("no such directory", worker1.fail(f"{fetch} /tmp/followed 2>&1"))
        worker2.succeed(f"rm {queue}/{job}/work", f"mv {queue}/{job}/kept {queue}/{job}/work")

    with subtest("a missing dispatch key is generated once"):
        worker1.succeed("rm /run/dispatch-key", "systemctl restart compute-dispatch-keygen.service")
        t.assertEqual("compute-scheduler 400", worker1.succeed(key_owner).strip())
        derived = worker1.succeed("runuser -u compute-scheduler -- ssh-keygen -y -f /run/dispatch-key")
        t.assertEqual(derived.split()[:2], worker1.succeed("cat /run/dispatch-key.pub").split()[:2])
        before = worker1.succeed("sha256sum /run/dispatch-key")
        worker1.succeed("systemctl restart compute-dispatch-keygen.service")
        t.assertEqual(before, worker1.succeed("sha256sum /run/dispatch-key"))

    with subtest("the dispatch key's directories must be closed to other users"):
        # Otherwise a user could swap in a symlink for root to chown.
        worker1.succeed("chmod o+w /run")
        worker1.fail("systemctl restart compute-dispatch-keygen.service")
        worker1.succeed("chmod o-w /run")
        t.assertIn("must belong to root", worker1.succeed(
            "journalctl -o cat -u compute-dispatch-keygen.service"
        ))
        worker1.succeed("systemctl restart compute-dispatch-keygen.service")
        t.assertEqual("compute-scheduler 400", worker1.succeed(key_owner).strip())
  '';
}
