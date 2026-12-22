# Contributing to Xu

Use a standalone checkout with stable Rust 1.88 or newer, a C compiler, Bash, and Python 3.9 or later for integration tests. Run commands from the checkout root. Routine tests use local fixtures and need no model account. Do not add personal configuration or recordings.

## Develop

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --locked
python3 -I -B scripts/test_tui.py -v
python3 -I -B scripts/smoke.py target/debug/xu
python3 -I -B examples/rpc_client.py --binary target/debug/xu
```

Use `cargo +1.88.0 test --locked` to check the minimum compiler. Run the [provider comparison](docs/providers.md) for changes to wire adapters or model metadata. Keep changes focused and add a failing test before fixing a regression. For CLI changes, include a terminal or subprocess test where appropriate.

## Code map

| Location | Responsibility |
| --- | --- |
| `src/main.rs`, `src/cli.rs`, `src/tui/` | Argument parsing, terminal lifecycle and user interaction |
| `src/agent.rs`, `src/tools/` | Turns, approvals, tool execution and verification |
| `src/session.rs`, `src/compact.rs` | JSONL persistence, branches and context compression |
| `src/provider/`, `src/config/`, `src/auth/` | Streaming APIs, model resolution and login |
| `src/rpc.rs` | The versioned host interface |
| `tests/code.rs` | Integration scenarios against scripted providers |

The Rust library interface is experimental. Prefer the documented [stdio contract](docs/rpc.md) in external clients. Preserve wire compatibility for clients that ignore new fields. Add an explicit protocol version for incompatible changes and test reading existing session files. Keep this repository independent of desktop and daemon workspaces.

## Build an archive

Before committing, check the name and email shown by `git var GIT_AUTHOR_IDENT` and `git var GIT_COMMITTER_IDENT`. Review `git status --short --untracked-files=all` and `git diff --cached` for private data. Distribute a verified archive. Compressing the entire working directory can expose ignored files, local paths and session transcripts.

```sh
python3 -I -B scripts/package.py
(cd dist && shasum -a 256 -c xu-code-*.sha256)
```

The script builds a release executable, checks the local dependency graph, collects dependency license texts, and validates every file in the archive. It remaps local build paths. For native macOS packaging it strips a temporary copy and applies an ad hoc signature. The checksum is a separate file. Branch pushes and pull requests build and test macOS and Linux archives in GitHub Actions.

With Zig, cargo-zigbuild and an installed target, an optional cross-build is available via `python3 -I -B scripts/package.py --target x86_64-unknown-linux-musl --zig`. Verify each archive on the matching OS before distribution. Check client registrations and licensing for the intended channels. Configure signing separately if needed. No distribution certificate or publishing credential is required for local builds.

For the source package, inspect `cargo package --list --locked` and verify a fresh clone. Keep public documents listed explicitly in `Cargo.toml` and `scripts/package.py`. Cargo's `include` patterns can pick up files ignored by Git. Run `cargo package --locked` to build and verify the crate locally. The manifest keeps registry publishing disabled.

To export a complete Git snapshot after reviewing and committing the release, run the following commands in a clean checkout. The source archive includes the CI workflow.

```sh
version="$(cargo run --quiet --locked -- --version | cut -d' ' -f2)"
mkdir -p dist
archive="xu-code-$version-source.tar.gz"
git archive --prefix="xu-code-$version/" --format=tar.gz -o "dist/$archive" HEAD
(cd dist && shasum -a 256 "$archive" > "$archive.sha256")
```

## Publish a GitHub release

1. Set the version in `Cargo.toml`, refresh `Cargo.lock` with `cargo check` and add a matching section to `CHANGELOG.md` (for example, `## 0.1.0-alpha.1`). Commit the reviewed changes to `main` and push them.
2. To preview the packages, open [Test and package](https://github.com/izenloading/Xu/actions/workflows/ci.yml), choose **Run workflow** on `main` and inspect the three artifacts. Manual runs never publish.
3. When ready to publish, tag the reviewed commit. The following example assumes `HEAD` is the intended release commit and its version is `0.1.0-alpha.1`.

```sh
git tag v0.1.0-alpha.1
git push origin refs/tags/v0.1.0-alpha.1
```

Pushing a new `v<version>` tag starts the tests again. The tag must match Cargo's version. After the macOS, Linux and Rust 1.88 jobs pass, the workflow checks the tag and checksums and publishes the two binaries, a source archive and their three SHA-256 files to [Releases](https://github.com/izenloading/Xu/releases). It uses the matching changelog section or GitHub's generated notes. A version such as `0.1.0-alpha.1` is a pre-release. A version such as `0.1.0` is a regular release.

Only the release job gets write access through GitHub's built-in token. No personal token or crates.io credentials are needed. Use a new version for changes to a published release.

See [security reporting](SECURITY.md) for sensitive findings.
