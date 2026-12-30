# Desktop notifications from one machine that is the scheduler, a worker and
# a client with a Wayland session. The Home Manager module sets them up.
{
  pkgs,
  module,
  homeModule,
}:
let
  inherit (pkgs) lib;
  keys = import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs;
  # Just enough of Home Manager to evaluate the module.
  home =
    (lib.evalModules {
      specialArgs = { inherit pkgs; };
      modules = [
        homeModule
        {
          options = {
            home.packages = lib.mkOption { type = lib.types.listOf lib.types.package; };
            home.sessionVariables = lib.mkOption { type = lib.types.attrsOf lib.types.str; };
            systemd.user.services = lib.mkOption { type = lib.types.attrsOf lib.types.anything; };
          };
          config.programs.compute = {
            enable = true;
            scheduler = "fleet";
            notifications.enable = true;
            notifications.scheduler = "fleet-events";
          };
        }
      ];
    }).config;
  service = home.systemd.user.services.compute-notifications;
  unit = pkgs.writeTextDir "lib/systemd/user/compute-notifications.service" (
    lib.generators.toINI { listsAsDuplicateKeys = true; } service
  );
  notify = lib.head home.programs.compute.notifications.command;
in
pkgs.testers.runNixOSTest {
  name = "compute-notify";
  nodes.machine = {
    imports = [ module ];
    services.compute.worker = {
      enable = true;
      authorizedKeys = [ keys.snakeOilEd25519PublicKey ];
    };
    services.compute.scheduler = {
      enable = true;
      authorizedKeys = [ keys.snakeOilPublicKey ];
      eventKeys = [ keys.snakeOilEd25519PublicKey ];
      identityFile = "/run/dispatch-key";
      workers.machine = {
        local = true;
        publicKey = keys.snakeOilEd25519PublicKey;
      };
    };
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
    systemd.tmpfiles.rules = [
      "C /run/dispatch-key 0644 root - - ${keys.snakeOilEd25519PrivateKey}"
    ];
    programs.ssh.knownHosts.localhost.publicKey = keys.snakeOilEd25519PublicKey;
    programs.ssh.extraConfig = ''
      Host fleet fleet-events
        HostName localhost
        User compute-scheduler
        IdentitiesOnly yes
      Host fleet
        IdentityFile ~/.ssh/client
      Host fleet-events
        IdentityFile ~/.ssh/events
    '';

    users.users.alice = {
      isNormalUser = true;
      linger = true;
      packages = home.home.packages;
    };
    environment.sessionVariables = home.home.sessionVariables;

    # A compositor without a screen, for a notification daemon to show on.
    hardware.graphics.enable = true;
    services.dbus.packages = [ pkgs.mako ];
    environment.systemPackages = [ pkgs.mako ];
    systemd.packages = [
      pkgs.mako
      unit
    ];
    systemd.user.targets.desktop = {
      wants = service.Install.WantedBy ++ [ "compute-notifications.service" ];
      bindsTo = [ "graphical-session.target" ];
    };
    systemd.user.services.sway = {
      environment = {
        WLR_BACKENDS = "headless";
        WLR_RENDERER = "pixman";
        WLR_LIBINPUT_NO_DEVICES = "1";
      };
      serviceConfig.ExecStart = "${lib.getExe pkgs.sway-unwrapped} --config ${pkgs.writeText "sway" ""}";
    };
  };

  testScript = ''
    import json
    import shlex


    def alice(command):
        return machine.succeed(f"su -l alice -c {shlex.quote(command)}")


    def user(command):
        return alice(f"XDG_RUNTIME_DIR=/run/user/$(id -u) {command}")


    def shown():
        # The newest comes first.
        return [
            (n["app_name"], n["urgency"], n["app_icon"], n["summary"], n["body"])
            for n in json.loads(user("makoctl list -j"))
        ]


    def submit(arguments):
        return alice(f"compute submit --no-checkpoint {arguments}").strip()


    def settle(jobs):
        # Wait until the service has handled every event of these jobs.
        if jobs:
            alice(f"compute wait {' '.join(jobs)} || true")
        # The scheduler records the event shortly after the result.
        for job in jobs:
            machine.wait_until_succeeds(f"test -e /var/lib/compute-scheduler/{job}/announced", timeout=60)
        last = machine.succeed("ls /var/lib/compute-scheduler/events | tail -1").strip()
        machine.wait_until_succeeds(f"grep -qx {last} {position}", timeout=60)


    position = "/home/alice/.local/state/compute/events/fleet-events"
    machine.wait_for_unit("multi-user.target")
    machine.wait_for_unit("compute-queue.path")
    machine.succeed(
        "install -d -o alice -m 700 /home/alice/.ssh",
        "install -o alice -m 600 ${keys.snakeOilPrivateKey} /home/alice/.ssh/client",
        "install -o alice -m 600 ${keys.snakeOilEd25519PrivateKey} /home/alice/.ssh/events",
    )

    with subtest("the session starts the service"):
        user("systemctl --user start sway.service")
        machine.wait_until_succeeds("ls /run/user/*/wayland-1", timeout=60)
        user("systemctl --user set-environment WAYLAND_DISPLAY=wayland-1")
        user("systemctl --user start desktop.target")
        machine.wait_until_succeeds(f"test -s {position}", timeout=60)

    with subtest("a job shows a notification only if asked to"):
        jobs = [
            submit("--name quiet -- false"),
            submit("--notify -- sh -c 'test 1 -lt 2 && exit 0'"),
            submit("--notify --name bad -- sh -c 'exit 3'"),
        ]
        settle(jobs)
        t.assertEqual(3, len(alice("compute events").splitlines()))
        good, bad = sorted(shown(), key=lambda n: n[1], reverse=True)
        title = "sh -c test 1 -lt 2 && exit 0 completed"
        t.assertEqual(("compute", "normal", "dialog-information", title), good[:4])
        t.assertEqual(("compute", "critical", "dialog-error", "bad failed"), bad[:4])
        t.assertRegex(bad[4], rf"^failed \(exit status: 3\), on machine, after \d+s, {jobs[2]}$")

    with subtest("a job that finishes while nobody is logged in shows one later"):
        user("makoctl dismiss --all")
        user("systemctl --user stop desktop.target graphical-session.target")
        machine.wait_until_fails("pgrep -f '[e]vents --(exec|raw)'", timeout=30)
        late = submit("--notify --name late --array 1-2 -- true").split()
        alice(f"compute wait {' '.join(late)}")
        user("systemctl --user start desktop.target")
        settle(late)
        t.assertEqual(
            [("compute", "normal", "dialog-information", "late completed", f"2 completed, {late[0]}")],
            shown(),
        )

    with subtest("a worker out of reach for a while is a warning, and its return is news"):
        user("makoctl dismiss --all")
        hold = "sh -c 'while ! test -e finish; do sleep 1; done'"
        held = submit(f"--notify --name held -- {hold}")
        machine.wait_until_succeeds(f"test -e /var/lib/compute-queue/{held}/started", timeout=60)
        # The scheduler's key opens only the worker, so events still arrive.
        machine.succeed("mv /run/dispatch-key /run/kept-key")
        machine.wait_until_succeeds("test -e /var/lib/compute-scheduler/unreachable/machine", timeout=30)
        machine.succeed("touch -d '-5 min' /var/lib/compute-scheduler/unreachable/machine")
        machine.wait_until_succeeds("grep -q notified /var/lib/compute-scheduler/unreachable/machine", timeout=30)
        settle([])
        lost = ("compute", "normal", "dialog-warning", "machine is out of reach", "it holds 1 unfinished job")
        t.assertEqual([lost], shown())
        machine.succeed("mv /run/kept-key /run/dispatch-key")
        machine.wait_until_fails("test -e /var/lib/compute-scheduler/unreachable/machine", timeout=30)
        settle([])
        back = ("compute", "normal", "dialog-information", "machine is back", "it holds 1 unfinished job")
        t.assertEqual([back, lost], shown())
        machine.succeed(f"touch /var/lib/compute-queue/{held}/work/finish")
        settle([held])

    with subtest("text from an event is never taken for markup"):
        user("makoctl dismiss --all")
        text = shlex.quote("a <b>&amp; 'c'")
        user(
            "COMPUTE_EVENT=finished COMPUTE_EVENT_STATE=failed COMPUTE_EVENT_NOTIFY=1"
            f" COMPUTE_EVENT_TITLE={text} COMPUTE_EVENT_TEXT={text} ${notify}"
        )
        t.assertEqual(
            [("compute", "critical", "dialog-error", "a <b>&amp; 'c'", "a &lt;b&gt;&amp;amp; 'c'")],
            shown(),
        )
  '';
}
