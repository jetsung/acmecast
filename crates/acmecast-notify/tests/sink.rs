//! `WebhookEventSink` 的端到端行为：运行结束投递、渠道来自凭据、空渠道不投递。
//!
//! 投递走 spawn 旁路，测试以轮询 mock 收到请求为完成信号；素材断言用
//! `generic` 渠道（统一 JSON 负载字段清晰，文本格式由 message 单测覆盖）。

use std::sync::Arc;
use std::time::Duration;

use acmecast_access::{
    AcmeAccountType, CredentialRegistry, CredentialType, S3CredentialType, WebdavCredentialType,
};
use acmecast_core::CredentialCipher;
use acmecast_notify::{
    DeliveryOptions, EVENT_PIPELINE_FAILED, EVENT_PIPELINE_SUCCEEDED, GenericCredentialType,
    GlobalSummaryMessage, MemberLine, WebhookEventSink, deliver_global_summary, http_client,
};
use acmecast_pipeline::{EventSink, PipelineEvent};
use acmecast_store::entity::{credential, history, history_log, pipeline, pipeline_step};
use acmecast_store::migrate;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Database, DatabaseConnection, EntityTrait, QueryFilter, Set,
};
use serde_json::Value;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// 与 [`cipher`] 使用同一密钥；测试里加解密两侧必须一致。
const CIPHER_BYTES: [u8; 32] = [7u8; 32];

fn cipher() -> Arc<CredentialCipher> {
    Arc::new(CredentialCipher::from_bytes(&CIPHER_BYTES).expect("密钥应合法"))
}

#[derive(Debug)]
struct StubSshCredentialType;

impl CredentialType for StubSshCredentialType {
    fn type_id(&self) -> &'static str {
        "deploy.ssh"
    }

    fn display_name(&self) -> &'static str {
        "SSH 主机"
    }

    fn fields_schema(&self) -> schemars::Schema {
        schemars::schema_for!(serde_json::Value)
    }

    fn validate(&self, _fields: &serde_json::Value) -> acmecast_core::Result<()> {
        Ok(())
    }
}

/// 注册通知渠道及证书/部署关联凭据类型（测试用）。
fn registry() -> Arc<CredentialRegistry> {
    let mut registry = CredentialRegistry::new();
    registry
        .register(GenericCredentialType::default())
        .expect("注册应成功");
    registry
        .register(AcmeAccountType::default())
        .expect("注册应成功");
    registry
        .register(WebdavCredentialType::default())
        .expect("注册应成功");
    registry
        .register(S3CredentialType::default())
        .expect("注册应成功");
    registry
        .register(StubSshCredentialType)
        .expect("注册应成功");
    Arc::new(registry)
}

async fn database() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("应能连上内存库");
    migrate(&db).await.expect("迁移应成功");
    db
}

/// 插入一条 `notify.generic` 凭据（指向 `url`），返回主键。
async fn insert_credential(db: &DatabaseConnection, url: &str) -> i64 {
    let fields = serde_json::json!({ "name": "it", "url": url, "method": "POST" });
    let encrypted = cipher()
        .encrypt_string(&serde_json::to_string(&fields).expect("字段应可序列化"))
        .expect("加密应成功");
    credential::ActiveModel {
        id: Default::default(),
        name: Set("it".to_owned()),
        type_id: Set("notify.generic".to_owned()),
        proxy_mode: Set("direct".to_owned()),
        encrypted_fields: Set(encrypted),
        remark: Set(String::new()),
        capabilities: Set("[]".to_owned()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
    }
    .insert(db)
    .await
    .expect("插入凭据应成功")
    .id
}

/// 插入一条含 `cert.apply` + 停用 `cert.deploy` 步骤的流水线，返回主键。
///
/// `channels` 即 `notification_channels`；停用步骤用于验证简讯里的「跳过」。
async fn insert_pipeline(db: &DatabaseConnection, channels: &[i64]) -> i64 {
    let now = Utc::now();
    let inserted = pipeline::ActiveModel {
        id: Default::default(),
        name: Set("example-pipeline".to_owned()),
        enabled: Set(true),
        description: Set(None),
        notification_channels: Set(serde_json::to_string(channels).expect("应可序列化")),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .expect("插入流水线应成功");
    let pipeline_id = inserted.id;

    let steps = [
        (
            0,
            "cert.apply",
            true,
            serde_json::json!({
                "domains": ["a.example.com", "b.example.com"],
                "challenge": "dns-01",
            }),
        ),
        (
            1,
            "cert.deploy",
            false,
            serde_json::json!({ "target": "local" }),
        ),
    ];
    for (order, type_id, enabled, input) in steps {
        pipeline_step::ActiveModel {
            id: Default::default(),
            pipeline_id: Set(pipeline_id),
            order_index: Set(order),
            type_id: Set(type_id.to_owned()),
            input: Set(input),
            enabled: Set(enabled),
        }
        .insert(db)
        .await
        .expect("插入步骤应成功");
    }
    pipeline_id
}

/// 插入一条已结束的运行历史（总耗时固定 65 秒），返回主键。
async fn insert_history(db: &DatabaseConnection, pipeline_id: i64, source: &str) -> i64 {
    let started_at = Utc::now() - chrono::Duration::seconds(65);
    history::ActiveModel {
        id: Default::default(),
        pipeline_id: Set(pipeline_id),
        trigger_source: Set(source.to_owned()),
        status: Set("success".to_owned()),
        started_at: Set(started_at),
        finished_at: Set(Some(started_at + chrono::Duration::seconds(65))),
        error_message: Set(None),
    }
    .insert(db)
    .await
    .expect("插入历史应成功")
    .id
}

fn sink(db: DatabaseConnection) -> WebhookEventSink {
    WebhookEventSink::new(
        db,
        registry(),
        Some(cipher()),
        DeliveryOptions::default(),
        None::<String>,
    )
}

fn succeeded_event(pipeline_id: i64, run_id: i64) -> PipelineEvent {
    PipelineEvent::Succeeded {
        pipeline_id,
        run_id,
        succeeded_steps: 1,
    }
}

fn failed_event(pipeline_id: i64, run_id: i64, step_order: i32, reason: &str) -> PipelineEvent {
    PipelineEvent::Failed {
        pipeline_id,
        run_id,
        step_order,
        type_id: "cert.apply".to_owned(),
        reason: reason.to_owned(),
    }
}

async fn wait_for_requests(server: &MockServer, expected: usize) -> Vec<wiremock::Request> {
    for _ in 0..250 {
        if let Some(requests) = server.received_requests().await
            && requests.len() >= expected
        {
            return requests;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("等待 {expected} 条请求超时");
}

async fn assert_no_requests(server: &MockServer) {
    tokio::time::sleep(Duration::from_millis(300)).await;
    let requests = server.received_requests().await.unwrap_or_default();
    assert!(requests.is_empty(), "不应产生投递: {:?}", requests.len());
}

async fn mock_server() -> MockServer {
    MockServer::start().await
}

/// 成功运行：渠道收到一条成功简讯（含步骤状态、域名与总耗时）。
#[tokio::test]
async fn succeeded_run_delivers_single_summary() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let credential_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[credential_id]).await;
    let run_id = insert_history(&db, pipeline_id, "cron").await;

    sink(db).publish(succeeded_event(pipeline_id, run_id)).await;

    let requests = wait_for_requests(&server, 1).await;
    assert_eq!(requests.len(), 1, "成功运行只应投递一条简讯");
    let body: Value = serde_json::from_slice(&requests[0].body).expect("应为 JSON");
    assert_eq!(body["event"], EVENT_PIPELINE_SUCCEEDED);
    assert_eq!(body["title"], "流水线运行成功");
    assert_eq!(body["pipeline"], "example-pipeline");
    assert_eq!(body["trigger"], "cron", "触发来源应取自运行历史");
    assert_eq!(body["domains"][0], "a.example.com");
    assert_eq!(body["summary"]["result"], "success");
    assert_eq!(body["summary"]["duration_secs"], 65);
    // 停用的部署步骤标「跳过」，启用的申请步骤标「成功」。
    assert_eq!(body["summary"]["steps"][0]["type_id"], "cert.apply");
    assert_eq!(body["summary"]["steps"][0]["status"], "succeeded");
    assert_eq!(body["summary"]["steps"][1]["status"], "skipped");
}

/// 失败运行：渠道收到一条失败简讯（含失败步骤标识与原因）。
#[tokio::test]
async fn failed_run_delivers_failure_summary() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let credential_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[credential_id]).await;
    let run_id = insert_history(&db, pipeline_id, "manual").await;

    sink(db)
        .publish(failed_event(pipeline_id, run_id, 0, "DNS 记录写入失败"))
        .await;

    let requests = wait_for_requests(&server, 1).await;
    assert_eq!(requests.len(), 1, "失败运行只应投递一条简讯");
    let body: Value = serde_json::from_slice(&requests[0].body).expect("应为 JSON");
    assert_eq!(body["event"], EVENT_PIPELINE_FAILED);
    assert_eq!(body["title"], "流水线运行失败");
    assert_eq!(body["trigger"], "manual");
    assert_eq!(body["failure"]["step_type"], "cert.apply");
    assert_eq!(body["failure"]["step"], 1, "序号对外从 1 起");
    assert_eq!(body["failure"]["reason"], "DNS 记录写入失败");
    assert_eq!(body["summary"]["result"], "failed");
    // 第 1 步失败：它标「失败」，之后的启用步骤标「未执行」。
    assert_eq!(body["summary"]["steps"][0]["status"], "failed");
}

/// 未选渠道：运行结束不产生任何投递。
#[tokio::test]
async fn empty_notification_channels_never_deliver() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let pipeline_id = insert_pipeline(&db, &[]).await;
    let run_id = insert_history(&db, pipeline_id, "manual").await;

    sink(db).publish(succeeded_event(pipeline_id, run_id)).await;

    assert_no_requests(&server).await;
}

/// 步骤完成与开始事件不在推送词汇内：不投递。
#[tokio::test]
async fn step_and_started_events_never_deliver() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let credential_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[credential_id]).await;
    let run_id = insert_history(&db, pipeline_id, "manual").await;

    let sink = sink(db);
    sink.publish(PipelineEvent::StepFinished {
        pipeline_id,
        run_id,
        step_order: 0,
        type_id: "cert.apply".to_owned(),
        skipped: false,
    })
    .await;
    sink.publish(PipelineEvent::Started {
        pipeline_id,
        run_id,
        trigger_source: "manual".to_owned(),
    })
    .await;

    assert_no_requests(&server).await;
}

/// 某渠道凭据已被删除：只记 WARN 并跳过，其余渠道照常投递。
#[tokio::test]
async fn missing_credential_is_skipped_but_others_continue() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let credential_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    // 9999 不存在：解析失败被跳过，不应影响有效渠道。
    let pipeline_id = insert_pipeline(&db, &[9999, credential_id]).await;
    let run_id = insert_history(&db, pipeline_id, "manual").await;

    sink(db).publish(succeeded_event(pipeline_id, run_id)).await;

    let requests = wait_for_requests(&server, 1).await;
    assert_eq!(requests.len(), 1, "有效渠道仍应收到简讯");
}

/// 凭据被删后 `notification_channels` 只剩无效 ID：不产生投递也不 panic。
#[tokio::test]
async fn all_credentials_missing_delivers_nothing() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let credential_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[credential_id]).await;
    let run_id = insert_history(&db, pipeline_id, "manual").await;
    credential::Entity::delete_by_id(credential_id)
        .exec(&db)
        .await
        .expect("删除凭据应成功");

    sink(db).publish(succeeded_event(pipeline_id, run_id)).await;

    assert_no_requests(&server).await;
}

/// 插入一条任意类型凭据（加密字段），返回主键。
async fn insert_typed_credential(
    db: &DatabaseConnection,
    type_id: &str,
    name: &str,
    fields: Value,
) -> i64 {
    let encrypted = cipher()
        .encrypt_string(&serde_json::to_string(&fields).expect("字段应可序列化"))
        .expect("加密应成功");
    credential::ActiveModel {
        id: Default::default(),
        name: Set(name.to_owned()),
        type_id: Set(type_id.to_owned()),
        proxy_mode: Set("direct".to_owned()),
        encrypted_fields: Set(encrypted),
        remark: Set(String::new()),
        capabilities: Set("[]".to_owned()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
    }
    .insert(db)
    .await
    .expect("插入凭据应成功")
    .id
}

async fn insert_log_output(db: &DatabaseConnection, run_id: i64, step_index: i32, output: Value) {
    history_log::ActiveModel {
        id: Default::default(),
        history_id: Set(run_id),
        step_index: Set(step_index),
        level: Set("info".to_owned()),
        message: Set("structured".to_owned()),
        created_at: Set(Utc::now()),
        output: Set(Some(output)),
    }
    .insert(db)
    .await
    .expect("插入日志应成功");
}

/// cert.apply 因未到续期窗口跳过申请且运行成功：不投递（全局规则）。
#[tokio::test]
async fn not_due_skip_and_success_delivers_nothing() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let channel_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[channel_id]).await;

    let run_id = insert_history(&db, pipeline_id, "cron").await;
    insert_log_output(
        &db,
        run_id,
        0,
        serde_json::json!({
            "cert_apply": {
                "skipped_not_due": true,
                "renew_before_days": 30,
            }
        }),
    )
    .await;

    sink(db).publish(succeeded_event(pipeline_id, run_id)).await;

    assert_no_requests(&server).await;
}

/// cert.apply 实际执行证书申请：成功或失败均投递（全局规则，无开关）。
#[tokio::test]
async fn actual_renewal_success_and_failure_both_deliver() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let channel_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[channel_id]).await;

    let run_ok = insert_history(&db, pipeline_id, "cron").await;
    insert_log_output(
        &db,
        run_ok,
        0,
        serde_json::json!({
            "cert_apply": {
                "skipped_not_due": false,
                "renew_before_days": 30,
            }
        }),
    )
    .await;
    sink(db.clone())
        .publish(succeeded_event(pipeline_id, run_ok))
        .await;

    let run_fail = insert_history(&db, pipeline_id, "cron").await;
    sink(db)
        .publish(failed_event(pipeline_id, run_fail, 0, "ACME 挑战失败"))
        .await;

    let requests = wait_for_requests(&server, 2).await;
    assert_eq!(requests.len(), 2, "实际更新的成功与失败都应收到通知");
}

/// 简讯应包含 ACME 证书详情与各部署目标详情（含 SSH 跳板机、腾讯云证书 ID、S3、WebDAV）。
#[tokio::test]
async fn payload_includes_cert_detail_and_deploy_targets_without_secrets() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let channel_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let acme_id = insert_typed_credential(
        &db,
        "acme.account",
        "le-prod",
        serde_json::json!({ "ca": "letsencrypt" }),
    )
    .await;
    let ssh_id = insert_typed_credential(
        &db,
        "deploy.ssh",
        "web-01",
        serde_json::json!({ "host": "10.0.0.10", "port": 2222, "password": "secret-ssh-password" }),
    )
    .await;
    let bastion_id = insert_typed_credential(
        &db,
        "deploy.ssh",
        "bastion-01",
        serde_json::json!({ "host": "203.0.113.9", "port": 22 }),
    )
    .await;
    let webdav_id = insert_typed_credential(
        &db,
        "deploy.webdav",
        "nas-dav",
        serde_json::json!({ "url": "https://user:secret-dav@dav.example.com/root", "username": "u", "password": "secret-dav-password" }),
    )
    .await;

    let now = Utc::now();
    let pipeline_id = pipeline::ActiveModel {
        id: Default::default(),
        name: Set("full-detail-pipeline".to_owned()),
        enabled: Set(true),
        description: Set(None),
        notification_channels: Set(serde_json::to_string(&[channel_id]).unwrap()),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&db)
    .await
    .unwrap()
    .id;

    let steps = [
        (
            0,
            "cert.apply",
            serde_json::json!({
                "domains": ["example.com"],
                "account_credential_id": acme_id,
                "renew_before_days": 30,
            }),
        ),
        (
            1,
            "cert.deploy",
            serde_json::json!({
                "target": "ssh",
                "config": {
                    "credential_id": ssh_id,
                    "bastion_credential_id": bastion_id,
                    "deploy_dir": "/etc/nginx/ssl"
                }
            }),
        ),
        (
            2,
            "cert.deploy",
            serde_json::json!({
                "target": "tencent-ssl",
                "config": { "credential_id": 88 }
            }),
        ),
        (
            3,
            "cert.deploy",
            serde_json::json!({
                "target": "webdav",
                "config": { "credential_id": webdav_id, "base_path": "/certs/" }
            }),
        ),
    ];
    for (order, type_id, input) in steps {
        pipeline_step::ActiveModel {
            id: Default::default(),
            pipeline_id: Set(pipeline_id),
            order_index: Set(order),
            type_id: Set(type_id.to_owned()),
            input: Set(input),
            enabled: Set(true),
        }
        .insert(&db)
        .await
        .unwrap();
    }

    let run_id = insert_history(&db, pipeline_id, "manual").await;
    let not_before = now - chrono::Duration::days(1);
    let not_after = now + chrono::Duration::days(89);
    insert_log_output(
        &db,
        run_id,
        0,
        serde_json::json!({
            "cert_apply": {
                "skipped_not_due": false,
                "not_before": not_before.to_rfc3339(),
                "not_after": not_after.to_rfc3339(),
                "renew_before_days": 30,
            }
        }),
    )
    .await;
    insert_log_output(
        &db,
        run_id,
        2,
        serde_json::json!({
            "cert_ids": ["tx-cert-9988"],
            "skipped_write": false,
        }),
    )
    .await;

    sink(db).publish(succeeded_event(pipeline_id, run_id)).await;

    let requests = wait_for_requests(&server, 1).await;
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let raw = String::from_utf8_lossy(&requests[0].body);

    assert_eq!(body["certificate"]["acme_provider"], "Let's Encrypt");
    assert_eq!(body["certificate"]["account_name"], "le-prod");
    assert_eq!(body["certificate"]["valid_days"], 90);
    assert_eq!(body["certificate"]["renew_before_days"], 30);
    assert!(body["certificate"]["next_renewal_at"].is_string());

    assert_eq!(body["deploy_targets"][0]["target"], "ssh");
    assert_eq!(body["deploy_targets"][0]["credential_id"], ssh_id);
    assert_eq!(body["deploy_targets"][0]["endpoint"], "10.0.0.10:2222");
    assert!(
        body["deploy_targets"][0]["bastion"]
            .as_str()
            .is_some_and(|s| s.contains("bastion-01") && s.contains("203.0.113.9:22"))
    );

    assert_eq!(body["deploy_targets"][1]["target"], "tencent-ssl");
    assert_eq!(body["deploy_targets"][1]["cert_ids"][0], "tx-cert-9988");

    assert_eq!(body["deploy_targets"][2]["target"], "webdav");
    assert_eq!(body["deploy_targets"][2]["credential_id"], webdav_id);
    assert!(
        body["deploy_targets"][2]["endpoint"]
            .as_str()
            .is_some_and(
                |s| s.contains("https://dav.example.com/root") && !s.contains("secret-dav")
            )
    );
    assert!(!raw.contains("secret-ssh-password"));
    assert!(!raw.contains("secret-dav-password"));
}

/// 启用夹具流水线里默认停用的 `cert.deploy` 步骤，返回流水线主键。
async fn enable_deploy_step(db: &DatabaseConnection, pipeline_id: i64) {
    let step = pipeline_step::Entity::find()
        .filter(pipeline_step::Column::PipelineId.eq(pipeline_id))
        .filter(pipeline_step::Column::TypeId.eq("cert.deploy"))
        .one(db)
        .await
        .expect("查询部署步骤应成功")
        .expect("夹具应含 cert.deploy 步骤");
    pipeline_step::ActiveModel {
        id: Set(step.id),
        enabled: Set(true),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("启用部署步骤应成功");
}

/// 删除夹具流水线里的 `cert.apply` 步骤，构造纯部署流水线。
async fn drop_apply_step(db: &DatabaseConnection, pipeline_id: i64) {
    let step = pipeline_step::Entity::find()
        .filter(pipeline_step::Column::PipelineId.eq(pipeline_id))
        .filter(pipeline_step::Column::TypeId.eq("cert.apply"))
        .one(db)
        .await
        .expect("查询申请步骤应成功")
        .expect("夹具应含 cert.apply 步骤");
    pipeline_step::ActiveModel {
        id: Set(step.id),
        ..Default::default()
    }
    .delete(db)
    .await
    .expect("删除申请步骤应成功");
}

/// cert.apply 因未到期跳过、cert.deploy 部署失败：仍投递失败简讯，
/// 步骤一标注为跳过并注明原因，部署详情标注部署使用库中现有证书。
#[tokio::test]
async fn skipped_apply_with_deploy_failure_still_delivers() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let channel_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[channel_id]).await;
    enable_deploy_step(&db, pipeline_id).await;

    let run_id = insert_history(&db, pipeline_id, "cron").await;
    insert_log_output(
        &db,
        run_id,
        0,
        serde_json::json!({
            "cert_apply": {
                "skipped_not_due": true,
                "renew_before_days": 30,
            }
        }),
    )
    .await;

    sink(db.clone())
        .publish(PipelineEvent::Failed {
            pipeline_id,
            run_id,
            step_order: 1,
            type_id: "cert.deploy".to_owned(),
            reason: "ssh 连接被拒".to_owned(),
        })
        .await;

    let requests = wait_for_requests(&server, 1).await;
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let raw = String::from_utf8_lossy(&requests[0].body);

    // 失败豁免：跳过不静默失败通知。
    assert_eq!(body["event"], EVENT_PIPELINE_FAILED);
    assert_eq!(body["cert_apply_skipped"], true);
    assert_eq!(body["summary"]["steps"][0]["type_id"], "cert.apply");
    assert_eq!(body["summary"]["steps"][0]["status"], "skipped");
    assert!(
        body["summary"]["steps"][0]["reason"]
            .as_str()
            .is_some_and(|s| s.contains("未到续期窗口") && s.contains("证书未从上游更新"))
    );
    assert_eq!(body["summary"]["steps"][1]["status"], "failed");
    // 文本格式由 message 单测覆盖；JSON 负载不携带路径字样。
    assert!(!raw.contains("路径"), "{raw}");
    assert!(!raw.contains("路径"), "{raw}");
    for target in body["deploy_targets"].as_array().expect("应有部署目标") {
        assert!(target.get("paths").is_none(), "{target}");
    }
}

/// 纯部署流水线（无启用的 cert.apply）：成功运行也投递。
#[tokio::test]
async fn deploy_only_pipeline_delivers_on_success() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let channel_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[channel_id]).await;
    enable_deploy_step(&db, pipeline_id).await;
    drop_apply_step(&db, pipeline_id).await;

    let run_id = insert_history(&db, pipeline_id, "cron").await;
    sink(db).publish(succeeded_event(pipeline_id, run_id)).await;

    let requests = wait_for_requests(&server, 1).await;
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["event"], EVENT_PIPELINE_SUCCEEDED);
    assert!(body.get("cert_apply_skipped").is_none(), "{body}");
}

/// 实际更新成功的负载：不含 cert_apply_skipped，部署详情不含路径。
#[tokio::test]
async fn payload_has_no_paths_and_no_skip_flag_when_renewed() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let channel_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[channel_id]).await;

    let run_id = insert_history(&db, pipeline_id, "cron").await;
    insert_log_output(
        &db,
        run_id,
        0,
        serde_json::json!({
            "cert_apply": {
                "skipped_not_due": false,
                "renew_before_days": 30,
            }
        }),
    )
    .await;
    insert_log_output(
        &db,
        run_id,
        1,
        serde_json::json!({
            "paths": ["/etc/ssl/example.com.pem"],
        }),
    )
    .await;

    sink(db).publish(succeeded_event(pipeline_id, run_id)).await;

    let requests = wait_for_requests(&server, 1).await;
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let raw = String::from_utf8_lossy(&requests[0].body);
    assert!(body.get("cert_apply_skipped").is_none(), "{body}");
    // 部署输出的 paths 不再进入通知（cert.deploy 夹具步骤停用，无目标行）。
    assert!(!raw.contains("路径"), "{raw}");
    assert!(body.get("deploy_targets").is_none(), "{body}");
}

/// 全局调度触发（trigger_source=global）的运行成功结束：不发流水线级简讯。
#[tokio::test]
async fn global_trigger_success_does_not_deliver() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let channel_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[channel_id]).await;

    let run_id = insert_history(&db, pipeline_id, "global").await;
    insert_log_output(
        &db,
        run_id,
        0,
        serde_json::json!({
            "cert_apply": {
                "skipped_not_due": false,
                "renew_before_days": 30,
            }
        }),
    )
    .await;

    sink(db).publish(succeeded_event(pipeline_id, run_id)).await;

    assert_no_requests(&server).await;
}

/// 全局调度触发的运行失败结束：流水线级失败简讯同样静默（失败进序列汇总）。
#[tokio::test]
async fn global_trigger_failure_does_not_deliver() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let channel_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let pipeline_id = insert_pipeline(&db, &[channel_id]).await;

    let run_id = insert_history(&db, pipeline_id, "global").await;
    sink(db)
        .publish(failed_event(pipeline_id, run_id, 1, "部署失败"))
        .await;

    assert_no_requests(&server).await;
}

/// deliver_global_summary：渠道为空不投递；配置渠道时投递汇总消息。
#[tokio::test]
async fn global_summary_delivery_respects_channel_config() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let channel_id = insert_credential(&db, &format!("{}/hook", server.uri())).await;
    let cipher = cipher();
    let message = GlobalSummaryMessage::new(
        Utc::now(),
        2,
        1,
        0,
        vec![
            MemberLine {
                pipeline_id: 1,
                name: "ok".to_owned(),
                classification: "renewed".to_owned(),
                reason: None,
            },
            MemberLine {
                pipeline_id: 2,
                name: "renew-failed".to_owned(),
                classification: "renew_failed".to_owned(),
                reason: Some("ACME 挑战失败".to_owned()),
            },
        ],
    );

    // 空渠道：不产生任何请求。
    deliver_global_summary(
        &db,
        &http_client(),
        &std::sync::Arc::new(acmecast_notify::default_registry()),
        &registry(),
        &cipher,
        &[],
        &message,
        None,
        &DeliveryOptions::default(),
    )
    .await;
    assert_no_requests(&server).await;

    // 配置渠道：投递一条，负载含计数与成员明细。
    deliver_global_summary(
        &db,
        &http_client(),
        &std::sync::Arc::new(acmecast_notify::default_registry()),
        &registry(),
        &cipher,
        &[channel_id],
        &message,
        None,
        &DeliveryOptions::default(),
    )
    .await;
    let requests = wait_for_requests(&server, 1).await;
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["event"], "global.schedule.summary");
    assert_eq!(body["counts"]["started"], 2);
    assert_eq!(body["counts"]["renewed"], 1);
    assert_eq!(body["counts"]["renew_failed"], 1);
    assert_eq!(body["counts"]["skipped_not_due"], 1);
    assert_eq!(body["members"][1]["name"], "renew-failed");
    assert_eq!(body["members"][1]["reason"], "ACME 挑战失败");
}
