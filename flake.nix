{
  description = "Checkpoint local CPU jobs with DMTCP";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/0e38b80e89954d74990f056730ca713b6d95cdd6";

  outputs = { self, nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
    in {
      nixosModules.default = import ./nix/nixos.nix { compute = self; };
      checks.${system}.module = import ./nix/check.nix {
        inherit nixpkgs system;
        module = self.nixosModules.default;
      };
      packages.${system}.default = pkgs.rustPlatform.buildRustPackage {
        pname = "compute";
        version = "0.1.0";
        src = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ];
        };
        cargoLock.lockFile = ./Cargo.lock;
        nativeBuildInputs = [ pkgs.makeWrapper ];
        postInstall = ''
          wrapProgram $out/bin/compute \
            --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.coreutils pkgs.dmtcp pkgs.gzip ]}
        '';
      };
      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [ cargo rustc rustfmt clippy dmtcp ];
      };
    };
}
