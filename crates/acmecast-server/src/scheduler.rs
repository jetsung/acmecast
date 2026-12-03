//! 调度器的启动装配：装载全部调度并常驻运行，随停机信号退出。
//!
//! [`PipelineRunLauncher`] 把触发请求接到流水线执行器上：创建运行历史
//! （状态 running）、驱动流水线跑完、把结果写回历史——调度触发的运行
//! 与手动触发走同一条历史链路。连接被泄漏成 `'static`：启动器是进程级
//! 单例，连接本就活到进程结束，仓储因此可以安全借用同一份句柄。

use acmecast_pipeline::StepRegistry;
use acmecast_scheduler::{
    Error, LaunchRequest, PipelineLauncher, Result, SchedulerConfig, SchedulerEngine,
};
use acmecast_store::repository::{GlobalScheduleRepository, PipelineRepository};
use async_trait::async_trait;
use sea_orm::DatabaseConnection;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// 真正执行流水线的启动器。
pub struct PipelineRunLauncher {
    steps: Arc<StepRegistry>,
    db: &'static DatabaseConnection,
    credentials: acmecast_access::CredentialStore<'static>,
    /// webhook 通知订阅端；与 HTTP 层共用同一实例。
    notifier: Option<Arc<acmecast_notify::WebhookEventSink>>,
    /// Redis / Valkey 缓存连接管理器。
    redis: Option<Arc<redis::aio::ConnectionManager>>,
    /// 流水线运行历史 SSE 广播器。
    broadcaster: Option<Arc<crate::history_stream::SseBroadcaster>>,
    /// 运行控制注册表；与 HTTP 层共用同一实例，供终止运行接口取消调度触发的运行。
    run_control: Option<Arc<crate::run_control::RunControl>>,
}

impl std::fmt::Debug for PipelineRunLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineRunLauncher")
            .field("steps", &self.steps)
            .finish_non_exhaustive()
    }
}

impl PipelineRunLauncher {
    /// 用步骤注册表与数据库连接装配。
    /// 用步骤注册表、数据库连接、凭据注册表与加密器装配。
    ///
    /// 加密器与注册表都显式传入而不是读环境变量：与 HTTP 层共用同一实例，
    /// 凭据的加解密才有同一把密钥、类型识别才与 HTTP 层一致；`None` 时
    /// 用现场生成的占位密钥兜底（凭据解析会失败并留下明确错误），
    /// 不让启动器把整个服务拖垮。
    #[must_use]
    pub fn new(
        steps: Arc<StepRegistry>,
        db: &DatabaseConnection,
        credential_registry: Arc<acmecast_access::CredentialRegistry>,
        cipher: Option<&Arc<acmecast_core::CredentialCipher>>,
        notifier: Option<Arc<acmecast_notify::WebhookEventSink>>,
        redis: Option<Arc<redis::aio::ConnectionManager>>,
    ) -> Self {
        let leaked: &'static DatabaseConnection = Box::leak(Box::new(db.clone()));
        let cipher = cipher.cloned().or_else(|| {
            tracing::error!("未配置凭据加密密钥，调度触发的流水线无法取用凭据");
            acmecast_core::CredentialCipher::from_base64(
                &acmecast_core::CredentialCipher::generate_key_base64(),
            )
            .ok()
            .map(Arc::new)
        });
        let credentials = acmecast_access::CredentialStore::new(
            leaked,
            credential_registry,
            cipher.expect("占位密钥必可用"),
        );
        Self {
            steps,
            db: leaked,
            credentials,
            notifier,
            redis,
            broadcaster: None,
            run_control: None,
        }
    }

    /// 设置运行控制注册表（与 HTTP 层共用同一实例）。
    #[must_use]
    pub fn with_run_control(mut self, run_control: Arc<crate::run_control::RunControl>) -> Self {
        self.run_control = Some(run_control);
        self
    }

    /// 设置 SSE 广播器。
    #[must_use]
    pub fn with_broadcaster(
        mut self,
        broadcaster: Arc<crate::history_stream::SseBroadcaster>,
    ) -> Self {
        self.broadcaster = Some(broadcaster);
        self
    }
}

#[async_trait]
impl PipelineLauncher for PipelineRunLauncher {
    async fn launch(&self, request: LaunchRequest) -> Result<()> {
        let pipeline = PipelineRepository::new(self.db)
            .find(request.pipeline_id)
            .await
            .map_err(Error::Store)?
            .ok_or_else(|| {
                Error::InvalidConfig(format!("流水线 {} 不存在", request.pipeline_id))
            })?;
        if !pipeline.enabled {
            // warn 而非 info：这是「调度已到点但没跑成」的可观测事件，
            // 排障时第一个要看到的就是它。
            tracing::warn!(
                pipeline_id = request.pipeline_id,
                "流水线已停用，跳过本次触发"
            );
            return Ok(());
        }

        // 创建运行历史、执行、写回终态都与手动触发共用同一条链路（见 crate::run）：
        // 终态**原地更新**进同一条历史，另插一行会让原 running 记录永远停在
        // running，所有「查运行中」的判定都会把流水线当成还在跑。
        let cache = crate::history_cache::HistoryCache::new(self.redis.clone());
        let definition = crate::run::definition_of(&pipeline);
        let history_id = crate::run::start_run(
            self.db,
            &pipeline,
            request.source,
            Some(&cache),
            self.broadcaster.as_deref(),
        )
        .await
        .map_err(Error::Pipeline)?;
        let events: Option<&dyn acmecast_pipeline::EventSink> =
            self.notifier.as_deref().map(|sink| sink as _);
        let outcome = crate::run::execute_run(
            self.db,
            &self.steps,
            &self.credentials,
            &definition,
            history_id,
            request.source,
            events,
            Some(&cache),
            self.broadcaster.as_deref(),
            self.run_control.as_deref(),
        )
        .await?;

        // 运行失败要让调用方（调度器）知道：cron 触发靠 Err 保留触发点重试，
        // 续期触发靠它落「启动失败」的审计记录。吞掉失败 = 静默丢续期。
        if let Some(failure) = crate::run::failure_message(&outcome) {
            return Err(Error::InvalidConfig(format!(
                "流水线 {} 运行失败：{failure}",
                request.pipeline_id
            )));
        }

        tracing::info!(
            pipeline_id = request.pipeline_id,
            history_id,
            success = outcome.is_success(),
            "流水线运行结束"
        );
        Ok(())
    }
}

/// 全局序列汇总投递回调：读全局调度配置的通知渠道，渲染一条汇总并投递。
///
/// 汇总投递与流水线简讯共用渠道解析与 `deliver` 基础设施；渠道未配置或
/// 凭据密钥缺失时静默跳过（WARN 留痕）——汇总与流水线简讯一样是尽力而
/// 为的旁路，任何失败都不影响调度引擎状态。
#[derive(Debug)]
pub struct GlobalSummaryNotifier {
    /// 数据库连接（读全局调度渠道配置）。
    pub db: DatabaseConnection,
    /// 渠道适配器注册表。
    pub registry: Arc<acmecast_notify::ChannelRegistry>,
    /// 凭据类型注册表（渠道凭据解密与校验）。
    pub credentials: Arc<acmecast_access::CredentialRegistry>,
    /// 凭据加密器；缺失时渠道无法解密、汇总不投递。
    pub cipher: Option<Arc<acmecast_core::CredentialCipher>>,
    /// 全局代理 URL（渠道 `proxy_mode=inherit` 时使用）。
    pub global_proxy_url: Option<String>,
}

#[async_trait::async_trait]
impl acmecast_scheduler::GlobalSummarySink for GlobalSummaryNotifier {
    async fn deliver_summary(&self, summary: acmecast_scheduler::GlobalSequenceSummary) {
        // 与引擎的静默口径一致：无成员启动 = 本轮无证书申请，不推送。
        if summary.members.is_empty() {
            tracing::debug!("序列汇总无成员启动，跳过投递");
            return;
        }
        // 读库失败与渠道未配置同一口径：静默跳过，不影响调度引擎状态。
        let Ok(config) = GlobalScheduleRepository::new(&self.db)
            .get_or_default()
            .await
        else {
            tracing::warn!("读取全局调度配置失败，序列汇总不投递");
            return;
        };
        let channels = config.notification_channels;
        if channels.is_empty() {
            tracing::debug!("全局调度未配置通知渠道，序列汇总不投递");
            return;
        }
        let Some(cipher) = self.cipher.clone() else {
            tracing::warn!("未配置凭据加密密钥，全局序列汇总不投递");
            return;
        };
        let message = acmecast_notify::GlobalSummaryMessage::new(
            summary.occurred_at,
            summary.started,
            summary.skipped_not_due,
            summary.skipped_running,
            summary
                .members
                .into_iter()
                .map(|member| acmecast_notify::MemberLine {
                    pipeline_id: member.pipeline_id,
                    name: member.name,
                    classification: member.classification.as_str().to_owned(),
                    reason: member.reason,
                })
                .collect(),
        );
        // HTTP 客户端每轮汇总现场构建：一轮一次，不值得跨轮缓存类型依赖。
        acmecast_notify::deliver_global_summary(
            &self.db,
            &acmecast_notify::http_client(),
            &self.registry,
            &self.credentials,
            &cipher,
            &channels,
            &message,
            self.global_proxy_url.as_deref(),
            &acmecast_notify::DeliveryOptions::default(),
        )
        .await;
        tracing::info!(started = summary.started, "全局序列汇总已投递");
    }
}

/// 装载全部调度并在后台常驻运行。
///
/// 装载失败（数据库不可用等）只记日志不 panic——服务仍可提供 HTTP
/// 接口供排障，调度在下次重启时重试装载。
#[must_use]
// 参数均为调用方（app 装配）既有上下文，收敛为结构体反而增加一层拆包，故显式豁免。
#[allow(clippy::too_many_arguments)]
pub fn spawn_scheduler(
    db: DatabaseConnection,
    steps: Arc<StepRegistry>,
    credential_registry: Arc<acmecast_access::CredentialRegistry>,
    cipher: Option<&std::sync::Arc<acmecast_core::CredentialCipher>>,
    notifier: Option<Arc<acmecast_notify::WebhookEventSink>>,
    redis: Option<Arc<redis::aio::ConnectionManager>>,
    run_control: Arc<crate::run_control::RunControl>,
    shutdown: watch::Receiver<bool>,
    tz: chrono_tz::Tz,
    global_proxy_url: Option<String>,
) -> JoinHandle<()> {
    let cipher = cipher.cloned();
    tokio::spawn(async move {
        let launcher = Arc::new(
            PipelineRunLauncher::new(
                Arc::clone(&steps),
                &db,
                std::sync::Arc::clone(&credential_registry),
                cipher.as_ref(),
                notifier,
                redis,
            )
            .with_run_control(run_control),
        );
        // 序列汇总回调：渠道解析需要凭据体系与加密器，与流水线投递同一套。
        let summary_sink = Arc::new(GlobalSummaryNotifier {
            db: db.clone(),
            registry: Arc::new(acmecast_notify::default_registry()),
            credentials: credential_registry,
            cipher,
            global_proxy_url,
        });
        let engine = SchedulerEngine::new(
            &db,
            launcher,
            SchedulerConfig {
                tz,
                ..Default::default()
            },
        )
        .with_summary_sink(Some(summary_sink));

        if let Err(error) = engine.load(chrono::Utc::now()).await {
            tracing::error!(%error, "调度装载失败，本进程内调度不可用");
            return;
        }
        tracing::info!("调度装载完成，开始常驻运行");

        if let Err(error) = engine.serve(shutdown).await {
            tracing::error!(%error, "调度循环异常退出");
        }
    })
}
