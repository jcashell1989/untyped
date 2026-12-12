{
  lib,
  pkgs,
}:
pkgs.rustPlatform.buildRustPackage {
  pname = "untyped";
  version = "0.2.0";

  src = lib.fileset.toSource {
    root = ../client;
    fileset = lib.fileset.unions [
      ../client/Cargo.toml
      ../client/Cargo.lock
      ../client/src
    ];
  };

  cargoLock.lockFile = ../client/Cargo.lock;

  nativeBuildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
    pkgs.makeWrapper
  ];

  postInstall = lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
    wrapProgram "$out/bin/untyped" \
      --prefix PATH : "${
        lib.makeBinPath [
          pkgs.coreutils
          pkgs.pipewire
          pkgs.procps
          pkgs.wl-clipboard
          pkgs.wtype
          pkgs.xdg-utils
        ]
      }" \
      --prefix XDG_DATA_DIRS : "${pkgs.sound-theme-freedesktop}/share"
  '';

  meta = {
    description = "Lightweight local push-to-talk dictation client for macOS and Linux Wayland";
    homepage = "https://tangled.org/julian.levhicks.com/untyped";
    license = lib.licenses.mit;
    mainProgram = "untyped";
    platforms = lib.platforms.unix;
  };
}
