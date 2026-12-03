//! 全局调度的串行序列行为（`global-schedule` spec）。
//!
//! 引擎判定显式接收 `now`，测试把时钟拨到想验证的位置直接调用 `tick`：
//! 到点启动序列、按 ID 升序串行、运行中/停用成员跳过、成员失败继续、
//! 触发点推进防重复，以及防重叠标志下的「到点只推进不启动」。

use std::sync::{Arc, Mutex};

use acmecast_pipeline::{HistoryRecord, HistoryRepository};
use acmecast_scheduler::{
    GlobalSequenceSummary, GlobalSummarySink, LaunchRequest, MemberClassification,
    PipelineLauncher, SchedulerConfig, SchedulerEngine,
};
use acmecast_store::entity::history::{self, RunStatus};
use acmecast_store::entity::pipeline::TriggerSource;
use acmecast_store::migrate;
use acmecast_store::repository::{
    CertInput, CertRepository, GlobalScheduleInput, GlobalScheduleRepository, PipelineInput,
    PipelineRepository, PipelineStepInput, TriggerLogRepository,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use sea_orm::{Database, DatabaseConnection, EntityTrait};

// ---- 脚手架（与 scheduled_renewal.rs 同构） ----

/// 记录启动请求的假启动器；`fail` 为真时模拟启动失败。
#[derive(Debug, Default)]
struct RecordingLauncher {
    requests: Mutex<Vec<LaunchRequest>>,
    fail: bool,
}

impl RecordingLauncher {
    fn requested(&self) -> Vec<LaunchRequest> {
        self.requests.lock().expect("测试中的锁不会中毒").clone()
    }
}

#[async_trait]
impl PipelineLauncher for RecordingLauncher {
    async fn launch(&self, request: LaunchRequest) -> acmecast_scheduler::Result<()> {
        // 失败的尝试也记录：全局序列的测试要断言「失败成员仍被尝试、
        // 后续成员照常启动」，尝试本身即可观测事实。
        self.requests
            .lock()
            .expect("测试中的锁不会中毒")
            .push(request);
        if self.fail {
            return Err(acmecast_scheduler::Error::InvalidConfig(
                "启动被配置为失败".to_owned(),
            ));
        }
        Ok(())
    }
}

async fn database() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("应能连上内存库");
    migrate(&db).await.expect("迁移应成功");
    db
}

/// 组装引擎；launcher 泛型化以覆盖即时/慢速两种测试替身。
fn make_engine<'a, L: PipelineLauncher + 'static>(
    db: &'a DatabaseConnection,
    launcher: &'a Arc<L>,
) -> SchedulerEngine<'a> {
    SchedulerEngine::new(db, Arc::clone(launcher) as _, Default::default())
}

/// 以给定步骤集合落一条流水线并返回主键（id 随插入顺序递增，即全局序列的执行顺序）。
async fn a_pipeline_with_steps(
    db: &DatabaseConnection,
    name: &str,
    enabled: bool,
    steps: Vec<PipelineStepInput>,
) -> i64 {
    PipelineRepository::new(db)
        .save(
            None,
            PipelineInput {
                name: name.to_owned(),
                description: None,
                enabled,
                notification_channels: Vec::new(),
                steps,
            },
        )
        .await
        .expect("流水线应能保存")
}

/// 落一条默认流水线：单个 `cert.apply` 步骤（`example.com`、阈值 30）且证书库
/// 无匹配记录——「首次申请」视角，预筛视为有续期需求，序列照常启动。
async fn a_pipeline(db: &DatabaseConnection, name: &str, enabled: bool) -> i64 {
    an_apply_pipeline(db, name, enabled, &["example.com"], Some(30)).await
}

/// 落一条带单个 `cert.apply` 步骤的流水线，域名与阈值可配。
async fn an_apply_pipeline(
    db: &DatabaseConnection,
    name: &str,
    enabled: bool,
    domains: &[&str],
    renew_before_days: Option<i64>,
) -> i64 {
    let mut input = serde_json::json!({ "domains": domains });
    if let Some(days) = renew_before_days {
        input["renew_before_days"] = serde_json::json!(days);
    }
    a_pipeline_with_steps(
        db,
        name,
        enabled,
        vec![PipelineStepInput {
            type_id: "cert.apply".to_owned(),
            input,
            enabled: true,
        }],
    )
    .await
}

/// 绕过保存校验直接写入单步流水线，用于覆盖引擎面对存量异常步骤形态的防御分支。
async fn insert_raw_single_step_pipeline(
    db: &DatabaseConnection,
    name: &str,
    enabled: bool,
    type_id: &str,
    input: serde_json::Value,
    step_enabled: bool,
) -> i64 {
    use acmecast_store::entity::{pipeline, pipeline_step};
    use sea_orm::{ActiveModelTrait, Set};

    let now = Utc::now();
    let pipeline = pipeline::ActiveModel {
        name: Set(name.to_owned()),
        description: Set(None),
        enabled: Set(enabled),
        notification_channels: Set("[]".to_owned()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("流水线应能写入");
    pipeline_step::ActiveModel {
        pipeline_id: Set(pipeline.id),
        order_index: Set(0),
        type_id: Set(type_id.to_owned()),
        input: Set(input),
        enabled: Set(step_enabled),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("步骤应能写入");
    pipeline.id
}

/// 落一条不含 `cert.apply` 的流水线（test.noop）：预筛视为无续期需求。
///
/// 保存校验（`PipelineRepository::save`）已拒绝这种形态——新流水线必有
/// `cert.apply` 居首。这里绕过仓储直接落库，只为钉住引擎面对异常存量时
/// 的防御行为（`NoApplyStep` 分支：静默跳过、不落审计）。
async fn a_noop_pipeline(db: &DatabaseConnection, name: &str, enabled: bool) -> i64 {
    insert_raw_single_step_pipeline(db, name, enabled, "test.noop", serde_json::json!({}), true)
        .await
}

/// 落一条证书并返回记录主键；`not_after` 决定它是否进入续期窗口。
async fn a_cert(
    db: &DatabaseConnection,
    domains: &[&str],
    not_after: DateTime<Utc>,
    id: &str,
) -> i64 {
    let outcome = CertRepository::new(db)
        .save(CertInput {
            domains: domains.iter().map(|domain| domain.to_string()).collect(),
            cert_pem_path: format!("certs/{id}.pem"),
            key_pem_path: format!("keys/{id}.pem"),
            cert_path: None,
            ca_path: None,
            fullchain_path: None,
            key_path: None,
            fingerprint: format!("sha256:{id}"),
            issuer: Some("test-ca".to_owned()),
            not_before: not_after - Duration::days(90),
            not_after,
            acme_account_access_id: None,
            key_algorithm: None,
            description: None,
        })
        .await
        .expect("证书应能写入");
    outcome.model().id
}

/// 把某条流水线写成一条「正在运行」的历史。
async fn a_running_run(db: &DatabaseConnection, pipeline_id: i64) {
    HistoryRepository::new(db)
        .record(HistoryRecord {
            pipeline_id,
            trigger_source: TriggerSource::Manual,
            status: RunStatus::Running,
            started_at: Utc::now(),
            finished_at: None,
            error_message: None,
            logs: Vec::new(),
        })
        .await
        .expect("运行历史应能写入");
}

/// 保存启用的全局调度，并把触发点拨到过去（下一次 tick 即到点）。
async fn a_due_global_schedule(db: &DatabaseConnection, now: DateTime<Utc>) {
    let repo = GlobalScheduleRepository::new(db);
    repo.save(
        GlobalScheduleInput {
            cron: Some("0 3 * * *".to_owned()),
            enabled: true,
            catch_up: false,
            notification_channels: Vec::new(),
        },
        chrono_tz::UTC,
    )
    .await
    .expect("全局调度应能保存");
    // 触发点拨到过去：下一次 tick 即视为到点。
    repo.mark_triggered(Some(None), Some(now - Duration::seconds(1)))
        .await
        .expect("触发点应能拨到过去");
}

/// 等待 spawn 出去的序列任务把请求记录到假启动器（轮询让出调度权）。
async fn wait_for_requests(launcher: &RecordingLauncher, count: usize) {
    for _ in 0..500 {
        if launcher.requested().len() >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!(
        "序列未在预期时间内产生 {} 个启动请求，实际 {}",
        count,
        launcher.requested().len()
    );
}

async fn trigger_logs_of(db: &DatabaseConnection) -> Vec<(i64, TriggerSource, Option<String>)> {
    TriggerLogRepository::new(db)
        .list(None, 1, 100)
        .await
        .expect("触发记录应能查询")
        .items
        .into_iter()
        .map(|entry| (entry.pipeline_id, entry.source, entry.detail))
        .collect()
}

// ---- 序列行为 ----

#[tokio::test]
async fn the_sequence_runs_enabled_pipelines_in_id_order_and_records_each() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    // 插入顺序即 id 升序：b、a、c 的命名故意与 id 序相反，钉住「按 ID 而非名称」。
    let id_b = a_pipeline(&db, "b", true).await;
    let id_a = a_pipeline(&db, "a", true).await;
    let id_c = a_pipeline(&db, "c", true).await;
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 3).await;

    let requested = launcher.requested();
    assert_eq!(
        requested.iter().map(|r| r.pipeline_id).collect::<Vec<_>>(),
        vec![id_b, id_a, id_c],
        "序列应按流水线 ID 升序串行触发"
    );
    assert!(
        requested.iter().all(|r| r.source == TriggerSource::Global),
        "序列成员的触发来源应为 global：{requested:?}"
    );

    let logs = trigger_logs_of(&db).await;
    assert_eq!(logs.len(), 3, "每条真正启动的成员各落一条审计：{logs:?}");
    assert!(
        logs.iter()
            .all(|(_, source, _)| *source == TriggerSource::Global)
    );
}

#[tokio::test]
async fn running_members_are_skipped_without_blocking_the_rest() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    let first = a_pipeline(&db, "first", true).await;
    let middle = a_pipeline(&db, "middle", true).await;
    let last = a_pipeline(&db, "last", true).await;
    a_running_run(&db, middle).await;
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 2).await;

    let requested = launcher.requested();
    assert_eq!(
        requested.iter().map(|r| r.pipeline_id).collect::<Vec<_>>(),
        vec![first, last],
        "运行中的成员应被跳过，且不阻塞后续成员"
    );
}

#[tokio::test]
async fn disabled_pipelines_are_not_part_of_the_sequence() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    let active = a_pipeline(&db, "active", true).await;
    a_pipeline(&db, "disabled", false).await;
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 1).await;

    let requested = launcher.requested();
    assert_eq!(
        requested.iter().map(|r| r.pipeline_id).collect::<Vec<_>>(),
        vec![active],
        "停用的流水线不应出现在序列中"
    );
}

#[tokio::test]
async fn a_failed_member_does_not_abort_the_sequence() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher {
        fail: true,
        ..Default::default()
    });
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    let _first = a_pipeline(&db, "first", true).await;
    let _second = a_pipeline(&db, "second", true).await;
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 2).await;

    // 两个成员都被尝试（第一个失败后第二个照常启动）。
    assert_eq!(launcher.requested().len(), 2, "成员失败不应中断序列");
    let logs = trigger_logs_of(&db).await;
    assert_eq!(logs.len(), 2, "失败的成员也落审计");
    assert!(
        logs.iter()
            .all(|(_, _, detail)| detail.as_deref().is_some_and(|text| text.contains("失败"))),
        "失败成员的审计应标注失败原因：{logs:?}"
    );
}

#[tokio::test]
async fn the_trigger_point_advances_so_a_repeated_tick_does_not_rerun() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    a_pipeline(&db, "only", true).await;
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 1).await;
    engine.tick(now).await.expect("第二次 tick 应成功");

    assert_eq!(
        launcher.requested().len(),
        1,
        "触发点已推进：同一触发点不应被消费两次"
    );

    // 全局调度的触发点照常推进到未来。
    let global = GlobalScheduleRepository::new(&db)
        .get_or_default()
        .await
        .expect("全局调度应能读回");
    assert!(
        global.next_trigger_at.is_some_and(|next| next > now),
        "到点即推进（成员失败不整轮重跑）：{global:?}"
    );
}

/// 每条成员运行一小段真实时间的慢启动器：让序列任务在第二次 tick 时
/// 仍未结束，验证防重叠标志（第二次到点只推进触发点，不启动第二个序列）。
struct SlowLauncher {
    duration: Duration,
    requests: Mutex<Vec<LaunchRequest>>,
}

// 引擎要求 launcher 可调试（trait bound：Debug），Mutex 字段不参与输出。
impl std::fmt::Debug for SlowLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlowLauncher")
            .field("duration", &self.duration)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl PipelineLauncher for SlowLauncher {
    async fn launch(&self, request: LaunchRequest) -> acmecast_scheduler::Result<()> {
        tokio::time::sleep(self.duration.to_std().expect("正值")).await;
        self.requests
            .lock()
            .expect("测试中的锁不会中毒")
            .push(request);
        Ok(())
    }
}

#[tokio::test]
async fn an_overlapping_due_point_does_not_start_a_second_sequence() {
    let db = database().await;
    // 每条成员「运行」300ms：两条共约 600ms，第二次 tick 在序列结束前发起。
    let launcher = Arc::new(SlowLauncher {
        duration: Duration::milliseconds(300),
        requests: Mutex::new(Vec::new()),
    });
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    let first = a_pipeline(&db, "one", true).await;
    let second = a_pipeline(&db, "two", true).await;
    a_due_global_schedule(&db, now).await;

    // 第一次 tick：spawn 序列（成员各自 sleep 300ms，序列约 600ms）。
    engine.tick(now).await.expect("第一次 tick 应成功");

    // 序列还在运行时把触发点拨回过去并再次 tick：防重叠应只推进触发点、
    // 不启动第二个序列。
    let repo = GlobalScheduleRepository::new(&db);
    repo.mark_triggered(Some(None), Some(now - Duration::seconds(1)))
        .await
        .expect("触发点应能拨回过去");
    engine
        .tick(now + Duration::seconds(2))
        .await
        .expect("第二次 tick 应成功");

    // 等第一轮序列（至多两条）跑完。
    for _ in 0..200 {
        if launcher.requests.lock().expect("锁不会中毒").len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let requested = launcher.requests.lock().expect("锁不会中毒").clone();
    assert_eq!(
        requested.iter().map(|r| r.pipeline_id).collect::<Vec<_>>(),
        vec![first, second],
        "防重叠：第二轮到点不应启动第二个序列（只有一轮的成员）"
    );
    // 触发点仍被推进（防重叠不堆积补跑）。
    let global = repo.get_or_default().await.expect("全局调度应能读回");
    assert!(
        global
            .next_trigger_at
            .is_some_and(|next| next > now + Duration::seconds(2)),
        "第二次到点照常推进触发点：{global:?}"
    );
}

#[tokio::test]
async fn catch_up_starts_the_sequence_after_a_restart_gap() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    a_pipeline(&db, "member", true).await;
    let repo = GlobalScheduleRepository::new(&db);
    repo.save(
        GlobalScheduleInput {
            cron: Some("0 3 * * *".to_owned()),
            enabled: true,
            catch_up: true,
            notification_channels: Vec::new(),
        },
        chrono_tz::UTC,
    )
    .await
    .expect("全局调度应能保存");
    // 触发点拨到过去：load 视为「停机跨过了最近一次触发点」。
    repo.mark_triggered(Some(None), Some(now - Duration::seconds(1)))
        .await
        .expect("触发点应能拨到过去");

    engine.load(now).await.expect("装载应成功");
    wait_for_requests(&launcher, 1).await;

    assert_eq!(
        launcher.requested().len(),
        1,
        "catch_up 应补跑最近一次错过的触发点（启动一次序列）"
    );
    let global = repo.get_or_default().await.expect("全局调度应能读回");
    assert!(
        global.next_trigger_at.is_some_and(|next| next > now),
        "补跑后触发点推进到未来：{global:?}"
    );
}

#[tokio::test]
async fn the_global_schedule_fires_at_the_configured_local_time() {
    // 东八区本地 03:00 == UTC 前一日 19:00：引擎按配置时区判定到点。
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    a_pipeline(&db, "only", true).await;
    let repo = GlobalScheduleRepository::new(&db);
    repo.save(
        GlobalScheduleInput {
            cron: Some("0 3 * * *".to_owned()),
            enabled: true,
            catch_up: false,
            notification_channels: Vec::new(),
        },
        chrono_tz::UTC,
    )
    .await
    .expect("全局调度应能保存");

    let due = DateTime::parse_from_rfc3339("2026-01-01T19:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    repo.mark_triggered(Some(None), Some(due))
        .await
        .expect("触发点应能拨到本地 03:00");

    let engine = SchedulerEngine::new(
        &db,
        Arc::clone(&launcher) as _,
        SchedulerConfig {
            tz: chrono_tz::Asia::Shanghai,
            ..Default::default()
        },
    );

    // 本地 02:59：尚未到点，不启动序列。
    engine
        .tick(due - Duration::minutes(1))
        .await
        .expect("tick 应成功");
    wait_for_requests(&launcher, 0).await;
    assert!(launcher.requested().is_empty(), "本地 02:59 不应触发");

    // 本地 03:00 过后：启动一次全局串行序列。
    engine
        .tick(due + Duration::minutes(1))
        .await
        .expect("tick 应成功");
    wait_for_requests(&launcher, 1).await;
    assert_eq!(
        launcher.requested().len(),
        1,
        "本地 03:00 应启动一次全局序列"
    );
}

#[tokio::test]
async fn global_catch_up_runs_the_missed_local_trigger_once() {
    // 停机补跑按配置时区判定：重启装载时补跑最近一次错过的本地触发点。
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    a_pipeline(&db, "only", true).await;
    let repo = GlobalScheduleRepository::new(&db);
    repo.save(
        GlobalScheduleInput {
            cron: Some("0 3 * * *".to_owned()),
            enabled: true,
            catch_up: true,
            notification_channels: Vec::new(),
        },
        chrono_tz::UTC,
    )
    .await
    .expect("全局调度应能保存");

    let missed = DateTime::parse_from_rfc3339("2026-01-01T19:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    repo.mark_triggered(Some(None), Some(missed))
        .await
        .expect("触发点应能拨到错过的本地时刻");

    let engine = SchedulerEngine::new(
        &db,
        Arc::clone(&launcher) as _,
        SchedulerConfig {
            tz: chrono_tz::Asia::Shanghai,
            ..Default::default()
        },
    );
    engine
        .load(missed + Duration::hours(1))
        .await
        .expect("装载应成功");

    wait_for_requests(&launcher, 1).await;
    assert_eq!(
        launcher.requested().len(),
        1,
        "装载时应补跑错过的本地 03:00 触发点"
    );
    let global = repo.get_or_default().await.expect("查询应成功");
    assert!(
        global.next_trigger_at.is_some_and(|next| next > missed),
        "补跑后触发点推进到未来：{global:?}"
    );
}

// ---- 序列预筛（specs/global-schedule「全局序列按续期窗口预筛成员」） ----

#[tokio::test]
async fn not_due_members_are_silently_skipped() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    // 按插入顺序 #1 未到期（剩余 73 天 > 阈值 30）、#2 在窗口（剩余 23 天 ≤ 30）。
    a_pipeline(&db, "not-due", true).await;
    let in_window =
        an_apply_pipeline(&db, "in-window", true, &["in-window.example.com"], Some(30)).await;
    a_cert(
        &db,
        &["example.com"],
        now + Duration::days(73),
        "not-due-cert",
    )
    .await;
    a_cert(
        &db,
        &["in-window.example.com"],
        now + Duration::days(23),
        "in-window-cert",
    )
    .await;
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 1).await;

    let requested = launcher.requested();
    assert_eq!(
        requested.iter().map(|r| r.pipeline_id).collect::<Vec<_>>(),
        vec![in_window],
        "未到期成员应被静默跳过，在窗口成员照常启动"
    );

    // 只为在窗口成员落一条 global 审计；未到期成员零痕迹。
    let logs = trigger_logs_of(&db).await;
    assert_eq!(logs.len(), 1, "未到期成员不应产生触发审计：{logs:?}");
    assert_eq!(logs[0].0, in_window);
    assert_eq!(logs[0].1, TriggerSource::Global);

    // 序列未为任何成员创建运行历史（假启动器不建历史，计数为 0 即序列未走真启动链路）。
    let history_count = history::Entity::find()
        .all(&db)
        .await
        .expect("运行历史应能查询")
        .len();
    assert_eq!(history_count, 0, "静默跳过不应产生运行历史");
}

#[tokio::test]
async fn pipelines_without_apply_step_are_silently_skipped() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    // #1 无 cert.apply（test.noop）——预筛跳过；#2 带无匹配证书的 cert.apply
    //（首次申请视角）——照常启动。
    a_noop_pipeline(&db, "deploy-only", true).await;
    let with_apply = a_pipeline(&db, "first-issuance", true).await;
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 1).await;

    let requested = launcher.requested();
    assert_eq!(
        requested.iter().map(|r| r.pipeline_id).collect::<Vec<_>>(),
        vec![with_apply],
        "无 cert.apply 的成员应被静默跳过，无匹配证书的成员照常启动"
    );
    let logs = trigger_logs_of(&db).await;
    assert_eq!(
        logs.len(),
        1,
        "无 cert.apply 的成员不应产生触发审计：{logs:?}"
    );
    assert_eq!(logs[0].0, with_apply);
}

#[tokio::test]
async fn zero_threshold_always_renews() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    // 阈值 0：跳过窗口判定直接申请——即使证书剩余 80 天也照常启动。
    let forced = an_apply_pipeline(&db, "forced", true, &["example.com"], Some(0)).await;
    a_cert(
        &db,
        &["example.com"],
        now + Duration::days(80),
        "fresh-cert",
    )
    .await;
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 1).await;

    assert_eq!(
        launcher
            .requested()
            .iter()
            .map(|r| r.pipeline_id)
            .collect::<Vec<_>>(),
        vec![forced],
        "renew_before_days=0 的成员应照常启动（强制申请）"
    );
}

#[tokio::test]
async fn disabled_apply_step_means_no_renewal_demand() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    // cert.apply 步骤被停用：流水线本次不会申请证书，预筛视为无续期需求。
    // 保存校验已要求新流水线中 cert.apply 必须启用，此处绕过仓储直接写库以保留引擎防御分支覆盖。
    insert_raw_single_step_pipeline(
        &db,
        "apply-disabled",
        true,
        "cert.apply",
        serde_json::json!({
            "domains": ["example.com"],
            "renew_before_days": 30
        }),
        false,
    )
    .await;
    let active = a_pipeline(&db, "active", true).await;
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 1).await;

    let requested = launcher.requested();
    assert_eq!(
        requested.iter().map(|r| r.pipeline_id).collect::<Vec<_>>(),
        vec![active],
        "cert.apply 被停用的成员应被静默跳过"
    );
    let logs = trigger_logs_of(&db).await;
    assert_eq!(
        logs.len(),
        1,
        "cert.apply 被停用的成员不应产生触发审计：{logs:?}"
    );
}

#[tokio::test]
async fn revoked_cert_counts_as_no_match() {
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let engine = make_engine(&db, &launcher);
    let now = Utc::now();

    // 匹配证书剩余 73 天但已吊销：预筛与执行期同口径——视为无匹配，首次申请。
    let member = a_pipeline(&db, "revoked-cert", true).await;
    let cert_id = a_cert(
        &db,
        &["example.com"],
        now + Duration::days(73),
        "revoked-cert",
    )
    .await;
    CertRepository::new(&db)
        .mark_revoked(cert_id, now)
        .await
        .expect("吊销应能写入");
    a_due_global_schedule(&db, now).await;

    engine.tick(now).await.expect("tick 应成功");
    wait_for_requests(&launcher, 1).await;

    assert_eq!(
        launcher
            .requested()
            .iter()
            .map(|r| r.pipeline_id)
            .collect::<Vec<_>>(),
        vec![member],
        "已吊销的匹配证书不应计入窗口判定，成员照常启动"
    );
}

// ---- 序列结束汇总（specs/global-schedule「序列结束投递一条汇总通知」） ----

/// 捕获序列汇总素材的假回调。
#[derive(Default)]
struct RecordingSink {
    summaries: Mutex<Vec<GlobalSequenceSummary>>,
}

impl std::fmt::Debug for RecordingSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingSink").finish()
    }
}

#[async_trait]
impl GlobalSummarySink for RecordingSink {
    async fn deliver_summary(&self, summary: GlobalSequenceSummary) {
        self.summaries
            .lock()
            .expect("测试中的锁不会中毒")
            .push(summary);
    }
}

impl RecordingSink {
    fn take(&self) -> Vec<GlobalSequenceSummary> {
        self.summaries
            .lock()
            .expect("测试中的锁不会中毒")
            .drain(..)
            .collect()
    }
}

/// 假启动器：启动时把成员写成一条给定终态的 global 运行历史（逐成员弹出）。
struct RunWritingLauncher {
    db: DatabaseConnection,
    outcomes: Mutex<std::collections::VecDeque<(RunStatus, Option<String>)>>,
}

impl std::fmt::Debug for RunWritingLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunWritingLauncher").finish()
    }
}

#[async_trait]
impl PipelineLauncher for RunWritingLauncher {
    async fn launch(&self, request: LaunchRequest) -> acmecast_scheduler::Result<()> {
        let (status, error_message) = self
            .outcomes
            .lock()
            .expect("测试中的锁不会中毒")
            .pop_front()
            .unwrap_or((RunStatus::Success, None));
        HistoryRepository::new(&self.db)
            .record(HistoryRecord {
                pipeline_id: request.pipeline_id,
                trigger_source: TriggerSource::Global,
                status,
                started_at: Utc::now(),
                finished_at: Some(Utc::now()),
                error_message,
                logs: Vec::new(),
            })
            .await
            .expect("运行历史应能写入");
        Ok(())
    }
}

async fn wait_for_summaries(sink: &RecordingSink, count: usize) {
    for _ in 0..500 {
        if sink.summaries.lock().expect("测试中的锁不会中毒").len() >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("序列未在预期时间内投递 {} 条汇总", count);
}

#[tokio::test]
async fn sequence_delivers_summary_with_member_classification() {
    let db = database().await;
    let launcher = Arc::new(RunWritingLauncher {
        db: db.clone(),
        // 成员处理顺序（ID 升序）的终态：#1 成功、#2 部署失败。
        outcomes: Mutex::new(
            [
                (RunStatus::Success, None),
                (
                    RunStatus::Failed,
                    Some("第 1 步（cert.deploy）：ssh 连接被拒".to_owned()),
                ),
            ]
            .into_iter()
            .collect(),
        ),
    });
    let sink = Arc::new(RecordingSink::default());

    // #1 成功成员、#2 部署失败成员（都在窗口内）、#3 未到期（预筛跳过）。
    let renewed = an_apply_pipeline(&db, "ok", true, &["ok.example.com"], Some(30)).await;
    let deploy_failed =
        an_apply_pipeline(&db, "deploy-failed", true, &["df.example.com"], Some(30)).await;
    a_pipeline(&db, "not-due", true).await;
    a_cert(
        &db,
        &["ok.example.com"],
        Utc::now() + Duration::days(20),
        "ok-cert",
    )
    .await;
    a_cert(
        &db,
        &["df.example.com"],
        Utc::now() + Duration::days(20),
        "df-cert",
    )
    .await;
    a_cert(
        &db,
        &["example.com"],
        Utc::now() + Duration::days(73),
        "not-due-cert",
    )
    .await;
    a_due_global_schedule(&db, Utc::now()).await;

    let engine = SchedulerEngine::new(&db, Arc::clone(&launcher) as _, Default::default())
        .with_summary_sink(Some(sink.clone() as _));
    engine.tick(Utc::now()).await.expect("tick 应成功");
    wait_for_summaries(&sink, 1).await;

    let summaries = sink.take();
    assert_eq!(summaries.len(), 1, "一轮序列只投一条汇总");
    let summary = &summaries[0];
    assert_eq!(summary.started, 2, "应启动 2 条成员");
    assert_eq!(summary.skipped_not_due, 1, "未到期成员应计入预筛跳过");
    assert_eq!(summary.skipped_running, 0);
    assert_eq!(
        summary
            .members
            .iter()
            .map(|m| (m.pipeline_id, m.classification))
            .collect::<Vec<_>>(),
        vec![
            (renewed, MemberClassification::Renewed),
            (deploy_failed, MemberClassification::DeployFailed),
        ],
        "成员应按运行终态与失败步骤类型分类"
    );
    assert_eq!(summary.renewed_count(), 2, "部署失败仍属申请成功");
    assert_eq!(summary.renew_failed_count(), 0);
    let deploy_failed_member = &summary.members[1];
    assert_eq!(
        deploy_failed_member.reason.as_deref(),
        Some("ssh 连接被拒"),
        "部署失败原因应从失败摘要中解析"
    );
}

#[tokio::test]
async fn start_failure_is_reported_in_the_summary() {
    let db = database().await;
    // RecordingLauncher 的 fail 模式：launch 返回 Err、不写历史。
    let launcher = Arc::new(RecordingLauncher {
        fail: true,
        ..Default::default()
    });
    let sink = Arc::new(RecordingSink::default());

    a_pipeline(&db, "boot-failed", true).await;
    a_due_global_schedule(&db, Utc::now()).await;

    let engine = SchedulerEngine::new(&db, Arc::clone(&launcher) as _, Default::default())
        .with_summary_sink(Some(sink.clone() as _));
    engine.tick(Utc::now()).await.expect("tick 应成功");
    wait_for_summaries(&sink, 1).await;

    let summaries = sink.take();
    let summary = &summaries[0];
    assert_eq!(summary.started, 1);
    assert_eq!(summary.members.len(), 1);
    assert_eq!(
        summary.members[0].classification,
        MemberClassification::StartFailed,
        "启动失败应单独归类"
    );
    assert!(summary.members[0].reason.is_some());
    assert_eq!(summary.renew_failed_count(), 0, "启动失败不计入申请失败");
}

#[tokio::test]
async fn empty_round_does_not_deliver_summary() {
    // 全部成员都被预筛跳过（证书未到期）：无成员启动 = 无证书申请，
    // 序列结束不投递汇总，避免「每天一条无事通知」的噪音。
    let db = database().await;
    let launcher = Arc::new(RecordingLauncher::default());
    let sink = Arc::new(RecordingSink::default());
    let now = Utc::now();

    // 两条启用成员：一条未到期、一条无 cert.apply 步骤——全部预筛跳过。
    a_pipeline(&db, "not-due", true).await;
    a_noop_pipeline(&db, "deploy-only", true).await;
    a_cert(
        &db,
        &["example.com"],
        now + Duration::days(73),
        "far-future-cert",
    )
    .await;
    a_due_global_schedule(&db, now).await;

    let engine = SchedulerEngine::new(&db, Arc::clone(&launcher) as _, Default::default())
        .with_summary_sink(Some(sink.clone() as _));
    engine.tick(now).await.expect("tick 应成功");

    // 给异步序列留出投递窗口：若实现回归成「空轮也投」，这里会捕获到。
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let summaries = sink.take();
    assert!(
        summaries.is_empty(),
        "无成员启动时不应投递汇总：{summaries:?}"
    );
}
