# acmecast 本地开发任务。
#
# 工具链（rust / node / pnpm 等）优先取全局安装（`mise use -g`）；未安装时回退仓库内
# mise.toml 声明的版本。`.env` 提供本地开发变量（ACMECAST_JWT_SECRET 等），后端启动依赖：
# 首次使用：cp .env.example .env（详见 docs/02-getting-started.md）。
#
# 本文件是**所有不依赖 prek 的检查步骤**的唯一入口：prek 只管提交前的文件卫生，
# 其余检查（格式化、静态检查、测试、许可、文档构建）都在这里按需手动执行。
# 每个配方都能单独跑，`just check` 则是把它们组合起来的全量闸门。
#
# 配方按功能分组（just --list 按组显示）：
#   基础        —— 列出全部任务
#   开发服务    —— 起停后端 / 前端 / 本地调试
#   前端工具    —— 前端依赖、API 类型生成、图标生成
#   检查：Rust  —— 格式化、静态检查、测试、构建、许可
#   检查：前端  —— 类型检查、单元测试、构建、端到端
#   检查：文档  —— 文档站构建
#   检查：闸门  —— 上述步骤的组合（check / check-frontend / check-all）

# 默认：列出全部任务
[group("基础")]
default:
    @just --list

# ---- 开发服务 ----

# 启动后端开发服务（API：http://127.0.0.1:8080，接口文档：/swagger-ui）
# 可附带子命令与参数，例如：just backend hash-password '你的口令'
[group("开发服务")]
@backend *args:
    cargo run -p acmecast-server -- {{args}}

# 启动前端 dev server（http://localhost:5173，/api 代理到 8080）
# exec 去掉一层 shell 包装，减少信号转发丢失的环节
[group("开发服务")]
@frontend:
    exec pnpm -C frontend dev

# 同时启动后端与前端本地调试（Ctrl-C 一并退出；任一退出则整体结束）
# 用 setsid 让每个子任务成为独立进程组长，退出时 kill -PID 整组击杀，
# 避免 pnpm/vite 被孤儿化后继续占用 517x 端口。
[group("开发服务")]
dev:
    #!/usr/bin/env bash
    set -euo pipefail
    pids=()
    cleanup() {
        for p in "${pids[@]}"; do
            kill -- -"$p" 2>/dev/null || true
        done
    }
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    setsid just backend & pids+=("$!")
    setsid just frontend & pids+=("$!")
    wait -n

# 停止所有本地开发服务（后端 8080 与前端 517x 的 vite/pnpm/cargo 进程）
[group("开发服务")]
@stop:
    pkill -TERM -f 'node .*[v]ite' 2>/dev/null || true
    pkill -TERM -f 'pnpm -C [f]rontend' 2>/dev/null || true
    pkill -TERM -f 'acmecast-serve[r]' 2>/dev/null || true
    pkill -TERM -f 'just (de[v]|fronten[d]|backen[d])' 2>/dev/null || true
    sleep 1
    @echo "本地开发服务已停止"

# ---- 前端工具 ----

# 安装前端依赖（首次使用或 pnpm-lock.yaml 变更后）
[group("前端工具")]
@frontend-install:
    pnpm -C frontend install

# 后端接口变更后重新生成前端 API 类型（需后端已在 8080 端口运行）
[group("前端工具")]
@gen-api:
    pnpm -C frontend gen:api

# ---- 检查：Rust ----

# 格式化整个 workspace（直接落盘，不做 --check）
[group("检查：Rust")]
@fmt:
    cargo fmt --all

# 静态检查：拒绝任何警告。参数与 CI 的 lint job 逐字对齐
[group("检查：Rust")]
@clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# 测试（**需要 Docker**：pipeline e2e 自起 pebble 容器，方言等价自起 mysql / postgres
# 容器；起不来则跳过并说明）。
# 范围只到 acmecast-server：acmecast-cert 的 JKS 用例要求真实的 keytool，缺了直接
# 失败而不是跳过，而本机没有 JDK（CI 是单独装了 JDK 21 才跑全量）。
# 要跑全量：just test-all（需自备 keytool，设 ACMECAST_KEYTOOL 或安装 JDK）
[group("检查：Rust")]
@test:
    cargo test -p acmecast-server

# 全量测试（--workspace）：额外需要 keytool 提供 acmecast-cert 的 JKS 用例
[group("检查：Rust")]
@test-all:
    cargo test --workspace

# 依赖许可证合规（与 CI 的 license job 同款，许可白名单见 deny.toml）
[group("检查：Rust")]
@license:
    cargo deny check

# 构建整个 workspace（与 CI 的 build job 同款）
[group("检查：Rust")]
@build:
    cargo build --workspace --all-targets

# ---- 检查：前端 ----

# 类型检查（tsc -b --noEmit）
[group("检查：前端")]
@frontend-typecheck:
    pnpm -C frontend typecheck

# 前端单元测试（vitest + jsdom）
[group("检查：前端")]
@frontend-test:
    pnpm -C frontend test

# 类型检查 + 生产构建（build 里的 tsc -b 同时完成类型检查）
[group("检查：前端")]
@frontend-build:
    pnpm -C frontend build

# 端到端用例（Playwright + Chromium；首次需 pnpm exec playwright install --with-deps chromium）
[group("检查：前端")]
@frontend-e2e:
    pnpm -C frontend test:e2e

# ---- 检查：文档 ----

# 构建文档站（--strict：告警即失败；产物在 site/，已 gitignore）
# 依赖：zensical（pip install zensical==0.0.62，与 CI 同版本）
[group("检查：文档")]
@docs-build:
    zensical build --clean --strict

# ---- 检查：闸门 ----

# 后端闸门：格式化 + 静态检查 + 测试（与 CI 的 lint / test job 同款）。
# 只含 Rust 侧，不依赖前端 node_modules——worktrunk 的 pre-merge 钩子
# 在 worktree 里调用本配方（配置在个人全局 worktrunk config），而前端依赖不跨 worktree 共享，
# 混入前端步骤会让合并前的检查因缺依赖而失败。
[group("检查：闸门")]
check: fmt clippy test
    @echo "✅ 后端检查通过"

# 前端闸门：类型检查 + 单元测试（与 CI 的 frontend job 同款）。
# 需要前端依赖：先 just frontend-install
[group("检查：闸门")]
check-frontend: frontend-typecheck frontend-test
    @echo "✅ 前端检查通过"

# 全量闸门：后端 + 前端 + 构建 + 许可 + 文档，逐项复现 CI 的各个 job。
# 前端部分需要依赖（just frontend-install），e2e 还需要先装 Chromium。
[group("检查：闸门")]
check-all: check check-frontend frontend-build license docs-build
    @echo "✅ 全量检查通过"
