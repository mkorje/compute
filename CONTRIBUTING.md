# Contributing to compute

## Issues

Everything to do is an [issue](https://github.com/mkorje/compute/issues), so
look for one before you open another or start on a change. The
[`good first issue`](https://github.com/mkorje/compute/labels/good%20first%20issue)
label marks those that suit a first contribution. Only maintainers can set
labels and fields, which
[docs/development.md](docs/development.md#issues) describes.

Report a security problem [privately](docs/security.md#reporting-a-security-problem)
instead.

## Making a change

`nix develop` has all the tools, or review `.envrc` and run `direnv allow`.
[docs/development.md](docs/development.md) shows which file holds what and how
to run the tests, and [docs/design.md](docs/design.md) what has been decided.
[AGENTS.md](AGENTS.md) says what the code has to keep to, part by part. Coding
agents read it first, but it holds for people too.

- Prefer general fixes to special cases for a single symptom.
- When behaviour changes, update `docs/`, `src/help.rs` and AGENTS.md in the
  same commit, and add a test that the flake check runs. A test that needs a
  live host or a real GPU is an optional extra, and a virtual machine test
  covers the same behaviour.
- Record a decision that should last in docs/design.md.
- Keep README.md a short introduction and put details in `docs/`.
- Keep reusable NixOS and Home Manager modules in this flake, and host
  configuration outside it.
- compute has no dependencies. Declare a C function in the module that needs
  it, and move it to `src/sys.rs` once a second one does.

## Pull requests

Open a new pull request for each change, from a branch off this
repository's current main. Put `Closes #N` in the description if it finishes an
issue. GitHub then links the two and closes the issue at the merge. What you
leave for later becomes an issue of its own, rather than a note in the
repository.

Format the code in `nix develop` before you commit, or the checks fail:

```sh
cargo fmt
nixfmt flake.nix nix/*.nix tests/*.nix
```

There is no need to run the tests yourself. GitHub Actions runs them on the
pull request and shows the result there. In a first pull request they wait
until a maintainer has approved the run.

Pull requests are rebased onto main, not squashed, so every commit lands in
its history. Keep that history clean:

- Make each commit one focused step, with a message that explains it.
- Fold later fixes into the commit that they correct, with `git rebase -i`,
  and force-push the branch.
- If main has changed the same lines, rebase the branch onto it rather than
  merge main into the branch.
