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
  policy = cfg.queue.automatic;
  gpuMonitor = policy.gpu.enable;
  gpuLimit =
    description:
    mkOption {
      type = types.nullOr types.ints.positive;
      default = null;
      inherit description;
    };
  pressureLimit =
    resource:
    mkOption {
      type = types.nullOr (types.ints.between 1 100);
      default = null;
      description = "Pause at this percentage of ${resource} stalls averaged over 10 seconds.";
    };
  slots = [
    "compute-queue"
  ]
  ++ builtins.genList (i: "compute-slot-${toString (i + 2)}") (cfg.queue.parallelism - 1)
  ++ lib.optional cfg.queue.gpu "compute-gpu";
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
    signingKeyFile = mkOption {
      type = types.nullOr (types.strMatching "/.*");
      default = null;
      description = "Runtime path to a root-only Nix signing key for locally built outputs. Never put the secret in the store.";
    };
    trustedPublicKeys = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = "Additional public keys trusted by this machine's Nix daemon for imported closures.";
    };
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
    queue.automatic = {
      enable = lib.mkEnableOption "pausing background jobs during foreground contention";
      mode = mkOption {
        type = types.enum [
          "background"
          "unlimited"
          "quiet"
          "idle-only"
          "disabled"
        ];
        default = "background";
        description = "Initial mode until a compute mode override is set.";
      };
      busy = mkOption {
        type = types.ints.between 1 100;
        default = 50;
        description = "Throttle when user.slice consumes this percentage of CPU capacity.";
      };
      maxCpuTempC = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = "Checkpoint and pause at this CPU sensor temperature or if no supported sensor is readable.";
      };
      reserveMemoryMiB = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = "Pause when available system memory falls below this many MiB.";
      };
      cpu = pressureLimit "user.slice CPU";
      io = pressureLimit "user.slice I/O";
      memory = pressureLimit "system memory";
      gpu = {
        enable = lib.mkEnableOption "NVIDIA device zero telemetry and foreground GPU detection";
        externalPercent = gpuLimit "Park queued GPU work at this combined external SM utilisation percentage.";
        videoPercent = gpuLimit "Park queued GPU work at this combined external encoder and decoder utilisation percentage.";
        reserveMiB = gpuLimit "Leave this much free VRAM for other applications.";
        maxWatts = gpuLimit "Park the GPU workload at this measured device power draw.";
        maxTempC = gpuLimit "Checkpoint and pause the queue at this measured GPU temperature.";
      };
      gpuProcesses = mkOption {
        type = types.listOf (types.strMatching "[a-zA-Z0-9._+-]{1,15}");
        default = [ ];
        description = "Exact Linux task names in user.slice that request an in-memory GPU pause.";
      };
      cooldown = mkOption {
        type = types.ints.unsigned;
        default = 30;
        description = "Seconds of continuous quiet before automatic resume.";
      };
    };
    scheduler.workers = mkOption {
      type = types.listOf (types.strMatching "[a-zA-Z0-9_][a-zA-Z0-9_-]*");
      default = [ ];
      example = [
        "local"
        "auseklis"
      ];
      description = "Allowed worker SSH aliases. Nonempty enables a durable scheduler for queue.user.";
    };
    queue.retention = mkOption {
      type = types.nullOr (types.strMatching "[1-9][0-9]*[smhd]");
      default = null;
      example = "30d";
      description = "Remove terminal jobs and their outputs older than this age daily. Null keeps them.";
    };
    queue.parallelism = mkOption {
      type = types.ints.between 1 64;
      default = 1;
      description = "Concurrent CPU jobs with explicit CPU and RAM requests.";
    };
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
    nix.settings =
      lib.optionalAttrs (cfg.signingKeyFile != null) {
        secret-key-files = [ cfg.signingKeyFile ];
      }
      // lib.optionalAttrs (cfg.trustedPublicKeys != [ ]) {
        trusted-public-keys = cfg.trustedPublicKeys;
      };
    assertions = [
      {
        assertion = !gpuMonitor || (policy.enable && cfg.queue.gpu);
        message = "GPU telemetry requires queue.automatic.enable and queue.gpu.";
      }
      {
        assertion =
          gpuMonitor
          || lib.all (v: v == null) [
            policy.gpu.externalPercent
            policy.gpu.videoPercent
            policy.gpu.reserveMiB
            policy.gpu.maxWatts
            policy.gpu.maxTempC
          ];
        message = "Enable queue.automatic.gpu.enable before setting GPU thresholds.";
      }
      {
        assertion =
          cfg.scheduler.workers == [ ]
          || (hasQueue && lib.all (n: n != "auto" && n != "all") cfg.scheduler.workers);
        message = "Configure a queue user and concrete worker aliases for the scheduler.";
      }
      {
        assertion = !policy.enable || hasQueue;
        message = "Automatic resource management requires a queue user.";
      }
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
      "compute/workers" = lib.mkIf (cfg.scheduler.workers != [ ]) {
        text = lib.concatStringsSep " " cfg.scheduler.workers;
      };
      "compute/capacity".text = ''
        vramReserve=${toString policy.gpu.reserveMiB}
        ramReserve=${lib.optionalString policy.enable (toString policy.reserveMemoryMiB)}
        automatic=${if policy.enable then "1" else "0"}
        mode=${policy.mode}
        gpu=${if cfg.queue.gpu then "1" else "0"}
        criu=${if cfg.queue.criu then "1" else "0"}
        memoryMax=${cfg.memoryMax}
      '';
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
    systemd.paths = lib.mkIf hasQueue (
      lib.genAttrs slots (_: {
        wantedBy = [ "multi-user.target" ];
        after = [ "systemd-tmpfiles-setup.service" ];
        pathConfig.DirectoryNotEmpty = "${queueDir}/pending";
      })
    );
    systemd.timers.compute-dispatch = lib.mkIf (cfg.scheduler.workers != [ ]) {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "30s";
        OnUnitInactiveSec = "15s";
        AccuracySec = "1s";
      };
    };
    systemd.services =
      lib.mapAttrs' jobService cfg.jobs
      // lib.optionalAttrs (hasQueue && cfg.queue.retention != null) {
        compute-retention = {
          startAt = "daily";
          serviceConfig = {
            Type = "oneshot";
            User = queueUser;
            ExecStart = "${lib.getExe' cfg.package "compute"} --host local clean --older-than ${cfg.queue.retention}";
            ProtectSystem = "strict";
            ReadWritePaths = [ queueDir ];
            ProtectHome = true;
          };
        };
      }
      // lib.optionalAttrs (cfg.scheduler.workers != [ ]) {
        compute-dispatch = {
          description = "Dispatch held compute jobs and collect completed work";
          wants = [ "network-online.target" ];
          after = [ "network-online.target" ];
          path = [
            pkgs.rsync
            pkgs.openssh
            config.nix.package
          ];
          environment = {
            RSYNC_RSH = "ssh -o BatchMode=yes -o ConnectTimeout=5";
            NIX_SSHOPTS = "-o BatchMode=yes -o ConnectTimeout=5";
          };
          serviceConfig = {
            Type = "oneshot";
            User = queueUser;
            ExecStart = "${lib.getExe' cfg.package "compute"} dispatch";
            Nice = 19;
            IOSchedulingClass = "idle";
            NoNewPrivileges = true;
            UMask = "0077";
          };
        };
      }
      // lib.optionalAttrs policy.enable {
        compute-pressure = {
          description = "Pause compute jobs for foreground workloads";
          wantedBy = [ "multi-user.target" ];
          before = map (name: "${name}.service") slots;
          path = [
            config.systemd.package
            pkgs.coreutils
          ];
          environment = {
            COMPUTE_COOLDOWN = toString policy.cooldown;
            COMPUTE_BUSY = toString policy.busy;
          }
          // lib.optionalAttrs gpuMonitor { COMPUTE_GPU_MONITOR = "1"; }
          // lib.filterAttrs (_: value: value != "") {
            COMPUTE_GPU_TEMP = toString policy.gpu.maxTempC;
            COMPUTE_GPU_POWER = toString policy.gpu.maxWatts;
            COMPUTE_VRAM_MIB = toString policy.gpu.reserveMiB;
            COMPUTE_EXTERNAL_GPU = toString policy.gpu.externalPercent;
            COMPUTE_EXTERNAL_VIDEO = toString policy.gpu.videoPercent;
          }
          // lib.optionalAttrs (policy.maxCpuTempC != null) {
            COMPUTE_CPU_TEMP = toString policy.maxCpuTempC;
          }
          // lib.optionalAttrs (policy.reserveMemoryMiB != null) {
            COMPUTE_RESERVE_MIB = toString policy.reserveMemoryMiB;
          }
          // lib.optionalAttrs (policy.cpu != null) { COMPUTE_CPU_PRESSURE = toString policy.cpu; }
          // lib.optionalAttrs (policy.io != null) { COMPUTE_IO_PRESSURE = toString policy.io; }
          // lib.optionalAttrs (policy.memory != null) { COMPUTE_MEMORY_PRESSURE = toString policy.memory; };
          serviceConfig = {
            User = queueUser;
            RuntimeDirectory = "compute-pressure";
            RuntimeDirectoryMode = "0700";
            ExecStart = "${lib.getExe' cfg.package "compute"} monitor-pressure ${lib.escapeShellArgs policy.gpuProcesses}";
            Restart = "on-failure";
            NoNewPrivileges = true;
            PrivateDevices = !gpuMonitor;
            DevicePolicy = "closed";
            DeviceAllow = lib.optionals gpuMonitor [
              "/dev/nvidia0 rw"
              "/dev/nvidiactl rw"
            ];
            ProtectSystem = "strict";
            ProtectHome = true;
          };
        };
      }
      // lib.optionalAttrs hasQueue (
        lib.genAttrs slots (
          name:
          let
            gpu = name == "compute-gpu";
          in
          {
            description = "Drain the persistent compute queue";
            restartIfChanged = false;
            serviceConfig =
              workerConfig
              // {
                User = queueUser;
                WorkingDirectory = queueDir;
                Delegate = "memory cpu";
                DelegateSubgroup = "supervisor";
                OOMPolicy = "continue";
                ReadWritePaths = [ queueDir ];
                ProtectHome = "read-only";
                ExecStart = "${lib.getExe' cfg.package "compute"} queue-drain";
                Environment =
                  workerConfig.Environment
                  ++ [
                    "COMPUTE_DELEGATED=1"
                    "COMPUTE_SLOT=${if gpu then "gpu" else "cpu"}"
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
              // lib.optionalAttrs (cfg.queue.criu || gpu) {
                # PrivateDevices also adds a seccomp filter, and CRIU needs
                # CAP_SYS_ADMIN to suspend one. The device policy alone still
                # allows only the standard pseudo devices.
                PrivateDevices = false;
                DevicePolicy = "closed";
                DeviceAllow = lib.optionals gpu [
                  "/dev/nvidia0 rw"
                  "/dev/nvidiactl rw"
                  "/dev/nvidia-uvm rw"
                  "/dev/nvidia-uvm-tools rw"
                  "/dev/nvidia-modeset rw"
                  "char-nvidia-caps rw"
                ];
              };
          }
        )
      );
  };
}
