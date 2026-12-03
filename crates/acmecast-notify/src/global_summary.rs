//! 全局调度序列汇总消息：一条「证书是否申请成功」的分组简报。
//!
//! 文案结构参考 acme.sh 续期 cron 的 Bulk 汇总（`renewAll()`）：标题按
//! 结果拼接状态词，正文按「失败 / 成功」分组、每组内逐条成员缩进一行；
//! 预筛跳过的成员不出明细（只进摘要行）——与「未到期不产生通知噪音」
//! 的序列预筛目标一致。素材由调度引擎经回调投递到装配层，装配层把
//! [`GlobalSequenceSummary`](acmecast_scheduler) 的字段映射进来——本模块
//! 不依赖调度引擎，只认自己的输入类型。
//!
//! 与 [`crate::message::NotificationMessage`]（流水线运行简讯）互不复用：
//! 全局场景只关心证书申请结果，不走完整模板。

use chrono::{DateTime, Utc};
use serde_json::json;

use crate::message::RenderableMessage;

/// 汇总事件标识：全局串行序列结束。
pub const EVENT_GLOBAL_SCHEDULE_SUMMARY: &str = "global.schedule.summary";

/// 成员明细行（渲染的最小素材）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberLine {
    /// 成员流水线主键。
    pub pipeline_id: i64,
    /// 成员流水线名称。
    pub name: String,
    /// 结果分类标识：`renewed` / `renew_failed` / `deploy_failed` / `start_failed`。
    pub classification: String,
    /// 原因摘要（失败与部署失败时携带）。
    pub reason: Option<String>,
}

impl MemberLine {
    /// 是否属于失败分组（申请失败或启动失败）。
    #[must_use]
    pub fn is_failed(&self) -> bool {
        matches!(
            self.classification.as_str(),
            "renew_failed" | "start_failed"
        )
    }

    /// 是否属于成功分组（申请成功，含部署失败）。
    #[must_use]
    pub fn is_succeeded(&self) -> bool {
        matches!(self.classification.as_str(), "renewed" | "deploy_failed")
    }
}

/// 全局序列汇总消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalSummaryMessage {
    /// 序列结束时刻。
    occurred_at: DateTime<Utc>,
    /// 实际启动成员数。
    started: usize,
    /// 预筛跳过数。
    skipped_not_due: usize,
    /// 运行中跳过数。
    skipped_running: usize,
    /// 成员明细（仅实际启动的成员，按序列处理顺序）。
    members: Vec<MemberLine>,
    /// 标题（构造时按成员结果拼好缓存：trait 访问器返回借用）。
    title: String,
}

impl GlobalSummaryMessage {
    /// 由装配层把序列汇总素材映射进来。
    #[must_use]
    pub fn new(
        occurred_at: DateTime<Utc>,
        started: usize,
        skipped_not_due: usize,
        skipped_running: usize,
        members: Vec<MemberLine>,
    ) -> Self {
        let mut message = Self {
            occurred_at,
            started,
            skipped_not_due,
            skipped_running,
            members,
            title: String::new(),
        };
        message.title = message.compute_title();
        message
    }

    /// 消息标题：基础词「证书申请」后按实际出现的结果拼接状态词。
    ///
    /// acme.sh 的标题形如 `Renew Error Success Skipped`——只拼出现过的
    /// 结果；本轮无启动成员时不拼结果词。
    #[must_use]
    fn compute_title(&self) -> String {
        let mut words = Vec::new();
        if self.members.iter().any(MemberLine::is_failed) {
            words.push("失败");
        }
        if self.members.iter().any(MemberLine::is_succeeded) {
            words.push("成功");
        }
        if words.is_empty() {
            "全局调度汇总：证书申请".to_owned()
        } else {
            format!("全局调度汇总：证书申请 {}", words.join(" "))
        }
    }

    /// 失败组成员行：流水线名 + 失败语义 + 原因。
    fn failed_line(member: &MemberLine) -> String {
        let label = match member.classification.as_str() {
            "renew_failed" => "证书申请失败",
            _ => "启动失败",
        };
        match &member.reason {
            Some(reason) => format!("    {name}：{label}（{reason}）", name = member.name),
            None => format!("    {name}：{label}", name = member.name),
        }
    }

    /// 成功组成员行：流水线名；部署失败的成员附注记。
    fn succeeded_line(member: &MemberLine) -> String {
        if member.classification == "deploy_failed" {
            match &member.reason {
                Some(reason) => format!("    {name}：部署失败（{reason}）", name = member.name),
                None => format!("    {name}：部署失败", name = member.name),
            }
        } else {
            format!("    {}", member.name)
        }
    }
}

impl RenderableMessage for GlobalSummaryMessage {
    fn event(&self) -> &str {
        EVENT_GLOBAL_SCHEDULE_SUMMARY
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn pipeline(&self) -> &str {
        ""
    }

    fn trigger(&self) -> &str {
        "global"
    }

    fn occurred_at(&self) -> DateTime<Utc> {
        self.occurred_at
    }

    fn domains(&self) -> &[String] {
        &[]
    }

    fn render_text(&self) -> String {
        let mut lines = vec![
            format!("【AcmeCast】{}", self.title),
            format!("时间：{}", self.occurred_at.format("%Y-%m-%d %H:%M:%S UTC")),
        ];
        let mut failed: Vec<String> = self
            .members
            .iter()
            .filter(|member| member.is_failed())
            .map(Self::failed_line)
            .collect();
        let mut succeeded: Vec<String> = self
            .members
            .iter()
            .filter(|member| member.is_succeeded())
            .map(Self::succeeded_line)
            .collect();
        if !failed.is_empty() {
            failed.insert(0, "失败:".to_owned());
            lines.append(&mut failed);
            lines.push(String::new());
        }
        if !succeeded.is_empty() {
            succeeded.insert(0, "成功:".to_owned());
            lines.append(&mut succeeded);
            lines.push(String::new());
        }
        lines.push(format!(
            "预筛跳过 {} 条（未到续期窗口或无 cert.apply），运行中跳过 {} 条",
            self.skipped_not_due, self.skipped_running
        ));
        lines.join("\n").trim_end().to_owned()
    }

    fn payload_json(&self) -> serde_json::Value {
        json!({
            "event": EVENT_GLOBAL_SCHEDULE_SUMMARY,
            "title": self.title,
            "trigger": "global",
            "occurred_at": self.occurred_at.to_rfc3339(),
            "counts": {
                "started": self.started,
                "renewed": self.members.iter().filter(|m| m.is_succeeded()).count(),
                "renew_failed": self
                    .members
                    .iter()
                    .filter(|m| m.classification == "renew_failed")
                    .count(),
                "start_failed": self
                    .members
                    .iter()
                    .filter(|m| m.classification == "start_failed")
                    .count(),
                "skipped_not_due": self.skipped_not_due,
                "skipped_running": self.skipped_running,
            },
            "members": self
                .members
                .iter()
                .map(|member| {
                    let mut item = serde_json::Map::new();
                    item.insert("pipeline_id".to_owned(), json!(member.pipeline_id));
                    item.insert("name".to_owned(), json!(member.name));
                    item.insert("classification".to_owned(), json!(member.classification));
                    if let Some(reason) = &member.reason {
                        item.insert("reason".to_owned(), json!(reason));
                    }
                    serde_json::Value::Object(item)
                })
                .collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn members() -> Vec<MemberLine> {
        vec![
            MemberLine {
                pipeline_id: 1,
                name: "ok".to_owned(),
                classification: "renewed".to_owned(),
                reason: None,
            },
            MemberLine {
                pipeline_id: 2,
                name: "deploy-failed".to_owned(),
                classification: "deploy_failed".to_owned(),
                reason: Some("ssh 连接被拒".to_owned()),
            },
            MemberLine {
                pipeline_id: 3,
                name: "renew-failed".to_owned(),
                classification: "renew_failed".to_owned(),
                reason: Some("ACME 挑战失败".to_owned()),
            },
            MemberLine {
                pipeline_id: 4,
                name: "boot-failed".to_owned(),
                classification: "start_failed".to_owned(),
                reason: Some("启动被拒".to_owned()),
            },
        ]
    }

    #[test]
    fn title_concatenates_only_present_outcomes() {
        let message = GlobalSummaryMessage::new(Utc::now(), 4, 0, 0, members());
        assert_eq!(message.title(), "全局调度汇总：证书申请 失败 成功");
    }

    #[test]
    fn title_only_success_when_no_failures() {
        let message =
            GlobalSummaryMessage::new(Utc::now(), 2, 0, 0, members().into_iter().take(2).collect());
        assert_eq!(message.title(), "全局调度汇总：证书申请 成功");
    }

    #[test]
    fn text_groups_members_like_acme_sh() {
        let message = GlobalSummaryMessage::new(Utc::now(), 4, 2, 1, members());
        let text = message.render_text();
        assert!(
            text.contains("【AcmeCast】全局调度汇总：证书申请 失败 成功"),
            "{text}"
        );
        assert!(text.contains("失败:\n    renew-failed：证书申请失败（ACME 挑战失败）\n    boot-failed：启动失败（启动被拒）"), "{text}");
        assert!(
            text.contains("成功:\n    ok\n    deploy-failed：部署失败（ssh 连接被拒）"),
            "{text}"
        );
        assert!(
            text.contains("预筛跳过 2 条（未到续期窗口或无 cert.apply），运行中跳过 1 条"),
            "{text}"
        );
        // acme.sh 的分组间空行：成功组后跟空行再接摘要。
        assert!(text.contains("）\n\n预筛跳过"), "{text}");
    }

    #[test]
    fn empty_run_reports_no_members() {
        let message = GlobalSummaryMessage::new(Utc::now(), 0, 5, 0, Vec::new());
        assert_eq!(message.title(), "全局调度汇总：证书申请");
        let text = message.render_text();
        assert!(text.contains("预筛跳过 5 条"), "{text}");
        assert!(!text.contains("失败:"), "{text}");
        assert!(!text.contains("本轮无成员启动"), "{text}");
    }

    #[test]
    fn payload_carries_counts_and_member_details() {
        let message = GlobalSummaryMessage::new(Utc::now(), 4, 2, 1, members());
        let payload = message.payload_json();
        assert_eq!(payload["event"], EVENT_GLOBAL_SCHEDULE_SUMMARY);
        assert_eq!(payload["counts"]["started"], 4);
        assert_eq!(payload["counts"]["renewed"], 2);
        assert_eq!(payload["counts"]["renew_failed"], 1);
        assert_eq!(payload["counts"]["start_failed"], 1);
        assert_eq!(payload["counts"]["skipped_not_due"], 2);
        assert_eq!(payload["members"][0]["classification"], "renewed");
        assert_eq!(payload["members"][2]["reason"], "ACME 挑战失败");
    }

    #[test]
    fn feishu_body_wraps_render_text() {
        let message =
            GlobalSummaryMessage::new(Utc::now(), 1, 0, 0, members().into_iter().take(1).collect());
        let body = message.feishu_text_json();
        assert_eq!(body["msg_type"], "text");
        let text = body["content"]["text"].as_str().expect("应有正文");
        assert!(text.contains("全局调度汇总"), "{text}");
    }
}
