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
  appStampPath = "${cfg.appDir}/Contents/Resources/nix-source";
  configPath = "/Users/${cfg.user}/Library/Application Support/untyped/config.json";
  settingsJson = pkgs.writeText "untyped-settings.json" (builtins.toJSON cfg.settings);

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

  # Record the exact unsigned Nix store inputs and signing identity so activation
  # detects real package/plist/signing changes without comparing against the codesign-mutated binary.
  appStamp = pkgs.writeText "untyped-app-source" ''
    ${cfg.package}/bin/untyped
    ${infoPlist}
    ${cfg.codeSignIdentity}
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
      description = "macOS user running the LaunchAgent and owning its config and log directories.";
    };

    appDir = lib.mkOption {
      type = lib.types.str;
      default = "/Applications/Untyped.app";
      description = "Destination path for the signed macOS .app bundle.";
    };

    bundleIdentifier = lib.mkOption {
      type = lib.types.strMatching "^[A-Za-z0-9.-]+$";
      default = "dev.untyped.client";
      description = "CFBundleIdentifier and launchd agent label.";
    };

    codeSignIdentity = lib.mkOption {
      type = lib.types.str;
      default = "-";
      example = "Untyped Local Code Signing";
      description = ''
        macOS codesign identity used to sign Untyped.app.
        Defaults to ad-hoc (`"-"`), which pins macOS TCC grants (Microphone, Accessibility,
        Input Monitoring) to the exact binary hash (CDHash) so grants survive unchanged rebuilds
        but reset whenever the Untyped binary changes. Set this to a trusted local Code Signing
        certificate in `/Library/Keychains/System.keychain` (see
        `client/scripts/setup-macos-signing-cert.sh`) or an Apple Developer ID Application
        certificate so macOS TCC grants persist across every Untyped upgrade.
      '';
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
        while keeping declared keys reconciled across rebuilds without re-signing Untyped.app.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = lib.optionals cfg.installCliWrapper [
      untypedCli
    ];

    # Keep /Applications/Untyped.app outside /nix/store, owned by root:wheel so
    # unprivileged processes cannot tamper with a TCC-privileged binary or plant
    # symlinks for root activation scripts, and only re-sign when the Nix source
    # stamp changes so macOS TCC grants survive unrelated nix-darwin rebuilds.
    system.activationScripts.preActivation.text = lib.mkAfter ''
      untyped_app=${lib.escapeShellArg cfg.appDir}
      untyped_bin="$untyped_app/Contents/MacOS/untyped"
      untyped_plist="$untyped_app/Contents/Info.plist"
      untyped_stamp=${lib.escapeShellArg appStampPath}
      untyped_user=${lib.escapeShellArg cfg.user}
      untyped_log_dir="$(dirname ${lib.escapeShellArg cfg.logPath})"

      /usr/bin/sudo -u "$untyped_user" /bin/mkdir -p "$untyped_log_dir"

      untyped_app_changed=0
      untyped_config_changed=0
      if [ -L "$untyped_app" ] || [ -L "$untyped_app/Contents" ] || [ -L "$untyped_app/Contents/MacOS" ] || [ -L "$untyped_app/Contents/Resources" ] || [ -L "$untyped_app/Contents/_CodeSignature" ] || [ -L "$untyped_bin" ] || [ -L "$untyped_plist" ] || [ -L "$untyped_stamp" ]; then
        untyped_app_changed=1
      elif [ ! -O "$untyped_app" ] || [ ! -O "$untyped_app/Contents" ] || [ ! -O "$untyped_app/Contents/MacOS" ] || [ ! -O "$untyped_app/Contents/Resources" ] || [ ! -f "$untyped_bin" ] || [ ! -O "$untyped_bin" ] || [ ! -f "$untyped_plist" ] || [ ! -O "$untyped_plist" ] || [ ! -f "$untyped_stamp" ] || [ ! -O "$untyped_stamp" ] || ! cmp -s "${appStamp}" "$untyped_stamp"; then
        untyped_app_changed=1
      fi

      if [ "$untyped_app_changed" = "1" ]; then
        /bin/mkdir -p "$(dirname "$untyped_app")"
        tmp_app="$(/usr/bin/mktemp -d "$untyped_app.tmp.XXXXXX")"
        /usr/sbin/chown root:wheel "$tmp_app"
        /bin/chmod 0755 "$tmp_app"
        /usr/bin/install -d -m 0755 -o root -g wheel "$tmp_app/Contents" "$tmp_app/Contents/MacOS" "$tmp_app/Contents/Resources"
        /usr/bin/install -m 0755 -o root -g wheel "${cfg.package}/bin/untyped" "$tmp_app/Contents/MacOS/untyped"
        /usr/bin/install -m 0644 -o root -g wheel "${infoPlist}" "$tmp_app/Contents/Info.plist"
        /usr/bin/install -m 0644 -o root -g wheel "${appStamp}" "$tmp_app/Contents/Resources/nix-source"
        untyped_sign_identity=${lib.escapeShellArg cfg.codeSignIdentity}
        if [ "$untyped_sign_identity" = "-" ]; then
          /usr/bin/codesign --force --deep --sign - "$tmp_app"
        elif /usr/bin/security find-identity -v -p codesigning /Library/Keychains/System.keychain 2>/dev/null | /usr/bin/grep -Fq "$untyped_sign_identity"; then
          /usr/bin/codesign --force --deep --keychain /Library/Keychains/System.keychain --sign "$untyped_sign_identity" "$tmp_app"
        else
          /usr/bin/codesign --force --deep --sign "$untyped_sign_identity" "$tmp_app"
        fi
        /bin/chmod -R go-w,a+rX "$tmp_app"
        /bin/rm -rf -- "$untyped_app"
        /bin/mv "$tmp_app" "$untyped_app"
      elif ! /usr/bin/sudo -u "$untyped_user" /bin/test -x "$untyped_bin" || ! /usr/bin/sudo -u "$untyped_user" /bin/test -r "$untyped_plist" || [ -n "$(/usr/bin/find "$untyped_app" -perm +022 -print -quit 2>/dev/null)" ]; then
        /usr/sbin/chown -R root:wheel "$untyped_app"
        /bin/chmod -R go-w,a+rX "$untyped_app"
        /bin/chmod 0755 "$untyped_app" "$untyped_app/Contents" "$untyped_app/Contents/MacOS" "$untyped_app/Contents/Resources" "$untyped_bin"
        /bin/chmod 0644 "$untyped_plist" "$untyped_stamp"
        untyped_app_changed=1
      fi

      ${lib.optionalString (cfg.settings != { }) ''
        if /usr/bin/sudo -u "$untyped_user" /bin/sh -eu -c '
          untyped_cfg_path="$1"
          settings_json="$2"
          jq_bin="$3"
          untyped_cfg_dir="$(dirname "$untyped_cfg_path")"
          if [ -L "$untyped_cfg_dir" ]; then
            echo "error: refusing symlinked Untyped config directory $untyped_cfg_dir" >&2
            exit 1
          fi
          mkdir -m 0700 -p "$untyped_cfg_dir"
          chmod 700 "$untyped_cfg_dir"
          untyped_tmp="$(mktemp "$untyped_cfg_dir/.config.json.XXXXXX")"
          chmod 600 "$untyped_tmp"
          if [ -f "$untyped_cfg_path" ] && [ ! -L "$untyped_cfg_path" ] && "$jq_bin" -e "type == \"object\"" "$untyped_cfg_path" >/dev/null 2>&1; then
            "$jq_bin" -s ".[0] * .[1]" "$untyped_cfg_path" "$settings_json" > "$untyped_tmp"
          else
            "$jq_bin" "." "$settings_json" > "$untyped_tmp"
          fi
          if [ ! -f "$untyped_cfg_path" ] || [ -L "$untyped_cfg_path" ] || ! cmp -s "$untyped_tmp" "$untyped_cfg_path"; then
            mv -f "$untyped_tmp" "$untyped_cfg_path"
            exit 0
          fi
          rm -f "$untyped_tmp"
          exit 10
        ' _ ${lib.escapeShellArg configPath} "${settingsJson}" "${pkgs.jq}/bin/jq"; then
          untyped_config_changed=1
        else
          rc=$?
          if [ "$rc" -ne 10 ]; then
            exit "$rc"
          fi
        fi
      ''}

      if [ "$untyped_app_changed" = "1" ] || [ "$untyped_config_changed" = "1" ]; then
        uid="$(/usr/bin/id -u "$untyped_user")"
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
