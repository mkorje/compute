{ compute }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.compute;
  inherit (lib) mkOption types;
  queueUser = cfg.queue.user;
  hasQueue = queueUser != null;
  queueDir = "/var/lib/compute-queue";
  workerConfig = {
    Slice = "batch.slice";
    RuntimeDirectory = "compute/%N";
    RuntimeDirectoryMode = "0700";
    Environment = [ "COMPUTE_RUNTIME=/run/compute/%N" ];
    ExecStop = "${lib.getExe' cfg.package "compute"} checkpoint-active";
    TimeoutStopSec = 75;
    Nice = 19;
    IOSchedulingClass = "idle";
    PrivateDevices = true;
    PrivateTmp = true;
    NoNewPrivileges = true;
    ProtectSystem = "strict";
    UMask = "0077";
  };
  jobType = types.submodule {
    options = {
      command = mkOption {
        type = types.nonEmptyListOf types.str;
        description = "Executable and arguments. Use a Nix store executable for reproducible jobs.";
      };
      interval = mkOption {
        type = types.ints.positive;
        default = 3600;
        description = "Seconds between DMTCP checkpoints.";
      };
      startAtBoot = mkOption {
        type = types.bool;
        default = true;
        description = "Start or recover this job at boot.";
      };
    };
  };

  jobService =
    name: job:
    let
      state = "compute-${name}";
      executable = lib.getExe' cfg.package "compute";
    in
    lib.nameValuePair state {
      description = "Checkpointed computation ${name}";
      wantedBy = lib.optional job.startAtBoot "multi-user.target";
      restartIfChanged = false;
      # nix-store registers garbage collector roots for the command.
      path = lib.optional config.nix.enable config.nix.package;
      serviceConfig = workerConfig // {
        User = "compute";
        StateDirectory = state;
        StateDirectoryMode = "0700";
        WorkingDirectory = "/var/lib/${state}";
        RemainAfterExit = true;
        ProtectHome = true;
      };
      script = ''
        export HOME="$STATE_DIRECTORY"
        export XDG_STATE_HOME="$STATE_DIRECTORY"
        job="$STATE_DIRECTORY/compute/jobs/${name}"
        if test -f "$job/finished"; then
          exit 0
        fi
        if test -d "$job"; then
          exec ${executable} local resume ${name}
        fi
        exec ${executable} local run ${name} --interval ${toString job.interval} -- ${lib.escapeShellArgs job.command}
      '';
    };
in
{
  options.services.compute = {
    enable = lib.mkEnableOption "low-priority checkpointed CPU jobs";
    package = mkOption {
      type = types.package;
      default = compute.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "compute.packages.<system>.default";
      description = "The compute CLI used by the worker.";
    };
    jobs = mkOption {
      type = types.attrsOf jobType;
      default = { };
      description = "Persistent jobs keyed by unique run name. Use a fresh name when changing a command.";
    };
    wakeTargets = mkOption {
      type = types.attrsOf (
        types.submodule {
          options = {
            mac = mkOption {
              type = types.strMatching "([0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}";
              description = "Ethernet address of the machine to wake.";
            };
            broadcast = mkOption {
              type = types.str;
              description = "IPv4 broadcast address of the target LAN.";
            };
          };
        }
      );
      default = { };
      description = "Named Wake-on-LAN targets accessible from this relay.";
    };
    queue.snapshotWork = lib.mkEnableOption "paired reflink snapshots for checkpointed queue jobs";
    queue.criu = lib.mkEnableOption ''
      CRIU checkpoints for queued jobs submitted with --criu, which also keep
      CUDA state. The queue service receives CAP_CHECKPOINT_RESTORE and
      CAP_SYS_PTRACE, and passes neither to jobs
    '';
    queue.gpu = lib.mkEnableOption "NVIDIA GPU access for queued jobs";
    queue.user = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Enable a private persistent queue for this unprivileged login user.";
    };
    memoryHigh = mkOption {
      type = types.str;
      default = "40%";
      description = "Memory pressure threshold shared by all batch jobs.";
    };
    memoryMax = mkOption {
      type = types.str;
      default = "50%";
      description = "Hard memory limit shared by all batch jobs.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion =
          !hasQueue
          || (builtins.hasAttr queueUser config.users.users && config.users.users.${queueUser}.isNormalUser);
        message = "services.compute.queue.user must name a normal NixOS user.";
      }
    ]
    ++ lib.mapAttrsToList (name: _: {
      assertion =
        name != "queue"
        && builtins.match "q-[0-9]{20}" name == null
        && builtins.match "[a-zA-Z0-9_-]+" name != null;
      message = "Invalid or reserved compute job name '${name}'. Use letters, digits, underscores and hyphens.";
    }) cfg.jobs;
    users.groups.compute = { };
    users.users.compute = {
      isSystemUser = true;
      group = "compute";
    };
    environment.etc = {
      "compute/jobs".text = lib.concatStringsSep "\n" (builtins.attrNames cfg.jobs);
    }
    // lib.mapAttrs' (
      name: target:
      assert lib.assertMsg (builtins.match "[a-zA-Z0-9_-]+" name != null) "Invalid wake target name";
      lib.nameValuePair "compute/wake/${name}" { text = "${target.mac} ${target.broadcast}"; }
    ) cfg.wakeTargets;
    environment.systemPackages = [ cfg.package ] ++ lib.optional hasQueue pkgs.rsync;
    systemd.slices.batch.sliceConfig = {
      CPUWeight = "idle";
      IOWeight = 1;
      MemoryHigh = cfg.memoryHigh;
      MemoryMax = cfg.memoryMax;
      MemorySwapMax = 0;
    };
    systemd.tmpfiles.rules = lib.optionals hasQueue [
      "d ${queueDir} 0700 ${queueUser} - -"
      "d ${queueDir}/pending 0700 ${queueUser} - -"
    ];
    systemd.paths.compute-queue = lib.mkIf hasQueue {
      wantedBy = [ "multi-user.target" ];
      after = [ "systemd-tmpfiles-setup.service" ];
      pathConfig.DirectoryNotEmpty = "${queueDir}/pending";
    };
    systemd.services =
      lib.mapAttrs' jobService cfg.jobs
      // lib.optionalAttrs hasQueue {
        compute-queue = {
          description = "Drain the persistent compute queue";
          restartIfChanged = false;
          serviceConfig =
            workerConfig
            // {
              User = queueUser;
              WorkingDirectory = queueDir;
              ReadWritePaths = [ queueDir ];
              ProtectHome = "read-only";
              ExecStart = "${lib.getExe' cfg.package "compute"} queue-drain";
              Environment =
                workerConfig.Environment
                ++ [
                  "PATH=${lib.optionalString cfg.queue.criu "${pkgs.criu}/bin:"}/run/current-system/sw/bin"
                ]
                ++ lib.optional cfg.queue.snapshotWork "COMPUTE_SNAPSHOT_WORK=1"
                # Saving GPU memory can take minutes. Stay inside TimeoutStopSec.
                ++ lib.optional cfg.queue.criu "COMPUTE_STOP_TIMEOUT=540";
            }
            // lib.optionalAttrs cfg.queue.criu {
              # compute passes these to CRIU alone. Without CAP_SYS_PTRACE,
              # Yama lets CRIU dump only its own descendants.
              AmbientCapabilities = [
                "CAP_CHECKPOINT_RESTORE"
                "CAP_SYS_PTRACE"
              ];
              CapabilityBoundingSet = [
                "CAP_CHECKPOINT_RESTORE"
                "CAP_SYS_PTRACE"
              ];
              TimeoutStopSec = 600;
            }
            // lib.optionalAttrs (cfg.queue.criu || cfg.queue.gpu) {
              # PrivateDevices also adds a seccomp filter, and CRIU needs
              # CAP_SYS_ADMIN to suspend one. The device policy alone still
              # allows only the standard pseudo devices.
              PrivateDevices = false;
              DevicePolicy = "closed";
              DeviceAllow = lib.optionals cfg.queue.gpu (
                map (class: "char-${class} rw") [
                  "nvidia"
                  "nvidiactl"
                  "nvidia-modeset"
                  "nvidia-uvm"
                  "nvidia-caps"
                ]
              );
            };
        };
      };
  };
}
