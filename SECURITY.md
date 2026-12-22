# Security and trust model

Xu runs with the permissions of the invoking Unix user. **There is no operating-system sandbox.** Use a trusted checkout and an isolated environment for projects you have not reviewed.

## What the switches control

- The default `ask` policy allows reads and searches, including outside the workspace. It prompts for changes and commands in the terminal or RPC. Noninteractive print and JSON runs reject calls that require approval.
- `edits` allows ordinary workspace changes without individual review. `all` allows commands and paths outside the project as well. Neither setting restricts what an authorized shell process may do.
- `--tools` selects built-in tools. Configured hooks, MCP servers and command tools have their own behavior. Credential commands and MCP processes may start during configuration or sign-in.
- Review `AGENTS.md`, `CLAUDE.md` and inherited rules. Use `--no-context-files` to skip those rules. Enable `--trust-project` only after reviewing local skills, templates and `.xu/code.json`. Review legacy `.xaya` content as well. If the new project file is absent, Xu loads `.xaya/code.json`. Trusted projects can supply skills and templates under either name. Project configuration can start programs or redirect network requests.
- `--check` directly authorizes the supplied Bash command on completed tasks. Test runners can execute project code. The command runs in the workspace with a ten-minute timeout.

## Files and sessions

Built-in edits and writes use a same-directory temporary file. An approved proposal is tied to the resolved destination and prior file version. The agent checks again just before replacement. It refuses linked destinations and non-text content. Ordinary executable permission bits are preserved. Atomic replacement changes the inode and may drop ACLs or extended metadata. A concurrent writer can still race the last check. Keep valuable work under version control.

Cancellation revokes queued work. It cannot undo side effects that already happened. Commands can create independent background processes. Interrupted tool calls without a recorded result are marked unknown on resume. Inspect the workspace before retrying them.

Keep your private home at mode 0700. Credentials in `auth.json` are plaintext. Treat session files, exports, temporary command logs and RPC transcripts as potentially sensitive. `--no-session` disables transcript persistence for the new session. It does not prevent other file or network activity. Redaction is best effort. Review what a model can read and what its provider will receive.

## Hosts and reports

Use stdio only with a trusted parent. An RPC caller can issue direct commands or change approval policy. Keep credentials, recovery codes, signing keys, real transcripts and local user paths out of issue reports. For a suspected security problem, contact the project maintainer privately through the repository hosting service before sharing a public reproduction. Include the version, OS, approval policy and a minimal test with synthetic data.
