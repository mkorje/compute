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
          worker.enable = true;
          worker.createUser = false;
          worker.user = "tester";
          worker.automatic = {
            enable = true;
            cpu = 30;
            gpuProcesses = [ "example" ];
          };
          worker.snapshotWork = true;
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
assert services.compute-queue.serviceConfig.User == "tester";
assert services.compute-queue.serviceConfig.PrivateDevices;
assert !(services.compute-queue.serviceConfig ? AmbientCapabilities);
assert builtins.elem "COMPUTE_SNAPSHOT_WORK=1" services.compute-queue.serviceConfig.Environment;
assert services.compute-queue.serviceConfig.Nice == 19;
assert services.compute-demo.serviceConfig.Nice == 19;
assert services.compute-demo.serviceConfig.Slice == "compute.slice";
assert services.compute-demo.wantedBy == [ "multi-user.target" ];
assert services.compute-manual.wantedBy == [ ];
assert slices.compute.sliceConfig.CPUWeight == "idle";
# The monitor brings defaults for everything it watches.
assert slices.compute.sliceConfig.MemoryMax == "90%";
assert services.compute-pressure.environment.COMPUTE_CPU_PRESSURE == "30";
assert services.compute-pressure.environment.COMPUTE_IO_PRESSURE == "15";
assert services.compute-pressure.environment.COMPUTE_MEMORY_PRESSURE == "5";
assert !(services.compute-pressure.environment ? COMPUTE_GPU_MONITOR);
assert
  builtins.match ".*ramReserve=auto.*" host.config.environment.etc."compute/capacity".text != null;
pkgs.runCommand "compute-module-check" { } ''
  mkdir "$out"
  cp ${units."compute-pressure.service".unit}/compute-pressure.service "$out/"
  cp ${units."compute-queue.path".unit}/compute-queue.path "$out/"
  cp ${units."compute-queue.service".unit}/compute-queue.service "$out/"
  cp ${units."compute-demo.service".unit}/compute-demo.service "$out/"
  cp ${units."compute.slice".unit}/compute.slice "$out/"
''
