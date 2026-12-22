<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/xu-dark.svg">
    <img src="assets/brand/xu.svg" width="228" height="90" alt="Xu">
  </picture>
</h1>

[简体中文](README.zh-CN.md) · [RPC guide](docs/rpc.md) · [Providers](docs/providers.md) · [Security](SECURITY.md)

Xu (序) is a terminal coding agent written in Rust. Start a task with `xu` and pick it up later with `xu -c`. You can also pipe a diff into a single question or drive a session from an editor over JSON lines. Conversations are stored locally. The model provider you select receives the prompt and the context supplied to it.

Xu runs on macOS and Linux without a desktop app, background service or Node.js runtime. The terminal interface currently uses Chinese labels. Command-line help and the host protocol are in English.

**Use a trusted checkout.** There is no sandbox. By default the agent asks before running commands or changing files. Reads can reach outside the working directory. A configured hook or MCP server can run programs. See [the trust model](SECURITY.md) before enabling project configuration.

## Install

### From source

Use Git, Rust 1.88 or newer, Cargo and a native C toolchain. The `xu-code` package installs the `xu` executable in Cargo’s bin directory.

```sh
git clone https://github.com/izenloading/Xu.git
cd Xu
cargo install --locked --path .
xu --version
```

If you already have the source, run `cargo install --locked --path .` from the project root.

### From a binary archive

Check [GitHub Releases](https://github.com/izenloading/Xu/releases) for a build matching your system. Choose `aarch64-apple-darwin` for Apple silicon or `x86_64-unknown-linux-gnu` for x86-64 Linux with glibc. Download the `.tar.gz` and its matching `.sha256` file. If there is no matching build, use the source instructions above.

Verify the download with `shasum -a 256 -c ARCHIVE.tar.gz.sha256` using the actual checksum filename. macOS archives are ad hoc signed and have no Apple notarization. Run these commands from the extracted directory.

```sh
mkdir -p "$HOME/.local/bin"
install -m 755 ./xu "$HOME/.local/bin/xu"
export PATH="$HOME/.local/bin:$PATH"
xu --version
```

## First session

Start in a trusted project. With no configured provider, the terminal still accepts `/login`, `/model` and `/help`. For an API key use `/login openai` and select API key, or export a supported provider variable before launch. Avoid placing credentials in prompts, command arguments or project files.

```sh
xu
xu --list-models openai
xu --local-port 11234 --model local/my-model
```

The last example needs a running local Chat Completions server and its actual model ID. The catalog can be queried offline. Some providers also offer subscription login or require their own CLI, app registration or cloud credentials.

| Goal | Command |
| --- | --- |
| Ask for a change and review each proposal | `xu "Fix the failing parser test and rerun it"` |
| Ask about a screenshot | `xu "Explain the layout bug" @screen.png` |
| Continue in this directory | `xu -c` |
| List or fork a conversation | `xu --list-sessions` or `xu --fork ID` |
| Review a diff with read tools | `git diff \| xu -p --tools read,grep,find,ls "Review this diff"` |
| Stream structured events | `xu --mode json --max-turns 8 "Explain the build"` |
| Require an explicit check | `xu --check 'cargo test --locked' "Fix the failing tests"` |

In the terminal, use Ctrl+Y to approve once, Ctrl+N to decline and Ctrl+C to interrupt. Use `/tree` to navigate, `/compact` to shorten context and `/quit` to leave. Rewinding a conversation does not undo filesystem changes.

Print and JSON modes reject calls requiring a person. `--approve edits` permits ordinary workspace file edits, and `--approve all` also permits arbitrary programs and out-of-workspace changes. A trusted command supplied with `--check` runs automatically after the model finishes a task. It must succeed for that task to complete. Without it, an exit status of zero alone says nothing about test results.

## State and migration

New installations use `~/.xu`. When it is absent, Xu reuses `~/.xaya-code` or `~/.xaya-coding`, in that order, without copying credentials. An explicit `XU_HOME` takes precedence over `XAYA_CODE_HOME` and `XAYA_CODING_HOME`. Use an absolute path owned by your user with mode 0700. API keys and OAuth tokens in `auth.json` are local plaintext credentials.

Replace `xaya-code` or `xaya-coding code` with `xu` and keep the same options. Use `xu -c` in the original workspace to continue the latest JSONL session. Use `--import FILE` to copy a trusted session to a different workspace. XaYa’s bounded SQLite worker sessions use a separate protocol.

## Embed and test

`xu --mode rpc` starts a long-lived stdio process. Read `ready`, check protocol version 1, correlate command acknowledgments by ID and consume events until `prompt_finished`. The [Python example](examples/rpc_client.py) can query the process without sending a model request.

```sh
python3 -I -B examples/rpc_client.py --binary xu
python3 -I -B scripts/smoke.py "$(command -v xu)"
```

The smoke test uses only Python's standard library, a scripted loopback server and temporary directories. It exercises real file operations and subprocesses. See [contributing](CONTRIBUTING.md) for the Rust, terminal and release checks.

## License

The Rust project uses [Apache-2.0](LICENSE.md). [NOTICE](NOTICE.md) credits the model metadata, defaults and adapted helper from pi. Binary archives include Cargo dependency notices.
