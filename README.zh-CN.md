# colonyctl

**让你的编码 agent 把活派给你所有机器上的 Codex、Claude Code 等 agent。手机、屏幕这类真实设备按租约独占，不会被两个任务同时占用；每一步、每个 token 都有记录。**

[English](README.md)

> **状态：pre-alpha，设计阶段。** 目前还不能用。架构写在 [docs/architecture.md](docs/architecture.md) 和[决策记录](docs/adr/)里，进度见下方路线图。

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

## 路线图

| 阶段 | 内容 |
|---|---|
| 小验证 | 先验证风险最大的几个前提：Codex 能否按任务加载 MCP 和技能、慢盘吞吐、Windows 自启、遥测会不会外发、Claude 的命令行参数、隧道 |
| M1a | 在一台机器上跑通 Codex：调度端、节点程序、可靠投递、命令行、MCP、实时看板 |
| M1b | 接入 Claude Code（用手写样例和替身程序测试，不调用真命令行）；收集遥测和会话记录；三个来源的用量对账；按任务加载 MCP 和技能 |
| M2 | 多台机器：Windows/macOS/Linux 开机自启、设备租约、空闲探测、额度、升级 |
| M3 | 接入 ACP agent；实验、评估、指标目录 |
| v0.1.0 | 文档站、发布流程，以及在 Windows、macOS、Linux 上验证快速上手步骤 |

参与贡献、安全问题报告、致谢和许可证，见 [README.md](README.md)。许可证：[MIT](LICENSE)。
