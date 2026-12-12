{
  description = "Morpheus: the Pareto-optimal AI coding agent harness that learns with you";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];

      forAllSystems = f:
        nixpkgs.lib.genAttrs systems (
          system:
          f {
            inherit system;
            pkgs = import nixpkgs { inherit system; };
          }
        );
    in
    {
      packages = forAllSystems (
        { pkgs, ... }:
        let
          source = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter =
              path: _type:
              let
                base = baseNameOf (toString path);
              in
              !(builtins.elem base [
                "target"
                ".morpheus"
                ".reasonix"
                "logs"
                "result"
              ])
              && !(pkgs.lib.hasPrefix "result-" base);
          };
        in
        rec {
          morpheus = pkgs.rustPlatform.buildRustPackage {
            pname = "morpheus";
            version = "0.2.0-beta.2";
            src = source;

            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "morpheus-cli"
            ];

            # Nix's cargo setup hook forces libsqlite3-sys through pkg-config.
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.sqlite ];

            # Verus and Edelweiss live outside the nixpkgs sandbox. The frozen
            # core is verified with `edw verify`, not inside the Nix build.
            doCheck = false;

            meta = {
              description = "Formally verified control pane and wire overlay for AI coding agent harnesses";
              license = pkgs.lib.licenses.mit;
              mainProgram = "morpheus";
              platforms = pkgs.lib.platforms.unix;
            };
          };

          default = morpheus;
        }
      );

      apps = forAllSystems ({ system, ... }: {
        default = {
          type = "app";
          program = "${self.packages.${system}.default}/bin/morpheus";
        };
      });

      devShells = forAllSystems ({ pkgs, ... }: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            rustc
            cargo
            clippy
            rustfmt
            pkg-config
            sqlite
            openssl
          ];
        };
      });
    };
}
