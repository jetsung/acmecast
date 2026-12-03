> 给 AI 助手的实现思路参考（项目根目录，不进用户文档站）。

## 项目兼容性约定（重要）

**项目已进入正式发版阶段：对外契约变更必须提供迁移路径，不做无提示的破坏性更新。**

- 改 API、数据库 schema、配置文件键、前端类型等时遵循语义化版本：破坏性变更需在变更说明/发布说明中标注，并给出迁移方式。
- 不保留无意义的废弃兼容层；但删除或改变对外契约（REST API 字段、数据库列、配置键）前，需确认已有数据/调用方如何迁移——数据库用演进式迁移，配置与 API 用一次性迁移或文档说明。
- **初始迁移已冻结**：`crates/acmecast-store/src/migration/m20250101_000001_create_schema.rs` 自正式发版起不再修改。此后 schema 变更一律新增演进式迁移（在 `crates/acmecast-store/src/migration/` 下按 `m<YYYYMMDD>_<序号>_<描述>.rs` 命名，并注册进 `Migrator::migrations()`），保证「空库 → 新库」与「旧库 → 新库」两条路径都正确。
- **存量库升级 SQL 日志（根目录 `UPGRADE.md`）**：每次新增演进式迁移（加列/删列/改约束/数据改写）时，必须把存量库的手工升级 SQL **按日期新增一节追加**到根目录 `UPGRADE.md`，覆盖 SQLite/MySQL/PostgreSQL 三方言；**已写入的章节只增不删**——即使对应代码已 push，也保留历史记录，便于回溯每个库执行过哪些变更。该文件已入 `.gitignore`，仅本地维护。升级已部署环境时按该文档顺序执行。

## worktrunk 并行开发工作流（AI 工具必须遵守）

本项目使用 worktrunk（`wt`）管理并行开发：**AI 工具开始一项新的代码开发/修复任务时，必须用它在独立 worktree 中工作，不得直接改主工作区**。例外：只写 `openspec/` 的纯规划任务、纯问答与配置类小改动。

1. **开任务**：`wt switch --create <kebab-case-任务名> -b dev`——`-b dev` 必须显式给出（缺省会基于 main）。worktree 固定落在 `<仓库>/.worktrees/<分支名>/`（已按仓库标识写入用户配置 `~/.config/worktrunk/config.toml` 的 `[projects."cnb.cool/jetsung/acmecast"]`）。
2. **在 worktree 内工作**：AI agent 不依赖 shell 集成切目录——从 `wt switch` 输出取 worktree 路径，此后所有命令以 `cd <worktree路径> && …` 方式执行。首次进入：`wt step copy-ignored`（带 `.env`，清单见 `.worktreeinclude`）→ `just frontend-install`（前端依赖不跨 worktree 共享）。
3. **收尾**：`wt merge dev`（**必须显式指定 `dev`**，裸 `wt merge` 的默认目标是 main）。自动 squash + rebase + fast-forward + 清理 worktree；`pre-merge` 钩子先跑 `just check`，失败即中止。以上钩子与提交信息规范由个人全局 worktrunk 配置（`~/.config/worktrunk/config.toml`）提供，仓库不再携带 `.config/wt.toml`。
4. 主工作区（`dev`）仅用于：合并后的同步、跨任务的全局调整；各任务改动彼此隔离，不要在一个 worktree 里顺手改别的任务的代码。

## 云端 API 文档注释（必须）

从网络获取到厂商/云端 API 文档时，必须把该文档的 URL（**不含代理地址前缀**，即原始 URL）以注释形式写在调用该 API 的函数上方，便于后续维护时直接回溯官方文档。

## Schema 驱动表单（前端）

> 凭据页、流水线表单的字段布局、控件形态、联动行为由后端 schema 驱动，前端 `SchemaForm.tsx` 为通用渲染器，不为具体业务类型写分支。

### 渲染规则

- 控件选择：`string`→输入框、`enum`→下拉、`x-multiline`→`textarea`、`boolean`→`Switch`、`array<object>`→JSON 文本
- 布局宽度：标量默认半宽（`span 12`）两列一行；标注可改整行或行尾换行
- 联动：`x-required-when` / `x-visible-when` / `x-field-order` / `x-options`

### 布局决策表

| 需求效果 | 扩展 | 宽度 |
|---|---|---|
| 两个短字段同行 | 不标注（默认流式） | 半宽 |
| 字段独占一行且撑满 | `x-full-width: true` | 满行 |
| 多行文本（PEM/JSON） | `x-multiline: true` | 满行 textarea |
| 字段独占一行但只占半列 | `x-end-row: true`（配半宽） | 半宽 + 空占位列 |
| 字段渲染顺序 | 顶层 `x-field-order: [...]` | — |
| 条件必填 | 字段上 `x-required-when` | — |
| 条件显隐 | 字段上 `x-visible-when` | — |
| 资源 ID 选名称 | 调用方注入 `x-options` | — |
| 部署 config 随 target 变结构 | `x-target-schemas` | 满行 |

> `x-end-row` vs `x-full-width`：前者半宽+占位列（右侧留空），后者控件撑满两列（`width:100%`）。

### x-* 扩展实现位置

`frontend/src/components/SchemaForm.tsx` 有两条分支：顶层表单（`SchemaForm` 主组件）与部署目标子表单（`ObjectFieldGroup`）。给某分支加能力时需确认另一分支是否也需要。

| 扩展 | 顶层 | 子表单 |
|---|---|---|
| `x-multiline` | ✅ span 24 | ✅ span 24 |
| `x-full-width` | ✅ span 24 | ✅ span 24 |
| `x-end-row` | ✅ | ✅ |
| `x-field-order` | ✅ `orderedEntries` | — |
| `x-required-when` | ✅ | ✅ |
| `x-visible-when` | ✅ | ✅ |
| `x-target-schemas` | ✅ | — |

### 前端踩坑清单

1. **字母序重排**：后端 `properties` 按字母序产出，布局依赖顺序时需后端注入 `x-field-order`，前端按此顺序渲染。
2. **`allOf[$ref]` 包装**：具名枚举/结构体字段外层有 `allOf`，前端 `deref` 会合并外层扩展键，`span`/联动计算需读合并后节点。
3. **分支能力不对齐**：新增扩展前 `grep "x-xxx" SchemaForm.tsx` 确认两条分支都支持。
4. **断言 ant-col 姿势**：`closest(".ant-col")` 会命中 `Form.Item` 内层控制列，需先 `closest(".ant-form-item")` 再向外取列；断言 label 顺序时过滤掉外层「名称/类型」表单项。

## 本地调试

### 调试账号（开发环境）

- 用户名：`admin`
- 密码：`admin888`
- 生产环境通过 `ACMECAST_ADMIN_PASSWORD_HASH` / `ACMECAST_ADMIN_PASSWORD_HASH_FILE` 覆盖。

### 使用 just 启动前、后端

工具链优先取全局 `mise use -g`，未安装时回退仓库 `mise.toml`；`.env` 由 mise 自动加载（首次 `cp .env.example .env`，详见 [本地开发](docs/12-development.md)）。

```bash
just dev               # 后端 0.0.0.0:8080 + 前端 localhost:5173（/api → 8080）
just backend           # 仅后端
just frontend          # 仅前端（首次先 just frontend-install）
just backend hash-password --password 'admin888'   # 生成口令哈希
just gen-api           # 后端 OpenAPI 变更后刷新前端类型（需 8080 在跑）
```

> 切勿绕过 `just` 直接 `cargo run` / `pnpm dev`，否则 `mise` 与 `.env` 注入的 `ACMECAST_JWT_SECRET` 等会丢失。
