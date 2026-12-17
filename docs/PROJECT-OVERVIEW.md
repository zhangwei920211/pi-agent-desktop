# 项目速览（给 Agent 的入门图）

> 目标读者：第一次进入本仓库的 coding agent。读完这一页 + [docs/CODE-STANDARDS.md](./CODE-STANDARDS.md) + [AGENTS.md](../AGENTS.md) 即可开工。
> 本文件讲"这是什么、代码在哪、怎么跑、有什么陷阱"；不重复 CODE-STANDARDS 的范式细则。

## 1. 这是什么项目

**pi-web 的桌面 fork**（`@agegr/pi-web` v0.15.0）：给 pi coding agent 的 Web UI，用 Tauri 2 打包成 Windows 桌面客户端，并在其上扩展了 **Honey 桌面自动化子系统**。

- 上游：`agegr/pi-web`（Next.js App Router + pi SDK `@earendil-works/*` 1.8.0 精确锁定）。
- 本 fork 增量：Tauri 壳（`src-tauri/`）、Honey 自动化（Rust 38 个源文件 + React 面板）、桌面 i18n、远程中继、Chat 工作区策略等。
- 仓库自述为 `origin/main` 的**镜像**，实际开发在 `.claude/worktrees/*` 或分支上，合并回 GitHub。

## 2. 技术栈与目录地图

| 层 | 位置 | 说明 |
| --- | --- | --- |
| Web UI | `app/`（路由）`components/`（组件）`hooks/` | Next 16.4.6 App Router；`app/page.tsx` 挂 `I18nProvider` |
| 服务端 | `app/api/**/route.ts` `lib/` | 会话扫描、agent RPC、MCP、模型、定时任务、artifacts |
| 桌面壳 | `src-tauri/` | Tauri 2 + Rust；`src-tauri/src/lib.rs` 是命令注册与启动 |
| Honey 后端 | `src-tauri/src/honey/` | 38 个 .rs 文件：`mod.rs`(命令壳+specta) `workflow_repo` `replay_engine` `cua_gateway` `uia_crawler` `harness` `region_picker` `doc_*` `hybrid_search` `embedder` `adapters` `sidecar` `ecosystem_bridge` `software_scan` `tree_traverser` `script_repo` `script_dispatcher` `ledger_repo` `asset_repo` `db` `error` 等 |
| Honey 前端 | `components/honey/` | `HoneyWorkspace`（主面板）`ReplayPanel` `InitWizard` `ResearchPanel` `StructureCalibrator` `CapabilityLedgerPanel` `DeepPlanPanel` `RegionPickerOverlay` `HoneySettingsPanel` `StepFlowList` `StepExplosionDrawer` `ModeSwitcher` `CapturePreviewImage` |
| Honey 绑定 | `lib/honey-bindings.ts` | **生成文件勿手改**；`commands.honeyXxx()` |
| Honey 桥接 | `lib/honey-agent-bridge.ts` `lib/honey-pi-extension.ts` `lib/honey-tool-bridge-server.ts` | 把 Honey 动作接进 pi agent 会话 / 工具桥 |
| IPC 契约 | `docs/agents/honey-ipc.md` + `scripts/honey-ipc.mjs` | 77 条命令五面对齐，`check`/`doc` 子命令 |
| 样式 | `app/native-theme.css`（fork 规则）`app/globals.css`（上游，勿改） | `.honey-*` 类都在 native-theme.css |
| i18n | `lib/i18n/` | `messages/{en,zh-CN,zh-TW}.ts` + `registry.ts` |
| 文档 | `docs/agents/*.md` | `fork-*` 是本 fork 的，与无前缀上游 note 冲突时 fork 赢 |

## 3. Honey 子系统一句话

用户在桌面客户端里选一个"已就绪的目标软件"，绑定屏幕区域/UIA 元素，然后：
**Deep Plan**（LLM 提议下一步）→ **Guarded Action**（带授权令牌执行）→ **Replay**（回放工作流，支持 drift 自愈）。
建档按扫描、调研、区域标定、安全遍历与脚本固化、台账核准五步推进。临时起意先匹配已核准脚本，关联工作流交给回放引擎；纯通道配方仅验证并返回回执，不发送输入。证据失效时停止。
另有临时起意（impulse，单次无锁授权）、能力树/文档摄取（FTS5 + 混合检索）、生态桥（调本机其他自动化）。

数据流：React 面板 → `commands.*`（tauri-specta）→ `src-tauri/src/honey/mod.rs` → 各子模块 → SQLite/JSON 存储 + cua 网关/天正等适配器。

## 4. 常用命令

```bash
npm run dev          # Web 开发，127.0.0.1:30141；禁 next build
npm run desktop:dev  # Tauri 桌面开发（连接 127.0.0.1:30141）
cargo build --manifest-path src-tauri/Cargo.toml --no-default-features  # 仅重编 dev 壳，避免默认 custom-protocol
# Windows 低内存宿主跑 Rust 单测（防 rustc 0xc0000409 OOM）：
# CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=1 cargo test --manifest-path src-tauri/Cargo.toml --lib honey
npm test             # node --test（先跑 check:deps）
npm run lint         # eslint . && branding
node_modules/.bin/tsc --noEmit
node scripts/honey-ipc.mjs check   # Honey 命令对齐
npm run sync         # 本 checkout 落后时先快进 + npm ci
```

Windows 注意：在 Pi 桌面 App 的 shell 里跑 `next build`/新起 `next dev` 会因 `__NEXT_PRIVATE_*` 环境变量失败（AGENTS.md 详述）。

## 5. Agent 必读的陷阱（踩过才写进来的）

1. **这是 fork，不是上游**。改行为前查 `scripts/fork-ownership.json` 与 `docs/ownership-boundaries.md`；上游拥有的模块（`lib/markdown-blocks.ts` 等一串）只留测试引用，别接线。
2. **合并上游后**跑 `node scripts/upstream-css-baseline.mjs update <ref>`、`npm run drift`、`node --test components/fork-extractions.test.mjs`。断言失败默认**恢复行为**，不是删断言。
3. **`enabledModels` 不许字符串比较**；精确系统提示词只走 `lib/exact-system-prompt.ts`；不要给 `agent.state.systemPrompt` 赋值。详见 AGENTS.md Hard rules。
4. **新 UI 文案三语**（en/zh-CN/zh-TW），Honey 面板历史欠账见 CODE-STANDARDS §5，新代码别再欠。
5. **Tauri API 唯一入口** `lib/desktop-native.ts`；Honey 命令走生成的 `commands.*` 并判 `status`。
6. **生成物勿手改**：`lib/honey-bindings.ts`、`docs/agents/honey-ipc.md`、`app/globals.css`。
7. **会话文件**在 `~/.pi/agent/sessions/<encoded-cwd>/*.jsonl`，格式见 AGENTS.md 底部；fork 与 in-session branch 是两回事。
8. **沙箱/权限**：web 密码、OAuth、预览 iframe（禁 `allow-scripts`+`allow-same-origin` 同框）、`/api/files` 允许列表——见 `docs/agents/fork-files-security.md`。
9. **Chats 工作区**是服务端建的隐藏目录 + `workspaceKind`，策略是服务端强制的（无 shell、文件工具限本目录）——见 `docs/agents/fork-chat-workspace.md`。
10. **直接 `cargo build` 默认开启 `custom-protocol`**：`src-tauri/Cargo.toml` 声明了 `default = ["custom-protocol"]`，不加 `--no-default-features` 编译出的 debug EXE 会走打包模式并拉起残留的 `src-tauri/target/debug/resources/server/desktop-server.cjs`（可能显示旧静态前端）。本地调试连接 `http://127.0.0.1:30141` 请用 `npm run desktop:dev` 或 `cargo build --manifest-path src-tauri/Cargo.toml --no-default-features`（不要修改默认 feature 以免破坏 release/打包流程）。

## 6. 改动前的阅读顺序

```
1. AGENTS.md                        # 全局 + Hard rules
2. docs/CODE-STANDARDS.md           # 范式 + 已知违规
3. docs/agents/<你改的区域>.md      # 主题 note（fork-* 优先）
4. docs/agents/honey-ipc.md         # 改 Honey 命令时
5. scripts/fork-ownership.json      # 动 AppShell / 上游模块时
```

## 7. 术语

- **Honey**：本 fork 的桌面自动化引擎与工作台总称。
- **Guarded Action / Impulse Consent**：带令牌的单步执行 / 单次无锁授权。
- **Region Lock**：屏幕区域 + HWND 绑定，动作只在锁内生效。
- **Drift Self-Heal**：回放失败时让 LLM 提议 step patch 再续跑。
- **Chat Workspace**：非项目的纯聊天会话，服务端隔离策略。
- 其余上游术语见 [CONTEXT.md](../CONTEXT.md)。
