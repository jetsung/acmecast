# Docker 镜像

## 使用官方镜像

无需本地构建，直接拉取已发布的镜像：

```bash
docker pull ghcr.io/jetsung/acmecast:latest   # 正式发布版
docker pull ghcr.io/jetsung/acmecast:dev      # 跟踪 dev 分支的开发版
```

- `latest` 随版本发布更新，生产环境建议固定到具体版本号 tag；
- 多架构镜像（`linux/amd64`、`linux/arm64`），按宿主机架构自动选择；
- 教程中所有 `docker run` 示例均可用该镜像直接执行（如
  `docker run --rm ghcr.io/jetsung/acmecast:latest hash-password --password 'xxx'`）。

## 构建

两个构建文件除镜像源配置外完全一致，二选一：

```bash
docker build -f docker/CN.Dockerfile -t acmecast:dev .   # 中国网络：阿里云 apt / rsproxy / npmmirror
docker build -f docker/Dockerfile    -t acmecast:dev .   # 国际/上线：官方源
```

- 构建上下文 = 仓库根；
- 镜像源配置只写入 builder 层，最终运行镜像不含任何镜像源或代理配置；
- 目标平台由 buildx 的 `TARGETPLATFORM` 决定（`linux/amd64` →
  `x86_64-unknown-linux-musl`，`linux/arm64` → `aarch64-unknown-linux-musl`），
  镜像与目标平台同架构，不做交叉编译。

## 三段式结构

| 阶段 | 基础镜像 | 产物 |
|---|---|---|
| `builder` | `rust:1-slim` + musl target | 静态链接的 `/acmecast-server` |
| `frontend-builder` | `node:24-slim` + corepack/pnpm | `frontend/dist` |
| 运行阶段 | `gcr.io/distroless/static-debian13:nonroot` | 最终镜像 |

选择依据：

- 全程 rustls（无 OpenSSL）、SSH 用纯 Rust 的 russh、无系统库依赖 → 可以
  musl 静态链接，运行阶段用 distroless/static（无 shell、无包管理器）。
- 容器以 **uid 65532（nonroot）** 运行；`/data` 声明为 VOLUME。
- Swagger UI 资源在构建期由 utoipa-swagger-ui 的 build.rs 自动从 GitHub 下载
  （与其内置版本配套）；离线/内网构建可传
  `--build-arg SWAGGER_UI_DOWNLOAD_URL=file:///path/to/swagger-ui.zip` 改走本地副本。
- builder 阶段用 cache mount 复用 cargo registry 与 target，增量构建快。

镜像内固定环境变量：

```
ACMECAST_LISTEN=0.0.0.0:8080
ACMECAST_DATA_DIR=/data
ACMECAST_STATIC_DIR=/static
```

`ENTRYPOINT ["acmecast-server"]`（二进制位于 `/usr/bin`）——子命令直接作为
参数：`docker run --rm ghcr.io/jetsung/acmecast:latest hash-password --password 'xxx'`。

## .dockerignore 要点

构建上下文排除：`target/`、`data/`、`*.db*`、编辑器文件、
`frontend/node_modules`、`frontend/dist`、`site/`、`.cache/`、`.cargo/`、
`mise.toml`/`mise.lock`、`openspec/`，以及 **`DNSTOKEN.md`**（本地 DNS 凭据
笔记，绝不进镜像与构建上下文）。完整清单见
[.dockerignore](https://github.com/jetsung/acmecast/blob/dev/.dockerignore)。

## 发布流水线

镜像与文档由 GitHub Actions 发布（不再依赖 CNB）：

- `docker-dev.yml`：push 到 `dev*` 且改动 crates/frontend/docker 时，构建并推送
  `:dev` 到 GHCR；
- `docker-release.yml`：push tag（或手动触发）时构建多架构镜像，推送到
  Docker Hub / GHCR / 腾讯云 / 阿里云 / 华为云（镜像表见 README）；
- `docs.yml`：push 到 `main` / `dev*` 且 docs 变更时，构建文档站并部署到
  GitHub Pages；
- `ci.yml`：lint / test / build / 集成测试，见[本地开发](12-development.md#cigithub-actions)。
