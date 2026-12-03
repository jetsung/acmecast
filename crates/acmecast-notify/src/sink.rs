//! 事件订阅端：运行结束时组装简讯并旁路投递。
//!
//! `WebhookEventSink` 只对运行结束事件感兴趣：`Succeeded` 投成功简讯，
//! `Failed` 投失败简讯。渠道来自流水线定义的 `notification_channels`
//! （通知类凭据 ID），运行时逐个解密取配置——不再有 `config.toml` 渠道，
//! 也不再逐步骤推送。组装与投递都在 spawn 出的任务里做：`publish` 本身
//! 必须立刻返回，这是 `EventSink` 的约定。

use std::collections::HashMap;
use std::sync::Arc;

use acmecast_access::{CredentialRegistry, CredentialStore};
use acmecast_core::CredentialCipher;
use acmecast_pipeline::{EventSink, PipelineEvent};
use acmecast_store::entity::{history, history_log};
use acmecast_store::repository::{CertRepository, Pipeline, PipelineRepository};
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};

use crate::channel::{ChannelConfig, ChannelRegistry, default_registry};
use crate::delivery::{DeliveryOptions, deliver, http_client};
use crate::message::{
    CertNotificationDetail, DeployTargetDetail, FailureDetail, NotificationMessage, SummaryDetail,
    SummaryStep, SummaryStepStatus,
};
use crate::notify_credential::channel_config_from_credential;

/// `cert.apply` 步骤的类型标识；成功简讯的域名列表从它的输入取。
pub const EVENT_CERT_APPLY: &str = "cert.apply";

/// 流水线运行成功事件。
pub const EVENT_PIPELINE_SUCCEEDED: &str = "pipeline.succeeded";

/// 流水线运行失败事件。
pub const EVENT_PIPELINE_FAILED: &str = "pipeline.failed";

/// 事件标识 → 消息标题。
///
/// 新增事件时扩这里；投递路径上遇到表外事件只可能是防御性场景。
#[must_use]
pub fn event_title(event: &str) -> Option<&'static str> {
    match event {
        EVENT_PIPELINE_SUCCEEDED => Some("流水线运行成功"),
        EVENT_PIPELINE_FAILED => Some("流水线运行失败"),
        _ => None,
    }
}

/// webhook 事件订阅端。
#[derive(Debug, Clone)]
pub struct WebhookEventSink {
    db: DatabaseConnection,
    registry: Arc<ChannelRegistry>,
    credentials: Arc<CredentialRegistry>,
    cipher: Option<Arc<CredentialCipher>>,
    options: DeliveryOptions,
    client: reqwest::Client,
    global_proxy_url: Option<String>,
}

impl WebhookEventSink {
    /// 用数据库连接、凭据注册表与加密器装配。
    ///
    /// `cipher` 缺失时渠道无法解密：投递路径记 WARN 并跳过，装配本身
    /// 不失败——未配置密钥的服务本来就没有可投递的渠道。
    #[must_use]
    pub fn new(
        db: DatabaseConnection,
        credentials: Arc<CredentialRegistry>,
        cipher: Option<Arc<CredentialCipher>>,
        options: DeliveryOptions,
        global_proxy_url: Option<impl Into<String>>,
    ) -> Self {
        Self::with_registry(
            db,
            Arc::new(default_registry()),
            credentials,
            cipher,
            options,
            global_proxy_url,
        )
    }

    /// 显式注入适配器注册表（测试用）。
    #[must_use]
    pub fn with_registry(
        db: DatabaseConnection,
        registry: Arc<ChannelRegistry>,
        credentials: Arc<CredentialRegistry>,
        cipher: Option<Arc<CredentialCipher>>,
        options: DeliveryOptions,
        global_proxy_url: Option<impl Into<String>>,
    ) -> Self {
        Self {
            db,
            registry,
            credentials,
            cipher,
            options,
            client: http_client(),
            global_proxy_url: global_proxy_url.map(Into::into),
        }
    }

    /// 把查库、组装与投递挪到旁路：引擎只等「事件已受理」。
    ///
    /// 单渠道内部带重试；渠道之间顺序发送，避免多渠道同时失败时的
    /// 退避任务并发膨胀。投递是尽力而为：失败只记 WARN，不影响运行结果。
    fn spawn_delivery(
        &self,
        pipeline_id: i64,
        run_id: i64,
        event: String,
        run_failed: bool,
        failure: Option<FailureDetail>,
    ) {
        let db = self.db.clone();
        let registry = Arc::clone(&self.registry);
        let credentials = Arc::clone(&self.credentials);
        let cipher = self.cipher.clone();
        let options = self.options.clone();
        let client = self.client.clone();
        let global_proxy_url = self.global_proxy_url.clone();
        tokio::spawn(async move {
            // 全局触发来源静默（global-schedule 汇总通知）：成员运行结束
            // 不发流水线级简讯——成败都只进序列汇总。历史行顺带查一次，
            // 组装消息时复用，不再重复读库。
            let row = history::Entity::find_by_id(run_id)
                .one(&db)
                .await
                .ok()
                .flatten();
            if row.as_ref().map(|row| row.trigger_source.as_str()) == Some("global") {
                tracing::debug!(
                    pipeline_id,
                    run_id,
                    "全局调度触发的运行不发流水线级简讯，结果进序列汇总"
                );
                return;
            }
            // 渠道列表来自流水线定义；流水线已被删除时无从投递。
            let pipeline = match PipelineRepository::new(&db).find(pipeline_id).await {
                Ok(Some(pipeline)) => pipeline,
                Ok(None) => {
                    tracing::debug!(pipeline_id, "流水线已不存在，跳过通知投递");
                    return;
                }
                Err(error) => {
                    tracing::warn!(pipeline_id, %error, "读取流水线定义失败，跳过通知投递");
                    return;
                }
            };
            if pipeline.notification_channels.is_empty() {
                return;
            }
            let run_outputs = load_run_outputs(&db, run_id).await;
            // 全局强制判定：仅证书实际更新（或运行失败）时投递，见 `should_notify`。
            if !should_notify(run_failed, &pipeline, &run_outputs) {
                tracing::debug!(pipeline_id, run_id, "证书未从上游更新且运行成功，跳过投递");
                return;
            }
            let Some(cipher) = cipher else {
                tracing::warn!(
                    pipeline_id,
                    "未配置凭据加密密钥，通知渠道无法解密，运行结束简讯不投递"
                );
                return;
            };
            let channels = resolve_channels(
                &db,
                &credentials,
                &cipher,
                &pipeline.notification_channels,
                global_proxy_url.as_deref(),
            )
            .await;
            if channels.is_empty() {
                return;
            }
            let message = assemble_message(
                &db,
                &credentials,
                &cipher,
                &pipeline,
                row,
                &event,
                failure,
                &run_outputs,
            )
            .await;
            for channel in &channels {
                let _ = deliver(&client, &registry, channel, &message, &options).await;
            }
        });
    }
}

#[async_trait::async_trait]
impl EventSink for WebhookEventSink {
    async fn publish(&self, event: PipelineEvent) {
        // 只关心运行结束；开始/步骤/日志事件不在推送词汇内。
        match event {
            PipelineEvent::Succeeded {
                pipeline_id,
                run_id,
                ..
            } => {
                self.spawn_delivery(
                    pipeline_id,
                    run_id,
                    EVENT_PIPELINE_SUCCEEDED.to_owned(),
                    false,
                    None,
                );
            }
            PipelineEvent::Failed {
                pipeline_id,
                run_id,
                step_order,
                type_id,
                reason,
            } => {
                let failure = FailureDetail {
                    // 事件里的序号从 0 起；对外展示统一从 1 起（与运行历史一致）。
                    step: step_order + 1,
                    step_type: type_id,
                    reason,
                };
                self.spawn_delivery(
                    pipeline_id,
                    run_id,
                    EVENT_PIPELINE_FAILED.to_owned(),
                    true,
                    Some(failure),
                );
            }
            _ => {}
        }
    }
}

/// 把 `notification_channels` 的凭据 ID 逐个解析为可投递的渠道配置。
///
/// 单个渠道失败（凭据被删、解密失败、字段非法）只记 WARN 并跳过，
/// 其余渠道继续投递——通知是尽力而为的旁路。
async fn resolve_channels(
    db: &DatabaseConnection,
    registry: &Arc<CredentialRegistry>,
    cipher: &Arc<CredentialCipher>,
    ids: &[i64],
    global_proxy_url: Option<&str>,
) -> Vec<ChannelConfig> {
    let store = CredentialStore::new(db, Arc::clone(registry), Arc::clone(cipher));
    let mut channels = Vec::with_capacity(ids.len());
    for id in ids {
        match store.resolve(*id).await {
            Ok(credential) => match channel_config_from_credential(&credential, global_proxy_url) {
                Ok(channel) => channels.push(channel),
                Err(error) => {
                    tracing::warn!(credential_id = *id, %error, "通知渠道字段无法转换为渠道配置，跳过");
                }
            },
            Err(error) => {
                tracing::warn!(credential_id = *id, %error, "通知渠道凭据解析失败，跳过");
            }
        }
    }
    channels
}

/// 投递一条全局序列汇总：按全局调度配置的通知渠道解析凭据后逐渠道投递。
///
/// 与流水线简讯同一套渠道解析与容错口径——单个渠道失败只记 WARN 并跳过，
/// 其余渠道继续；`channel_ids` 为空时直接返回（调用方语义：未配置渠道 =
/// 不投递）。
#[allow(clippy::too_many_arguments)]
pub async fn deliver_global_summary(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    registry: &Arc<ChannelRegistry>,
    credentials: &Arc<CredentialRegistry>,
    cipher: &Arc<CredentialCipher>,
    channel_ids: &[i64],
    message: &crate::global_summary::GlobalSummaryMessage,
    global_proxy_url: Option<&str>,
    options: &DeliveryOptions,
) {
    if channel_ids.is_empty() {
        tracing::debug!("全局调度未配置通知渠道，汇总不投递");
        return;
    }
    let channels = resolve_channels(db, credentials, cipher, channel_ids, global_proxy_url).await;
    if channels.is_empty() {
        tracing::warn!("全局调度汇总的所有渠道都无法解析，本轮汇总未投递");
        return;
    }
    for channel in &channels {
        let _ = deliver(client, registry, channel, message, options).await;
    }
}

/// 按步骤序号索引运行期间的结构化日志输出。
type RunOutputs = HashMap<i32, Vec<serde_json::Value>>;

/// 读取本次运行中所有带结构化 `output` 的步骤日志。
async fn load_run_outputs(db: &DatabaseConnection, run_id: i64) -> RunOutputs {
    let rows = match history_log::Entity::find()
        .filter(history_log::Column::HistoryId.eq(run_id))
        .filter(history_log::Column::Output.is_not_null())
        .order_by_asc(history_log::Column::Id)
        .all(db)
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::debug!(run_id, %error, "读取步骤结构化输出失败，忽略");
            return HashMap::new();
        }
    };
    let mut outputs: RunOutputs = HashMap::new();
    for row in rows {
        if let Some(output) = row.output {
            outputs.entry(row.step_index).or_default().push(output);
        }
    }
    outputs
}

/// 判定本次运行中启用的 `cert.apply` 是否因未到续期窗口跳过了申请。
///
/// 事实来源是步骤写入运行历史的结构化输出 `cert_apply.skipped_not_due`；
/// 多条取末次（步骤一次运行至多产出一条，防御性取最新）。
#[must_use]
pub fn cert_apply_skipped(pipeline: &Pipeline, outputs: &RunOutputs) -> bool {
    let Some(apply_step) = pipeline
        .steps
        .iter()
        .find(|step| step.enabled && step.type_id.trim() == EVENT_CERT_APPLY)
    else {
        return false;
    };
    outputs
        .get(&apply_step.order_index)
        .into_iter()
        .flatten()
        .filter_map(|out| out.get("cert_apply"))
        .filter_map(|v| v.get("skipped_not_due"))
        .filter_map(serde_json::Value::as_bool)
        .next_back()
        == Some(true)
}

/// 运行结束简讯的全局投递判定：仅证书实际更新（或运行失败）时投递。
///
/// - 运行失败（任一步骤失败）→ 通知——失败必须让人看见；
/// - 无启用的 `cert.apply` 步骤（纯部署流水线）→ 通知；
/// - `cert.apply` 因未到续期窗口跳过申请且运行成功 → 不通知；
/// - 其余（`cert.apply` 实际执行证书申请，成功或失败）→ 通知。
///
/// 判定不读任何流水线级配置：触发来源（全局调度 / cron / 到期扫描 / 手动）
/// 不影响结论。
#[must_use]
pub fn should_notify(run_failed: bool, pipeline: &Pipeline, outputs: &RunOutputs) -> bool {
    if run_failed {
        return true;
    }
    let has_apply = pipeline
        .steps
        .iter()
        .any(|step| step.enabled && step.type_id.trim() == EVENT_CERT_APPLY);
    if !has_apply {
        return true;
    }
    !cert_apply_skipped(pipeline, outputs)
}

/// 从库中取消息素材并组装。
///
/// 素材尽力而为：运行历史读取失败时降级为占位文案，绝不因组装失败
/// 放弃投递——「发生了什么」比「描述得多完整」更重要。历史行由调用方
/// 传入（投递判定已读过一次），缺省时降级为占位。
#[allow(clippy::too_many_arguments)]
async fn assemble_message(
    db: &DatabaseConnection,
    registry: &Arc<CredentialRegistry>,
    cipher: &Arc<CredentialCipher>,
    pipeline: &Pipeline,
    row: Option<history::Model>,
    event: &str,
    failure: Option<FailureDetail>,
    run_outputs: &RunOutputs,
) -> NotificationMessage {
    let trigger = row
        .as_ref()
        .map(|row| row.trigger_source.clone())
        .unwrap_or_else(|| "unknown".to_owned());
    // 终态落库与事件投递是并行的两条旁路：`finished_at` 已写就取它，
    // 否则用组装时刻近似（与历史展示的毫秒级差异可忽略）。
    let duration_secs = row
        .as_ref()
        .map(|row| {
            let end = row.finished_at.unwrap_or_else(Utc::now);
            (end - row.started_at).num_seconds().max(0) as u64
        })
        .unwrap_or(0);

    // 失败步序号对外从 1 起，与流水线的 `order_index`（0 起）换算。
    let failed_order = failure.as_ref().map(|detail| detail.step - 1);
    let apply_skipped = cert_apply_skipped(pipeline, run_outputs);
    let steps_summary = summarize_steps(pipeline, failed_order, apply_skipped);
    let summary = SummaryDetail {
        duration_secs,
        steps: steps_summary.clone(),
    };

    let store = CredentialStore::new(db, Arc::clone(registry), Arc::clone(cipher));
    let domains = cert_apply_domains(pipeline);
    let cert_detail = build_cert_detail(
        db,
        &store,
        pipeline,
        &domains,
        run_outputs,
        failure.as_ref(),
    )
    .await;
    let deploy_targets = build_deploy_targets(&store, pipeline, &steps_summary, run_outputs).await;

    NotificationMessage {
        event: event.to_owned(),
        title: event_title(event).unwrap_or("通知").to_owned(),
        pipeline: pipeline.name.clone(),
        trigger,
        occurred_at: Utc::now(),
        domains,
        failure,
        summary: Some(summary),
        cert_detail,
        deploy_targets,
        cert_apply_skipped: apply_skipped,
    }
}

/// 按「失败即中止」不变量推导各步骤状态。
///
/// 停用 → 跳过（无论运行是否中止）；启用且恰为失败步 → 失败；
/// 排在失败步之后 → 未执行；`cert.apply` 因未到续期窗口跳过申请 → 跳过
/// 并注明原因；其余 → 成功（成功运行则全部启用步骤成功）。
fn summarize_steps(
    pipeline: &Pipeline,
    failed_order: Option<i32>,
    apply_skipped: bool,
) -> Vec<SummaryStep> {
    pipeline
        .steps
        .iter()
        .map(|step| {
            let apply_not_due = apply_skipped && step.type_id.trim() == EVENT_CERT_APPLY;
            SummaryStep {
                type_id: step.type_id.clone(),
                status: if !step.enabled {
                    SummaryStepStatus::Skipped
                } else if Some(step.order_index) == failed_order {
                    SummaryStepStatus::Failed
                } else if failed_order.is_some_and(|failed| step.order_index > failed) {
                    SummaryStepStatus::NotRun
                } else if apply_not_due {
                    SummaryStepStatus::Skipped
                } else {
                    SummaryStepStatus::Succeeded
                },
                reason: apply_not_due.then(|| "未到续期窗口，证书未从上游更新".to_owned()),
            }
        })
        .collect()
}

/// 本次申请的域名：取流水线定义里 `cert.apply` 步骤的输入。
fn cert_apply_domains(pipeline: &Pipeline) -> Vec<String> {
    pipeline
        .steps
        .iter()
        .find(|step| step.type_id == EVENT_CERT_APPLY)
        .and_then(|step| {
            let root = if step.input.get("target").is_some() {
                &step.input
            } else {
                step.input.get("config").unwrap_or(&step.input)
            };
            root.get("domains")
        })
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_default()
}

/// 组装 `cert.apply` 的证书生命周期与 ACME 平台详情。
async fn build_cert_detail(
    db: &DatabaseConnection,
    store: &CredentialStore<'_>,
    pipeline: &Pipeline,
    domains: &[String],
    outputs: &RunOutputs,
    failure: Option<&FailureDetail>,
) -> Option<CertNotificationDetail> {
    let apply_step = pipeline
        .steps
        .iter()
        .find(|step| step.enabled && step.type_id.trim() == EVENT_CERT_APPLY)?;
    let root = apply_step.input.get("config").unwrap_or(&apply_step.input);

    let account_id = root
        .get("account_credential_id")
        .and_then(serde_json::Value::as_i64);
    let (acme_provider, account_name) = match account_id {
        Some(id) => match store.resolve(id).await {
            Ok(cred) => {
                let ca = json_str(&cred.fields, "ca");
                let dir_url = json_str(&cred.fields, "directory_url");
                (
                    acme_provider_label(ca.as_deref(), dir_url.as_deref()),
                    non_empty_string(&cred.name),
                )
            }
            Err(_) => (None, None),
        },
        None => (None, None),
    };

    let cert_output = outputs
        .get(&apply_step.order_index)
        .into_iter()
        .flatten()
        .filter_map(|out| out.get("cert_apply"))
        .next_back();

    let mut not_before = cert_output
        .and_then(|v| v.get("not_before"))
        .and_then(serde_json::Value::as_str)
        .and_then(parse_rfc3339);
    let mut not_after = cert_output
        .and_then(|v| v.get("not_after"))
        .and_then(serde_json::Value::as_str)
        .and_then(parse_rfc3339);
    let renew_before_days = cert_output
        .and_then(|v| v.get("renew_before_days"))
        .and_then(serde_json::Value::as_i64)
        .map(|d| d as i32)
        .or_else(|| {
            root.get("renew_before_days")
                .and_then(serde_json::Value::as_i64)
                .map(|d| d as i32)
        })
        .or(Some(30));

    // 若 cert.apply 本身未在本次产生时间（且本次并非 cert.apply 失败），尝试从证书库兜底。
    let apply_failed = failure.is_some_and(|f| f.step_type == EVENT_CERT_APPLY);
    if (not_before.is_none() || not_after.is_none())
        && !apply_failed
        && !domains.is_empty()
        && let Ok(Some(cert)) = CertRepository::new(db).find_by_domains(domains).await
        && cert.revoked_at.is_none()
    {
        not_before = not_before.or(Some(cert.not_before));
        not_after = not_after.or(Some(cert.not_after));
    }

    let now = Utc::now();
    let valid_days = match (not_before, not_after) {
        (Some(start), Some(end)) => Some((end - start).num_days().max(0)),
        _ => None,
    };
    let remaining_days = not_after.map(|end| (end - now).num_days());
    let next_renewal_at = match (not_after, renew_before_days) {
        (Some(end), Some(days)) if days > 0 => Some(end - Duration::days(i64::from(days))),
        _ => None,
    };

    if acme_provider.is_none()
        && account_name.is_none()
        && not_before.is_none()
        && not_after.is_none()
    {
        return None;
    }

    Some(CertNotificationDetail {
        acme_provider,
        account_name,
        not_before,
        not_after,
        valid_days,
        remaining_days,
        renew_before_days,
        next_renewal_at,
    })
}

/// 组装流水线中全部启用的 `cert.deploy` 步骤部署详情。
async fn build_deploy_targets(
    store: &CredentialStore<'_>,
    pipeline: &Pipeline,
    steps_summary: &[SummaryStep],
    outputs: &RunOutputs,
) -> Vec<DeployTargetDetail> {
    let mut result = Vec::new();
    for (idx, step) in pipeline.steps.iter().enumerate() {
        if !step.enabled || step.type_id.trim() != "cert.deploy" {
            continue;
        }
        let status = steps_summary
            .get(idx)
            .map(|s| s.status)
            .unwrap_or(SummaryStepStatus::NotRun);
        let root = if step.input.get("target").is_some() {
            &step.input
        } else {
            step.input.get("config").unwrap_or(&step.input)
        };
        let target = json_str(root, "target").unwrap_or_else(|| "unknown".to_owned());
        let cfg = root.get("config").unwrap_or(root);
        let credential_id = cfg.get("credential_id").and_then(serde_json::Value::as_i64);
        let resolved_cred = match credential_id {
            Some(id) => store.resolve(id).await.ok(),
            None => None,
        };
        let credential_name = resolved_cred
            .as_ref()
            .and_then(|c| non_empty_string(&c.name));
        let step_outputs = outputs.get(&step.order_index);

        let mut detail = DeployTargetDetail {
            step: step.order_index + 1,
            target: target.clone(),
            status,
            credential_id,
            credential_name,
            endpoint: None,
            bastion: None,
            cert_ids: extract_string_array_from_outputs(
                step_outputs.map(Vec::as_slice),
                "cert_ids",
            ),
        };

        match target.as_str() {
            "ssh" => {
                let host = json_str(cfg, "host")
                    .or_else(|| json_str(cfg, "hostname"))
                    .or_else(|| {
                        resolved_cred
                            .as_ref()
                            .and_then(|c| json_str(&c.fields, "host"))
                    });
                let port = json_u64(cfg, "port").or_else(|| {
                    resolved_cred
                        .as_ref()
                        .and_then(|c| json_u64(&c.fields, "port"))
                });
                detail.endpoint = host.map(|h| format_host_port(&h, port.unwrap_or(22)));

                if let Some(bastion_id) = cfg
                    .get("bastion_credential_id")
                    .and_then(serde_json::Value::as_i64)
                {
                    detail.bastion = Some(format_bastion_info(store, bastion_id).await);
                }
            }
            "tencent-ssl" => {
                if let Some(region) = json_str(cfg, "region").or_else(|| json_str(cfg, "Region")) {
                    detail.endpoint = Some(region);
                }
            }
            "s3" => {
                let cred_fields = resolved_cred.as_ref().map(|c| &c.fields);
                let bucket = json_str(cfg, "bucket")
                    .or_else(|| json_str(cfg, "Bucket"))
                    .or_else(|| cred_fields.and_then(|f| json_str(f, "bucket")));
                let region = json_str(cfg, "region")
                    .or_else(|| json_str(cfg, "Region"))
                    .or_else(|| cred_fields.and_then(|f| json_str(f, "region")));
                let endpoint = json_str(cfg, "endpoint")
                    .or_else(|| json_str(cfg, "Endpoint"))
                    .or_else(|| cred_fields.and_then(|f| json_str(f, "endpoint")))
                    .and_then(|u| sanitize_url(&u));
                let prefix = json_str(cfg, "prefix")
                    .or_else(|| cred_fields.and_then(|f| json_str(f, "prefix")));
                let mut parts = Vec::new();
                if let Some(b) = bucket {
                    parts.push(format!("bucket={b}"));
                }
                if let Some(r) = region {
                    parts.push(format!("region={r}"));
                }
                if let Some(ep) = endpoint {
                    parts.push(format!("endpoint={ep}"));
                }
                if let Some(p) = prefix {
                    parts.push(format!("prefix={p}"));
                }
                if !parts.is_empty() {
                    detail.endpoint = Some(parts.join(", "));
                }
            }
            "webdav" => {
                let cred_fields = resolved_cred.as_ref().map(|c| &c.fields);
                let url = json_str(cfg, "url")
                    .or_else(|| json_str(cfg, "endpoint"))
                    .or_else(|| cred_fields.and_then(|f| json_str(f, "url")))
                    .or_else(|| cred_fields.and_then(|f| json_str(f, "endpoint")))
                    .and_then(|u| sanitize_url(&u));
                let base_path = json_str(cfg, "base_path")
                    .or_else(|| cred_fields.and_then(|f| json_str(f, "base_path")));
                detail.endpoint = match (url, base_path) {
                    (Some(u), Some(p)) => Some(format!("{u}（base_path={p}）")),
                    (Some(u), None) => Some(u),
                    (None, Some(p)) => Some(format!("base_path={p}")),
                    (None, None) => None,
                };
            }
            _ => {}
        }

        result.push(detail);
    }
    result
}

async fn format_bastion_info(store: &CredentialStore<'_>, bastion_id: i64) -> String {
    match store.resolve(bastion_id).await {
        Ok(cred) => {
            let host = json_str(&cred.fields, "host");
            let port = json_u64(&cred.fields, "port").unwrap_or(22);
            let name = non_empty_string(&cred.name);
            match (name, host) {
                (Some(n), Some(h)) => {
                    format!("{n}（id={bastion_id}, {}）", format_host_port(&h, port))
                }
                (Some(n), None) => format!("{n}（id={bastion_id}）"),
                (None, Some(h)) => format!("id={bastion_id}（{}）", format_host_port(&h, port)),
                (None, None) => format!("id={bastion_id}"),
            }
        }
        Err(_) => format!("id={bastion_id}"),
    }
}

fn format_host_port(host: &str, port: u64) -> String {
    format!("{host}:{port}")
}

fn extract_string_array_from_outputs(
    outputs: Option<&[serde_json::Value]>,
    key: &str,
) -> Vec<String> {
    outputs
        .into_iter()
        .flatten()
        .filter_map(|out| out.get(key))
        .filter_map(serde_json::Value::as_array)
        .next_back()
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn acme_provider_label(ca: Option<&str>, directory_url: Option<&str>) -> Option<String> {
    let ca_trimmed = ca.map(str::trim).filter(|s| !s.is_empty());
    match ca_trimmed.map(str::to_ascii_lowercase).as_deref() {
        Some("letsencrypt" | "le") => Some("Let's Encrypt".to_owned()),
        Some("letsencrypt-staging" | "le-staging") => Some("Let's Encrypt (Staging)".to_owned()),
        Some("zerossl") => Some("ZeroSSL".to_owned()),
        Some("google" | "gts") => Some("Google Trust Services".to_owned()),
        Some("google-test" | "google_test" | "gts-test") => {
            Some("Google Trust Services (Test)".to_owned())
        }
        Some("freessl" | "free-ssl") => Some("FreeSSL".to_owned()),
        Some("custom") => {
            let safe_url = directory_url.and_then(sanitize_url);
            Some(match safe_url {
                Some(u) => format!("自定义 ACME（{u}）"),
                None => "自定义 ACME".to_owned(),
            })
        }
        Some(other) => Some(other.to_owned()),
        None => directory_url
            .and_then(sanitize_url)
            .map(|u| format!("ACME（{u}）")),
    }
}

/// 剥离 URL 中的 userinfo（用户名/密码），防止凭据泄漏到通知。
fn sanitize_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        return Some(parsed.to_string());
    }
    Some(trimmed.to_owned())
}

fn parse_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn json_str(val: &serde_json::Value, key: &str) -> Option<String> {
    val.get(key)
        .and_then(serde_json::Value::as_str)
        .and_then(non_empty_string)
}

fn json_u64(val: &serde_json::Value, key: &str) -> Option<u64> {
    val.get(key).and_then(serde_json::Value::as_u64)
}

fn non_empty_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acmecast_store::repository::PipelineStep;

    fn pipeline_with_steps(enabled: &[bool]) -> Pipeline {
        Pipeline {
            id: 1,
            name: "示例".to_owned(),
            description: None,
            enabled: true,
            notification_channels: Vec::new(),
            steps: enabled
                .iter()
                .enumerate()
                .map(|(order, enabled)| PipelineStep {
                    id: order as i64 + 1,
                    order_index: order as i32,
                    type_id: format!("step.{order}"),
                    input: serde_json::json!({}),
                    enabled: *enabled,
                })
                .collect(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn event_title_covers_run_end_events_only() {
        assert_eq!(
            event_title(EVENT_PIPELINE_SUCCEEDED),
            Some("流水线运行成功")
        );
        assert_eq!(event_title(EVENT_PIPELINE_FAILED), Some("流水线运行失败"));
        assert_eq!(event_title(EVENT_CERT_APPLY), None);
        assert_eq!(event_title("cert.deploy"), None);
    }

    #[test]
    fn summarize_steps_marks_disabled_as_skipped() {
        let pipeline = pipeline_with_steps(&[true, false, true]);
        let steps = summarize_steps(&pipeline, None, false);
        assert_eq!(steps[0].status, SummaryStepStatus::Succeeded);
        assert_eq!(steps[1].status, SummaryStepStatus::Skipped);
        assert_eq!(steps[2].status, SummaryStepStatus::Succeeded);
    }

    #[test]
    fn summarize_steps_marks_failed_and_not_run_after_failure() {
        let pipeline = pipeline_with_steps(&[true, true, true, false]);
        // 第 2 步（order_index = 1）失败：之前成功、它失败、之后未执行、
        // 停用步骤仍标跳过。
        let steps = summarize_steps(&pipeline, Some(1), false);
        assert_eq!(steps[0].status, SummaryStepStatus::Succeeded);
        assert_eq!(steps[1].status, SummaryStepStatus::Failed);
        assert_eq!(steps[2].status, SummaryStepStatus::NotRun);
        assert_eq!(steps[3].status, SummaryStepStatus::Skipped);
    }
}
