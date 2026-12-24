{ compute }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.compute;
in
{
  options.programs.compute = {
    enable = lib.mkEnableOption "the compute client";
    scheduler = lib.mkOption {
      type = lib.types.strMatching "[a-zA-Z0-9_][a-zA-Z0-9_-]*";
      example = "compute-server";
      description = "SSH alias for the scheduler, configured in your SSH client.";
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ compute.packages.${pkgs.stdenv.hostPlatform.system}.default ];
    home.sessionVariables.COMPUTE_SCHEDULER = cfg.scheduler;
  };
}
