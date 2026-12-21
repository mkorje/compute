{
  nixpkgs,
  system,
  module,
}:
let
  pkgs = nixpkgs.legacyPackages.${system};
  host = nixpkgs.lib.nixosSystem {
    inherit system;
    modules = [
      module
      {
        system.stateVersion = "25.05";
        users.users.tester.isNormalUser = true;
        services.compute = {
          queue.user = "tester";
          queue.automatic = {
            enable = true;
            cpu = 40;
            gpuProcesses = [ "example" ];
          };
          queue.snapshotWork = true;
          wakeTargets.desktop = {
            mac = "02:00:00:00:00:01";
            broadcast = "192.168.1.255";
          };
          enable = true;
          jobs.demo.command = [
            "${pkgs.coreutils}/bin/sleep"
            "60"
          ];
          jobs.manual = {
            startAtBoot = false;
            command = [ "${pkgs.coreutils}/bin/true" ];
          };
        };
      }
    ];
  };
  inherit (host.config.systemd) services slices units;
in
assert host.config.environment.etc."compute/wake/desktop".text == "02:00:00:00:00:01 192.168.1.255";
assert services.compute-queue.serviceConfig.User == "tester";
assert services.compute-queue.serviceConfig.PrivateDevices;
assert !(services.compute-queue.serviceConfig ? AmbientCapabilities);
assert builtins.elem "COMPUTE_SNAPSHOT_WORK=1" services.compute-queue.serviceConfig.Environment;
assert services.compute-queue.serviceConfig.Nice == 19;
assert services.compute-demo.serviceConfig.Nice == 19;
assert services.compute-demo.serviceConfig.Slice == "batch.slice";
assert services.compute-demo.wantedBy == [ "multi-user.target" ];
assert services.compute-manual.wantedBy == [ ];
assert slices.batch.sliceConfig.CPUWeight == "idle";
pkgs.runCommand "compute-module-check" { } ''
  mkdir "$out"
  cp ${units."compute-pressure.service".unit}/compute-pressure.service "$out/"
  cp ${units."compute-queue.path".unit}/compute-queue.path "$out/"
  cp ${units."compute-queue.service".unit}/compute-queue.service "$out/"
  cp ${units."compute-demo.service".unit}/compute-demo.service "$out/"
  cp ${units."batch.slice".unit}/batch.slice "$out/"
''
