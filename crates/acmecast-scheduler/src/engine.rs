//! 调度引擎：定时触发（cron）与到期扫描触发（续期）的执行中枢。
//!
//! 对应 `specs/scheduled-renewal/spec.md`。引擎只回答三个问题：
//!
//! 1. **何时触发**——cron 调度按 `next_trigger_at` 到点判定；续期按扫描
//!    周期检查证书仓库、用阈值圈出续期窗口。
//! 2. **是否该触发**——运行中的流水线不重复触发；同一去重窗口内不重复
//!    续期触发（9.4）。
//! 3. **怎么触发**——把 [`LaunchRequest`] 交给注入的 [`PipelineLauncher`]，
//!    并把触发记录落库（9.7）。启动失败不推进触发时间，下一轮再试。
//!
//! 所有判定方法都显式接收 `now` 而不是内部取当前时间：时钟是测试的
//! 最大不确定性来源，把它交到调用方手里，行为才可复现。

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};
use tokio::sync::watch;

use acmecast_store::entity::CertModel;
use acmecast_store::entity::history;
use acmecast_store::entity::pipeline::TriggerSource;
use acmecast_store::repository::{
    CertRepository, GlobalScheduleRepository, PipelineRepository, ScheduleRepository,
    TriggerLogInput, TriggerLogRepository, next_cron_trigger,
};

use crate::config::SchedulerConfig;
use crate::error::Result;
use crate::launcher::{LaunchRequest, PipelineLauncher};
use crate::summary::{
    GlobalSequenceSummary, GlobalSummarySink, MemberClassification, MemberOutcome,
    parse_failure_summary,
};

/// 调度引擎。
#[derive(Debug)]
pub struct SchedulerEngine<'a> {
    db: &'a DatabaseConnection,
    /// Arc 而非引用：全局序列需要 `tokio::spawn` 一个独立任务（长序列不能
    /// 阻塞调度循环的其他触发），spawn 要求 `'static`——引用借不出来。
    launcher: Arc<dyn PipelineLauncher>,
    config: SchedulerConfig,
    /// 上次到期扫描的时间；`None` 表示启动后还没扫过。
    last_scan_at: Mutex<Option<DateTime<Utc>>>,
    /// 全局序列防重叠标志（`global-schedule` spec）：`true` 表示上一轮
    /// 串行序列仍在运行。Arc 以便随序列任务 move 出去后复位。
    global_running: Arc<Mutex<bool>>,
    /// 序列汇总投递回调；`None` 时序列结束只打日志不投递。
    /// Arc 以便随序列任务 move 进 `tokio::spawn`。
    summary_sink: Option<Arc<dyn GlobalSummarySink>>,
}

impl<'a> SchedulerEngine<'a> {
    /// 组装引擎。
    ///
    /// `launcher` 收 `Arc`：全局序列任务要把启动器带进 `tokio::spawn`，
    /// 引用借不出 `'static` 边界。
    #[must_use]
    pub fn new(
        db: &'a DatabaseConnection,
        launcher: Arc<dyn PipelineLauncher>,
        config: SchedulerConfig,
    ) -> Self {
        Self {
            db,
            launcher,
            config,
            last_scan_at: Mutex::new(None),
            global_running: Arc::new(Mutex::new(false)),
            summary_sink: None,
        }
    }

    /// 注入序列汇总投递回调（构建器风格，不改变既有构造调用点）。
    #[must_use]
    pub fn with_summary_sink(mut self, sink: Option<Arc<dyn GlobalSummarySink>>) -> Self {
        self.summary_sink = sink;
        self
    }

    /// 重启装载（9.5/9.6）。
    ///
    /// 服务启动时调用：把库里全部启用的 cron 调度重新算出 `next_trigger_at`。
    /// 对「触发点已过」的调度按补跑策略处理——`catch_up = true` 时补跑
    /// **最近一次**错过的触发点（且仅此一次，随后的触发点作废）；
    /// `false`（默认）时直接跳过错过的点，等待下一次正常触发。
    ///
    /// 装载不校验 cron——保存时已校验过；解析失败的调度记 error 并跳过，
    /// 不让一条坏配置拖垮整个装载。
    pub async fn load(&self, now: DateTime<Utc>) -> Result<()> {
        let schedules = ScheduleRepository::new(self.db).list_all().await?;

        for schedule in schedules {
            if !schedule.enabled {
                continue;
            }
            let Some(cron) = schedule.cron.as_deref() else {
                // 没有 cron 的调度只参与续期扫描，无需装载触发点。
                continue;
            };

            // 已有未来的触发点（例如刚保存完还没停机）就原样保留。
            if schedule.next_trigger_at.is_some_and(|next| next > now) {
                continue;
            }

            let next = acmecast_store::repository::next_cron_trigger(cron, now, self.config.tz);
            if schedule.catch_up {
                // 追赶最近一次：把「错过的最后一个点」补上——实际执行一次。
                // 运行中检查拦下时不记 last（没有真触发），只推进触发点。
                match self
                    .trigger_pipeline(
                        schedule.pipeline_id,
                        TriggerSource::Cron,
                        Some("停机补跑".to_owned()),
                        now,
                    )
                    .await
                {
                    Ok(true) => {
                        // 补跑是一次真实的定时触发，审计里要能看到它。
                        self.record_trigger(
                            schedule.pipeline_id,
                            TriggerSource::Cron,
                            Some("停机补跑".to_owned()),
                            now,
                        )
                        .await?;
                        ScheduleRepository::new(self.db)
                            .mark_triggered(schedule.pipeline_id, Some(Some(now)), next)
                            .await?;
                    }
                    Ok(false) => {
                        ScheduleRepository::new(self.db)
                            .mark_triggered(schedule.pipeline_id, Some(None), next)
                            .await?;
                    }
                    Err(err) => {
                        // 推进失败一并落在这里：下一轮 tick 会看到同样的过期点再试。
                        tracing::error!(
                            pipeline_id = schedule.pipeline_id,
                            error = %err,
                            "补跑流水线失败，保留原触发点"
                        );
                        continue;
                    }
                }
            } else if next.is_some() {
                // 跳过包场：错过的点作废，直接排到未来。
                ScheduleRepository::new(self.db)
                    .mark_triggered(schedule.pipeline_id, Some(None), next)
                    .await?;
            }
        }

        // 全局调度装载（global-schedule spec）：与流水线级同一套骨架——
        // 触发点已在未来则保留；catch_up 补跑最近一次错过的触发点（启动
        // 一次序列，受防重叠约束），否则跳过错过的点直接排到未来。
        let global = GlobalScheduleRepository::new(self.db)
            .get_or_default()
            .await?;
        if global.enabled && global.cron.is_some() {
            let cron = global.cron.as_deref().expect("enabled 时必有 cron");
            if global.next_trigger_at.is_none_or(|next| next <= now) {
                let next = next_cron_trigger(cron, now, self.config.tz);
                if global.catch_up {
                    match self.start_global_sequence(now) {
                        Ok(true) => {
                            GlobalScheduleRepository::new(self.db)
                                .mark_triggered(Some(Some(now)), next)
                                .await?;
                        }
                        Ok(false) => {
                            // 防重叠拦下：没有真触发，只推进触发点。
                            GlobalScheduleRepository::new(self.db)
                                .mark_triggered(Some(None), next)
                                .await?;
                        }
                        Err(err) => {
                            tracing::error!(
                                error = %err,
                                "全局调度补跑序列启动失败，保留原触发点"
                            );
                        }
                    }
                } else if next.is_some() {
                    GlobalScheduleRepository::new(self.db)
                        .mark_triggered(Some(None), next)
                        .await?;
                }
            }
        }

        Ok(())
    }

    /// 一轮完整的检查（cron 触发 + 按周期节流的到期扫描）。
    ///
    /// 服务运行期间由 [`SchedulerEngine::serve`] 周期调用；测试可以直接
    /// 传入确定的 `now` 逐轮驱动。
    pub async fn tick(&self, now: DateTime<Utc>) -> Result<()> {
        self.run_cron_due(now).await?;
        self.run_global_due(now).await?;

        let scan_due = {
            let last = self.locked_last_scan();
            match *last {
                Some(previous) => now - previous >= self.config.scan_interval,
                None => true,
            }
        };
        if scan_due {
            self.scan_expiring(now).await?;
            *self.locked_last_scan() = Some(now);
        }

        Ok(())
    }

    /// cron 触发（9.1）：所有到达触发点的调度各触发一次。
    ///
    /// 触发成功后推进触发时间——这一步同时就是 cron 的去重机制：
    /// `next_trigger_at` 被推到未来，同一触发点不会被消费两次。
    async fn run_cron_due(&self, now: DateTime<Utc>) -> Result<()> {
        let schedules = ScheduleRepository::new(self.db).list_all().await?;

        for schedule in schedules {
            if !schedule.enabled {
                continue;
            }
            let Some(cron) = schedule.cron.as_deref() else {
                continue;
            };
            // 未装载触发点（None）或尚未到期都不触发。
            if !schedule.next_trigger_at.is_some_and(|next| next <= now) {
                continue;
            }

            match self
                .trigger_pipeline(schedule.pipeline_id, TriggerSource::Cron, None, now)
                .await
            {
                Ok(true) => {
                    // 定时触发也是一次真实触发，落审计记录（9.7）。
                    self.record_trigger(schedule.pipeline_id, TriggerSource::Cron, None, now)
                        .await?;
                    let next =
                        acmecast_store::repository::next_cron_trigger(cron, now, self.config.tz);
                    if next.is_none() {
                        tracing::warn!(
                            pipeline_id = schedule.pipeline_id,
                            cron = %cron,
                            "触发点已消费，但该 cron 表达式推算不出下一次触发时刻，调度将停摆"
                        );
                    }
                    ScheduleRepository::new(self.db)
                        .mark_triggered(schedule.pipeline_id, Some(Some(now)), next)
                        .await?;
                }
                Ok(false) => {
                    // 被运行中检查拦下：本次触发点已消费，推进以避免每轮重复尝试。
                    ScheduleRepository::new(self.db)
                        .mark_triggered(
                            schedule.pipeline_id,
                            Some(None),
                            acmecast_store::repository::next_cron_trigger(
                                cron,
                                now,
                                self.config.tz,
                            ),
                        )
                        .await?;
                }
                Err(err) => {
                    // 启动失败：不推进触发点，下一轮 tick 到点再试。
                    tracing::error!(
                        pipeline_id = schedule.pipeline_id,
                        error = %err,
                        "定时触发流水线失败，保留原触发点待重试"
                    );
                }
            }
        }

        Ok(())
    }

    /// 全局调度到点处理（global-schedule spec）。
    ///
    /// 到点即推进触发点（成员失败不整序列重跑，见 design D3），序列在独立
    /// 任务中执行；防重叠标志置位期间只推进不启动，不堆积补跑。
    async fn run_global_due(&self, now: DateTime<Utc>) -> Result<()> {
        let global = GlobalScheduleRepository::new(self.db)
            .get_or_default()
            .await?;
        if !global.enabled {
            return Ok(());
        }
        let Some(cron) = global.cron.as_deref() else {
            return Ok(());
        };
        if !global.next_trigger_at.is_some_and(|next| next <= now) {
            return Ok(());
        }

        let next = next_cron_trigger(cron, now, self.config.tz);
        if next.is_none() {
            tracing::warn!(
                cron = %cron,
                "全局调度触发点已消费，但该 cron 表达式推算不出下一次触发时刻，调度将停摆"
            );
        }
        GlobalScheduleRepository::new(self.db)
            .mark_triggered(Some(Some(now)), next)
            .await?;

        match self.start_global_sequence(now) {
            Ok(true) => {
                tracing::info!("全局串行序列已启动");
            }
            Ok(false) => {
                // 防重叠：上一轮序列仍在运行，本轮只推进触发点（已在上方推进）。
                tracing::debug!("上一轮全局序列仍在运行，跳过本次到点启动");
            }
            Err(err) => {
                tracing::error!(error = %err, "全局串行序列启动失败");
            }
        }

        Ok(())
    }

    /// 尝试启动全局串行序列。
    ///
    /// 返回是否真正启动；防重叠标志置位时返回 `false`（上一轮仍在运行）。
    /// 启动 = spawn 独立任务（长序列不能阻塞调度循环的其他触发），任务结束
    /// 时自行复位防重叠标志。
    fn start_global_sequence(&self, now: DateTime<Utc>) -> Result<bool> {
        if *self.locked_global_running() {
            return Ok(false);
        }
        *self.locked_global_running() = true;

        let db = self.db.clone();
        let launcher = Arc::clone(&self.launcher);
        let global_running = Arc::clone(&self.global_running);
        let summary_sink = self.summary_sink.clone();
        tokio::spawn(async move {
            let outcome = run_global_sequence(&db, launcher.as_ref(), now, summary_sink).await;
            if let Err(err) = outcome {
                tracing::error!(error = %err, "全局串行序列执行异常");
            }
            *global_running
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = false;
            tracing::info!("全局串行序列结束");
        });
        Ok(true)
    }

    /// 到期扫描触发（9.3）：把剩余有效期不足阈值的证书找出来，
    /// 触发负责续期它们的流水线。
    ///
    /// 扫描与节流解耦：节流在 [`SchedulerEngine::tick`] 里做，这里每次
    /// 都完整扫一遍——测试与手动触发都不必等扫描周期。
    pub async fn scan_expiring(&self, now: DateTime<Utc>) -> Result<()> {
        let due = CertRepository::new(self.db)
            .list_due(now + self.config.renewal_threshold)
            .await?;
        if due.is_empty() {
            return Ok(());
        }

        let schedules = ScheduleRepository::new(self.db).list_all().await?;
        for cert in due {
            self.renewal_for_cert(&cert, &schedules, now).await?;
        }

        Ok(())
    }

    /// 为一张进入续期窗口的证书找到目标流水线并触发。
    ///
    /// 「证书关联的流水线」按域名交集匹配：证书覆盖的任一域名出现在某条
    /// 调度的 `renewal_domains` 里即命中，取匹配的第一条——同一张证书
    /// 一次扫描只产生一次触发（9.4）。
    async fn renewal_for_cert(
        &self,
        cert: &CertModel,
        schedules: &[acmecast_store::repository::ScheduleConfig],
        now: DateTime<Utc>,
    ) -> Result<()> {
        let domains = cert.domain_set();

        let matched = schedules.iter().find(|schedule| {
            schedule.enabled
                && schedule
                    .renewal_domains
                    .as_ref()
                    .is_some_and(|renewal| domains.iter().any(|domain| renewal.contains(domain)))
        });
        let Some(schedule) = matched else {
            tracing::warn!(
                domains = %cert.domains,
                "证书已进入续期窗口，但没有调度声明负责它的域名"
            );
            return Ok(());
        };

        if schedule
            .renewal_threshold_days
            .is_some_and(|days| days <= 0)
        {
            tracing::debug!(
                pipeline_id = schedule.pipeline_id,
                "该调度的阈值 ≤0，跳过到期窗口判定"
            );
        } else if cert.not_after > now + self.config.renewal_threshold {
            tracing::debug!(
                domains = %cert.domains,
                threshold_days = self.config.renewal_threshold.num_days(),
                "证书尚未进入全局续期窗口"
            );
            return Ok(());
        }

        let detail = format!(
            "证书 {} 距到期不足 {} 天",
            cert.domains,
            self.config.renewal_threshold.num_days()
        );

        match self
            .trigger_pipeline(
                schedule.pipeline_id,
                TriggerSource::Renewal,
                Some(detail.clone()),
                now,
            )
            .await
        {
            // 真正发出了启动请求：落触发记录。launch 失败也落——「试过但
            // 失败」是审计需要知道的事，且失败若是永久性的（比如流水线
            // 配置坏了），靠记录驱动去重窗口节流，才不会每轮扫描都重试
            // 成触发风暴。
            Ok(true) => {
                self.record_trigger(
                    schedule.pipeline_id,
                    TriggerSource::Renewal,
                    Some(detail),
                    now,
                )
                .await?;
            }
            Err(err) => {
                tracing::error!(pipeline_id = schedule.pipeline_id, error = %err, "续期触发流水线失败");
                self.record_trigger(
                    schedule.pipeline_id,
                    TriggerSource::Renewal,
                    Some(format!("{detail}；启动失败：{err}")),
                    now,
                )
                .await?;
            }
            // 被去重或运行中拦下：这不是一次触发，不落记录——否则每次
            // 抑制都会刷新去重窗口的基准点，证书长期在窗口内时审计里
            // 全是「从未发生过的触发」。
            Ok(false) => {}
        }

        // 启动失败不向上抛：一张证书的续期问题不该中断整个扫描，
        // 重试由去重窗口天然节流。
        Ok(())
    }

    /// 落一条触发记录（9.7）。
    ///
    /// 记录的语义是「对这条流水线发出了一次启动」：只在实际 launch 后调用，
    /// 被去重或运行中检查拦下的尝试不算。
    async fn record_trigger(
        &self,
        pipeline_id: i64,
        source: TriggerSource,
        detail: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        TriggerLogRepository::new(self.db)
            .record(TriggerLogInput {
                pipeline_id,
                source,
                detail,
                triggered_at: now,
            })
            .await?;
        Ok(())
    }

    /// 触发一条流水线：先过两道去重（9.4），再把启动交给 launcher。
    ///
    /// 返回是否**真正发出**了启动请求；被去重拦下返回 `false`。
    /// launcher 自身失败以 `Err` 上抛，由调用方决定重试策略。
    async fn trigger_pipeline(
        &self,
        pipeline_id: i64,
        source: TriggerSource,
        detail: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        // 运行中的流水线不再触发：并发运行同一流水线没有任何好处，
        // 反而会让证书请求、文件写入互相踩踏。
        if acmecast_pipeline::HistoryRepository::new(self.db)
            .has_running(pipeline_id)
            .await?
        {
            tracing::debug!(pipeline_id, "流水线仍在运行中，跳过本次触发");
            return Ok(false);
        }

        // 续期触发的窗口去重。cron 触发不查窗口——它的去重靠
        // next_trigger_at 推进，重复到点即意味着时间真的到了。
        if source == TriggerSource::Renewal {
            let last = TriggerLogRepository::new(self.db)
                .last_triggered_at(pipeline_id, TriggerSource::Renewal)
                .await?;
            if last.is_some_and(|previous| now - previous <= self.config.dedup_window) {
                tracing::debug!(pipeline_id, "距离上次续期触发不足去重窗口，跳过本次触发");
                return Ok(false);
            }
        }

        self.launcher
            .launch(LaunchRequest {
                pipeline_id,
                source,
                detail,
            })
            .await?;

        Ok(true)
    }

    /// 持续运行：按配置周期调用 [`SchedulerEngine::tick`]，直到收到停机信号。
    ///
    /// 单轮检查的失败只记日志不终止循环——调度是常驻服务，一次抖动
    /// 不该让它退出。
    ///
    /// # 参数
    ///
    /// `shutdown` 由服务端持有发送端；`send(true)` 即停机。
    pub async fn serve(&self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let interval = self.config.tick_interval.to_std().map_err(|_| {
            crate::error::Error::InvalidConfig(format!(
                "tick_interval 必须为正，实际为 {:?}",
                self.config.tick_interval
            ))
        })?;

        let mut ticker = tokio::time::interval(interval);
        // 错过的 tick 直接跳过而不是连发补齐：调度按绝对时间判定到点，
        // 补齐的空转 tick 没有意义。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(err) = self.tick(Utc::now()).await {
                        tracing::error!(error = %err, "调度 tick 失败");
                    }
                }
                _ = shutdown.changed() => {
                    // 发送端被丢弃或发出停机信号都终止循环。
                    return Ok(());
                }
            }
        }
    }

    /// 取锁。中毒只说明别的线程在持锁时 panic 过——内层数据仍然可用。
    fn locked_last_scan(&self) -> std::sync::MutexGuard<'_, Option<DateTime<Utc>>> {
        self.last_scan_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 取全局防重叠锁。中毒语义与 [`Self::locked_last_scan`] 相同。
    fn locked_global_running(&self) -> std::sync::MutexGuard<'_, bool> {
        self.global_running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 全局成员的预筛结论（specs/global-schedule「全局序列按续期窗口预筛成员」）。
#[derive(Debug)]
enum RenewalDemand {
    /// 无启用的 `cert.apply` 步骤：不申请证书，不属于全局调度的管辖范围。
    NoApplyStep,
    /// 全部 `cert.apply` 步骤都不在续期窗口（附首条依据，供调试日志）。
    NotDue(String),
    /// 存在续期需求：任一步骤在窗口内 / 库中无匹配证书 / 阈值为 0 或缺失。
    Due,
}

/// 判定单个 `cert.apply` 步骤是否存在续期需求。
///
/// 判定口径与执行期的到期跳过逻辑一致（`crates/acmecast-server/src/steps/apply.rs`
/// 的 `execute`）——预筛说「不用跑」而执行期却申请、或反向，都会让用户困惑：
///
/// - `renew_before_days` 为 0 或缺失 → 执行期跳过窗口判定直接申请，视为有需求；
/// - `domains` 缺失或为空 → 执行期不做窗口判定直接申请，视为有需求；
/// - 库中无匹配的未吊销记录（`matched_not_after` 为 `None`）→ 首次申请，有需求；
/// - `not_after > now + threshold`（时间点比较，与执行期一致）→ 不在窗口，无需求；
///   否则在窗口内，有需求。
fn step_needs_renewal(
    domains: Option<&[String]>,
    renew_before_days: Option<i64>,
    matched_not_after: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    match renew_before_days {
        None | Some(0) => true,
        Some(days) => match matched_not_after {
            None => true,
            Some(not_after) => {
                if domains.is_none_or(|list| list.is_empty()) {
                    true
                } else {
                    not_after <= now + chrono::Duration::days(days)
                }
            }
        },
    }
}

/// 预筛一条全局序列成员：按其全部启用的 `cert.apply` 步骤判定续期需求。
///
/// 步骤 `input` 兼容顶层与 `config` 包裹两种 JSON 形态（与
/// `PipelineRepository::list` 提取 `domains` 的先例一致）；证书匹配与
/// 执行期同一查询（`find_by_domains` 最新记录，自行过滤已吊销）。
async fn member_renewal_demand(
    db: &DatabaseConnection,
    pipeline_id: i64,
    now: DateTime<Utc>,
) -> Result<RenewalDemand> {
    let steps = PipelineRepository::new(db).steps_of(pipeline_id).await?;

    let mut saw_apply = false;
    let mut not_due_reason: Option<String> = None;
    for step in &steps {
        if !step.enabled || step.type_id.trim() != "cert.apply" {
            continue;
        }
        saw_apply = true;
        let root = step.input.get("config").unwrap_or(&step.input);
        let domains: Option<Vec<String>> = root
            .get("domains")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(str::to_owned)
                    .collect()
            });
        let renew_before_days = root
            .get("renew_before_days")
            .and_then(|value| value.as_i64());

        let matched = match domains.as_deref() {
            Some(domains) if !domains.is_empty() => CertRepository::new(db)
                .find_by_domains(domains)
                .await?
                .filter(|cert| cert.revoked_at.is_none())
                .map(|cert| cert.not_after),
            _ => None,
        };

        if step_needs_renewal(domains.as_deref(), renew_before_days, matched, now) {
            return Ok(RenewalDemand::Due);
        }
        // 首条「不在窗口」的依据留作跳过日志，方便排查成员为何未被触发。
        let days = renew_before_days.unwrap_or_default();
        not_due_reason.get_or_insert_with(|| match matched {
            Some(not_after) => format!(
                "cert.apply 不在续期窗口（剩余 {} 天，阈值 {days} 天）",
                (not_after - now).num_days()
            ),
            None => "cert.apply 不在续期窗口".to_owned(),
        });
    }

    if !saw_apply {
        return Ok(RenewalDemand::NoApplyStep);
    }
    Ok(RenewalDemand::NotDue(
        not_due_reason.unwrap_or_else(|| "cert.apply 不在续期窗口".to_owned()),
    ))
}

/// 全局串行序列（global-schedule spec）。
///
/// 按流水线 ID 升序遍历全部**启用**的流水线，逐条**预筛续期需求**后只启动
/// 存在续期需求的成员（specs/global-schedule「全局序列按续期窗口预筛成员」）：
/// 无 `cert.apply` 或证书未到期的成员静默跳过——不启动、不落触发审计、
/// 无运行历史、不发通知。运行中的成员跳过（不等待、不阻塞后续成员），
/// 每条真正启动后落一条来源为 `global` 的审计记录，**逐条等待终态**——
/// `PipelineLauncher::launch` 的实现同步等到运行结束，for 循环因此天然串行。
/// 成员失败（启动报错或运行失败）只记日志与审计，不中断序列。
///
/// 触发点已由调用方在启动序列前推进：本函数的失败不会导致整轮重跑。
///
/// 序列处理完全部成员后构造 [`GlobalSequenceSummary`] 经 `summary_sink`
/// 回调投递（`global-schedule` spec「序列结束投递一条汇总通知」）：启动 0
/// 条也投（让配置了渠道的管理员确认本轮无事）；sink 未注入时只打日志。
async fn run_global_sequence(
    db: &DatabaseConnection,
    launcher: &dyn PipelineLauncher,
    now: DateTime<Utc>,
    summary_sink: Option<Arc<dyn GlobalSummarySink>>,
) -> Result<()> {
    // 启动时的流水线清单即本轮快照：运行中新增/停用不影响当前序列。
    let mut pipelines = PipelineRepository::new(db).list().await?;
    pipelines.sort_by_key(|pipeline| pipeline.id);

    // 预筛汇总：跳过只出现在引擎日志里（debug 级），不进任何存储——
    // 「未到期不产生日志与通知」正是本序列收窄成员的目的。
    let mut started = 0usize;
    let mut skipped_not_due = 0usize;
    let mut skipped_running = 0usize;
    let mut members: Vec<MemberOutcome> = Vec::new();

    for pipeline in pipelines {
        if !pipeline.enabled {
            continue;
        }
        // 预筛先行：无续期需求的成员连运行中检查都不必查。
        match member_renewal_demand(db, pipeline.id, now).await {
            Ok(RenewalDemand::Due) => {}
            Ok(RenewalDemand::NoApplyStep) => {
                skipped_not_due += 1;
                tracing::debug!(
                    pipeline_id = pipeline.id,
                    "全局序列跳过：无 cert.apply 步骤，不申请证书"
                );
                continue;
            }
            Ok(RenewalDemand::NotDue(reason)) => {
                skipped_not_due += 1;
                tracing::debug!(
                    pipeline_id = pipeline.id,
                    reason = %reason,
                    "全局序列跳过：证书未到期，无续期需求"
                );
                continue;
            }
            Err(err) => {
                // 预筛是读库操作，失败无法判定需求：按无需求跳过并 warn，
                // 与「成员失败不中断序列」同一容错口径——宁可少跑也不盲跑。
                skipped_not_due += 1;
                tracing::warn!(
                    pipeline_id = pipeline.id,
                    error = %err,
                    "全局序列预筛失败，按无续期需求跳过"
                );
                continue;
            }
        }
        // 与 cron 触发同一道运行中检查：并发运行同一流水线没有任何好处，
        // 序列也不等待手工触发的运行结束——跳过并继续。
        if acmecast_pipeline::HistoryRepository::new(db)
            .has_running(pipeline.id)
            .await?
        {
            skipped_running += 1;
            tracing::debug!(pipeline_id = pipeline.id, "流水线仍在运行中，全局序列跳过");
            continue;
        }
        let detail = format!("全局调度串行序列：流水线 {}", pipeline.name);
        match launcher
            .launch(LaunchRequest {
                pipeline_id: pipeline.id,
                source: TriggerSource::Global,
                detail: Some(detail.clone()),
            })
            .await
        {
            Ok(()) => {
                started += 1;
                TriggerLogRepository::new(db)
                    .record(TriggerLogInput {
                        pipeline_id: pipeline.id,
                        source: TriggerSource::Global,
                        detail: Some(detail),
                        triggered_at: now,
                    })
                    .await?;
                // launch 已等到终态：按本次运行记录分类证书申请结果。
                members.push(
                    classify_member_or_start_failure(
                        db,
                        pipeline.id,
                        &pipeline.name,
                        "未找到运行记录".to_owned(),
                    )
                    .await,
                );
            }
            Err(err) => {
                // 「试过但失败」是审计需要知道的事（与续期触发的口径一致）；
                // 失败不中断序列。失败成员同样发出了启动请求，计入 started。
                started += 1;
                tracing::error!(
                    pipeline_id = pipeline.id,
                    error = %err,
                    "全局序列成员失败，继续后续成员"
                );
                TriggerLogRepository::new(db)
                    .record(TriggerLogInput {
                        pipeline_id: pipeline.id,
                        source: TriggerSource::Global,
                        detail: Some(format!("{detail}；失败：{err}")),
                        triggered_at: now,
                    })
                    .await?;
                // launch 的 Err 含两种情形：运行失败（历史终态已落库）与真
                // 启动失败（无记录）——按记录分类，查不到才按启动失败。
                members.push(
                    classify_member_or_start_failure(
                        db,
                        pipeline.id,
                        &pipeline.name,
                        err.to_string(),
                    )
                    .await,
                );
            }
        }
    }

    tracing::info!(
        started,
        skipped_not_due,
        skipped_running,
        "全局串行序列结束：启动 {started} 条，预筛跳过 {skipped_not_due} 条，运行中跳过 {skipped_running} 条"
    );

    // 本轮无成员启动（全部预筛跳过/运行中跳过）：证书没有申请需求，
    // 汇总消息只会产生「每天一条的无事通知」噪音——不投递，仅留引擎日志。
    // 有成员启动（无论成败）才值得向管理员推送一条结果简报。
    if members.is_empty() {
        tracing::info!(
            skipped_not_due,
            skipped_running,
            "全局序列无成员启动，不投递汇总通知"
        );
        return Ok(());
    }

    let summary = GlobalSequenceSummary {
        occurred_at: now,
        started,
        skipped_not_due,
        skipped_running,
        members,
    };
    if let Some(sink) = summary_sink {
        sink.deliver_summary(summary).await;
    } else {
        tracing::debug!("未注入全局汇总回调，序列结束不投递汇总");
    }
    Ok(())
}

/// 按成员本次（`trigger_source = global` 最新一条）运行记录分类证书申请结果。
///
/// 成功 → 申请成功；失败按 `error_message`（固定格式 `第 X 步（{type_id}）：原因`）
/// 解析失败步骤类型：`cert.apply` → 申请失败，其余 → 申请成功（部署失败）；
/// 解析失败保守回退为申请失败。返回 `None` 表示没有终态记录——`launch`
/// 运行失败也返回 `Err`（`PipelineRunLauncher` 把运行失败包成错误上抛），
/// 因此 `launch` 的 `Ok`/`Err` **不能**直接当分类依据，两侧都先查记录：
/// 有记录按记录分类，没有才视为真正的启动失败。
async fn classify_member(
    db: &DatabaseConnection,
    pipeline_id: i64,
    name: &str,
) -> Option<MemberOutcome> {
    let record = history::Entity::find()
        .filter(history::Column::PipelineId.eq(pipeline_id))
        .filter(history::Column::TriggerSource.eq(TriggerSource::Global.as_str()))
        .order_by_desc(history::Column::Id)
        .one(db)
        .await;
    match record {
        Ok(Some(record)) if record.status == "success" => Some(MemberOutcome {
            pipeline_id,
            name: name.to_owned(),
            classification: MemberClassification::Renewed,
            reason: None,
        }),
        Ok(Some(record)) => {
            let failure = record
                .error_message
                .as_deref()
                .and_then(parse_failure_summary);
            let outcome = match failure {
                Some((type_id, reason)) if type_id.trim() == "cert.apply" => MemberOutcome {
                    pipeline_id,
                    name: name.to_owned(),
                    classification: MemberClassification::RenewFailed,
                    reason: Some(reason),
                },
                Some((_, reason)) => MemberOutcome {
                    pipeline_id,
                    name: name.to_owned(),
                    classification: MemberClassification::DeployFailed,
                    reason: Some(reason),
                },
                None => MemberOutcome {
                    pipeline_id,
                    name: name.to_owned(),
                    classification: MemberClassification::RenewFailed,
                    reason: Some("未知原因".to_owned()),
                },
            };
            Some(outcome)
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(pipeline_id, %error, "读取成员运行记录失败，汇总按启动失败归类");
            None
        }
    }
}

/// 分类一个成员：优先按运行记录；无记录时回退为启动失败（附原因）。
async fn classify_member_or_start_failure(
    db: &DatabaseConnection,
    pipeline_id: i64,
    name: &str,
    start_failure: String,
) -> MemberOutcome {
    match classify_member(db, pipeline_id, name).await {
        Some(outcome) => outcome,
        None => MemberOutcome {
            pipeline_id,
            name: name.to_owned(),
            classification: MemberClassification::StartFailed,
            reason: Some(start_failure),
        },
    }
}

#[cfg(test)]
mod prefilter_tests {
    use super::step_needs_renewal;
    use chrono::{Duration, Utc};

    fn now() -> chrono::DateTime<Utc> {
        Utc::now()
    }

    fn domains(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn zero_threshold_demands_renewal_regardless_of_expiry() {
        let base = now();
        // 剩余 80 天、阈值 0：执行期直接申请，预筛同判有需求。
        assert!(step_needs_renewal(
            Some(&domains(&["example.com"])),
            Some(0),
            Some(base + Duration::days(80)),
            base
        ));
    }

    #[test]
    fn missing_threshold_behaves_like_execution_path() {
        let base = now();
        // renew_before_days 缺失：执行期不做窗口判定直接申请。
        assert!(step_needs_renewal(
            Some(&domains(&["example.com"])),
            None,
            Some(base + Duration::days(73)),
            base
        ));
    }

    #[test]
    fn no_matching_cert_means_first_time_issuance() {
        let base = now();
        assert!(step_needs_renewal(
            Some(&domains(&["example.com"])),
            Some(30),
            None,
            base
        ));
    }

    #[test]
    fn missing_domains_behaves_like_execution_path() {
        let base = now();
        // 无域名可查：执行期直接申请（并以配置错误失败），预筛同判有需求。
        assert!(step_needs_renewal(
            None,
            Some(30),
            Some(base + Duration::days(73)),
            base
        ));
        assert!(step_needs_renewal(
            Some(&[]),
            Some(30),
            Some(base + Duration::days(73)),
            base
        ));
    }

    #[test]
    fn far_from_expiry_is_not_due() {
        let base = now();
        // 剩余 73 天 > 阈值 30 天：不在窗口，无需求。
        assert!(!step_needs_renewal(
            Some(&domains(&["example.com"])),
            Some(30),
            Some(base + Duration::days(73)),
            base
        ));
    }

    #[test]
    fn inside_window_demands_renewal() {
        let base = now();
        // 剩余 23 天 ≤ 阈值 30 天：在窗口，有需求。
        assert!(step_needs_renewal(
            Some(&domains(&["example.com"])),
            Some(30),
            Some(base + Duration::days(23)),
            base
        ));
    }

    #[test]
    fn boundary_equality_is_inside_window() {
        let base = now();
        // 剩余恰好 30 天整：执行期以 not_after > now + threshold 判跳过，
        // 相等不跳过——预筛同判「在窗口」。
        assert!(step_needs_renewal(
            Some(&domains(&["example.com"])),
            Some(30),
            Some(base + Duration::days(30)),
            base
        ));
    }

    #[test]
    fn instant_comparison_not_day_truncation() {
        // 「30 天零 1 小时」：时间点比较判定不在窗口，与执行期口径一致，
        // 不因天数向零截断误判为在窗口。
        let base = now();
        assert!(!step_needs_renewal(
            Some(&domains(&["example.com"])),
            Some(30),
            Some(base + Duration::days(30) + Duration::hours(1)),
            base
        ));
    }
}
