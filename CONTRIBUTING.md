# Contributing

Issues and pull requests are welcome. This file is the setup and the exact
commands; the [README](README.md) says what Tempus does.

## Setup

Linux only. You need Rust 1.95 or newer (`rustup`). The X11, Wayland and GL libraries are loaded
at runtime (the binary links only libc, libm and libgcc_s), so a build should need no system
`-dev` packages; CI installs them anyway. `./install.sh` builds a release and installs it for
your user. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) says which file does what.

## Before you open a pull request

Run the gate; CI, the pre-commit hook and the release run the same script:

```sh
scripts/check.sh          # unsafe policy, tests, clippy with warnings as errors, security-check.sh
scripts/check.sh --fast   # unsafe policy + clippy only
git config core.hooksPath .githooks   # once per clone: run --fast before every commit
```

`docs/ARCHITECTURE.md` lists what must stay true and what is known to fall short; update it with the code.
Releases come from a `vX.Y.Z` tag that matches `Cargo.toml`: the workflow builds it and leaves a draft
release with `SHA256SUMS.txt`; sign and publish it by hand.

## Conventions

- Do not run `cargo fmt` over the whole tree: the code has its own layout and a reformat
  would bury the real change.
- Pin GitHub Actions to a full commit SHA with the version in a comment; Dependabot proposes updates.

## Issues and pull requests

Open an issue first for anything beyond a typo, saying what you want and why.
Work on a branch named `<issue number>-short-name`, and start the pull request
description with `Closes #<number>`. Make sure the commands above pass; the maintainer
merges with a rebase (linear history).
