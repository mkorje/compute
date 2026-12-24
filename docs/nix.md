# Nix environments

Jobs see only the worker's system and the Nix store, so a job's programs
either exist on the worker already or arrive with the job. Choose at most
one environment per job, and pass working files separately with
`--input`.

```sh
compute submit --devshell . --cpus 8 --memory 16G --input . -- python experiment.py
compute submit --flake .#simulation -- --iterations 100000
compute submit --package nixpkgs#sage --input . -- sage calculation.sage
```

- `--flake INSTALLABLE` builds a package and runs its sole executable, or
  the one named by the attribute after `#`, with the words after `--` as
  its arguments. Keep the `--` even with no arguments. Use `--package`
  for packages with several executables. Flakes that expose only apps are
  not supported.
- `--package INSTALLABLE` builds a package and puts its `bin` directory
  first on `PATH`.
- `--devshell FLAKE` resolves a development shell's profile. The worker
  writes its activation script offline at submission, and Bash loads it,
  shell hook included, in the job's directory before running the command.
  Use only shells you trust, with hooks that need no terminal.

The client builds for its own system, so choose a compatible worker. It
copies the closure to the scheduler with `nix copy` over `ssh-ng`, using
the same SSH alias, before uploading inputs, and the scheduler copies it
on to the worker. The scheduler and worker must accept the closure under
their store's trust policy. Locally built paths therefore need a
signature from a key that both trust (see below). Unsigned outputs can be
refused even when SSH login works, and a failed copy stops the
submission.

The copy covers only Nix references, so include other files with
`--input`. Flake evaluation follows Nix's usual source filtering, so
untracked files in a Git checkout can be staged as inputs while missing
from the flake build. The package includes Bash from the same nixpkgs as
DMTCP. Keep the workload's glibc compatible too, especially for
development shells.

## Signing locally built closures

compute leaves the store's trust policy to your Nix configuration. On
each client that builds, create a key once:

```sh
nix-store --generate-binary-cache-key compute-1 PRIVATE PUBLIC
```

Keep PRIVATE readable only by root, outside the store, and set
`nix.settings.secret-key-files` to its path. The daemon then signs every
path it builds. Sign paths built earlier once with
`nix store sign --key-file PRIVATE --recursive STORE_PATH`. On the
scheduler and each worker, add the contents of PUBLIC to
`nix.settings.trusted-public-keys`. The scheduler forwards signed paths
unchanged, so both must trust the original signer.

Anyone holding PRIVATE can add any store path to those machines, so
protect it like their root accounts.

## Garbage collection

Jobs register garbage collector roots for the store paths in their
arguments, the resolved executable and their environment. They hold them
from submission, so `nix-collect-garbage` keeps a job's programs while it
waits or sits between checkpoints. The roots go when the job finishes and
its result is published. Running processes are always protected, but
paths that a stopped job reaches only through environment variables or
files are not. Name them in the command instead.
