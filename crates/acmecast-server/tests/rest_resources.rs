//! 10.3 REST 资源端点的最小闭环测试。

use acmecast_server::{AppState, RuntimeState, assemble_router_with_runtime};
use acmecast_store::migrate;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use sea_orm::Database;
use tower::ServiceExt;

/// 这些用例只关心资源端点的响应格式，鉴权交给专门的用例覆盖，
/// 这里显式关闭以免每个请求都要先换令牌。
async fn app() -> axum::Router {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("应能连接内存数据库");
    migrate(&db).await.expect("迁移应成功");
    assemble_router_with_runtime(
        AppState {
            db,
            config: acmecast_server::config::ServerConfig::default(),
        },
        RuntimeState::new(
            acmecast_server::dependencies::credential_registry(),
            acmecast_server::dependencies::step_registry(),
            None,
            acmecast_server::auth::AuthMode::Disabled,
        ),
    )
}

async fn json_body(response: axum::response::Response) -> serde_json::Value {
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("应能读取响应体");
    serde_json::from_slice(&bytes).expect("响应应是 JSON")
}

/// 创建一条凭据并返回主键（通知渠道测试需要真实凭据记录做引用校验）。
async fn create_credential(
    app: &axum::Router,
    name: &str,
    type_id: &str,
    fields: serde_json::Value,
) -> i64 {
    let create = Request::post("/api/credentials")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "name": name, "type_id": type_id, "fields": fields }).to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(create).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "凭据应能创建");
    json_body(response).await["data"]["id"]
        .as_i64()
        .expect("应返回凭据 id")
}

#[tokio::test]
async fn pipeline_crud_uses_uniform_data_envelope_and_returns_404() {
    let app = app().await;
    let create = Request::post("/api/pipelines")
        .header("content-type", "application/json")
        .body(Body::from(
            // cert.apply 居首为保存校验所要求；占位步骤跟在其后。
            r#"{"name":"daily renewal","steps":[{"type_id":"cert.apply","input":{"domains":["example.com"],"account_credential_id":1},"enabled":true},{"type_id":"test.step","input":{"value":1}}]}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(create).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let id = body["data"]["id"].as_i64().expect("应返回流水线 id");

    let list = app
        .clone()
        .oneshot(
            Request::get("/api/pipelines?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let list_body = json_body(list).await;
    assert_eq!(list_body["data"]["total"], 1);
    assert_eq!(list_body["data"]["items"][0]["name"], "daily renewal");

    let missing = app
        .oneshot(
            Request::get(format!("/api/pipelines/{}", id + 1))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let missing_body = json_body(missing).await;
    assert_eq!(missing_body["error"]["code"], "not_found");
}

#[tokio::test]
async fn deleting_a_schedule_bound_pipeline_is_rejected_with_409() {
    let app = app().await;
    // 创建两个流水线：一个绑定调度，一个不绑定。
    let mut ids = Vec::new();
    for name in ["bound", "unbound"] {
        let create = Request::post("/api/pipelines")
            .header("content-type", "application/json")
            .body(Body::from(format!(
                // cert.apply 居首为保存校验所要求；占位步骤跟在其后。
                r#"{{"name":"{name}","steps":[{{"type_id":"cert.apply","input":{{"domains":["example.com"],"account_credential_id":1}},"enabled":true}},{{"type_id":"test.step","input":{{"value":1}}}}]}}"#
            )))
            .unwrap();
        let response = app.clone().oneshot(create).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        ids.push(body["data"]["id"].as_i64().expect("应返回流水线 id"));
    }
    let (bound_id, unbound_id) = (ids[0], ids[1]);

    // 给第一个流水线绑定调度。
    let bind = Request::post("/api/schedules")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"pipeline_id":{bound_id},"cron":"0 3 * * *","enabled":true,"catch_up":false,"renewal_domains":null}}"#
        )))
        .unwrap();
    let response = app.clone().oneshot(bind).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "调度应能保存");

    // 已绑定时删除被拒：409 + schedule_bound + 中文消息。
    let blocked = app
        .clone()
        .oneshot(
            Request::delete(format!("/api/pipelines/{bound_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::CONFLICT);
    let blocked_body = json_body(blocked).await;
    assert_eq!(blocked_body["error"]["code"], "schedule_bound");
    assert!(
        blocked_body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("该流水线已被调度绑定"),
        "应返回可诊断的中文提示"
    );

    // 无绑定时删除成功。
    let ok = app
        .clone()
        .oneshot(
            Request::delete(format!("/api/pipelines/{unbound_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    // 已不存在的流水线删除返回 404。
    let gone = app
        .oneshot(
            Request::delete(format!("/api/pipelines/{unbound_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(gone).await["error"]["code"], "not_found");
}

#[tokio::test]
async fn malformed_json_returns_uniform_validation_error() {
    let app = app().await;
    let response = app
        .oneshot(
            Request::post("/api/pipelines")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"broken","steps":}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "invalid_json");
}

/// 带加密密钥的运行装配：凭据端点没有 cipher 会直接报配置错误。
async fn app_with_cipher() -> axum::Router {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("应能连接内存数据库");
    migrate(&db).await.expect("迁移应成功");
    let cipher = acmecast_core::CredentialCipher::from_bytes(&[7u8; 32]).expect("密钥应合法");
    assemble_router_with_runtime(
        AppState {
            db,
            config: acmecast_server::config::ServerConfig::default(),
        },
        RuntimeState::new(
            acmecast_server::dependencies::credential_registry(),
            acmecast_server::dependencies::step_registry(),
            Some(std::sync::Arc::new(cipher)),
            acmecast_server::auth::AuthMode::Disabled,
        ),
    )
}

#[tokio::test]
async fn credential_detail_returns_decrypted_fields_for_editing() {
    // spec（2.4）：编辑弹窗要回填本条记录的现值——PUT 是整体替换语义，
    // GET 详情若不带字段，用户一保存就会把密钥清成空。
    let app = app_with_cipher().await;
    let create = Request::post("/api/credentials")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"cf","type_id":"cloud.cloudflare","fields":{"api_token":"  secret-tok  "}}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(create).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let id = body["data"]["id"].as_i64().expect("应返回凭据 id");
    // 列表项不带字段值。
    assert!(body["data"].get("fields").is_none());

    let detail = app
        .clone()
        .oneshot(
            Request::get(format!("/api/credentials/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_body = json_body(detail).await;
    assert_eq!(detail_body["data"]["name"], "cf");
    assert_eq!(detail_body["data"]["type_id"], "cloud.cloudflare");
    assert_eq!(
        detail_body["data"]["fields"]["api_token"].as_str(),
        Some("secret-tok"),
        "详情应带回保存时已去空白的字段值"
    );

    // 列表依旧不外泄字段值。
    let list = app
        .oneshot(
            Request::get("/api/credentials?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list_body = json_body(list).await;
    assert!(list_body["data"]["items"][0].get("fields").is_none());
}

#[tokio::test]
async fn credential_remark_round_trips_through_api() {
    // 备注非敏感、列表与详情都要返回；创建不携带时缺省为空，更新可改写。
    let app = app_with_cipher().await;

    // 创建携带备注。
    let create = Request::post("/api/credentials")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"cf","type_id":"cloud.cloudflare","fields":{"api_token":"tok"},"remark":"生产 DNS"}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(create).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let id = body["data"]["id"].as_i64().expect("应返回凭据 id");
    assert_eq!(body["data"]["remark"], "生产 DNS");

    // 详情返回备注。
    let detail = app
        .clone()
        .oneshot(
            Request::get(format!("/api/credentials/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let detail_body = json_body(detail).await;
    assert_eq!(detail_body["data"]["remark"], "生产 DNS");

    // 列表返回备注。
    let list = app
        .clone()
        .oneshot(
            Request::get("/api/credentials?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list_body = json_body(list).await;
    assert_eq!(list_body["data"]["items"][0]["remark"], "生产 DNS");

    // 创建不携带 remark：缺省为空串。
    let create_no_remark = Request::post("/api/credentials")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"no-remark","type_id":"cloud.cloudflare","fields":{"api_token":"tok2"}}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(create_no_remark).await.unwrap();
    let body = json_body(response).await;
    assert_eq!(body["data"]["remark"], "");

    // 更新可改写备注。
    let update = Request::put(format!("/api/credentials/{id}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"cf","type_id":"cloud.cloudflare","fields":{"api_token":"tok"},"remark":"测试 DNS"}"#,
        ))
        .unwrap();
    let response = app.oneshot(update).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["data"]["remark"], "测试 DNS");
}

#[tokio::test]
async fn credential_list_returns_proxy_mode_from_plaintext_column() {
    // spec（凭据列表返回代理模式）：列表/详情响应携带 `proxy_mode`，
    // 由保存请求的 `fields.proxy_mode` 归一化写入明文列；旧 `proxy_url`
    // 有值而无 `proxy_mode` 视为 `custom`，两者均缺视为 `direct`。
    // 列表不触解密，也不得外泄 `proxy_url` 值。
    let app = app_with_cipher().await;

    // inherit：显式携带 proxy_mode。
    let create_inherit = Request::post("/api/credentials")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"cf-inherit","type_id":"cloud.cloudflare","fields":{"api_token":"tok","proxy_mode":"inherit"}}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(create_inherit).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["data"]["proxy_mode"], "inherit");

    // custom：不传 proxy_mode 但传 proxy_url（存量旧口径）。
    let create_legacy_custom = Request::post("/api/credentials")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"cf-legacy","type_id":"cloud.cloudflare","fields":{"api_token":"tok","proxy_url":"socks5://127.0.0.1:7890"}}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(create_legacy_custom).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let legacy_id = body["data"]["id"].as_i64().expect("应返回凭据 id");
    assert_eq!(body["data"]["proxy_mode"], "custom");

    // direct：两者均缺。
    let create_direct = Request::post("/api/credentials")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"cf-direct","type_id":"cloud.cloudflare","fields":{"api_token":"tok"}}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(create_direct).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["data"]["proxy_mode"], "direct");

    // 列表按各记录返回归一化结果，且不外泄 proxy_url。
    let list = app
        .clone()
        .oneshot(
            Request::get("/api/credentials?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list_body = json_body(list).await;
    let items = list_body["data"]["items"].as_array().expect("应有列表项");
    let mode_of = |name: &str| {
        items
            .iter()
            .find(|item| item["name"] == name)
            .map(|item| item["proxy_mode"].clone())
            .unwrap_or_else(|| panic!("列表应含 {name}"))
    };
    assert_eq!(mode_of("cf-inherit"), "inherit");
    assert_eq!(mode_of("cf-legacy"), "custom");
    assert_eq!(mode_of("cf-direct"), "direct");
    for item in items {
        assert!(
            item.get("proxy_url").is_none(),
            "列表响应不得外泄 proxy_url: {item}"
        );
    }

    // 详情同样返回该字段（读明文列，不重复解析加密字段）。
    let detail = app
        .oneshot(
            Request::get(format!("/api/credentials/{legacy_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let detail_body = json_body(detail).await;
    assert_eq!(detail_body["data"]["proxy_mode"], "custom");
    assert_eq!(
        detail_body["data"]["fields"]["proxy_url"], "socks5://127.0.0.1:7890",
        "详情仍解密返回 proxy_url（编辑回填）"
    );
}

#[tokio::test]
async fn credential_proxy_mode_updates_reflect_in_list() {
    // spec：将凭据从 direct 更新为 custom（含 proxy_url）后，列表返回 custom。
    let app = app_with_cipher().await;
    let create = Request::post("/api/credentials")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"cf","type_id":"cloud.cloudflare","fields":{"api_token":"tok"}}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(create).await.unwrap();
    let id = json_body(response).await["data"]["id"]
        .as_i64()
        .expect("应返回凭据 id");
    let list = app
        .clone()
        .oneshot(
            Request::get("/api/credentials?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        json_body(list).await["data"]["items"][0]["proxy_mode"],
        "direct"
    );

    let update = Request::put(format!("/api/credentials/{id}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"cf","type_id":"cloud.cloudflare","fields":{"api_token":"tok","proxy_mode":"custom","proxy_url":"http://127.0.0.1:8080"}}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(update).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["data"]["proxy_mode"], "custom");

    let list = app
        .oneshot(
            Request::get("/api/credentials?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        json_body(list).await["data"]["items"][0]["proxy_mode"],
        "custom"
    );
}

#[tokio::test]
async fn credential_list_filters_by_type_and_proxy_mode() {
    // 凭据写入需要加密密钥（fields 加密落库），用带 cipher 的装配。
    let app = app_with_cipher().await;
    // 三条凭据覆盖两种类型与三种代理模式。
    create_credential(
        &app,
        "cf-a",
        "cloud.cloudflare",
        serde_json::json!({ "api_token": "tok-a" }), // direct
    )
    .await;
    create_credential(
        &app,
        "cf-b",
        "cloud.cloudflare",
        serde_json::json!({ "api_token": "tok-b", "proxy_mode": "inherit" }),
    )
    .await;
    create_credential(
        &app,
        "acme-a",
        "acme.account",
        serde_json::json!({ "ca": "letsencrypt" }),
    )
    .await;

    let list = |query: &str| {
        let app = app.clone();
        let path = format!("/api/credentials{query}");
        async move {
            let response = app
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            json_body(response).await
        }
    };

    // 按类型过滤：只命中 acme.account。
    let body = list("?type_id=acme.account").await;
    let items = body["data"]["items"].as_array().expect("应为数组");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "acme-a");
    assert_eq!(body["data"]["total"], 1);

    // 按代理模式过滤：inherit 只命中一条。
    let body = list("?proxy_mode=inherit").await;
    let items = body["data"]["items"].as_array().expect("应为数组");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "cf-b");

    // 按代理模式过滤：direct 命中 acme 账号（无代理字段 → direct）。
    let body = list("?proxy_mode=direct").await;
    let items = body["data"]["items"].as_array().expect("应为数组");
    assert_eq!(items.len(), 2);
    let names: Vec<&str> = items
        .iter()
        .map(|item| item["name"].as_str().expect("应有名称"))
        .collect();
    assert!(names.contains(&"cf-a") && names.contains(&"acme-a"));

    // 组合过滤：类型 + 代理模式。
    let body = list("?type_id=cloud.cloudflare&proxy_mode=direct").await;
    let items = body["data"]["items"].as_array().expect("应为数组");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "cf-a");

    // 名称子串过滤（既有能力一并覆盖）。
    let body = list("?name=cf").await;
    assert_eq!(body["data"]["total"], 2);

    // 无匹配组合返回空页而非错误。
    let body = list("?type_id=deploy.ssh&proxy_mode=custom").await;
    assert_eq!(body["data"]["total"], 0);
    assert!(
        body["data"]["items"]
            .as_array()
            .expect("应为数组")
            .is_empty()
    );
}

#[tokio::test]
async fn history_list_and_detail_return_pipeline_domains() {
    use acmecast_pipeline::{HistoryRecord, StepLogLevel, StepLogRecord};
    use acmecast_store::entity::history;

    use chrono::Utc;

    // 共享同一内存库：先建流水线再落历史，历史外键指向真实流水线。
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("应能连接内存数据库");
    acmecast_store::migrate(&db).await.expect("迁移应成功");
    let app = assemble_router_with_runtime(
        AppState {
            db: db.clone(),
            config: acmecast_server::config::ServerConfig::default(),
        },
        RuntimeState::new(
            acmecast_server::dependencies::credential_registry(),
            acmecast_server::dependencies::step_registry(),
            None,
            acmecast_server::auth::AuthMode::Disabled,
        ),
    );

    // 两条流水线：一条带通配域名（保存归一化会补裸域），一条无有效域名。
    let create_pipeline = |name: &str, input: &str| {
        let app = app.clone();
        let body = format!(
            r#"{{"name":"{name}","steps":[{{"type_id":"cert.apply","input":{input},"enabled":true}}]}}"#
        );
        async move {
            let response = app
                .oneshot(
                    Request::post("/api/pipelines")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            json_body(response).await["data"]["id"]
                .as_i64()
                .expect("应返回流水线 id")
        }
    };
    let with_domains_id = create_pipeline("with-domains", r#"{"domains":["*.example.com"]}"#).await;
    let without_domains_id = create_pipeline("without-domains", "{}").await;

    let repo = acmecast_pipeline::HistoryRepository::new(&db);
    let record = |pipeline_id: i64, message: &str| HistoryRecord {
        pipeline_id,
        trigger_source: acmecast_store::entity::pipeline::TriggerSource::Manual,
        status: history::RunStatus::Success,
        started_at: Utc::now(),
        finished_at: Some(Utc::now()),
        error_message: None,
        logs: vec![StepLogRecord {
            step_index: 0,
            level: StepLogLevel::Info,
            message: message.to_owned(),
            created_at: Utc::now(),
            output: None,
        }],
    };
    let _with_history_id = repo
        .record(record(with_domains_id, "带域名运行"))
        .await
        .expect("应能落库带域名流水线的历史");
    let without_history_id = repo
        .record(record(without_domains_id, "无域名运行"))
        .await
        .expect("应能落库无域名流水线的历史");

    // 列表：每条历史带各自流水线的域名集合。
    let list = app
        .clone()
        .oneshot(
            Request::get("/api/histories?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let body = json_body(list).await;
    let items = body["data"]["items"].as_array().expect("应为数组");
    assert_eq!(items.len(), 2);
    for item in items {
        let expected: Vec<serde_json::Value> = if item["pipeline_id"] == with_domains_id {
            vec![
                serde_json::json!("*.example.com"),
                serde_json::json!("example.com"),
            ]
        } else {
            Vec::new()
        };
        assert_eq!(
            item["domains"].as_array().expect("domains 应为数组"),
            &expected,
            "历史 {} 应携带所属流水线的域名",
            item["id"]
        );
    }

    // 详情：同样带域名。
    let detail = app
        .oneshot(
            Request::get(format!("/api/histories/{without_history_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_body = json_body(detail).await;
    assert_eq!(
        detail_body["data"]["domains"].as_array().expect("应为数组"),
        &Vec::<serde_json::Value>::new(),
        "无有效域名流水线的历史 domains 应为空数组"
    );
}

#[tokio::test]
async fn history_logs_expose_structured_output_with_tencent_cert_ids() {
    use acmecast_pipeline::{HistoryRecord, StepLogLevel, StepLogRecord};
    use acmecast_store::entity::history;

    use chrono::Utc;
    use sea_orm::ActiveModelTrait;

    let db = Database::connect("sqlite::memory:")
        .await
        .expect("应能连接内存数据库");
    acmecast_store::migrate(&db).await.expect("迁移应成功");

    // 先创建一条流水线以满足 history.pipeline_id 外键。
    let pipeline_id = {
        let app = assemble_router_with_runtime(
            AppState {
                db: db.clone(),
                config: acmecast_server::config::ServerConfig::default(),
            },
            RuntimeState::new(
                acmecast_server::dependencies::credential_registry(),
                acmecast_server::dependencies::step_registry(),
                None,
                acmecast_server::auth::AuthMode::Disabled,
            ),
        );
        let response = app
            .oneshot(
                Request::post("/api/pipelines")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        // cert.apply 居首为保存校验所要求；占位步骤跟在其后。
                        r#"{"name":"tencent-echo","steps":[{"type_id":"cert.apply","input":{"domains":["example.com"],"account_credential_id":1},"enabled":true},{"type_id":"test.echo","input":{}}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        body["data"]["id"].as_i64().expect("应返回流水线 id")
    };

    let with_output_id: i64 = {
        let record = HistoryRecord {
            pipeline_id,
            trigger_source: acmecast_store::entity::pipeline::TriggerSource::Manual,
            status: history::RunStatus::Success,
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
            error_message: None,
            logs: vec![StepLogRecord {
                step_index: 1,
                level: StepLogLevel::Info,
                message: "腾讯云 SSL 部署结果".into(),
                created_at: Utc::now(),
                output: Some(serde_json::json!({
                    "cert_ids": ["cert-abc123", "cert-xyz"],
                    "skipped_write": false,
                })),
            }],
        };
        acmecast_pipeline::HistoryRepository::new(&db)
            .record(record)
            .await
            .expect("应能落库带 output 的历史")
    };

    let without_output_id: i64 = history::ActiveModel {
        pipeline_id: sea_orm::Set(pipeline_id),
        trigger_source: sea_orm::Set(
            acmecast_store::entity::pipeline::TriggerSource::Manual
                .as_str()
                .to_owned(),
        ),
        status: sea_orm::Set(history::RunStatus::Success.as_str().to_owned()),
        started_at: sea_orm::Set(Utc::now()),
        finished_at: sea_orm::Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("应能插入无日志的历史")
    .id;

    let app = assemble_router_with_runtime(
        AppState {
            db: db.clone(),
            config: acmecast_server::config::ServerConfig::default(),
        },
        RuntimeState::new(
            acmecast_server::dependencies::credential_registry(),
            acmecast_server::dependencies::step_registry(),
            None,
            acmecast_server::auth::AuthMode::Disabled,
        ),
    );

    // 带 output 的日志：API 原样透出 cert_ids 与 skipped_write。
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/api/histories/{with_output_id}/logs"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let logs = body["data"].as_array().expect("data 应为数组");
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["output"]["cert_ids"][0], "cert-abc123");
    assert_eq!(logs[0]["output"]["cert_ids"][1], "cert-xyz");
    assert_eq!(logs[0]["output"]["skipped_write"], false);

    // 无 output 的历史：logs 为空数组，接口仍 200。
    let response = app
        .oneshot(
            Request::get(format!("/api/histories/{without_output_id}/logs"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn pipeline_list_defaults_to_id_desc() {
    let app = app().await;
    // 创建 3 条流水线，验证默认按 ID 降序返回。
    let mut ids = Vec::new();
    for name in ["alpha", "beta", "gamma"] {
        let create = Request::post("/api/pipelines")
            .header("content-type", "application/json")
            .body(Body::from(format!(
                // cert.apply 居首为保存校验所要求；占位步骤跟在其后。
                r#"{{"name":"{name}","steps":[{{"type_id":"cert.apply","input":{{"domains":["example.com"],"account_credential_id":1}},"enabled":true}},{{"type_id":"test.step","input":{{"value":1}}}}]}}"#
            )))
            .unwrap();
        let response = app.clone().oneshot(create).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        ids.push(body["data"]["id"].as_i64().expect("应返回流水线 id"));
    }

    // 不传 sort，验证默认按 ID 降序。
    let list = app
        .oneshot(
            Request::get("/api/pipelines?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let list_body = json_body(list).await;
    assert_eq!(list_body["data"]["total"], 3);
    let items = list_body["data"]["items"].as_array().expect("应有 items");
    let returned_ids: Vec<i64> = items
        .iter()
        .map(|item| item["id"].as_i64().expect("应有 id"))
        .collect();
    // 降序：最后创建的在最前。
    assert_eq!(
        returned_ids,
        vec![ids[2], ids[1], ids[0]],
        "默认应按 ID 降序"
    );
}

#[tokio::test]
async fn pipeline_notification_channels_round_trip_and_validate() {
    // spec（pipeline-notification）：创建/更新透传 notification_channels 并原样
    // 回显；引用非通知类或不存在的凭据在保存时拒绝；缺省为空数组。
    let app = app_with_cipher().await;

    let feishu = create_credential(
        &app,
        "飞书群",
        "notify.feishu",
        serde_json::json!({
            "name": "飞书群",
            "url": "https://open.feishu.cn/hook",
            "secret": "s",
        }),
    )
    .await;
    let email = create_credential(
        &app,
        "运维邮件",
        "notify.email",
        serde_json::json!({
            "name": "运维邮件",
            "host": "smtp.example.com",
            "from": "ops@example.com",
            "to": ["oncall@example.com"],
        }),
    )
    .await;
    let ssh = create_credential(
        &app,
        "ssh 档案",
        "deploy.ssh",
        serde_json::json!({ "host": "srv.example.com", "password": "p" }),
    )
    .await;

    let pipeline_body = |name: &str, channels: serde_json::Value| {
        serde_json::json!({
            "name": name,
            "notification_channels": channels,
            // 保存校验要求 cert.apply 必存且居首；占位步骤跟在其后。
            "steps": [
                { "type_id": "cert.apply", "input": { "domains": ["example.com"], "account_credential_id": 1 }, "enabled": true },
                { "type_id": "test.step", "input": { "value": 1 }, "enabled": true }
            ],
        })
        .to_string()
    };

    // 缺省不传：空数组。
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/pipelines")
                .header("content-type", "application/json")
                .body(Body::from(
                    // cert.apply 居首为保存校验所要求；占位步骤跟在其后。
                    r#"{"name":"无通知","steps":[{"type_id":"cert.apply","input":{"domains":["example.com"],"account_credential_id":1},"enabled":true},{"type_id":"test.step","input":{}}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(
        body["data"]["notification_channels"],
        serde_json::json!([]),
        "缺省应为空数组"
    );

    // 携带两个通知渠道：详情与列表都原样回显。
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/pipelines")
                .header("content-type", "application/json")
                .body(Body::from(pipeline_body(
                    "带通知",
                    serde_json::json!([feishu, email]),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let id = body["data"]["id"].as_i64().expect("应返回流水线 id");
    assert_eq!(
        body["data"]["notification_channels"],
        serde_json::json!([feishu, email])
    );

    let detail = app
        .clone()
        .oneshot(
            Request::get(format!("/api/pipelines/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let detail_body = json_body(detail).await;
    assert_eq!(
        detail_body["data"]["notification_channels"],
        serde_json::json!([feishu, email])
    );

    let list = app
        .clone()
        .oneshot(
            Request::get("/api/pipelines?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list_body = json_body(list).await;
    let item = list_body["data"]["items"]
        .as_array()
        .expect("应有 items")
        .iter()
        .find(|item| item["id"] == id)
        .expect("列表应含新建流水线");
    assert_eq!(
        item["notification_channels"],
        serde_json::json!([feishu, email])
    );

    // 非通知类凭据：400，错误定位到 notification_channels 并含凭据 ID。
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/pipelines")
                .header("content-type", "application/json")
                .body(Body::from(pipeline_body(
                    "错渠道",
                    serde_json::json!([ssh]),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["field"], "notification_channels");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("错误消息应为字符串")
            .contains(&ssh.to_string()),
        "错误消息应指明无效凭据 ID: {}",
        body["error"]["message"]
    );

    // 不存在的凭据 ID：同样拒绝。
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/pipelines")
                .header("content-type", "application/json")
                .body(Body::from(pipeline_body(
                    "幽灵渠道",
                    serde_json::json!([9999]),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["field"], "notification_channels");

    // 更新可清空渠道。
    let response = app
        .oneshot(
            Request::put(format!("/api/pipelines/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(pipeline_body("带通知", serde_json::json!([]))))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["data"]["notification_channels"], serde_json::json!([]));
}

#[tokio::test]
async fn credential_list_defaults_to_id_desc() {
    let app = app_with_cipher().await;
    let mut ids = Vec::new();
    for index in 0..3 {
        let create = Request::post("/api/credentials")
            .header("content-type", "application/json")
            .body(Body::from(format!(
                r#"{{"name":"cf-{index}","type_id":"cloud.cloudflare","fields":{{"api_token":"tok{index}"}}}}"#
            )))
            .unwrap();
        let response = app.clone().oneshot(create).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        ids.push(body["data"]["id"].as_i64().expect("应返回凭据 id"));
    }

    let list = app
        .oneshot(
            Request::get("/api/credentials?page=1&page_size=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let list_body = json_body(list).await;
    assert_eq!(list_body["data"]["total"], 3);
    let items = list_body["data"]["items"].as_array().expect("应有 items");
    let returned_ids: Vec<i64> = items
        .iter()
        .map(|item| item["id"].as_i64().expect("应有 id"))
        .collect();
    assert_eq!(
        returned_ids,
        vec![ids[2], ids[1], ids[0]],
        "默认应按 ID 降序"
    );
}
