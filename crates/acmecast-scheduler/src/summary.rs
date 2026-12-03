//! 全局序列汇总素材与投递回调。
//!
//! 序列（[`crate::engine`] 的 `run_global_sequence`）处理完全部成员后，把
//! 「证书是否申请成功」的结论收集成 [`GlobalSequenceSummary`]——纯数据，
//! 不含任何渲染与投递细节——经 [`GlobalSummarySink`] 回调交给外部。
//!
//! 依赖方向保持与 [`PipelineLauncher`](crate::launcher::PipelineLauncher)
//! 相同的注入切分：调度器只产出素材，渠道解析、消息渲染与投递由服务端
//! 装配层实现（`acmecast-notify` + 凭据体系都在那边）。

use chrono::{DateTime, Utc};
use serde::Serialize;

/// 单个成员的证书申请结果分类（`global-schedule` spec「序列结束投递一条汇总通知」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberClassification {
    /// 运行成功：`cert.apply` 实际申请成功。
    Renewed,
    /// 运行失败且失败步骤为 `cert.apply`：证书申请失败。
    RenewFailed,
    /// 运行失败但失败步骤非 `cert.apply`：证书申请成功、部署失败。
    DeployFailed,
    /// 成员启动失败，未进入运行。
    StartFailed,
}

impl MemberClassification {
    /// 机器友好标识（JSON 负载与日志用）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Renewed => "renewed",
            Self::RenewFailed => "renew_failed",
            Self::DeployFailed => "deploy_failed",
            Self::StartFailed => "start_failed",
        }
    }
}

/// 单个成员的结果明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemberOutcome {
    /// 成员流水线主键。
    pub pipeline_id: i64,
    /// 成员流水线名称。
    pub name: String,
    /// 结果分类。
    pub classification: MemberClassification,
    /// 原因摘要（申请失败 / 部署失败 / 启动失败时携带；成功为 `None`）。
    pub reason: Option<String>,
}

/// 一轮全局串行序列的汇总素材。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GlobalSequenceSummary {
    /// 序列结束时刻。
    pub occurred_at: DateTime<Utc>,
    /// 实际启动的成员数。
    pub started: usize,
    /// 预筛跳过数（证书未到续期窗口或无 `cert.apply`）——不出成员明细。
    pub skipped_not_due: usize,
    /// 运行中跳过数。
    pub skipped_running: usize,
    /// 各成员结果明细（仅实际启动的成员，按序列处理顺序）。
    pub members: Vec<MemberOutcome>,
}

impl GlobalSequenceSummary {
    /// 证书申请成功的成员数（含部署失败——申请本身已成功）。
    #[must_use]
    pub fn renewed_count(&self) -> usize {
        self.members
            .iter()
            .filter(|m| {
                matches!(
                    m.classification,
                    MemberClassification::Renewed | MemberClassification::DeployFailed
                )
            })
            .count()
    }

    /// 证书申请失败的成员数。
    #[must_use]
    pub fn renew_failed_count(&self) -> usize {
        self.members
            .iter()
            .filter(|m| m.classification == MemberClassification::RenewFailed)
            .count()
    }

    /// 启动失败的成员数（未进入运行，不计入申请成败）。
    #[must_use]
    pub fn start_failed_count(&self) -> usize {
        self.members
            .iter()
            .filter(|m| m.classification == MemberClassification::StartFailed)
            .count()
    }
}

/// 汇总投递回调。
///
/// 服务端装配层实现：读全局调度配置的通知渠道、把素材渲染成消息并投递。
/// 实现须尽力而为——投递失败只记日志，绝不能影响调度引擎状态与下一轮
/// 触发；序列任务以 `Option` 持有本 trait，未注入时只打日志不投递。
#[async_trait::async_trait]
pub trait GlobalSummarySink: Send + Sync + std::fmt::Debug {
    /// 投递一条序列汇总。实现方自行决定渠道为空时的跳过语义。
    async fn deliver_summary(&self, summary: GlobalSequenceSummary);
}

/// 从运行历史的失败摘要里解析出失败步骤类型与原因。
///
/// 摘要由 `run.rs::failure_summary` 落库，格式固定为 `第 {n} 步（{type_id}）：{reason}`；
/// 解析失败时回退为 `未知原因`——宁可保守报失败，也不把失败误判成成功。
#[must_use]
pub fn parse_failure_summary(message: &str) -> Option<(String, String)> {
    let start = message.find('（')?;
    let end = message[start..].find('）')? + start;
    let type_id = message[start + '（'.len_utf8()..end].trim().to_owned();
    if type_id.is_empty() {
        return None;
    }
    let reason = message[end + '）'.len_utf8()..]
        .trim_start_matches(['：', ':'])
        .trim()
        .to_owned();
    let reason = if reason.is_empty() {
        "未知原因".to_owned()
    } else {
        reason
    };
    Some((type_id, reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_failure_summary_extracts_type_and_reason() {
        let parsed = parse_failure_summary("第 2 步（cert.deploy）：ssh 连接被拒");
        assert_eq!(
            parsed,
            Some(("cert.deploy".to_owned(), "ssh 连接被拒".to_owned()))
        );
    }

    #[test]
    fn parse_failure_summary_handles_empty_reason() {
        let parsed = parse_failure_summary("第 1 步（cert.apply）：");
        assert_eq!(
            parsed,
            Some(("cert.apply".to_owned(), "未知原因".to_owned()))
        );
    }

    #[test]
    fn parse_failure_summary_rejects_malformed_text() {
        assert_eq!(parse_failure_summary("未知错误"), None);
        assert_eq!(parse_failure_summary("第 1 步：缺类型"), None);
    }
}
