# Contributing to cetra

Issues and pull requests are welcome. For a large change, open an issue first so we can agree on the approach before you write the code.

## Build and test

The required tools are listed in [`AGENTS.md`](AGENTS.md) (section Commands): `rustup`, `just`, `cargo-deny`, `cargo-nextest`, Node, `pnpm` and `uv`.

Run `just check` before you open a pull request. It must pass. Run `just fmt` to format the Rust, web, TypeScript SDK and Python SDK code.

## Pull requests

- Make small commits, each with a short imperative subject (for example `Add WAL group commit`).
- A user-visible change adds a line to `CHANGELOG.md` under `[Unreleased]`, and updates its page under `website/src/content/docs/docs/`.
- Every behaviour change comes with tests.

## Licensing of contributions

The repository is MIT licensed by default. Some directories are under other licences; see [`LICENSE`](LICENSE) for the full list:

- `crates/server/src/ee/`, `crates/token/`, `crates/saml/`, `web/src/ee/` and `tools/license/` are under the Elastic License 2.0.
- `crates/format/` is under the Apache License 2.0.

A contribution is licensed under the licence of the files it changes. Every commit of a pull request must carry a `Signed-off-by: Name <email>` line. Use `git commit -s` to add it. The sign-off certifies the [Developer Certificate of Origin 1.1](https://developercertificate.org/).

## Security

Do not report security problems in a public issue. See [`SECURITY.md`](SECURITY.md).

## Coding agents

Coding agents follow [`AGENTS.md`](AGENTS.md), which holds the project's rules and source-of-truth documents.

## Code of conduct

This project follows the [Code of Conduct](CODE_OF_CONDUCT.md).
