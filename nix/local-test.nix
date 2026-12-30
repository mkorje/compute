{
  pkgs,
  nixpkgs,
  package,
}:
let
  python = pkgs.lib.getExe pkgs.python3;
  project = import ../tests/nix-project.nix pkgs;
  # Run a test script as an unprivileged user, as on a development host.
  script = name: env: ''
    su -l tester -c '${env} COMPUTE_TEST_DIR=/scratch/test ${python} ${../tests}/${name} ${package}/bin/compute'
  '';
in
pkgs.testers.runNixOSTest {
  name = "compute-local";
  nodes.machine = {
    virtualisation = {
      memorySize = 3072;
      cores = 4;
      # The worker keeps room for three images of 400 MiB beside another job.
      emptyDiskImages = [ 2048 ];
      # Without user_subvol_rm_allowed, the queue takes the reflink backend
      # that most hosts use, rather than native snapshots.
      fileSystems."/scratch" = {
        device = "/dev/vdb";
        fsType = "btrfs";
        autoFormat = true;
      };
      # The pinned nixpkgs and everything the project's outputs need, so
      # the guest builds only the development shell's environment.
      additionalPaths = [
        nixpkgs
        project.demo
        project.shell.inputDerivation
      ];
    };
    nix.settings.substituters = pkgs.lib.mkForce [ ];
    users.users.tester.isNormalUser = true;
    # Test VMs panic on any out-of-memory kill, even one inside a job's limit.
    boot.kernel.sysctl."vm.panic_on_oom" = 0;
  };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    machine.succeed("install -d -o tester /scratch/test")

    with subtest("checkpoints survive interruptions on the reflink backend"):
        print(machine.succeed(${builtins.toJSON (script "recovery.py" "")}))

    with subtest("each Nix environment runs a checkpointed job"):
        print(machine.succeed(${builtins.toJSON (script "nix.py" "COMPUTE_TEST_NIXPKGS=${nixpkgs}")}))

    machine.succeed("test -z \"$(ls -A /scratch/test)\"")
  '';
}
