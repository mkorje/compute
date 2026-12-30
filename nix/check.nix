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
            hours = [
              "Mon-Thu,Sun 22:00-07:00"
              "Sat 00:00-24:00"
            ];
          };
          worker.snapshotWork = true;
          storage.reserveMiBAt = {
            "/nix" = 20480;
            "/srv/with space" = null;
          };
        };
      }
    ];
  };
  inherit (host.config.systemd) services slices units;
  updated =
    (host.extendModules {
      modules = [
        {
          services.compute.worker.rebootForUpdates = {
            enable = true;
            deadline = "4h";
          };
          system.autoUpgrade = {
            enable = true;
            rebootWindow = {
              lower = "01:00";
              upper = "05:00";
            };
          };
        }
      ];
    }).config.systemd;
  limited =
    (host.extendModules {
      modules = [ { services.compute.worker.automatic.maxCpuWatts = 45; } ];
    }).config.systemd.services;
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
# Only the monitor may read the energy counters, though jobs run as its user.
assert services.compute-pressure.serviceConfig.SupplementaryGroups == [ "compute-energy" ];
assert !(services.compute-queue.serviceConfig ? SupplementaryGroups);
assert host.config.users.groups.compute-energy.members == [ ];
# Only a worker that asks for it minds its battery.
assert !(services.compute-pressure.environment ? COMPUTE_MIN_BATTERY);
# Nothing touches the CPU's power limits unless asked to. The service that
# does can look into the monitor's directory, and no user's group can.
assert !(services ? compute-power-limit);
assert services.compute-pressure.serviceConfig.RuntimeDirectoryMode == "0700";
assert limited.compute-pressure.serviceConfig.RuntimeDirectoryMode == "0750";
assert limited.compute-pressure.serviceConfig.Group == "compute-energy";
assert limited.compute-power-limit.serviceConfig.Group == "compute-energy";
assert limited.compute-power-limit.serviceConfig.CapabilityBoundingSet == "";
# Returning to sleep, and its polkit rule, are opt-in.
assert !(services ? compute-return) && !host.config.security.polkit.enable;
# A worker reboots for an update only if asked to, after an automatic upgrade.
assert !(services ? compute-reboot);
assert updated.services.nixos-upgrade.unitConfig.OnSuccess == [ "compute-reboot.service" ];
assert updated.services.nixos-upgrade.unitConfig.OnFailure == [ "compute-reboot.service" ];
assert nixpkgs.lib.hasSuffix
  "/bin/compute queue-reboot --system /nix/var/nix/profiles/system --after nixos-upgrade.service --deadline 4h --window 01:00-05:00"
  (updated.services.compute-reboot.serviceConfig.ExecCondition);
assert
  builtins.match ".*ramReserve=auto.*" host.config.environment.etc."compute/capacity".text != null;
assert nixpkgs.lib.hasInfix ''
  diskReserve=auto
  diskReserveAt=20480 /nix
  diskReserveAt=auto /srv/with space
'' host.config.environment.etc."compute/capacity".text;
assert
  builtins.match ".*\nhours=Mon-Thu,Sun 22:00-07:00;Sat 00:00-24:00\n.*"
    host.config.environment.etc."compute/capacity".text != null;
assert host.config.systemd.sockets.compute-offer.socketConfig.ListenStream == "/run/compute-offer";
assert services."compute-offer@".serviceConfig.User == "tester";
pkgs.runCommand "compute-module-check" { } ''
  mkdir "$out"
  cp ${units."compute-pressure.service".unit}/compute-pressure.service "$out/"
  cp ${units."compute-queue.path".unit}/compute-queue.path "$out/"
  cp ${units."compute-queue.service".unit}/compute-queue.service "$out/"
  cp ${units."compute.slice".unit}/compute.slice "$out/"
  cp ${updated.units."compute-reboot.service".unit}/compute-reboot.service "$out/"
''
