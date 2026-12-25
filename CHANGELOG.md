# Changelog

## 0.1.0-rc.1

Release candidate. macOS on Apple silicon is the focus. Existing sessions and RPC v1 clients keep working.

- Keep queued `steer` and `follow_up` messages within the task they were sent to. RPC returns the ones that were not delivered in an optional `undelivered` field. Previously they could reach the next prompt, even in another session.
- Deliver steering that arrives during a `before_finish` hook before the task ends.
- Change only the matched bytes in an edit. Loose matching of quotes, dashes and spaces no longer normalizes the rest of the line.
- Refuse an edit whose text occurs more than once when the occurrences overlap.
- Keep the conversation when a summary is cut off, refused, empty or contains a tool call. A rejected automatic summary is not requested again for every reply of the same task.
- Retry a reply that announces a tool call without sending one, then fail the task. It used to count as completed and could pass `--check`.
- Include the price of compaction in session totals. Mark totals as incomplete with `cost_incomplete`, or `≥` in the terminal, when a saved reply has no known price or usage.
- Refuse piped input over 16 MiB instead of silently dropping the end.
- List the branches of long sessions in linear time, start faster by loading the system certificates once, and open a session by id without parsing the others.
- Read large text files once and keep only the requested lines in memory.

## 0.1.0-alpha.1

Initial independent release of Xu for Unix terminals.

- Launch the agent with `xu` and continue a session with `xu -c`. The Rust package is `xu-code`. Existing `xaya-code` and `xaya-coding code` users can keep their private homes and JSONL sessions.
- Choose text, streaming JSON, a terminal UI or versioned stdio RPC. The package includes a Python host example.
- Use Rust provider adapters with an offline catalog, seven built-in tools, command tools, skills, hooks, MCP and resumable session branches.
- Bind file proposals to the reviewed version. Revoke pending actions on cancellation. Validate session files and workspace ownership before recovering a torn tail.
- Preserve valid final entries without a newline, include summary usage in totals, and list only confirmed file operations in compacted context.
- Require an optional explicit `--check` command before accepting a turn. Stop if a finish hook continues to reject completion.
- Respect cancellation on pipelined RPC requests and when programs close their output streams early.
