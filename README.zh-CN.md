# qarig

**你的编码 agent 在这里改代码，Codex 或 Claude Code 到你另一台真实的 Windows 或 Mac 上像用户一样试一遍。** 两个任务不会抢同一块屏幕、同一台手机，用的是你已有的订阅。

[English](README.md)

> **状态：预发布。** 下面写的功能都已实现，并用替身程序（假的 agent）自动测试过，但不少还没有用真的 agent 在真机上试过：
>
> | | 用真的 Codex 试过吗 |
> |---|---|
> | 一台机器：派任务、沙箱、停止、恢复 | 试过，Windows 和 macOS 上手工验证（M1a） |
> | 技能、遥测、用量 | macOS 上试过；Windows 上模型接口用的是替身 |
> | 多台机器：安装、隧道、worktree | **还没有** |
> | 逐项结论和证据、提问、补话、`continue`、`--local`、`--file` | **还没有** |
> | Claude Code | **还没有**用真命令行试过（[原因](#claude-code-的支持和测试方式)） |
> | Linux | **还没有** |
>
> M1b 起验证过什么，见[验证记录](docs/validation.md)。打算做、但还没有的，写在[路线图](#路线图)里。项目在 2026-12-24 之前叫 colonyctl（[ADR 0026](docs/adr/0026-qarig-real-device-acceptance.md)）。

![看板（虚构数据）](docs/assets/board-design-mock.png)

*看板，数据是虚构的。它只用来查看和停止任务，派任务由你的 agent 负责。*

## 适合谁

- 你做的东西要在真实的 Windows 和 Mac 桌面上能用，单元测试说明不了这一点。
- 机器你都有（测试电脑、Mac mini、插着线的手机），想让 agent 用它们，而不是用云上的。
- 同时有好几个 agent 在替你干活，不能让两个去抢同一块屏幕。

**什么时候别用：** 只有一台机器、只想并行跑几个 agent，用 Orca、agent-orchestrator 或 agent 自带的子代理更省事。需要托管服务或多人权限管理的，qarig 也不适合。

## 现在能做什么

- **在真正要用的地方试**：每台机器上有一个小程序，在已登录用户的桌面会话里启动 Codex 或 Claude Code，所以 agent 能操作真实的窗口。用什么操作由你放行：Playwright、某个 MCP、Codex 的 computer use。
- **测你指定的分支**：`--repo my-app --ref feature/login` 会在那台机器上拉取分支，给任务单独建一个 git worktree，不动你在那台机器上的代码目录。
- **没推送的改动也能测**：`--local` 把工作目录现在的样子带过去，包括没推送的提交和没提交的改动，本机的分支和文件不会变。`--file setup.exe --file scripts/` 可以带上安装包、测试脚本或目录。结论里写明基于哪个提交、哪些文件还没提交。没被 git 忽略的新文件都会带上，注意别把 `.env` 带出去。
- **一块屏幕同时只给一个任务**：任务写明需要什么（`screen`、`phone`、`platform = "macos"`），设备没空就排队。你自己在用某个设备时，可以用一条自己的检查命令告诉节点（[怎么配](#屏幕和手机)）。
- **逐项给结论，证据能直接打开**：派活时列出要验哪几项（`--check "A1=关掉标签页再打开，不用重新登录"`）。agent 每测完一项就上报一次，附上截图和日志，失败的还要说明旧版是不是也这样。证据会传回你的机器，在看板上看，或用 `qarig report 57 --out 报告` 导出。总判定按逐项结论算：嘴上说"全部通过"、却漏了两项，不会算通过。
- **先问你，不直接放弃**：agent 缺账号或者拿不准时，会问你或者派活的 agent，拿到答复接着做（`qarig answer 57 "用测试账号"`）。任务在跑时也可以补一句话（`qarig message`）。
- **不经过 agent 直接跑命令**：`qarig run --node mac-mini --repo my-app -- git log -1` 在那台机器上执行，带回输出和退出码，不耗额度；那台机器上有 agent 在干活时也能用。要那台机器的主人放行。
- **模型自动取最新**：不写模型时，每个任务开始时现取那台机器上最新的 GPT Sol（Claude 用 Sonnet），不用 Codex 默认的最贵那个。派活时可以用 `--effort high` 调推理强度，或者用 `--model` 指定模型。
- **改完接着验**：`qarig continue 57 --ref fix/login --only unfinished --prompt "cookie 现在会保留了"`，在同一台机器、同一个目录里，由记得上一轮的 agent 只验上次没通过的几项。
- **不丢事件，不重复执行**：节点先把事件存到本地再发送，调度端写进数据库后才回确认。每次执行最多跑一次，崩溃后你会看到"丢失"，不会被悄悄重跑。
- **记录都在**：每个任务的原始输出、每一步操作、每次 API 请求的用量、agent 自带的遥测和会话记录，以及运行时的具体定义，都以文件和 SQLite 数据库的形式存在你自己的机器上。agent 打印出来的密钥也会留在里面：qarig 只遮掉它知道的（`secrets.toml` 里的）。文件 30 天后删除，数据库里的步骤一直保留。

## 它不是什么

- 不是 IDE 或聊天界面，不替代 Codex、Claude Code 自己的界面。
- 不是托管服务。qarig 跑在你自己的机器上，记录也留在那里，不为自己收集任何遥测。但 agent 仍会像平时一样，把提示词、代码和看到的内容（包括截图）发给它的模型厂商。
- 不经手登录。qarig 启动的是你自己装好、登录好的 agent 命令行，从不接触你的登录凭据。

## Claude Code 的支持和测试方式

qarig 启动的是你自己装好、登录好的 `claude` 命令行（无界面的 stream-json 模式，`claude -p`），不用 Agent SDK（[ADR 0007](docs/adr/0007-launch-users-claude-cli.md)）。每个任务有自己的 MCP（`--mcp-config` 加 `--strict-mcp-config`）、打包成插件的技能、事先定好的会话 id，权限按定义收窄。

- **原生 Windows**：Claude Code 的沙箱不支持原生 Windows，所以 `workspace-write` 任务能改文件，但没有命令行工具。请装原生版（`claude.exe`）：npm 装的 `claude.cmd` 要经过 `cmd.exe`，`qarig doctor` 会提醒。
- **仓库里的 Claude Code 设置**：`read-only` 和 `workspace-write` 任务只加载你自己的设置，不加载仓库的，因为仓库设置里的 hooks 不管任务权限多小都会执行（[ADR 0030](docs/adr/0030-review-findings.md)）。项目的 `CLAUDE.md` 改由 agent 自己去读。
- **你自己的 Claude Code 设置**：如果它会让 `workspace-write` 任务改到工作区外面，节点会拒绝这个任务，并说明要改哪个文件、哪个键。`qarig doctor` 会查你自己的设置和 `workspace_roots` 里列出的目录，但不查这些目录下面的各个仓库。涉及的设置有：
  - `permissions.additionalDirectories`；
  - 不带路径，或者路径是绝对路径、`~`、含 `..` 的 `Edit`、`Write` 允许规则；
  - macOS 和 Linux 上还有 `sandbox.excludedCommands`，以及指向工作区外的 `sandbox.filesystem.allowWrite`。

qarig 的测试从不运行真的 `claude` 命令行（[ADR 0018](docs/adr/0018-claude-code-without-real-cli.md)）。运行时照 Claude Code 的官方文档和 Agent SDK 公开的 TypeScript 类型来写，核对的版本和日期见 [docs/validation.md](docs/validation.md#claude-code-documentation-check-2026-12-23) 和 `qarig doctor`。测试用手写的 stream-json 样例，加一个只接受官方文档所列参数的替身程序 `fake-claude`。除了早期一次小验证（S5）确认过几个参数，项目没有用真命令行检查过。任务表现不对时，可以看它的原始输出存档，里面是 Claude Code 实际发来的内容。

## 快速上手（预发布）

> **qarig 还是预发布版本。** 先在一台机器上跑起来，再[添加别的机器](#添加另一台机器)。端到端测试驱动的是真实的调度端、节点程序和运行时，但 agent 本身换成了替身程序：讲 Codex `app-server` 协议的 `fake-codex`，和 `fake-claude`。M1a 时用真的 Codex 手工验证过快速上手的步骤（0.180.0-alpha.5，Windows 11 上的 Codex 应用和 macOS 上 ChatGPT.app 里带的那份）：只读和写入任务、沙箱、停止任务、`up` 被强行结束后的恢复。M1b 给 Codex 新加的部分（技能、遥测、每次请求的用量）用同一个版本验证过：macOS 上用真的模型，Windows 上模型接口换成了替身（[验证记录](docs/validation.md)）。Linux 上还没有用真的 Codex 验证过。可能有不少毛糙的地方，数据目录请和重要的东西分开。

需要：[Rust](https://rustup.rs)（stable；Windows 上还要 Visual C++ 生成工具，rustup 会提示安装）、git、[Node.js](https://nodejs.org) 22 及以上和 [pnpm](https://pnpm.io) 10（构建看板用），以及装好并已登录（`codex login`）的 [Codex 命令行](https://github.com/openai/codex)；要跑 Claude Code 任务，还需要装好并已登录的 [Claude Code](https://code.claude.com/docs)（见[下文](#运行-claude-code-任务)）。下面以 Windows 为主，macOS 和 Linux 只在不同之处注明。

**1. 从源码构建并安装。** 看板在构建时嵌入二进制，所以先构建看板：

```powershell
git clone https://github.com/jmaxzh/qarig
cd qarig
cd web; pnpm install --frozen-lockfile; pnpm build; cd ..
cargo install --path crates/qarig --locked
```

`cargo install` 把 `qarig` 装到 `~/.cargo/bin`，rustup 已把它加进 `PATH`。macOS 和 Linux 命令相同。

**2. 写入初始配置。** 指定允许任务工作的目录：

```powershell
qarig init --workspace-root C:\src
```

它在 qarig 的数据目录里写入 `qarig.toml`（调度端配置，带一个名为 `coder` 的 agent）和 `node\node.toml`（这台机器允许做什么）。数据目录在 Windows 上是 `%LOCALAPPDATA%\qarig`，macOS 上是 `~/Library/Application Support/qarig`，Linux 上是 `~/.local/share/qarig`；设置 `QARIG_HOME` 可以换成别的目录。

**3. 检查 `node.toml`。** 打开数据目录里的 `node\node.toml`：

- `workspace_roots` 列出任务可以运行的目录（绝对路径；为空则哪里都不允许），需要的话在这里添加。
- 运行 `qarig doctor`。如果它找不到 Codex（Windows 上 Codex 应用把 `codex.exe` 放在应用包里，qarig 会去那里找；npm 等其他方式装的必须在 `PATH` 上），就指定可执行文件：

  ```toml
  [runtimes.codex]
  executable = 'C:\path\to\codex.exe'
  ```

**4. 启动调度端和本机节点。** Windows 上要在桌面会话里运行（不要通过 SSH）：Codex 的沙箱在桌面会话之外不能工作，通过 SSH 启动的节点会拒绝 `read-only` 和 `workspace-write` 任务。

```powershell
qarig up
```

它会打印一个一次性的看板链接 `http://127.0.0.1:7600/board/login?code=...`，10 分钟内有效，用浏览器打开即可。链接过期或已用过时，在 `up` 运行期间执行 `qarig board` 即可打印新链接。按 Ctrl+C 停止调度端和节点；这时还在跑的任务随节点一起结束，节点下次启动时报告为"丢失"，不会被重跑。

**5. 派发第一个任务并等它完成。** 在另一个终端里：

```powershell
qarig dispatch --agent coder --workspace C:\src\my-repo --prompt "List the TODO comments in this repository."
qarig wait 1
qarig status 1
qarig logs 1 --tail 20
```

`dispatch` 打印任务编号（第一个任务是 `#1`）；`wait` 在任务结束后返回；加 `--json` 时各命令打印 API 的 JSON。`qarig stop 1` 可以停止任务。

想让任务在单独的代码目录里跑，先在 `node.toml` 里登记仓库，派任务时写仓库名，不写路径：

```toml
[repos.my-repo]
path = 'C:\src\my-repo'
```

```powershell
qarig dispatch --agent coder --repo my-repo --ref feature/login --prompt "Fix the failing login test."
```

节点从 `origin` 拉取这个分支（也可以是标签或提交；不写 `--ref` 就用远端的默认分支），在新建的 git worktree 里运行任务，不动你自己的代码目录。最后一个任务结束一周后，节点会删掉这个 worktree；里面还有改动、未跟踪的文件，或者别处都没有的提交时不删，`qarig doctor` 会列出来。加 `--no-worktree` 则直接在你的代码目录里运行。

**6. 让编排 agent 来派任务。** `qarig mcp` 向本机调度端提供 MCP 工具（`dispatch_job`、`wait_jobs`、`get_job`、`get_job_steps`、`stop_job` 等，见 [docs/api.md §7](docs/api.md#7-mcp-tools)）。

- Claude Code：

  ```powershell
  claude mcp add --scope user qarig -- qarig mcp
  ```

- Codex：在 `~/.codex/config.toml`（Windows 上是 `%USERPROFILE%\.codex\config.toml`）里加上：

  ```toml
  [mcp_servers.qarig]
  command = "qarig"
  args = ["mcp"]
  ```

  Codex 每次调用这些工具都要你批准。在没人批准的场合（比如 `codex exec`），要在这一节里加上 `default_tools_approval_mode = "approve"` 预先批准，否则调用会失败。Codex 启动 MCP 服务时只传给它少数几个环境变量：如果设置了 `QARIG_HOME`，也要写进这一节，比如 `env = { QARIG_HOME = 'D:\qarig' }`。

任务在看板上按派出它的 Codex 对话线程或 Claude Code 会话归组。在 qarig 运行的任务里，命令行和 MCP 服务会拒绝再派任务，免得 agent 误派。

### 运行 Claude Code 任务

在 `node.toml` 里允许这个运行时（加在已有的后面），在 `qarig.toml` 里加一个 agent，然后重启 `qarig up`：

```toml
# node.toml
[policy]
allowed_runtimes = ["codex", "claude-code"]
```

```toml
# qarig.toml
[agents.claude-coder]
runtime = "claude-code"
permissions = "workspace-write"
```

`qarig doctor` 会显示用的是哪个 `claude`、登录了没有、怎么计费，以及你的哪些设置会让节点拒绝任务（见[上文](#claude-code-的支持和测试方式)）。设置了 `ANTHROPIC_API_KEY` 时，Claude Code 会把任务记在这个 key 的账上，而不走你的订阅。

### 登录后自动启动

`qarig up` 随终端一起结束。在 Windows 和 macOS 上运行 `qarig up --install`，它会把 qarig 拷到数据目录，在后台运行调度端和本机节点（不弹窗口），以后每次登录自动启动。看板登录链接用 `qarig board` 打印，运行状态用 `qarig doctor` 查看，日志在数据目录的 `logs/` 里。`qarig down` 停止运行并取消自动启动。Windows 上还需要 `qarig.exe` 旁边有 `qarig-background.exe`：`cargo install --path crates/qarig-background --locked`。Linux 上请自己用 systemd 用户服务运行 `qarig up`。

### 添加另一台机器

前提：调度端所在的机器能用密钥 SSH 登录那台机器（不用输密码），并且那台机器上的账号已登录桌面，agent 就在那个桌面会话里运行。

1. 在调度端登记节点，并在 `qarig.toml` 里写明怎么连过去，然后重启调度端：

   ```powershell
   qarig node add mac-mini --token-file mac-mini.token
   ```

   ```toml
   # qarig.toml
   [nodes.mac-mini]
   ssh = "me@mac-mini"       # 和 ssh 命令后面写的一样
   ```

   先手工连一次（`ssh me@mac-mini`），让本机记住对方的主机密钥。之后调度端会一直维护一条 SSH 隧道，节点从隧道连回来，两边都不用向网络开放端口。如果你的 `~/.ssh/config` 给这个目标还配了别的端口转发（`LocalForward` 等），调度端会拒绝建隧道：请为它单独写一个 `Host`。要经过跳板机（`ProxyJump`）时，在配置里给跳板机加上 `BatchMode yes`，免得它的 `ssh` 一直等人输入。

2. 把 qarig（Windows 上还有 `qarig-background.exe`）和令牌文件拷到那台机器。程序可以在那台机器上编译，也可以从 CI 的产物里下载（只保留 7 天，没有签名；macOS 上要 `chmod +x qarig`）。

3. 在那台机器上写配置，按快速上手第 3 步修改，再安装节点：

   ```sh
   ./qarig init --workspace-root ~/src
   ./qarig node install --token-file mac-mini.token
   ```

   装好后删掉两边的令牌文件。以后每次登录，节点自动启动。想换数据目录，就在运行这两条命令时设置 `QARIG_HOME`，装好的节点会一直用它。

4. 在那台机器的 sshd 配置（`/etc/ssh/sshd_config`，Windows 上是 `C:\ProgramData\ssh\sshd_config`）里，第一个 `Match` 行的上面加两行，然后重启 sshd。不加的话，突然断网可能让隧道几个小时连不回来。qarig 不会改这个文件；在那台机器上运行 `qarig doctor` 会检查它。

   ```text
   ClientAliveInterval 15
   ClientAliveCountMax 3
   ```

`qarig status --nodes` 和看板会显示每个节点的状态，以及隧道出了什么问题。

**升级节点**：把新版本的文件拷过去，在调度端运行 `qarig node drain mac-mini --wait`，在那台机器上运行 `./qarig node install`，再回调度端运行 `qarig node resume mac-mini`。新版本启动不了时，会自动换回旧程序和旧数据库，并说明原因。如果安装命令自己被打断（比如 SSH 连接断了），再运行一次即可，它会先换回旧版本。macOS 的屏幕录制等权限只授予某个版本的程序，升级后可能要重新授权。调度端用 `qarig up --install` 升级，做法相同。

**移除节点**：在那台机器上运行 `qarig node uninstall`（数据保留），在调度端运行 `qarig node forget mac-mini`。

### 屏幕和手机

机器在自己的 `node.toml` 里写明有哪些设备，同一时间只给一个任务用：

```toml
# node.toml
[resources.screen]
description = "桌面"

[resources.phone]
description = "安卓测试机"
probe = ["adb", "get-state"]
```

`probe` 是你自己的一条命令，用来回答"现在能不能用"：退出码 0 表示能用，1 表示别人正在用，其他表示设备不在。不写 `probe`，节点就当它一直空着。

名为 `screen` 的设备就是这台机器的桌面。屏幕锁着时，要用它的任务会等着，不启动 agent；有人解锁后自动开始，等结果的一方会收到提醒。任务占着桌面期间，屏幕不会自动关闭。

agent 需要什么，写在它的定义里：

```toml
# qarig.toml
[agents.accept-gui]
runtime = "codex"
permissions = "full-access"          # 节点也要放行：[policy] max_permissions
requires = { resources = ["screen"] }
verdict = "structured"
```

```powershell
qarig dispatch --agent accept-gui --platform windows --repo my-app --ref feature/login --prompt-file accept.md --check "A1=关掉标签页再打开，不用重新登录"
```

之后用 `qarig report <任务编号> --out 报告` 把逐项结论和证据导出到一个目录。要用那台机器上的 Codex 插件（包括 computer use），agent 定义里要写 `user_plugins = true`，节点的 `[policy]` 里要写 `allow_user_plugins = true`。

`full-access` 的 agent 在那台机器上能做你能做的一切，只在你愿意交给它用的机器上放行。

### 技能和 MCP

把技能放进数据目录的 `skills/<名字>/`（里面要有 `SKILL.md`），再写进 agent 的 `skills`。任务只加载它的 agent 点名的 MCP，不会加载你自己的。哪些 MCP 可以用，由节点主人在 `node.toml` 里决定：`mcp_commands`（一个命令，或者命令加上参数必须以什么开头）、`mcp_urls`、`mcp_secrets`。三项默认都是空的，也就是都不允许；`qarig doctor` 会指出每个 MCP 需要加哪一项（见 [docs/development.md §4](docs/development.md#4-data-directory)）。

## 和其他项目比

根据各项目 2026-12-24、25 的文档整理，没有实际运行过它们。

| 项目 | 做什么 | 差别 |
|---|---|---|
| [Devin Outposts](https://docs.devin.ai/cloud/outposts/overview)、[Cursor 自有机器](https://docs.grok.com/build/agents-window/cloud-agent/self-hosted/computer-use) | 操作你自己的 Windows、Mac 桌面 | 它们的 agent 跑在自己的云上，向你的机器发命令；qarig 运行的是你装在那台机器上的 Codex 或 Claude Code，记录留在你这里 |
| [GOAT](https://github.com/goat-si/goat) | 用一个桌面或手机应用，在你自己的多台机器上运行 Codex、Claude Code 等；能操作桌面应用和真手机 | 最接近，范围也更广，是和 agent 一起工作的地方。它的 README 没提给屏幕排队，也没提逐项结论 |
| [ChatGPT 远程连接](https://learn.chatgpt.com/docs/remote-connections) | 在你的另一台 Mac 或 Windows 上使用 Codex，包括那台机器的 computer use | 由你来指挥对话；文档里没有由 agent 派任务，也没有给屏幕排队 |
| [Orca](https://github.com/stablyai/orca)、[agent-orchestrator](https://github.com/OrchestratorInc/agent-orchestrator) | 并行跑很多 agent，有界面可以查看和指挥；Orca 还能用远程机器、操作桌面（测试版） | 它们适合并行写代码；qarig 适合把结果拿到别的机器上试，没有聊天界面 |
| [lobehub/acceptance](https://github.com/lobehub/acceptance) | 一套技能，把需求变成检查项和报告 | 只在 agent 所在的机器上跑，不管别的机器，也不给设备排队 |
| [agent-device](https://github.com/callstack/agent-device) | 让 agent 操作手机、模拟器、网页，以及 macOS、Linux 的桌面应用 | 是给 agent 用的操作工具，不派任务；qarig 的任务里可以用它 |
| [Simlock](https://github.com/callstackincubator/simlock) | 跨机器出租手机和模拟器 | 不管电脑屏幕，也不派 agent 任务 |
| 自己架的 CI runner | 在你的机器上跑脚本 | 脚本要自己写；在 Windows 上一般以服务方式运行，没有桌面 |

## 路线图

已完成：一台机器（M1a、M1b）、多台机器（M2）。接下来按这个顺序做：

1. **把一次验收做完整**：已做：逐项给结论，截图和日志回到你的机器；agent 卡住时先问；任务在跑时可以补一句话；改完接着上一轮验；带上还没推送的改动。接着做：用一个真实的合并请求从头到尾跑一遍。
2. **少卡住**：额度用完换另一个 agent；在你的任何一台机器上都能派活；先准备好环境；能看出你正在用屏幕。
3. **给更多人用**：通过 [ACP](https://agentclientprotocol.com) 接入更多 agent、按型号选手机、免编译安装、文档站和 v0.1.0。

暂不打算做：团队版、多个调度端、自己做操作界面的工具。

参与贡献、安全问题报告、致谢和许可证，见 [README.md](README.md)。许可证：[MIT](LICENSE)。
