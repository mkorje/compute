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
        services.compute = {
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
assert services.compute-demo.serviceConfig.Nice == 19;
assert services.compute-demo.serviceConfig.Slice == "batch.slice";
assert services.compute-demo.wantedBy == [ "multi-user.target" ];
assert services.compute-manual.wantedBy == [ ];
assert slices.batch.sliceConfig.CPUWeight == "idle";
pkgs.runCommand "compute-module-check" { } ''
  mkdir "$out"
  cp ${units."compute-demo.service".unit}/compute-demo.service "$out/"
  cp ${units."batch.slice".unit}/batch.slice "$out/"
''
