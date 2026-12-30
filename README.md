# LocalSync

**简体中文** | [English](README.en.md)

局域网 P2P 文件同步应用，覆盖 Windows 桌面、Debian 桌面与 Android。同一 WiFi / 热点内的设备直接互联，完全对等、拉取式同步，无需账号与云端。

## 界面

![本机页](doc/assets/readme-local.png)

### 设备

已配对设备列表与在线状态；点击「添加设备」发现附近设备并完成短码配对。进入设备详情后可浏览对方共享目录、预演差异、选择冲突并执行同步。

### 本机

展示设备身份、密钥保护与设备改名，提供全局同步过滤和「我的目录」管理（添加、共享、修改与移除）；共享范围与不同步规则在目录或对方目录入口维护。

### 回收站

按目录汇总被覆盖、删除与冲突归档的旧版本，支持搜索、筛选、分页、恢复与彻底删除；过期条目在进入页面或执行同步时自动清理。

## 特性

- **自动发现与直连**：mDNS 为主、广播公告兜底，发现后经 QUIC + TLS 1.3 双向认证建立连接。
- **首次配对，之后免打扰**：双端核对短码完成首次配对，设备身份由 Ed25519 密钥固定。
- **目录映射**：对端共享目录可映射到本机目录，支持共享范围排除、全局名称过滤与按关系维护的不同步规则。
- **两种同步模式**：默认宽松模式只新增与更新；严格模式以源端为唯一真值，删除项先进入本机回收站。
- **可预演、可停止、可恢复**：执行前展示差异与待删清单；冲突逐项决策；覆盖与删除可从回收站恢复；断线保留临时前缀续传。

功能语义、平台约束与执行规则分别见 `doc/Design.md`、`doc/StateMachine.md`、`doc/Protocol.md`。

## 快速开始

- 安装、首次配对、目录共享、同步、回收站与排障：见 [`doc/UserGuide.md`](doc/UserGuide.md)。
- 构建、打包、门禁命令、依赖理由与 Android 构建环境：见 [`doc/Dev.md`](doc/Dev.md)。
- 仓库分层、模块职责与数据归属：见 [`AGENTS.md`](AGENTS.md)。
- 里程碑状态、验收结论、决策与风险：见 [`doc/Roadmap.md`](doc/Roadmap.md)。
- 版本变更记录：见 [`CHANGELOG.md`](CHANGELOG.md)。

## 文档

| 文档 | 内容 |
| --- | --- |
| [`doc/Design.md`](doc/Design.md) | 功能语义、同步模式、角色模型与平台约束 |
| [`doc/Protocol.md`](doc/Protocol.md) | 协议消息、编解码、路径编码与版本协商 |
| [`doc/StateMachine.md`](doc/StateMachine.md) | 差异分类、动作矩阵、冲突终局与会话状态机 |
| [`doc/Database.md`](doc/Database.md) | SQLite schema、事务边界与迁移规则 |
| [`doc/UI.md`](doc/UI.md) | 界面结构与交互契约 |
| [`doc/Testing.md`](doc/Testing.md) | 测试基建、夹具与故障注入 |
| [`doc/Dev.md`](doc/Dev.md) | 构建方式、门禁命令、依赖理由与环境限制 |
| [`doc/Roadmap.md`](doc/Roadmap.md) | 里程碑状态、验收结论、决策与风险 |
| [`doc/UserGuide.md`](doc/UserGuide.md) | 安装、使用与排障 |
| [`doc/Compliance.md`](doc/Compliance.md) | 许可合规口径与分发义务 |
| [`CHANGELOG.md`](CHANGELOG.md) | 版本变更记录 |

## 许可

本项目以 GNU General Public License v3.0（`GPL-3.0-only`）发布；完整许可文本、第三方声明与分发义务分别见 [`LICENSE`](LICENSE)、[`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md) 与 [`doc/Compliance.md`](doc/Compliance.md)。
