{ compute }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.programs.compute;
  hub = cfg.scheduler;
  alias = "compute-scheduler";
  known = pkgs.writeText "compute-scheduler-known-hosts" "${alias} ${hub.publicKey}\n";
in
{
  options.programs.compute = {
    enable = lib.mkEnableOption "the compute client";
    scheduler = {
      hostName = mkOption { type = types.str; };
      publicKey = mkOption {
        type = types.singleLineStr;
        description = "Scheduler SSH host public key.";
      };
      identityFile = mkOption {
        type = types.str;
        description = "Path to the client's SSH identity.";
      };
      port = mkOption {
        type = types.port;
        default = 22;
      };
      user = mkOption {
        type = types.str;
        default = "compute-scheduler";
      };
    };
  };
  config = lib.mkIf cfg.enable {
    home.packages = [ compute.packages.${pkgs.stdenv.hostPlatform.system}.default ];
    home.sessionVariables.COMPUTE_SCHEDULER = alias;
    programs.ssh.enable = true;
    programs.ssh.settings.${alias} = {
      HostName = hub.hostName;
      User = hub.user;
      Port = hub.port;
      IdentityFile = hub.identityFile;
      HostKeyAlias = alias;
      UserKnownHostsFile = toString known;
      GlobalKnownHostsFile = "none";
      StrictHostKeyChecking = "yes";
      IdentitiesOnly = true;
    };
  };
}
