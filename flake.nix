{
  description = "Checkpoint local CPU jobs with DMTCP";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      snapshotPlugin =
        pkgs.runCommand "compute-snapshot.so" { nativeBuildInputs = [ pkgs.stdenv.cc ]; }
          ''
            cc -shared -fPIC -O2 -I${pkgs.dmtcp}/include ${./src/hook.c} -o "$out"
          '';
    in
    {
      homeManagerModules.default = import ./nix/home-manager.nix { compute = self; };
      nixosModules.default = import ./nix/nixos.nix { compute = self; };
      checks.${system} = {
        module = import ./nix/check.nix {
          inherit nixpkgs system;
          module = self.nixosModules.default;
        };
        vm = import ./nix/vm-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        ssh = import ./nix/ssh-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
          package = self.packages.${system}.default;
        };
      };
      packages.${system} = {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "compute";
          version = "0.1.0";
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
              ./tests
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          nativeCheckInputs = [ pkgs.rsync ];
          nativeBuildInputs = [ pkgs.makeWrapper ];
          postInstall = ''
            wrapProgram $out/bin/compute \
              --set COMPUTE_DMTCP_PLUGIN ${snapshotPlugin} \
              --prefix PATH : ${
                pkgs.lib.makeBinPath [
                  pkgs.coreutils
                  pkgs.dmtcp
                  pkgs.gzip
                  pkgs.openssh
                  pkgs.rsync
                ]
              }
          '';
        };
        # Probe whether DMTCP or CRIU can checkpoint CUDA processes. Needs an NVIDIA GPU.
        cuda-experiment =
          let
            binaries = pkgs.runCommandCC "cuda-experiment-binaries" { } ''
              mkdir "$out"
              for program in counter toggle; do
                cc -O2 -Wall -Wextra -o "$out/$program" ${./experiments/cuda}/$program.c \
                  -Wl,-rpath,${pkgs.addDriverRunpath.driverLink}/lib
              done
              install -m755 ${./experiments/cuda/pre-resume.sh} "$out/pre-resume"
              patchShebangs "$out/pre-resume"
            '';
          in
          pkgs.writeShellApplication {
            name = "cuda-experiment";
            runtimeInputs = [
              pkgs.criu
              pkgs.dmtcp
              pkgs.python3
            ];
            text = ''exec python3 -I ${./experiments/cuda/run.py} ${binaries} "$@"'';
          };
      };
      devShells.${system}.default = pkgs.mkShell {
        COMPUTE_DMTCP_PLUGIN = snapshotPlugin;
        RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        packages = with pkgs; [
          cargo
          rustc
          rustfmt
          clippy
          rust-analyzer
          dmtcp
          rsync
          nixfmt
        ];
      };
    };
}
