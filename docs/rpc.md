# Xu stdio RPC v1

Start one `xu --mode rpc --cwd /absolute/project` process per trusted host session. Send one UTF-8 JSON object per line on stdin. Read one object per line from stdout. Route stderr separately for login or model diagnostics. A missing provider can still produce `ready` with `"(no model)"`.

A host has the same authority as the person who launched the process. In particular, `bash` runs a user command directly, `set_approve` changes the approval policy, and `export` creates a file. Never expose this channel directly to a model, a web page or an unauthenticated network client.

## Compatibility

The first event is `ready` with integer `protocol_version`, string `agent_version`, a `capabilities` array and the initial `state`. Check the protocol before sending a command. Version 1 supports `streaming`, `approvals`, `abort`, `steering`, `sessions`, `model_selection`, `compaction` and `verification`. Ignore unknown event fields. The host protocol has its own version independent of the binary version and session file format.

A command may include `protocol_version`. An unsupported version produces an error before dispatch. Older clients may omit it. Use a unique `id` for each request. The matching `response` echoes the ID and contains either `ok: true` with `data` or `ok: false` with `error`. Events can appear between requests and responses.

```jsonl
{"id":1,"protocol_version":1,"type":"get_state"}
{"id":2,"protocol_version":1,"type":"prompt","message":"Explain how tests run."}
```

A successful `prompt` response acknowledges acceptance. Wait for `prompt_finished` before sending another prompt. Use `steer` to add context to the active task, or `follow_up` for the next turn. A host should keep reading while a task runs.

## Handle approvals

The `approval` event carries the tool call's `id`, `tool`, `arguments` and `preview`. Render untrusted text safely. Show the actual command or diff and wait for the user's answer. Send the call ID as `call` and a fresh request ID as `id`. These two examples are alternatives.

```jsonl
{"id":3,"type":"approve","call":"call-id-from-event","always":false}
{"id":4,"type":"deny","call":"call-id-from-event","reason":"Keep the original file."}
```

`always: true` permits the same tool for the active session. File approvals of that kind remain limited to eligible workspace paths. Use `abort` to interrupt. Its acknowledgment confirms the cancellation request. Wait for `prompt_finished` to learn the outcome. Closing stdin during a task also cancels it. Already executed side effects remain.

## Commands

| When | Command | Fields or behavior |
| --- | --- | --- |
| Any time | `get_state` | Full session and model state while idle. During work only busy and queue data are returned |
| Idle | `prompt` | `message`, a string. The message may invoke a template or skill |
| Busy | `steer`, `follow_up` | `message` |
| Busy | `approve`, `deny`, `abort` | Approval fields as above. Abort takes no additional fields |
| Idle | `get_messages`, `get_tree`, `get_commands` | Active context, branch choices, or templates and skills |
| Idle | `get_available_models`, `list_models` | The latter accepts an optional `provider` |
| Idle | `set_model`, `cycle_model` | `model` or `modelId` with optional `provider`. Cycling accepts `backward` |
| Idle | `set_thinking`, `cycle_thinking_level` | `level` for the setter, also called `set_thinking_level` |
| Idle | `set_approve` | `mode` is `ask`, `edits` or `all` |
| Idle | `list_sessions`, `open_session`, `new_session` | Optional `all` for listing. Open takes `session`, an ID prefix or a JSONL path |
| Idle | `rewind`, `fork`, `set_name` | `entry` is required for rewind, optional for fork. Set name with `name` |
| Idle | `compact` | Optional `instructions`. The response follows compaction |
| Idle | `bash`, `export` | `command` for the shell or `path` for a new export file |
| Idle | `quit` | Wait for the reply and process exit |

## Completion

Expect `prompt_started`, any number of model, tool, retry, notice and compaction events, then `prompt_finished`. Text streams as `text.delta`. Each `tool_progress` replaces the previous output tail. Use `tool_finished.error` to determine whether a call worked. A failed tool can be followed by a successful alternative.

`prompt_finished.status` is `completed`, `cancelled`, `failed`, `refused`, `cut_off` or `limit`. Each turn reports `requests`, token `usage` and optional `cost`. Usage includes stored compaction replies. The request count is for ordinary model replies and drives `--max-turns`. When `cost` is present and `cost_incomplete` is `true`, some saved reply had no known price or usage and the amount is a lower bound. Failed requests and rejected summaries are not saved, so neither total covers them. The initial `state` and idle `get_state` use the same fields.

The result of `--check` is only in this event. Sessions do not store it, and reopening one does not show whether an earlier answer was verified. Keep the event if you need that record, and treat a turn without one as unconfirmed.

`steer` and `follow_up` belong to the operation that is running when they arrive. Any that did not enter the conversation before it ended are returned in the optional `undelivered` object, for example `{"steering":["use tabs"],"follow_up":[]}`. It appears in `prompt_finished`, or at the top level of the `response` to `compact` and `bash`, including error responses. It is absent when nothing is left. Each list keeps the order sent. Xu never carries these messages into a later prompt or session, so send them again if they still apply. A message queued during `--check` is returned even if the turn completes.

For automated checks launch the process with a trusted `--check COMMAND`. A successful verified turn requires both `status == "completed"` and `verification == "passed"`. The other verification states are `not_requested`, `skipped`, `failed` and `cancelled`. A long-lived host must inspect each event. The final process exit code cannot describe all preceding tasks.

Try the [standard-library Python client](../examples/rpc_client.py) without sending a prompt, or supply both `--model` and `--prompt` to use a configured model.
