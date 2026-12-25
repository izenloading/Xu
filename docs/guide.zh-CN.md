# Xu（序）使用指南

[安装与快速上手](../README.zh-CN.md) · [安全边界](../SECURITY.md) · [模型目录维护](providers.md)

`xu` 可以连续发起多次工具调用，默认没有固定轮数上限。程序以当前账号权限运行，没有沙箱。读取工具可能读取工作区以外的文件。对云模型的请求会包含任务、项目上下文和相关工具输出。

## 启动

```sh
xu
xu "修复失败的测试"
git diff | xu -p --tools read,grep,find,ls "审查这份改动"
xu "看看这张图" @shot.png
xu -c
```

默认目录为 `~/.xu`。如果它不存在，Xu 会按顺序沿用已存在的 `~/.xaya-code`、`~/.xaya-coding`。也可显式指定绝对路径，环境变量按 `XU_HOME`、`XAYA_CODE_HOME`、`XAYA_CODING_HOME` 的顺序取第一个已设置的值。目录权限为 0700。旧会话与配置无需转换。

## 模型与密钥

目录来自 pi 1.10.0，包含 43 家云服务商的 1,693 个对话模型。运行时无需安装 pi 或 Node.js。首次启动没有可用模型时，直接在界面输入 `/login`，登录后用 `/model` 选择。

```sh
xu --list-models openai              # 离线列出指定服务商的目录
xu --login openai-codex --login-method device-code
xu --provider openai-codex -p "解释项目结构"
xu --login google --login-method api-key
xu --provider google --list-models gemini
xu -m openai/gpt-5:high
xu --models 'openai/gpt-*:high,anthropic/claude-sonnet-*'
```

已有 pi 配置时，可先把可信的 `models.json` 和 `settings.json` 放入实际使用的私有目录，再用 `/login` 登录。只想临时使用某家服务时，可以在启动前设置下表中对应的环境变量。Xu 不会自动读写 `~/.pi/agent/`。

### 选模型

- `--list-models` 列出当前可用的 `服务商/模型`。加搜索词可按 ID 或显示名称筛选。指定服务商时，即使没有密钥，也能查看内置目录。已登记的模型无需调用远端 `GET /models`。
- `-m` 接受完整名称、模型 ID 和名称片段。多个已登录服务商有同名模型时，用 `--provider` 消除歧义。只给 `--provider` 会选该服务商的默认模型。指定服务商后优先匹配完整 ID，包含斜杠的名称会原样保留，例如 `--provider openrouter -m openrouter/auto`。完整 ID 优先于末尾的 `:high` 等推理等级。用 `--thinking` 单独指定等级。
- `--models` 接受逗号分隔的名称和通配符，可给每项指定推理等级。新会话默认使用第一项，`Ctrl+P` 按顺序切换。会话内还可用 `/model` 选择其他模型。等级按目标模型的能力调整，`Shift+Tab` 只轮换支持的等级。
- 没指定模型时，先恢复会话里的选择。新会话依次看命令行的 `--models`、`code.json` 的 `model`、`enabledModels`、可用的 pi 默认模型和已配置凭据的服务商。仍未选中时尝试 `local`（默认 `127.0.0.1:11234`）。显式指定 `--local-port` 时优先尝试本机端口。
- Xu 使用自己的用户配置目录，默认为 `~/.xu`。已有旧目录时参照上面的迁移规则。可将可信的 pi `models.json` 和模型偏好放入这个目录。`settings.json` 识别 `defaultProvider`、`defaultModel`、`defaultThinkingLevel`、`modelThinkingLevels` 和 `enabledModels`。`/default` 把当前模型和等级写入 `code.json`。
- `/model` 和 `/reload` 会重新读取模型配置。`/reload` 尽量保留当前模型和手动选择的推理等级。`-c` 续接会话时沿用原模型的等级，`-c -m` 换模型时会读取新模型的偏好。

### 登录与退出

`/login 服务商` 和 `xu --login 服务商` 提供相同的方式。用方向键或编号选择登录方式。浏览器登录需要手动打开显示的链接，界面里用 `Ctrl+Y` 复制，`Esc` 取消。设备码模式在登录页输入屏幕上的短码。请勿把回调链接、授权码或密钥发给模型。

| 服务商 | 可用的登录方式 |
| --- | --- |
| `openai` | API 密钥或 ChatGPT 浏览器授权 |
| `openai-codex` | ChatGPT 浏览器授权或设备码 |
| `anthropic` | API 密钥、浏览器授权或复制授权码 |
| `github-copilot` | API 密钥或 GitHub 设备码，企业实例可选 `enterprise` |
| `openrouter`、`radius` | API 密钥或浏览器授权，Radius 还支持设备码 |
| `kimi-coding`、`xai`、`meta` | API 密钥或设备码 |
| `google-ai-ultra` | Google 浏览器授权，需同时设置 `XU_GOOGLE_CLIENT_ID` 和 `XU_GOOGLE_CLIENT_SECRET`。两者都未设置时，兼容原来的 `XAYA_GOOGLE_CLIENT_ID` 和 `XAYA_GOOGLE_CLIENT_SECRET` |
| `amazon-bedrock` | Bearer 令牌、`aws-profile` 或 `credential-chain` |
| `google-vertex` | API 密钥、`adc` 或 `service-account`，后两者需项目和区域 |
| `cloudflare-workers-ai`、`cloudflare-ai-gateway` | API 密钥和账号 ID，网关还需网关 ID |

授权范围和可用模型由账号及服务商决定。命令行可显式传 `--login-method browser`、`device-code`、`copy-code` 或 `api-key`。支持密钥的服务商在管道输入时默认从标准输入读密钥。多字段凭据按提示顺序每行一个值，全部填写完成才保存。

密钥优先级从高到低为 `--api-key`、`auth.json`、服务商配置的 `apiKey` 和环境变量。临时密钥只用于明确选定的服务商，命令行参数可能留在 shell 历史中。建议用 `/login` 隐藏输入。也可输入 `!security find-generic-password -ws anthropic` 等命令。保存在 `auth.json` 的密钥命令首次请求时执行并缓存，`models.json` 中的密钥和请求头命令每次请求重新执行。

`auth.json` 接受 pi 的 `api_key` 和 `oauth` 记录。Xu 写入时权限为 `0600`，每次请求前重新检查凭据，并按需刷新过期的令牌。建议单独登录，避免两个程序同时轮换复制过来的同一个刷新令牌。`/logout 服务商` 或 `--logout 服务商` 删除本地记录，环境变量仍生效。退出后如果当前服务商没有其他可用凭据，界面会等待你重新选择模型。

### 环境变量

| 服务商 | 环境变量 |
| --- | --- |
| `anthropic` | `ANTHROPIC_AUTH_TOKEN`、`ANTHROPIC_OAUTH_TOKEN` 或 `ANTHROPIC_API_KEY`，也可用联合身份凭据 |
| `openai`、`google` | `OPENAI_API_KEY`、`GEMINI_API_KEY` 或 `GOOGLE_API_KEY` |
| `azure` | `AZURE_OPENAI_API_KEY`，另需 `AZURE_OPENAI_BASE_URL` 或 `AZURE_OPENAI_RESOURCE_NAME`。用 `AZURE_OPENAI_DEPLOYMENT_NAME_MAP=模型=部署,...` 映射部署名 |
| `amazon-bedrock` | `AWS_BEARER_TOKEN_BEDROCK`、`AWS_PROFILE` 或 AWS 访问密钥。临时密钥可带 `AWS_SESSION_TOKEN`，复杂角色和 SSO 配置需可用的 AWS CLI |
| `google-vertex` | `GOOGLE_CLOUD_API_KEY` 或 ADC 文件配合 `GOOGLE_CLOUD_PROJECT` 和 `GOOGLE_CLOUD_LOCATION`。外部账号凭据需可用的 gcloud CLI |
| Cloudflare | `CLOUDFLARE_API_KEY`、`CLOUDFLARE_ACCOUNT_ID`，网关另需 `CLOUDFLARE_GATEWAY_ID` |
| `openrouter`、`deepseek`、`mistral`、`groq`、`cerebras`、`xai`、`nvidia`、`fireworks`、`together`、`baseten`、`zai`、`minimax`、`meta`、`xiaomi`、`radius` | 服务名大写加 `_API_KEY` |
| `vercel-ai-gateway`、`huggingface`、`kimi-coding`、`ant-ling` | `AI_GATEWAY_API_KEY`、`HF_TOKEN`、`KIMI_API_KEY`、`ANT_LING_API_KEY` |
| `moonshotai`、`moonshotai-cn` | `MOONSHOT_API_KEY` |
| `opencode`、`opencode-go` | `OPENCODE_API_KEY` |
| `github-copilot` | `COPILOT_GITHUB_TOKEN` |
| `zai-coding-cn`、`minimax-cn` | `ZAI_CODING_CN_API_KEY`、`MINIMAX_CN_API_KEY` |
| Qwen 和 Xiaomi Token Plan | 按团队、个人和区域选择变量，如 `QWEN_TOKEN_PLAN_TEAM_API_KEY` 和 `XIAOMI_TOKEN_PLAN_CN_API_KEY`。完整映射位于源码 `src/config/catalog.rs` |
| `local`、`ollama`、`lmstudio` | 无需密钥 |

旧名称 `gemini`、`moonshot` 和 `azure-openai-responses` 分别对应 `google`、`moonshotai` 和 `azure`。

同一环境变量可能让多个服务商同时可用。以下列出没有其他偏好时的选择顺序。如需固定区域或套餐，直接指定 `--provider`，也可以在界面中用 `/model` 选好后执行 `/default`。

| 共享配置 | 优先选择 | 指定另一项 |
| --- | --- | --- |
| `MOONSHOT_API_KEY` | `moonshotai` | `--provider moonshotai-cn` |
| `OPENCODE_API_KEY` | `opencode` | `--provider opencode-go` |
| Cloudflare 的密钥、账号和网关 ID | `cloudflare-workers-ai` | `--provider cloudflare-ai-gateway` |
| `QWEN_TOKEN_PLAN_API_KEY` | `qwen-token-plan` | `--provider qwen-token-plan-individual` |
| `QWEN_TOKEN_PLAN_CN_API_KEY` | `qwen-token-plan-cn` | `--provider qwen-token-plan-individual-cn` |

### 自定义服务和代理

在私有目录的 `models.json` 中配置服务商。

```json
{
  "providers": {
    "anthropic": { "baseUrl": "https://proxy.example.com" },
    "company": {
      "baseUrl": "https://llm.example.com/v1",
      "api": "openai-completions",
      "apiKey": "$COMPANY_LLM_KEY",
      "headers": { "x-team": "${TEAM_ID}" },
      "models": [{
        "id": "coder", "name": "Company Coder",
        "contextWindow": 200000, "maxTokens": 32000, "input": ["text", "image"],
        "reasoning": true, "thinkingLevelMap": { "high": "max", "off": null },
        "cost": { "input": 1, "output": 4, "cacheRead": 0.1, "cacheWrite": 1 }
      }],
      "modelOverrides": {}
    }
  }
}
```

- 私有配置里的 `baseUrl` 可将内置服务商改走代理，凭据也会发给代理。仅使用可信地址。非本机地址必须使用 HTTPS。受信项目里的地址覆盖不会自动获得用户保存的密钥。
- `apiKey` 和请求头的值可用字面量、`$变量`、`${变量}` 或 `!命令`。用 `$$` 和 `$!` 表示字面的 `$` 和 `!`。只在可信配置中使用命令。
- `api` 支持 `anthropic-messages`、`openai-responses`、`openai-completions`、`openai-codex-responses`、`azure-openai-responses`、`google-generative-ai`、`google-vertex`、`google-interactions`、`bedrock-converse-stream`、`mistral-conversations` 和 `pi-messages`。Claude 地址可以省略末尾的 `/v1`。
- `models` 中与内置 ID 同名的定义会替换原模型。只改几个字段时用 `modelOverrides`。`thinkingLevelMap` 中的 `null` 表示该等级不可选。`samplingParamsByThinkingLevel` 按调整后的等级覆盖 `samplingParams`。`cost.tiers` 可按输入量分档。
- `compat` 支持按接口配置推理格式、缓存、工具和路由。例如兼容接口可设 `"compat": {"maxTokensField":"max_tokens","supportsDeveloperRole":false}`。`inputLimits` 控制图片缩放、图片数量和请求字节上限。切换模型时会按新模型的限制处理已有图片。
- 自建 Radius 网关可在 `providers` 中加入 `"team": {"baseUrl":"https://gateway.example.com","oauth":"radius"}`。执行 `/login team` 后，Xu 从同一网关的 `/v1/config` 获取账号可用的对话模型，写入 `models-store.json`。也支持旧凭据中的 `gatewayConfig`。账号目录会替换内置目录，`modelOverrides` 仍然生效。切换到该网关后用 `/reload` 刷新。手工声明 `models` 时使用手工列表，临时密钥查到的目录不会覆盖保存的账号。

切换云端模型会把当前上下文和工具结果发送给新服务商。对于不支持图片的模型，通常会用文本提示替换图片。`pi-messages` 按协议把上下文连同图片交给网关处理，即使最终模型只接收文本。需要隔离历史时，先使用 `/new` 新建会话。

## 审批

| `--approve` | 直接执行 | 需要批准 |
| --- | --- | --- |
| `ask`（默认） | 读取、搜索（不限于工作区） | 修改文件、运行命令 |
| `edits` | 另加工作区内的文件修改 | 命令、工作区外的文件，以及 `.git`、`.xu`、`.xaya`、`.xaya-code`、`.xaya-coding` 下的文件 |
| `all` | 全部 | 无 |

界面里按 `Ctrl+Y` 批准一次，`Ctrl+A` 在本会话内放行同一工具，`Ctrl+N` 拒绝，输入框里的文字会作为理由告诉模型。`Ctrl+A` 放行的文件修改仍限于工作区内。

`--print` 和 `--mode json` 没有人审批，需要批准的调用会直接拒绝并告诉模型。只想让它阅读时，用 `--tools read,grep,find,ls`。

内置 `edit` 和 `write` 的审批与特定目标、原文件版本和待写内容绑定。预览后文件有变化时本次写入失败。请重新读取并生成修改。程序通过同目录临时文件替换文本文件，拒绝直接修改符号链接、硬链接和二进制文件。已开始的命令和已发生的修改不会因取消而自动回滚。

## 界面操作

| 按键 | 作用 |
| --- | --- |
| `Enter` | 发送。运行中则插话，在当前工具结束后送达 |
| `Alt+Enter` | 运行中排到最后，等模型停下再送达 |
| `Esc`、`Ctrl+C` | 中断。未送达的内容会放回输入框 |
| `Tab` | 补全 `@文件` 和 `/命令` |
| `Shift+Tab` | 切换思考强度 |
| `Ctrl+P`、`Ctrl+Shift+P` | 向前、向后切换模型（反向切换需终端能区分组合键） |
| `Ctrl+O`、`Ctrl+T` | 展开工具输出、隐藏思考 |
| `PgUp`、`PgDn` | 翻看记录 |

| 命令 | 作用 |
| --- | --- |
| `/login`、`/logout` | 登录服务商、清除本地凭据，可带服务商名称 |
| `/model`、`/thinking`、`/approve` | 在会话中切换模型、思考强度、审批方式。`/default` 把前两项存为默认 |
| `/new`、`/resume`、`/name` | 新建、打开、命名会话 |
| `/tree` | 回到某条消息之前重新提问，原来的分支保留 |
| `/fork`、`/clone` | 从某条消息之前，或从当前位置复制成新会话 |
| `/compact 重点` | 立即压缩上下文 |
| `/export 文件`、`/copy` | 导出 `.html` 或 `.jsonl`，复制最后的回答 |
| `/session`、`/reload` | 查看用量与费用，重新读取模型配置、规则和技能 |
| `!命令`、`!!命令` | 自己运行命令。前者把输出告诉模型，后者不告诉 |

`/tree` 只回退对话，不会还原文件。需要还原文件请用 Git。

## 会话

会话保存在私有目录的 `code-sessions/` 下，每条消息先写盘再继续。命令行可用 `-c` 续接最近的会话，`--session ID` 打开指定会话，`--fork ID` 复制，`--import 文件` 导入，`--no-session` 不留记录，`--list-sessions` 列出。

进程意外退出时，没有结果的调用会标为结果未知，不会自动重跑。

上下文接近窗口上限，或服务返回超长错误时，会先让模型把较早的内容写成摘要再继续。完整记录仍在会话文件里。

## 规则、技能和模板

- 默认读取私有目录，以及从根目录到工作区各级的 `AGENTS.md`（没有时读 `CLAUDE.md`，`AGENTS.override.md` 优先）。`--no-context-files` 关闭。
- 技能来自私有目录的 `skills/*/SKILL.md` 和 `~/.agents/skills`。提示里只列名称和说明，模型需要时才读正文。也可以用 `/skill:名称` 直接调用。
- 模板来自私有目录的 `prompts/名称.md`，用 `/名称 参数` 调用。支持 `$1`、`$2` 和 `$ARGUMENTS`。

加 `--trust-project` 后，Xu 会读取项目的 `.xu/code.json`。这个文件不存在时才尝试 `.xaya/code.json`。项目配置可以运行程序或改变请求地址，请先检查内容。项目技能与模板按 `.xu`、`.xaya`、`.agents`、`.claude` 的顺序查找，同名项优先使用靠前的版本。

## 配置 `code.json`

放在当前私有目录中。所有字段都可省略，写错字段名会报错。

```json
{
  "model": "local/my-model",
  "thinking": "medium",
  "approve": "ask",
  "compaction": { "enabled": true, "reserve_tokens": 16384, "keep_recent_tokens": 20000 },
  "retry": { "max": 3, "base_ms": 2000 },
  "mcp": {
    "files": { "command": ["my-mcp-server", "--stdio"] },
    "search": { "url": "https://mcp.example.com/mcp" }
  },
  "commands": [{
    "name": "ticket",
    "description": "Read a ticket by id",
    "parameters": { "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] },
    "command": ["/usr/local/bin/ticket-json"]
  }],
  "hooks": {
    "before_tool": [{ "tool": "bash", "command": ["/path/to/guard"] }],
    "after_tool": [{ "tool": "edit", "command": ["/path/to/lint"] }],
    "before_finish": [{ "command": ["/path/to/check"] }]
  }
}
```

- 服务商写在 `models.json` 里（见上文）。`code.json` 也可以有 `providers`，字段相同，两边都写时以 `code.json` 为准。
- 命令工具从标准输入收到 JSON 参数，标准输出就是结果。MCP 和命令工具都按“运行命令”审批。
- 钩子从标准输入收到 JSON。`before_tool` 退出码为 2 时拦截该调用，钩子本身无法启动时也会拦截。`after_tool` 的输出附在结果后面。
- `before_finish` 退出码为 2 时，把标准错误交给模型继续处理，每个任务最多反馈三次。若下一次收尾仍被拒绝，任务失败。无法启动、超时或被信号终止也会使任务失败。其他正常退出码均放行。如需任何非零退出码都阻止完成，请使用 `--check`。

启动命令、钩子与 MCP 时会移除已识别的凭据环境变量。工具输出会遮盖已识别的较长密钥。子进程仍有当前用户的文件访问权限，请审查命令和 MCP 配置。

## 程序调用

`--mode json` 逐行输出事件，最后一条是 `prompt_finished`。`--max-turns N` 限制模型回复次数。退出码 0 表示完成，1 表示运行失败、拒绝或达到上限，参数错误返回 2，取消返回 130。`-p` 模式遇到验收失败时只输出标准错误诊断，脚本应先检查退出码再使用答复。交互界面和 RPC 可在单次任务失败后继续使用。

用户通过 `--check 'cargo test --locked'` 显式提供的 Bash 命令会在每次任务正常结束前自动运行，上限为 600 秒。选择适合项目的可信命令。检查结果不自动发送给模型。JSON 模式的 `prompt_finished.verification` 取值为 `not_requested`、`skipped`、`passed`、`failed` 或 `cancelled`。自动合入前应同时检查 `status` 和 `verification`，探索过程中的单个命令失败不等于最终验收失败。

`--mode rpc` 从标准输入逐行读取命令。每条命令可带 `id`，响应会原样带回该值。请先检查 `ready.protocol_version` 为 1。见 [RPC 协议](rpc.md)。

```jsonl
{"id":1,"type":"prompt","message":"修复失败的测试"}
{"id":2,"type":"approve","call":"事件 approval 里的 id","always":false}
```

| 时机 | 命令 |
| --- | --- |
| 空闲时 | `prompt`、`bash`、`compact`、`get_available_models`、`set_model`、`cycle_model`、`set_thinking`、`set_thinking_level`、`cycle_thinking_level`、`set_approve`、`set_name`、`new_session`、`open_session`、`rewind`、`fork`、`export`、`get_messages`、`get_tree`、`get_commands`、`list_models`、`list_sessions`、`quit` |
| 运行中 | `steer`、`follow_up`、`approve`、`deny`、`abort` |
| 随时 | `get_state` |

`steer` 和 `follow_up` 只属于发送时正在运行的操作。结束时仍未送达的内容放在可选字段 `undelivered` 中，位于 `prompt_finished` 事件，或 `bash`、`compact` 的响应顶层。Xu 不会把它们带入之后的任务或会话，仍需要时请重新发送。

查询模型和切换模型的请求示例如下。每条命令单独占一行，`get_available_models` 的响应在 `data.models` 中列出可用模型的能力和限制，省略密钥、地址与认证头。原有的 `{"type":"set_model","model":"服务商/模型"}` 写法继续可用。

```jsonl
{"id":3,"type":"get_available_models"}
{"id":4,"type":"set_model","provider":"openai","modelId":"gpt-5.4"}
{"id":5,"type":"set_thinking_level","level":"high"}
{"id":6,"type":"cycle_model"}
```

关闭标准输入会中断正在运行的任务并退出。
