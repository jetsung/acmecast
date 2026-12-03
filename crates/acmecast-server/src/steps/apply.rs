//! `cert.apply`：向 ACME CA 申请证书并内置入库。
//!
//! 一次执行完成「建账号（或复用）→ 下单 → 完成挑战 → 提交 CSR → 拿到证书链
//! → 入库（归档旧证书、落盘 `certs/ssl/` 4 文件、新建库记录）」，产物
//! `cert_pem`／`key_pem`／`domains`／`fingerprint`／`cert_id` 交给后续的部署步骤。
//!
//! 账号凭据按标识从凭据系统取：**首次使用时注册**，签发的账号凭据写回凭据
//! 记录，之后的运行都复用同一账号——每次运行注册新账号既浪费又可能撞上
//! CA 的账号配额。

use std::path::PathBuf;
use std::sync::Arc;

use acmecast_access::{AcmeAccountFields, AcmeAccountType};
use acmecast_acme::{AccountMode, AcmeService, EstablishAccountInput};
use acmecast_dns::{
    AuthoritativeResolver, ChallengeKind as DnsChallengeKind, DnsProviderRegistry,
    PropagationPolicy, ProxyMode, ResolverEntry, TxtRecord, challenge_record_name,
    challenge_write_name, ensure_kind_covers, load_extended_resolvers, proxy_log_target,
    proxy_url_from_credentials, wait_until_visible_phased,
};
use acmecast_pipeline::{PipelineStep, Result, StepContext, StepOutput};
use acmecast_store::FileStore;
use acmecast_store::repository::{CertInput, CertRepository};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::domain_error;

/// 申请密钥与证书的算法类型。
///
/// 显式 `rename` 而不靠 `rename_all`：`EcdsaP256` 这类带数字的变体在
/// snake_case 下的分词结果不可靠（见 `DnsChallengeKind` 的先例）。
/// CA 是否接受所选算法的 CSR 由 CA 决定，拒绝时按其错误如实上报。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum CertKeyAlgorithm {
    /// ECDSA on NIST P-256（缺省，与旧版行为一致）。
    #[default]
    #[serde(rename = "ecdsa_p256")]
    EcdsaP256,
    /// ECDSA on NIST P-384。
    #[serde(rename = "ecdsa_p384")]
    EcdsaP384,
    /// Ed25519。
    #[serde(rename = "ed25519")]
    Ed25519,
    /// RSA 2048。
    #[serde(rename = "rsa2048")]
    Rsa2048,
}

impl CertKeyAlgorithm {
    /// 对应的 rcgen 签名算法——决定密钥类型与 CSR 的签名算法，
    /// CA 据此签发同类型的证书。
    #[must_use]
    pub fn signature_algorithm(self) -> &'static rcgen::SignatureAlgorithm {
        match self {
            Self::EcdsaP256 => &rcgen::PKCS_ECDSA_P256_SHA256,
            Self::EcdsaP384 => &rcgen::PKCS_ECDSA_P384_SHA384,
            Self::Ed25519 => &rcgen::PKCS_ED25519,
            Self::Rsa2048 => &rcgen::PKCS_RSA_SHA256,
        }
    }

    /// 日志里的展示名（与证书详情的算法文案一致）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EcdsaP256 => "ECDSA P-256",
            Self::EcdsaP384 => "ECDSA P-384",
            Self::Ed25519 => "Ed25519",
            Self::Rsa2048 => "RSA 2048",
        }
    }
}

/// `cert.apply` 的输入。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AcmeApplyInput {
    /// 要申请的域名集合；通配符（`*.example.com`）会被强制走 DNS-01。
    pub domains: Vec<String>,
    /// 申请密钥与证书的算法；缺省 ECDSA P-256。密钥类型在签发时即固定，
    /// 无法事后更改。
    #[serde(default)]
    #[schemars(default = "default_key_algorithm")]
    pub key_algorithm: CertKeyAlgorithm,
    /// 挑战类型。当前只支持 DNS-01——HTTP-01 的投放通道尚未提供。
    /// 缺省即 DNS-01：新建流水线的表单预填，存量配置缺字段时同样回填。
    #[serde(default = "default_challenge")]
    #[schemars(default = "default_challenge")]
    pub challenge: DnsChallengeKind,
    /// ACME 账号凭据标识（`acme.account` 类型）。
    pub account_credential_id: i64,
    /// DNS 提供商凭据标识；提供商由凭据 `type_id` 决定（如 `cloudflare`
    /// 类型凭据 → Cloudflare 提供商）。留空（或未填）时自动选择——
    /// 遍历凭据库中 DNS 类凭据，逐个探测 zone 托管，取第一个通过的。
    /// DNS-01 时需要。
    #[serde(default)]
    pub dns_credential_id: Option<i64>,
    /// DNS zone；显式配置优先。`domains` 配置多个域名时必须显式配置
    /// （各域名需同属该 zone）。留空时仅当「去掉第一段后仍是合法 zone」
    /// 才自动推导（`a.example.com` → `example.com`）；注册域本身
    /// （`example.test`）与通配符注册域（`*.example.test`）无法可靠推导，
    /// 会在执行时报错要求显式配置。
    #[serde(default)]
    pub dns_zone: Option<String>,
    /// DNS domain-alias 模式：CNAME 形如
    /// `_acme-challenge.a.com → myalias.b.com` 时，填 CNAME 目标 FQDN
    /// （`myalias.b.com`，**不带** `_acme-challenge.` 前缀）。填写后挑战记录
    /// 的写入名直接取该值，此时 `dns_zone` 必填（记录所属 zone 无法从任意
    /// alias 可靠推导）。留空走 challenge-alias / 同 zone 模式，写入名仍为
    /// `_acme-challenge.<dns_zone>`。
    #[serde(default)]
    pub dns_alias: Option<String>,
    /// 是否等待 TXT 记录在公共解析器可见后再让 CA 验证。
    ///
    /// 使用内网 DNS（解析器查不到）时应关闭——否则会白等到超时。
    #[serde(default = "default_true")]
    pub wait_propagation: bool,
    /// 账号联系人；裸邮箱或 `mailto:` URI 均可（前缀由服务端注册账号时自动补全）。
    /// 仅首次注册账号时使用。
    #[serde(default)]
    pub contacts: Vec<String>,
    /// 跳过 CA 的 TLS 证书校验。仅用于自签测试 CA（如 pebble）；
    /// 生产 CA 保持默认 `false`，关闭校验等于放弃对 CA 身份的确认。
    #[serde(default)]
    pub insecure_skip_verify: bool,
    /// 到期前 N 天自动续期；缺省/空值时按 30 补齐，0 表示跳过过期校验，其余仅接受大于 0 的整数。
    #[serde(default = "default_renew_before_days")]
    #[schemars(default = "default_renew_before_days")]
    pub renew_before_days: Option<i32>,
}

fn default_renew_before_days() -> Option<i32> {
    Some(30)
}

fn default_true() -> bool {
    true
}

/// `key_algorithm` 的 schema 缺省值：表单无值时预填，保存的配置显式携带
/// `ecdsa_p256` 而不是靠运行时回退（schemars 不会为 enum 的 `#[default]`
/// 变体生成 schema default）。
fn default_key_algorithm() -> CertKeyAlgorithm {
    CertKeyAlgorithm::EcdsaP256
}

/// `challenge` 的 schema 缺省值：唯一支持的模式，新建流水线预填 DNS-01，
/// 存量配置缺 `challenge` 字段时反序列化同样回填到这里。
fn default_challenge() -> DnsChallengeKind {
    DnsChallengeKind::Dns01
}

/// ACME 申请步骤。
#[derive(Debug)]
pub struct CertApplyStep {
    dns: Arc<DnsProviderRegistry>,
    /// DNS-01 传播等待策略；来自服务配置的 `[propagation]` 段，
    /// 装配期注入——它是系统级调优，不属于步骤输入。
    propagation: PropagationPolicy,
    /// `config.toml` 的 `[[resolvers]]` 条目；传播等待的阶段 2/3
    /// 用它扩展内置解析器集合。
    resolver_entries: Vec<ResolverEntry>,
    /// 全局出网代理 URL（`[proxy] url` / `ACMECAST_PROXY_URL`，
    /// 合并优先级 `builtin < config.toml < env`）。两个消费者：
    /// DoH 解析器传输层（直连失败时经它回退）与提供商侧
    /// `proxy_mode=inherit` 的凭据（经 DNS 注册表注入）。
    /// `None` 即直连。
    proxy_url: Option<String>,
    /// 证书库读取句柄：到期检测在任意触发来源的 `cert.apply` 步骤中
    /// 按库中已存证书的 `not_after` 与 `renew_before_days` 决定是否跳过。
    /// `renew_before_days=0` 视为强制更新，跳过到期检测。
    db: Option<sea_orm::DatabaseConnection>,
    /// 数据目录根路径：跳过分支需从库中证书记录的路径读取 PEM 以注入下游产物。
    data_dir: Option<PathBuf>,
}

impl CertApplyStep {
    /// 用 DNS 提供商注册表装配，传播等待取默认策略。
    #[must_use]
    pub fn new(dns: Arc<DnsProviderRegistry>) -> Self {
        Self::with_policy(dns, PropagationPolicy::default())
    }

    /// 用 DNS 提供商注册表与显式传播等待策略装配。
    #[must_use]
    pub fn with_policy(dns: Arc<DnsProviderRegistry>, propagation: PropagationPolicy) -> Self {
        Self {
            dns,
            propagation,
            resolver_entries: Vec::new(),
            proxy_url: None,
            db: None,
            data_dir: None,
        }
    }

    /// 以证书库句柄装配（到期检测在步骤内可查库）。
    #[must_use]
    pub fn with_db(dns: Arc<DnsProviderRegistry>, db: sea_orm::DatabaseConnection) -> Self {
        Self {
            dns,
            propagation: PropagationPolicy::default(),
            resolver_entries: Vec::new(),
            proxy_url: None,
            db: Some(db),
            data_dir: None,
        }
    }

    /// 以传播策略与证书库句柄装配。
    #[must_use]
    pub fn with_policy_and_db(
        dns: Arc<DnsProviderRegistry>,
        propagation: PropagationPolicy,
        db: sea_orm::DatabaseConnection,
    ) -> Self {
        Self {
            dns,
            propagation,
            resolver_entries: Vec::new(),
            proxy_url: None,
            db: Some(db),
            data_dir: None,
        }
    }

    /// 以传播策略、解析器扩展条目与证书库句柄装配。
    #[must_use]
    pub fn with_policy_resolvers_and_db(
        dns: Arc<DnsProviderRegistry>,
        propagation: PropagationPolicy,
        resolver_entries: Vec<ResolverEntry>,
        db: sea_orm::DatabaseConnection,
    ) -> Self {
        Self {
            dns,
            propagation,
            resolver_entries,
            proxy_url: None,
            db: Some(db),
            data_dir: None,
        }
    }

    /// 以传播策略、解析器扩展条目、证书库句柄与数据目录装配（跳过时可注入产物）。
    #[must_use]
    pub fn with_policy_resolvers_db_and_data_dir(
        dns: Arc<DnsProviderRegistry>,
        propagation: PropagationPolicy,
        resolver_entries: Vec<ResolverEntry>,
        db: sea_orm::DatabaseConnection,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            dns,
            propagation,
            resolver_entries,
            proxy_url: None,
            db: Some(db),
            data_dir: Some(data_dir),
        }
    }

    /// 设置全局出网代理（`[proxy] url` / `ACMECAST_PROXY_URL`）。
    ///
    /// 两个消费者都经这一步拿到同一份取值：传播等待的 DoH 解析器
    /// （直连失败时经它回退）与 DNS 注册表里 `proxy_mode=inherit`
    /// 的提供商凭据。留空/未配即直连。
    #[must_use]
    pub fn with_proxy_url(mut self, proxy_url: Option<impl Into<String>>) -> Self {
        self.proxy_url = proxy_url.map(Into::into);
        self
    }

    /// 传播等待的 DoH 解析器传输层：按全局代理构建（配置了走代理，
    /// 直连失败的端点经它回退），未配则直连。
    ///
    /// 凭据的出网客户端由各提供商独立构建（经注册表注入全局代理），
    /// 不走这里——该配置仅作用于 DoH 解析器。
    fn doh_http(&self) -> acmecast_dns::Result<Arc<dyn acmecast_dns::HttpTransport>> {
        acmecast_dns::doh_transport_from(self.proxy_url.as_deref())
            .map_err(|e| acmecast_dns::Error::provider(format!("构造解析器客户端: {e}")))
    }
}

/// 凭据真实生效的代理 URL：`direct`→直连；`inherit`→非空全局代理；
/// `custom`→凭据自带 `proxy_url`（存量凭据无 `proxy_mode` 时按旧
/// `proxy_url` 有无归一化）。与 `transport_for_credentials` 的分支口径一致。
pub(crate) fn credential_effective_proxy(
    credentials: &serde_json::Value,
    global_proxy_url: Option<&str>,
) -> Option<String> {
    match ProxyMode::from_credentials(credentials) {
        ProxyMode::Direct => None,
        ProxyMode::Inherit => global_proxy_url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        ProxyMode::Custom => proxy_url_from_credentials(credentials),
    }
}

#[allow(dead_code)]
async fn resolve_cert_not_after_db(
    db: &sea_orm::DatabaseConnection,
    domains: &[String],
) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    let existing = acmecast_store::repository::CertRepository::new(db)
        .find_by_domains(domains)
        .await
        .map_err(|e| {
            acmecast_pipeline::Error::Core(acmecast_core::Error::Internal(format!(
                "查询证书库失败: {e}"
            )))
        })?;
    let Some(cert) = existing else {
        return Ok(None);
    };
    if cert.revoked_at.is_some() {
        return Ok(None);
    }
    Ok(Some(cert.not_after))
}

async fn resolve_cert_not_after(
    _ctx: &StepContext<'_>,
    _domains: &[String],
) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    Ok(None)
}

#[async_trait::async_trait]
impl PipelineStep for CertApplyStep {
    fn type_id(&self) -> &'static str {
        "cert.apply"
    }

    fn input_schema(&self) -> Option<schemars::Schema> {
        let mut schema = schemars::schema_for!(AcmeApplyInput);
        // 布局编排（前端 SchemaForm 求值，orderedEntries 严格按列出的顺序排）：
        // 账号与挑战类型一行，联系人独占一行（数组默认整行），
        // DNS 部分两两同行——`dns_credential_id | dns_alias`、`domains | dns_zone`
        // （domains 是数组字段，默认整行，靠 x-half-width 压成半宽）；
        // 其余字段（算法、传播等待等）按原相对顺序收尾。
        // 结构变化时宁可少注入也不丢 schema。
        if schema.as_object().is_some() {
            schema.insert(
                "x-field-order".to_owned(),
                serde_json::json!([
                    "account_credential_id",
                    "challenge",
                    "contacts",
                    "dns_credential_id",
                    "dns_alias",
                    "domains",
                    "dns_zone",
                    "key_algorithm",
                    "wait_propagation",
                    "insecure_skip_verify",
                    "renew_before_days",
                ]),
            );
        }
        let Some(properties) = schema
            .as_object_mut()
            .and_then(|root| root.get_mut("properties"))
            .and_then(|v| v.as_object_mut())
        else {
            return Some(schema);
        };
        if let Some(domains) = properties
            .get_mut("domains")
            .and_then(|v| v.as_object_mut())
        {
            domains.insert("x-half-width".to_owned(), serde_json::json!(true));
        }
        // `domains` 配置多个域名时 `dns_zone` 必填：条件由前端 SchemaForm
        // 求值（与 ACME 账号凭据 `directory_url` 的 Equals 同通道）。`dns_zone`
        // 是 Option，schemars 出来是 anyOf 包裹的顶层节点——扩展挂在它上面，
        // 前端解包 anyOf 时会原样保留。结构变化时宁可少注入也不丢 schema。
        if let Some(zone) = properties
            .get_mut("dns_zone")
            .and_then(|v| v.as_object_mut())
        {
            zone.insert(
                "x-required-when".to_owned(),
                // 两个必填条件的并集：多域名，或 dns_alias 填了值
                // （domain-alias 模式下 dns_zone 无法推导，必须显式给出）。
                serde_json::json!({ "Or": [
                    { "MinItems": { "field": "domains", "count": 2 } },
                    { "Not": { "Empty": "dns_alias" } },
                ]}),
            );
        }
        // `key_algorithm` 的枚举值是 snake_case 配置串，下拉里直接显示可读性
        // 差——展示名挂在字段节点上（schemars 会把带说明的字段包成
        // `allOf: [$ref]`，前端解包时外层属性原样保留，与 dns_zone 同通道）。
        if let Some(alg) = properties
            .get_mut("key_algorithm")
            .and_then(|v| v.as_object_mut())
        {
            alg.insert(
                "x-enum-labels".to_owned(),
                serde_json::json!({
                    "ecdsa_p256": "ECDSA P-256",
                    "ecdsa_p384": "ECDSA P-384",
                    "ed25519": "Ed25519",
                    "rsa2048": "RSA 2048",
                }),
            );
        }
        // `challenge` 收窄为唯一值：HTTP-01 尚无投放通道（仅有材料计算能力），
        // 输入层不再暴露 http-01——下拉恒为 DNS-01，schema enum 直接拒绝
        // http-01 提交。协议层的 `ChallengeKind` 与 `ensure_kind_covers` 的
        // HTTP-01 分支保留，未来恢复投放通道时只需放开这里。
        if let Some(challenge) = properties
            .get_mut("challenge")
            .and_then(|v| v.as_object_mut())
        {
            let description = challenge.get("description").cloned();
            // 整体替换会丢掉 schemars 生成的 metadata（说明与缺省值）——重建：
            // 保留原说明，唯一候选即缺省，`default` 供新建流水线的表单预填。
            let mut node = serde_json::Map::new();
            if let Some(description) = description {
                node.insert("description".to_owned(), description);
            }
            node.insert("default".to_owned(), serde_json::json!("dns-01"));
            node.insert("enum".to_owned(), serde_json::json!(["dns-01"]));
            node.insert(
                "x-enum-labels".to_owned(),
                serde_json::json!({ "dns-01": "DNS-01" }),
            );
            // `challenge` 是 properties 里的对象节点，直接整体替换其内容。
            *challenge = node;
        }
        Some(schema)
    }

    fn validate_input(&self, input: &serde_json::Value) -> Result<()> {
        if let Some(schema) = self.input_schema() {
            let schema = serde_json::to_value(schema).map_err(|e| {
                acmecast_pipeline::Error::Core(acmecast_core::Error::Serialization(e.to_string()))
            })?;
            acmecast_pipeline::input::validate(&schema, input)?;
        }
        if let Some(obj) = input.as_object() {
            if let Some(domains) = obj.get("domains").and_then(|v| v.as_array()) {
                for (idx, raw) in domains.iter().enumerate() {
                    if let Some(s) = raw.as_str() {
                        let s = s.trim();
                        if let Some(base) = s.strip_prefix("*.") {
                            // 一级域名的通配 *.xx 是非法的（xx 无点，顶级域无泛解析）
                            let base = base.trim();
                            if base.is_empty()
                                || !base.contains('.')
                                || base.starts_with('.')
                                || base.ends_with('.')
                            {
                                return Err(acmecast_pipeline::Error::InvalidInput {
                                    field: format!("domains[{idx}]"),
                                    reason:
                                        "一级域名的通配 *.xx 是非法的，需至少二级域如 *.example.com"
                                            .to_owned(),
                                });
                            }
                        }
                    }
                }
            }
            if let Some(raw) = obj.get("renew_before_days") {
                if raw.is_null() {
                    return Err(acmecast_pipeline::Error::InvalidInput {
                        field: "renew_before_days".to_owned(),
                        reason: "必须为大于等于 0 的整数".to_owned(),
                    });
                }
                let days = raw
                    .as_i64()
                    .ok_or_else(|| acmecast_pipeline::Error::InvalidInput {
                        field: "renew_before_days".to_owned(),
                        reason: "必须为大于等于 0 的整数".to_owned(),
                    })?;
                if days < 0 {
                    return Err(acmecast_pipeline::Error::InvalidInput {
                        field: "renew_before_days".to_owned(),
                        reason: "必须为大于等于 0 的整数".to_owned(),
                    });
                }
                if days > 0 {
                    let domains_empty = obj
                        .get("domains")
                        .and_then(|value| value.as_array())
                        .is_none_or(|array| array.is_empty());
                    if domains_empty {
                        return Err(acmecast_pipeline::Error::InvalidInput {
                            field: "renew_before_days".to_owned(),
                            reason: "已设置到期前检测，需先配置 domains".to_owned(),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    async fn execute(&self, ctx: &mut StepContext<'_>) -> Result<StepOutput> {
        let input: AcmeApplyInput = ctx
            .input_as()
            .map_err(|error| domain_error("cert.apply 输入不合法", error))?;
        if let Some(days) = input.renew_before_days {
            if days == 0 {
                ctx.log_info("到期检测已跳过（renew_before_days=0），直接申请");
            } else if let Some(db) = &self.db {
                let threshold_days = days;
                // 查询匹配记录以在跳过时注入产物供后续 cert.deploy 使用
                let existing = acmecast_store::repository::CertRepository::new(db)
                    .find_by_domains(&input.domains)
                    .await
                    .map_err(|e| {
                        acmecast_pipeline::Error::Core(acmecast_core::Error::Internal(format!(
                            "查询证书库失败: {e}"
                        )))
                    })?;
                let candidate = existing.filter(|c| c.revoked_at.is_none());
                if let Some(cert) = candidate
                    && cert.not_after
                        > chrono::Utc::now() + chrono::Duration::days(i64::from(threshold_days))
                {
                    let remaining = (cert.not_after - chrono::Utc::now()).num_days();
                    ctx.log_info(format!(
                            "跳过 cert.apply：证书距到期 {remaining} 天，阈值 {threshold_days} 天，不在续期窗口"
                        ));
                    let data_dir = self.data_dir.as_ref().ok_or_else(|| {
                        domain_error(
                            "跳过 cert.apply 后注入产物失败：数据目录未配置，无法读取库中证书",
                            "data_dir 未配置",
                        )
                    })?;
                    let store = FileStore::open(data_dir)
                        .await
                        .map_err(|e| domain_error("打开数据目录", e))?;
                    let domains_value = {
                        let decoded = acmecast_store::entity::cert::decode_domains(&cert.domains);
                        if decoded.is_empty() {
                            input.domains.clone()
                        } else {
                            decoded
                        }
                    };
                    let primary_domain = domains_value
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "certificate".to_owned());
                    // 兼容回退候选：记录路径 → 新旧前缀/新旧后缀推导 → 归档副本。
                    // 后缀序列对齐 acme.sh 新布局与旧 pem 布局，防止迁移滞后时误失败。
                    const CHAIN_SUFFIXES: &[&str] = &["fullchain.cer", "cer", "cert.pem"];
                    const KEY_SUFFIXES: &[&str] = &["key", "key.pem"];
                    let chain_record: Vec<&str> = [
                        Some(cert.cert_pem_path.as_str()),
                        cert.fullchain_path.as_deref(),
                        cert.cert_path.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    let key_record: Vec<&str> =
                        [Some(cert.key_pem_path.as_str()), cert.key_path.as_deref()]
                            .into_iter()
                            .flatten()
                            .collect();
                    let chain_candidates = FileStore::cert_read_candidates(
                        &chain_record,
                        &primary_domain,
                        &cert.fingerprint,
                        CHAIN_SUFFIXES,
                    );
                    let key_candidates = FileStore::cert_read_candidates(
                        &key_record,
                        &primary_domain,
                        &cert.fingerprint,
                        KEY_SUFFIXES,
                    );
                    let (cert_pem, cert_hit, key_pem, key_hit) = match (
                        store.read_with_fallback(&chain_candidates).await,
                        store.read_with_fallback(&key_candidates).await,
                    ) {
                        (Ok(chain), Ok(key)) => (chain.0, chain.1, key.0, key.1),
                        (chain_result, key_result) => {
                            // 链与私钥都尝试完，凑齐完整尝试清单再失败，便于诊断。
                            let mut attempts: Vec<(String, acmecast_store::Error)> = Vec::new();
                            if let Err(mut list) = chain_result {
                                attempts.append(&mut list);
                            }
                            if let Err(mut list) = key_result {
                                attempts.append(&mut list);
                            }
                            let dir_status = match tokio::fs::metadata(data_dir).await {
                                Ok(meta) if meta.is_dir() => "数据目录存在且可访问".to_owned(),
                                Ok(_) => "数据目录路径不是目录".to_owned(),
                                Err(_) => "数据目录不存在或不可访问".to_owned(),
                            };
                            let attempted: Vec<String> = attempts
                                .iter()
                                .map(|(path, error)| format!("{path}（{error}）"))
                                .collect();
                            ctx.log_error(format!(
                                    "跳过 cert.apply 注入失败：证书 #{}（指纹 {}，domains=[{}]）的文件在所有兼容路径均缺失，{}。已尝试：{}。指引：检查数据目录挂载与权限；核对证书是否已归档/迁移；或将 renew_before_days 设为 0 强制重签",
                                    cert.id,
                                    cert.fingerprint,
                                    domains_value.join(", "),
                                    dir_status,
                                    attempted.join("、"),
                                ));
                            return Err(acmecast_pipeline::Error::Core(
                                acmecast_core::Error::Internal(format!(
                                    "跳过 cert.apply 后注入产物失败：证书 #{}（指纹 {}，domains=[{}]）的证书与私钥文件在所有兼容路径均缺失，{}。已尝试路径：{}。可操作指引：检查数据目录挂载与权限；核对证书是否已归档/迁移完成；或将该步骤 renew_before_days 设为 0 强制重签",
                                    cert.id,
                                    cert.fingerprint,
                                    domains_value.join(", "),
                                    dir_status,
                                    attempts
                                        .iter()
                                        .map(|(path, _)| path.as_str())
                                        .collect::<Vec<_>>()
                                        .join("、"),
                                )),
                            ));
                        }
                    };
                    // 回退命中仅补充一条说明，不为每个候选单独打日志。
                    let hit_note = if chain_record.contains(&cert_hit.as_str())
                        && key_record.contains(&key_hit.as_str())
                    {
                        format!("证书 #{}", cert.id)
                    } else {
                        format!(
                            "证书 #{}，经兼容回退读取 cert={} key={}",
                            cert.id, cert_hit, key_hit
                        )
                    };
                    ctx.log_info_with_output(
                        format!(
                            "已注入库中证书以继续部署（指纹 {}，{hit_note}）",
                            cert.fingerprint
                        ),
                        serde_json::json!({
                            "cert_apply": {
                                "skipped_not_due": true,
                                "cert_id": cert.id,
                                "not_before": cert.not_before.to_rfc3339(),
                                "not_after": cert.not_after.to_rfc3339(),
                                "renew_before_days": threshold_days,
                            }
                        }),
                    );
                    return Ok(StepOutput::empty()
                            .with_log(acmecast_pipeline::StepLog::info(format!(
                                "跳过 cert.apply：到期检测判定不在续期窗口（剩余 {remaining} 天，阈值 {threshold_days} 天）"
                            )))
                            .with_artifact("cert_pem", serde_json::json!(cert_pem))
                            .with_artifact("key_pem", serde_json::json!(key_pem))
                            .with_artifact("domains", serde_json::json!(domains_value))
                            .with_artifact("fingerprint", serde_json::json!(cert.fingerprint.clone()))
                            .with_artifact("cert_id", serde_json::json!(cert.id)));
                }
            } else if let Ok(Some(not_after)) = resolve_cert_not_after(ctx, &input.domains).await {
                let threshold_days = days;
                let now = chrono::Utc::now();
                let threshold = chrono::Duration::days(i64::from(threshold_days));
                if not_after > now + threshold {
                    let remaining = (not_after - now).num_days();
                    ctx.log_info_with_output(
                        format!(
                            "跳过 cert.apply：证书距到期 {remaining} 天，阈值 {threshold_days} 天，不在续期窗口"
                        ),
                        serde_json::json!({
                            "cert_apply": {
                                "skipped_not_due": true,
                                "not_after": not_after.to_rfc3339(),
                                "renew_before_days": threshold_days,
                            }
                        }),
                    );
                    return Ok(StepOutput::empty().with_log(
                        acmecast_pipeline::StepLog::info(format!(
                            "跳过 cert.apply：到期检测判定不在续期窗口（剩余 {remaining} 天，阈值 {threshold_days} 天）"
                        )),
                    ));
                }
            }
        }
        ensure_kind_covers(&input.domains, input.challenge)
            .map_err(|e| domain_error("挑战类型", e))?;

        let service = self.account_service(ctx, &input).await?;

        let mut order = match service.new_order(&input.domains).await {
            Ok(o) => {
                ctx.log_info(format!(
                    "向 CA 下单（order created）：domains={}",
                    input.domains.join(", ")
                ));
                o
            }
            Err(e) => {
                let (kind, retryable, hint) = classify_acme_error(&e);
                ctx.log_error(format!(
                    "向 CA 下单失败：classification={kind}, retryable={retryable}, hint={hint}, reason={e}"
                ));
                return Err(domain_error("创建订单", e));
            }
        };

        // 逐个完成授权挑战；已写入的记录**保留**到订单就绪之后再统一清理——
        // CA 的验证（尤其 secondary validation）异步回查 DNS，提前删除会
        // 让它读到 NXDOMAIN（「During secondary validation: … NXDOMAIN」）。
        let mut staged: Vec<StagedChallenge<'_>> = Vec::new();
        if let Err(e) = self
            .complete_challenges(ctx, &input, &mut order, &mut staged)
            .await
        {
            self.cleanup_challenges(ctx, &staged).await;
            return Err(e);
        }

        // 密钥与 CSR 在本次运行中生成；私钥不落盘、不进日志，只随产物交给入库步骤。
        ctx.log_info(format!(
            "生成本次申请的密钥：{}",
            input.key_algorithm.as_str()
        ));
        let (key_pem, csr_der) = generate_key_and_csr(&input.domains, input.key_algorithm)?;

        ctx.log_info("等待订单就绪（order ready）——CA 验证期间挑战记录保持有效");
        let ready = wait_for_ready(&mut order).await;
        // 到这里 CA 已完成（或已拒绝）验证，记录使命结束，统一清理。
        self.cleanup_challenges(ctx, &staged).await;
        ready?;
        ctx.log_info("订单就绪（order ready），可以提交 CSR");

        ctx.log_info("提交 CSR（csr submitted）并等待签发");
        if let Err(e) = order.finalize(&csr_der).await {
            let (kind, retryable, hint) = classify_acme_error(&e);
            ctx.log_error(format!(
                "提交 CSR 失败：classification={kind}, retryable={retryable}, hint={hint}, reason={e}"
            ));
            return Err(domain_error("提交 CSR", e));
        }
        if let Err(e) = order.wait_for_valid().await {
            let (kind, retryable, hint) = classify_acme_error(&e);
            ctx.log_error(format!(
                "等待订单生效失败：classification={kind}, retryable={retryable}, hint={hint}, reason={e}"
            ));
            return Err(domain_error("等待订单生效", e));
        }
        ctx.log_info("订单已生效（order valid）");

        let cert_pem = match order.download_certificate().await {
            Ok(pem) => {
                ctx.log_info("下载证书链（certificate downloaded）");
                pem
            }
            Err(e) => {
                let (kind, retryable, hint) = classify_acme_error(&e);
                ctx.log_error(format!(
                    "下载证书链失败：classification={kind}, retryable={retryable}, hint={hint}, reason={e}"
                ));
                return Err(domain_error("下载证书", e));
            }
        };

        let leaf =
            acmecast_cert::parse_pem_leaf(&cert_pem).map_err(|e| domain_error("解析证书", e))?;
        let fingerprint = leaf.fingerprint_sha256.clone();
        ctx.log_info(format!(
            "证书已签发：{}（有效期至 {}，SHA-256 指纹 {}，issuer={}）",
            leaf.domains.join(", "),
            leaf.not_after.format("%Y-%m-%d"),
            fingerprint,
            leaf.issuer
        ));

        // 签发成功即内置入库（归档旧证书 → 落盘 4 文件 → 新建库记录），
        // 行为与删除前的独立入库步骤一致；入库失败使本步骤失败。
        let cert_id = self
            .persist_certificate(ctx, &input, &cert_pem, &key_pem, &leaf)
            .await?;

        ctx.log_info_with_output(
            format!(
                "证书签发完成（有效期 {} 至 {}）",
                leaf.not_before.format("%Y-%m-%d %H:%M:%S UTC"),
                leaf.not_after.format("%Y-%m-%d %H:%M:%S UTC"),
            ),
            serde_json::json!({
                "cert_apply": {
                    "skipped_not_due": false,
                    "cert_id": cert_id,
                    "not_before": leaf.not_before.to_rfc3339(),
                    "not_after": leaf.not_after.to_rfc3339(),
                    "renew_before_days": input.renew_before_days.unwrap_or(30),
                }
            }),
        );

        let mut output = StepOutput::empty()
            .with_artifact("cert_pem", serde_json::json!(cert_pem))
            .with_artifact("key_pem", serde_json::json!(key_pem))
            .with_artifact("domains", serde_json::json!(leaf.domains))
            .with_artifact("fingerprint", serde_json::json!(fingerprint));
        if let Some(cert_id) = cert_id {
            output = output.with_artifact("cert_id", serde_json::json!(cert_id));
        }
        Ok(output)
    }
}

/// 由实际写入的三文件路径合成日志简写：`certs/ssl/<prefix>{.key,.ca.cer,.fullchain.cer}`。
/// `.cer` 叶子证书不会被写入磁盘，日志不应引用它。
fn paths_shorthand(paths: &acmecast_store::CertFilePaths) -> String {
    let prefix = paths.key.strip_suffix(".key").unwrap_or(&paths.key);
    format!("{prefix}.{{key,ca.cer,fullchain.cer}}")
}

impl CertApplyStep {
    /// 签发成功后的内置证书入库：解析叶证书 → 归档分支（同域名集合旧记录
    /// 指纹不同时归档到 `certs/archived/<旧指纹>/`，含 stale 守卫与失败容忍）
    /// → `write_certificate` 落盘 4 文件 → `key_algorithm` 检测 → 库记录写入
    /// （指纹不同走 `create` 新记录，指纹相同走 `save` 幂等）。
    ///
    /// 行为与删除前的独立入库步骤完全一致：归档失败仅 warn 不阻断；
    /// 文件写入或落库失败使本步骤以领域错误失败——不存在「签发成功但静默
    /// 丢库」的状态。账号标识直接取本步骤输入的 `account_credential_id`
    /// （签发与入库天然同一账号）；输入缺失该键的异常数据在反序列化即失败，
    /// 库旧记录兜底仅为防御保留。
    ///
    /// 返回 `Some(cert_id)` 表示已入库；`None` 表示步骤未装配数据库或数据
    /// 目录（测试便捷装配），入库跳过并记 warn——生产装配总是具备两者。
    /// 未到期跳过分支不经过这里：材料本就在库中，写库只会刷新 `updated_at`。
    async fn persist_certificate(
        &self,
        ctx: &mut StepContext<'_>,
        input: &AcmeApplyInput,
        cert_pem: &str,
        key_pem: &str,
        leaf: &acmecast_cert::CertificateInfo,
    ) -> Result<Option<i64>> {
        let (Some(db), Some(data_dir)) = (self.db.as_ref(), self.data_dir.as_ref()) else {
            ctx.log_warn("证书入库已跳过：步骤未装配数据库或数据目录");
            return Ok(None);
        };
        let domains: &[String] = &leaf.domains;
        let fingerprint: &str = &leaf.fingerprint_sha256;

        let store = FileStore::open(data_dir)
            .await
            .map_err(|e| domain_error("打开数据目录", e))?;
        // 文件名前缀取申请时的域名顺序——第一个；证书 SAN 兜底（手动构造的
        // 流水线里两者理论上一致，但证书是事实来源，输入是用户意图）。
        let primary_domain = domains
            .first()
            .map(String::as_str)
            .or_else(|| leaf.primary_domain())
            .unwrap_or("certificate");
        // 只要申请成功且存在同域名集合旧记录且指纹不同，即归档旧证书并新建记录。
        // 指纹相同视为幂等不新建；归档失败不阻断新证书入库（仅 warn）。
        let repository = CertRepository::new(db);
        let existing = repository
            .find_by_domains(domains)
            .await
            .map_err(|e| domain_error("查询既有证书", e))?;
        let mut should_archive = false;
        let mut old_fingerprint: Option<String> = None;
        if let Some(old) = &existing
            && old.fingerprint != fingerprint
        {
            // 防御性守卫：查询到的旧记录若已位于归档/吊销目录下，说明它不是
            // 当前活跃证书（正常流程不应触发），跳过归档避免错误移动文件。
            let stale = ["certs/archived/", "certs/revoked/"].iter().any(|prefix| {
                old.cert_pem_path.starts_with(prefix) || old.key_pem_path.starts_with(prefix)
            });
            if stale {
                tracing::warn!(
                    old_fingerprint = %old.fingerprint,
                    cert_pem_path = %old.cert_pem_path,
                    key_pem_path = %old.key_pem_path,
                    "查询到的旧证书已位于 archived/revoked 目录下，跳过归档"
                );
            } else {
                should_archive = true;
                old_fingerprint = Some(old.fingerprint.clone());
                match store
                    .archive_replaced_certificate(
                        &old.cert_pem_path,
                        &old.key_pem_path,
                        &old.fingerprint,
                    )
                    .await
                {
                    Ok(Some(archived_paths)) => {
                        // 归档成功需同步更新旧记录路径与 archived_at，否则旧记录仍指向活跃目录。
                        if let Err(error) = repository
                            .set_archived_paths(old.id, &archived_paths, chrono::Utc::now())
                            .await
                        {
                            tracing::warn!(
                                old_fingerprint = %old.fingerprint,
                                %error,
                                "旧证书归档后更新库路径失败，文件已归档但库路径未同步"
                            );
                        }
                        ctx.log_info(format!(
                            "旧证书已归档到 archived/{}（主域名 {}）",
                            old.fingerprint, primary_domain
                        ));
                    }
                    Ok(None) => {
                        tracing::warn!(
                            old_fingerprint = %old.fingerprint,
                            "旧证书材料缺失，跳过归档，直接写入新证书"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            old_fingerprint = %old.fingerprint,
                            %error,
                            "旧证书归档失败，仍继续写入新证书"
                        );
                    }
                }
            }
        }
        let paths = store
            .write_certificate(fingerprint, primary_domain, cert_pem, key_pem)
            .await
            .map_err(|e| domain_error("写入证书文件", e))?;
        ctx.log_info(format!(
            "证书文件已写入数据目录：{}（.key、.ca.cer、.fullchain.cer）",
            paths_shorthand(&paths)
        ));

        // 从私钥检测算法展示名（RSA / ECDSA P-256 等）；检测失败不阻断入库，留空展示。
        let key_algorithm = acmecast_cert::detect_algorithm(key_pem)
            .ok()
            .map(|algo| algo.as_str().to_owned());
        // 账号标识直接取本步骤输入（签发与入库同账号）；库旧记录兜底保留为
        // 异常数据防御（输入缺失该键的场景当前在反序列化即失败，不可达）。
        let resolved_acme_account_id = Some(input.account_credential_id)
            .or_else(|| existing.as_ref().and_then(|c| c.acme_account_access_id));
        if should_archive {
            // 指纹不同且已尝试归档：新建记录，不覆盖旧记录。
            // 若指纹已存在（并发/重试导致冲突），返回 Conflict 交由调用方感知。
            let cert = repository
                .create(CertInput {
                    domains: domains.to_vec(),
                    cert_pem_path: paths.cert_pem.clone(),
                    key_pem_path: paths.key_pem.clone(),
                    cert_path: Some(paths.cert.clone()),
                    ca_path: Some(paths.ca.clone()),
                    fullchain_path: Some(paths.fullchain.clone()),
                    key_path: Some(paths.key.clone()),
                    fingerprint: fingerprint.to_owned(),
                    issuer: (!leaf.issuer.is_empty()).then_some(leaf.issuer.clone()),
                    not_before: leaf.not_before,
                    not_after: leaf.not_after,
                    acme_account_access_id: resolved_acme_account_id,
                    key_algorithm: key_algorithm.clone(),
                    description: None,
                })
                .await
                .map_err(|e| domain_error("入库证书记录", e))?;
            let cert_id = cert.id;
            ctx.log_info(format!(
                "新证书已入库：#{cert_id}（旧证书 {} 已归档），fingerprint={fingerprint}, target_path={}, target_type=local, archived_old=true",
                old_fingerprint.unwrap_or_default(),
                paths_shorthand(&paths)
            ));
            return Ok(Some(cert_id));
        }
        if let Some(existing_cert) = existing.as_ref()
            && existing_cert.fingerprint == fingerprint
        {
            ctx.log_info(format!(
                    "指纹一致，幂等入库：cert_id={}, fingerprint={}, target_path={}, target_type=local, skipped_write=true, reason=fingerprint unchanged, archived_old=false",
                    existing_cert.id,
                    fingerprint,
                    paths_shorthand(&paths)
                ));
        }
        let outcome = repository
            .save(CertInput {
                domains: domains.to_vec(),
                cert_pem_path: paths.cert_pem.clone(),
                key_pem_path: paths.key_pem.clone(),
                cert_path: Some(paths.cert.clone()),
                ca_path: Some(paths.ca.clone()),
                fullchain_path: Some(paths.fullchain.clone()),
                key_path: Some(paths.key.clone()),
                fingerprint: fingerprint.to_owned(),
                issuer: (!leaf.issuer.is_empty()).then_some(leaf.issuer.clone()),
                not_before: leaf.not_before,
                not_after: leaf.not_after,
                acme_account_access_id: resolved_acme_account_id,
                key_algorithm,
                description: None,
            })
            .await
            .map_err(|e| domain_error("入库证书记录", e))?;
        let created = matches!(outcome, acmecast_store::repository::SaveOutcome::Created(_));
        let cert_id = outcome.model().id;
        if created {
            ctx.log_info(format!(
                "新证书已入库：#{cert_id}，fingerprint={fingerprint}, target_path={}, target_type=local, archived_old=false",
                paths_shorthand(&paths)
            ));
        } else {
            ctx.log_info(format!(
                "同域名集合的证书已更新：#{cert_id}，fingerprint={fingerprint}, target_path={}, target_type=local, archived_old=false",
                paths_shorthand(&paths)
            ));
        }

        Ok(Some(cert_id))
    }

    /// 未指定 `dns_credential_id` 时自动选择对接提供商。
    ///
    /// 遍历凭据库中所有 DNS 类凭据（凭据 `type_id` 即候选标识），
    /// 按注册表稳定序逐个探测 zone 托管情况，命中即用。
    ///
    /// 通配授权的真实 zone 在选定提供商后由 `resolve_wildcard_zone` 逐级推导；
    /// 此处先用授权 identifier 的 base domain 做托管探测。
    /// 探测与日志见 [`provider_select`]。
    async fn auto_select_provider(
        &self,
        ctx: &mut StepContext<'_>,
        zone: &str,
    ) -> Result<super::provider_select::Selected> {
        let log = |message: String| ctx.log_info(message);
        let candidates =
            super::provider_select::build_candidates(&self.dns, ctx.credentials(), log).await?;
        super::provider_select::pick(candidates, zone, log).await
    }

    /// 建立或恢复 ACME 账号会话；首次注册时把签发的凭据写回凭据记录。
    async fn account_service(
        &self,
        ctx: &mut StepContext<'_>,
        input: &AcmeApplyInput,
    ) -> Result<acmecast_acme::AcmeService> {
        let resolved = ctx
            .credentials()
            .resolve(input.account_credential_id)
            .await
            .map_err(|e| domain_error("读取 ACME 账号凭据", e))?;
        let fields: AcmeAccountFields = resolved
            .as_fields()
            .map_err(|e| domain_error("ACME 账号凭据字段", e))?;
        let directory_url = fields
            .resolve_directory()
            .map_err(|e| domain_error("解析 CA 端点", e))?;

        let transport = transport_options(input, &fields, self.proxy_url.as_deref());
        if let Some(stored) = fields
            .credentials()
            .map_err(|e| domain_error("账号凭据字段", e))?
        {
            ctx.log_info(format!(
                "ACME 账号（account）：复用已有账号（KID {:?}，reused=true）",
                stored.kid()
            ));
            return AcmeService::from_credentials(&stored, Some(&transport))
                .await
                .map_err(|e| {
                    let (kind, retryable, hint) = classify_acme_error(&e);
                    ctx.log_error(format!(
                        "恢复 ACME 账号失败：classification={kind}, retryable={retryable}, hint={hint}, reason={e}"
                    ));
                    domain_error("恢复 ACME 账号会话", e)
                });
        }

        ctx.log_info(format!(
            "ACME 账号（account）：首次使用，注册新账号（directory_url={directory_url}）"
        ));
        let external_account = match (
            fields
                .eab_kid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            fields
                .eab_hmac_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(kid), Some(hmac)) => Some(acmecast_acme::ExternalAccountBinding {
                kid: kid.to_owned(),
                hmac_key: hmac.to_owned(),
            }),
            (Some(_), None) | (None, Some(_)) => {
                return Err(domain_error(
                    "ACME EAB",
                    "eab_kid 与 eab_hmac_key 需成对填写",
                ));
            }
            _ => None,
        };
        if external_account.is_some() {
            ctx.log_info("携带 EAB 凭据注册 ACME 账号");
        }
        let established = EstablishAccountInput {
            directory_url: &directory_url,
            mode: AccountMode::Create {
                contacts: normalize_contacts(&input.contacts),
            },
            external_account: external_account.as_ref(),
        };
        let (service, credentials) = match AcmeService::establish(&established, Some(&transport))
            .await
        {
            Ok(pair) => pair,
            Err(e) => {
                let (kind, retryable, hint) = classify_acme_error(&e);
                ctx.log_error(format!(
                    "注册 ACME 账号失败：classification={kind}, retryable={retryable}, hint={hint}, reason={e}"
                ));
                return Err(domain_error("注册 ACME 账号", e));
            }
        };

        // 凭据写回是账号复用的前提：写回失败只警告不断流程——本次运行
        // 已拿到可用会话，但下次会再注册一个账号，日志里能看到。
        let mut persisted = fields.clone();
        persisted.credentials = Some(credentials.as_json().to_owned());
        if let Err(error) = ctx
            .credentials()
            .update_fields(
                input.account_credential_id,
                &serde_json::to_value(&persisted).expect("凭据字段应能序列化"),
            )
            .await
        {
            ctx.log_warn(format!(
                "ACME 账号凭据写回失败，下次运行将重新注册：{error}"
            ));
        }

        Ok(service)
    }

    /// 完成一个授权的挑战：写 TXT → 等传播 → 让 CA 验证。
    ///
    /// 成功时**不删除**挑战记录，而是作为 [`StagedChallenge`] 返回——CA 的
    /// 验证（尤其 secondary validation）在通知就绪之后异步回查 DNS，提前
    /// 删除会让它读到 NXDOMAIN。记录由调用方在订单就绪后统一清理。
    async fn complete_challenge(
        &self,
        ctx: &mut StepContext<'_>,
        input: &AcmeApplyInput,
        order: &mut acmecast_acme::PendingOrder,
        authorization: &acmecast_acme::AuthorizationInfo,
    ) -> Result<Option<StagedChallenge<'_>>> {
        if input.challenge != DnsChallengeKind::Dns01 {
            return Err(acmecast_pipeline::Error::Core(
                acmecast_core::Error::Internal(format!(
                    "挑战类型 {:?} 的交付通道尚未提供，请改用 dns-01",
                    input.challenge
                )),
            ));
        }
        let acme_kind = acmecast_acme::ChallengeKind::Dns01;

        // domain-alias 模式（dns_alias 非空）的前置校验：拒绝带挑战前缀的
        // 值；dns_zone 必须显式给出（zone 无法从 alias 推导）。在任何 DNS
        // 调用（含 zone 自动推导的提供商探测）之前失败。
        let dns_alias = dns_alias_of(input)?;

        // 提供商由凭据 type_id 决定：dns_credential_id 给了就按凭据类型取提供商，
        // 没给就自动选择（遍历凭据库逐个探测 zone 托管）。
        // 不再接受独立的 dns_provider 参数——凭据类型即提供商，避免错配。
        let (provider, credentials) = match input.dns_credential_id {
            Some(dns_credential_id) => {
                let resolved = ctx
                    .credentials()
                    .resolve(dns_credential_id)
                    .await
                    .map_err(|e| domain_error("读取 DNS 凭据", e))?;
                let provider = self
                    .dns
                    .require(&resolved.type_id)
                    .map_err(|e| domain_error("DNS 提供商", e))?;
                (provider, resolved.fields)
            }
            None => {
                let selected = self
                    .auto_select_provider(ctx, &authorization.identifier)
                    .await?;
                let provider = self
                    .dns
                    .require(&selected.provider_id)
                    .map_err(|e| domain_error("DNS 提供商", e))?;
                (provider, selected.fields)
            }
        };

        let materials = order
            .challenge_materials(&authorization.identifier, acme_kind)
            .await
            .map_err(|e| domain_error("读取挑战材料", e))?;
        // 显式给了 zone 就用它；留空（未填或空串）则自动推导——
        // 通配授权（`*.example.org`）的 identifier 为 base domain（`example.org`）+ wildcard 标记，
        // 其 zone 即 base domain 本身；`*.x.example.com` 则需在提供商中逐级探测父 zone。
        let zone = match input.dns_zone.as_deref().map(str::trim) {
            Some(zone) if !zone.is_empty() => zone.to_owned(),
            _ if authorization.wildcard => {
                resolve_wildcard_zone(provider, &credentials, &authorization.identifier).await?
            }
            _ => zone_of(&authorization.identifier).ok_or_else(|| {
                acmecast_pipeline::Error::Core(acmecast_core::Error::Internal(format!(
                    "无法从 {} 推导 DNS zone，请显式配置 dns_zone",
                    authorization.identifier
                )))
            })?,
        };
        let record = challenge_record(
            &zone,
            &authorization.identifier,
            dns_alias.as_deref(),
            &materials.dns_txt_value,
        );
        if record.is_delegated() {
            // 跨 zone CNAME 委派：CA 查授权域名一侧，DNS 提供商写在 dns_zone 下。
            // 两名字不同正是该场景的预期，日志两个都打出来，便于对照 CA 侧现象。
            ctx.log_info(format!(
                "写入挑战记录 {}（CA 查询名 {}，经 CNAME 委派）",
                record.name, record.ca_name
            ));
        } else {
            ctx.log_info(format!("写入挑战记录 {}", record.name));
        }

        ctx.log_info(format!(
            "向 DNS 提供商提交挑战记录：provider={}, zone={}, record={}, record_name={}, action=create, txt_value={}",
            provider.type_id(),
            zone,
            record.name,
            record.name,
            materials.dns_txt_value
        ));

        // 凭据代理真实触发出网（inherit 继承全局且全局非空 / custom 自带
        // URL）时明示一行；直连不新增。展示形态经 proxy_log_target 剥掉
        // userinfo——认证材料不进运行历史。
        if let Some(proxy) = credential_effective_proxy(&credentials, self.proxy_url.as_deref()) {
            ctx.log_info(format!("proxy: via {}", proxy_log_target(&proxy)));
        }

        let ready = order.set_challenge_ready(&authorization.identifier, acme_kind);
        ctx.log_info(format!(
            "通知 CA 挑战就绪（challenge ready）：identifier={}",
            authorization.identifier
        ));

        // 写入挑战记录（幂等/冲突判定沿用原约定），但**不立即清理**：
        // CA 的验证是异步的，secondary validation 会回查 DNS，记录必须
        // 保留到订单就绪之后，由调用方统一删除。
        let record_created = match acmecast_dns::ensure_txt_record(provider, &credentials, &record)
            .await
        {
            Ok(created) => created,
            Err(e) => {
                let error_kind = classify_dns_error(&e);
                ctx.log_error(format!(
                        "向 DNS 提供商提交挑战记录失败：provider={}, zone={}, record={}, record_name={}, action=create, error_kind={}, reason={}",
                        provider.type_id(),
                        zone,
                        record.name,
                        record.name,
                        error_kind,
                        e
                    ));
                return Err(domain_error("完成 DNS-01 挑战", e));
            }
        };

        // 记录存在期间做「等传播 + 通知 CA」。
        // action 的错误类型随 ensure_txt_record 的约定是 DNS 错误，转成流水线错误放在外层。
        let action = async {
            ctx.log_info(format!(
                "DNS 挑战记录提交成功：provider={}, zone={}, record={}, record_name={}, action=create, txt_value={}, result=ok",
                provider.type_id(),
                zone,
                record.name,
                record.name,
                materials.dns_txt_value
            ));

            if input.wait_propagation {
                // 解析器专用传输层：按全局代理（[proxy] url /
                // ACMECAST_PROXY_URL）构建——配置了则 DoH 端点直连失败时
                // 经它回退（国内访问 cloudflare-dns.com 不可达），未配置直连；
                // 凭据的出网客户端独立构建，不受此配置影响。
                let http = self.doh_http()?;

                // 阶段 1：权威 NS 直查——最贴近 CA 视角，不受公共解析器
                // 否定缓存影响。首跳 zone 取 CA 查询名所属的委派源 zone：
                // CNAME 委派场景下 CNAME 记录本身在授权域名一侧，问 dns_zone
                // 的 NS 拿不到它，也就无从跟随。
                let auth = AuthoritativeResolver::new(record.ca_zone());
                let auth_refs: Vec<&dyn acmecast_dns::DnsResolver> = vec![&auth];

                // 阶段 2/3：全量 DNS + DoH，均由 load_extended_resolvers 构建
                // （内置 DoH 四家 + config.toml 扩展条目，按 endpoint 去重），
                // 再按提供商类型做 DoH 优先级排序（提供商对应 DoH 优先，
                // 其余按 Cloudflare → 阿里 → 腾讯 → Google 兜底序）：
                let extended_raw = load_extended_resolvers(http, &self.resolver_entries);
                let extended =
                    acmecast_dns::prioritize_for_provider(extended_raw, Some(provider.type_id()));
                let ext_refs: Vec<&dyn acmecast_dns::DnsResolver> =
                    extended.iter().map(|r| r.as_ref()).collect();

                tracing::debug!(
                    provider = provider.type_id(),
                    authoritative = auth_refs.len(),
                    extended = ext_refs.len(),
                    "分阶段传播等待：命中单家 → 权威 NS → 全量 DNS → DoH（末段先单后全）",
                );

                wait_until_visible_phased(
                    provider,
                    &credentials,
                    &record,
                    &auth_refs,
                    &ext_refs,
                    &ext_refs,
                    &self.propagation,
                    self.proxy_url.as_deref(),
                    |msg| {
                        ctx.log_info(msg);
                    },
                )
                .await?;
                ctx.log_info(format!(
                    "TXT 记录已在权威/公共解析器可见：{}",
                    record.ca_name
                ));
            }
            ready
                .await
                .map_err(|e| acmecast_dns::Error::provider(e.to_string()))
        };
        if let Err(e) = action.await {
            // 失败时本条记录没有保留价值，立即清掉；成功时保留给调用方。
            if record_created {
                let _ = provider.delete_txt(&credentials, &record).await;
            }
            return Err(domain_error("完成 DNS-01 挑战", e));
        }

        Ok(record_created.then_some(StagedChallenge {
            provider,
            credentials,
            record,
        }))
    }

    /// 逐个完成每个未生效授权的挑战，已写入的挑战记录暂存进 `staged`。
    async fn complete_challenges<'a>(
        &'a self,
        ctx: &mut StepContext<'_>,
        input: &AcmeApplyInput,
        order: &mut acmecast_acme::PendingOrder,
        staged: &mut Vec<StagedChallenge<'a>>,
    ) -> Result<()> {
        for authorization in order
            .authorizations()
            .await
            .map_err(|e| domain_error("读取授权", e))?
        {
            if authorization.is_valid() {
                continue;
            }
            if let Some(staged_challenge) = self
                .complete_challenge(ctx, input, order, &authorization)
                .await?
            {
                staged.push(staged_challenge);
            }
        }
        Ok(())
    }

    /// 删除暂存的挑战记录。清理失败不阻断主流程，只记日志——
    /// `delete_txt` 只删与本次值相同的记录，不会误伤别人家的。
    async fn cleanup_challenges(&self, ctx: &mut StepContext<'_>, staged: &[StagedChallenge<'_>]) {
        for challenge in staged {
            let record = &challenge.record;
            match challenge
                .provider
                .delete_txt(&challenge.credentials, record)
                .await
            {
                Ok(()) => ctx.log_info(format!(
                    "清理 DNS 挑战记录：provider={}, zone={}, record={}, action=delete, result=ok",
                    challenge.provider.type_id(),
                    record.zone,
                    record.name,
                )),
                Err(e) => ctx.log_error(format!(
                    "清理 DNS 挑战记录失败（不阻断流程）：provider={}, zone={}, record={}, action=delete, reason={e}",
                    challenge.provider.type_id(),
                    record.zone,
                    record.name,
                )),
            }
        }
    }
}

/// 已写入 DNS、等订单就绪后再清理的挑战记录。
///
/// 挑战记录的清理不能发生在订单 Ready 之前——CA 的验证（尤其
/// secondary validation）异步回查 DNS，提前删除会读到 NXDOMAIN。
struct StagedChallenge<'a> {
    provider: &'a dyn acmecast_dns::DnsProvider,
    credentials: serde_json::Value,
    record: acmecast_dns::TxtRecord,
}

/// 轮询订单直到 Ready（可提交 CSR）。
///
/// CA 的挑战验证是**异步**的：`set_challenge_ready` 只是通知，状态从
/// pending 推进到 ready 有延迟（pebble 在 ALWAYS_VALID 下也有几十毫秒），
/// 立即 finalize 会撞上 `orderNotReady`。`Invalid` 直接失败——
/// 那意味着 CA 拒绝了这次验证，等下去没有意义。
async fn wait_for_ready(order: &mut acmecast_acme::PendingOrder) -> Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        match order
            .refresh()
            .await
            .map_err(|e| domain_error("刷新订单状态", e))?
        {
            acmecast_acme::OrderStatus::Ready => return Ok(()),
            acmecast_acme::OrderStatus::Invalid => {
                let reason = order.rejection_reason().await;
                return Err(acmecast_pipeline::Error::Core(
                    acmecast_core::Error::Internal(format!(
                        "CA 拒绝了本次验证（订单状态 invalid）：{reason}"
                    )),
                ));
            }
            acmecast_acme::OrderStatus::Valid => return Ok(()),
            acmecast_acme::OrderStatus::Pending | acmecast_acme::OrderStatus::Processing => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(acmecast_pipeline::Error::Core(
                acmecast_core::Error::Internal("等待订单就绪超时（120 秒）".to_owned()),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// 依据输入与 ACME 账号凭据构造传输配置：TLS 校验开关 + 按凭据
/// `proxy_mode` 派生的代理（`inherit` 继承全局、`custom` 自带 URL）。
fn transport_options(
    input: &AcmeApplyInput,
    account_fields: &AcmeAccountFields,
    global_proxy_url: Option<&str>,
) -> acmecast_acme::ProxyConfig {
    let mut transport = AcmeAccountType::acme_proxy_config(account_fields, global_proxy_url);
    transport.accept_invalid_certs = input.insecure_skip_verify;
    transport
}

/// 生成本次申请的密钥对与 CSR（SAN 覆盖全部域名，通配符原样保留）。
///
/// 密钥类型由 `algorithm` 决定，CSR 的签名算法随之确定，CA 据此签发
/// 同类型的证书。RSA 依赖 rcgen 的 aws-lc-rs 后端（ring 无 RSA keygen）。
fn generate_key_and_csr(
    domains: &[String],
    algorithm: CertKeyAlgorithm,
) -> Result<(String, Vec<u8>)> {
    let key = rcgen::KeyPair::generate_for(algorithm.signature_algorithm())
        .map_err(|e| domain_error("生成密钥", e))?;
    let mut params = rcgen::CertificateParams::default();
    // 必须清掉 rcgen 的默认 CN（「rcgen self signed cert」），且不放任何 CN：
    // LE 会把 CSR 的 CN 也并入标识符集合，与订单标识符做规范化后的完全相等
    // 比较（Boulder identifier.FromCSR）。CN 与 SAN 不一致——比如通配 SAN
    // 配上 base domain 的 CN——会多出一个订单没有的标识符，finalize 被以
    // 「CSR does not specify same identifiers as Order」拒绝。ACME 只以 SAN
    // 表达申请标识符，subject 留空（certbot 同款）最稳妥。
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.subject_alt_names = domains
        .iter()
        .map(|domain| {
            domain
                .clone()
                .try_into()
                .map(rcgen::SanType::DnsName)
                .map_err(|e| domain_error("域名不合法", e))
        })
        .collect::<Result<_>>()?;
    let csr = params
        .serialize_request(&key)
        .map_err(|e| domain_error("生成 CSR", e))?;
    Ok((key.serialize_pem(), csr.der().to_vec()))
}

/// 归一化 `dns_alias` 输入并做 domain-alias 模式的前置校验，必须在任何
/// DNS 调用（含 zone 自动推导的提供商探测）之前执行：
///
/// - 去空白，空白视为未填（返回 `None`，走 challenge-alias / 同 zone 模式）；
/// - 带 `_acme-challenge.` 前缀时拒绝——那是 challenge-alias 模式的语义，
///   应改用 `dns_zone` 表达；
/// - 非空白而 `dns_zone` 留空/纯空白时失败——domain-alias 的写入名是任意
///   FQDN，所属 zone 无法可靠推导，必须显式给出。
fn dns_alias_of(input: &AcmeApplyInput) -> Result<Option<String>> {
    let alias = input
        .dns_alias
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(alias) = &alias {
        if alias.starts_with("_acme-challenge.") {
            return Err(acmecast_pipeline::Error::Core(
                acmecast_core::Error::Internal(format!(
                    "dns_alias `{alias}` 不应带 _acme-challenge. 前缀：challenge-alias 模式请改用 dns_zone 表达"
                )),
            ));
        }
        if input
            .dns_zone
            .as_deref()
            .is_none_or(|z| z.trim().is_empty())
        {
            return Err(acmecast_pipeline::Error::Core(
                acmecast_core::Error::Internal(format!(
                    "dns_alias `{alias}` 为 domain-alias 模式，必须显式配置 dns_zone（记录所属 zone 无法从 alias 推导）"
                )),
            ));
        }
    }
    Ok(alias)
}

/// 按最终选定的 zone 构造挑战记录。
///
/// 两个名字各司其职：
///
/// - **CA 查询名**恒为 `_acme-challenge.<授权域名去通配前缀>`，与 zone 无关——
///   CA 按订单标识符查找，不知道记录存在哪个 zone。
/// - **写入名**按选定 zone 派生为 `_acme-challenge.<zone>`，保证它**必然属于**
///   该 zone。让「写入名不得越出 zone」成为构造上的恒等式，而不是需要事后
///   校验的约定：跨 zone CNAME 委派时（`*.example.test` 的挑战记录 CNAME 到
///   `_acme-challenge.example.edu`），写入名是 `_acme-challenge.example.edu`，
///   而 CA 查询名仍是 `_acme-challenge.example.test`。
///
/// 两者相同时退化为 `TxtRecord::new`，既有同 zone 场景行为不变。
///
/// `dns_alias` 非空（去空白后）时为 domain-alias 模式
/// （CNAME 形如 `_acme-challenge.a.com → myalias.b.com`）：
/// 写入名直接取 `dns_alias` 原值，不再拼接 `_acme-challenge.` 前缀；
/// `zone` 仍由 `complete_challenge` 保证来自显式 `dns_zone`。留空时写入名
/// 为 `_acme-challenge.<zone>`，既有 challenge-alias / 同 zone 行为不变。
fn challenge_record(
    zone: &str,
    identifier: &str,
    dns_alias: Option<&str>,
    value: &str,
) -> TxtRecord {
    let ca_name = challenge_record_name(identifier);
    let write_name = match dns_alias.map(str::trim).filter(|s| !s.is_empty()) {
        Some(alias) => alias.to_owned(),
        None => challenge_write_name(zone),
    };
    if write_name == ca_name {
        return TxtRecord::new(zone, write_name, value, 300);
    }
    TxtRecord::delegated(zone, write_name, ca_name, value, 300)
}

/// 从授权域名推导 DNS zone。
///
/// - 输入含 `*.` 前缀的通配符时（`*.example.org`、`*.example.com`），zone 即剥前缀后的
///   剩余部分（`example.org`、`example.com`），不经「去掉第一段」推导——这是通配符
///   场景的可靠语义：`*.example.org` 的 zone 就是 `example.org`。
/// - 非通配符时仍按「去掉第一段且剩余仍含点」推导（`a.example.com` → `example.com`）；
///   注册域本身（`example.test`、`example.com`）返回 `None`，由调用点要求显式配置。
/// - 输入为单段或无点时返回 `None`。
fn zone_of(domain: &str) -> Option<String> {
    let trimmed = domain.trim();
    if let Some(base) = trimmed.strip_prefix("*.") {
        let base = base.trim();
        // SEPC R1/R5：*.xxx.xx → xxx.xx，须为合法 zone（至少一含点、非首尾空段）
        if base.is_empty() || base.starts_with('.') || base.ends_with('.') || !base.contains('.') {
            return None;
        }
        return Some(base.to_owned());
    }
    // SEPC R2/R3/R5：非通配单域
    if !trimmed.contains('.') {
        return None;
    }
    let dot_count = trimmed.matches('.').count();
    if dot_count == 1 {
        // SEPC R3：本身二级域即 zone（xx → xxx.xx 不再剥离）
        if trimmed.starts_with('.')
            || trimmed.ends_with('.')
            || trimmed.split('.').any(|s| s.is_empty())
        {
            return None;
        }
        return Some(trimmed.to_owned());
    }
    // R2/R5：三级及以上，去首标签
    let rest = trimmed.split_once('.')?.1;
    (rest.contains('.') && !rest.starts_with('.') && !rest.ends_with('.')).then(|| rest.to_owned())
}

/// 通配授权的 zone 解析：对 base domain 逐级探测提供商侧是否存在，
/// 取最长匹配的已托管 zone；皆不存在时回退到剥离 `*.` 后的 base domain，
/// 让创建阶段报可诊断错误，不在此处吞掉。
async fn resolve_wildcard_zone(
    provider: &dyn acmecast_dns::DnsProvider,
    credentials: &serde_json::Value,
    identifier: &str,
) -> Result<String> {
    // SEPC R1：identifier 可能为 *.xxx.xx 或 xxx.xx，剥离 *. 前缀后按 base 逐级探测
    let base = identifier.trim().trim_start_matches("*.").trim();
    let mut candidates: Vec<String> = Vec::new();
    let mut cur = base;
    // 防御：identifier 可能含空白
    if cur.is_empty() {
        return Err(acmecast_pipeline::Error::Core(
            acmecast_core::Error::Internal(format!(
                "无法从 {} 推导 DNS zone，请显式配置 dns_zone",
                identifier
            )),
        ));
    }
    loop {
        candidates.push(cur.to_owned());
        // 剩余不再含点则停止（至少保留两段）
        let Some(dot) = cur.find('.') else { break };
        let next = &cur[dot + 1..];
        if !next.contains('.') {
            // 如 `example.com` 已入候选，`top` 不应作为 zone
            break;
        }
        cur = next;
    }
    // 优先用 find_txt 探测：对阿里/腾讯/EO 均用 `zone` 作为 DomainName/Zone 参与查询，
    // 若 zone 不存在，find_txt 会返回 Provider 错误且含 NoExist/找不到 zone 的特征串。
    // 逐级尝试，首个不报“不存在”即命中。
    let mut last_not_found: Option<String> = None;
    for zone in &candidates {
        let probe =
            acmecast_dns::TxtRecord::new(zone, format!("_acme-challenge.{zone}"), "probe", 60);
        match provider.find_txt(credentials, &probe).await {
            Ok(_) => return Ok(zone.clone()),
            Err(e) => {
                let msg = e.to_string();
                // 视为“该 zone 未托管”的信号，继续回退父域
                let not_found = msg.contains("NoExist")
                    || msg.contains("找不到 zone")
                    || msg.contains("找不到域名")
                    || msg.contains("not exist")
                    || msg.contains("DomainName.NoExist")
                    || msg.contains("InvalidDomainName");
                if not_found {
                    last_not_found = Some(msg);
                    continue;
                }
                // 其他错误（鉴权、限流等）直接上抛，避免静默选错父域
                return Err(acmecast_pipeline::Error::Core(
                    acmecast_core::Error::Internal(format!("探测 DNS zone `{zone}` 失败: {msg}")),
                ));
            }
        }
    }
    // 皆未命中，回退到最具体的候选（base domain），让 create 阶段报原始错误
    if let Some(msg) = last_not_found {
        tracing::warn!(identifier, candidates = ?candidates, error = %msg, "通配 zone 逐级探测均未命中，回退到 base domain");
    }
    Ok(base.to_owned())
}

/// 把联系人统一补全为 `mailto:` URI 形式。
///
/// CA 只认 URI 形式的联系方式；输入放宽为裸邮箱即可，前缀在这里统一补上。
/// 已带 `mailto:` 前缀的项原样保留（大小写不敏感，`MAILTO:` 也是合法写法），
/// 空白项视为没填，直接丢弃。
#[must_use]
fn normalize_contacts(contacts: &[String]) -> Vec<String> {
    contacts
        .iter()
        .map(|contact| contact.trim())
        .filter(|contact| !contact.is_empty())
        .map(|contact| {
            if contact.to_ascii_lowercase().starts_with("mailto:") {
                contact.to_owned()
            } else {
                format!("mailto:{contact}")
            }
        })
        .collect()
}

/// 将 ACME 错误分类并给出是否可重试和操作建议。
fn classify_acme_error(e: &acmecast_acme::AcmeError) -> (&'static str, bool, &'static str) {
    match e {
        acmecast_acme::AcmeError::Problem {
            is_bad_nonce,
            requires_external_account,
            kind,
            ..
        } => {
            if *is_bad_nonce {
                ("bad_nonce", true, "CA 随机数失效，可安全重试")
            } else if *requires_external_account {
                (
                    "external_account_required",
                    false,
                    "CA 要求提供 EAB 凭据，请配置 eab_kid 与 eab_hmac_key",
                )
            } else if kind.contains("rateLimited") {
                (
                    "rate_limited",
                    true,
                    "请求达到 CA 频率限制，请等待一段时间后重试",
                )
            } else {
                ("ca_problem", false, "CA 校验或请求被拒绝")
            }
        }
        acmecast_acme::AcmeError::Timeout(_) => ("timeout", true, "等待 CA 响应超时，可重试"),
        acmecast_acme::AcmeError::Transport(_) => ("network_error", true, "网络连接失败，可重试"),
        acmecast_acme::AcmeError::Account(_) => ("account_error", false, "ACME 账号操作失败"),
        acmecast_acme::AcmeError::Order(_) => ("order_error", false, "订单操作失败"),
        acmecast_acme::AcmeError::Challenge(_) => ("challenge_error", false, "挑战校验失败"),
        acmecast_acme::AcmeError::Crypto(_) => ("crypto_error", false, "密钥或 CSR 计算失败"),
        acmecast_acme::AcmeError::Revocation(_) => ("revocation_error", false, "证书吊销失败"),
        acmecast_acme::AcmeError::Directory(_) => ("directory_error", false, "CA 目录解析失败"),
        acmecast_acme::AcmeError::UnknownCa(_, _) => ("unknown_ca", false, "未知的 CA 标识"),
        acmecast_acme::AcmeError::Other(_) => ("other", false, "其他 ACME 错误"),
        _ => ("other", false, "其他 ACME 错误"),
    }
}

/// 将 DNS 错误分类。
fn classify_dns_error(err: &acmecast_dns::Error) -> &'static str {
    match err {
        acmecast_dns::Error::InvalidCredentials { .. } => "invalid_credentials",
        acmecast_dns::Error::UnknownProviderType { .. } => "unknown_provider_type",
        acmecast_dns::Error::DuplicateProviderType(_) => "duplicate_provider_type",
        acmecast_dns::Error::UnsupportedChallenge(_) => "unsupported_challenge",
        acmecast_dns::Error::Provider(msg) => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("timeout") || lower.contains("timed out") {
                "timeout"
            } else if lower.contains("auth")
                || lower.contains("forbidden")
                || lower.contains("unauthorized")
                || lower.contains("permission")
            {
                "authentication_failure"
            } else if lower.contains("rate") || lower.contains("limit") {
                "rate_limited"
            } else {
                "provider_api_error"
            }
        }
        acmecast_dns::Error::Core(_) => "core_error",
        _ => "provider_api_error",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AcmeApplyInput, CertKeyAlgorithm, DnsChallengeKind, challenge_record,
        credential_effective_proxy, dns_alias_of, generate_key_and_csr, normalize_contacts,
        zone_of,
    };

    #[test]
    fn schema_marks_dns_zone_required_for_multiple_domains() {
        use std::sync::Arc;

        use super::CertApplyStep;
        use acmecast_dns::DnsProviderRegistry;
        use acmecast_pipeline::PipelineStep as _;

        let step = CertApplyStep::new(Arc::new(DnsProviderRegistry::new()));
        let schema = step.input_schema().expect("cert.apply 应声明输入结构");
        let zone = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("顶层应是对象")
            .get("dns_zone")
            .expect("dns_zone 应在 properties 里");
        let rendered = serde_json::to_value(zone).expect("dns_zone schema 应能序列化");
        assert_eq!(
            rendered["x-required-when"],
            serde_json::json!({ "Or": [
                { "MinItems": { "field": "domains", "count": 2 } },
                { "Not": { "Empty": "dns_alias" } },
            ]}),
            "dns_zone 应携带多域名与 domain-alias 两个必填条件的并集：{rendered}"
        );
        let description = rendered["description"].as_str().expect("dns_zone 应有说明");
        assert!(
            description.contains("多个域名"),
            "说明应包含多域名指引：{description}"
        );
    }

    #[test]
    fn schema_marks_key_algorithm_with_display_labels() {
        use std::sync::Arc;

        use super::CertApplyStep;
        use acmecast_dns::DnsProviderRegistry;
        use acmecast_pipeline::PipelineStep as _;

        let step = CertApplyStep::new(Arc::new(DnsProviderRegistry::new()));
        let schema = step.input_schema().expect("cert.apply 应声明输入结构");
        let algorithm = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("顶层应是对象")
            .get("key_algorithm")
            .expect("key_algorithm 应在 properties 里");
        let rendered = serde_json::to_value(algorithm).expect("key_algorithm schema 应能序列化");
        let labels = rendered["x-enum-labels"]
            .as_object()
            .expect("key_algorithm 应携带展示名映射");
        assert_eq!(
            labels["ecdsa_p256"], "ECDSA P-256",
            "四个选项都应有展示名：{rendered}"
        );
        assert_eq!(labels["rsa2048"], "RSA 2048");
        assert_eq!(
            rendered["default"], "ecdsa_p256",
            "schema 应携带缺省值供表单预填：{rendered}"
        );
    }

    /// challenge 输入收窄为唯一值：HTTP-01 尚无投放通道，下拉恒为 DNS-01，
    /// http-01 提交被 schema enum 拒绝。
    #[test]
    fn schema_narrows_challenge_to_dns01_only() {
        use std::sync::Arc;

        use super::CertApplyStep;
        use acmecast_dns::DnsProviderRegistry;
        use acmecast_pipeline::PipelineStep as _;

        let step = CertApplyStep::new(Arc::new(DnsProviderRegistry::new()));
        let schema = step.input_schema().expect("cert.apply 应声明输入结构");
        let rendered = serde_json::to_value(&schema).expect("schema 应能序列化");
        let challenge = &rendered["properties"]["challenge"];
        assert_eq!(
            challenge["enum"],
            serde_json::json!(["dns-01"]),
            "challenge 应只剩 dns-01 一个候选: {challenge}"
        );
        assert!(
            challenge.get("oneOf").is_none() && challenge.get("anyOf").is_none(),
            "schemars 的 oneOf 包裹应被替换掉: {challenge}"
        );
        assert_eq!(
            challenge["x-enum-labels"]["dns-01"], "DNS-01",
            "唯一候选应带展示名: {challenge}"
        );
        assert_eq!(
            challenge["default"], "dns-01",
            "缺省值应为 dns-01 供新建流水线的表单预填: {challenge}"
        );
        assert!(
            challenge.get("description").is_some(),
            "字段说明应保留: {challenge}"
        );
    }

    /// 存量配置缺 `challenge` 字段时反序列化回填 DNS-01（serde default）。
    #[test]
    fn missing_challenge_field_deserializes_to_dns01() {
        let input: AcmeApplyInput = serde_json::from_value(serde_json::json!({
            "domains": ["example.com"],
            "account_credential_id": 1,
        }))
        .expect("缺 challenge 应能反序列化");
        assert_eq!(input.challenge, DnsChallengeKind::Dns01);
    }

    #[test]
    fn each_algorithm_generates_matching_key_and_csr() {
        // RSA 位数由 rcgen（aws-lc-rs 后端）的 Rsa2048 档固定，不再重复断言。
        for (algorithm, expected) in [
            (
                CertKeyAlgorithm::EcdsaP256,
                acmecast_cert::KeyAlgorithm::EcdsaP256,
            ),
            (
                CertKeyAlgorithm::EcdsaP384,
                acmecast_cert::KeyAlgorithm::EcdsaP384,
            ),
            (
                CertKeyAlgorithm::Ed25519,
                acmecast_cert::KeyAlgorithm::Ed25519,
            ),
            (CertKeyAlgorithm::Rsa2048, acmecast_cert::KeyAlgorithm::Rsa),
        ] {
            let (key_pem, csr_der) = generate_key_and_csr(&["example.com".to_owned()], algorithm)
                .unwrap_or_else(|e| panic!("{algorithm:?} 生成应成功: {e}"));
            assert!(!csr_der.is_empty(), "CSR 应非空");
            assert_eq!(
                acmecast_cert::detect_algorithm(&key_pem).expect("识别私钥算法"),
                expected,
                "{algorithm:?} 生成的私钥类型应一致"
            );
        }
    }

    #[test]
    fn unknown_key_algorithm_is_rejected_and_default_is_p256() {
        use super::AcmeApplyInput;

        let input: AcmeApplyInput = serde_json::from_value(serde_json::json!({
            "domains": ["example.com"],
            "challenge": "dns-01",
            "account_credential_id": 1,
        }))
        .expect("缺省 key_algorithm 应可反序列化");
        assert_eq!(
            input.key_algorithm,
            CertKeyAlgorithm::EcdsaP256,
            "缺省应回退 ECDSA P-256"
        );

        let rejected = serde_json::from_value::<AcmeApplyInput>(serde_json::json!({
            "domains": ["example.com"],
            "challenge": "dns-01",
            "account_credential_id": 1,
            "key_algorithm": "dsa",
        }));
        assert!(rejected.is_err(), "未知算法值应在输入校验时被拒绝");
    }

    #[test]
    fn zone_of_only_trusts_multi_label_remainders() {
        // 三级以上域名剥第一段后剩余部分仍是合法 zone，推导可信。
        assert_eq!(zone_of("a.example.com").as_deref(), Some("example.com"));
        assert_eq!(zone_of("a.b.example.com").as_deref(), Some("b.example.com"));

        // 通配符的两级域名：zone 即 base domain（`*.example.org` → `example.org`、`*.example.test` → `example.test`）。
        assert_eq!(zone_of("*.example.org").as_deref(), Some("example.org"));
        assert_eq!(zone_of("*.example.test").as_deref(), Some("example.test"));
        assert_eq!(zone_of("*.example.com").as_deref(), Some("example.com"));

        // 二级域本身（非通配符）按 SEPC R3 视为自身即 zone，可直接推导。
        assert_eq!(zone_of("example.test").as_deref(), Some("example.test"));
        assert_eq!(zone_of("example.com").as_deref(), Some("example.com"));
        assert_eq!(zone_of("example.org").as_deref(), Some("example.org"));
    }

    #[test]
    fn a_cname_delegated_zone_splits_the_two_record_names() {
        // 流水线 #12 的真实配置：域名 *.example.test 的挑战记录 CNAME 委派到
        // example.edu 托管。写入名落在 dns_zone 下，CA 查询名留在授权域名一侧。
        let record = challenge_record("example.edu", "example.test", None, "value");

        assert_eq!(
            record.name, "_acme-challenge.example.edu",
            "写入名应在 dns_zone 下"
        );
        assert_eq!(
            record.ca_name, "_acme-challenge.example.test",
            "CA 查询名应按授权域名"
        );
        assert!(record.is_delegated());
        assert_eq!(
            record.relative_name().expect("写入名属于 dns_zone"),
            "_acme-challenge"
        );
        // 权威首跳要走委派源一侧，否则拿不到那条 CNAME。
        assert_eq!(record.ca_zone(), "example.test");
    }

    #[test]
    fn a_same_zone_setup_keeps_both_names_identical() {
        let record = challenge_record("example.test", "example.test", None, "value");

        assert_eq!(record.name, "_acme-challenge.example.test");
        assert_eq!(record.ca_name, "_acme-challenge.example.test");
        assert!(!record.is_delegated());
        assert_eq!(record.ca_zone(), "example.test");
    }

    #[test]
    fn a_derived_parent_zone_is_not_a_cname_delegation() {
        // 未配 dns_zone 时 zone 由授权域名推导。`a.example.com` 的 zone 是
        // `example.com`，DNS 提供商写 `_acme-challenge.example.com`、CA 查
        // `_acme-challenge.a.example.com`——名字不同但同属一个 zone，属普通
        // 委派而非 CNAME 委派，权威首跳应落在 example.com。
        let zone = zone_of("a.example.com").expect("三级域名可推导 zone");
        let record = challenge_record(&zone, "a.example.com", None, "value");

        assert_eq!(record.name, "_acme-challenge.example.com");
        assert_eq!(record.ca_name, "_acme-challenge.a.example.com");
        assert!(
            !record.is_delegated(),
            "两个名字同属 example.com，不该判成 CNAME 委派"
        );
        assert_eq!(record.ca_zone(), "example.com");
    }

    #[test]
    fn a_domain_alias_writes_to_the_alias_name_without_prefix() {
        // domain-alias 模式：CNAME 形如
        // `_acme-challenge.a.com → myalias.b.com`，写入名直接取 dns_alias
        // 原值，不拼接前缀；CA 查询名仍按授权域名派生，判为跨 zone 委派。
        let record = challenge_record("b.com", "a.com", Some("myalias.b.com"), "value");

        assert_eq!(record.name, "myalias.b.com", "写入名应取 dns_alias 原值");
        assert_eq!(record.ca_name, "_acme-challenge.a.com");
        assert_eq!(record.zone, "b.com");
        assert!(record.is_delegated());
        assert_eq!(
            record.relative_name().expect("写入名属于 dns_zone"),
            "myalias"
        );
        assert_eq!(record.ca_zone(), "a.com");
    }

    #[test]
    fn a_blank_domain_alias_falls_back_to_the_existing_behavior() {
        // dns_alias 留空/纯空白与未填一致：写入名仍是 _acme-challenge.<zone>。
        for alias in [None, Some(""), Some("   ")] {
            let record = challenge_record("b.com", "a.com", alias, "value");
            assert_eq!(record.name, "_acme-challenge.b.com", "alias={alias:?}");
        }
    }

    #[test]
    fn a_domain_alias_with_challenge_prefix_is_rejected() {
        // dns_alias 带 _acme-challenge. 前缀是 challenge-alias 语义，应拒绝并
        // 提示改用 dns_zone（纯函数校验，对应 3.5 中 provider 调用前的拒绝路径）。
        let input = AcmeApplyInput {
            domains: vec!["a.com".to_owned()],
            key_algorithm: CertKeyAlgorithm::default(),
            challenge: DnsChallengeKind::Dns01,
            account_credential_id: 1,
            dns_credential_id: None,
            dns_zone: Some("b.com".to_owned()),
            dns_alias: Some("_acme-challenge.b.com".to_owned()),
            wait_propagation: true,
            contacts: vec![],
            insecure_skip_verify: false,
            renew_before_days: None,
        };
        let error = dns_alias_of(&input).expect_err("带前缀的 dns_alias 应被拒绝");
        let message = error.to_string();
        assert!(message.contains("_acme-challenge.b.com"), "{message}");
        assert!(
            message.contains("dns_zone"),
            "应提示改用 dns_zone: {message}"
        );
    }

    #[test]
    fn a_domain_alias_outside_the_zone_fails_relative_name() {
        // 写入名不属于 dns_zone 时由 relative_name（provider 调用时）报错。
        let record = challenge_record("b.com", "a.com", Some("myalias.other.com"), "value");
        let error = record
            .relative_name()
            .expect_err("myalias.other.com 不属于 b.com")
            .to_string();
        assert!(
            error.contains("myalias.other.com") && error.contains("b.com"),
            "错误应可定位：{error}"
        );
    }

    #[test]
    fn a_domain_alias_without_dns_zone_fails_before_any_dns_call() {
        // domain-alias 模式必须显式 dns_zone；错误含 alias 值与提示，且在任何
        // DNS 调用（含 zone 推导探测）之前——纯函数校验保证这一点。
        let base = || AcmeApplyInput {
            domains: vec!["a.com".to_owned()],
            key_algorithm: CertKeyAlgorithm::default(),
            challenge: DnsChallengeKind::Dns01,
            account_credential_id: 1,
            dns_credential_id: None,
            dns_zone: None,
            dns_alias: Some("myalias.b.com".to_owned()),
            wait_propagation: true,
            contacts: vec![],
            insecure_skip_verify: false,
            renew_before_days: None,
        };
        for zone in [None, Some(""), Some("   ")] {
            let input = AcmeApplyInput {
                dns_zone: zone.map(str::to_owned),
                ..base()
            };
            let error = dns_alias_of(&input).expect_err("dns_zone 留空/纯空白应失败");
            let message = error.to_string();
            assert!(
                message.contains("myalias.b.com"),
                "错误应含 alias 值: {message}"
            );
            assert!(
                message.contains("dns_zone"),
                "应提示显式配置 dns_zone: {message}"
            );
        }
        // 正常搭配：dns_zone 非空白时校验通过，返回归一化后的 alias。
        let input = AcmeApplyInput {
            dns_zone: Some("b.com".to_owned()),
            ..base()
        };
        assert_eq!(
            dns_alias_of(&input).expect("正常搭配应通过").as_deref(),
            Some("myalias.b.com")
        );
    }

    #[test]
    fn schema_declares_dns_alias_with_required_when_union() {
        use std::sync::Arc;

        use super::CertApplyStep;
        use acmecast_dns::DnsProviderRegistry;
        use acmecast_pipeline::PipelineStep as _;

        let step = CertApplyStep::new(Arc::new(DnsProviderRegistry::new()));
        let schema = step.input_schema().expect("cert.apply 应声明输入结构");
        let rendered = serde_json::to_value(
            schema
                .get("properties")
                .and_then(|v| v.as_object())
                .expect("顶层应是对象")
                .get("dns_alias")
                .expect("dns_alias 应在 properties 里"),
        )
        .expect("dns_alias schema 应能序列化");
        let description = rendered["description"]
            .as_str()
            .expect("dns_alias 应有说明");
        assert!(
            description.contains("domain-alias"),
            "说明应提到 domain-alias 模式：{description}"
        );
        assert!(
            description.contains("_acme-challenge."),
            "说明应提醒值不带挑战前缀：{description}"
        );
    }

    #[test]
    fn schema_uses_dns_layout_field_order_and_half_width_domains() {
        use std::sync::Arc;

        use super::CertApplyStep;
        use acmecast_dns::DnsProviderRegistry;
        use acmecast_pipeline::PipelineStep as _;

        let step = CertApplyStep::new(Arc::new(DnsProviderRegistry::new()));
        let schema = step.input_schema().expect("cert.apply 应声明输入结构");
        let rendered = serde_json::to_value(&schema).expect("schema 应能序列化");
        assert_eq!(
            rendered["x-field-order"],
            serde_json::json!([
                "account_credential_id",
                "challenge",
                "contacts",
                "dns_credential_id",
                "dns_alias",
                "domains",
                "dns_zone",
                "key_algorithm",
                "wait_propagation",
                "insecure_skip_verify",
                "renew_before_days",
            ]),
            "布局：账号 | 挑战一行，联系人独占一行，凭据 | alias 一行，域名 | zone 一行：{rendered}"
        );
        let domains = rendered["properties"]["domains"].clone();
        assert_eq!(
            domains["x-half-width"],
            serde_json::json!(true),
            "domains 应压成半宽与 dns_zone 同行：{domains}"
        );
    }

    #[test]
    fn wildcard_csr_has_no_cn_and_keeps_wildcard_san() {
        // LE 把 CSR 的 CN 也并入标识符集合，与订单标识符做完全相等比较：
        // CN 会把 base domain 带进集合，通配订单的 finalize 会被判
        // 「CSR does not specify same identifiers as Order」。
        // 这里直接检查 DER 字节：subject 不得含 CN OID（2.5.4.3），SAN 原样保留 `*.`。
        let (_key_pem, csr_der) = generate_key_and_csr(
            &["example.com".to_owned(), "*.example.com".to_owned()],
            CertKeyAlgorithm::default(),
        )
        .expect("生成 CSR 应成功");

        let cn_oid: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
        assert!(
            !csr_der.windows(cn_oid.len()).any(|w| w == cn_oid),
            "CSR 的 subject 不应包含 CN"
        );
        assert!(
            csr_der
                .windows(b"*.example.com".len())
                .any(|w| w == b"*.example.com".as_slice()),
            "SAN 应原样保留通配符"
        );
    }

    #[test]
    fn bare_addresses_get_the_mailto_prefix() {
        assert_eq!(
            normalize_contacts(&["ops@example.com".to_owned()]),
            vec!["mailto:ops@example.com"]
        );
    }

    #[test]
    fn prefixed_addresses_are_kept_as_is() {
        assert_eq!(
            normalize_contacts(&["mailto:ops@example.com".to_owned()]),
            vec!["mailto:ops@example.com"]
        );
        // 前缀大小写不敏感，且不重复补全。
        assert_eq!(
            normalize_contacts(&["MAILTO:ops@example.com".to_owned()]),
            vec!["MAILTO:ops@example.com"]
        );
    }

    #[test]
    fn blank_entries_are_dropped() {
        assert!(normalize_contacts(&["".to_owned(), "  ".to_owned()]).is_empty());
    }

    #[test]
    fn mixed_entries_are_normalized_individually() {
        assert_eq!(
            normalize_contacts(&[
                "ops@example.com".to_owned(),
                "mailto:ca@example.com".to_owned(),
                "".to_owned(),
                " security@example.com ".to_owned(),
            ]),
            vec![
                "mailto:ops@example.com",
                "mailto:ca@example.com",
                "mailto:security@example.com",
            ]
        );
    }

    /// 探测永远报「zone 不存在」的替身：模拟提供商侧未托管任何候选 zone。
    #[derive(Debug)]
    struct AllNotFoundProvider;

    #[async_trait::async_trait]
    impl acmecast_dns::DnsProvider for AllNotFoundProvider {
        fn type_id(&self) -> &'static str {
            "all-not-found"
        }

        fn display_name(&self) -> &'static str {
            "全未命中替身"
        }

        fn credential_fields(&self) -> schemars::Schema {
            schemars::schema_for!(String)
        }

        async fn find_txt(
            &self,
            _: &serde_json::Value,
            _: &acmecast_dns::TxtRecord,
        ) -> acmecast_dns::Result<Vec<String>> {
            Err(acmecast_dns::Error::provider("zone not exist".to_owned()))
        }

        async fn create_txt(
            &self,
            _: &serde_json::Value,
            _: &acmecast_dns::TxtRecord,
        ) -> acmecast_dns::Result<()> {
            Ok(())
        }

        async fn delete_txt(
            &self,
            _: &serde_json::Value,
            _: &acmecast_dns::TxtRecord,
        ) -> acmecast_dns::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn wildcard_second_level_probes_miss_fall_back_to_base_domain() {
        // `*.example.net` 探测全未命中时，zone 应回退为 `example.net`（剥离 `*.`），
        // 而非原始 identifier `*.example.net`——后者会导致写入名 `_acme-challenge.*.example.net`。
        use super::resolve_wildcard_zone;

        let zone = resolve_wildcard_zone(
            &AllNotFoundProvider,
            &serde_json::json!({}),
            "*.example.net",
        )
        .await
        .expect("探测全未命中应回退而非报错");
        assert_eq!(zone, "example.net");
    }

    #[tokio::test]
    async fn wildcard_multi_level_probes_miss_fall_back_to_most_specific_candidate() {
        // `*.x.example.com` 逐级探测（`x.example.com` → `example.com`）全未命中时，
        // 回退到最具体候选 `x.example.com`，而非原始 identifier `*.x.example.com`。
        use super::resolve_wildcard_zone;

        let zone = resolve_wildcard_zone(
            &AllNotFoundProvider,
            &serde_json::json!({}),
            "*.x.example.com",
        )
        .await
        .expect("探测全未命中应回退而非报错");
        assert_eq!(zone, "x.example.com");
    }

    #[tokio::test]
    async fn fallback_paths_never_return_a_wildcard_prefix() {
        // 无论 identifier 形态如何，任何 fallback 路径的返回值都不得含 `*` 字符。
        use super::resolve_wildcard_zone;

        for identifier in ["*.example.net", "*.x.example.com", "*.example.org"] {
            let zone =
                resolve_wildcard_zone(&AllNotFoundProvider, &serde_json::json!({}), identifier)
                    .await
                    .unwrap_or_else(|e| panic!("{identifier} 回退应成功: {e}"));
            assert!(
                !zone.contains('*'),
                "{identifier} 回退值 `{zone}` 不应含 `*`"
            );
        }
    }

    #[test]
    fn schema_has_no_dns_provider_field() {
        use std::sync::Arc;

        use super::CertApplyStep;
        use acmecast_dns::DnsProviderRegistry;
        use acmecast_pipeline::PipelineStep as _;

        let step = CertApplyStep::new(Arc::new(DnsProviderRegistry::new()));
        let schema = step.input_schema().expect("cert.apply 应声明输入结构");
        let properties = &schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("顶层应是对象");
        assert!(
            !properties.contains_key("dns_provider"),
            "schema 不应包含 dns_provider 字段"
        );
        assert!(
            properties.contains_key("dns_credential_id"),
            "schema 应包含 dns_credential_id 字段"
        );
    }

    #[test]
    fn residual_dns_provider_is_silently_ignored() {
        use super::AcmeApplyInput;
        let input: AcmeApplyInput = serde_json::from_value(serde_json::json!({
            "domains": ["example.com"],
            "challenge": "dns-01",
            "account_credential_id": 1,
            "dns_provider": "cloud.cloudflare",
            "dns_credential_id": 4,
        }))
        .expect("残留 dns_provider 应被静默忽略，不报错");
        assert_eq!(input.dns_credential_id, Some(4));
    }

    /// 全局代理接线：DoH 传输层按步骤装配的 `proxy_url` 构建——
    /// 配置合法代理即经代理（DoH 回退与 inherit 凭据同源），非法值被拒
    /// 并提示 scheme，未配/留空则直连。
    #[test]
    fn the_doh_transport_follows_the_configured_global_proxy() {
        use std::sync::Arc;

        use super::CertApplyStep;
        use acmecast_dns::DnsProviderRegistry;

        let dns = Arc::new(DnsProviderRegistry::new());
        // 未配全局代理 → 直连构建成功。
        CertApplyStep::new(Arc::clone(&dns))
            .doh_http()
            .expect("未配代理应直连构建成功");
        // 留空/空白同样视为直连。
        CertApplyStep::new(Arc::clone(&dns))
            .with_proxy_url(Some("   "))
            .doh_http()
            .expect("空白代理应直连");
        // 配置合法全局代理 → 经代理构建成功。
        CertApplyStep::new(Arc::clone(&dns))
            .with_proxy_url(Some("socks5://127.0.0.1:7890"))
            .doh_http()
            .expect("合法代理应能构建 DoH 传输层");
        // 非法值被拒并提示支持的 scheme——证明 proxy_url 确实流入传输层构建。
        let error = CertApplyStep::new(dns)
            .with_proxy_url(Some("ftp://127.0.0.1:21"))
            .doh_http()
            .expect_err("非法代理应被拒绝");
        assert!(
            error.to_string().contains("socks5"),
            "应提示支持的 scheme: {error}"
        );
    }

    /// 凭据生效代理的三态判定与日志行脱敏：
    /// `inherit` 非空全局→走全局；`custom`→自带 URL；`direct`/`inherit`
    /// 但全局为空→直连不报行。日志行含 `proxy: via` 且不含 userinfo 明文。
    #[test]
    fn credential_proxy_line_follows_proxy_mode() {
        let custom = serde_json::json!({"proxy_mode": "custom", "proxy_url": "socks5://user:pass@10.0.0.1:3128"});
        let inherit = serde_json::json!({"proxy_mode": "inherit"});
        let direct = serde_json::json!({"proxy_mode": "direct"});
        let legacy = serde_json::json!({"proxy_url": "http://10.0.0.2:8080"});

        let global = Some("socks5://1.2.3.4:7890");
        // custom：自带 URL 优先，与全局无关。
        assert_eq!(
            credential_effective_proxy(&custom, global).as_deref(),
            Some("socks5://user:pass@10.0.0.1:3128")
        );
        // inherit：非空全局生效。
        assert_eq!(
            credential_effective_proxy(&inherit, global).as_deref(),
            Some("socks5://1.2.3.4:7890")
        );
        // inherit 但全局为空/未配 → 直连。
        assert_eq!(credential_effective_proxy(&inherit, None), None);
        assert_eq!(credential_effective_proxy(&inherit, Some("   ")), None);
        // direct：恒直连。
        assert_eq!(credential_effective_proxy(&direct, global), None);
        // 存量兼容：无 proxy_mode 但旧 proxy_url 有值 → custom。
        assert_eq!(
            credential_effective_proxy(&legacy, None).as_deref(),
            Some("http://10.0.0.2:8080")
        );

        // 日志行：含 `proxy: via`，userinfo 认证材料不落明文。
        let line = format!(
            "proxy: via {}",
            acmecast_dns::proxy_log_target("socks5://user:pass@10.0.0.1:3128")
        );
        assert!(line.starts_with("proxy: via "), "{line}");
        assert!(line.contains("10.0.0.1:3128"), "{line}");
        assert!(!line.contains("user:pass"), "凭据明文不得进日志: {line}");
        // 直连分支不产生日志行。
        assert!(credential_effective_proxy(&direct, global).is_none());
    }
}
