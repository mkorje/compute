{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.services.compute.scheduler;
  user = "compute-scheduler";
  state = "/var/lib/compute-scheduler";
  names = builtins.attrNames cfg.workers;
  known = pkgs.writeText "compute-known-hosts" (
    lib.concatMapStrings (n: "${n} ${cfg.workers.${n}.publicKey}\n") names
  );
  ssh = "-F /etc/compute/ssh_config";
in
{
  options.services.compute.scheduler = {
    enable = lib.mkEnableOption "durable compute scheduling";
    authorizedKeys = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = "Trusted client SSH public keys.";
    };
    identityFile = mkOption {
      type = types.strMatching "/[^[:space:]]+";
      description = "Runtime private key readable only by compute-scheduler.";
    };
    workers = mkOption {
      default = { };
      type = types.attrsOf (
        types.submodule (
          { name, ... }: {
            options = {
              hostName = mkOption {
                type = types.strMatching "[a-zA-Z0-9_.:-]+";
                default = name;
              };
              local = lib.mkEnableOption "loopback SSH to the separate worker account";
              user = mkOption {
                type = types.strMatching "[a-zA-Z0-9_-]+";
                default = "compute-worker";
              };
              port = mkOption {
                type = types.port;
                default = 22;
              };
              publicKey = mkOption {
                type = types.singleLineStr;
                description = "Pinned SSH server public key.";
              };
              wakeFile = mkOption {
                type = types.nullOr types.str;
                default = null;
                description = "Runtime file containing the MAC and broadcast address separated by a space.";
              };
            };
          }
        )
      );
    };
  };
  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion =
          names != [ ]
          && lib.all (
            n:
            builtins.match "[a-zA-Z0-9_][a-zA-Z0-9_-]*" n != null
            && !(builtins.elem n [
              "auto"
              "all"
            ])
          ) names;
        message = "Configure at least one named compute worker. auto and all are reserved.";
      }
      {
        assertion = lib.all (n: !cfg.workers.${n}.local || config.services.compute.worker.enable) names;
        message = "A local compute target requires worker.enable.";
      }
    ];
    users.groups.${user} = { };
    users.users.${user} = {
      isSystemUser = true;
      group = user;
      home = "/var/lib/compute-scheduler-home";
      createHome = true;
      homeMode = "0700";
      shell = pkgs.bashInteractive;
      openssh.authorizedKeys.keys = map (k: "restrict ${k}") cfg.authorizedKeys;
    };
    systemd.tmpfiles.rules = [
      "d ${state} 0700 ${user} - -"
      "d ${state}/pending 0700 ${user} - -"
    ];
    environment.etc = {
      "compute/workers".text = lib.concatStringsSep " " names;
      "compute/ssh_config".text = ''
        Host *
          IdentityFile ${cfg.identityFile}
          IdentitiesOnly yes
          UserKnownHostsFile ${known}
          GlobalKnownHostsFile none
          StrictHostKeyChecking yes
          BatchMode yes
          ConnectTimeout 5
          ServerAliveInterval 15
          ServerAliveCountMax 3
      ''
      + lib.concatMapStrings (
        n:
        let
          w = cfg.workers.${n};
        in
        ''
          Host ${n}
            HostName ${if w.local then "127.0.0.1" else w.hostName}
            HostKeyAlias ${n}
            User ${w.user}
            Port ${toString w.port}
        ''
      ) names;
    }
    // lib.mapAttrs' (n: w: lib.nameValuePair "compute/wake/${n}" { source = w.wakeFile; }) (
      lib.filterAttrs (_: w: w.wakeFile != null) cfg.workers
    );
    systemd.timers.compute-dispatch = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "10s";
        OnUnitInactiveSec = "5s";
        AccuracySec = "1s";
      };
    };
    systemd.services.compute-dispatch = {
      description = "Dispatch compute jobs and collect worker results";
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      path = [
        pkgs.rsync
        pkgs.openssh
        config.nix.package
      ];
      environment = {
        RSYNC_RSH = "ssh ${ssh}";
        NIX_SSHOPTS = ssh;
      };
      serviceConfig = {
        Type = "oneshot";
        User = user;
        ExecStart = "${lib.getExe' config.services.compute.package "compute"} dispatch";
        Nice = 19;
        IOSchedulingClass = "idle";
        NoNewPrivileges = true;
        UMask = "0077";
      };
    };
  };
}
