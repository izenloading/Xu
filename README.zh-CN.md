<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/xu-dark.svg">
    <img src="assets/brand/xu.svg" width="228" height="90" alt="Xu（序）">
  </picture>
</h1>

[English](README.md) · [完整使用指南](docs/guide.zh-CN.md) · [模型接入](docs/providers.md) · [RPC](docs/rpc.md) · [安全说明](SECURITY.md)

Xu（序）是用 Rust 编写的终端编程助手。输入 `xu` 开始任务，下次回到同一目录，输入 `xu -c` 接着做。它能读代码、搜索、编辑文件、执行测试，也能在本机保存和分叉会话。编辑器可以通过标准输入输出驱动它。运行时无需桌面客户端、后台服务或 Node.js。

**请在可信项目中使用。** 程序以当前用户权限运行，没有系统沙箱。读取范围可能超出工作目录。你选择的模型服务会收到任务和相关上下文。默认情况下，文件修改和命令执行需要审批。

## 安装

### 从源码安装

准备好 Git、Rust 1.88 或更新版本、Cargo 和本机 C 编译工具链。Cargo 包名是 `xu-code`，安装后的命令是 `xu`。

```sh
git clone https://github.com/izenloading/Xu.git
cd Xu
cargo install --locked --path .
xu --version
```

已有源码时，直接在项目根目录运行 `cargo install --locked --path .`。

### 从二进制包安装

在 [GitHub Releases](https://github.com/izenloading/Xu/releases) 查找适合自己系统的版本。Apple 芯片的 Mac 选 `aarch64-apple-darwin`，使用 glibc 的 x86-64 Linux 选 `x86_64-unknown-linux-gnu`。下载 `.tar.gz` 压缩包和对应的 `.sha256` 文件。如果没有匹配的版本，可以按上面的步骤从源码安装。

在下载目录用 `shasum -a 256 -c 文件名.tar.gz.sha256` 校验，将文件名替换为实际名称。macOS 包使用临时签名，未经 Apple 公证。解压后，在包内目录执行以下命令。

```sh
mkdir -p "$HOME/.local/bin"
install -m 755 ./xu "$HOME/.local/bin/xu"
export PATH="$HOME/.local/bin:$PATH"
xu --version
```

## 第一次使用

1. 在可信项目中运行 `xu`。没有模型时，输入 `/login`，按提示选择服务商和登录方式，再用 `/model` 选择模型。
2. 输入“找到失败的测试，说明原因并修复”。阅读修改预览和命令，按 Ctrl+Y 批准一次，或按 Ctrl+N 拒绝。按 Ctrl+C 中断当前工作。
3. 使用 `/session` 查看用量，`/tree` 查看会话分支，`/quit` 退出。在同一个目录用 `xu -c` 继续。切换会话分支不会回滚磁盘上的文件。

```sh
xu --list-models openai
xu --local-port 11234 --model local/my-model
xu "根据截图定位布局问题" @screen.png
git diff | xu -p --tools read,grep,find,ls "审查这次改动"
xu --check 'cargo test --locked' "修复解析器的回归测试"
```

第二行需要本机已经启动兼容 Chat Completions 的服务，并将 `my-model` 替换成实际模型 ID。最后一行演示 Rust 项目。`--check` 指定的可信 Bash 命令会在每次任务正常收尾时自动执行，检查失败时任务返回失败。省略它时，任务完成只表示对话正常结束。

## 旧版迁移

把原来的 `xaya-code` 或 `xaya-coding code` 换成 `xu`，其余参数保留。首次使用时默认目录是 `~/.xu`。如果它不存在，Xu 会依次查找 `~/.xaya-code` 和 `~/.xaya-coding`，直接沿用找到的第一个目录，不复制密钥。

如需指定目录，使用绝对路径。环境变量优先级从高到低为 `XU_HOME`、`XAYA_CODE_HOME`、`XAYA_CODING_HOME`。私有目录需要归当前用户所有，权限为 0700。`auth.json` 中的凭据以明文保存在本机。

在原工作区执行 `xu --list-sessions`，用 `--session ID` 打开已保存的 JSONL 会话。受管任务的 SQLite 记录仍由 XaYa 管理。

## 无密钥自检

在源码根目录或解压后的发行包内执行以下命令。Python 脚本只需标准库。第一条检查 RPC 握手，第二条启动本机模拟模型，用临时文件验证实际读写、修复、取消和会话恢复。

```sh
python3 -I -B examples/rpc_client.py --binary xu
python3 -I -B scripts/smoke.py "$(command -v xu)"
```

查看[贡献指南](CONTRIBUTING.md)了解构建和测试。自有项目采用 [Apache-2.0](LICENSE.md)，第三方模型数据及相关声明见 [NOTICE](NOTICE.md)。
