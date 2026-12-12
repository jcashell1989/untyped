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
  appBin = "${cfg.appDir}/Contents/MacOS/untyped";

  infoPlist = pkgs.writeText "untyped-Info.plist" ''
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0">
    <dict>
      <key>CFBundleName</key>
      <string>Untyped</string>
      <key>CFBundleDisplayName</key>
      <string>Untyped</string>
      <key>CFBundleIdentifier</key>
      <string>${cfg.bundleIdentifier}</string>
      <key>CFBundleVersion</key>
      <string>${cfg.package.version}</string>
      <key>CFBundleShortVersionString</key>
      <string>${cfg.package.version}</string>
      <key>CFBundleExecutable</key>
      <string>untyped</string>
      <key>CFBundlePackageType</key>
      <string>APPL</string>
      <key>LSUIElement</key>
      <true/>
      <key>NSMicrophoneUsageDescription</key>
      <string>Untyped captures push-to-talk audio for local dictation.</string>
    </dict>
    </plist>
  '';

  # Wrapper on PATH that invokes the signed /Applications/Untyped.app binary so
  # `untyped login` and the LaunchAgent daemon share one Keychain & TCC identity.
  untypedCli = pkgs.writeShellScriptBin "untyped" ''
    exec "${appBin}" "$@"
  '';
in
{
  options.services.untyped = {
    enable = lib.mkEnableOption "Untyped macOS app bundle and LaunchAgent daemon";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPackage;
      description = "The untyped client package to install into the macOS app bundle.";
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = config.system.primaryUser;
      description = "macOS user owning Untyped.app and its log directory.";
    };

    appDir = lib.mkOption {
      type = lib.types.str;
      default = "/Applications/Untyped.app";
      description = "Destination path for the signed macOS .app bundle.";
    };

    bundleIdentifier = lib.mkOption {
      type = lib.types.str;
      default = "dev.untyped.client";
      description = "CFBundleIdentifier and launchd agent label.";
    };

    logPath = lib.mkOption {
      type = lib.types.str;
      default = "/Users/${cfg.user}/Library/Logs/untyped.log";
      description = "Path for LaunchAgent stdout/stderr logs.";
    };

    installCliWrapper = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Install an `untyped` CLI wrapper on system PATH pointing to the signed .app binary.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = lib.optionals cfg.installCliWrapper [
      untypedCli
    ];

    # Keep /Applications/Untyped.app outside /nix/store and only re-sign when
    # the binary or Info.plist actually changes so macOS TCC grants (Microphone,
    # Accessibility, Input Monitoring) survive unrelated nix-darwin rebuilds.
    system.activationScripts.preActivation.text = lib.mkAfter ''
      mkdir -p "$(dirname "${cfg.logPath}")"
      chown "${cfg.user}:staff" "$(dirname "${cfg.logPath}")"

      untyped_changed=0
      if [ ! -f "${appBin}" ] || ! cmp -s "${cfg.package}/bin/untyped" "${appBin}"; then
        untyped_changed=1
      fi
      if [ ! -f "${cfg.appDir}/Contents/Info.plist" ] || ! cmp -s "${infoPlist}" "${cfg.appDir}/Contents/Info.plist"; then
        untyped_changed=1
      fi

      if [ "$untyped_changed" = "1" ]; then
        mkdir -p "${cfg.appDir}/Contents/MacOS"
        install -m 0755 "${cfg.package}/bin/untyped" "${appBin}"
        install -m 0644 "${infoPlist}" "${cfg.appDir}/Contents/Info.plist"
        chown -R "${cfg.user}:staff" "${cfg.appDir}"
        /usr/bin/codesign --force --deep --sign - "${cfg.appDir}"
        uid="$(/usr/bin/id -u "${cfg.user}")"
        /bin/launchctl kickstart -k "gui/$uid/${cfg.bundleIdentifier}" 2>/dev/null || true
      fi
    '';

    launchd.user.agents.untyped = {
      serviceConfig = {
        Label = cfg.bundleIdentifier;
        ProgramArguments = [
          appBin
          "daemon"
        ];
        RunAtLoad = true;
        KeepAlive = true;
        ThrottleInterval = 5;
        ProcessType = "Interactive";
        EnvironmentVariables = {
          PATH = "/usr/bin:/bin:/usr/sbin:/sbin:/run/current-system/sw/bin:/opt/homebrew/bin";
        };
        StandardOutPath = cfg.logPath;
        StandardErrorPath = cfg.logPath;
      };
    };
  };
}
