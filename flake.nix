{
  description = "Untyped — self-hosted local push-to-talk dictation client and GPU gateway";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs supportedSystems (
          system:
          f {
            inherit system;
            pkgs = nixpkgs.legacyPackages.${system};
          }
        );
    in
    {
      packages = forAllSystems (
        { pkgs, ... }:
        let
          untyped = import ./nix/package.nix {
            inherit pkgs;
            lib = pkgs.lib;
          };
        in
        {
          inherit untyped;
          default = untyped;
        }
      );

      overlays.default = final: _prev: {
        untyped = import ./nix/package.nix {
          pkgs = final;
          lib = final.lib;
        };
      };

      devShells = forAllSystems (
        { pkgs, ... }:
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.cargo
              pkgs.clippy
              pkgs.python3
              pkgs.rustc
              pkgs.rustfmt
              pkgs.uv
            ];
          };
        }
      );

      checks = forAllSystems (
        { system, pkgs }:
        let
          serverPython = pkgs.python3.withPackages (ps: [
            ps.anyio
            ps.cryptography
            ps.fastapi
            ps.httpx
            ps.numpy
            ps.pyjwt
            ps.pytest
            ps.python-multipart
            ps.uvicorn
          ]);
        in
        {
          untyped = self.packages.${system}.untyped;
          server-tests = pkgs.runCommand "untyped-server-tests" {
            src = ./server;
            nativeBuildInputs = [ serverPython ];
            SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
          } ''
            cp -r "$src" ./server
            chmod -R u+w ./server
            cd ./server
            pytest -q tests
            touch "$out"
          '';
        }
      );

      homeModules = {
        untyped = import ./nix/home-module.nix self;
        default = self.homeModules.untyped;
      };

      darwinModules = {
        untyped = import ./nix/darwin-module.nix self;
        default = self.darwinModules.untyped;
      };
    };
}
