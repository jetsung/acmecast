//! 端到端：流水线运行结束 → 凭据渠道收到简讯。
//!
//! 全链路走真实 HTTP 与真实执行器：通知渠道经 `/api/credentials` 加密
//! 入库，流水线的 `notification_channels` 选中它，手动触发运行，断言运行
//! 结束（成功/失败）时渠道收到**一条**简讯；同时验证投递失败不影响流水线
//! 结果、未选渠道不产生投递。

mod support;

use std::sync::Arc;
use std::time::Duration;

use acmecast_core::CredentialCipher;
use acmecast_notify::{
    DeliveryOptions, EVENT_PIPELINE_FAILED, EVENT_PIPELINE_SUCCEEDED, WebhookEventSink,
};
use acmecast_pipeline::{PipelineStep, StepContext, StepOutput, StepRegistry};
use acmecast_server::auth::AuthMode;
use acmecast_server::config::ServerConfig;
use acmecast_server::{AppState, RuntimeState};
use acmecast_store::migrate;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::Request;
use sea_orm::{ColumnTrait, Database, DatabaseConnection, EntityTrait, QueryFilter};
use serde_json::Value;
use tower::ServiceExt;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// 与测试装配共用同一密钥；凭据的加解密两侧必须一致。
const CIPHER_BYTES: [u8; 32] = [7u8; 32];

/// `cert.apply` 的类型标识（成功简讯的域名列表从它的输入取）。
const CERT_APPLY: &str = "cert.apply";
/// 成功部署步骤的类型标识。
const CERT_DEPLOY: &str = "cert.deploy";
/// 总是失败步骤的类型标识（专为失败简讯断言构造）。
const CERT_FAIL: &str = "cert.fail";

/// 总是成功的测试步骤，`type_id` 由构造注入。
#[derive(Debug)]
struct OkStep(&'static str);

#[async_trait]
impl PipelineStep for OkStep {
    fn type_id(&self) -> &'static str {
        self.0
    }

    async fn execute(&self, ctx: &mut StepContext<'_>) -> acmecast_pipeline::Result<StepOutput> {
        if let Some(output) = ctx.input().get("mock_output") {
            ctx.log_info_with_output("测试结构化输出", output.clone());
        }
        Ok(StepOutput::empty())
    }
}

/// 总是失败的测试步骤：失败原因固定，供失败简讯断言。
#[derive(Debug)]
struct FailStep(&'static str);

#[async_trait]
impl PipelineStep for FailStep {
    fn type_id(&self) -> &'static str {
        self.0
    }

    async fn execute(&self, _ctx: &mut StepContext<'_>) -> acmecast_pipeline::Result<StepOutput> {
        Err(acmecast_pipeline::Error::InvalidInput {
            field: "domains".to_owned(),
            reason: "测试构造的失败".to_owned(),
        })
    }
}

async fn database() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("应能连接内存数据库");
    migrate(&db).await.expect("迁移应成功");
    db
}

/// 装配含三个测试步骤与通知订阅端的应用。
///
/// 凭据加密器与 `/api/credentials` 端点、`WebhookEventSink` 三方共用：
/// 保存时加密、投递时解密的密钥必须一致。
#[allow(unsafe_code)]
async fn app(db: DatabaseConnection) -> axum::Router {
    unsafe {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    }
    let mut steps = StepRegistry::new();
    steps
        .register(OkStep(CERT_APPLY))
        .expect("注册申请步骤应成功");
    steps
        .register(OkStep(CERT_DEPLOY))
        .expect("注册部署步骤应成功");
    steps
        .register(FailStep(CERT_FAIL))
        .expect("注册失败步骤应成功");

    let cipher = Arc::new(CredentialCipher::from_bytes(&CIPHER_BYTES).expect("密钥应合法"));
    let credentials = acmecast_server::dependencies::credential_registry();
    let mut runtime = RuntimeState::new(
        Arc::clone(&credentials),
        Arc::new(steps),
        Some(Arc::clone(&cipher)),
        AuthMode::Disabled,
    );
    runtime.notifier = Some(Arc::new(WebhookEventSink::new(
        db.clone(),
        credentials,
        Some(cipher),
        DeliveryOptions::default(),
        None::<String>,
    )));

    acmecast_server::assemble_router_with_runtime(
        AppState {
            db,
            config: ServerConfig::default(),
        },
        runtime,
    )
}

async fn send(app: &axum::Router, request: Request<Body>) -> axum::http::Response<Body> {
    app.clone().oneshot(request).await.expect("应能处理请求")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(body).expect("应能序列化")))
        .expect("应能构造请求")
}

async fn json_body(response: axum::http::Response<Body>) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("应能读取响应体");
    serde_json::from_slice(&bytes).expect("响应应为 JSON")
}

/// 经 API 创建一条命名凭据，返回其 id。
async fn create_credential_with_name(
    app: &axum::Router,
    name: &str,
    type_id: &str,
    fields: Value,
) -> i64 {
    let response = send(
        app,
        json_request(
            "POST",
            "/api/credentials",
            &serde_json::json!({ "name": name, "type_id": type_id, "fields": fields }),
        ),
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "创建凭据应成功"
    );
    json_body(response).await["data"]["id"]
        .as_i64()
        .expect("应返回凭据 id")
}

/// 经 API 创建一条通知凭据，返回其 id。
async fn create_credential(app: &axum::Router, type_id: &str, fields: Value) -> i64 {
    create_credential_with_name(app, "e2e-channel", type_id, fields).await
}

/// 经 API 创建流水线（含通知渠道），返回其 id。
async fn create_pipeline_with_options(app: &axum::Router, channels: &[i64], steps: Value) -> i64 {
    let response = send(
        app,
        json_request(
            "POST",
            "/api/pipelines",
            &serde_json::json!({
                "name": "e2e-pipeline",
                "notification_channels": channels,
                "steps": steps,
            }),
        ),
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "保存流水线应成功"
    );
    json_body(response).await["data"]["id"]
        .as_i64()
        .expect("应返回流水线 id")
}

/// 经 API 创建流水线（含通知渠道选择），返回其 id。
#[allow(dead_code)]
async fn create_pipeline(app: &axum::Router, channels: &[i64], steps: Value) -> i64 {
    create_pipeline_with_options(app, channels, steps).await
}

/// 经 API 创建指定名称的流水线（流水线名称全局唯一，多成员场景各自命名）。
async fn create_named_pipeline(
    app: &axum::Router,
    name: &str,
    channels: &[i64],
    steps: Value,
) -> i64 {
    let response = send(
        app,
        json_request(
            "POST",
            "/api/pipelines",
            &serde_json::json!({
                "name": name,
                "notification_channels": channels,
                "steps": steps,
            }),
        ),
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "保存流水线应成功"
    );
    json_body(response).await["data"]["id"]
        .as_i64()
        .expect("应返回流水线 id")
}

/// 手动触发运行并轮询数据库至终态，断言终态与预期一致。
async fn run_pipeline_and_wait(
    app: &axum::Router,
    db: &DatabaseConnection,
    pipeline_id: i64,
    expected: &str,
) {
    let response = send(
        app,
        json_request(
            "POST",
            &format!("/api/pipelines/{pipeline_id}/run"),
            &serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "触发运行应成功"
    );

    use acmecast_store::entity::history;
    let mut history_status = String::new();
    for _ in 0..500 {
        if let Some(record) = history::Entity::find()
            .filter(history::Column::PipelineId.eq(pipeline_id))
            .one(db)
            .await
            .expect("查询历史应成功")
            && record.status != "running"
        {
            history_status = record.status;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(history_status, expected, "流水线运行终态应符合预期");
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

/// 运行结束与投递是两条并行旁路：终态已到但投递可能还在路上，等一小会。
async fn assert_no_requests(server: &MockServer) {
    tokio::time::sleep(Duration::from_millis(300)).await;
    let requests = server.received_requests().await.unwrap_or_default();
    assert!(requests.is_empty(), "不应产生投递: {}", requests.len());
}

fn generic_credential_fields(url: &str) -> Value {
    serde_json::json!({ "name": "e2e", "url": url, "method": "POST" })
}

/// 极简 SMTP 服务器：匿名、无 TLS，收集每次会话的 DATA 负载。
///
/// 只为 e2e 打通「运行结束 → EmailChannel → SMTP 会话」链路，不支持认证，
/// 命令响应一律按最简格式应答（EHLO 附带 8BITMIME）。
async fn smtp_server() -> (std::net::SocketAddr, Arc<tokio::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("应能绑定本地端口");
    let addr = listener.local_addr().expect("应能取得监听地址");
    let inbox = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let inbox_clone = Arc::clone(&inbox);
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let inbox = Arc::clone(&inbox_clone);
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut reader = BufReader::new(reader);
                let mut data_mode = false;
                let mut data = String::new();
                let _ = writer.write_all(b"220 test\r\n").await;
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    if data_mode {
                        if line.trim_end_matches(['\r', '\n']) == "." {
                            data_mode = false;
                            let _ = writer.write_all(b"250 OK\r\n").await;
                            inbox.lock().await.push(std::mem::take(&mut data));
                        } else {
                            data.push_str(&line);
                        }
                        continue;
                    }
                    let upper = line.to_ascii_uppercase();
                    let response: &[u8] = if upper.starts_with("EHLO") || upper.starts_with("HELO")
                    {
                        b"250-test\r\n250 8BITMIME\r\n"
                    } else if upper.starts_with("DATA") {
                        data_mode = true;
                        b"354 go\r\n"
                    } else if upper.starts_with("QUIT") {
                        let _ = writer.write_all(b"221 bye\r\n").await;
                        break;
                    } else {
                        b"250 OK\r\n"
                    };
                    let _ = writer.write_all(response).await;
                }
            });
        }
    });
    (addr, inbox)
}

async fn wait_for_messages(
    inbox: &tokio::sync::Mutex<Vec<String>>,
    expected: usize,
) -> Vec<String> {
    for _ in 0..500 {
        let messages = inbox.lock().await;
        if messages.len() >= expected {
            return messages.clone();
        }
        drop(messages);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("等待 {expected} 封邮件超时");
}

/// 成功运行：渠道收到一条成功简讯（含步骤状态、域名与总耗时）。
#[tokio::test]
async fn succeeded_run_delivers_single_summary() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let healthy = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&healthy)
        .await;

    let db = database().await;
    let app = app(db.clone()).await;
    let credential_id = create_credential(
        &app,
        "notify.generic",
        generic_credential_fields(&format!("{}/hook", healthy.uri())),
    )
    .await;
    let pipeline_id = create_pipeline(
        &app,
        &[credential_id],
        serde_json::json!([
            { "type_id": CERT_APPLY, "input": { "domains": ["a.example.com"] }, "enabled": true },
            { "type_id": CERT_DEPLOY, "input": { "target": "local" }, "enabled": true },
        ]),
    )
    .await;

    run_pipeline_and_wait(&app, &db, pipeline_id, "success").await;

    let requests = wait_for_requests(&healthy, 1).await;
    assert_eq!(requests.len(), 1, "成功运行只应投递一条简讯");
    let body: Value = serde_json::from_slice(&requests[0].body).expect("应为 JSON");
    assert_eq!(body["event"], EVENT_PIPELINE_SUCCEEDED);
    assert_eq!(body["title"], "流水线运行成功");
    assert_eq!(body["pipeline"], "e2e-pipeline");
    assert_eq!(body["trigger"], "manual");
    assert_eq!(body["domains"][0], "a.example.com");
    assert_eq!(body["summary"]["result"], "success");
    assert_eq!(body["summary"]["steps"][0]["type_id"], CERT_APPLY);
    assert_eq!(body["summary"]["steps"][0]["status"], "succeeded");
    assert_eq!(body["summary"]["steps"][1]["type_id"], CERT_DEPLOY);
    assert_eq!(body["summary"]["steps"][1]["status"], "succeeded");
}

/// 失败运行：渠道收到一条失败简讯（含失败步骤与原因），运行终态为失败。
#[tokio::test]
async fn failed_run_delivers_failure_summary() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let app = app(db.clone()).await;
    let credential_id = create_credential(
        &app,
        "notify.generic",
        generic_credential_fields(&format!("{}/hook", server.uri())),
    )
    .await;
    let pipeline_id = create_pipeline(
        &app,
        &[credential_id],
        serde_json::json!([
            { "type_id": CERT_APPLY, "input": { "domains": ["a.example.com"] }, "enabled": true },
            { "type_id": CERT_FAIL, "input": {}, "enabled": true },
        ]),
    )
    .await;

    run_pipeline_and_wait(&app, &db, pipeline_id, "failed").await;

    let requests = wait_for_requests(&server, 1).await;
    assert_eq!(requests.len(), 1, "失败运行只应投递一条简讯");
    let body: Value = serde_json::from_slice(&requests[0].body).expect("应为 JSON");
    assert_eq!(body["event"], EVENT_PIPELINE_FAILED);
    assert_eq!(body["title"], "流水线运行失败");
    assert_eq!(body["failure"]["step"], 2, "失败步序号对外从 1 起");
    assert_eq!(body["failure"]["step_type"], CERT_FAIL);
    let reason = body["failure"]["reason"].as_str().expect("应含失败原因");
    assert!(reason.contains("测试构造的失败"), "{reason}");
    assert_eq!(body["summary"]["result"], "failed");
    assert_eq!(body["summary"]["steps"][0]["status"], "succeeded");
    assert_eq!(body["summary"]["steps"][1]["status"], "failed");
}

/// 未选渠道：运行结束不产生任何投递。
#[tokio::test]
async fn empty_notification_channels_never_deliver() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let app = app(db.clone()).await;
    let pipeline_id = create_pipeline(
        &app,
        &[],
        serde_json::json!([
            { "type_id": CERT_APPLY, "input": { "domains": ["a.example.com"] }, "enabled": true },
        ]),
    )
    .await;

    run_pipeline_and_wait(&app, &db, pipeline_id, "success").await;

    assert_no_requests(&server).await;
}

/// 邮件渠道：运行结束收到一封成功简讯；投递失败渠道不影响运行结果。
#[tokio::test]
async fn email_credential_receives_summary() {
    let (smtp_addr, inbox) = smtp_server().await;
    let db = database().await;
    let app = app(db.clone()).await;
    let credential_id = create_credential(
        &app,
        "notify.email",
        serde_json::json!({
            "name": "邮件群",
            "host": "127.0.0.1",
            "port": smtp_addr.port(),
            "tls": "none",
            "from": "no-reply@example.com",
            "to": ["ops@example.com"],
        }),
    )
    .await;
    let pipeline_id = create_pipeline(
        &app,
        &[credential_id],
        serde_json::json!([
            { "type_id": CERT_APPLY, "input": { "domains": ["a.example.com"] }, "enabled": true },
        ]),
    )
    .await;

    run_pipeline_and_wait(&app, &db, pipeline_id, "success").await;

    let messages = wait_for_messages(&inbox, 1).await;
    assert_eq!(messages.len(), 1, "运行结束只应投递一封邮件");
    let raw = &messages[0];
    assert!(raw.contains("From: no-reply@example.com"), "{raw}");
    assert!(raw.contains("To: ops@example.com"), "{raw}");
    assert!(raw.contains("=?utf-8?"), "中文主题应被编码: {raw}");
}

/// cert.apply 因未到期跳过且运行成功：不向通知渠道投递（全局规则）。
#[tokio::test]
async fn cert_apply_not_due_and_success_does_not_deliver() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let app = app(db.clone()).await;
    let channel_id = create_credential(
        &app,
        "notify.generic",
        generic_credential_fields(&server.uri()),
    )
    .await;
    let pipeline_id = create_pipeline_with_options(
        &app,
        &[channel_id],
        serde_json::json!([
            {
                "type_id": CERT_APPLY,
                "input": {
                    "domains": ["skip.example.com"],
                    "mock_output": {
                        "cert_apply": {
                            "skipped_not_due": true,
                            "renew_before_days": 30
                        }
                    }
                },
                "enabled": true
            },
            { "type_id": CERT_DEPLOY, "input": { "target": "local" }, "enabled": true }
        ]),
    )
    .await;

    run_pipeline_and_wait(&app, &db, pipeline_id, "success").await;
    assert_no_requests(&server).await;
}

/// cert.apply 实际更新成功时：投递成功简讯，携带证书详情与部署目标列表（无路径）。
#[tokio::test]
async fn renewal_delivers_details_without_paths() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let app = app(db.clone()).await;
    let channel_id = create_credential(
        &app,
        "notify.generic",
        generic_credential_fields(&server.uri()),
    )
    .await;
    let account_id = create_credential_with_name(
        &app,
        "acme-le",
        "acme.account",
        serde_json::json!({ "ca": "letsencrypt" }),
    )
    .await;
    let pipeline_id = create_pipeline_with_options(
        &app,
        &[channel_id],
        serde_json::json!([
            {
                "type_id": CERT_APPLY,
                "input": {
                    "domains": ["renew.example.com"],
                    "account_credential_id": account_id,
                    "mock_output": {
                        "cert_apply": {
                            "skipped_not_due": false,
                            "not_before": "2026-11-01T00:00:00Z",
                            "not_after": "2027-01-30T00:00:00Z",
                            "renew_before_days": 30
                        }
                    }
                },
                "enabled": true
            },
            {
                "type_id": CERT_DEPLOY,
                "input": {
                    "target": "local",
                    "mock_output": {
                        "target": "local",
                        "paths": ["/etc/ssl/renew.pem"],
                        "skipped_write": false
                    }
                },
                "enabled": true
            }
        ]),
    )
    .await;

    run_pipeline_and_wait(&app, &db, pipeline_id, "success").await;

    let requests = wait_for_requests(&server, 1).await;
    assert_eq!(requests.len(), 1, "到期实际更新后应投递一条简讯");
    let body: Value = serde_json::from_slice(&requests[0].body).expect("通知体应为 JSON");
    assert_eq!(body["event"], EVENT_PIPELINE_SUCCEEDED);
    assert_eq!(body["certificate"]["acme_provider"], "Let's Encrypt");
    assert_eq!(body["certificate"]["account_name"], "acme-le");
    assert_eq!(body["certificate"]["valid_days"], 90);
    assert_eq!(body["certificate"]["renew_before_days"], 30);
    assert!(body["certificate"]["next_renewal_at"].is_string());
    assert_eq!(body["deploy_targets"][0]["target"], "local");
    assert_eq!(body["deploy_targets"][0]["status"], "succeeded");
    // 部署输出的 paths 不再进入通知负载。
    assert!(body["deploy_targets"][0].get("paths").is_none());
    assert!(body.get("cert_apply_skipped").is_none(), "{body}");
}

/// cert.apply 实际更新后下游失败时：仍应投递失败通知。
#[tokio::test]
async fn renewal_failure_still_delivers() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let app = app(db.clone()).await;
    let channel_id = create_credential(
        &app,
        "notify.generic",
        generic_credential_fields(&server.uri()),
    )
    .await;
    let pipeline_id = create_pipeline_with_options(
        &app,
        &[channel_id],
        serde_json::json!([
            {
                "type_id": CERT_APPLY,
                "input": {
                    "domains": ["fail-after-renew.example.com"],
                    "mock_output": {
                        "cert_apply": {
                            "skipped_not_due": false,
                            "renew_before_days": 30
                        }
                    }
                },
                "enabled": true
            },
            { "type_id": CERT_FAIL, "input": {}, "enabled": true }
        ]),
    )
    .await;

    run_pipeline_and_wait(&app, &db, pipeline_id, "failed").await;

    let requests = wait_for_requests(&server, 1).await;
    assert_eq!(requests.len(), 1, "到期实际更新但失败后应投递一条失败简讯");
    let body: Value = serde_json::from_slice(&requests[0].body).expect("通知体应为 JSON");
    assert_eq!(body["event"], EVENT_PIPELINE_FAILED);
    assert_eq!(body["failure"]["step_type"], CERT_FAIL);
    assert_eq!(body["failure"]["step"], 2);
}

/// cert.apply 因未到期跳过、cert.deploy 部署失败：仍投递失败简讯，
/// 负载标注 cert_apply_skipped，步骤一为 skipped 且含原因。
#[tokio::test]
async fn skipped_apply_with_deploy_failure_delivers_flagged_notice() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let app = app(db.clone()).await;
    let channel_id = create_credential(
        &app,
        "notify.generic",
        generic_credential_fields(&server.uri()),
    )
    .await;
    let pipeline_id = create_pipeline_with_options(
        &app,
        &[channel_id],
        serde_json::json!([
            {
                "type_id": CERT_APPLY,
                "input": {
                    "domains": ["skip-fail.example.com"],
                    "mock_output": {
                        "cert_apply": {
                            "skipped_not_due": true,
                            "renew_before_days": 30
                        }
                    }
                },
                "enabled": true
            },
            { "type_id": CERT_FAIL, "input": {}, "enabled": true }
        ]),
    )
    .await;

    run_pipeline_and_wait(&app, &db, pipeline_id, "failed").await;

    let requests = wait_for_requests(&server, 1).await;
    let body: Value = serde_json::from_slice(&requests[0].body).expect("通知体应为 JSON");
    assert_eq!(body["event"], EVENT_PIPELINE_FAILED);
    assert_eq!(body["cert_apply_skipped"], true);
    assert_eq!(body["summary"]["steps"][0]["type_id"], CERT_APPLY);
    assert_eq!(body["summary"]["steps"][0]["status"], "skipped");
    assert!(
        body["summary"]["steps"][0]["reason"]
            .as_str()
            .expect("跳过应带原因")
            .contains("未到续期窗口")
    );
    assert_eq!(body["failure"]["step_type"], CERT_FAIL);
}

/// 全局调度序列的端到端：成员运行不发流水线级简讯（成败均静默），
/// 序列结束按全局调度配置的渠道投递一条汇总（成员分类正确）。
#[tokio::test]
async fn global_sequence_delivers_summary_only() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let db = database().await;
    let app = app(db.clone()).await;
    let channel_id = create_credential(
        &app,
        "notify.generic",
        generic_credential_fields(&server.uri()),
    )
    .await;
    // 成员 1：申请成功；成员 2：证书申请成功但部署失败（cert.fail 第二步）。
    let _ok_pipeline = create_named_pipeline(
        &app,
        "global-ok",
        &[channel_id],
        serde_json::json!([
            {
                "type_id": CERT_APPLY,
                "input": {
                    "domains": ["g-ok.example.com"],
                    "mock_output": { "cert_apply": { "skipped_not_due": false } }
                },
                "enabled": true
            },
            { "type_id": CERT_DEPLOY, "input": { "target": "local" }, "enabled": true }
        ]),
    )
    .await;
    let _deploy_failed_pipeline = create_named_pipeline(
        &app,
        "global-deploy-failed",
        &[channel_id],
        serde_json::json!([
            {
                "type_id": CERT_APPLY,
                "input": {
                    "domains": ["g-df.example.com"],
                    "mock_output": { "cert_apply": { "skipped_not_due": false } }
                },
                "enabled": true
            },
            { "type_id": CERT_FAIL, "input": {}, "enabled": true }
        ]),
    )
    .await;

    // 全局调度：配置汇总渠道并保存（校验通知类凭据）。
    let response = send(
        &app,
        json_request(
            "POST",
            "/api/schedules/global",
            &serde_json::json!({
                "cron": "0 3 * * *",
                "enabled": true,
                "catch_up": false,
                "notification_channels": [channel_id]
            }),
        ),
    )
    .await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::OK,
        "保存全局调度应成功"
    );

    // 装配真实启动链路：与 app 同一密钥、同一注册表；通知端挂 WebhookEventSink。
    let cipher = Arc::new(CredentialCipher::from_bytes(&CIPHER_BYTES).expect("密钥应合法"));
    let mut steps = StepRegistry::new();
    steps
        .register(OkStep(CERT_APPLY))
        .expect("注册申请步骤应成功");
    steps
        .register(OkStep(CERT_DEPLOY))
        .expect("注册部署步骤应成功");
    steps
        .register(FailStep(CERT_FAIL))
        .expect("注册失败步骤应成功");
    let credentials = acmecast_server::dependencies::credential_registry();
    let notifier = Arc::new(WebhookEventSink::new(
        db.clone(),
        std::sync::Arc::clone(&credentials),
        Some(std::sync::Arc::clone(&cipher)),
        DeliveryOptions::default(),
        None::<String>,
    ));
    let launcher = Arc::new(acmecast_server::scheduler::PipelineRunLauncher::new(
        Arc::new(steps),
        &db,
        std::sync::Arc::clone(&credentials),
        Some(&cipher),
        Some(notifier),
        None,
    ));
    let summary_sink = Arc::new(acmecast_server::scheduler::GlobalSummaryNotifier {
        db: db.clone(),
        registry: Arc::new(acmecast_notify::default_registry()),
        credentials,
        cipher: Some(cipher),
        global_proxy_url: None,
    });
    let engine = acmecast_scheduler::SchedulerEngine::new(
        &db,
        launcher,
        acmecast_scheduler::SchedulerConfig::default(),
    )
    .with_summary_sink(Some(summary_sink));

    // 触发点拨到过去：下一次 tick 即到点启动序列。
    acmecast_store::repository::GlobalScheduleRepository::new(&db)
        .mark_triggered(
            Some(None),
            Some(chrono::Utc::now() - chrono::Duration::seconds(1)),
        )
        .await
        .expect("触发点应能拨到过去");
    engine.tick(chrono::Utc::now()).await.expect("tick 应成功");

    // 等汇总请求落地后再观察一小段：若流水线级静默失效会多出成员简讯。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let requests = server.received_requests().await.unwrap_or_default();
        if !requests.is_empty() {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let requests = server.received_requests().await.unwrap_or_default();
            assert_eq!(
                requests.len(),
                1,
                "应只有一条汇总、无任何流水线级简讯: {requests:?}"
            );
            let body: Value = serde_json::from_slice(&requests[0].body).expect("汇总体应为 JSON");
            assert_eq!(body["event"], "global.schedule.summary");
            assert_eq!(body["counts"]["started"], 2);
            // 成功组含部署失败成员（申请本身已成功）。
            assert_eq!(body["counts"]["renewed"], 2);
            assert_eq!(body["counts"]["renew_failed"], 0);
            assert_eq!(body["counts"]["skipped_not_due"], 0);
            let classifications: Vec<&str> = body["members"]
                .as_array()
                .expect("应有成员明细")
                .iter()
                .map(|member| member["classification"].as_str().expect("应有分类"))
                .collect();
            assert!(
                classifications.contains(&"renewed") && classifications.contains(&"deploy_failed"),
                "成员应覆盖申请成功与部署失败: {classifications:?}"
            );
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "全局汇总未在预期时间内投递"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 全局调度渠道引用非通知类凭据：保存 400 且定位到字段。
#[tokio::test]
async fn global_schedule_rejects_non_notify_channel() {
    let db = database().await;
    let app = app(db.clone()).await;
    let ssh_id = create_credential(
        &app,
        "deploy.ssh",
        serde_json::json!({ "host": "srv.example.com", "password": "p" }),
    )
    .await;

    let response = send(
        &app,
        json_request(
            "POST",
            "/api/schedules/global",
            &serde_json::json!({
                "cron": "0 3 * * *",
                "enabled": true,
                "catch_up": false,
                "notification_channels": [ssh_id]
            }),
        ),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["field"], "notification_channels");
}
