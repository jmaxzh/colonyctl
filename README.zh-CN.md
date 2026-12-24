# colonyctl

**让你的编码 agent 把活派给你所有机器上的 Codex、Claude Code 等 agent。手机、屏幕这类真实设备按租约独占，不会被两个任务同时占用；每一步、每个 token 都有记录。**

[English](README.md)

> **状态：预发布（M2）。** 支持 Codex 和 Claude Code，可以用一台或多台机器。M1a 时在 Windows 和 macOS 上用真的 Codex 手工验证过快速上手；多台机器要用到的安装、隧道和 worktree，目前只用替身程序测过；Claude Code 的支持没有用真命令行测过（[怎么测的](#claude-code-的支持和测试方式)）。架构写在 [docs/architecture.md](docs/architecture.md) 和[决策记录](docs/adr/)里，进度见下方路线图。

![看板设计稿（虚构数据）](docs/assets/board-design-mock.png)

*看板设计稿，数据是虚构的。看板只用来查看和停止任务，派任务由编排 agent 负责。*

## 适合谁

- 有多台机器（Windows、macOS、Linux），想让一个 agent 统筹分派任务。
- 要在真机、真屏幕上跑验收，不能让两个任务同时抢同一台手机。
- 想用能直接查询的数据，比较不同 agent、模型、提示词在花费、用时和结果上的差别。

**什么时候别用：** 只有一台机器、只想并行跑几个 agent，用 Orca、agent-orchestrator 或 agent 自带的子代理更省事。需要托管服务或多人权限管理的，colonyctl 目前也做不到。

## 它做什么

- **agent 是一份定义**：起个名字，写清用哪个命令行（Codex、Claude Code，或任何支持 [ACP](https://agentclientprotocol.com) 的 agent）、模型、推理强度、提示词、MCP、技能、权限。派任务时按名字指定，还可以给单个任务临时追加配置。
- **调度时照顾真实设备**：任务写明需要什么（`phone`、`screen`、`platform = "macos"`）。设备空不空闲，由接着这台设备的节点判断。两个任务不会共用同一台设备，主人正在用的机器也不会被打扰。
- **不丢事件，不重复执行**：节点先把事件存到本地再发送，调度端写进数据库后才回确认。每次执行最多跑一次，崩溃后你会看到"丢失"，不会被悄悄重跑。
- **数据可以拿来分析**：每个任务都会记下：
  - agent 命令行的原始输出和每一步操作；
  - 每次 API 请求的用量、额度；
  - agent 自带的 OpenTelemetry 遥测和原生会话记录；
  - 运行时的具体定义和环境。
  
  做实验时，每个任务被分到哪一组也会记录。这些数据可以直接用 DuckDB、pandas、Polars 查询。
- **agent 来派，人来看**：编排 agent 用命令行或 MCP 派任务。人看的是一个安静的看板：哪些在跑、跑了多久、哪些安静太久可能卡住了、结论是什么，外加一个停止按钮。

## 它不是什么

- 不是 IDE 或聊天界面，不替代 Codex、Claude Code 自己的界面。
- 不是托管服务。所有东西都跑在你自己的机器上，数据也留在那里；colonyctl 不为自己收集任何遥测。
- 不经手登录。colonyctl 启动的是你自己装好、登录好的 agent 命令行，从不接触你的登录凭据。

## Claude Code 的支持和测试方式

colonyctl 启动的是你自己装好、登录好的 `claude` 命令行（无界面的 stream-json 模式，`claude -p`），不用 Agent SDK（[ADR 0007](docs/adr/0007-launch-users-claude-cli.md)）。每个任务有自己的 MCP（`--mcp-config` 加 `--strict-mcp-config`）、打包成插件的技能、事先定好的会话 id，权限按定义收窄。

- **原生 Windows**：Claude Code 的沙箱不支持原生 Windows，所以 `workspace-write` 任务能改文件，但没有命令行工具。请装原生版（`claude.exe`）：npm 装的 `claude.cmd` 要经过 `cmd.exe`，`colonyctl doctor` 会提醒。
- **你自己的 Claude Code 设置**：如果它会让 `workspace-write` 任务改到工作区外面，节点会拒绝这个任务，并说明要改哪个文件、哪个键。`colonyctl doctor` 会查你自己的设置和 `workspace_roots` 里列出的目录，但不查这些目录下面的各个仓库。涉及的设置有：
  - `permissions.additionalDirectories`；
  - 不带路径，或者路径是绝对路径、`~`、含 `..` 的 `Edit`、`Write` 允许规则；
  - macOS 和 Linux 上还有 `sandbox.excludedCommands`，以及指向工作区外的 `sandbox.filesystem.allowWrite`。

colonyctl 的测试从不运行真的 `claude` 命令行（[ADR 0018](docs/adr/0018-claude-code-without-real-cli.md)）。运行时照 Claude Code 的官方文档和 Agent SDK 公开的 TypeScript 类型来写，核对的版本和日期见 [docs/validation.md](docs/validation.md#claude-code-documentation-check-2026-12-23) 和 `colonyctl doctor`。测试用手写的 stream-json 样例，加一个只接受官方文档所列参数的替身程序 `fake-claude`。除了早期一次小验证（S5）确认过几个参数，项目没有用真命令行检查过。任务表现不对时，可以看它的原始输出存档，里面是 Claude Code 实际发来的内容。

## 快速上手（预发布）

> **colonyctl 还是预发布版本。** 先在一台机器上跑起来，再[添加别的机器](#添加另一台机器)。端到端测试驱动的是真实的调度端、节点程序和运行时，但 agent 本身换成了替身程序：讲 Codex `app-server` 协议的 `fake-codex`，和 `fake-claude`。M1a 时用真的 Codex 手工验证过快速上手的步骤（0.180.0-alpha.5，Windows 11 上的 Codex 应用和 macOS 上 ChatGPT.app 里带的那份）：只读和写入任务、沙箱、停止任务、`up` 被强行结束后的恢复。M1b 给 Codex 新加的部分（技能、遥测、每次请求的用量）用同一个版本验证过：macOS 上用真的模型，Windows 上模型接口换成了替身（[验证记录](docs/validation.md)）。Linux 上还没有用真的 Codex 验证过。可能有不少毛糙的地方，数据目录请和重要的东西分开。

需要：[Rust](https://rustup.rs)（stable）、[Node.js](https://nodejs.org) 22 及以上和 [pnpm](https://pnpm.io) 10（构建看板用），以及装好并已登录（`codex login`）的 [Codex 命令行](https://github.com/openai/codex)；要跑 Claude Code 任务，还需要装好并已登录的 [Claude Code](https://code.claude.com/docs)（见[下文](#运行-claude-code-任务)）。下面以 Windows 为主，macOS 和 Linux 只在不同之处注明。

**1. 从源码构建并安装。** 看板在构建时嵌入二进制，所以先构建看板：

```powershell
git clone https://github.com/jmaxzh/colonyctl
cd colonyctl
cd web; pnpm install --frozen-lockfile; pnpm build; cd ..
cargo install --path crates/colonyctl --locked
```

`cargo install` 把 `colonyctl` 装到 `~/.cargo/bin`，rustup 已把它加进 `PATH`。macOS 和 Linux 命令相同。

**2. 写入初始配置。** 指定允许任务工作的目录：

```powershell
colonyctl init --workspace-root C:\src
```

它在 colonyctl 的数据目录里写入 `colonyctl.toml`（调度端配置，带一个名为 `coder` 的 agent）和 `node\node.toml`（这台机器允许做什么）。数据目录在 Windows 上是 `%LOCALAPPDATA%\colonyctl`，macOS 上是 `~/Library/Application Support/colonyctl`，Linux 上是 `~/.local/share/colonyctl`；设置 `COLONYCTL_HOME` 可以换成别的目录。

**3. 检查 `node.toml`。** 打开数据目录里的 `node\node.toml`：

- `workspace_roots` 列出任务可以运行的目录（绝对路径；为空则哪里都不允许），需要的话在这里添加。
- 运行 `colonyctl doctor`。如果它找不到 Codex（Windows 上 Codex 应用把 `codex.exe` 放在应用包里，colonyctl 会去那里找；npm 等其他方式装的必须在 `PATH` 上），就指定可执行文件：

  ```toml
  [runtimes.codex]
  executable = 'C:\path\to\codex.exe'
  ```

**4. 启动调度端和本机节点。** Windows 上要在桌面会话里运行（不要通过 SSH）：Codex 的沙箱在桌面会话之外不能工作，通过 SSH 启动的节点会拒绝 `read-only` 和 `workspace-write` 任务。

```powershell
colonyctl up
```

它会打印一个一次性的看板链接 `http://127.0.0.1:7600/board/login?code=...`，10 分钟内有效，用浏览器打开即可。链接过期或已用过时，在 `up` 运行期间执行 `colonyctl board` 即可打印新链接。按 Ctrl+C 停止调度端和节点；这时还在跑的任务随节点一起结束，节点下次启动时报告为"丢失"，不会被重跑。

**5. 派发第一个任务并等它完成。** 在另一个终端里：

```powershell
colonyctl dispatch --agent coder --workspace C:\src\my-repo --prompt "List the TODO comments in this repository."
colonyctl wait 1
colonyctl status 1
colonyctl logs 1 --tail 20
```

`dispatch` 打印任务编号（第一个任务是 `#1`）；`wait` 在任务结束后返回；加 `--json` 时各命令打印 API 的 JSON。`colonyctl stop 1` 可以停止任务。

**6. 让编排 agent 来派任务。** `colonyctl mcp` 向本机调度端提供 MCP 工具（`dispatch_job`、`wait_jobs`、`get_job`、`get_job_steps`、`stop_job` 等，见 [docs/api.md §7](docs/api.md#7-mcp-tools)）。

- Claude Code：

  ```powershell
  claude mcp add --scope user colonyctl -- colonyctl mcp
  ```

- Codex：在 `~/.codex/config.toml`（Windows 上是 `%USERPROFILE%\.codex\config.toml`）里加上：

  ```toml
  [mcp_servers.colonyctl]
  command = "colonyctl"
  args = ["mcp"]
  ```

  Codex 每次调用这些工具都要你批准。在没人批准的场合（比如 `codex exec`），要在这一节里加上 `default_tools_approval_mode = "approve"` 预先批准，否则调用会失败。Codex 启动 MCP 服务时只传给它少数几个环境变量：如果设置了 `COLONYCTL_HOME`，也要写进这一节，比如 `env = { COLONYCTL_HOME = 'D:\colonyctl' }`。

任务在看板上按派出它的 Codex 对话线程或 Claude Code 会话归组。在 colonyctl 运行的任务里，命令行和 MCP 服务会拒绝再派任务，免得 agent 误派。

### 运行 Claude Code 任务

在 `node.toml` 里允许这个运行时（加在已有的后面），在 `colonyctl.toml` 里加一个 agent，然后重启 `colonyctl up`：

```toml
# node.toml
[policy]
allowed_runtimes = ["codex", "claude-code"]
```

```toml
# colonyctl.toml
[agents.claude-coder]
runtime = "claude-code"
permissions = "workspace-write"
```

`colonyctl doctor` 会显示用的是哪个 `claude`、登录了没有、怎么计费，以及你的哪些设置会让节点拒绝任务（见[上文](#claude-code-的支持和测试方式)）。设置了 `ANTHROPIC_API_KEY` 时，Claude Code 会把任务记在这个 key 的账上，而不走你的订阅。

### 登录后自动启动

`colonyctl up` 随终端一起结束。在 Windows 和 macOS 上运行 `colonyctl up --install`，它会把 colonyctl 拷到数据目录，在后台运行调度端和本机节点（不弹窗口），以后每次登录自动启动。看板登录链接用 `colonyctl board` 打印，运行状态用 `colonyctl doctor` 查看，日志在数据目录的 `logs/` 里。`colonyctl down` 停止运行并取消自动启动。Windows 上还需要 `colonyctl.exe` 旁边有 `colonyctl-background.exe`：`cargo install --path crates/colonyctl-background --locked`。Linux 上请自己用 systemd 用户服务运行 `colonyctl up`。

### 添加另一台机器

前提：调度端所在的机器能用密钥 SSH 登录那台机器（不用输密码），并且那台机器上的账号已登录桌面，agent 就在那个桌面会话里运行。

1. 在调度端登记节点，并在 `colonyctl.toml` 里写明怎么连过去，然后重启调度端：

   ```powershell
   colonyctl node add mac-mini --token-file mac-mini.token
   ```

   ```toml
   # colonyctl.toml
   [nodes.mac-mini]
   ssh = "me@mac-mini"       # 和 ssh 命令后面写的一样
   ```

   先手工连一次（`ssh me@mac-mini`），让本机记住对方的主机密钥。之后调度端会一直维护一条 SSH 隧道，节点从隧道连回来，两边都不用向网络开放端口。如果你的 `~/.ssh/config` 给这个目标还配了别的端口转发（`LocalForward` 等），调度端会拒绝建隧道：请为它单独写一个 `Host`。要经过跳板机（`ProxyJump`）时，在配置里给跳板机加上 `BatchMode yes`，免得它的 `ssh` 一直等人输入。

2. 把 colonyctl（Windows 上还有 `colonyctl-background.exe`）和令牌文件拷到那台机器。程序可以在那台机器上编译，也可以从 CI 的产物里下载（macOS 上要 `chmod +x colonyctl`）。

3. 在那台机器上写配置，按快速上手第 3 步修改，再安装节点：

   ```sh
   ./colonyctl init --workspace-root ~/src
   ./colonyctl node install --token-file mac-mini.token
   ```

   装好后删掉两边的令牌文件。以后每次登录，节点自动启动。想换数据目录，就在运行这两条命令时设置 `COLONYCTL_HOME`，装好的节点会一直用它。

4. 在那台机器的 sshd 配置（`/etc/ssh/sshd_config`，Windows 上是 `C:\ProgramData\ssh\sshd_config`）里，第一个 `Match` 行的上面加两行，然后重启 sshd。不加的话，突然断网可能让隧道几个小时连不回来。colonyctl 不会改这个文件；在那台机器上运行 `colonyctl doctor` 会检查它。

   ```text
   ClientAliveInterval 15
   ClientAliveCountMax 3
   ```

`colonyctl status --nodes` 和看板会显示每个节点的状态，以及隧道出了什么问题。

**升级节点**：把新版本的文件拷过去，在调度端运行 `colonyctl node drain mac-mini --wait`，在那台机器上运行 `./colonyctl node install`，再回调度端运行 `colonyctl node resume mac-mini`。新版本启动不了时，会自动换回旧程序和旧数据库，并说明原因。如果安装命令自己被打断（比如 SSH 连接断了），再运行一次即可，它会先换回旧版本。macOS 的屏幕录制等权限只授予某个版本的程序，升级后可能要重新授权。调度端用 `colonyctl up --install` 升级，做法相同。

**移除节点**：在那台机器上运行 `colonyctl node uninstall`（数据保留），在调度端运行 `colonyctl node forget mac-mini`。

### 技能和 MCP

把技能放进数据目录的 `skills/<名字>/`（里面要有 `SKILL.md`），再写进 agent 的 `skills`。任务只加载它的 agent 点名的 MCP，不会加载你自己的。哪些 MCP 可以用，由节点主人在 `node.toml` 里决定：`mcp_commands`（一个命令，或者命令加上参数必须以什么开头）、`mcp_urls`、`mcp_secrets`。三项默认都是空的，也就是都不允许；`colonyctl doctor` 会指出每个 MCP 需要加哪一项（见 [docs/development.md §4](docs/development.md#4-data-directory)）。

## 路线图

| 阶段 | 内容 |
|---|---|
| 小验证 | 先验证风险最大的几个前提：Codex 能否按任务加载 MCP 和技能、慢盘吞吐、Windows 自启、遥测会不会外发、Claude 的命令行参数、隧道 |
| M1a | 在一台机器上跑通 Codex：调度端、节点程序、可靠投递、命令行、MCP、实时看板 |
| M1b | 接入 Claude Code（用手写样例和替身程序测试，不调用真命令行）；收集遥测和会话记录；三个来源的用量对账；按任务加载 MCP 和技能；收紧调度端从备份恢复后接回任务的规则，命令行和 MCP 服务先确认对方是调度端再发令牌（[ADR 0024](docs/adr/0024-m1b-hub-hardening.md)） |
| M2 | 多台机器：Windows 和 macOS 登录后自动启动、SSH 隧道、按名字指定代码仓库并为每个任务建 git worktree、指定机器、额度、停接新任务和升级、清理旧文件（[ADR 0025](docs/adr/0025-m2-multiple-machines.md)） |
| M3 | 接入 ACP agent；实验、评估、指标目录 |
| v0.1.0 | 文档站、发布流程，以及在 Windows、macOS、Linux 上验证快速上手步骤 |

参与贡献、安全问题报告、致谢和许可证，见 [README.md](README.md)。许可证：[MIT](LICENSE)。
