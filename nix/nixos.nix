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
  queueUser = cfg.worker.user;
  hasQueue = cfg.worker.enable;
  policy = cfg.worker.automatic;
  gpuMonitor = policy.gpu.enable;
  gpuLimit =
    default: description:
    mkOption {
      type = types.nullOr types.ints.positive;
      inherit default description;
    };
  pressureLimit =
    resource: default:
    mkOption {
      type = types.nullOr (types.ints.between 1 100);
      inherit default;
      description = "Pause when ${resource} stalls any top-level cgroup outside compute.slice for this percentage of the last 10 seconds. Null disables the check.";
    };
  # A window such as "Mon-Fri 22:00-07:00", as src/hours.rs reads it.
  hoursType =
    let
      day = "(Mon|Tue|Wed|Thu|Fri|Sat|Sun)";
      days = "${day}(-${day})?";
      time = "([01][0-9]|2[0-3]):[0-5][0-9]";
    in
    types.strMatching "(${days}(,${days})* )?${time}-(${time}|24:00)";
  # With the monitor, compute may fill most of RAM: it keeps a reserve free,
  # pauses under pressure, and the OOM killer takes its jobs first.
  automaticMemory = hasQueue && policy.enable;
  slots = [
    "compute-queue"
  ]
  ++ builtins.genList (i: "compute-slot-${toString (i + 2)}") (cfg.worker.maxJobs - 1)
  ++ lib.optional cfg.worker.gpu.enable "compute-gpu";
  reclaim = user: dir: verb: {
    startAt = "*:0/5";
    serviceConfig = {
      Type = "oneshot";
      User = user;
      ExecStart = "${lib.getExe' cfg.package "compute"} ${verb}-reclaim";
      ProtectSystem = "strict";
      ProtectHome = true;
      PrivateNetwork = true;
      NoNewPrivileges = true;
      ReadWritePaths = [ dir ];
      Nice = 19;
      IOSchedulingClass = "idle";
    };
  };
  margin = mib: if mib == null then "auto" else toString mib;
  quota = cfg.worker.storage.quota;
  returning = hasQueue && cfg.worker.returnToSleep.enable;
  powerDir = "/var/lib/compute-power";
  rebooting = hasQueue && cfg.worker.rebootForUpdates.enable;
  limited = hasQueue && quota != null;
  queueDir = "/var/lib/compute-queue";
  pressureDir = "/run/compute-pressure";
  # Worker services' root directories, where systemd creates mount points.
  rootDir = "/run/compute-root";
  # Each role claims disk space for its transfers in a directory below this.
  transfersDir = "/run/compute-transfers";
  workerConfig = {
    Slice = "compute.slice";
    RuntimeDirectory = "compute/%N";
    RuntimeDirectoryMode = "0700";
    Environment = [ "COMPUTE_RUNTIME=/run/compute/%N" ];
    ExecStop = "${lib.getExe' cfg.package "compute"} checkpoint-active";
    TimeoutStopSec = 75;
    Nice = 19;
    # If memory runs out anyway, the kernel kills compute's jobs first.
    OOMScoreAdjust = 1000;
    IOSchedulingClass = "idle";
    PrivateDevices = true;
    PrivateTmp = true;
    NoNewPrivileges = true;
    ProtectSystem = "strict";
    UMask = "0077";
  };
in
{
  imports = [
    ./scheduler.nix
    (lib.mkRenamedOptionModule
      [ "services" "compute" "worker" "parallelism" ]
      [ "services" "compute" "worker" "maxJobs" ]
    )
  ];
  options.services.compute = {
    package = mkOption {
      type = types.package;
      default = compute.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "compute.packages.<system>.default";
      description = "The compute CLI used by the worker.";
    };
    worker.snapshotWork = mkOption {
      type = types.bool;
      default = true;
      description = "Pair checkpoint images with workspace snapshots.";
    };
    worker.criu.enable = lib.mkEnableOption ''
      CRIU checkpoints for queued jobs submitted with --criu, which also keep
      CUDA state. The queue service receives CAP_CHECKPOINT_RESTORE and
      CAP_SYS_PTRACE, which only compute-keeper and the CRIU it runs hold,
      and CAP_SYS_ADMIN and CAP_SYS_TIME, which only compute-keeper holds
      to continue a restored job's clocks
    '';
    worker.automatic = {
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
      hours = mkOption {
        type = types.listOf hoursType;
        default = [ ];
        example = [
          "Mon-Fri 22:00-07:00"
          "Sat,Sun 00:00-24:00"
        ];
        description = ''
          Windows in which this worker runs jobs, by its own clock and
          `time.timeZone`. A window that ends no later than it starts ends on
          the next day, and its days say when it starts. Outside them the
          worker pauses its queue, except in unlimited mode. Without any, it
          runs jobs at all hours.
        '';
      };
      busy = mkOption {
        type = types.ints.between 1 100;
        default = 50;
        description = "Throttle when everything outside compute.slice consumes this percentage of CPU capacity.";
      };
      maxCpuTempC = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = "Checkpoint and pause at this CPU sensor temperature or if no supported sensor is readable.";
      };
      minBatteryPercent = mkOption {
        type = types.nullOr (types.ints.between 1 100);
        default = null;
        description = ''
          Checkpoint and pause on battery power once less charge than this is
          left, until mains power is back or the battery was charged. At 100,
          jobs run only on mains power. Null ignores the battery.
        '';
      };
      maxCpuWatts = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = ''
          Limit each CPU package to this power while jobs run and no other
          work needs the CPU, through the kernel's powercap interface. A
          small root service sets it and restores the machine's own limits
          afterwards. Null leaves them alone.
        '';
      };
      reserveCpuPercent = mkOption {
        type = types.ints.between 0 100;
        default = 10;
        description = ''
          Share of all cores that further jobs leave for everything outside
          compute. A job beyond the first starts only when its CPUs fit
          beside this reserve and the CPUs other work has recently used.
        '';
      };
      reserveMemoryMiB = mkOption {
        type = types.nullOr types.ints.unsigned;
        default = null;
        description = ''
          RAM to leave for everything outside compute. Admission keeps it
          free and the monitor pauses when available memory falls below it.
          Null uses a tenth of RAM, at least 512 MiB and at most 8 GiB.
          Zero disables the reserve.
        '';
      };
      cpu = pressureLimit "CPU" 40;
      io = pressureLimit "I/O" 15;
      memory = pressureLimit "memory" 5;
      gpu = {
        enable = mkOption {
          type = types.bool;
          default = policy.enable && cfg.worker.gpu.enable;
          defaultText = lib.literalExpression "worker.automatic.enable && worker.gpu.enable";
          description = "NVIDIA device zero telemetry and foreground GPU detection.";
        };
        externalPercent = gpuLimit 30 "Park queued GPU work when other processes use this SM percentage, averaged over five samples and reached in at least two of them.";
        videoPercent = gpuLimit 30 "Park queued GPU work when other processes use this encoder and decoder percentage, averaged over five samples and reached in at least two of them.";
        reserveMiB = gpuLimit null "Leave this much free VRAM for other applications. Null uses a tenth of VRAM, at least 512 MiB and at most 2 GiB.";
        maxLossMinutes = gpuLimit 10 "When GPU work has to park but host memory cannot take its VRAM, stop a CRIU job whose last checkpoint is newer than this, which loses its work since. Null leaves its state on the device.";
        maxWatts = gpuLimit null "Park the GPU workload at this measured device power draw.";
        maxTempC = gpuLimit null "Checkpoint and pause the queue at this measured GPU temperature.";
      };
      gpuProcesses = mkOption {
        type = types.listOf (types.strMatching "[a-zA-Z0-9._+-]{1,15}");
        default = [ ];
        description = "Exact Linux task names outside compute.slice that request an in-memory GPU pause.";
      };
      cooldown = mkOption {
        type = types.ints.unsigned;
        default = 30;
        description = "Seconds of continuous quiet before automatic resume.";
      };
    };
    worker.storage.quota = mkOption {
      default = null;
      type = types.nullOr (
        types.submodule {
          options = {
            group = mkOption {
              type = types.strMatching "1/[1-9][0-9]*";
              description = "Existing dedicated parent qgroup containing the queue subvolume.";
            };
            limitMiB = mkOption {
              type = types.ints.positive;
              description = "Referenced byte limit in MiB for the queue and native snapshots.";
            };
          };
        }
      );
      description = "Set a persistent limit on an administrator-provisioned Btrfs quota group. Never enables quotas.";
    };
    worker.storage.backend = mkOption {
      type = types.enum [
        "auto"
        "copy"
        "reflink"
        "btrfs"
      ];
      default = "auto";
      description = "Automatic selection tries Btrfs, reflinks, then checked copies. Btrfs requires user_subvol_rm_allowed on the queue filesystem.";
    };
    storage.reserveMiB = mkOption {
      type = types.nullOr types.ints.unsigned;
      default = null;
      description = "Free space to leave on each destination filesystem. Null reserves 5% (64 MiB to 8 GiB), zero disables the margin.";
    };
    storage.reserveMiBAt = mkOption {
      type = types.attrsOf (types.nullOr types.ints.unsigned);
      default = { };
      example = {
        "/nix" = 20480;
      };
      description = "Margins for particular directories in place of storage.reserveMiB. Each covers everything below its directory, except what lies in a deeper one listed here. Name directories as compute uses them, such as /nix or /var/lib/compute-queue, not the volume that is bind-mounted there. A margin holds back only what compute writes below its directory, so directories on one filesystem should share it.";
    };
    worker.retention = mkOption {
      type = types.nullOr (types.strMatching "[1-9][0-9]*[smhd]");
      default = null;
      example = "30d";
      description = "Remove terminal jobs and their outputs older than this age daily. Null keeps them.";
    };
    worker.maxJobs = mkOption {
      type = types.ints.between 1 128;
      default = 16;
      description = ''
        The most CPU jobs that may run at once, each in its own service.
        A host starts no more of these services than it has CPUs.
        Admission decides how many actually run: a job runs alone until its
        requests or earlier runs tell its size, and with the automatic policy further jobs
        start only beside other work and the CPU reserve.
      '';
    };
    worker.gpu.enable = lib.mkEnableOption "NVIDIA GPU access for queued jobs";
    worker.network.enable = lib.mkEnableOption ''
      network access for queued jobs. Otherwise each worker service has a
      private network namespace with only a loopback interface, so jobs can
      reach neither other hosts nor services listening on this one'';
    worker.enable = lib.mkEnableOption "the persistent worker queue";
    worker.returnToSleep = {
      enable = lib.mkEnableOption ''
        returning this worker to the power state it left after compute wakes
        it, once its queue has stayed idle for that state's cooldown and
        nobody has logged in or become active. Local sessions must also be
        idle or locked, so a desktop needs a session that reports either to
        logind'';
      sleep = mkOption {
        type = types.ints.positive;
        default = 600;
        description = "Seconds without work before a return to suspend, suspend-then-hibernate or hybrid-sleep.";
      };
      hibernate = mkOption {
        type = types.ints.positive;
        default = 1800;
        description = "Seconds without work before a return to hibernation.";
      };
      poweroff = mkOption {
        type = types.ints.positive;
        default = 3600;
        description = "Seconds without work before powering off again.";
      };
    };
    worker.rebootForUpdates = {
      enable = lib.mkEnableOption ''
        rebooting this worker when an installed update needs it. The worker
        first stops starting jobs and waits for those that a reboot would
        lose. The shutdown checkpoints the others, which resume after the
        boot. nixos-upgrade.service starts this if system.autoUpgrade is
        enabled, and any other update tool can start compute-reboot.service'';
      deadline = mkOption {
        type = types.nullOr (types.strMatching "[1-9][0-9]*[smhd]");
        default = null;
        example = "4h";
        description = ''
          Reboot after waiting this long, even if that ends jobs without
          checkpoints. Null waits for as long as they take.
        '';
      };
    };
    worker.readablePaths = mkOption {
      type = types.listOf (types.strMatching "/.*");
      default = [ ];
      example = [ "/srv/datasets" ];
      description = ''
        Host paths that queued jobs may read. Jobs start from an empty root
        directory with only the Nix store, /etc, the system profile, /bin,
        /usr/bin and their own queue, so everything else, including home
        directories and the Nix daemon's socket, is absent. Missing paths
        are ignored. Symlinks are resolved on the host, so a symlink inside
        a listed path still leads nowhere unless its target is listed too.
      '';
    };
    worker.user = mkOption {
      type = types.str;
      default = "compute-worker";
    };
    worker.createUser = mkOption {
      type = types.bool;
      default = true;
    };
    worker.authorizedKeys = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = "Scheduler SSH public keys.";
    };
    memoryHigh = mkOption {
      type = types.str;
      default = if automaticMemory then "80%" else "40%";
      defaultText = lib.literalExpression ''if worker.automatic.enable then "80%" else "40%"'';
      description = "Memory pressure threshold shared by all compute jobs in compute.slice.";
    };
    memoryMax = mkOption {
      type = types.str;
      default = if automaticMemory then "90%" else "50%";
      defaultText = lib.literalExpression ''if worker.automatic.enable then "90%" else "50%"'';
      description = "Hard memory limit shared by all compute jobs in compute.slice.";
    };
  };

  config = lib.mkIf (cfg.scheduler.enable || hasQueue) {
    assertions = [
      {
        assertion = !gpuMonitor || (policy.enable && cfg.worker.gpu.enable);
        message = "GPU telemetry requires worker.automatic.enable and worker.gpu.";
      }
      {
        assertion = !policy.enable || hasQueue;
        message = "Automatic resource management requires a queue user.";
      }
      {
        assertion = policy.hours == [ ] || policy.enable;
        message = "worker.automatic.hours requires worker.automatic.enable.";
      }
      {
        assertion = policy.minBatteryPercent == null || policy.enable;
        message = "worker.automatic.minBatteryPercent requires worker.automatic.enable.";
      }
      {
        assertion = policy.maxCpuWatts == null || policy.enable;
        message = "worker.automatic.maxCpuWatts requires worker.automatic.enable.";
      }
      {
        assertion = !cfg.worker.returnToSleep.enable || hasQueue;
        message = "worker.returnToSleep requires worker.enable.";
      }
      {
        assertion = !cfg.worker.rebootForUpdates.enable || hasQueue;
        message = "worker.rebootForUpdates requires worker.enable.";
      }
      {
        assertion =
          !rebooting || !config.system.autoUpgrade.enable || !config.system.autoUpgrade.allowReboot;
        message = "worker.rebootForUpdates reboots for system.autoUpgrade itself, so turn off its allowReboot.";
      }
      {
        assertion =
          !hasQueue
          || (
            queueUser != "root"
            && queueUser != "compute-scheduler"
            && builtins.hasAttr queueUser config.users.users
          );
        message = "Use an unprivileged, separate worker account.";
      }
      {
        assertion = lib.all (dir: builtins.match "/[^\n]*" dir != null) (
          builtins.attrNames cfg.storage.reserveMiBAt
        );
        message = "storage.reserveMiBAt takes absolute paths.";
      }
    ];
    environment.etc = {
      # systemd-sleep runs this as root around every sleep.
      "systemd/system-sleep/compute" = lib.mkIf returning {
        source = pkgs.writeShellScript "compute-sleep" ''
          exec ${lib.getExe' cfg.package "compute"} power-record "$1" "$2"
        '';
      };
      "compute/capacity".text = ''
        qgroup=${if limited then quota.group else ""}
        diskBackend=${cfg.worker.storage.backend}
        diskReserve=${margin cfg.storage.reserveMiB}
        ${lib.concatStrings (
          lib.mapAttrsToList (dir: mib: "diskReserveAt=${margin mib} ${dir}\n") cfg.storage.reserveMiBAt
        )}
        vramReserve=${
          if policy.gpu.reserveMiB != null then
            toString policy.gpu.reserveMiB
          else if gpuMonitor then
            "auto"
          else
            "0"
        }
        gpuMaxLoss=${toString policy.gpu.maxLossMinutes}
        ramReserve=${
          if !policy.enable then
            "0"
          else if policy.reserveMemoryMiB == null then
            "auto"
          else
            toString policy.reserveMemoryMiB
        }
        automatic=${if policy.enable then "1" else "0"}
        cpuReserve=${toString policy.reserveCpuPercent}
        maxJobs=${toString cfg.worker.maxJobs}
        mode=${policy.mode}
        hours=${lib.concatStringsSep ";" policy.hours}
        gpu=${if cfg.worker.gpu.enable then "1" else "0"}
        criu=${if cfg.worker.criu.enable then "1" else "0"}
        memoryHigh=${cfg.memoryHigh}
        memoryMax=${cfg.memoryMax}
      '';
    };
    # Only the module's keys open the dedicated account. Jobs and SSH
    # commands can write to its home, where sshd would also look for keys.
    services.openssh.extraConfig = lib.mkIf (hasQueue && cfg.worker.createUser) (
      lib.mkAfter ''
        Match User ${queueUser}
          AuthorizedKeysFile /etc/ssh/authorized_keys.d/%u
        Match all
      ''
    );
    users.groups.${queueUser} = lib.mkIf (hasQueue && cfg.worker.createUser) { };
    users.groups.compute-energy = lib.mkIf policy.enable { };
    # Only root may read the processors' energy counters by default. They can
    # appear after the monitor starts, and again after a sleep.
    services.udev.extraRules = lib.mkIf policy.enable ''
      ACTION=="add", SUBSYSTEM=="powercap", KERNEL=="intel-rapl:*", ATTR{name}=="package-*", \
        RUN+="${lib.getExe' pkgs.coreutils "chgrp"} compute-energy /sys%p/energy_uj", \
        RUN+="${lib.getExe' pkgs.coreutils "chmod"} g+r /sys%p/energy_uj"
    '';
    users.users.${queueUser} = lib.mkIf hasQueue (
      {
        # The scheduler's key runs only queue commands, rsync and the Nix daemon.
        openssh.authorizedKeys.keys = map (
          k: ''restrict,command="${lib.getExe' cfg.package "compute"} ssh-gate worker" ${k}''
        ) cfg.worker.authorizedKeys;
      }
      // lib.optionalAttrs cfg.worker.createUser {
        isSystemUser = true;
        group = queueUser;
        home = "/var/lib/compute-worker";
        createHome = true;
        homeMode = "0700";
        shell = pkgs.bashInteractive;
      }
    );
    environment.systemPackages = [
      cfg.package
    ]
    ++ lib.optional (hasQueue || cfg.scheduler.enable) pkgs.rsync;
    # The worker's account may suspend, hibernate and power off, but never
    # past an inhibitor. Jobs run without the system bus.
    security.polkit = lib.mkIf returning {
      enable = true;
      extraConfig = ''
        polkit.addRule(function (action, subject) {
          if (subject.user == ${builtins.toJSON queueUser} && [
            "org.freedesktop.login1.suspend",
            "org.freedesktop.login1.suspend-multiple-sessions",
            "org.freedesktop.login1.hibernate",
            "org.freedesktop.login1.hibernate-multiple-sessions",
            "org.freedesktop.login1.power-off",
            "org.freedesktop.login1.power-off-multiple-sessions"
          ].indexOf(action.id) >= 0) {
            return polkit.Result.YES;
          }
        });
      '';
    };
    systemd.slices.compute.sliceConfig = {
      CPUWeight = "idle";
      IOWeight = 1;
      MemoryHigh = cfg.memoryHigh;
      MemoryMax = cfg.memoryMax;
      MemorySwapMax = 0;
    };
    systemd.tmpfiles.rules = lib.optionals hasQueue (
      [
        "d ${queueDir} 0700 ${queueUser} - -"
        "d ${queueDir}/pending 0700 ${queueUser} - -"
        "d ${rootDir} 0755 root root -"
        "d ${transfersDir} 0755 root root -"
        "d ${transfersDir}/worker 0755 ${queueUser} - -"
      ]
      ++ map (name: "d ${rootDir}/${name} 0755 root root -") slots
      ++ lib.optional returning "d ${powerDir} 0755 root root -"
    );
    # Clients on this host hand the worker a copy of what they submit. Any
    # local user may, since an offer reaches only the job whose client named
    # it, and rsync checks it against the scheduler's copy. The worker hands a
    # result back only to a client that names its grant.
    systemd.sockets = lib.mkIf hasQueue {
      compute-offer = {
        description = "Exchange inputs and results with clients on this host";
        wantedBy = [ "sockets.target" ];
        socketConfig = {
          ListenStream = "/run/compute-offer";
          SocketMode = "0666";
          Accept = true;
          MaxConnections = 16;
        };
      };
    };
    systemd.paths = lib.mkIf hasQueue (
      lib.optionalAttrs returning {
        # The scheduler confirms each wake it caused.
        compute-return = {
          wantedBy = [ "multi-user.target" ];
          after = [ "systemd-tmpfiles-setup.service" ];
          pathConfig.PathExists = "${queueDir}/woken";
        };
      }
      // lib.genAttrs slots (
        name:
        {
          wantedBy = [ "multi-user.target" ];
          after = [ "systemd-tmpfiles-setup.service" ];
          pathConfig.DirectoryNotEmpty = "${queueDir}/pending";
        }
        # Each CPU job needs a core, so a drain beyond them would only poll.
        // lib.optionalAttrs (lib.hasPrefix "compute-slot-" name) {
          unitConfig.ConditionCPUs = ">=${lib.removePrefix "compute-slot-" name}";
        }
      )
    );
    systemd.services =
      lib.optionalAttrs limited {
        compute-quota = {
          description = "Limit the dedicated compute queue Btrfs qgroup";
          after = [ "systemd-tmpfiles-setup.service" ];
          wantedBy = [ "multi-user.target" ];
          unitConfig.RequiresMountsFor = queueDir;
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            WorkingDirectory = queueDir;
            ProtectHome = true;
            PrivateNetwork = true;
            RuntimeDirectory = "compute-quota";
          };
          path = [
            pkgs.btrfs-progs
            pkgs.gawk
            pkgs.coreutils
          ];
          script = ''
            set -euo pipefail
            test "$(stat -c %i .)" = 256
            id=$(btrfs inspect-internal rootid .)
            btrfs qgroup show -p --raw . | awk -v id="0/$id" -v group="${quota.group}" '
              $1 == id {
                split($4, parents, ",")
                for (n in parents) if (parents[n] == group) found = 1
              }
              END { exit !found }'
            btrfs qgroup limit ${toString quota.limitMiB}M ${quota.group} .
            uuid=$(btrfs filesystem show "$PWD" | awk '/uuid:/ {print $NF; exit}')
            group="/sys/fs/btrfs/$uuid/qgroups/${lib.replaceStrings [ "/" ] [ "_" ] quota.group}"
            test -r "$group/referenced"
            test -r "$group/max_referenced"
            ln -sfn "$group" /run/compute-quota/group
          '';
        };
      }
      // lib.optionalAttrs hasQueue { compute-reclaim = reclaim queueUser queueDir "queue"; }
      // lib.optionalAttrs returning {
        # Records whether the machine powers off or restarts.
        compute-power-record = {
          description = "Record how compute's worker shuts down";
          wantedBy = [ "multi-user.target" ];
          after = [ "systemd-tmpfiles-setup.service" ];
          unitConfig.RequiresMountsFor = powerDir;
          path = [ config.systemd.package ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            ExecStart = "${pkgs.coreutils}/bin/true";
            ExecStop = "${lib.getExe' cfg.package "compute"} power-record stop";
          };
        };
        compute-return = {
          description = "Return a worker that compute woke to its earlier power state";
          path = [ config.systemd.package ];
          environment = {
            COMPUTE_RETURN_AFTER =
              with cfg.worker.returnToSleep;
              "sleep=${toString sleep} hibernate=${toString hibernate} poweroff=${toString poweroff}";
            # Sessions of compute's own accounts are work, not use.
            COMPUTE_ACCOUNTS = lib.concatStringsSep " " (
              lib.optional cfg.worker.createUser queueUser
              ++ lib.optional cfg.scheduler.enable "compute-scheduler"
            );
          };
          serviceConfig = {
            User = queueUser;
            ExecStart = "${lib.getExe' cfg.package "compute"} power-return";
            # A failure must not start it again at once.
            ExecStopPost = "${pkgs.coreutils}/bin/rm -f ${queueDir}/woken";
            ProtectSystem = "strict";
            ReadWritePaths = [ queueDir ];
            ProtectHome = true;
            PrivateTmp = true;
            PrivateNetwork = true;
            NoNewPrivileges = true;
          };
        };
      }
      // lib.optionalAttrs rebooting {
        # A condition that fails skips the rest, without a failed unit.
        compute-reboot = {
          description = "Reboot for an update once compute's jobs allow it";
          restartIfChanged = false;
          serviceConfig = {
            Type = "oneshot";
            User = queueUser;
            TimeoutStartSec = "infinity";
            # A reload while this runs can make systemd skip any command after
            # it, so it also checks that a reboot is still needed.
            ExecCondition = lib.escapeShellArgs (
              [
                (lib.getExe' cfg.package "compute")
                "queue-reboot"
                "--system"
                "/nix/var/nix/profiles/system"
                "--after"
                "nixos-upgrade.service"
              ]
              ++ lib.optionals (cfg.worker.rebootForUpdates.deadline != null) [
                "--deadline"
                cfg.worker.rebootForUpdates.deadline
              ]
              ++ lib.optionals (config.system.autoUpgrade.rebootWindow != null) [
                "--window"
                "${config.system.autoUpgrade.rebootWindow.lower}-${config.system.autoUpgrade.rebootWindow.upper}"
              ]
            );
            # The shutdown can stop this unit before systemctl has its answer,
            # which must not look like a reboot that was refused.
            ExecStart = "+${pkgs.writeShellScript "compute-reboot" ''
              trap "" TERM
              exec ${config.systemd.package}/bin/systemctl reboot
            ''}";
            # An inhibitor can refuse the reboot.
            ExecStopPost = pkgs.writeShellScript "compute-reboot-refused" ''
              if test "$SERVICE_RESULT" != success; then
                exec ${lib.getExe' cfg.package "compute"} queue-reboot --refused
              fi
            '';
            ProtectSystem = "strict";
            ReadWritePaths = [ queueDir ];
            ProtectHome = true;
            PrivateTmp = true;
            PrivateNetwork = true;
            NoNewPrivileges = true;
          };
        };
      }
      // lib.optionalAttrs (rebooting && config.system.autoUpgrade.enable) {
        # One that failed may still have installed the system, and may fail each
        # time until the reboot, so compute-reboot looks at how it failed.
        nixos-upgrade.unitConfig = lib.genAttrs [ "OnSuccess" "OnFailure" ] (_: [
          "compute-reboot.service"
        ]);
      }
      // lib.optionalAttrs hasQueue {
        "compute-offer@" = {
          description = "Exchange an input or result with a client on this host";
          unitConfig.CollectMode = "inactive-or-failed";
          serviceConfig = {
            User = queueUser;
            ExecStart = "${lib.getExe' cfg.package "compute"} queue-offer";
            StandardInput = "socket";
            StandardOutput = "journal";
            Slice = "compute.slice";
            RuntimeMaxSec = "1h";
            ProtectSystem = "strict";
            ProtectHome = true;
            PrivateDevices = true;
            PrivateNetwork = true;
            PrivateTmp = true;
            NoNewPrivileges = true;
            ReadWritePaths = [ queueDir ];
            UMask = "0077";
          };
        };
      }
      // lib.optionalAttrs cfg.scheduler.enable {
        compute-scheduler-reclaim = reclaim "compute-scheduler" "/var/lib/compute-scheduler" "scheduler";
      }
      // lib.optionalAttrs (hasQueue && cfg.worker.retention != null) {
        compute-retention = {
          startAt = "daily";
          serviceConfig = {
            Type = "oneshot";
            User = queueUser;
            ExecStart = "${lib.getExe' cfg.package "compute"} worker clean --older-than ${cfg.worker.retention}";
            ProtectSystem = "strict";
            ReadWritePaths = [ queueDir ];
            ProtectHome = true;
          };
        };
      }
      // lib.optionalAttrs policy.enable {
        compute-pressure = {
          description = "Pause compute jobs for foreground workloads";
          # No job runs without it, so never give up on it.
          startLimitIntervalSec = 0;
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
            COMPUTE_EXTERNAL_GPU = toString policy.gpu.externalPercent;
            COMPUTE_EXTERNAL_VIDEO = toString policy.gpu.videoPercent;
          }
          // lib.optionalAttrs (policy.maxCpuTempC != null) {
            COMPUTE_CPU_TEMP = toString policy.maxCpuTempC;
          }
          // lib.optionalAttrs (policy.minBatteryPercent != null) {
            COMPUTE_MIN_BATTERY = toString policy.minBatteryPercent;
          }
          // lib.optionalAttrs (policy.cpu != null) { COMPUTE_CPU_PRESSURE = toString policy.cpu; }
          // lib.optionalAttrs (policy.io != null) { COMPUTE_IO_PRESSURE = toString policy.io; }
          // lib.optionalAttrs (policy.memory != null) { COMPUTE_MEMORY_PRESSURE = toString policy.memory; };
          serviceConfig = {
            User = queueUser;
            RuntimeDirectory = "compute-pressure";
            RuntimeDirectoryMode = if policy.maxCpuWatts != null then "0750" else "0700";
            # Worker services bind this directory, so it must outlive restarts.
            RuntimeDirectoryPreserve = true;
            # Jobs run as the same user, but without this group.
            SupplementaryGroups = [ "compute-energy" ];
            # Apply the udev rule to counters from before the module did.
            ExecStartPre = "-+${lib.getExe' config.systemd.package "udevadm"} trigger --action=add --subsystem-match=powercap";
            ExecStart = "${lib.getExe' cfg.package "compute"} monitor-pressure ${lib.escapeShellArgs policy.gpuProcesses}";
            Restart = "on-failure";
            RestartSec = 1;
            NoNewPrivileges = true;
            PrivateDevices = !gpuMonitor;
            DevicePolicy = "closed";
            DeviceAllow = lib.optionals gpuMonitor [
              "/dev/nvidia0 rw"
              "/dev/nvidiactl rw"
            ];
            ProtectSystem = "strict";
            ProtectHome = true;
          }
          # The power limit reads the monitor's state through this group.
          // lib.optionalAttrs (policy.maxCpuWatts != null) { Group = "compute-energy"; };
        };
      }
      // lib.optionalAttrs (policy.enable && policy.maxCpuWatts != null) {
        # Only root may write the kernel's limits, so this stays apart from
        # the monitor. It fails for good if the CPU has none to set.
        compute-power-limit = {
          description = "Limit CPU power while compute jobs run";
          wantedBy = [ "multi-user.target" ];
          after = [
            "compute-pressure.service"
            "systemd-modules-load.service"
          ];
          environment.COMPUTE_BUSY = toString policy.busy;
          serviceConfig = {
            Group = "compute-energy";
            RuntimeDirectory = "compute-power-limit";
            RuntimeDirectoryMode = "0700";
            # It records the machine's own limits, also if a restore fails.
            RuntimeDirectoryPreserve = true;
            ExecStart = "${lib.getExe' cfg.package "compute"} limit-power ${toString policy.maxCpuWatts}";
            ExecStopPost = "${lib.getExe' cfg.package "compute"} limit-power restore";
            # Root owns the files below /sys, so it needs no capabilities.
            CapabilityBoundingSet = "";
            NoNewPrivileges = true;
            ProtectSystem = "strict";
            ProtectHome = true;
            ProtectProc = "invisible";
            PrivateDevices = true;
            PrivateNetwork = true;
            PrivateTmp = true;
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
            requires = lib.optional limited "compute-quota.service";
            after = lib.optional limited "compute-quota.service";
            restartIfChanged = false;
            # The drain exits once its queue is empty, so jobs that end at once
            # start it again and again. By default systemd gives up on the sixth
            # start within ten seconds, and the path unit with it. Leave room
            # for them, but still stop a drain that keeps failing.
            startLimitIntervalSec = 10;
            startLimitBurst = 100;
            serviceConfig =
              workerConfig
              // {
                User = queueUser;
                WorkingDirectory = queueDir;
                Delegate = "memory cpu";
                DelegateSubgroup = "supervisor";
                OOMPolicy = "continue";
                PrivateNetwork = !cfg.worker.network.enable;
                # An empty read-only root with only the paths jobs need. It
                # hides home directories, secrets and the Nix daemon, which
                # would build outside the job's limits.
                RootDirectory = "${rootDir}/${name}";
                ReadOnlyPaths = [ "+/" ];
                MountAPIVFS = true;
                BindPaths = [ queueDir ];
                BindReadOnlyPaths =
                  lib.optional limited "/run/compute-quota"
                  ++ [
                    "/nix/store"
                    "/etc"
                    "/run/current-system"
                    # This bind follows switches, which /run/current-system's
                    # does not. The current generation is also a GC root.
                    "-/nix/var/nix/profiles"
                    # CRIU looks for plugins here.
                    "/var/empty"
                    "-/bin"
                    "-/usr/bin"
                    "-${pressureDir}"
                    "-${transfersDir}"
                  ]
                  ++ lib.optional gpu "-/run/opengl-driver"
                  ++ lib.optional cfg.worker.network.enable "-/run/systemd/resolve"
                  ++ map (path: "-${path}") cfg.worker.readablePaths;
                ProtectProc = "invisible";
                # compute-keeper keeps CRIU's capabilities and starts the drain without them.
                ExecStart = lib.concatStringsSep " " (
                  lib.optional cfg.worker.criu.enable (lib.getExe' cfg.package "compute-keeper")
                  ++ [
                    (lib.getExe' cfg.package "compute")
                    "queue-drain"
                  ]
                );
                Environment =
                  workerConfig.Environment
                  ++ [
                    "COMPUTE_DELEGATED=1"
                    "COMPUTE_READABLE=${lib.concatStringsSep ":" cfg.worker.readablePaths}"
                    "COMPUTE_SLOT=${if gpu then "gpu" else "cpu"}"
                    "PATH=/nix/var/nix/profiles/system/sw/bin:/run/current-system/sw/bin"
                  ]
                  ++ lib.optional cfg.worker.snapshotWork "COMPUTE_SNAPSHOT_WORK=1"
                  # Saving GPU memory can take minutes. Stay inside TimeoutStopSec.
                  ++ lib.optional cfg.worker.criu.enable "COMPUTE_STOP_TIMEOUT=540";
              }
              // lib.optionalAttrs cfg.worker.criu.enable {
                # compute-keeper passes the first two to CRIU alone. Without
                # CAP_SYS_PTRACE, Yama lets CRIU dump only its own descendants.
                # It uses the others to give a restored job a time namespace.
                AmbientCapabilities = [
                  "CAP_CHECKPOINT_RESTORE"
                  "CAP_SYS_PTRACE"
                  "CAP_SYS_ADMIN"
                  "CAP_SYS_TIME"
                ];
                CapabilityBoundingSet = [
                  "CAP_CHECKPOINT_RESTORE"
                  "CAP_SYS_PTRACE"
                  "CAP_SYS_ADMIN"
                  "CAP_SYS_TIME"
                ];
                TimeoutStopSec = 600;
              }
              // lib.optionalAttrs (cfg.worker.criu.enable || gpu) {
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
