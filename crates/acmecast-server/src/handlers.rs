//! REST 资源端点。
//!
//! handler 只负责 HTTP DTO 与领域仓储之间的转换。数据库查询、证书去重、凭据解密
//! 等规则仍由各自 crate 的仓储或服务实现，避免 HTTP 层复制业务语义。

use std::collections::HashMap;
use std::sync::Arc;

use acmecast_access::{
    AcmeAccountFields, AcmeAccountType, ConnectivityOutcome, CredentialRegistry, CredentialStore,
};
use acmecast_acme::AcmeService;
use acmecast_notify::{
    DingtalkCredentialType, EmailCredentialType, FeishuCredentialType, GenericCredentialType,
    is_notify_type_id,
};
use acmecast_pipeline::{HistoryQuery, HistoryRepository, StepRegistry};
use acmecast_store::{
    CertFilePaths, CertInput, CertQuery, CertRepository, CertSort, DEFAULT_PAGE_SIZE, FileStore,
    MAX_PAGE_SIZE, PipelineInput, PipelineRepository, PipelineStepInput,
};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get, post};
use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, EntityTrait, QueryOrder, Set};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::HttpState;
use crate::auth::{AuthMode, ClientIp, issue_token};
use crate::credentials::{
    AcmeDnsCredentialType, AliyunCredentialType, CloudflareCredentialType, SshHostCredentialType,
    TencentCredentialType, TencentEoCredentialType,
};
use crate::response::{ApiError, ApiJson, ApiQuery, ApiResponse};

/// PFX / JKS 未指定口令时的约定默认值。
const DEFAULT_KEYSTORE_PASSWORD: &str = "changeit";

/// 装配资源路由。
pub(crate) fn routes() -> Router<HttpState> {
    Router::new()
        .route("/api/login", post(login))
        .route("/api/pipelines", get(list_pipelines).post(create_pipeline))
        .route(
            "/api/pipelines/{id}",
            get(get_pipeline)
                .put(update_pipeline)
                .delete(delete_pipeline),
        )
        .route(
            "/api/pipelines/{id}/histories",
            get(list_pipeline_histories),
        )
        .route("/api/pipelines/{id}/run", post(run_pipeline))
        .route(
            "/api/certificates",
            get(list_certificates).post(create_certificate),
        )
        .route(
            "/api/certificates/{id}",
            get(get_certificate)
                .patch(update_certificate_description)
                .delete(delete_certificate),
        )
        .route("/api/certificates/{id}/download", get(download_certificate))
        .route("/api/certificates/{id}/revoke", post(revoke_certificate))
        .route("/api/certificates/{id}/archive", post(archive_certificate))
        .route(
            "/api/credentials",
            get(list_credentials).post(create_credential),
        )
        .route(
            "/api/credentials/{id}",
            get(get_credential)
                .put(update_credential)
                .delete(delete_credential),
        )
        .route("/api/credentials/{id}/test", post(test_credential))
        .route(
            "/api/credentials/{id}/tencent-ssl-certificates",
            get(list_tencent_ssl_certificates),
        )
        .route("/api/credential-types", get(list_credential_types))
        .route("/api/schedules", get(list_schedules).post(create_schedule))
        .route("/api/schedules/{pipeline_id}", delete(delete_schedule))
        .route(
            "/api/schedules/trigger-logs",
            get(list_trigger_logs).delete(clear_trigger_logs),
        )
        .route(
            "/api/schedules/global",
            get(get_global_schedule).post(save_global_schedule),
        )
        .route("/api/tasks", get(list_tasks))
        .route("/api/tasks/{type_id}/schema", get(task_schema))
        .route("/api/histories", get(list_histories))
        .route("/api/histories/{id}", get(get_history))
        .route("/api/histories/{id}/logs", get(history_logs))
        .route(
            "/api/histories/{id}/events",
            get(crate::history_stream::handle_history_events),
        )
        .route(
            "/api/pipelines/{pipeline_id}/histories/{id}/events",
            get(crate::history_stream::handle_pipeline_history_events),
        )
}

/// 登录请求 DTO。
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct LoginRequest {
    /// 管理员用户名。
    pub username: String,
    /// 管理员口令。
    pub password: String,
}

/// 登录响应 DTO。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct LoginResponse {
    /// 访问令牌。
    pub token: String,
    /// 令牌类型，固定 `Bearer`。
    pub token_type: &'static str,
    /// 有效期（秒）。
    pub expires_in: u64,
}

/// 管理员登录：校验口令后签发有时效的访问令牌。
///
/// 连续失败按来源限流；错误响应统一为「用户名或密码错误」，
/// 不泄露用户名是否存在。
async fn login(
    State(state): State<HttpState>,
    ClientIp(client): ClientIp,
    ApiJson(request): ApiJson<LoginRequest>,
) -> Result<ApiResponse<LoginResponse>, ApiError> {
    let AuthMode::Enforced(auth) = &state.runtime.auth else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "auth_disabled",
            "鉴权已关闭，无需登录",
        ));
    };
    let now = Utc::now();
    if let Err(remaining) = auth.limiter.check(&client, now) {
        tracing::warn!(client = %client, remaining, "登录失败次数过多，来源被临时锁定");
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            format!("登录失败次数过多，请在 {remaining} 秒后重试"),
        ));
    }
    if !auth.config.login_available() {
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "configuration_error",
            "未配置管理员口令哈希（ACMECAST_ADMIN_PASSWORD_HASH 或 \
             ACMECAST_ADMIN_PASSWORD_HASH_FILE），无法登录",
        ));
    }
    if !auth.verify_credentials(&request.username, &request.password) {
        auth.limiter.record_failure(&client, now);
        tracing::warn!(client = %client, "登录失败");
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "用户名或密码错误",
        ));
    }
    auth.limiter.record_success(&client);
    let token = issue_token(&auth.config, now).map_err(ApiError::from)?;
    tracing::info!(client = %client, user = %auth.config.admin_username, "登录成功");
    Ok(ApiResponse::new(LoginResponse {
        token,
        token_type: "Bearer",
        expires_in: auth.config.token_ttl.as_secs(),
    }))
}

/// 证书下载查询参数。
#[derive(Debug, Clone, Deserialize, Default, ToSchema)]
pub(crate) struct CertificateDownloadQuery {
    /// 目标格式：`pem`（默认）、`der`、`pfx`、`jks`、`p7b`，以及 `key`（私钥 PEM）。
    pub format: Option<String>,
    /// PFX / JKS 的口令；未设置时使用约定默认值。
    pub password: Option<String>,
}

/// 下载指定格式的证书。
///
/// 格式转换在内存中完成，不改动仓库里已持久化的原始 PEM。
async fn download_certificate(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
    ApiQuery(query): ApiQuery<CertificateDownloadQuery>,
) -> Result<Response, ApiError> {
    let cert = CertRepository::new(&state.app.db)
        .find(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("证书不存在: {id}"),
            )
        })?;

    let store = FileStore::open(&state.app.config.data_dir)
        .await
        .map_err(ApiError::from)?;

    let format = query
        .format
        .as_deref()
        .unwrap_or("pem")
        .trim()
        .to_ascii_lowercase();

    if format == "key" || format == "private-key" || format == "key-pem" {
        let key_path = cert.key_path.clone().expect("新布局 key_path 必有值");
        let key_pem = store
            .read(&key_path)
            .await
            .map_err(|e| map_key_read_error(e, &key_path))?;
        let leaf = cert
            .domain_set()
            .into_iter()
            .next()
            .unwrap_or_else(|| "certificate".to_owned());
        let filename = format!("{}.key", sanitize_filename(&leaf));
        let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .map_err(|error| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    error.to_string(),
                )
            })?;
        let mut response = Response::new(Body::from(key_pem.into_bytes()));
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-pem-file"),
        );
        headers.insert(header::CONTENT_DISPOSITION, disposition);
        return Ok(response);
    }

    let cert_pem = {
        let p = cert
            .fullchain_path
            .clone()
            .expect("新布局 fullchain_path 必有值");
        store.read(&p).await.map_err(ApiError::from)?
    };
    let key_pem = {
        let p = cert.key_path.clone().expect("新布局 key_path 必有值");
        store.read(&p).await.map_err(ApiError::from)?
    };

    let password = query
        .password
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_KEYSTORE_PASSWORD.to_owned());
    let alias = "acmecast";

    let ca_pem: String = {
        if let Some(ca_path) = cert.ca_path.clone() {
            store.read(&ca_path).await.unwrap_or_default()
        } else {
            String::new()
        }
    };
    let (bytes, content_type, extension) = match format.as_str() {
        "fullchain" | "pem" | "crt" | "chain" => (
            cert_pem.clone().into_bytes(),
            "application/x-pem-file",
            "fullchain.cer",
        ),
        "ca" | "intermediate" | "ca.cer" => {
            if ca_pem.trim().is_empty() {
                return Err(ApiError::new(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "该证书无中间链（单证书）",
                ));
            }
            (ca_pem.into_bytes(), "application/x-pem-file", "ca.cer")
        }
        "der" => (
            acmecast_cert::first_der(&cert_pem).map_err(ApiError::from)?,
            "application/pkix-cert",
            "der",
        ),
        "pfx" | "p12" => (
            acmecast_cert::to_pfx_default(&cert_pem, &key_pem, &password, alias)
                .map_err(ApiError::from)?,
            "application/x-pkcs12",
            "pfx",
        ),
        "jks" => (
            acmecast_cert::to_jks(&cert_pem, &key_pem, &password, alias).map_err(ApiError::from)?,
            "application/x-java-keystore",
            "jks",
        ),
        "p7b" => (
            acmecast_cert::to_p7b_der(&cert_pem).map_err(ApiError::from)?,
            "application/pkcs7-mime",
            "p7b",
        ),
        other => {
            return Err(ApiError::validation(
                "format",
                format!("不支持的证书格式 `{other}`，可用：ca、fullchain、der、pfx、jks、p7b、key"),
            ));
        }
    };

    let leaf = cert
        .domain_set()
        .into_iter()
        .next()
        .unwrap_or_else(|| "certificate".to_owned());
    let filename = format!("{}.{extension}", sanitize_filename(&leaf));
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                error.to_string(),
            )
        })?;

    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    Ok(response)
}

/// 吊销请求体：可选吊销原因（RFC 5280 的 RevocationReason）。
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub(crate) struct RevokeRequest {
    /// 吊销原因代码（0..=10，RFC 5280）；缺省时由 CA 决定。
    #[serde(default)]
    pub reason: Option<u8>,
}

/// 吊销结果。
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct RevokeResponse {
    /// 证书记录标识。
    pub cert_id: i64,
    /// 是否本次调用完成了吊销（`false` 表示 CA 侧早已吊销，本次只是同步状态）。
    pub revoked_now: bool,
    /// 本地记录的吊销时间。
    pub revoked_at: DateTime<Utc>,
    /// 证书材料缺失时的降级标记：本次跳过 CA 吊销与文件移动，仅本地标记吊销终态。
    #[serde(default)]
    pub material_missing: bool,
}

/// 手动归档结果。
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ArchiveResponse {
    /// 证书记录标识。
    pub cert_id: i64,
    /// 归档后的证书链相对路径（幂等或源缺失时为当前库中路径）。
    pub cert_pem_path: String,
    /// 归档后的私钥相对路径。
    pub key_pem_path: String,
    /// 是否本次调用完成了文件移动（`false` 表示已在归档/吊销目录或源缺失的幂等返回）。
    pub archived_now: bool,
    /// 证书材料缺失时的降级标记：本次未移动文件，记录已降级为本地标记吊销终态。
    #[serde(default)]
    pub material_missing: bool,
}

/// 吊销一条证书（11.3）。
///
/// 编排顺序刻意为「先 CA 后本地」：CA 侧失败时本地状态不变，用户可以重试；
/// CA 侧报「已吊销」视为目的已达成，只同步本地状态（spec：不因 CA 报错阻断）。
/// 账号一律读证书行上的 `acme_account_access_id`，不解析流水线配置——
/// 没有账号标识的记录（如手动上传）明确报错，不静默跳过。
async fn revoke_certificate(
    State(state): State<HttpState>,
    Path(cert_id): Path<i64>,
    ApiJson(request): ApiJson<RevokeRequest>,
) -> Result<ApiResponse<RevokeResponse>, ApiError> {
    let repository = CertRepository::new(&state.app.db);
    let cert = repository
        .find(cert_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("证书不存在: {cert_id}"),
            )
        })?;

    // 已吊销的记录直接返回现状：幂等，不重复调用 CA。
    if let Some(revoked_at) = cert.revoked_at {
        return Ok(ApiResponse::new(RevokeResponse {
            cert_id,
            revoked_now: false,
            revoked_at,
            material_missing: false,
        }));
    }

    // 材料缺失时无法读取证书发起 CA 吊销：降级为本地标记吊销终态
    // （设置 revoked_at、清空 archived_at），让孤儿记录可删除。
    // 置于账号检查之前——孤儿记录往往也无账号绑定，降级不应被其拦截。
    let store = FileStore::open(&state.app.config.data_dir)
        .await
        .map_err(ApiError::from)?;
    let sources = cert_file_paths(&cert);
    let mut material_present = false;
    for path in [
        &sources.cert,
        &sources.ca,
        &sources.fullchain,
        &sources.key,
        &sources.cert_pem,
        &sources.key_pem,
    ] {
        if path.is_empty() {
            continue;
        }
        if store.read(path).await.is_ok() {
            material_present = true;
            break;
        }
    }
    if !material_present {
        tracing::warn!(
            cert_id,
            fingerprint = %cert.fingerprint,
            "吊销时证书材料缺失，降级为本地标记吊销终态"
        );
        let revoked_at = Utc::now();
        repository
            .mark_revoked(cert_id, revoked_at)
            .await
            .map_err(ApiError::from)?;
        return Ok(ApiResponse::new(RevokeResponse {
            cert_id,
            revoked_now: true,
            revoked_at,
            material_missing: true,
        }));
    }

    let access_id = cert.acme_account_access_id.ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "missing_account",
            format!(
                "证书 {cert_id} 未绑定 ACME 账号凭据，无法确定签发账号；手动上传的证书无法吊销"
            ),
        )
    })?;

    let cipher = state.runtime.cipher.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "configuration_error",
            "未配置凭据加密密钥，无法读取签发账号",
        )
    })?;
    let credentials = CredentialStore::new(
        &state.app.db,
        Arc::clone(&state.runtime.credential_registry),
        Arc::clone(cipher),
    );
    let resolved = credentials
        .resolve(access_id)
        .await
        .map_err(ApiError::from)?;
    let fields: AcmeAccountFields = resolved.as_fields().map_err(ApiError::from)?;
    let account = fields
        .credentials()
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "account_not_established",
                format!(
                    "账号凭据 {access_id} 尚未在 CA 侧建立账号，无法吊销；先执行一次签发流水线"
                ),
            )
        })?;
    let mut transport =
        AcmeAccountType::acme_proxy_config(&fields, state.app.config.proxy_url.as_deref());
    transport.accept_invalid_certs = state.app.config.accept_invalid_acme_certs;
    let service = AcmeService::from_credentials(&account, Some(&transport))
        .await
        .map_err(|e| ApiError::from(acmecast_core::Error::External(e.to_string())))?;

    let cert_path = cert
        .fullchain_path
        .clone()
        .expect("新布局 fullchain_path 必有值");
    let cert_pem = store.read(&cert_path).await.map_err(ApiError::from)?;
    let der = acmecast_cert::first_der(&cert_pem).map_err(ApiError::from)?;

    let mut revoked_now = true;
    let outcome = match request
        .reason
        .and_then(acmecast_acme::AcmeService::revocation_reason)
    {
        Some(reason) => service.revoke_with_reason(&der, reason).await,
        None => service.revoke(&der).await,
    };
    if let Err(error) = outcome {
        let text = error.to_string();
        // CA 报「已吊销」：CA 侧目的已达成，同步本地状态即可。
        if text.contains("alreadyRevoked") || text.contains("already revoked") {
            revoked_now = false;
        } else {
            return Err(ApiError::from(acmecast_core::Error::External(text)));
        }
    }

    let revoked_at = Utc::now();
    repository
        .mark_revoked(cert_id, revoked_at)
        .await
        .map_err(ApiError::from)?;

    archive_revoked_material(&store, &repository, &cert, cert_id).await;

    Ok(ApiResponse::new(RevokeResponse {
        cert_id,
        revoked_now,
        revoked_at,
        material_missing: false,
    }))
}

/// 从证书记录构造 6 路径集合；缺列回退到 `cert_pem_path`/`key_pem_path`，
/// 空路径由 `FileStore::move_certificate` 自行跳过。
fn cert_file_paths(cert: &acmecast_store::entity::cert::Model) -> CertFilePaths {
    CertFilePaths {
        cert: cert
            .cert_path
            .clone()
            .unwrap_or_else(|| cert.cert_pem_path.clone()),
        ca: cert.ca_path.clone().unwrap_or_default(),
        fullchain: cert
            .fullchain_path
            .clone()
            .unwrap_or_else(|| cert.cert_pem_path.clone()),
        key: cert
            .key_path
            .clone()
            .unwrap_or_else(|| cert.key_pem_path.clone()),
        cert_pem: cert.cert_pem_path.clone(),
        key_pem: cert.key_pem_path.clone(),
    }
}

/// 吊销成功后把证书材料归档进吊销目录，并同步库中的路径。
///
/// CA 侧吊销已不可逆，归档环节的失败一律**不回滚吊销**：文件留在原位、
/// 库路径保持不变，只记日志——下载能力不因此受损，代价只是吊销目录
/// 里暂时少一份（或库里暂时还指着旧位置）。库路径更新失败时会把文件
/// 尽力移回原位，保住「库路径 ↔ 文件位置」的一致。
async fn archive_revoked_material(
    store: &FileStore,
    repository: &CertRepository<'_>,
    cert: &acmecast_store::entity::cert::Model,
    cert_id: i64,
) {
    // 6 路径全部作为搬迁源：归档布局的 .cer/.ca.cer 等文件也必须搬进吊销目录。
    let sources = cert_file_paths(cert);
    let paths = match store.move_certificate(&sources, &cert.fingerprint).await {
        Ok(Some(paths)) => paths,
        Ok(None) => {
            tracing::warn!(
                cert_id,
                fingerprint = %cert.fingerprint,
                "证书材料缺失，跳过吊销归档，库中路径保持不变"
            );
            return;
        }
        Err(error) => {
            tracing::error!(
                cert_id,
                fingerprint = %cert.fingerprint,
                %error,
                "吊销证书归档失败，文件保留在原位"
            );
            return;
        }
    };

    if let Err(error) = repository.update_paths(cert_id, &paths).await {
        tracing::error!(cert_id, %error, "吊销归档后更新证书路径失败，尝试把文件移回原位");
        let original = CertFilePaths {
            cert: cert
                .cert_path
                .clone()
                .unwrap_or_else(|| cert.cert_pem_path.clone()),
            ca: cert.ca_path.clone().unwrap_or_default(),
            fullchain: cert
                .fullchain_path
                .clone()
                .unwrap_or_else(|| cert.cert_pem_path.clone()),
            key: cert
                .key_path
                .clone()
                .unwrap_or_else(|| cert.key_pem_path.clone()),
            cert_pem: cert.cert_pem_path.clone(),
            key_pem: cert.key_pem_path.clone(),
        };
        if let Err(move_back) = store.restore_certificate(&paths, &original).await {
            tracing::error!(
                cert_id,
                target = %cert.cert_pem_path,
                %move_back,
                "移回失败，请人工核对证书文件位置"
            );
        }
    }
}

/// 手动归档：把活跃目录 `certs/ssl/` 的证书材料移至 `certs/archived/<指纹>/`。
///
/// 已在 `archived`/`revoked` 的幂等返回成功；源缺失亦幂等返回成功并记 `warn!`；
/// IO 失败记 `error!` 仍保持库路径不变返回成功——归档不影响吊销状态与 CA。
async fn archive_certificate(
    State(state): State<HttpState>,
    Path(cert_id): Path<i64>,
) -> Result<ApiResponse<ArchiveResponse>, ApiError> {
    let repository = CertRepository::new(&state.app.db);
    let cert = repository
        .find(cert_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("证书不存在: {cert_id}"),
            )
        })?;

    if cert.archived_at.is_some() {
        return Ok(ApiResponse::new(ArchiveResponse {
            cert_id,
            cert_pem_path: cert.cert_pem_path,
            key_pem_path: cert.key_pem_path,
            archived_now: false,
            material_missing: false,
        }));
    }
    if cert.revoked_at.is_some() {
        return Ok(ApiResponse::new(ArchiveResponse {
            cert_id,
            cert_pem_path: cert.cert_pem_path,
            key_pem_path: cert.key_pem_path,
            archived_now: false,
            material_missing: false,
        }));
    }

    let store = FileStore::open(&state.app.config.data_dir)
        .await
        .map_err(ApiError::from)?;
    let moved = match store
        .move_to_archived(&cert.cert_pem_path, &cert.key_pem_path, &cert.fingerprint)
        .await
    {
        Ok(Some(paths)) => Some(paths),
        Ok(None) => {
            tracing::warn!(
                cert_id,
                fingerprint = %cert.fingerprint,
                "归档时证书材料缺失，降级为本地标记吊销终态"
            );
            None
        }
        Err(error) => {
            tracing::error!(
                cert_id,
                fingerprint = %cert.fingerprint,
                %error,
                "归档证书失败，文件保留在原位"
            );
            return Err(ApiError::from(error));
        }
    };

    let (cert_pem_path, key_pem_path, archived_now, material_missing) = if let Some(paths) = moved {
        let cert_pem = paths.cert_pem.clone();
        let key_pem = paths.key_pem.clone();
        let archived_at = Utc::now();
        if let Err(error) = repository
            .set_archived_paths(cert_id, &paths, archived_at)
            .await
        {
            tracing::error!(
                cert_id,
                %error,
                "归档后更新证书路径失败，尝试把文件移回原位"
            );
            let original = CertFilePaths {
                cert: cert
                    .cert_path
                    .clone()
                    .unwrap_or_else(|| cert.cert_pem_path.clone()),
                ca: cert.ca_path.clone().unwrap_or_default(),
                fullchain: cert
                    .fullchain_path
                    .clone()
                    .unwrap_or_else(|| cert.cert_pem_path.clone()),
                key: cert
                    .key_path
                    .clone()
                    .unwrap_or_else(|| cert.key_pem_path.clone()),
                cert_pem: cert.cert_pem_path.clone(),
                key_pem: cert.key_pem_path.clone(),
            };
            if let Err(move_back) = store.restore_certificate(&paths, &original).await {
                tracing::error!(
                    cert_id,
                    target = %cert.cert_pem_path,
                    %move_back,
                    "归档回退失败，请人工核对证书文件位置"
                );
            }
            return Err(ApiError::from(error));
        }
        (cert_pem, key_pem, true, false)
    } else {
        // 材料缺失：降级为本地标记吊销终态（设置 revoked_at、清空 archived_at），
        // 让孤儿记录满足删除按钮的启用条件，不再停留活跃态死锁。
        repository
            .mark_revoked(cert_id, Utc::now())
            .await
            .map_err(ApiError::from)?;
        (
            cert.cert_pem_path.clone(),
            cert.key_pem_path.clone(),
            false,
            true,
        )
    };

    Ok(ApiResponse::new(ArchiveResponse {
        cert_id,
        cert_pem_path,
        key_pem_path,
        archived_now,
        material_missing,
    }))
}

/// 私钥读取失败时映射为面向用户的错误：缺失为 404，其余按通用 IO 映射，不回显绝对路径。
fn map_key_read_error(error: acmecast_store::Error, _relative: &str) -> ApiError {
    match &error {
        acmecast_store::Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
            ApiError::new(StatusCode::NOT_FOUND, "not_found", "私钥文件不存在")
        }
        _ => ApiError::from(error),
    }
}

/// 把域名收敛为安全的文件名：通配 `*` 显式映射为 `_wildcard`。
fn sanitize_filename(name: &str) -> String {
    let normalized = if let Some(stripped) = name.strip_prefix("*.") {
        format!("_wildcard.{stripped}")
    } else if name == "*" {
        "_wildcard".to_owned()
    } else {
        name.to_owned()
    };
    let cleaned: String = normalized
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "certificate".to_owned()
    } else {
        cleaned
    }
}

/// 流水线步骤输入 DTO。
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct PipelineStepRequest {
    /// 任务类型标识。
    pub type_id: String,
    /// 任务输入；未提供时使用空 JSON 对象。
    #[serde(default = "empty_object")]
    pub input: serde_json::Value,
    /// 是否启用，默认启用。
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

/// 流水线创建/更新 DTO。
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct PipelineRequest {
    /// 展示名称。
    pub name: String,
    /// 可选描述。
    #[serde(default)]
    pub description: Option<String>,
    /// 流水线级开关，默认启用。
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 运行结束（成功/失败）时接收简讯的通知渠道凭据 ID 列表；缺省为空数组。
    #[serde(default)]
    pub notification_channels: Vec<i64>,
    /// 按执行顺序排列的步骤。
    pub steps: Vec<PipelineStepRequest>,
}

/// 流水线列表查询参数。
#[derive(Debug, Clone, Deserialize, Default, ToSchema)]
pub(crate) struct PipelineQuery {
    /// 名称子串过滤。
    pub name: Option<String>,
    /// 是否只看启用或停用的流水线。
    pub enabled: Option<bool>,
    /// 页码，从 1 开始。
    pub page: Option<u64>,
    /// 每页条数。
    pub page_size: Option<u64>,
    /// 排序方向：`asc` 或 `desc`，按更新时间排序；缺省时按 ID 降序。
    pub sort: Option<String>,
}

/// 流水线概要响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct PipelineSummaryResponse {
    /// 主键。
    pub id: i64,
    /// 展示名称。
    pub name: String,
    /// 可选描述。
    pub description: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 运行结束（成功/失败）时接收简讯的通知渠道凭据 ID 列表。
    pub notification_channels: Vec<i64>,
    /// 步骤数量。
    pub step_count: usize,
    /// 该流水线 `cert.apply` 步骤设置的域名集合（无 `cert.apply` 时为空）。
    pub domains: Vec<String>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 流水线步骤响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct PipelineStepResponse {
    /// 步骤主键。
    pub id: i64,
    /// 执行顺序。
    pub order_index: i32,
    /// 任务类型标识。
    pub type_id: String,
    /// JSON 输入。
    pub input: serde_json::Value,
    /// 是否启用。
    pub enabled: bool,
}

/// 完整流水线响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct PipelineResponse {
    /// 主键。
    pub id: i64,
    /// 展示名称。
    pub name: String,
    /// 可选描述。
    pub description: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 运行结束（成功/失败）时接收简讯的通知渠道凭据 ID 列表。
    pub notification_channels: Vec<i64>,
    /// 有序步骤。
    pub steps: Vec<PipelineStepResponse>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
    /// 保存后产生的非阻断提示（如“需配置 cron 以完成自动关联”）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// 证书查询参数。
#[derive(Debug, Clone, Deserialize, Default, ToSchema)]
pub(crate) struct CertificateQuery {
    /// 域名子串。
    pub domain: Option<String>,
    /// 排序方向：`asc` 或 `desc`（按到期时间）；缺省按 ID 降序。
    pub sort: Option<String>,
    /// 页码，从 1 开始。
    pub page: Option<u64>,
    /// 每页条数。
    pub page_size: Option<u64>,
}

/// 证书创建 DTO。
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct CertificateRequest {
    /// 证书覆盖的域名集合。
    pub domains: Vec<String>,
    /// 证书 PEM 相对路径。
    pub cert_pem_path: String,
    /// 私钥 PEM 相对路径。
    pub key_pem_path: String,
    /// SHA-256 指纹。
    pub fingerprint: String,
    /// 签发者。
    #[serde(default)]
    pub issuer: Option<String>,
    /// 生效时间。
    pub not_before: DateTime<Utc>,
    /// 到期时间。
    pub not_after: DateTime<Utc>,
    /// ACME 账号凭据标识。
    #[serde(default)]
    pub acme_account_access_id: Option<i64>,
    /// 管理员备注；可选，空白归一为 `None`。
    #[serde(default)]
    pub description: Option<String>,
}

/// 证书备注更新 DTO（PATCH /api/certificates/{id}）。
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct CertificateDescriptionRequest {
    /// 管理员备注；空白归一为 `None`，传 `null` 或空串即清除。
    #[serde(default)]
    pub description: Option<String>,
}

/// 证书响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct CertificateResponse {
    /// 主键。
    pub id: i64,
    /// 规范化后的域名集合。
    pub domains: Vec<String>,
    /// 证书 PEM 相对路径（兼容，旧数据）。
    pub cert_pem_path: String,
    /// 私钥 PEM 相对路径（兼容，旧数据）。
    pub key_pem_path: String,
    /// 三文件布局：中间链 `ca.cer` 相对路径。
    pub ca_path: Option<String>,
    /// 三文件布局：完整链 `fullchain.cer` 相对路径。
    pub fullchain_path: Option<String>,
    /// 三文件布局：私钥 `key` 相对路径。
    pub key_path: Option<String>,
    /// SHA-256 指纹。
    pub fingerprint: String,
    /// 签发者。
    pub issuer: Option<String>,
    /// 签发者组织（Issuer DN 中的 `O` 值）；无 `O` 时为空，列表页展示 `—`。
    pub issuer_organization: Option<String>,
    /// 生效时间。
    pub not_before: DateTime<Utc>,
    /// 到期时间。
    pub not_after: DateTime<Utc>,
    /// ACME 账号凭据标识。
    pub acme_account_access_id: Option<i64>,
    /// 吊销时间。
    pub revoked_at: Option<DateTime<Utc>>,
    /// 归档时间。
    pub archived_at: Option<DateTime<Utc>>,
    /// 私钥算法展示名（RSA / ECDSA P-256 等）；旧数据可为空。
    pub key_algorithm: Option<String>,
    /// 管理员备注；列表页展示用。
    pub description: Option<String>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 凭据创建/更新 DTO。
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct CredentialRequest {
    /// 展示名称。
    pub name: String,
    /// 已注册的凭据类型。
    pub type_id: String,
    /// 未加密字段值；仅在进程内短暂存在。
    pub fields: serde_json::Value,
    /// 人类可读的备注（用途/归属/环境说明），可选；写入前 trim，缺省为空。
    #[serde(default)]
    pub remark: Option<String>,
    /// 能力标记（`dns` / `deploy`），仅受控类型（tencent/cloudflare/aliyun）
    /// 生效；未传时受控类型按双能力处理，非受控类型忽略。
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
}

/// 凭据列表查询参数。
#[derive(Debug, Clone, Deserialize, Default, ToSchema)]
pub(crate) struct CredentialQuery {
    /// 名称子串过滤。
    pub name: Option<String>,
    /// 凭据类型过滤。
    pub type_id: Option<String>,
    /// 代理模式过滤：`direct` / `inherit` / `custom`。
    pub proxy_mode: Option<String>,
    /// 页码。
    pub page: Option<u64>,
    /// 每页条数。
    pub page_size: Option<u64>,
}

/// 凭据列表项响应。不返回加密字段值；`proxy_mode` 是从加密字段提取的
/// 非敏感枚举冗余列（与 `capabilities` 同口径），不是加密字段值。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct CredentialResponse {
    /// 主键。
    pub id: i64,
    /// 展示名称。
    pub name: String,
    /// 凭据类型。
    pub type_id: String,
    /// 人类可读的备注，可为空。
    pub remark: String,
    /// 能力标记（`dns` / `deploy`）；非受控类型为空数组。
    pub capabilities: Vec<String>,
    /// 出网代理模式：`direct` / `inherit` / `custom`。
    pub proxy_mode: String,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 凭据详情响应：额外带回**解密后的字段值**。
///
/// 编辑表单必须能回填现值——PUT 是整体替换语义，拿不到旧值的编辑等于
/// 一保存就把密钥清空。端点仅管理员令牌可达，与「谁能改凭据」同权限；
/// 列表响应（`CredentialResponse`）依旧不带字段。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct CredentialDetailResponse {
    /// 主键。
    pub id: i64,
    /// 展示名称。
    pub name: String,
    /// 凭据类型。
    pub type_id: String,
    /// 解密后的字段值（编辑回填用）。
    pub fields: serde_json::Value,
    /// 人类可读的备注，可为空。
    pub remark: String,
    /// 能力标记（`dns` / `deploy`）；非受控类型为空数组。
    pub capabilities: Vec<String>,
    /// 出网代理模式：`direct` / `inherit` / `custom`（明文冗余列）。
    pub proxy_mode: String,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 任务类型响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct TaskTypeResponse {
    /// 类型标识。
    pub type_id: String,
    /// 展示名称；当前步骤 Trait 没有单独的展示名时使用类型标识。
    pub display_name: String,
    /// 输入 JSON Schema；未声明时为 `None`。
    pub schema: Option<serde_json::Value>,
}

/// 凭据类型响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct CredentialTypeResponse {
    /// 类型标识。
    pub type_id: String,
    /// 展示名称。
    pub display_name: String,
    /// 字段 JSON Schema。
    pub schema: serde_json::Value,
}

/// 通用分页响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct PageResponse<T> {
    /// 当前页数据。
    pub items: Vec<T>,
    /// 符合条件的总条数。
    pub total: u64,
    /// 当前页码。
    pub page: u64,
    /// 每页条数。
    pub page_size: u64,
}

/// 历史查询参数。
#[derive(Debug, Clone, Deserialize, Default, ToSchema)]
pub(crate) struct HistoryQueryParams {
    /// 按流水线过滤。
    pub pipeline_id: Option<i64>,
    /// 页码。
    pub page: Option<u64>,
    /// 每页条数。
    pub page_size: Option<u64>,
}

/// 运行历史响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct HistoryResponse {
    /// 主键。
    pub id: i64,
    /// 所属流水线。
    pub pipeline_id: i64,
    /// 该流水线 `cert.apply` 步骤设置的域名集合；无申请步骤时为空。
    pub domains: Vec<String>,
    /// 触发来源。
    pub trigger_source: String,
    /// 运行状态。
    pub status: String,
    /// 开始时间。
    pub started_at: DateTime<Utc>,
    /// 结束时间。
    pub finished_at: Option<DateTime<Utc>>,
    /// 失败摘要。
    pub error_message: Option<String>,
}

/// 步骤日志响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct HistoryLogResponse {
    /// 步骤顺序。
    pub step_index: i32,
    /// 日志级别。
    pub level: String,
    /// 日志消息。
    pub message: String,
    /// 结构化输出；步骤产生可程序化读取的产物摘要时附带。
    ///
    /// `cert.deploy` 在 `tencent-ssl` 目标下的载荷为
    /// `{ "cert_ids": string[], "skipped_write": boolean }`：
    /// - `cert_ids` 为本次上传或更新涉及的腾讯云证书 ID 列表，跳过写入时为空数组；
    /// - `skipped_write` 标识是否因指纹一致跳过写入。
    ///
    /// 无结构化输出时为 `null`。
    pub output: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}

/// 凭据连通性测试响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct ConnectivityResponse {
    /// `ok`、`unavailable` 或 `not_testable`。
    pub status: &'static str,
    /// 不可用时的脱敏原因。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 腾讯云 SSL 证书下拉项（同步端点的响应元素）。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct TencentSslCertificateOption {
    /// 云端证书 ID，选中后作为部署输入的 `certificate_id` 原样提交。
    pub value: String,
    /// 显示文本：无别名 `证书ID (域名)`，有别名 `证书ID (域名 - 别名)`。
    pub label: String,
}

/// 按腾讯云凭据拉取云端 SSL 证书列表（部署表单「证书 ID」下拉的同步来源）。
///
/// 复用部署侧的凭据校验（类型白名单 + deploy 能力）：非 `cloud.tencent`
/// 或缺部署能力的凭据在任何云端调用之前以可读输入错误失败。证书列表由
/// `DescribeCertificates` 遍历全部分页取回（`tencent_http` 覆盖传输层仅供
/// 测试注入替身），`value` 为证书 ID，`label` 与 spec 示例同一口径。
async fn list_tencent_ssl_certificates(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<Vec<TencentSslCertificateOption>>, ApiError> {
    // 解析凭据要解密字段：未配置加密密钥时凭据体系读不出任何值。
    let cipher = state.runtime.cipher.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "configuration_error",
            "未配置凭据加密密钥，无法读取凭据",
        )
    })?;
    let store = CredentialStore::new(
        &state.app.db,
        Arc::clone(&state.runtime.credential_registry),
        Arc::clone(cipher),
    );
    // 校验（类型白名单 + deploy 能力）与部署路径同一实现：错误口径一致，
    // 且失败发生在任何云端调用之前。
    let credentials = acmecast_deploy::resolve_tencent_credentials(id, &store)
        .await
        .map_err(ApiError::from)?;

    let target = match state.runtime.tencent_http.clone() {
        Some(transport) => acmecast_deploy::TencentSslTarget::with_transport(transport),
        None => acmecast_deploy::TencentSslTarget::new(),
    };
    let certificates = target
        .describe_certificates(&credentials, None)
        .await
        .map_err(ApiError::from)?;

    let options = certificates
        .iter()
        .filter_map(|cert| {
            let value = cert["CertificateId"].as_str()?;
            let label = acmecast_deploy::format_cert_label(
                value,
                cert["Domain"].as_str().unwrap_or(""),
                cert["Alias"].as_str(),
            );
            Some(TencentSslCertificateOption {
                value: value.to_owned(),
                label,
            })
        })
        .collect();
    Ok(ApiResponse::new(options))
}

async fn list_pipelines(
    State(state): State<HttpState>,
    ApiQuery(query): ApiQuery<PipelineQuery>,
) -> Result<ApiResponse<PageResponse<PipelineSummaryResponse>>, ApiError> {
    let page = query.page.unwrap_or(1);
    let page_size = query.page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    validate_page("page", page, page_size)?;
    let mut rows = PipelineRepository::new(&state.app.db)
        .list()
        .await
        .map_err(ApiError::from)?;
    if let Some(name) = query
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let name = name.to_lowercase();
        rows.retain(|row| row.name.to_lowercase().contains(&name));
    }
    if let Some(enabled) = query.enabled {
        rows.retain(|row| row.enabled == enabled);
    }
    // 默认不排序：保留仓储返回的 ID 降序；仅当显式传 sort 时按更新时间排序。
    match &query
        .sort
        .as_deref()
        .map(str::to_ascii_lowercase)
        .map(|s| s.as_str().to_owned())
    {
        Some(s) if s == "asc" || s == "ascending" => {
            rows.sort_by_key(|row| (row.updated_at, row.id));
        }
        Some(s) if s == "desc" || s == "descending" => {
            rows.sort_by_key(|row| (std::cmp::Reverse(row.updated_at), std::cmp::Reverse(row.id)));
        }
        Some(other) => {
            return Err(ApiError::validation(
                "sort",
                format!("排序方向 `{other}` 只支持 asc 或 desc"),
            ));
        }
        None => {}
    }
    let total = rows.len() as u64;
    let items = paginate(rows, page, page_size)
        .into_iter()
        .map(|item| PipelineSummaryResponse {
            id: item.id,
            name: item.name,
            description: item.description,
            enabled: item.enabled,
            notification_channels: item.notification_channels,
            step_count: item.step_count,
            domains: item.domains,
            updated_at: item.updated_at,
        })
        .collect();
    Ok(ApiResponse::new(PageResponse {
        items,
        total,
        page,
        page_size,
    }))
}

async fn create_pipeline(
    State(state): State<HttpState>,
    ApiJson(request): ApiJson<PipelineRequest>,
) -> Result<ApiResponse<PipelineResponse>, ApiError> {
    let input = pipeline_input(request);
    validate_pipeline_credential_capabilities(
        &state.app.db,
        &input.steps,
        &input.notification_channels,
    )
    .await?;
    let id = PipelineRepository::new(&state.app.db)
        .save(None, input)
        .await
        .map_err(ApiError::from)?;
    tracing::info!(pipeline_id = id, "流水线已创建");
    get_pipeline_by_id(&state, id).await.map(ApiResponse::new)
}

async fn get_pipeline(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<PipelineResponse>, ApiError> {
    get_pipeline_by_id(&state, id).await.map(ApiResponse::new)
}

async fn get_pipeline_by_id(state: &HttpState, id: i64) -> Result<PipelineResponse, ApiError> {
    let pipeline = PipelineRepository::new(&state.app.db)
        .find(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::NOT_FOUND,
                "not_found",
                format!("流水线不存在: {id}"),
            )
        })?;
    Ok(PipelineResponse {
        id: pipeline.id,
        name: pipeline.name,
        description: pipeline.description,
        enabled: pipeline.enabled,
        notification_channels: pipeline.notification_channels,
        steps: pipeline
            .steps
            .into_iter()
            .map(|step| PipelineStepResponse {
                id: step.id,
                order_index: step.order_index,
                type_id: step.type_id,
                input: step.input,
                enabled: step.enabled,
            })
            .collect(),
        created_at: pipeline.created_at,
        updated_at: pipeline.updated_at,
        warnings: Vec::new(),
    })
}

async fn update_pipeline(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
    ApiJson(request): ApiJson<PipelineRequest>,
) -> Result<ApiResponse<PipelineResponse>, ApiError> {
    let input = pipeline_input(request);
    validate_pipeline_credential_capabilities(
        &state.app.db,
        &input.steps,
        &input.notification_channels,
    )
    .await?;
    let id = PipelineRepository::new(&state.app.db)
        .save(Some(id), input)
        .await
        .map_err(ApiError::from)?;
    get_pipeline_by_id(&state, id).await.map(ApiResponse::new)
}

/// 流水线保存前的凭据能力校验。
///
/// `cert.apply` 的 `dns_credential_id` 需凭据声明 `dns` 能力；
/// `cert.deploy` 的 `config.credential_id`（腾讯云 SSL 变体）需 `deploy` 能力。
/// 非受控类型不受能力约束；引用不存在留给既有执行期报错。能力不匹配时
/// 返回 400 并提示凭据标识与缺失能力，不发起任何云端调用。
///
/// 校验通知渠道 ID 列表：每个 ID 必须存在且为通知类凭据。
///
/// 流水线级与全局调度的 `notification_channels` 共用同一口径——引用不存在
/// 或类型不符在保存时拒绝，错误定位到 `notification_channels` 字段。
async fn validate_notification_channels(
    db: &sea_orm::DatabaseConnection,
    notification_channels: &[i64],
) -> Result<(), ApiError> {
    use sea_orm::EntityTrait;

    for credential_id in notification_channels {
        let row = acmecast_store::entity::credential::Entity::find_by_id(*credential_id)
            .one(db)
            .await
            .map_err(|error| ApiError::from(acmecast_store::Error::from(error)))?;
        let Some(row) = row else {
            return Err(ApiError::validation(
                "notification_channels",
                format!("通知渠道引用的凭据不存在: {credential_id}"),
            ));
        };
        if !is_notify_type_id(&row.type_id) {
            return Err(ApiError::validation(
                "notification_channels",
                format!(
                    "凭据 {credential_id}（{}，类型 {}）不是通知类凭据",
                    row.name, row.type_id
                ),
            ));
        }
    }
    Ok(())
}

/// `notification_channels` 的每个 ID 引用的凭据 MUST 为通知类（`notify.*`），
/// 不存在或类型不符同样在保存时拒绝——投递是运行结束时的尽力而为动作，
/// 不能等执行期才发现渠道选错了。
async fn validate_pipeline_credential_capabilities(
    db: &sea_orm::DatabaseConnection,
    steps: &[acmecast_store::repository::PipelineStepInput],
    notification_channels: &[i64],
) -> Result<(), ApiError> {
    validate_notification_channels(db, notification_channels).await?;

    for step in steps {
        let (field, credential_id, required) = match step.type_id.trim() {
            "cert.apply" => (
                "dns_credential_id",
                step.input
                    .get("dns_credential_id")
                    .and_then(serde_json::Value::as_i64),
                acmecast_store::capability::DNS,
            ),
            "cert.deploy" => (
                "credential_id",
                step.input
                    .get("config")
                    .and_then(|config| config.get("credential_id"))
                    .and_then(serde_json::Value::as_i64),
                acmecast_store::capability::DEPLOY,
            ),
            _ => continue,
        };
        let Some(credential_id) = credential_id else {
            continue;
        };
        let row = acmecast_store::entity::credential::Entity::find_by_id(credential_id)
            .one(db)
            .await
            .map_err(|error| ApiError::from(acmecast_store::Error::from(error)))?;
        let Some(row) = row else {
            continue;
        };
        if !acmecast_store::capability::is_controlled(&row.type_id) {
            continue;
        }
        let has = acmecast_store::capability::parse(&row.capabilities)
            .iter()
            .any(|item| item == required);
        if !has {
            let label = if required == acmecast_store::capability::DNS {
                "DNS"
            } else {
                "部署"
            };
            return Err(ApiError::validation(
                field,
                format!("凭据 {credential_id}（{}）不支持{label}用途", row.name),
            ));
        }
    }
    Ok(())
}

async fn delete_pipeline(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    // 已绑定调度的流水线拒绝删除，避免调度孤儿（先查绑定再删）。
    if acmecast_store::repository::ScheduleRepository::new(&state.app.db)
        .exists_by_pipeline_id(id)
        .await
        .map_err(ApiError::from)?
    {
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "schedule_bound",
            format!("该流水线已被调度绑定，请先解除调度后再删除（流水线 #{id}）"),
        ));
    }
    let deleted = PipelineRepository::new(&state.app.db)
        .delete(id)
        .await
        .map_err(ApiError::from)?;
    if !deleted {
        return Err(ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "not_found",
            format!("流水线不存在: {id}"),
        ));
    }
    tracing::info!(pipeline_id = id, "流水线已删除");
    Ok(ApiResponse::new(serde_json::json!({ "deleted": true })))
}

/// 手动触发一次流水线运行的响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct RunResponse {
    /// 本次运行的运行历史主键。
    pub history_id: i64,
    /// 运行状态；本接口立即返回，恒为 `running`。
    pub status: &'static str,
}

/// 手动触发一次流水线运行（`POST /api/pipelines/{id}/run`）。
///
/// 运行在后台进行：先落一条 `running` 的运行历史，再立即返回，调用方拿
/// `history_id` 轮询 `/api/histories/{id}` 与 `/api/histories/{id}/logs` 看结果。
/// 一次签发可能耗时几分钟（挑战传播等待、CA 验证），同步等待只会把请求挂在
/// 超时边缘，而且期间拿不到任何中间进展。
///
/// 与调度触发共用同一套执行与历史写回逻辑（见 `crate::run`），因此运行记录、
/// 日志与失败摘要的形状与自动触发完全一致。
async fn run_pipeline(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<RunResponse>, ApiError> {
    let pipeline = PipelineRepository::new(&state.app.db)
        .find(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("流水线不存在: {id}"),
            )
        })?;

    // 停用的流水线手动也不跑：否则「停用」这个开关会有一个不显眼的例外。
    if !pipeline.enabled {
        return Err(ApiError::validation(
            "enabled",
            "流水线已停用，请先启用后再运行",
        ));
    }

    // 与调度触发同一条约束：并发跑同一条流水线会让证书请求与文件写入互相踩踏。
    if HistoryRepository::new(&state.app.db)
        .has_running(id)
        .await
        .map_err(ApiError::from)?
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "conflict",
            format!(
                "流水线 {id} 正在运行中，请等待本次运行结束；若运行历史里存在长期 \
                 running 的旧记录（上次进程中断遗留），重启服务即会将其标记为失败并解除阻塞"
            ),
        ));
    }

    // 没有加密密钥就无法还原凭据，流水线必然失败——不如在触发前就说清楚。
    let cipher = state.runtime.cipher.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "configuration_error",
            "未配置凭据加密密钥，无法执行流水线",
        )
    })?;
    let cipher = Arc::clone(cipher);

    let source = acmecast_store::entity::pipeline::TriggerSource::Manual;
    let definition = crate::run::definition_of(&pipeline);
    let cache = crate::history_cache::HistoryCache::new(state.redis());
    let history_id = crate::run::start_run(
        &state.app.db,
        &pipeline,
        source,
        Some(&cache),
        Some(state.broadcaster()),
    )
    .await
    .map_err(ApiError::from)?;

    let db = state.app.db.clone();
    let steps = Arc::clone(&state.runtime.step_registry);
    let registry = Arc::clone(&state.runtime.credential_registry);
    // 通知订阅端随运行旁路投递；未配置渠道时为 None，行为与之前一致。
    let notifier = state.runtime.notifier.clone();
    let redis_manager = state.redis();
    let broadcaster = state.runtime.broadcaster.clone();
    // 运行控制注册表随执行旁路登记：终止运行接口经它取消本次运行。
    let run_control = Arc::clone(&state.runtime.run_control);
    tokio::spawn(async move {
        let cache = crate::history_cache::HistoryCache::new(redis_manager);
        let credentials = CredentialStore::new(&db, registry, cipher);
        let events: Option<&dyn acmecast_pipeline::EventSink> =
            notifier.as_deref().map(|sink| sink as _);
        let result = crate::run::execute_run(
            &db,
            &steps,
            &credentials,
            &definition,
            history_id,
            source,
            events,
            Some(&cache),
            Some(&broadcaster),
            Some(&run_control),
        )
        .await;
        match result {
            Ok(outcome) => tracing::info!(
                pipeline_id = id,
                history_id,
                success = outcome.is_success(),
                "手动触发的流水线运行结束"
            ),
            // 执行器或存储层出错：历史会停在 running，必须在日志里可见。
            Err(error) => tracing::error!(
                pipeline_id = id,
                history_id,
                %error,
                "手动触发的流水线运行未能写回终态"
            ),
        }
    });

    Ok(ApiResponse::new(RunResponse {
        history_id,
        status: "running",
    }))
}

async fn list_certificates(
    State(state): State<HttpState>,
    ApiQuery(query): ApiQuery<CertificateQuery>,
) -> Result<ApiResponse<PageResponse<CertificateResponse>>, ApiError> {
    let sort = match query
        .sort
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        // 缺省或显式 id_desc 时用 IdDesc（与其他列表一致的 ID 降序）。
        None | Some("id_desc") => CertSort::IdDesc,
        Some("asc") | Some("ascending") => CertSort::Ascending,
        Some("desc") | Some("descending") => CertSort::Descending,
        Some(other) => {
            return Err(ApiError::validation(
                "sort",
                format!("排序方向 `{other}` 只支持 asc 或 desc"),
            ));
        }
    };
    let page = query.page.unwrap_or(1);
    let page_size = query.page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    if page == 0 || !(1..=MAX_PAGE_SIZE).contains(&page_size) {
        return Err(ApiError::validation(
            "page",
            format!("page 从 1 开始，page_size 应在 1..={MAX_PAGE_SIZE} 之间"),
        ));
    }
    let result = CertRepository::new(&state.app.db)
        .list(CertQuery {
            domain: query.domain,
            sort,
            page,
            page_size,
        })
        .await
        .map_err(ApiError::from)?;
    Ok(ApiResponse::new(PageResponse {
        items: result
            .items
            .into_iter()
            .map(CertificateResponse::from)
            .collect(),
        total: result.total,
        page: result.page,
        page_size: result.page_size,
    }))
}

async fn create_certificate(
    State(state): State<HttpState>,
    ApiJson(request): ApiJson<CertificateRequest>,
) -> Result<ApiResponse<CertificateResponse>, ApiError> {
    // 从上传的私钥文件检测算法展示名；读取或解析失败不阻断上传，留空展示。
    let key_algorithm = match FileStore::open(&state.app.config.data_dir).await {
        Ok(store) => match store.read(&request.key_pem_path).await {
            Ok(key_pem) => acmecast_cert::detect_algorithm(&key_pem)
                .ok()
                .map(|algo| algo.as_str().to_owned()),
            Err(_) => None,
        },
        Err(_) => None,
    };
    let result = CertRepository::new(&state.app.db)
        .create(CertInput {
            domains: request.domains,
            cert_pem_path: request.cert_pem_path.clone(),
            key_pem_path: request.key_pem_path.clone(),
            cert_path: Some(request.cert_pem_path.clone()),
            ca_path: None,
            fullchain_path: Some(request.cert_pem_path),
            key_path: Some(request.key_pem_path),
            fingerprint: request.fingerprint,
            issuer: request.issuer,
            not_before: request.not_before,
            not_after: request.not_after,
            acme_account_access_id: request.acme_account_access_id,
            key_algorithm,
            description: request.description,
        })
        .await
        .map_err(ApiError::from)?;
    Ok(ApiResponse::new(result.into()))
}

async fn update_certificate_description(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
    ApiJson(request): ApiJson<CertificateDescriptionRequest>,
) -> Result<ApiResponse<CertificateResponse>, ApiError> {
    let result = CertRepository::new(&state.app.db)
        .update_description(id, request.description)
        .await
        .map_err(ApiError::from)?;
    Ok(ApiResponse::new(result.into()))
}

async fn get_certificate(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<CertificateResponse>, ApiError> {
    let result = CertRepository::new(&state.app.db)
        .find(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::NOT_FOUND,
                "not_found",
                format!("证书不存在: {id}"),
            )
        })?;
    Ok(ApiResponse::new(result.into()))
}

async fn delete_certificate(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let repo = CertRepository::new(&state.app.db);
    let cert = repo
        .find(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::NOT_FOUND,
                "not_found",
                format!("证书不存在: {id}"),
            )
        })?;
    if cert.archived_at.is_none() && cert.revoked_at.is_none() {
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "conflict",
            "仅归档或吊销态的证书可删除".to_owned(),
        ));
    }

    let cert_pem_path = cert.cert_pem_path.clone();
    let key_pem_path = cert.key_pem_path.clone();
    let deleted = repo.delete(id).await.map_err(ApiError::from)?;
    if !deleted {
        return Err(ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "not_found",
            format!("证书不存在: {id}"),
        ));
    }

    // 归档/吊销态材料清理：指纹专属目录整删（含文件与目录），共享活跃目录退回逐文件。
    // 失败仅记日志不回滚已删除的记录；防逃逸由 FileStore 内 resolve 承担。
    match FileStore::open(state.app.config.data_dir.clone()).await {
        Ok(store) => {
            if let Err(error) = store.remove_material(&cert_pem_path, &key_pem_path).await {
                tracing::warn!(%error, cert_id = id, "清理证书文件与目录失败，已忽略");
            }
        }
        Err(error) => {
            tracing::warn!(%error, "打开数据目录失败，跳过文件清理");
        }
    }

    Ok(ApiResponse::new(serde_json::json!({ "deleted": true })))
}

async fn list_credentials(
    State(state): State<HttpState>,
    ApiQuery(query): ApiQuery<CredentialQuery>,
) -> Result<ApiResponse<PageResponse<CredentialResponse>>, ApiError> {
    let page = query.page.unwrap_or(1);
    let page_size = query.page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    validate_page("page", page, page_size)?;
    let mut rows = acmecast_store::entity::credential::Entity::find()
        .order_by_desc(acmecast_store::entity::credential::Column::Id)
        .all(&state.app.db)
        .await
        .map_err(|error| ApiError::from(acmecast_store::Error::from(error)))?;
    if let Some(name) = query
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let name = name.to_lowercase();
        rows.retain(|row| row.name.to_lowercase().contains(&name));
    }
    if let Some(type_id) = query
        .type_id
        .as_deref()
        .map(str::trim)
        .filter(|type_id| !type_id.is_empty())
    {
        rows.retain(|row| row.type_id == type_id);
    }
    if let Some(proxy_mode) = query
        .proxy_mode
        .as_deref()
        .map(str::trim)
        .filter(|proxy_mode| !proxy_mode.is_empty())
    {
        rows.retain(|row| row.proxy_mode == proxy_mode);
    }
    let total = rows.len() as u64;
    let items = paginate(rows, page, page_size)
        .into_iter()
        .map(CredentialResponse::from)
        .collect();
    Ok(ApiResponse::new(PageResponse {
        items,
        total,
        page,
        page_size,
    }))
}

async fn get_credential(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<CredentialDetailResponse>, ApiError> {
    let row = acmecast_store::entity::credential::Entity::find_by_id(id)
        .one(&state.app.db)
        .await
        .map_err(|error| ApiError::from(acmecast_store::Error::from(error)))?
        .ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::NOT_FOUND,
                "not_found",
                format!("凭据不存在: {id}"),
            )
        })?;
    // 编辑回填需要现值；没有加密密钥就连值都解不出来（也从来存不进去）。
    let cipher = state.runtime.cipher.as_ref().ok_or_else(|| {
        ApiError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "configuration_error",
            "未配置凭据加密密钥，无法读取凭据字段",
        )
    })?;
    let plaintext = cipher
        .decrypt_string(&row.encrypted_fields)
        .map_err(ApiError::from)?;
    let fields: serde_json::Value = serde_json::from_str(&plaintext).map_err(|error| {
        ApiError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "deserialization_error",
            error.to_string(),
        )
    })?;
    Ok(ApiResponse::new(CredentialDetailResponse {
        id: row.id,
        name: row.name,
        capabilities: if acmecast_store::capability::is_controlled(&row.type_id) {
            acmecast_store::capability::parse(&row.capabilities)
        } else {
            Vec::new()
        },
        type_id: row.type_id,
        fields,
        remark: row.remark,
        // 详情已解密 `fields`，但 `proxy_mode` 读明文列即可，不重复解析。
        proxy_mode: row.proxy_mode,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }))
}

async fn create_credential(
    State(state): State<HttpState>,
    ApiJson(request): ApiJson<CredentialRequest>,
) -> Result<ApiResponse<CredentialResponse>, ApiError> {
    save_credential(&state, None, request)
        .await
        .map(ApiResponse::new)
}

async fn update_credential(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
    ApiJson(request): ApiJson<CredentialRequest>,
) -> Result<ApiResponse<CredentialResponse>, ApiError> {
    save_credential(&state, Some(id), request)
        .await
        .map(ApiResponse::new)
}

async fn save_credential(
    state: &HttpState,
    id: Option<i64>,
    request: CredentialRequest,
) -> Result<CredentialResponse, ApiError> {
    let name = request.name.trim();
    if name.is_empty() {
        return Err(ApiError::validation("name", "凭据名称不能为空"));
    }
    let credential_type = state
        .runtime
        .credential_registry
        .require(request.type_id.trim())
        .map_err(ApiError::from)?;
    credential_type
        .validate(&request.fields)
        .map_err(ApiError::from)?;
    // 保存前统一去掉字符串字段的首尾空白：凭据通常从剪贴板粘贴，带上的
    // 换行/空格会让厂商 API 回「认证失败」，而且存进去就一直是脏的。
    let fields = trim_credential_strings(&request.fields);
    // 出网代理模式明文冗余列：从归一化后的 `fields` 提取，口径与运行时
    // `transport_for_credentials` 一致（旧 `proxy_url` 有值视为 custom）。
    // 仅供列表展示，运行时行为仍读加密字段。
    let proxy_mode = acmecast_core::ProxyMode::from_credentials(&fields)
        .as_str()
        .to_owned();
    let cipher = state.runtime.cipher.as_ref().ok_or_else(|| {
        ApiError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "configuration_error",
            "未配置凭据加密密钥，拒绝保存凭据",
        )
    })?;
    let encrypted_fields = cipher
        .encrypt_string(&serde_json::to_string(&fields).map_err(|error| {
            ApiError::new(
                axum::http::StatusCode::BAD_REQUEST,
                "serialization_error",
                error.to_string(),
            )
        })?)
        .map_err(ApiError::from)?;
    // 备注非敏感但同样去首尾空白：粘贴带换行会让列表显示错位。
    let remark = request
        .remark
        .as_deref()
        .map(str::trim)
        .filter(|remark| !remark.is_empty())
        .unwrap_or("")
        .to_owned();
    // 能力标记仅受控类型生效；校验与归一化见 `resolve_capabilities_text`。
    let capabilities =
        resolve_capabilities_text(request.type_id.trim(), request.capabilities.as_deref())?;
    let now = Utc::now();
    let row = match id {
        Some(id) => {
            let existing = acmecast_store::entity::credential::Entity::find_by_id(id)
                .one(&state.app.db)
                .await
                .map_err(|error| ApiError::from(acmecast_store::Error::from(error)))?
                .ok_or_else(|| {
                    ApiError::new(
                        axum::http::StatusCode::NOT_FOUND,
                        "not_found",
                        format!("凭据不存在: {id}"),
                    )
                })?;
            acmecast_store::entity::credential::ActiveModel {
                id: Set(existing.id),
                name: Set(name.to_owned()),
                type_id: Set(request.type_id.trim().to_owned()),
                encrypted_fields: Set(encrypted_fields),
                remark: Set(remark),
                capabilities: Set(capabilities),
                proxy_mode: Set(proxy_mode),
                updated_at: Set(now),
                ..Default::default()
            }
            .update(&state.app.db)
            .await
            .map_err(|error| ApiError::from(acmecast_store::Error::from(error)))?
        }
        None => acmecast_store::entity::credential::ActiveModel {
            name: Set(name.to_owned()),
            type_id: Set(request.type_id.trim().to_owned()),
            encrypted_fields: Set(encrypted_fields),
            remark: Set(remark),
            capabilities: Set(capabilities),
            proxy_mode: Set(proxy_mode),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&state.app.db)
        .await
        .map_err(|error| ApiError::from(acmecast_store::Error::from(error)))?,
    };
    Ok(row.into())
}

/// 把请求中的能力输入归一化为库存储文本。
///
/// 受控类型（tencent/cloudflare/aliyun）：未传按双能力容错（旧前端兼容）；
/// 空数组或白名单外取值 400 且 `field=capabilities`。非受控类型忽略输入，
/// 落库空数组。
fn resolve_capabilities_text(
    type_id: &str,
    capabilities: Option<&[String]>,
) -> Result<String, ApiError> {
    if !acmecast_store::capability::is_controlled(type_id) {
        return Ok("[]".to_owned());
    }
    let Some(items) = capabilities else {
        return Ok(acmecast_store::capability::DEFAULT_CAPABILITIES_TEXT.to_owned());
    };
    if items.is_empty()
        || items.iter().any(|item| {
            !matches!(
                item.as_str(),
                acmecast_store::capability::DNS | acmecast_store::capability::DEPLOY
            )
        })
    {
        return Err(ApiError::validation(
            "capabilities",
            "能力仅支持 dns / deploy，且至少选择一项",
        ));
    }
    Ok(acmecast_store::capability::to_text(
        items.iter().map(String::as_str),
    ))
}

/// 递归去掉凭据 JSON 里所有字符串的首尾空白。
///
/// 与 `parse_credentials` 侧的处理保持同一语义：读取时也 trim，这样
/// 在此修复之前已经存脏的凭据同样能被救回来。
fn trim_credential_strings(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => serde_json::Value::String(text.trim().to_owned()),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(trim_credential_strings).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), trim_credential_strings(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

async fn delete_credential(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let cipher = state.runtime.cipher.as_ref().ok_or_else(|| {
        ApiError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "configuration_error",
            "未配置凭据加密密钥，拒绝操作凭据",
        )
    })?;
    let store = CredentialStore::new(
        &state.app.db,
        Arc::clone(&state.runtime.credential_registry),
        Arc::clone(cipher),
    );
    store.delete(id).await.map_err(ApiError::from)?;
    Ok(ApiResponse::new(serde_json::json!({ "deleted": true })))
}

async fn test_credential(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<ConnectivityResponse>, ApiError> {
    let cipher = state.runtime.cipher.as_ref().ok_or_else(|| {
        ApiError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "configuration_error",
            "未配置凭据加密密钥，拒绝测试凭据",
        )
    })?;
    let store = CredentialStore::new(
        &state.app.db,
        Arc::clone(&state.runtime.credential_registry),
        Arc::clone(cipher),
    );
    let resolved = store.resolve(id).await.map_err(ApiError::from)?;
    let kind = state
        .runtime
        .credential_registry
        .require(&resolved.type_id)
        .map_err(ApiError::from)?;
    // 探测接口与凭据声明的用途匹配：把能力标签一并交给类型，
    // 腾讯云凭据据此在 DNSPod / SSL 探测接口间分派。
    let outcome = kind
        .test_connectivity(&resolved.fields, &resolved.capabilities)
        .await;
    let response = match outcome {
        ConnectivityOutcome::Ok => ConnectivityResponse {
            status: "ok",
            reason: None,
        },
        ConnectivityOutcome::Unavailable { reason } => ConnectivityResponse {
            status: "unavailable",
            reason: Some(reason),
        },
        ConnectivityOutcome::NotTestable => ConnectivityResponse {
            status: "not_testable",
            reason: None,
        },
    };
    Ok(ApiResponse::new(response))
}

/// 调度配置响应。
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ScheduleResponse {
    /// 所属流水线。
    pub pipeline_id: i64,
    /// cron 表达式原文。
    pub cron: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 停机补跑策略。
    pub catch_up: bool,
    /// 负责续期的域名集合。
    pub renewal_domains: Option<Vec<String>>,
    /// 调度级续期阈值（1-90 天）；None 表示回退全局阈值。
    pub renewal_threshold_days: Option<i32>,
    /// 上次触发时间。
    pub last_triggered_at: Option<DateTime<Utc>>,
    /// 下次预计触发时间。
    pub next_trigger_at: Option<DateTime<Utc>>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 新建调度请求。
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct ScheduleCreateRequest {
    /// 所属流水线。
    pub pipeline_id: i64,
    /// cron 表达式（5 或 6 段）；`None`/空表示不按 cron 触发。
    #[serde(default)]
    pub cron: Option<String>,
    /// 是否启用。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 停机补跑策略：追赶最近一次。
    #[serde(default)]
    pub catch_up: bool,
    /// 负责续期的域名集合。
    #[serde(default)]
    pub renewal_domains: Option<Vec<String>>,
    /// 调度级续期阈值（1-90 天）；None 表示回退全局阈值。
    #[serde(default)]
    pub renewal_threshold_days: Option<i32>,
}

fn default_true() -> bool {
    true
}

fn schedule_response(config: acmecast_store::repository::ScheduleConfig) -> ScheduleResponse {
    ScheduleResponse {
        pipeline_id: config.pipeline_id,
        cron: config.cron,
        enabled: config.enabled,
        catch_up: config.catch_up,
        renewal_domains: config.renewal_domains,
        renewal_threshold_days: config.renewal_threshold_days,
        last_triggered_at: config.last_triggered_at,
        next_trigger_at: config.next_trigger_at,
        updated_at: config.updated_at,
    }
}

/// 全部调度配置。
async fn list_schedules(
    State(state): State<HttpState>,
) -> Result<ApiResponse<Vec<ScheduleResponse>>, ApiError> {
    let configs = acmecast_store::repository::ScheduleRepository::new(&state.app.db)
        .list_all()
        .await
        .map_err(ApiError::from)?;
    Ok(ApiResponse::new(
        configs.into_iter().map(schedule_response).collect(),
    ))
}

/// 新建一条调度配置（含 cron 语法校验，非法时拒绝保存）。
async fn create_schedule(
    State(state): State<HttpState>,
    ApiJson(request): ApiJson<ScheduleCreateRequest>,
) -> Result<ApiResponse<ScheduleResponse>, ApiError> {
    let config = acmecast_store::repository::ScheduleRepository::new(&state.app.db)
        .save(
            request.pipeline_id,
            acmecast_store::repository::ScheduleInput {
                cron: request.cron,
                enabled: request.enabled,
                catch_up: request.catch_up,
                renewal_domains: request.renewal_domains,
                renewal_threshold_days: request.renewal_threshold_days,
            },
            state.app.config.scheduler_tz,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(ApiResponse::new(schedule_response(config)))
}

/// 删除调度并联动清理触发记录（`DELETE /api/schedules/{pipeline_id}`）。
///
/// 先删调度行——不存在时回 404。删成功后清理该 `pipeline_id` 的全部
/// 触发记录，避免孤儿审计数据残留。两步串行、无事务：即使清日志失败，
/// 调度已删、引擎不再装载，最差只是残留少量孤儿日志（不影响功能）。
async fn delete_schedule(
    State(state): State<HttpState>,
    Path(pipeline_id): Path<i64>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let deleted = acmecast_store::repository::ScheduleRepository::new(&state.app.db)
        .delete(pipeline_id)
        .await
        .map_err(ApiError::from)?;
    if !deleted {
        return Err(ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "not_found",
            format!("调度配置不存在: 流水线 {pipeline_id}"),
        ));
    }
    let logs_removed = acmecast_store::repository::TriggerLogRepository::new(&state.app.db)
        .delete_by_pipeline(pipeline_id)
        .await
        .map_err(ApiError::from)?;
    tracing::info!(pipeline_id, logs_removed, "调度已删除，触发记录已清理");
    Ok(ApiResponse::new(serde_json::json!({ "deleted": true })))
}

/// 全局调度响应（`global-schedule` spec）：单例配置与触发点推进字段。
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct GlobalScheduleResponse {
    /// cron 表达式原文。
    pub cron: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 停机补跑策略。
    pub catch_up: bool,
    /// 上次触发时间。
    pub last_triggered_at: Option<DateTime<Utc>>,
    /// 下次预计触发时间。
    pub next_trigger_at: Option<DateTime<Utc>>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
    /// 序列结束汇总通知的渠道：通知类凭据 ID 列表；空数组不投递。
    pub notification_channels: Vec<i64>,
    /// cron 触发点的解释时区（IANA 名）；前端 cron 预览按它对齐。
    pub timezone: String,
}

/// 全局调度保存请求（upsert 单例）。
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct GlobalScheduleSaveRequest {
    /// cron 表达式（5 或 6 段）；启用时必填。
    #[serde(default)]
    pub cron: Option<String>,
    /// 是否启用。
    #[serde(default)]
    pub enabled: bool,
    /// 停机补跑策略：追赶最近一次。
    #[serde(default)]
    pub catch_up: bool,
    /// 序列结束汇总通知的渠道：通知类凭据 ID 列表；缺省为空数组。
    #[serde(default)]
    pub notification_channels: Vec<i64>,
}

fn global_schedule_response(
    config: acmecast_store::repository::GlobalScheduleConfig,
    tz: chrono_tz::Tz,
) -> GlobalScheduleResponse {
    GlobalScheduleResponse {
        cron: config.cron,
        enabled: config.enabled,
        catch_up: config.catch_up,
        last_triggered_at: config.last_triggered_at,
        next_trigger_at: config.next_trigger_at,
        updated_at: config.updated_at,
        notification_channels: config.notification_channels,
        timezone: tz.name().to_owned(),
    }
}

/// 查询全局调度（`GET /api/schedules/global`）。
///
/// 未创建时返回默认形态（停用、无 cron）而非 404——调度页在首次配置前
/// 就能渲染全局卡片。
async fn get_global_schedule(
    State(state): State<HttpState>,
) -> Result<ApiResponse<GlobalScheduleResponse>, ApiError> {
    let config = acmecast_store::repository::GlobalScheduleRepository::new(&state.app.db)
        .get_or_default()
        .await
        .map_err(ApiError::from)?;
    Ok(ApiResponse::new(global_schedule_response(
        config,
        state.app.config.scheduler_tz,
    )))
}

/// 保存全局调度（`POST /api/schedules/global`，upsert 单例）。
async fn save_global_schedule(
    State(state): State<HttpState>,
    ApiJson(request): ApiJson<GlobalScheduleSaveRequest>,
) -> Result<ApiResponse<GlobalScheduleResponse>, ApiError> {
    validate_notification_channels(&state.app.db, &request.notification_channels).await?;
    let config = acmecast_store::repository::GlobalScheduleRepository::new(&state.app.db)
        .save(
            acmecast_store::repository::GlobalScheduleInput {
                cron: request.cron,
                enabled: request.enabled,
                catch_up: request.catch_up,
                notification_channels: request.notification_channels,
            },
            state.app.config.scheduler_tz,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(ApiResponse::new(global_schedule_response(
        config,
        state.app.config.scheduler_tz,
    )))
}

/// 触发记录查询参数。
#[derive(Debug, Clone, Deserialize, Default, ToSchema)]
pub(crate) struct TriggerLogQueryParams {
    /// 按流水线过滤。
    pub pipeline_id: Option<i64>,
    /// 页码。
    pub page: Option<u64>,
    /// 每页条数。
    pub page_size: Option<u64>,
}

/// 触发记录响应。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct TriggerLogResponse {
    /// 主键。
    pub id: i64,
    /// 被触发的流水线。
    pub pipeline_id: i64,
    /// 触发来源：`cron` / `renewal`。
    pub source: String,
    /// 触发说明（如命中的证书域名、失败原因）。
    pub detail: Option<String>,
    /// 触发时间。
    pub triggered_at: DateTime<Utc>,
}

/// 触发审计分页查询（9.7）：按触发时间倒序，可按流水线过滤。
///
/// 调度「到底有没有触发过、失败原因是什么」的排障入口——此前只能直查数据库。
async fn list_trigger_logs(
    State(state): State<HttpState>,
    ApiQuery(query): ApiQuery<TriggerLogQueryParams>,
) -> Result<ApiResponse<PageResponse<TriggerLogResponse>>, ApiError> {
    let page = query.page.unwrap_or(1).max(1);
    let page_size = query.page_size.unwrap_or(10).clamp(1, MAX_PAGE_SIZE);
    let result = acmecast_store::repository::TriggerLogRepository::new(&state.app.db)
        .list(query.pipeline_id, page, page_size)
        .await
        .map_err(ApiError::from)?;
    Ok(ApiResponse::new(PageResponse {
        items: result
            .items
            .into_iter()
            .map(|item| TriggerLogResponse {
                id: item.id,
                pipeline_id: item.pipeline_id,
                source: item.source.as_str().to_owned(),
                detail: item.detail,
                triggered_at: item.triggered_at,
            })
            .collect(),
        total: result.total,
        page: result.page,
        page_size: result.page_size,
    }))
}

/// 清空全部触发记录（9.7）：审计数据一键清理，返回实际删除行数。
async fn clear_trigger_logs(
    State(state): State<HttpState>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let removed = acmecast_store::repository::TriggerLogRepository::new(&state.app.db)
        .clear_all()
        .await
        .map_err(ApiError::from)?;
    tracing::info!(removed, "触发记录已清空");
    Ok(ApiResponse::new(serde_json::json!({ "removed": removed })))
}

async fn list_credential_types(
    State(state): State<HttpState>,
) -> Result<ApiResponse<Vec<CredentialTypeResponse>>, ApiError> {
    let types = state
        .runtime
        .credential_registry
        .list()
        .into_iter()
        .map(|credential_type| {
            Ok(CredentialTypeResponse {
                type_id: credential_type.type_id().to_owned(),
                display_name: credential_type.display_name().to_owned(),
                schema: serde_json::to_value(credential_type.fields_schema()).map_err(|error| {
                    ApiError::new(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "serialization_error",
                        error.to_string(),
                    )
                })?,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(ApiResponse::new(types))
}

async fn list_tasks(
    State(state): State<HttpState>,
) -> Result<ApiResponse<Vec<TaskTypeResponse>>, ApiError> {
    let tasks = state
        .runtime
        .step_registry
        .list()
        .into_iter()
        .map(|task| {
            let schema = task
                .input_schema()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|error| {
                    ApiError::new(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "serialization_error",
                        error.to_string(),
                    )
                })?;
            Ok(TaskTypeResponse {
                type_id: task.type_id().to_owned(),
                display_name: task.type_id().to_owned(),
                schema,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(ApiResponse::new(tasks))
}

async fn task_schema(
    State(state): State<HttpState>,
    Path(type_id): Path<String>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let task = state
        .runtime
        .step_registry
        .require(&type_id)
        .map_err(ApiError::from)?;
    let schema = task.input_schema().ok_or_else(|| {
        ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "not_found",
            format!("任务类型 `{type_id}` 未声明输入 Schema"),
        )
    })?;
    Ok(ApiResponse::new(serde_json::to_value(schema).map_err(
        |error| {
            ApiError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "serialization_error",
                error.to_string(),
            )
        },
    )?))
}

async fn list_histories(
    State(state): State<HttpState>,
    ApiQuery(query): ApiQuery<HistoryQueryParams>,
) -> Result<ApiResponse<PageResponse<HistoryResponse>>, ApiError> {
    list_histories_for(&state, query).await
}

async fn list_pipeline_histories(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
    ApiQuery(mut query): ApiQuery<HistoryQueryParams>,
) -> Result<ApiResponse<PageResponse<HistoryResponse>>, ApiError> {
    query.pipeline_id = Some(id);
    list_histories_for(&state, query).await
}

async fn list_histories_for(
    state: &HttpState,
    query: HistoryQueryParams,
) -> Result<ApiResponse<PageResponse<HistoryResponse>>, ApiError> {
    let page = query.page.unwrap_or(1).max(1);
    let page_size = query
        .page_size
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    let result = HistoryRepository::new(&state.app.db)
        .list(HistoryQuery {
            pipeline_id: query.pipeline_id,
            page,
            page_size,
        })
        .await
        .map_err(ApiError::from)?;

    // 概要级域名来自步骤表：一次取全量流水线概要建映射，避免逐条
    // 历史点查（N+1）。
    let domain_map: HashMap<i64, Vec<String>> = PipelineRepository::new(&state.app.db)
        .list()
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .map(|summary| (summary.id, summary.domains))
        .collect();

    let cache = crate::history_cache::HistoryCache::new(state.redis());
    let mut items = Vec::with_capacity(result.items.len());
    for item in result.items {
        // 对于 running 状态的历史，优先从缓存获取最新元数据
        let (status, finished_at, error_message) =
            if item.status == acmecast_store::entity::history::RunStatus::Running {
                if let Some(cached_meta) = cache.get_meta(item.id).await {
                    (
                        cached_meta.status.as_str().to_owned(),
                        cached_meta.finished_at,
                        cached_meta.error_message,
                    )
                } else {
                    (
                        item.status.as_str().to_owned(),
                        item.finished_at,
                        item.error_message,
                    )
                }
            } else {
                (
                    item.status.as_str().to_owned(),
                    item.finished_at,
                    item.error_message,
                )
            };
        items.push(HistoryResponse {
            id: item.id,
            pipeline_id: item.pipeline_id,
            domains: domain_map
                .get(&item.pipeline_id)
                .cloned()
                .unwrap_or_default(),
            trigger_source: item.trigger_source.as_str().to_owned(),
            status,
            started_at: item.started_at,
            finished_at,
            error_message,
        });
    }

    Ok(ApiResponse::new(PageResponse {
        items,
        total: result.total,
        page: result.page,
        page_size: result.page_size,
    }))
}

/// 单条运行历史（含终态与失败摘要），供详情页直接取用。
async fn get_history(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<HistoryResponse>, ApiError> {
    let cache = crate::history_cache::HistoryCache::new(state.redis());
    if let Some(meta) = cache.get_meta(id).await {
        tracing::debug!(history_id = id, "history_cache 命中: get_history");
        let domains = PipelineRepository::new(&state.app.db)
            .list()
            .await
            .map_err(ApiError::from)?
            .into_iter()
            .find(|summary| summary.id == meta.pipeline_id)
            .map(|summary| summary.domains)
            .unwrap_or_default();
        return Ok(ApiResponse::new(HistoryResponse {
            id: meta.id,
            pipeline_id: meta.pipeline_id,
            domains,
            trigger_source: meta.trigger_source.as_str().to_owned(),
            status: meta.status.as_str().to_owned(),
            started_at: meta.started_at,
            finished_at: meta.finished_at,
            error_message: meta.error_message,
        }));
    }

    tracing::debug!(history_id = id, "history_cache 未命中: get_history");
    // 直接查实体：分页接口在长历史下可能取不到目标行，按主键取才可靠。
    let row = acmecast_store::entity::history::Entity::find_by_id(id)
        .one(&state.app.db)
        .await
        .map_err(|error| ApiError::from(acmecast_store::Error::from(error)))?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("运行历史不存在: {id}"),
            )
        })?;
    let status =
        acmecast_store::entity::history::RunStatus::parse(&row.status).ok_or_else(|| {
            ApiError::from(acmecast_core::Error::Internal(format!(
                "运行历史 {id} 的状态 `{}` 无法识别",
                row.status
            )))
        })?;

    // 若运行中则回填缓存
    if status == acmecast_store::entity::history::RunStatus::Running {
        let trigger_source = match row.trigger_source.as_str() {
            "manual" => acmecast_store::entity::pipeline::TriggerSource::Manual,
            "cron" => acmecast_store::entity::pipeline::TriggerSource::Cron,
            _ => acmecast_store::entity::pipeline::TriggerSource::Renewal,
        };
        let meta = crate::history_cache::HistoryMeta {
            id: row.id,
            pipeline_id: row.pipeline_id,
            trigger_source,
            status,
            started_at: row.started_at,
            finished_at: row.finished_at,
            error_message: row.error_message.clone(),
        };
        cache.set_meta(&meta).await;
    }

    let domains = PipelineRepository::new(&state.app.db)
        .list()
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .find(|summary| summary.id == row.pipeline_id)
        .map(|summary| summary.domains)
        .unwrap_or_default();
    Ok(ApiResponse::new(HistoryResponse {
        id: row.id,
        pipeline_id: row.pipeline_id,
        domains,
        trigger_source: row.trigger_source,
        status: status.as_str().to_owned(),
        started_at: row.started_at,
        finished_at: row.finished_at,
        error_message: row.error_message,
    }))
}

async fn history_logs(
    State(state): State<HttpState>,
    Path(id): Path<i64>,
) -> Result<ApiResponse<Vec<HistoryLogResponse>>, ApiError> {
    let cache = crate::history_cache::HistoryCache::new(state.redis());
    if let Some(cached_logs) = cache.get_logs(id).await {
        tracing::debug!(history_id = id, "history_cache 命中: history_logs");
        return Ok(ApiResponse::new(
            cached_logs
                .into_iter()
                .map(|log| HistoryLogResponse {
                    step_index: log.step_index,
                    level: log.level.as_str().to_owned(),
                    message: log.message,
                    output: log.output,
                    created_at: log.created_at,
                })
                .collect(),
        ));
    }

    tracing::debug!(history_id = id, "history_cache 未命中: history_logs");
    let logs = HistoryRepository::new(&state.app.db)
        .logs_of(id)
        .await
        .map_err(ApiError::from)?;

    // 若运行中且缓存无日志，回填缓存
    let row_res = acmecast_store::entity::history::Entity::find_by_id(id)
        .one(&state.app.db)
        .await;
    if let Ok(Some(row)) = row_res {
        let is_running = row.status == acmecast_store::entity::history::RunStatus::Running.as_str();
        if is_running {
            for log in &logs {
                cache.push_log(id, log).await;
            }
        }
    }

    let resp_logs = logs
        .into_iter()
        .map(|log| HistoryLogResponse {
            step_index: log.step_index,
            level: log.level.as_str().to_owned(),
            message: log.message,
            output: log.output,
            created_at: log.created_at,
        })
        .collect();
    Ok(ApiResponse::new(resp_logs))
}

fn validate_page(field: &str, page: u64, page_size: u64) -> Result<(), ApiError> {
    if page == 0 {
        return Err(ApiError::validation(field, "页码从 1 开始"));
    }
    if !(1..=MAX_PAGE_SIZE).contains(&page_size) {
        return Err(ApiError::validation(
            "page_size",
            format!("每页条数应在 1..={MAX_PAGE_SIZE} 之间"),
        ));
    }
    Ok(())
}

fn paginate<T>(rows: Vec<T>, page: u64, page_size: u64) -> Vec<T> {
    let start = page
        .saturating_sub(1)
        .saturating_mul(page_size)
        .min(usize::MAX as u64) as usize;
    rows.into_iter()
        .skip(start)
        .take(page_size.min(usize::MAX as u64) as usize)
        .collect()
}

fn pipeline_input(request: PipelineRequest) -> PipelineInput {
    PipelineInput {
        name: request.name,
        description: request.description,
        enabled: request.enabled,
        notification_channels: request.notification_channels,
        steps: request
            .steps
            .into_iter()
            .map(|mut step| {
                if step.type_id == "cert.apply" && step.input.is_object() {
                    let obj = step.input.as_object_mut().expect("input 应为对象");
                    let needs_default = match obj.get("renew_before_days") {
                        None => true,
                        Some(serde_json::Value::Null) => true,
                        Some(serde_json::Value::String(s)) if s.trim().is_empty() => true,
                        _ => false,
                    };
                    if needs_default {
                        obj.insert("renew_before_days".to_owned(), serde_json::json!(30));
                    }
                }
                PipelineStepInput {
                    type_id: step.type_id,
                    input: step.input,
                    enabled: step.enabled,
                }
            })
            .collect(),
    }
}

fn empty_object() -> serde_json::Value {
    serde_json::json!({})
}

fn default_enabled() -> bool {
    true
}

impl From<acmecast_store::entity::cert::Model> for CertificateResponse {
    fn from(model: acmecast_store::entity::cert::Model) -> Self {
        Self {
            id: model.id,
            domains: model.domain_set(),
            cert_pem_path: model.cert_pem_path.clone(),
            key_pem_path: model.key_pem_path.clone(),
            ca_path: model.ca_path,
            fullchain_path: model.fullchain_path,
            key_path: model.key_path,
            fingerprint: model.fingerprint,
            issuer_organization: model
                .issuer
                .as_deref()
                .and_then(acmecast_cert::organization_from_dn),
            issuer: model.issuer,
            not_before: model.not_before,
            not_after: model.not_after,
            acme_account_access_id: model.acme_account_access_id,
            revoked_at: model.revoked_at,
            archived_at: model.archived_at,
            key_algorithm: model.key_algorithm,
            description: model.description,
            created_at: model.created_at,
            updated_at: model.updated_at,
        }
    }
}

impl From<acmecast_store::entity::credential::Model> for CredentialResponse {
    fn from(model: acmecast_store::entity::credential::Model) -> Self {
        // 受控类型解析并归一化（存量缺省视为双能力）；非受控不返回能力。
        let capabilities = if acmecast_store::capability::is_controlled(&model.type_id) {
            acmecast_store::capability::parse(&model.capabilities)
        } else {
            Vec::new()
        };
        Self {
            id: model.id,
            name: model.name,
            type_id: model.type_id,
            remark: model.remark,
            capabilities,
            proxy_mode: model.proxy_mode,
            created_at: model.created_at,
            updated_at: model.updated_at,
        }
    }
}

/// 构造默认凭据注册表，供没有自定义装配的服务使用。
///
/// `proxy_url` 是全局出网代理（`[proxy] url` / `ACMECAST_PROXY_URL`）：
/// 注入 DNS 提供商凭据类型，供 `proxy_mode=inherit` 的凭据在连通性
/// 测试里继承——与正式挑战调用走同一份全局代理（spec：连通性测试
/// MUST 走与正式调用相同的 transport）。留空即直连。
#[must_use]
pub(crate) fn default_credential_registry(proxy_url: Option<&str>) -> Arc<CredentialRegistry> {
    let mut registry = CredentialRegistry::new();
    registry
        .register(AcmeAccountType::new().with_global_proxy(proxy_url))
        .expect("默认 ACME 凭据类型不应重复注册");
    // DNS 提供商凭据：cert.apply 的 DNS-01 需要按类型创建它们，注册后
    // 前端凭据页与流水线的 dns_credential_id 下拉才有来源。
    registry
        .register(CloudflareCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置 Cloudflare 凭据类型不应重复注册");
    registry
        .register(AliyunCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置阿里云凭据类型不应重复注册");
    registry
        .register(TencentCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置腾讯云凭据类型不应重复注册");
    registry
        .register(TencentEoCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置腾讯云 EdgeOne 凭据类型不应重复注册");
    registry
        .register(AcmeDnsCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置 acme-dns 凭据类型不应重复注册");
    // SSH 主机档案：cert.deploy 的 SSH 配置引用它，注册后凭据页才能
    // 创建/测试档案，部署配置也才能从「每次手抄」变成「选一份档案」。
    registry
        .register(SshHostCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置 SSH 主机凭据类型不应重复注册");
    registry
        .register(acmecast_access::S3CredentialType::default().with_global_proxy(proxy_url))
        .expect("内置 S3 凭据类型不应重复注册");
    registry
        .register(acmecast_access::WebdavCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置 WebDAV 凭据类型不应重复注册");
    // 通知凭据：流水线运行结束时按 `notification_channels` 解析它们投递
    // 简讯，注册后凭据页才能创建/测试，流水线「通知」多选才有来源。
    registry
        .register(FeishuCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置飞书通知凭据类型不应重复注册");
    registry
        .register(DingtalkCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置钉钉通知凭据类型不应重复注册");
    registry
        .register(GenericCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置通用 Webhook 通知凭据类型不应重复注册");
    registry
        .register(EmailCredentialType::default().with_global_proxy(proxy_url))
        .expect("内置邮件通知凭据类型不应重复注册");
    Arc::new(registry)
}

/// 构造默认任务注册表。
#[must_use]
pub(crate) fn default_step_registry() -> Arc<StepRegistry> {
    Arc::new(StepRegistry::new())
}

#[cfg(test)]
mod capability_tests {
    use super::resolve_capabilities_text;
    use acmecast_store::capability;

    fn err_field(result: Result<String, crate::response::ApiError>) -> String {
        let error = result.expect_err("应被拒绝");
        error.body().field.clone().expect("校验错误应携带 field")
    }

    #[test]
    fn controlled_type_accepts_valid_capabilities() {
        // 合法：归一化排序后落库（与规格「更新为 ["dns","deploy"] 原样返回」一致）。
        assert_eq!(
            resolve_capabilities_text(
                "cloud.tencent",
                Some(&["deploy".to_owned(), "dns".to_owned()])
            )
            .unwrap(),
            r#"["dns","deploy"]"#
        );
        assert_eq!(
            resolve_capabilities_text("cloud.cloudflare", Some(&["dns".to_owned()])).unwrap(),
            r#"["dns"]"#
        );
    }

    #[test]
    fn controlled_type_defaults_when_omitted() {
        // 未传视为双能力（旧前端兼容）。
        assert_eq!(
            resolve_capabilities_text("cloud.aliyun", None).unwrap(),
            capability::DEFAULT_CAPABILITIES_TEXT
        );
    }

    #[test]
    fn controlled_type_rejects_empty_and_illegal_values() {
        // 空数组与非法取值 400，field 指向 capabilities。
        assert_eq!(
            err_field(resolve_capabilities_text("cloud.tencent", Some(&[]))),
            "capabilities"
        );
        assert_eq!(
            err_field(resolve_capabilities_text(
                "cloud.tencent",
                Some(&["admin".to_owned()])
            )),
            "capabilities"
        );
        assert_eq!(
            err_field(resolve_capabilities_text(
                "cloud.cloudflare",
                Some(&["dns".to_owned(), "bogus".to_owned()])
            )),
            "capabilities"
        );
    }

    #[test]
    fn uncontrolled_type_ignores_capabilities() {
        // 非受控类型忽略输入，落库空数组。
        for type_id in ["dns.tencent-eo", "deploy.ssh", "acme.account"] {
            assert_eq!(
                resolve_capabilities_text(type_id, Some(&["dns".to_owned()])).unwrap(),
                "[]"
            );
            assert_eq!(resolve_capabilities_text(type_id, None).unwrap(), "[]");
        }
    }
}
