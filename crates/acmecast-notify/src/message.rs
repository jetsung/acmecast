//! 统一事件消息：文本渠道与通用 JSON 渠道共用的消息模型。
//!
//! 素材由 `WebhookEventSink` 查库组装；这里只负责「拿到了素材怎么表达」。
//! 消息不含私钥等凭据内容——域名与目标描述来自流水线配置，天然无敏感信息。

use chrono::{DateTime, Utc};
use serde_json::json;

/// 一条待投递的通知消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationMessage {
    /// 事件标识（`pipeline.succeeded` / `pipeline.failed` / `test`）。
    pub event: String,
    /// 事件标题（如「流水线运行成功」）。
    pub title: String,
    /// 流水线名称。
    pub pipeline: String,
    /// 触发来源标识（`manual` / `cron` / `renewal`）。
    pub trigger: String,
    /// 事件发生时间。
    pub occurred_at: DateTime<Utc>,
    /// 申请的域名列表；取自流水线定义里 `cert.apply` 步骤的输入。
    pub domains: Vec<String>,
    /// 失败步骤与原因；仅 `pipeline.failed` 事件携带。
    pub failure: Option<FailureDetail>,
    /// 运行简讯素材（总耗时与各步骤状态）；运行结束事件携带。
    pub summary: Option<SummaryDetail>,
    /// ACME 证书详情（平台、签发/到期时间、续期时间等）；含 `cert.apply` 时可选携带。
    pub cert_detail: Option<CertNotificationDetail>,
    /// 部署目标详情（目标方式、主机档案、跳板机、腾讯云证书 ID、S3/WebDAV/Local 去向等）。
    pub deploy_targets: Vec<DeployTargetDetail>,
    /// 本次运行的 `cert.apply` 是否因未到续期窗口跳过了申请（证书未从上游更新）。
    ///
    /// 为 `true` 时仍发出通知的唯一场景是运行失败：文本简讯在「部署详情」
    /// 段标注部署用的是库中现有证书，JSON 负载输出顶层 `cert_apply_skipped`。
    pub cert_apply_skipped: bool,
}

/// ACME 证书申请与生命周期详情。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertNotificationDetail {
    /// ACME 平台名称（如 `Let's Encrypt`、`ZeroSSL`、`自定义 ACME (...)`）。
    pub acme_provider: Option<String>,
    /// ACME 账号凭据名称。
    pub account_name: Option<String>,
    /// 证书生效（申请）时间。
    pub not_before: Option<DateTime<Utc>>,
    /// 证书到期时间。
    pub not_after: Option<DateTime<Utc>>,
    /// 证书总有效期天数。
    pub valid_days: Option<i64>,
    /// 距离到期的剩余天数（负数表示已过期）。
    pub remaining_days: Option<i64>,
    /// 提前续期天数（`0` 表示每次运行均强制更新）。
    pub renew_before_days: Option<i32>,
    /// 预计下次更新时间（`not_after - renew_before_days`）。
    pub next_renewal_at: Option<DateTime<Utc>>,
}

/// 单个 `cert.deploy` 步骤的部署目标详情（均已脱敏）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployTargetDetail {
    /// 步骤序号（从 1 起）。
    pub step: i32,
    /// 部署目标方式（`ssh` / `local` / `webdav` / `s3` / `tencent-ssl`）。
    pub target: String,
    /// 本步骤执行状态。
    pub status: SummaryStepStatus,
    /// 关联主凭据 ID。
    pub credential_id: Option<i64>,
    /// 关联主凭据名称。
    pub credential_name: Option<String>,
    /// 脱敏后的目标端点/主机摘要（如 `10.0.0.1:22`、`bucket/region`、`https://dav.example.com`）。
    pub endpoint: Option<String>,
    /// 跳板机信息（仅 SSH 启用跳板机时携带）。
    pub bastion: Option<String>,
    /// 腾讯云 SSL 返回的云端证书 ID 列表。
    pub cert_ids: Vec<String>,
}

/// 失败事件素材：哪一步失败了、为什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureDetail {
    /// 失败步骤的任务类型标识（如 `cert.deploy`）。
    pub step_type: String,
    /// 失败步骤序号（从 1 起，与运行历史展示一致）。
    pub step: i32,
    /// 失败原因摘要。
    pub reason: String,
}

/// 简讯中的单步执行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryStepStatus {
    /// 已成功执行。
    Succeeded,
    /// 执行失败（运行因它中止）。
    Failed,
    /// 因停用被跳过。
    Skipped,
    /// 尚未执行（排在本步之后的位置）。
    NotRun,
}

impl SummaryStepStatus {
    /// 中文标签（文本消息用）。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Succeeded => "成功",
            Self::Failed => "失败",
            Self::Skipped => "跳过",
            Self::NotRun => "未执行",
        }
    }

    /// 机器友好标识（JSON 负载用）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::NotRun => "not_run",
        }
    }
}

/// 简讯中的单步记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryStep {
    /// 步骤类型标识。
    pub type_id: String,
    /// 执行状态（成功/失败/跳过/未执行）。
    pub status: SummaryStepStatus,
    /// 跳过原因（仅跳过且原因明确时携带，如 `cert.apply` 未到续期窗口）。
    pub reason: Option<String>,
}

/// 简讯素材：运行总耗时与各步骤状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryDetail {
    /// 运行总耗时（秒）。
    pub duration_secs: u64,
    /// 各步骤状态，按流水线顺序排列。
    pub steps: Vec<SummaryStep>,
}

/// 统一渲染契约：渠道适配器与投递执行器只认这份接口。
///
/// [`NotificationMessage`]（流水线运行简讯）与全局序列汇总消息
/// （`GlobalSummaryMessage`）都实现它；模板变量、飞书/钉钉壳体、通用
/// webhook 负载均从这里的访问器取值——新增消息类型即自动获得全部渠道。
pub trait RenderableMessage: Send + Sync {
    /// 事件标识（文本模板与日志用）。
    fn event(&self) -> &str;
    /// 消息标题（email 的 subject、webhook 模板变量）。
    fn title(&self) -> &str;
    /// 流水线名称；非流水线消息返回空串。
    fn pipeline(&self) -> &str;
    /// 触发来源标识（`manual` / `cron` / `renewal` / `global`）。
    fn trigger(&self) -> &str;
    /// 事件发生时间。
    fn occurred_at(&self) -> DateTime<Utc>;
    /// 域名列表；非证书申请类消息为空切片。
    fn domains(&self) -> &[String];
    /// 渲染为统一纯文本（IM 文本渠道与邮件正文共用）。
    fn render_text(&self) -> String;
    /// 渲染为通用 webhook 的 JSON 负载。
    fn payload_json(&self) -> serde_json::Value;
    /// 渲染为飞书（Lark）自定义机器人的 text 消息体。
    ///
    /// 签名字段由发送路径按 [`crate::sign::SignKind::Feishu`] 附加。
    fn feishu_text_json(&self) -> serde_json::Value {
        json!({
            "msg_type": "text",
            "content": { "text": self.render_text() },
        })
    }
    /// 渲染为钉钉自定义机器人的 text 消息体。
    ///
    /// 签名走地址查询参数，由发送路径按 [`crate::sign::SignKind::DingTalk`] 附加。
    fn dingtalk_text_json(&self) -> serde_json::Value {
        json!({
            "msgtype": "text",
            "text": { "content": self.render_text() },
        })
    }
}

impl NotificationMessage {
    /// 简讯是否承载失败结果（失败简讯必带失败详情）。
    #[must_use]
    fn is_failure(&self) -> bool {
        self.failure.is_some()
    }

    /// 渲染为 IM 文本消息。
    ///
    /// 单段纯文本：标题起头，字段逐行列出；缺省的素材（无域名/目标）直接
    /// 省略对应行，不输出「无」之类的占位。
    #[must_use]
    pub fn render_text(&self) -> String {
        let mut lines = vec![
            format!("【AcmeCast】{}", self.title),
            format!("流水线：{}", self.pipeline),
            format!("触发来源：{}", trigger_label(&self.trigger)),
            format!("时间：{}", self.occurred_at.format("%Y-%m-%d %H:%M:%S UTC")),
        ];
        if let Some(failure) = &self.failure {
            lines.push(format!(
                "失败步骤：{}（第 {} 步）",
                failure.step_type, failure.step
            ));
            lines.push(format!("失败原因：{}", failure.reason));
        }
        if !self.domains.is_empty() {
            lines.push(format!("域名：{}", self.domains.join(", ")));
        }
        if let Some(cert) = &self.cert_detail {
            if let Some(provider) = &cert.acme_provider {
                let text = match &cert.account_name {
                    Some(name) if !name.trim().is_empty() => format!("{provider}（账号：{name}）"),
                    _ => provider.clone(),
                };
                lines.push(format!("ACME 平台：{text}"));
            }
            if let Some(not_before) = cert.not_before {
                lines.push(format!(
                    "申请时间：{}",
                    not_before.format("%Y-%m-%d %H:%M:%S UTC")
                ));
            }
            if let Some(not_after) = cert.not_after {
                lines.push(format!(
                    "到期时间：{}",
                    not_after.format("%Y-%m-%d %H:%M:%S UTC")
                ));
            }
            let remaining_text = cert.remaining_days.map(|days| {
                if days < 0 {
                    format!("已过期 {} 天", -days)
                } else {
                    format!("剩余 {days} 天")
                }
            });
            let duration_line = match (cert.valid_days, remaining_text) {
                (Some(valid), Some(rem)) => Some(format!("{valid} 天（{rem}）")),
                (Some(valid), None) => Some(format!("{valid} 天")),
                (None, Some(rem)) => Some(rem),
                (None, None) => None,
            };
            if let Some(duration_line) = duration_line {
                lines.push(format!("到期时长：{duration_line}"));
            }
            if let Some(next_at) = cert.next_renewal_at {
                let note = cert
                    .renew_before_days
                    .filter(|d| *d > 0)
                    .map(|d| format!("（到期前 {d} 天）"))
                    .unwrap_or_default();
                lines.push(format!(
                    "下次更新时间：{}{note}",
                    next_at.format("%Y-%m-%d %H:%M:%S UTC")
                ));
            } else if cert.renew_before_days == Some(0) {
                lines.push("下次更新时间：每次运行均强制更新（renew_before_days=0）".to_owned());
            }
        }
        if let Some(summary) = &self.summary {
            lines.push(format!(
                "运行结果：{}",
                if self.is_failure() {
                    "失败"
                } else {
                    "成功"
                }
            ));
            lines.push(format!(
                "总耗时：{}",
                format_duration(summary.duration_secs)
            ));
            lines.push("步骤状态：".to_owned());
            for step in &summary.steps {
                let line = match &step.reason {
                    Some(reason) => {
                        format!("- {}：{}（{reason}）", step.type_id, step.status.label())
                    }
                    None => format!("- {}：{}", step.type_id, step.status.label()),
                };
                lines.push(line);
            }
        }
        if !self.deploy_targets.is_empty() {
            lines.push("部署详情：".to_owned());
            if self.cert_apply_skipped {
                lines.push("本次证书未从上游更新（步骤一跳过），部署使用库中现有证书".to_owned());
            }
            for target in &self.deploy_targets {
                lines.push(format_deploy_target_line(target));
            }
        }
        lines.join("\n")
    }

    /// 渲染为飞书（Lark）自定义机器人的 text 消息。
    ///
    /// 签名字段由发送路径按 [`crate::sign::SignKind::Feishu`] 附加，
    /// 这里只负责消息本体。
    #[must_use]
    pub fn feishu_text_json(&self) -> serde_json::Value {
        json!({
            "msg_type": "text",
            "content": { "text": self.render_text() },
        })
    }

    /// 渲染为钉钉自定义机器人的 text 消息。
    ///
    /// 签名走地址查询参数，由发送路径按 [`crate::sign::SignKind::DingTalk`]
    /// 附加，这里只负责消息本体。
    #[must_use]
    pub fn dingtalk_text_json(&self) -> serde_json::Value {
        json!({
            "msgtype": "text",
            "text": { "content": self.render_text() },
        })
    }

    /// 渲染为通用 webhook 的 JSON 负载。
    ///
    /// 字段名对机器友好（触发来源用原始标识而非中文标签），可选字段
    /// 缺省时省略键，消费方按存在性判断即可。
    #[must_use]
    pub fn payload_json(&self) -> serde_json::Value {
        let mut payload = json!({
            "event": self.event,
            "title": self.title,
            "pipeline": self.pipeline,
            "trigger": self.trigger,
            "occurred_at": self.occurred_at.to_rfc3339(),
        });
        if !self.domains.is_empty() {
            payload["domains"] = json!(self.domains);
        }
        if let Some(failure) = &self.failure {
            payload["failure"] = json!({
                "step_type": failure.step_type,
                "step": failure.step,
                "reason": failure.reason,
            });
        }
        if let Some(summary) = &self.summary {
            payload["summary"] = json!({
                "result": if self.is_failure() { "failed" } else { "success" },
                "duration_secs": summary.duration_secs,
                "steps": summary
                    .steps
                    .iter()
                    .map(|step| {
                        let mut item = serde_json::Map::new();
                        item.insert("type_id".to_owned(), json!(step.type_id));
                        item.insert("status".to_owned(), json!(step.status.as_str()));
                        if let Some(reason) = &step.reason {
                            item.insert("reason".to_owned(), json!(reason));
                        }
                        serde_json::Value::Object(item)
                    })
                    .collect::<Vec<_>>(),
            });
        }
        if let Some(cert) = &self.cert_detail {
            let mut cert_obj = serde_json::Map::new();
            if let Some(provider) = &cert.acme_provider {
                cert_obj.insert("acme_provider".to_owned(), json!(provider));
            }
            if let Some(name) = &cert.account_name {
                cert_obj.insert("account_name".to_owned(), json!(name));
            }
            if let Some(not_before) = cert.not_before {
                cert_obj.insert("not_before".to_owned(), json!(not_before.to_rfc3339()));
            }
            if let Some(not_after) = cert.not_after {
                cert_obj.insert("not_after".to_owned(), json!(not_after.to_rfc3339()));
            }
            if let Some(valid_days) = cert.valid_days {
                cert_obj.insert("valid_days".to_owned(), json!(valid_days));
            }
            if let Some(remaining_days) = cert.remaining_days {
                cert_obj.insert("remaining_days".to_owned(), json!(remaining_days));
            }
            if let Some(days) = cert.renew_before_days {
                cert_obj.insert("renew_before_days".to_owned(), json!(days));
            }
            if let Some(next_at) = cert.next_renewal_at {
                cert_obj.insert("next_renewal_at".to_owned(), json!(next_at.to_rfc3339()));
            }
            if !cert_obj.is_empty() {
                payload["certificate"] = serde_json::Value::Object(cert_obj);
            }
        }
        if !self.deploy_targets.is_empty() {
            payload["deploy_targets"] = json!(
                self.deploy_targets
                    .iter()
                    .map(|target| {
                        let mut item = serde_json::Map::new();
                        item.insert("step".to_owned(), json!(target.step));
                        item.insert("target".to_owned(), json!(target.target));
                        item.insert("status".to_owned(), json!(target.status.as_str()));
                        if let Some(cid) = target.credential_id {
                            item.insert("credential_id".to_owned(), json!(cid));
                        }
                        if let Some(name) = &target.credential_name {
                            item.insert("credential_name".to_owned(), json!(name));
                        }
                        if let Some(endpoint) = &target.endpoint {
                            item.insert("endpoint".to_owned(), json!(endpoint));
                        }
                        if let Some(bastion) = &target.bastion {
                            item.insert("bastion".to_owned(), json!(bastion));
                        }
                        if !target.cert_ids.is_empty() {
                            item.insert("cert_ids".to_owned(), json!(target.cert_ids));
                        }
                        serde_json::Value::Object(item)
                    })
                    .collect::<Vec<_>>()
            );
        }
        if self.cert_apply_skipped {
            payload["cert_apply_skipped"] = json!(true);
        }
        payload
    }
}

/// 格式化单条 `cert.deploy` 目标详情行。
fn format_deploy_target_line(target: &DeployTargetDetail) -> String {
    let mut parts = Vec::new();
    match (target.credential_id, &target.credential_name) {
        (Some(id), Some(name)) => parts.push(format!("凭据 {name}（id={id}）")),
        (Some(id), None) => parts.push(format!("credential_id={id}")),
        (None, Some(name)) => parts.push(format!("凭据 {name}")),
        (None, None) => {}
    }
    if let Some(endpoint) = &target.endpoint {
        parts.push(format!("目标 {endpoint}"));
    }
    if let Some(bastion) = &target.bastion {
        parts.push(format!("跳板机 {bastion}"));
    }
    if !target.cert_ids.is_empty() {
        parts.push(format!("证书 ID：{}", target.cert_ids.join(", ")));
    }
    let detail = if parts.is_empty() {
        "未配置详情".to_owned()
    } else {
        parts.join("，")
    };
    format!(
        "- 步骤 {} [{}]（{}）：{detail}",
        target.step,
        target.target,
        target.status.label()
    )
}

/// 秒数 → 可读时长文案（如「3 分 5 秒」）。
fn format_duration(secs: u64) -> String {
    let hours = secs / 3600;
    let minutes = secs % 3600 / 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("{hours} 小时 {minutes} 分 {seconds} 秒")
    } else if minutes > 0 {
        format!("{minutes} 分 {seconds} 秒")
    } else {
        format!("{seconds} 秒")
    }
}

/// 触发来源的中文标签。
///
/// 未知标识原样返回：文案缺失不该让消息丢内容。
#[must_use]
pub fn trigger_label(trigger: &str) -> &str {
    match trigger {
        "manual" => "手动",
        "cron" => "定时",
        "renewal" => "续期",
        "global" => "全局",
        other => other,
    }
}

impl RenderableMessage for NotificationMessage {
    fn event(&self) -> &str {
        &self.event
    }
    fn title(&self) -> &str {
        &self.title
    }
    fn pipeline(&self) -> &str {
        &self.pipeline
    }
    fn trigger(&self) -> &str {
        &self.trigger
    }
    fn occurred_at(&self) -> DateTime<Utc> {
        self.occurred_at
    }
    fn domains(&self) -> &[String] {
        &self.domains
    }
    fn render_text(&self) -> String {
        Self::render_text(self)
    }
    fn payload_json(&self) -> serde_json::Value {
        Self::payload_json(self)
    }
    fn feishu_text_json(&self) -> serde_json::Value {
        Self::feishu_text_json(self)
    }
    fn dingtalk_text_json(&self) -> serde_json::Value {
        Self::dingtalk_text_json(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EVENT_CERT_APPLY;
    use chrono::TimeZone;

    fn sample() -> NotificationMessage {
        NotificationMessage {
            event: EVENT_CERT_APPLY.to_owned(),
            title: "证书申请成功".to_owned(),
            pipeline: "example-pipeline".to_owned(),
            trigger: "cron".to_owned(),
            occurred_at: Utc.with_ymd_and_hms(2026, 10, 4, 12, 0, 0).unwrap(),
            domains: vec!["a.example.com".to_owned(), "b.example.com".to_owned()],
            failure: None,
            summary: None,
            cert_detail: None,
            deploy_targets: Vec::new(),
            cert_apply_skipped: false,
        }
    }

    #[test]
    fn text_contains_all_required_fields() {
        let text = sample().render_text();
        assert!(text.contains("证书申请成功"), "{text}");
        assert!(text.contains("example-pipeline"), "{text}");
        assert!(text.contains("定时"), "{text}");
        assert!(text.contains("2026-10-04 12:00:00 UTC"), "{text}");
        assert!(text.contains("a.example.com, b.example.com"), "{text}");
    }

    #[test]
    fn text_omits_missing_sections() {
        let mut message = sample();
        message.domains.clear();
        let text = message.render_text();
        assert!(!text.contains("域名"), "{text}");
    }

    #[test]
    fn text_never_carries_private_key_material() {
        let text = sample().render_text();
        assert!(!text.contains("PRIVATE KEY"), "{text}");
        assert!(!text.to_lowercase().contains("secret"), "{text}");
    }

    #[test]
    fn payload_json_keeps_raw_trigger_and_omits_empty() {
        let payload = sample().payload_json();
        assert_eq!(payload["event"], "cert.apply");
        assert_eq!(payload["trigger"], "cron");
        assert_eq!(payload["domains"][0], "a.example.com");
        assert!(
            payload["occurred_at"]
                .as_str()
                .is_some_and(|value| value.ends_with('+')
                    || value.ends_with('Z')
                    || value.contains('+'))
        );
    }

    #[test]
    fn trigger_label_covers_known_sources() {
        assert_eq!(trigger_label("manual"), "手动");
        assert_eq!(trigger_label("cron"), "定时");
        assert_eq!(trigger_label("renewal"), "续期");
        assert_eq!(trigger_label("global"), "全局");
        assert_eq!(trigger_label("whatever"), "whatever");
    }

    #[test]
    fn text_includes_failure_step_and_reason() {
        let mut message = sample();
        message.event = "pipeline.failed".to_owned();
        message.title = "流水线失败".to_owned();
        message.failure = Some(FailureDetail {
            step_type: "cert.deploy".to_owned(),
            step: 2,
            reason: "连接超时".to_owned(),
        });
        let text = message.render_text();
        assert!(text.contains("流水线失败"), "{text}");
        assert!(text.contains("失败步骤：cert.deploy（第 2 步）"), "{text}");
        assert!(text.contains("失败原因：连接超时"), "{text}");
    }

    #[test]
    fn text_marks_apply_skip_with_reason_and_deploy_note() {
        let mut message = sample();
        message.event = "pipeline.failed".to_owned();
        message.title = "流水线运行失败".to_owned();
        message.cert_apply_skipped = true;
        message.deploy_targets = vec![DeployTargetDetail {
            step: 2,
            target: "ssh".to_owned(),
            status: SummaryStepStatus::Failed,
            credential_id: Some(3),
            credential_name: Some("web-01".to_owned()),
            endpoint: Some("10.0.0.10:22".to_owned()),
            bastion: None,
            cert_ids: Vec::new(),
        }];
        message.summary = Some(SummaryDetail {
            duration_secs: 12,
            steps: vec![
                SummaryStep {
                    type_id: "cert.apply".to_owned(),
                    status: SummaryStepStatus::Skipped,
                    reason: Some("未到续期窗口，证书未从上游更新".to_owned()),
                },
                SummaryStep {
                    type_id: "cert.deploy".to_owned(),
                    status: SummaryStepStatus::Failed,
                    reason: None,
                },
            ],
        });
        let text = message.render_text();
        assert!(
            text.contains("- cert.apply：跳过（未到续期窗口，证书未从上游更新）"),
            "{text}"
        );
        assert!(
            text.contains("本次证书未从上游更新（步骤一跳过），部署使用库中现有证书"),
            "{text}"
        );
        assert!(!text.contains("路径"), "{text}");
        // 正常路径场景不输出标注行。
        message.cert_apply_skipped = false;
        let text = message.render_text();
        assert!(!text.contains("本次证书未从上游更新"), "{text}");
    }

    #[test]
    fn payload_flags_cert_apply_skipped_only_when_skipped() {
        let mut message = sample();
        message.cert_apply_skipped = true;
        message.deploy_targets = vec![DeployTargetDetail {
            step: 2,
            target: "local".to_owned(),
            status: SummaryStepStatus::Failed,
            credential_id: None,
            credential_name: None,
            endpoint: None,
            bastion: None,
            cert_ids: Vec::new(),
        }];
        let payload = message.payload_json();
        assert_eq!(payload["cert_apply_skipped"], true);
        assert!(payload["deploy_targets"][0].get("paths").is_none());

        message.cert_apply_skipped = false;
        let payload = message.payload_json();
        assert!(payload.get("cert_apply_skipped").is_none(), "{payload}");
    }

    #[test]
    fn text_includes_summary_result_duration_and_steps() {
        let mut message = sample();
        message.event = "pipeline.succeeded".to_owned();
        message.title = "流水线运行成功".to_owned();
        message.summary = Some(SummaryDetail {
            duration_secs: 185,
            steps: vec![
                SummaryStep {
                    type_id: "cert.apply".to_owned(),
                    status: SummaryStepStatus::Succeeded,
                    reason: None,
                },
                SummaryStep {
                    type_id: "cert.deploy".to_owned(),
                    status: SummaryStepStatus::Skipped,
                    reason: None,
                },
            ],
        });
        let text = message.render_text();
        assert!(text.contains("运行结果：成功"), "{text}");
        assert!(text.contains("总耗时：3 分 5 秒"), "{text}");
        assert!(text.contains("- cert.apply：成功"), "{text}");
        assert!(text.contains("- cert.deploy：跳过"), "{text}");
    }

    #[test]
    fn payload_json_carries_failure_detail() {
        let mut message = sample();
        message.event = "pipeline.failed".to_owned();
        message.failure = Some(FailureDetail {
            step_type: "cert.deploy".to_owned(),
            step: 2,
            reason: "连接超时".to_owned(),
        });
        let payload = message.payload_json();
        assert_eq!(payload["failure"]["step_type"], "cert.deploy");
        assert_eq!(payload["failure"]["step"], 2);
        assert_eq!(payload["failure"]["reason"], "连接超时");
    }

    #[test]
    fn payload_json_carries_summary_detail() {
        let mut message = sample();
        message.event = "pipeline.succeeded".to_owned();
        message.summary = Some(SummaryDetail {
            duration_secs: 45,
            steps: vec![SummaryStep {
                type_id: "cert.apply".to_owned(),
                status: SummaryStepStatus::NotRun,
                reason: None,
            }],
        });
        let payload = message.payload_json();
        assert_eq!(payload["summary"]["result"], "success");
        assert_eq!(payload["summary"]["duration_secs"], 45);
        assert_eq!(payload["summary"]["steps"][0]["type_id"], "cert.apply");
        assert_eq!(payload["summary"]["steps"][0]["status"], "not_run");
    }

    #[test]
    fn format_duration_covers_scales() {
        assert_eq!(format_duration(0), "0 秒");
        assert_eq!(format_duration(45), "45 秒");
        assert_eq!(format_duration(185), "3 分 5 秒");
        assert_eq!(format_duration(3661), "1 小时 1 分 1 秒");
    }
}
