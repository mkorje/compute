{
  description = "Schedule and checkpoint jobs across trusted Linux workers";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      binaries =
        pkgs.runCommandCC "cuda-experiment-binaries" { nativeBuildInputs = [ pkgs.patchelf ]; }
          ''
            mkdir "$out"
            for program in counter toggle; do
              cc -O2 -Wall -Wextra -o "$out/$program" ${./experiments/cuda}/$program.c
              patchelf --add-rpath ${pkgs.addDriverRunpath.driverLink}/lib "$out/$program"
            done
            install -m755 ${./experiments/cuda/pre-resume.sh} "$out/pre-resume"
            patchShebangs "$out/pre-resume"
          '';
      snapshotPlugin =
        pkgs.runCommand "compute-snapshot.so" { nativeBuildInputs = [ pkgs.stdenv.cc ]; }
          ''
            cc -shared -fPIC -O2 -I${dmtcp}/include ${./src/hook.c} -o "$out"
          '';
      # Finds the NVIDIA driver where NixOS installs it, or reports none. The
      # linker wrapper drops search paths outside the store, so add it after.
      cudaHelper = pkgs.runCommandCC "compute-cuda" { nativeBuildInputs = [ pkgs.patchelf ]; } ''
        cc -O2 -Wall -Wextra ${./src/cuda.c} -o "$out"
        patchelf --add-rpath ${pkgs.addDriverRunpath.driverLink}/lib "$out"
      '';
      # DMTCP pipes its images through the first gzip on the job's PATH, while
      # the job stands still. igzip writes the same format several times as
      # fast, but must not take libraries from the job's LD_LIBRARY_PATH. A
      # restored job keeps this path in its memory, so should a new version
      # have replaced it, fall back to gzip.
      dmtcp = pkgs.dmtcp.overrideAttrs (old: {
        patches = (old.patches or [ ]) ++ [
          ./nix/dmtcp-fork.patch
          ./nix/dmtcp-exec.patch
          ./nix/dmtcp-files.patch
          ./nix/dmtcp-tmpfile.patch
          ./nix/dmtcp-pty.patch
          ./nix/dmtcp-join.patch
          ./nix/dmtcp-threads.patch
          ./nix/dmtcp-atfork.patch
        ];
        postPatch = (old.postPatch or "") + ''
          substituteInPlace src/ckptserializer.cpp --replace-fail \
            'if (Util::findExecutable(command, getenv("PATH"), path) == NULL) {' \
            'if (Util::findExecutable(const_cast<char *>("igzip"), "${pkgs.isa-l}/bin", path) == NULL &&
                 Util::findExecutable(command, getenv("PATH"), path) == NULL) {' \
            --replace-fail 'char *ld_preload_str = (char *)getenv("LD_PRELOAD");' \
              'if (strstr(extcomp_args[0], "igzip")) unsetenv("LD_LIBRARY_PATH");
               char *ld_preload_str = (char *)getenv("LD_PRELOAD");'
        '';
      });
      # CRIU opens the root directory to resolve paths beneath it, and a
      # restored task's root and working directory to change into them.
      # O_PATH descriptors need no Landlock right, so the job that shares
      # CRIU's domain need not list every directory.
      # A process in the session of one that has exited starts below a helper
      # of CRIU's, which then exits. The job's first process adopts it only if
      # it is a subreaper by then, and CRIU sets that at the end.
      # A process that waits for a zombie to come to it looks again only once
      # another process counts itself out of a stage of the restore. But one
      # that exits has done so before, and if the rest have too, nothing ever
      # wakes it. So have it look again every 10 ms.
      criu = pkgs.criu.overrideAttrs (old: {
        postPatch = (old.postPatch or "") + ''
          substituteInPlace criu/cr-restore.c --replace-fail \
            'pr_info("Calling restore_sid() for init\n");' \
            'if (prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)) { goto err; }
             pr_info("Calling restore_sid() for init\n");'
          substituteInPlace criu/pie/restorer.c --replace-fail \
            'futex_wait_while_eq(&task_entries_local->nr_in_progress, nr_in_progress);' \
            'sys_futex((uint32_t *)&task_entries_local->nr_in_progress.raw.counter, FUTEX_WAIT,
                       nr_in_progress, &(struct timespec){ .tv_nsec = 10000000 }, NULL, 0);'
          substituteInPlace criu/mount.c --replace-fail \
            'fd = open("/", O_RDONLY | O_DIRECTORY);' \
            'fd = open("/", O_PATH | O_DIRECTORY);'
          substituteInPlace criu/files.c \
            --replace-fail 'dd_root = open_reg_fd(ri->root);' \
              'dd_root = open_path(ri->root, do_open_reg_noseek_flags, &(u32){ O_PATH });' \
            --replace-fail 'dd_cwd = open_reg_fd(ri->cwd);' \
              'dd_cwd = open_path(ri->cwd, do_open_reg_noseek_flags, &(u32){ O_PATH });'
        '';
      });
    in
    {
      homeModules.default = import ./nix/home-manager.nix { compute = self; };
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
        gpu = import ./nix/gpu-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        criu = import ./nix/criu-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        pressure = import ./nix/pressure-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        ssh = import ./nix/ssh-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
          package = self.packages.${system}.default;
        };
        power = import ./nix/power-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        update = import ./nix/update-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        limits = import ./nix/limits-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        notify = import ./nix/notify-test.nix {
          inherit pkgs;
          module = self.nixosModules.default;
          homeModule = self.homeModules.default;
        };
        local = import ./nix/local-test.nix {
          inherit pkgs nixpkgs;
          package = self.packages.${system}.default;
        };
        ffmpeg = import ./nix/ffmpeg-test.nix {
          inherit pkgs;
          package = self.packages.${system}.ffmpeg-segments;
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
              --set COMPUTE_BTRFS ${pkgs.btrfs-progs}/bin/btrfs \
              --set COMPUTE_DMTCP_PLUGIN ${snapshotPlugin} \
              --set COMPUTE_CUDA_HELPER ${cudaHelper} \
              --prefix PATH : ${
                pkgs.lib.makeBinPath [
                  pkgs.bash
                  pkgs.coreutils
                  dmtcp
                  pkgs.gzip
                  pkgs.openssh
                  pkgs.rsync
                ]
              }
            # A CRIU job's warden runs the CUDA helper inside the job's sandbox.
            wrapProgram $out/bin/compute-keeper \
              --set COMPUTE_CUDA_HELPER ${cudaHelper} \
              --prefix PATH : ${criu}/bin
          '';
          meta.license = pkgs.lib.licenses.mit;
        };
        # Encodes a video in segments. An extension that no other part needs.
        ffmpeg-segments = pkgs.writeShellApplication {
          name = "ffmpeg-segments";
          runtimeInputs = [
            pkgs.coreutils
            pkgs.ffmpeg-headless
            pkgs.gawk
            pkgs.gnugrep
          ];
          text = builtins.readFile ./extensions/ffmpeg-segments.sh;
        };
        gpu-vm = import ./nix/gpu-vm.nix {
          inherit system nixpkgs binaries;
          module = self.nixosModules.default;
        };
        # Probe whether DMTCP or CRIU can checkpoint CUDA processes. Needs an NVIDIA GPU.
        cuda-experiment = pkgs.writeShellApplication {
          name = "cuda-experiment";
          runtimeInputs = [
            criu
            dmtcp
            pkgs.python3
            self.packages.${system}.default
          ];
          text = ''exec python3 -I ${./experiments/cuda/run.py} ${binaries} "$@"'';
        };
      };
      devShells.${system}.default = pkgs.mkShell {
        COMPUTE_DMTCP_PLUGIN = snapshotPlugin;
        RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        packages = [
          dmtcp
        ]
        ++ (with pkgs; [
          cargo
          rustc
          rustfmt
          clippy
          rust-analyzer
          python3
          rsync
          nixfmt
        ]);
      };
    };
}
