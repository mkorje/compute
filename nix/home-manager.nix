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
  package = compute.packages.${pkgs.stdenv.hostPlatform.system}.default;
  alias = types.strMatching "[a-zA-Z0-9_][a-zA-Z0-9_-]*";
  # Works with any daemon for the desktop notification specification.
  notify = pkgs.writeShellApplication {
    name = "compute-notify";
    runtimeInputs = [ pkgs.libnotify ];
    text = ''
      if [ "$COMPUTE_EVENT_NOTIFY" != 1 ]; then
        exit
      fi
      # Icons that the freedesktop naming specification gives every theme. A
      # lost worker keeps its jobs, and a job runs on without a checkpoint,
      # so neither needs anybody at once.
      case "$COMPUTE_EVENT:''${COMPUTE_EVENT_STATE-}" in
        *:completed | *:cancelled | worker-back:*) urgency=normal icon=dialog-information ;;
        worker-lost:* | checkpoint-error:*) urgency=normal icon=dialog-warning ;;
        *) urgency=critical icon=dialog-error ;;
      esac
      # The body may hold markup, and the title may not.
      text=''${COMPUTE_EVENT_TEXT//&/'&amp;'}
      text=''${text//</'&lt;'}
      text=''${text//>/'&gt;'}
      exec notify-send --app-name=compute --urgency="$urgency" --icon="$icon" \
        -- "$COMPUTE_EVENT_TITLE" "$text"
    '';
  };
in
{
  options.programs.compute = {
    enable = lib.mkEnableOption "the compute client";
    scheduler = mkOption {
      type = alias;
      example = "compute-server";
      description = "SSH alias for the scheduler, configured in your SSH client.";
    };
    notifications = {
      enable = lib.mkEnableOption "desktop notifications about jobs submitted with --notify";
      scheduler = mkOption {
        type = alias;
        default = cfg.scheduler;
        defaultText = lib.literalExpression "config.programs.compute.scheduler";
        example = "compute-events";
        description = "SSH alias to follow events through. Its key must work with nobody present.";
      };
      command = mkOption {
        type = types.nonEmptyListOf types.str;
        default = [ (lib.getExe notify) ];
        defaultText = lib.literalMD "a script that runs `notify-send`";
        description = "Program and arguments to run for every event, as `compute events --exec` does.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ package ];
    home.sessionVariables.COMPUTE_SCHEDULER = cfg.scheduler;
    systemd.user.services.compute-notifications = lib.mkIf cfg.notifications.enable {
      Unit = {
        Description = "Notify about compute jobs and workers";
        PartOf = [ "graphical-session.target" ];
        After = [ "graphical-session.target" ];
      };
      Service = {
        Environment = [ "COMPUTE_SCHEDULER=${cfg.notifications.scheduler}" ];
        ExecStart = pkgs.writeShellScript "compute-notifications" ''
          exec ${lib.getExe' package "compute"} events --exec ${lib.escapeShellArgs cfg.notifications.command}
        '';
        # An event that could not be shown is repeated.
        Restart = "always";
        RestartSec = 30;
      };
      Install.WantedBy = [ "graphical-session.target" ];
    };
  };
}
