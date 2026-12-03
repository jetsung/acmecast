# AcmeCast

AcmeCast 是证书自动签发与部署系统：以 ACME 协议向 Let's Encrypt（或自建 CA）申请证书，
按流水线自动完成 DNS 挑战、证书入库与部署到本地/远程目标，并通过 cron 或到期
扫描自动续期。提供带鉴权的 REST API 与 OpenAPI 文档，为前端 SPA 与第三方集成
提供统一入口。

## 能力一览

- **ACME 申请**：内置 Let's Encrypt（含 Staging）、ZeroSSL、Google（含测试）、
  FreeSSL 等 CA 端点，支持自定义目录 URL 与 EAB（外部账号绑定）；账号凭据首次
  使用时注册、之后自动复用。
- **DNS-01 挑战**：内置 Cloudflare、阿里云、腾讯云 DNSPod、腾讯云 EdgeOne 与
  acme-dns（自建）五类提供商，写入后等待权威 NS 可见再通知 CA 验证，支持通配符
  证书与 domain-alias（CNAME 委派）模式。
- **流水线编排**：`cert.apply`（申请）→ `cert.store`（入库）→ `cert.deploy`
  （部署）三步串成流水线，步骤可停用、产物逐段传递。
- **部署目标**：本地文件系统、SSH 远程主机、腾讯云 SSL 证书库、S3 兼容存储与
  WebDAV；云 API 目标同指纹跳过写入，文件类目标每次写入。
- **自动续期**：流水线级 cron 或按域名集合到期扫描（默认阈值 30 天），另有全局
  调度按 cron 串行跑全量启用流水线（带到期预筛）；同窗口重复触发自动去重，全部
  触发落审计记录。
- **证书管理**：证书入库去重、到期状态判定（健康/临期/已过期）、下载
  PEM/DER/PFX/P7B/JKS 五种格式、向 CA 吊销并归档。
- **运行通知**：证书实际更新或运行失败时，向流水线选中的通知凭据（飞书 / 钉钉 /
  通用 webhook / SMTP 邮件）投递简讯；全局调度序列结束另发一条汇总。投递不阻塞
  流水线。
- **安全**：全部 `/api/` 端点（除登录与文档）强制 Bearer JWT；管理员口令以
  Argon2 PHC 存储；登录失败限流锁定；凭据以 AES-256-GCM 加密落库，密钥只存在
  于环境变量。

## 阅读路径

| 我想…… | 看这里 |
|---|---|
| 尽快跑起来 | [快速开始](02-getting-started.md) / [Docker 部署](13-docker-deployment.md) |
| 了解整体结构 | [架构设计](01-architecture.md) |
| 配置服务 | [配置参考](03-configuration.md) |
| 配 DNS 与账号凭据 | [凭据体系](04-credentials.md) / [DNS 提供商](06-dns-providers.md) |
| 建一条签发流水线 | [流水线](05-pipelines.md) / [部署目标](07-deploy-targets.md) |
| 运行结束后推送 IM 或邮箱 | [通知](03-configuration.md#notify)（[凭据体系](04-credentials.md)） |
| 自动续期 | [定时调度与自动续期](08-scheduling.md) |
| 对接 API | [REST API](09-api.md) |
| 换数据库 / 备份 | [数据库与数据目录](11-database.md) |
| 参与开发 | [本地开发](12-development.md) |
| 出了问题 | [排障与已知限制](15-troubleshooting.md) |

## 许可

本项目以 Apache-2.0 许可发布，许可证全文见
[LICENSE](https://github.com/jetsung/acmecast/blob/dev/LICENSE)。
