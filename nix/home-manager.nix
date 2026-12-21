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
    host = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Default SSH host for managing jobs. Null uses the local machine.";
    };
  };
  config = lib.mkIf cfg.enable {
    home.packages = [ compute.packages.${pkgs.stdenv.hostPlatform.system}.default ];
    home.sessionVariables = lib.mkIf (cfg.host != null) { COMPUTE_HOST = cfg.host; };
  };
}
