self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.untyped;
  defaultPackage = self.packages.${pkgs.stdenv.hostPlatform.system}.untyped;
  configPath =
    if pkgs.stdenv.hostPlatform.isDarwin then
      "${config.home.homeDirectory}/Library/Application Support/untyped/config.json"
    else
      "${config.xdg.configHome}/untyped/config.json";
  settingsJson = pkgs.writeText "untyped-settings.json" (builtins.toJSON cfg.settings);

  hyprlandLuaConfig = ''
    -- Untyped dictation: hold ${cfg.hyprland.pushToTalkKey} (push-to-talk)${
      lib.optionalString (cfg.hyprland.toggleKey != null) " or ${cfg.hyprland.toggleMod}+${cfg.hyprland.toggleKey} (toggle)"
    }
    hl.bind("${cfg.hyprland.pushToTalkKey}",       hl.dsp.exec_cmd("untyped start"))
    hl.bind("${cfg.hyprland.pushToTalkReleaseMod} + ${cfg.hyprland.pushToTalkKey}", hl.dsp.exec_cmd("untyped stop"), { release = true })
    ${lib.optionalString (cfg.hyprland.toggleKey != null) ''hl.bind("${cfg.hyprland.toggleMod} + ${cfg.hyprland.toggleKey}",   hl.dsp.exec_cmd("untyped toggle"))''}
  '';

  hyprlandConfConfig = ''
    # Untyped dictation: hold ${cfg.hyprland.pushToTalkKey} (push-to-talk)${
      lib.optionalString (cfg.hyprland.toggleKey != null) " or ${cfg.hyprland.toggleMod}+${cfg.hyprland.toggleKey} (toggle)"
    }
    bind = , ${cfg.hyprland.pushToTalkKey}, exec, untyped start
    bindr = ${cfg.hyprland.pushToTalkReleaseMod}, ${cfg.hyprland.pushToTalkKey}, exec, untyped stop
    ${lib.optionalString (cfg.hyprland.toggleKey != null) "bind = ${cfg.hyprland.toggleMod}, ${cfg.hyprland.toggleKey}, exec, untyped toggle"}
  '';
in
{
  options.services.untyped = {
    enable = lib.mkEnableOption "Untyped local push-to-talk dictation client";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage;
      description = "The untyped client package to install.";
    };

    settings = lib.mkOption {
      type = lib.types.attrsOf lib.types.anything;
      default = { };
      example = {
        gateway_url = "https://dictate.example.com";
        oidc_issuer = "https://auth.example.com";
        oidc_client_id = "untyped-client";
        oidc_audience = "untyped-api";
      };
      description = ''
        Client configuration keys merged into Untyped's config.json on activation.
        Keeps config.json writable so `untyped config set-*` commands continue to work
        while keeping declared keys reconciled across rebuilds.
      '';
    };

    systemdTarget = lib.mkOption {
      type = lib.types.str;
      default = "graphical-session.target";
      description = "User systemd target that starts and binds the untyped daemon.";
    };

    extraPath = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [
        "/run/current-system/sw/bin"
        "/etc/profiles/per-user/${config.home.username}/bin"
      ];
      description = "PATH entries exposed to the Linux systemd user service (e.g. for hyprctl/kdotool).";
    };

    hyprland = {
      enable = lib.mkEnableOption "Hyprland push-to-talk and toggle keybindings for Untyped";

      format = lib.mkOption {
        type = lib.types.enum [
          "conf"
          "lua"
        ];
        default = "conf";
        description = "Hyprland configuration syntax appended to wayland.windowManager.hyprland.extraConfig.";
      };

      pushToTalkKey = lib.mkOption {
        type = lib.types.str;
        default = "Alt_R";
        description = "Keysym held for push-to-talk recording.";
      };

      pushToTalkReleaseMod = lib.mkOption {
        type = lib.types.str;
        default = "ALT";
        description = "Modifier state active when releasing pushToTalkKey.";
      };

      toggleMod = lib.mkOption {
        type = lib.types.str;
        default = "SUPER";
        description = "Modifier for the toggle-dictation shortcut.";
      };

      toggleKey = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = "V";
        description = "Key for toggling dictation, or null to disable the toggle binding.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [
      cfg.package
    ];

    home.activation.configureUntyped = lib.mkIf (cfg.settings != { }) (
      lib.hm.dag.entryAfter [ "writeBoundary" ] ''
        cfg_path="${configPath}"
        cfg_dir="$(dirname "$cfg_path")"
        if [ -z "''${DRY_RUN:-}" ]; then
          if [ -L "$cfg_dir" ]; then
            echo "error: refusing symlinked Untyped config directory $cfg_dir" >&2
            exit 1
          fi
          mkdir -m 0700 -p "$cfg_dir"
          chmod 700 "$cfg_dir"
          tmp="$(mktemp "$cfg_dir/.config.json.XXXXXX")"
          chmod 600 "$tmp"
          if [ -f "$cfg_path" ] && [ ! -L "$cfg_path" ] && ${pkgs.jq}/bin/jq -e 'type == "object"' "$cfg_path" >/dev/null 2>&1; then
            ${pkgs.jq}/bin/jq -s '.[0] * .[1]' "$cfg_path" "${settingsJson}" > "$tmp"
          else
            ${pkgs.jq}/bin/jq '.' "${settingsJson}" > "$tmp"
          fi
          if [ ! -f "$cfg_path" ] || [ -L "$cfg_path" ] || ! cmp -s "$tmp" "$cfg_path"; then
            mv -f "$tmp" "$cfg_path"
            ${lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
              if ${pkgs.systemd}/bin/systemctl --user is-active --quiet untyped.service 2>/dev/null; then
                ${pkgs.systemd}/bin/systemctl --user restart untyped.service || true
              fi
            ''}
          else
            rm -f "$tmp"
          fi
        else
          $VERBOSE_ECHO "Would merge declared services.untyped.settings into $cfg_path"
        fi
      ''
    );

    systemd.user.services.untyped = lib.mkIf pkgs.stdenv.hostPlatform.isLinux {
      Unit = {
        Description = "Untyped local dictation daemon";
        After = [
          cfg.systemdTarget
          "pipewire.service"
        ];
        PartOf = [ cfg.systemdTarget ];
        X-Restart-Triggers = lib.optionals (cfg.settings != { }) [ "${settingsJson}" ];
      };
      Service = {
        Type = "simple";
        ExecStart = "${cfg.package}/bin/untyped daemon";
        Restart = "on-failure";
        RestartSec = 2;
        Environment = lib.optionals (cfg.extraPath != [ ]) [
          "PATH=${lib.concatStringsSep ":" cfg.extraPath}"
        ];
      };
      Install = {
        WantedBy = [ cfg.systemdTarget ];
      };
    };

    wayland.windowManager.hyprland.extraConfig = lib.mkIf (
      cfg.hyprland.enable && (config.wayland.windowManager.hyprland.enable or false)
    ) (if cfg.hyprland.format == "lua" then hyprlandLuaConfig else hyprlandConfConfig);
  };
}
