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
        };
      }
    ];
  };
  inherit (host.config.systemd) services slices units;
in
assert services.compute-queue.serviceConfig.User == "tester";
assert services.compute-queue.serviceConfig.PrivateDevices;
assert !(services.compute-queue.serviceConfig ? AmbientCapabilities);
# Only CRIU workers run the drain under compute-keeper.
assert builtins.match ".*compute-keeper.*" services.compute-queue.serviceConfig.ExecStart == null;
assert builtins.elem "COMPUTE_SNAPSHOT_WORK=1" services.compute-queue.serviceConfig.Environment;
assert services.compute-queue.serviceConfig.Nice == 19;
assert services.compute-queue.serviceConfig.Slice == "compute.slice";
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
  cp ${units."compute.slice".unit}/compute.slice "$out/"
''
