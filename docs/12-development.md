# 本地开发

## 环境要求（mise 管理）

项目用 [mise](https://mise.jdx.dev) 钉住全部工具链版本
（[mise.toml](https://github.com/jetsung/acmecast/blob/dev/mise.toml)），进入
仓库目录自动加载：

| 工具 | 版本 | 说明 |
|---|---|---|
| rust | 1.99.0 | 含 clippy / rustfmt / rust-analyzer 组件 |
| node | 24 | 前端 |
| pnpm | 11.20.0 | 与 `frontend/package.json` 的 `packageManager` 一致 |
| prek | latest | Git 钩子（要求 ≥ 0.5.0） |

```bash
mise install        # 安装全部工具链
```

mise 还会自动加载仓库根 `.env`（从
[.env.example](https://github.com/jetsung/acmecast/blob/dev/.env.example) 复制；国内网络加速镜像、
本地开发密钥，已被 gitignore）。utoipa-swagger-ui 的 build.rs 默认从 GitHub 下载
Swagger UI 压缩包（首次构建需外网，产物随 `target/` 复用）；完全离线开发时手动下载
压缩包，并在 `.env` 中设置 `SWAGGER_UI_DOWNLOAD_URL=file:///path/to/swagger-ui.zip`。

!!! note "国内网络"
    `.env.example` 提供腾讯云 rustup/npm 镜像与
    `CARGO_NET_GIT_FETCH_WITH_CLI=true`；`.cargo/config.toml` 已无条件指向
    腾讯云 crates 镜像。`IS_CHINA=1` 仅为标记。

## 检查命令总览

**所有不依赖 prek 的检查步骤都收在 `justfile` 里**，每个都能单独跑：

| 配方 | 命令 | 说明 |
|---|---|---|
| `just fmt` | `cargo fmt --all` | 格式化（直接落盘） |
| `just clippy` | `cargo clippy --workspace --all-targets -- -D warnings` | 静态检查，拒绝任何警告 |
| `just test` | `cargo test -p acmecast-server` | 测试，**需 Docker** |
| `just test-all` | `cargo test --workspace` | 全量测试，**需 keytool** |
| `just build` | `cargo build --workspace --all-targets` | 构建整个 workspace |
| `just license` | `cargo deny check` | 依赖许可证合规（白名单见 [deny.toml](https://github.com/jetsung/acmecast/blob/dev/deny.toml)） |
| `just frontend-typecheck` | `pnpm -C frontend typecheck` | 前端类型检查 |
| `just frontend-test` | `pnpm -C frontend test` | 前端单元测试（vitest） |
| `just frontend-build` | `pnpm -C frontend build` | 类型检查 + 生产构建 |
| `just frontend-e2e` | `pnpm -C frontend test:e2e` | 端到端用例（Playwright） |
| `just docs-build` | `zensical build --clean --strict` | 构建文档站（告警即失败） |

组合闸门：

| 配方 | 内容 | 用途 |
|---|---|---|
| `just check` | fmt + clippy + test | 后端闸门。**worktrunk 的 pre-merge 钩子调用它**，合并前自动跑 |
| `just check-frontend` | 前端类型检查 + 单元测试 | 前端闸门（需先 `just frontend-install`） |
| `just check-all` | 上述全部 + 构建 + 许可 + 文档 | 逐项复现 CI 的各个 job |

> `just check` 只含 Rust 侧：前端依赖不跨 worktree 共享（见
> [`.worktreeinclude`](https://github.com/jetsung/acmecast/blob/dev/.worktreeinclude)），
> 混入前端步骤会让合并前的检查因缺依赖而失败。

## 后端开发

```bash
cargo build --workspace --all-targets                  # 或 just build
cargo fmt --all                                        # 或 just fmt（直接落盘）
cargo clippy --workspace --all-targets -- -D warnings  # 或 just clippy
cargo test -p acmecast-server                          # 或 just test（见下「测试」）
```

本地起服务（另开终端跑前端）：

```bash
export ACMECAST_JWT_SECRET=dev-only-jwt-secret
export ACMECAST_CREDENTIAL_KEY=Y2ktb25seS1rZXktZm9yLXRlc3RpbmctMzItYnl0ZXM=  # 32 字节 base64
export ACMECAST_ADMIN_PASSWORD_HASH="$(cargo run -p acmecast-server -- hash-password --password dev | head -1)"
cargo run -p acmecast-server            # 或 just backend；默认 0.0.0.0:8080，数据 ./data
```

## 前端开发

```bash
cd frontend
pnpm install          # 或 just frontend-install（首次或 pnpm-lock.yaml 变更后）
pnpm dev              # 或 just frontend；http://localhost:5173，/api 代理到 127.0.0.1:8080（需先起后端）
pnpm build            # 或 just frontend-build（tsc -b && vite build，含类型检查）
pnpm typecheck        # 或 just frontend-typecheck
pnpm test             # 或 just frontend-test
pnpm test:e2e         # 或 just frontend-e2e（首次需 pnpm exec playwright install --with-deps chromium）
pnpm gen:api          # 或 just gen-api（需后端 8080 在跑）
```

`just` 只是上述命令的快捷封装；不装 `just` 时直接用左侧原生命令即可。

技术栈：React 19 + TypeScript + Vite 7 + Ant Design 6 + react-router 7 +
zustand（登录态持久化到 localStorage）+ @tanstack/react-query +
openapi-fetch。

## 测试

| 命令 | 说明 |
|---|---|
| `just test`（`cargo test -p acmecast-server`） | 本地常用全集：pipeline e2e 会自起 **pebble** 容器（需 Docker）；方言等价测试自起 MySQL/Postgres 容器，起不来则跳过 |
| `just test-all`（`cargo test --workspace`） | 全量；**需要 keytool**（acmecast-cert 的 JKS 用例显式依赖，装 JDK 或设 `ACMECAST_KEYTOOL`） |
| `cargo test -p acmecast-server --test dialect_equivalence -- mysql_` | MySQL 方言等价（需 `ACMECAST_TEST_MYSQL_URL` 或 Docker） |
| `cargo test -p acmecast-server --test dialect_equivalence -- postgres_` | PostgreSQL 方言等价（`ACMECAST_TEST_POSTGRES_URL`） |

## Git 钩子（prek）

```bash
prek install                     # 装 pre-commit 钩子
prek run --all-files             # 手动全量跑（文件卫生 + cargo fmt）
```

- pre-commit：文件卫生（trailing-whitespace、end-of-file、LF、yaml/toml/json
  校验、大文件检查）+ `cargo fmt`。
- 刻意不含 detect-private-key：源码中有合法的 PEM 字符串常量，会全线误报。
- **没有 pre-push 钩子**：`cargo clippy` 与 `cargo test` 是分钟级的重检查，
  放进 push 钩子会在代码没有变化时重复付出等待代价（已手动跑过、或把多个
  commit 合并成一个再推）。改为按需手动执行（见上「检查命令总览」）：

```bash
just check                       # fmt + clippy + test（与合并前的闸门同款）
```

  `just check` 也会被 worktrunk 的 `pre-merge` 钩子调用，合并前自动跑一次。
  要恢复推送前自动检查，见
  [prek.toml](https://github.com/jetsung/acmecast/blob/dev/prek.toml) 中注释掉的 `cargo-clippy` /
  `cargo-test` 两个钩子块。

## 文档开发

```bash
pip install zensical==0.0.62     # 与 CI 同版本
zensical serve                   # 本地预览
zensical build --clean --strict  # 严格构建（告警即失败），产物在 site/
```

等价于 `just docs-build`。配置在仓库根
[zensical.toml](https://github.com/jetsung/acmecast/blob/dev/zensical.toml)，文档源 `docs/`，
产物 `site/`（已 gitignore）。

## CI（GitHub Actions）

push 到 `main` 与全部 PR 触发，九个 job：

1. **lint**：rustfmt + clippy（参数与 prek 逐字对齐）—— 本地 `just clippy`
2. **frontend**：pnpm install/test/build（含类型检查）+ playwright e2e —— 本地
   `just check-frontend`（e2e 需 `just frontend-e2e`）
3. **docs**：`zensical build --clean --strict` —— 本地 `just docs-build`
4. **build**：`cargo build --workspace --all-targets` —— 本地 `just build`
5. **test**：`cargo test --workspace`（带 JDK 21 提供 keytool）—— 本地 `just test-all`
6. **license**：`cargo deny check`（许可白名单见
   [deny.toml](https://github.com/jetsung/acmecast/blob/dev/deny.toml)；明确拒绝
   GPL-2.0/LGPL-2.1）—— 本地 `just license`
7. **integration-sqlite / mysql / postgres**：三方言集成测试（三个独立 job）

本地逐项复现这些 job：`just check-all`。

## 依赖纪律

- 全程 rustls，**不引入 OpenSSL**（musl 静态构建的前提）。
- SSH 用纯 Rust 的 `russh`，不依赖系统 libssh2。
- 内部 crate 依赖统一在 workspace 根钉版本（`publish = false`）。
- 提交前 `cargo deny check` 不过不要合入。
