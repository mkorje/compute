"""Test local Nix submission from the repository root with a live Nix daemon."""

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def run(*args):
    return subprocess.check_output(args, text=True).strip()


binary = Path(sys.argv[1]).resolve()
# An offline guest names the pinned nixpkgs, whose outputs it already holds.
pkgs = os.environ.get("COMPUTE_TEST_NIXPKGS") or run(
    "nix", "eval", "--impure", "--raw", "--expr",
    "(builtins.getFlake (toString ./.)).inputs.nixpkgs.outPath")
# Jobs cannot write to /tmp when the queue lives there, and DMTCP needs it.
base = os.environ.get("COMPUTE_TEST_DIR") or os.path.expanduser("~/.cache")
os.environ.pop("TMPDIR", None)
with tempfile.TemporaryDirectory(dir=base, prefix="compute-") as tmp:
    root = Path(tmp)
    (root / "pending").mkdir()
    # The host may be a deployed worker with its own policy and monitor.
    os.environ.update(COMPUTE_QUEUE_DIR=tmp, COMPUTE_CAPACITY="")
    project = root / "project"
    project.mkdir()
    shutil.copy(Path(__file__).with_name("nix-project.nix"), project / "project.nix")
    (project / "flake.nix").write_text("""
    {
      inputs.nixpkgs.url = "path:SOURCE";
      outputs = { self, nixpkgs }:
        let project = import ./project.nix nixpkgs.legacyPackages.x86_64-linux;
        in {
          packages.x86_64-linux.demo = project.demo;
          devShells.x86_64-linux.default = project.shell;
        };
    }
    """.replace("SOURCE", pkgs))
    (project / "input").write_text("unstaged")
    demo = str(project) + "#demo"
    for kind, ref, command, expected in [
        ("--flake", demo, ["a b"], "a b"),
        ("--package", demo, ["compute-greeting", "c $d"], "c $d"),
        ("--devshell", project, ["bash", "-c", 'compute-greeting "$WORD $(cat input)"'], "ready unstaged"),
    ]:
        named = run(binary, "worker", "submit", kind, ref, "--cpus", "1",
                    "--memory", "1M", "--input", project, "--", *command)
        job = root / named
        assert (job / "roots/path").exists()
        run(binary, "queue-drain")
        assert (job / "result").read_text().strip() == "completed", (job / "log").read_text()
        assert (job / "work/result").read_text().strip() == expected
        assert not (job / "roots").exists()
        print(kind, "passed")
