# colonyctl

**给编排 agent 用的多机调度层：你的 agent 派活，各台机器上的 agent 干活，独占设备不冲突，人只需要看。**

[English](README.md)

> **状态：pre-alpha，设计阶段。** 目前还不能用。架构已经定下来，写在 [docs/architecture.md](docs/architecture.md)
> 和[决策记录](docs/adr/)里，进度见下方路线图。

## 它是什么

colonyctl 让一个 agent（比如一个 Claude Code 或 Codex 会话）把活分给多台机器上的多个 agent，并且看清每个 agent 做了什么。支持 Windows、macOS、Linux。

- **agent 是一份定义**：起个名字，定好用哪个命令行（Codex、Claude Code，或任何支持 [ACP](https://agentclientprotocol.com) 的 agent）、模型、推理强度、提示词、MCP、技能、权限。派任务时按名字指定，还可以临时追加。
- **调度时照顾真实设备**：任务写明需要什么（`phone`、`screen`、`platform = "macos"`），colonyctl 挑节点、租用独占资源，没有空闲的就排队。两个任务不会抢同一台手机或同一块屏幕，主人正在用的机器也不会被打扰。
- **消息不丢**：调度端和节点之间的每条消息都先落盘再发，对方确认收到才删。任务进行中重启调度端，任务照常进行，每一步都能收到。
- **数据完整，方便分析**：每个任务都有每一步的记录、实际用的提示词和 agent 定义、token 用量和额度、agent 自带的 OpenTelemetry 遥测、agent 自己的原始会话记录。这些数据用统一编号串起来，可以导出 Parquet，做会话分析、消耗分析和 A/B 实验。
- **agent 来派，人来看**：派发方用命令行或 MCP；人看的是一个安静的看板：什么在跑、跑了多久、哪个卡住了、结论是什么，外加一个停止按钮。

## 它不是什么

- 不是 IDE 或聊天界面，不替代 Codex、Claude Code 自己的界面。
- 不是托管服务。所有东西都跑在你自己的机器上，数据也留在那里；colonyctl 不为自己收集任何遥测。
- 不经手登录。colonyctl 启动的是你自己装好、登录好的 agent 命令行，从不接触你的登录凭据。

## 路线图

| 里程碑 | 内容 |
|---|---|
| M0 | 设计定稿、仓库骨架、看板设计稿 |
| M1 | 在一台机器上跑通：调度端、节点程序、可靠投递、Codex / Claude Code / ACP 运行时、agent 定义、数据采集 |
| M2 | 多台机器：Windows/macOS/Linux 登录时自启、资源租约、探测、排队、额度 |
| M3 | MCP 接口、实时看板、A/B 批量派发、Parquet 导出 |
| M4 | 文档站、发布流程、v0.1.0 |

致谢和许可证见 [README.md](README.md#acknowledgements)。许可证：[MIT](LICENSE)。
