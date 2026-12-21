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
      example = "auto";
      description = ''
        Default SSH host for managing jobs. Null uses the local machine.
        Use auto to submit to the least busy of hosts and show all of them.
      '';
    };
    scheduler = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Default scheduler SSH alias for --wake and --wait-for-host.";
    };
    hosts = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "meness"
        "auseklis"
      ];
      description = "Workers to compare for --host auto and list for --host all, as SSH aliases or local.";
    };
  };
  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.host != "auto" || cfg.hosts != [ ];
        message = "programs.compute.host = \"auto\" needs programs.compute.hosts.";
      }
    ];
    home.packages = [ compute.packages.${pkgs.stdenv.hostPlatform.system}.default ];
    home.sessionVariables =
      lib.optionalAttrs (cfg.host != null) { COMPUTE_HOST = cfg.host; }
      // lib.optionalAttrs (cfg.scheduler != null) { COMPUTE_SCHEDULER = cfg.scheduler; }
      // lib.optionalAttrs (cfg.hosts != [ ]) { COMPUTE_HOSTS = lib.concatStringsSep " " cfg.hosts; };
  };
}
