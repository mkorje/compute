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
  # A key that runs only what ROLE may.
  gated =
    role: key:
    ''restrict,command="${lib.getExe' config.services.compute.package "compute"} ssh-gate ${role}" ${key}'';
in
{
  options.services.compute.scheduler = {
    enable = lib.mkEnableOption "durable compute scheduling";
    authorizedKeys = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = "Trusted client SSH public keys.";
    };
    eventKeys = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = "SSH public keys that can only read events and count jobs, for clients that follow either unattended.";
    };
    identityFile = mkOption {
      type = types.strMatching "/[^[:space:]]+";
      description = "Runtime private key for dispatch, kept outside the store. It is generated at boot if missing, then owned by compute-scheduler with mode 0400.";
    };
    identityType = mkOption {
      type = types.strMatching "[a-z0-9-]+";
      default = "ed25519";
      example = "mldsa44-ed25519";
      description = "ssh-keygen key type used to generate a missing identityFile.";
    };
    placement = mkOption {
      type = types.enum [
        "spread"
        "pack"
      ];
      default = "spread";
      description = "Whether to spread jobs over the workers or pack them onto few, which leaves others free for large jobs.";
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
              wake = mkOption {
                default = null;
                description = "Optional Wake-on-LAN target for this worker.";
                type = types.nullOr (
                  types.submodule {
                    options = {
                      mac = mkOption {
                        type = types.strMatching "([0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}";
                        example = "02:00:00:00:00:02";
                        description = "Ethernet MAC address of the worker's network card.";
                      };
                      broadcast = mkOption {
                        type = types.strMatching "([0-9]{1,3}\\.){3}[0-9]{1,3}";
                        example = "192.168.1.255";
                        description = "IPv4 broadcast address of the worker's network.";
                      };
                    };
                  }
                );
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
      # Client keys submit and manage jobs and transfer files, nothing else.
      openssh.authorizedKeys.keys =
        map (gated "scheduler") cfg.authorizedKeys ++ map (gated "events") cfg.eventKeys;
    };
    # Only the module's keys open this account. Commands run over SSH can
    # write to its home, where sshd would otherwise also look for keys.
    services.openssh.extraConfig = lib.mkAfter ''
      Match User ${user}
        AuthorizedKeysFile /etc/ssh/authorized_keys.d/%u
      Match all
    '';
    systemd.tmpfiles.rules = [
      "d ${state} 0700 ${user} - -"
      "d ${state}/pending 0700 ${user} - -"
      "d /run/compute-transfers 0755 root root -"
      "d /run/compute-transfers/scheduler 0755 ${user} - -"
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
    // lib.mapAttrs' (
      n: w: lib.nameValuePair "compute/wake/${n}" { text = "${w.wake.mac} ${w.wake.broadcast}\n"; }
    ) (lib.filterAttrs (_: w: w.wake != null) cfg.workers);
    systemd.timers.compute-dispatch = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "10s";
        OnUnitInactiveSec = "5s";
        AccuracySec = "1s";
      };
    };
    # Like sshd-keygen.service, create a missing key and keep it private.
    systemd.services.compute-dispatch-keygen = {
      description = "Generate the compute dispatch SSH key";
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script = ''
        key=${lib.escapeShellArg cfg.identityFile}
        dir=$(dirname "$key")
        mkdir -m 0755 -p "$dir"
        # chown and chmod follow symlinks, so nobody but root may be able to
        # swap the key or any directory above it.
        closed() {
          d=$1
          while :; do
            if [ "$(stat -c %u "$d")" != 0 ] \
              || { ! [ -h "$d" ] && [ -n "$(find "$d" -maxdepth 0 -perm /022)" ]; }; then
              echo "$d must belong to root and be writable only by root" >&2
              exit 1
            fi
            if [ "$d" = / ]; then
              break
            fi
            d=$(dirname "$d")
          done
        }
        closed "$dir"
        closed "$(realpath "$dir")"
        if ! [ -s "$key" ]; then
          if ! [ -h "$key" ]; then
            rm -f "$key"
          fi
          ${lib.getExe' pkgs.openssh "ssh-keygen"} -q -t ${cfg.identityType} -N "" \
            -C ${lib.escapeShellArg "${user}@${config.networking.hostName}"} -f "$key"
        fi
        chown ${user}:${user} "$key"
        chmod 0400 "$key"
      '';
    };
    systemd.services.compute-dispatch = {
      description = "Dispatch compute jobs and collect worker results";
      wants = [ "network-online.target" ];
      requires = [ "compute-dispatch-keygen.service" ];
      after = [
        "network-online.target"
        "compute-dispatch-keygen.service"
      ];
      path = [
        pkgs.rsync
        pkgs.openssh
        config.nix.package
      ];
      environment = {
        RSYNC_RSH = "ssh ${ssh}";
        NIX_SSHOPTS = ssh;
        COMPUTE_PLACEMENT = cfg.placement;
      };
      serviceConfig = {
        Type = "oneshot";
        User = user;
        ExecStart = "${lib.getExe' config.services.compute.package "compute"} dispatch";
        Nice = 19;
        IOSchedulingClass = "idle";
        NoNewPrivileges = true;
        UMask = "0077";
        # Dispatch needs its state, SSH, rsync and the Nix daemon socket.
        ProtectSystem = "strict";
        ReadWritePaths = [
          state
          "-/run/compute-transfers"
        ];
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectProc = "invisible";
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        CapabilityBoundingSet = "";
        RestrictAddressFamilies = [
          "AF_UNIX"
          "AF_INET"
          "AF_INET6"
        ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        SystemCallArchitectures = "native";
      };
    };
  };
}
