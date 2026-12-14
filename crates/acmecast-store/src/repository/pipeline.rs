//! 流水线定义仓储。
//!
//! 一条流水线由「若干有序步骤」构成，步骤顺序**由输入数组的位置决定**——
//! 输入里不带 `order_index` 字段，避免出现「数组里排第一、字段写着 5」这种
//! 自相矛盾的定义。
//!
//! 保存采用**整体替换**语义：以本次输入为准重建步骤集合。不做增量比对是因为
//! 「哪些步骤被保留了、哪些是新增的」这类推断需要引入步骤身份，而身份一旦
//! 传错就会静默改错定义；全量替换语义明确，代价只是多几条 INSERT。

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait,
};

use crate::entity::{pipeline, pipeline_step};
use crate::error::{Error, Result};

/// 一个步骤的输入。
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineStepInput {
    /// 任务类型标识。
    pub type_id: String,
    /// JSON 输入配置。
    pub input: serde_json::Value,
    /// 单步开关；停用后执行时跳过。
    pub enabled: bool,
}

/// 一条流水线的输入。
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineInput {
    /// 展示名称。
    pub name: String,
    /// 可选描述。
    pub description: Option<String>,
    /// 流水线级开关。
    pub enabled: bool,
    /// 运行结束（成功/失败）时接收简讯的通知渠道凭据 ID 列表。
    pub notification_channels: Vec<i64>,
    /// 按执行顺序排列的步骤，位置即顺序。
    pub steps: Vec<PipelineStepInput>,
}

/// 读出的一个步骤。
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineStep {
    /// 主键。
    pub id: i64,
    /// 执行顺序，从 0 起。
    pub order_index: i32,
    /// 任务类型标识。
    pub type_id: String,
    /// JSON 输入配置。
    pub input: serde_json::Value,
    /// 单步开关。
    pub enabled: bool,
}

/// 读出的完整流水线定义。
#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    /// 主键。
    pub id: i64,
    /// 展示名称。
    pub name: String,
    /// 可选描述。
    pub description: Option<String>,
    /// 流水线级开关。
    pub enabled: bool,
    /// 运行结束（成功/失败）时接收简讯的通知渠道凭据 ID 列表。
    pub notification_channels: Vec<i64>,
    /// 按执行顺序排列的步骤。
    pub steps: Vec<PipelineStep>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 最后更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 列表项：只带概要，不含步骤。
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineSummary {
    /// 主键。
    pub id: i64,
    /// 展示名称。
    pub name: String,
    /// 可选描述。
    pub description: Option<String>,
    /// 流水线级开关。
    pub enabled: bool,
    /// 运行结束（成功/失败）时接收简讯的通知渠道凭据 ID 列表。
    pub notification_channels: Vec<i64>,
    /// 步骤数量。
    pub step_count: usize,
    /// 最后更新时间。
    pub updated_at: DateTime<Utc>,
    /// 该流水线 `cert.apply` 步骤设置的域名集合（无 `cert.apply` 时为空）。
    pub domains: Vec<String>,
}

/// 流水线定义仓储。
#[derive(Debug)]
pub struct PipelineRepository<'db> {
    db: &'db DatabaseConnection,
}

impl<'db> PipelineRepository<'db> {
    /// 绑定数据库连接。
    #[must_use]
    pub fn new(db: &'db DatabaseConnection) -> Self {
        Self { db }
    }

    /// 新建（`id` 为 `None`）或整体更新（`id` 为 `Some`）一条流水线。
    ///
    /// 步骤集合被替换为本次输入的内容；返回流水线主键。
    pub async fn save(&self, id: Option<i64>, mut input: PipelineInput) -> Result<i64> {
        // 归一化发生在校验与入库之前：前端回显的必须是部署实际使用的
        // 配置，否则「表单里是目录、日志里是文件」会让排障多绕一圈。
        normalize_apply_domains(&mut input.steps);
        normalize_deploy_inputs(&mut input.steps);
        let name = input.name.trim();
        if name.is_empty() {
            return Err(Error::Validation("流水线名称不能为空".to_owned()));
        }
        if name.chars().count() > 255 {
            return Err(Error::Validation(
                "流水线名称不能超过 255 个字符".to_owned(),
            ));
        }
        if input.steps.is_empty() {
            // 没有步骤的流水线跑起来什么也不做，多半是保存了个半成品。
            return Err(Error::Validation(
                "流水线至少需要一个步骤；若想暂时停用请改 enabled 而不是删光步骤".to_owned(),
            ));
        }
        validate_step_limits(&input.steps)?;
        validate_apply_first(&input.steps)?;

        // 名称唯一：去空白后精确匹配，更新时排除自身。
        if let Some(conflict) = self.find_by_name(name).await? {
            let is_self = id.is_some_and(|own| own == conflict.id);
            if !is_self {
                return Err(Error::Conflict(format!("流水线名称已存在: {name}")));
            }
        }

        // 整个定义（含步骤集合）在一个事务里落库：中途失败时不留下半个定义。
        let transaction = self.db.begin().await?;
        let now = Utc::now();
        let description = normalize_description(input.description);
        let notification_channels = serde_json::to_string(&input.notification_channels)
            .expect("通知渠道 ID 数组的序列化不会失败");

        let pipeline_id = match id {
            Some(existing) => {
                if pipeline::Entity::find_by_id(existing)
                    .one(&transaction)
                    .await?
                    .is_none()
                {
                    return Err(Error::not_found("流水线", existing.to_string()));
                }
                pipeline::ActiveModel {
                    id: Set(existing),
                    name: Set(name.to_owned()),
                    description: Set(description),
                    enabled: Set(input.enabled),
                    notification_channels: Set(notification_channels),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .update(&transaction)
                .await?;
                existing
            }
            None => {
                pipeline::ActiveModel {
                    name: Set(name.to_owned()),
                    description: Set(description),
                    enabled: Set(input.enabled),
                    notification_channels: Set(notification_channels),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .insert(&transaction)
                .await?
                .id
            }
        };

        // 整体替换：先清空，再按输入顺序重建。
        pipeline_step::Entity::delete_many()
            .filter(pipeline_step::Column::PipelineId.eq(pipeline_id))
            .exec(&transaction)
            .await?;

        for (position, step) in input.steps.into_iter().enumerate() {
            let type_id = step.type_id.trim();
            if type_id.is_empty() {
                return Err(Error::Validation(format!(
                    "第 {} 个步骤缺少任务类型标识",
                    position + 1
                )));
            }

            pipeline_step::ActiveModel {
                pipeline_id: Set(pipeline_id),
                // 顺序由数组位置决定，不从输入里读。
                order_index: Set(position as i32),
                type_id: Set(type_id.to_owned()),
                input: Set(step.input),
                enabled: Set(step.enabled),
                ..Default::default()
            }
            .insert(&transaction)
            .await?;
        }

        if let Err(err) = transaction.commit().await {
            // 并发下应用层判重与唯一索引之间有窗口，冲突时转为可诊断的 Conflict。
            let msg = err.to_string();
            if msg.contains("UNIQUE") || msg.contains("Duplicate") || msg.contains("unique") {
                return Err(Error::Conflict(format!("流水线名称已存在: {name}")));
            }
            return Err(Error::Database(err));
        }
        Ok(pipeline_id)
    }

    /// 按 ID 读取完整定义（含按顺序排列的步骤）。
    pub async fn find(&self, id: i64) -> Result<Option<Pipeline>> {
        let Some(found) = pipeline::Entity::find_by_id(id).one(self.db).await? else {
            return Ok(None);
        };

        Ok(Some(Pipeline {
            id: found.id,
            name: found.name,
            description: found.description,
            enabled: found.enabled,
            notification_channels: parse_notification_channels(&found.notification_channels),
            steps: self.steps_of(id).await?,
            created_at: found.created_at,
            updated_at: found.updated_at,
        }))
    }

    /// 列出全部流水线概要，按主键降序。
    pub async fn list(&self) -> Result<Vec<PipelineSummary>> {
        let rows = pipeline::Entity::find()
            .order_by_desc(pipeline::Column::Id)
            .all(self.db)
            .await?;

        // 一次性取全部步骤：同时产出 step_count 与首个 cert.apply 的
        // domains，避免逐条流水线点查（N+1）。
        let step_rows = pipeline_step::Entity::find()
            .order_by_asc(pipeline_step::Column::OrderIndex)
            .all(self.db)
            .await?;
        let mut step_counts: HashMap<i64, usize> = HashMap::new();
        let mut apply_domains: HashMap<i64, Vec<String>> = HashMap::new();
        for row in &step_rows {
            *step_counts.entry(row.pipeline_id).or_default() += 1;
            if row.type_id.trim() == "cert.apply" && !apply_domains.contains_key(&row.pipeline_id) {
                apply_domains.insert(row.pipeline_id, parse_apply_domains(&row.input));
            }
        }

        let mut summaries = Vec::with_capacity(rows.len());
        for row in rows {
            summaries.push(PipelineSummary {
                id: row.id,
                name: row.name,
                description: row.description,
                enabled: row.enabled,
                notification_channels: parse_notification_channels(&row.notification_channels),
                step_count: step_counts.get(&row.id).copied().unwrap_or(0),
                domains: apply_domains.get(&row.id).cloned().unwrap_or_default(),
                updated_at: row.updated_at,
            });
        }
        Ok(summaries)
    }

    /// 删除流水线；返回它此前是否存在。
    ///
    /// 步骤由外键的级联删除一并清掉（见迁移里的 `on_delete = Cascade`），
    /// 这里不手工删——手工删反而会在级联失效时留下孤儿步骤。
    pub async fn delete(&self, id: i64) -> Result<bool> {
        let outcome = pipeline::Entity::delete_by_id(id).exec(self.db).await?;
        Ok(outcome.rows_affected > 0)
    }

    /// 读取某条流水线的步骤，按 `order_index` 升序。
    pub async fn steps_of(&self, pipeline_id: i64) -> Result<Vec<PipelineStep>> {
        let rows = pipeline_step::Entity::find()
            .filter(pipeline_step::Column::PipelineId.eq(pipeline_id))
            .order_by_asc(pipeline_step::Column::OrderIndex)
            .all(self.db)
            .await?;

        Ok(rows
            .into_iter()
            .map(|row| PipelineStep {
                id: row.id,
                order_index: row.order_index,
                type_id: row.type_id,
                input: row.input,
                enabled: row.enabled,
            })
            .collect())
    }

    /// 按去空白后精确名称查找流水线（用于唯一性校验）。
    async fn find_by_name(&self, name: &str) -> Result<Option<pipeline::Model>> {
        let found = pipeline::Entity::find()
            .filter(pipeline::Column::Name.eq(name))
            .one(self.db)
            .await?;
        Ok(found)
    }
}

/// 对 `cert.deploy` 步骤的路径字段做补全（目录写法 + 留空兜底）。
///
/// 只处理文件类目标（`local` / `ssh` / `s3` / `webdav`）：路径字段以 `/`
/// 结尾时视为目录补默认文件名；`local/ssh` 的路径字段「整个留空」（缺失/
/// null/空串/纯空白）时也补默认文件名。补全统一按去通配裸域名命名
/// （主域 `*.example.com` → `example.com.fullchain.cer`，与 `{domain}`
/// 占位符同语义；注意 `certs/ssl/` 证书库落盘仍用 `_wildcard.` 前缀，
/// 两者有意脱钩）。主域优先取同流水线 `cert.apply` 步骤的 `domains[0]`。
/// 主域可解析时补真实文件名入库并固化占位符，否则回落 `{domain}` 占位
/// 模板（部署期按当次材料主域展开）。非 `cert.deploy` 步骤与其它目标原样
/// 保留。
fn normalize_deploy_inputs(steps: &mut [PipelineStepInput]) {
    let primary = steps
        .iter()
        .filter(|step| step.type_id.trim() == "cert.apply")
        .find_map(|step| find_primary_domain(&step.input));
    let bare_domain = primary.as_deref().and_then(strip_wildcard);
    for step in steps {
        if step.type_id.trim() != "cert.deploy" {
            continue;
        }
        normalize_deploy_config(&mut step.input, bare_domain);
    }
}

/// 去除通配符得到裸域名：`*.example.com` → `example.com`；裸 `*` 视为无值。
///
/// 与 [`crate::filestore::domain_file_prefix`] 的差异：后者把 `*.` 映射为
/// `_wildcard.` 前缀（证书库 `certs/ssl/` 落盘命名），本函数返回裸域——
/// 部署侧目录/留空补全与 `{domain}` 占位符的统一取值语义（两者有意脱钩）。
fn strip_wildcard(domain: &str) -> Option<&str> {
    let stripped = domain.strip_prefix("*.");
    let bare = stripped.unwrap_or(domain);
    let bare = bare.trim();
    if bare == "*" || bare.is_empty() {
        None
    } else {
        Some(bare)
    }
}

/// 对字段值中的 `{domain}` 占位符做固化替换；裸域名未知时原样保留
/// （占位符是用户显式模板意图，解析不出主域时不臆造域名）。
fn replace_domain_placeholder(
    config: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    bare_domain: Option<&str>,
) {
    let Some(serde_json::Value::String(value)) = config.get_mut(field) else {
        return;
    };
    let Some(domain) = bare_domain else {
        return;
    };
    if value.contains("{domain}") {
        *value = value.replace("{domain}", domain);
    }
}

/// 对 `cert.apply` 步骤的域名集合做通配裸域补全。
///
/// 凡以 `*.` 开头的域名，剥掉一层前缀得到裸域（`*.example.com` →
/// `example.com`、`*.ex1.a.com` → `ex1.a.com`，不推导注册域）；裸域不在
/// 列表中时追加到末尾。通配与裸域在 CA 处是两张证书，成对配置免去手动
/// 补填。已存在不重复，非通配原样，非 `cert.apply` 步骤不参与。兼容
/// 顶层与 `config` 包裹两种 JSON 形态。
fn normalize_apply_domains(steps: &mut [PipelineStepInput]) {
    for step in steps.iter_mut() {
        if step.type_id.trim() != "cert.apply" {
            continue;
        }
        fill_wildcard_bare_domains(&mut step.input);
        if let Some(config) = step.input.get_mut("config") {
            fill_wildcard_bare_domains(config);
        }
    }
}

/// 对单个输入对象的 `domains` 数组补全通配裸域；无数组或缺省时原样。
fn fill_wildcard_bare_domains(input: &mut serde_json::Value) {
    let Some(domains) = input
        .get_mut("domains")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    let existing: Vec<String> = domains
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|domain| !domain.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let mut additions: Vec<String> = Vec::new();
    for domain in &existing {
        let Some(bare) = domain
            .strip_prefix("*.")
            .map(str::trim)
            .filter(|b| !b.is_empty())
        else {
            continue;
        };
        if !existing.iter().any(|item| item == bare) && !additions.iter().any(|item| item == bare) {
            additions.push(bare.to_owned());
        }
    }
    for bare in additions {
        domains.push(serde_json::Value::String(bare));
    }
}

/// 解析单个步骤输入里的 `domains` 字符串集合；无有效域名时为空。
///
/// 兼容顶层与 `config` 包裹两种 JSON 形态；列表概要与运行历史响应共用。
fn parse_apply_domains(input: &serde_json::Value) -> Vec<String> {
    let root = input.get("config").unwrap_or(input);
    root.get("domains")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|domain| !domain.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

/// 从 `cert.apply` 步骤输入里解析主域（`domains[0]`）。
///
/// `domains` 为空或非数组时视为未知。
fn find_primary_domain(input: &serde_json::Value) -> Option<String> {
    parse_apply_domains(input).into_iter().next()
}

/// 按 `target` 分支补全 `config` 里的目录字段与留空路径，并固化
/// `{domain}` 占位符。默认文件名统一按去通配裸域名（`bare_domain`）派生。
fn normalize_deploy_config(input: &mut serde_json::Value, bare_domain: Option<&str>) {
    let Some(object) = input.as_object_mut() else {
        return;
    };
    let target = object
        .get("target")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let Some(config) = object
        .get_mut("config")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };

    // 主域已知时目录写法入库即带裸域名的真实路径；未知时 local/ssh 目录
    // 写法回落 `{domain}` 占位符、s3/webdav 目录写法原样保留（部署时按
    // 本次主域展开——`{domain}` 只表达系统兜底与用户显式模板语义，避免
    // 同形不同义）。
    //
    // 目录写法与「整个留空」补全统一取去通配裸域名（`bare_domain`，
    // `*.example.com` → `example.com.fullchain.cer`），四文件目标同轨，
    // 与 `{domain}` 占位符的裸域语义一致；证书库 `certs/ssl/` 落盘仍用
    // `_wildcard.` 前缀，部署侧命名与其脱钩。
    let fallback_static = !matches!(target.as_str(), "s3" | "webdav");
    let bare_file = |suffix: &str| {
        bare_domain.map_or_else(
            || format!("{{domain}}.{suffix}"),
            |bare| format!("{bare}.{suffix}"),
        )
    };
    let fullchain_name = fallback_static.then(|| bare_file("fullchain.cer"));
    let ca_name = fallback_static.then(|| bare_file("ca.cer"));
    let key_name = fallback_static.then(|| bare_file("key"));
    // s3/webdav 的目录补全与留空补全同轨：主域可解析按裸域固化；不可解析
    // 落 `{domain}` 占位模板（部署执行期按当次证书主域展开）。
    let s3_fullchain_name = bare_file("fullchain.cer");
    let s3_ca_name = bare_file("ca.cer");
    let s3_key_name = bare_file("key");

    match target.as_str() {
        "local" => {
            // 部署目录与 SSH 对齐：归一化为带尾 `/` 并固化占位符。
            normalize_directory_value(config, "deploy_dir");
            replace_domain_placeholder(config, "deploy_dir", bare_domain);
            for (field, default_name) in [
                ("fullchain_path", fullchain_name.as_deref()),
                ("ca_path", ca_name.as_deref()),
                ("key_path", key_name.as_deref()),
            ] {
                fill_directory_field(config, field, default_name);
                replace_domain_placeholder(config, field, bare_domain);
            }
            // 留空（缺失/空串/纯空白）的路径字段自动补全默认文件名，与
            // SSH 完全同轨：主域可解析按去通配裸域名固化，不可解析写
            // `{domain}` 占位符，部署执行期按当次证书主域展开。ca_path
            // 同样纳入：缺失（`None`）与显式空白均补默认名，保存后回显
            // 即为真实写入路径。
            for (field, default_name) in [
                ("fullchain_path", bare_file("fullchain.cer")),
                ("ca_path", bare_file("ca.cer")),
                ("key_path", bare_file("key")),
            ] {
                fill_blank_remote_path(config, field, &default_name);
            }
            // fullchain 是文件写法（非 `/` 结尾）时，留空补全落的是裸域
            // 相对文件名；把它对齐到 fullchain 同目录（`/srv/ssl/cert.pem`
            // → `/srv/ssl/example.com.ca.cer`），与执行层 `derive_ca_path`
            // 的同目录派生语义一致，也避免无 `deploy_dir` 时相对名静默
            // 落到进程工作目录。目录写法与 deploy_dir 场景不受影响。
            align_blank_paths_to_fullchain_dir(config);
        }
        "ssh" => {
            // 部署目录单独归一化为带尾 `/` 的目录形态；路径字段随后既支持
            // 相对文件名（执行时与 deploy_dir 拼接），也兼容绝对路径与
            // `/` 结尾目录写法（存量）。
            normalize_directory_value(config, "deploy_dir");
            replace_domain_placeholder(config, "deploy_dir", bare_domain);
            for (field, default_name) in [
                ("fullchain_path", fullchain_name.as_deref()),
                ("ca_path", ca_name.as_deref()),
                ("key_path", key_name.as_deref()),
            ] {
                fill_directory_field(config, field, default_name);
                replace_domain_placeholder(config, field, bare_domain);
            }
            // 留空（缺失/空串/纯空白）的远端路径自动补全默认文件名：主域
            // 可解析按去通配裸域名固化（与 `{domain}` 占位符语义一致，
            // `*.example.com` → `example.com.fullchain.cer`）；不可解析写
            // `{domain}` 占位符，部署执行期按当次证书主域展开。
            for (field, default_name) in [
                ("fullchain_path", bare_file("fullchain.cer")),
                ("ca_path", bare_file("ca.cer")),
                ("key_path", bare_file("key")),
            ] {
                fill_blank_remote_path(config, field, &default_name);
            }
        }
        "s3" => {
            // 存量 `cert_filename` 是 `fullchain_filename` 的别名：归一化前
            // 先并入新字段（新字段优先），避免旧输入绕过目录/留空补全。
            migrate_legacy_alias(config, "fullchain_filename", "cert_filename");
            normalize_joined_prefix(config, "prefix");
            replace_domain_placeholder(config, "prefix", bare_domain);
            for (field, default_name) in [
                ("fullchain_filename", s3_fullchain_name.as_str()),
                ("ca_filename", s3_ca_name.as_str()),
                ("key_filename", s3_key_name.as_str()),
            ] {
                fill_directory_field(config, field, Some(default_name));
                fill_blank_remote_path(config, field, default_name);
                replace_domain_placeholder(config, field, bare_domain);
            }
        }
        "webdav" => {
            // 存量 `cert_path` 是 `fullchain_path` 的别名：归一化前先并入
            // 新字段（新字段优先），避免旧输入绕过目录/留空补全。
            migrate_legacy_alias(config, "fullchain_path", "cert_path");
            normalize_joined_prefix(config, "base_path");
            replace_domain_placeholder(config, "base_path", bare_domain);
            for (field, default_name) in [
                ("fullchain_path", s3_fullchain_name.as_str()),
                ("ca_path", s3_ca_name.as_str()),
                ("key_path", s3_key_name.as_str()),
            ] {
                fill_directory_field(config, field, Some(default_name));
                fill_blank_remote_path(config, field, default_name);
                replace_domain_placeholder(config, field, bare_domain);
            }
        }
        _ => {}
    }
}

/// 旧字段名并入新字段：新字段有非空值时丢弃旧键（新字段优先），否则把
/// 旧键值搬到新字段并删除旧键。避免 `duplicate field` 与旧别名绕过补全。
fn migrate_legacy_alias(
    config: &mut serde_json::Map<String, serde_json::Value>,
    new_field: &str,
    old_field: &str,
) {
    let old_value = config.get(old_field).cloned();
    let new_filled = config
        .get(new_field)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    if new_filled {
        config.remove(old_field);
    } else if let Some(value) = old_value {
        config.insert(new_field.to_owned(), value);
        config.remove(old_field);
    }
}

/// 目录判据：`trim()` 后以 `/` 结尾；空白与缺省不触发。
fn fill_directory_field(
    config: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    default_name: Option<&str>,
) {
    let Some(default_name) = default_name else {
        return;
    };
    let Some(serde_json::Value::String(value)) = config.get_mut(field) else {
        return;
    };
    let trimmed = value.trim();
    if trimmed.is_empty() || !trimmed.ends_with('/') {
        return;
    }
    let filled = format!("{trimmed}{default_name}");
    *value = filled;
}

/// SSH 远端路径留空补全：字段缺失、null、空串或纯空白时写入默认文件名。
///
/// 与 [`fill_directory_field`] 的目录判据（`/` 结尾才补全）互补：这里只
/// 兜底「整个留空」的字段，用户不必逐个手填默认文件名。显式 null 与缺失
/// 同样视为留空（前端对未填字段会提交 null）。非字符串的非空值原样保留。
fn fill_blank_remote_path(
    config: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    default_name: &str,
) {
    match config.get(field) {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::String(value)) if value.trim().is_empty() => {}
        Some(_) => return,
    }
    config.insert(
        field.to_owned(),
        serde_json::Value::String(default_name.to_owned()),
    );
}

/// 把 `local` 留空补全出的相对文件名对齐到 fullchain 同目录。
///
/// fullchain 以 `/` 结尾（目录写法）或配置了 `deploy_dir` 时不适用——
/// 两种情况下相对名已有落点（补全时拼进了目录 / 执行期与部署目录拼接）。
/// 仅当 fullchain 是文件路径（含目录部分）且补全值是相对文件名时，把
/// `ca_path` / `key_path` 的补全值改写为 fullchain 同目录的文件名。
fn align_blank_paths_to_fullchain_dir(config: &mut serde_json::Map<String, serde_json::Value>) {
    let fullchain = config
        .get("fullchain_path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if fullchain.ends_with('/') || fullchain.is_empty() {
        return;
    }
    // 目录部分：取最后一个 `/` 之前；无 `/`（纯文件名）则无可对齐目录。
    let Some((dir, _)) = fullchain.rsplit_once('/') else {
        return;
    };
    if dir.is_empty() {
        return;
    }
    let mut aligned: Vec<(String, String)> = Vec::new();
    for field in ["ca_path", "key_path"] {
        let Some(serde_json::Value::String(value)) = config.get(field) else {
            continue;
        };
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.contains('/') {
            // 空值不该出现在这里（前面已补全）；含 `/` 是用户路径，
            // 都不属于「留空补全出的相对名」。`{domain}` 占位模板同属
            // 留空补全产物，一并对齐目录。
            continue;
        }
        aligned.push((field.to_owned(), format!("{dir}/{trimmed}")));
    }
    for (field, path) in aligned {
        config.insert(field, serde_json::Value::String(path));
    }
}

/// 对象键/基路径前缀：去空白与首尾 `/`，非空时补一个 `/`。
fn normalize_joined_prefix(config: &mut serde_json::Map<String, serde_json::Value>, field: &str) {
    let Some(serde_json::Value::String(value)) = config.get_mut(field) else {
        return;
    };
    let trimmed = value.trim().trim_matches('/').to_owned();
    *value = if trimmed.is_empty() {
        trimmed
    } else {
        format!("{trimmed}/")
    };
}

/// 文件系统目录值归一化：去首尾空白，尾部恰有一个 `/`；空白归一为空。
///
/// 与 [`normalize_joined_prefix`]（S3/WebDAV 的对象键前缀）的差异：保留
/// 前导 `/`——`deploy_dir` 是远端文件系统目录，绝对路径的前导斜杠是
/// 语义的一部分，不能被当对象键剥掉。
fn normalize_directory_value(config: &mut serde_json::Map<String, serde_json::Value>, field: &str) {
    let Some(serde_json::Value::String(value)) = config.get_mut(field) else {
        return;
    };
    let trimmed = value.trim().trim_end_matches('/').to_owned();
    *value = if trimmed.is_empty() {
        trimmed
    } else {
        format!("{trimmed}/")
    };
}

/// 校验步骤次数：`cert.apply` 至多一次，`cert.deploy` 不限。
fn validate_step_limits(steps: &[PipelineStepInput]) -> Result<()> {
    let apply = steps
        .iter()
        .filter(|s| s.type_id.trim() == "cert.apply")
        .count();
    if apply > 1 {
        return Err(Error::Validation("cert.apply 仅允许添加一次".to_owned()));
    }
    Ok(())
}

/// 校验 `cert.apply` 必存、必须位于第一个位置且保持启用。
///
/// 「申请并入库证书」是流水线的固有起点：`cert.deploy` 依赖其产物，缺失
/// 或挪到中间都会让运行必然失败；首位步骤被关掉同样让流水线名存实亡。
/// 计数（恰好一次）由 [`validate_step_limits`] 负责，这里判位置、缺失与
/// 启用状态。缺失与位置不对共用一条错误信息——用户的修正动作相同（把
/// `cert.apply` 放回首位），一条信息足够定位；启用关闭则单独指明。
fn validate_apply_first(steps: &[PipelineStepInput]) -> Result<()> {
    match steps.first() {
        Some(step) if step.type_id.trim() == "cert.apply" => {
            if !step.enabled {
                return Err(Error::Validation("cert.apply 步骤必须保持启用".to_owned()));
            }
            Ok(())
        }
        _ => Err(Error::Validation(
            "流水线必须以 cert.apply 作为第一个步骤".to_owned(),
        )),
    }
}

/// 把描述里的空白归一成 `None`，免得库里出现「有值但是空的」描述。
fn normalize_description(description: Option<String>) -> Option<String> {
    description
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// 解析库中的通知渠道文本为凭据 ID 列表。
///
/// 非法 JSON 视作空集合（不投递）：通知是运行结束后的尽力而为动作，
/// 库中脏数据不应让读取流水线定义整体失败。
fn parse_notification_channels(text: &str) -> Vec<i64> {
    serde_json::from_str(text).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn deploy_step(target: &str, config: serde_json::Value) -> PipelineStepInput {
        PipelineStepInput {
            type_id: "cert.deploy".to_owned(),
            input: json!({ "target": target, "config": config }),
            enabled: true,
        }
    }

    fn normalized(mut step: PipelineStepInput) -> PipelineStepInput {
        normalize_deploy_inputs(std::slice::from_mut(&mut step));
        step
    }

    #[test]
    fn local_directory_paths_get_the_default_file_names() {
        // 主域未知（本用例无 cert.apply）：目录写法回落 `{domain}` 占位符，
        // 部署执行期按当次证书主域展开。
        let step = normalized(deploy_step(
            "local",
            json!({
                "fullchain_path": "/data/certs/ssl/",
                "ca_path": "/data/certs/ssl/",
                "key_path": "/data/certs/ssl/",
                "reload_command": "nginx -s reload"
            }),
        ));

        assert_eq!(
            step.input,
            json!({
                "target": "local",
                "config": {
                    "fullchain_path": "/data/certs/ssl/{domain}.fullchain.cer",
                    "ca_path": "/data/certs/ssl/{domain}.ca.cer",
                    "key_path": "/data/certs/ssl/{domain}.key",
                    "reload_command": "nginx -s reload"
                }
            })
        );
    }

    #[test]
    fn ssh_directory_paths_get_the_default_file_names() {
        let step = normalized(deploy_step(
            "ssh",
            json!({
                "credential_id": 1,
                "fullchain_path": "/srv/ssl/",
                "key_path": "/srv/ssl/"
            }),
        ));
        let config = &step.input["config"];

        // 目录写法照常补全：主域未知（本用例无 cert.apply）时回落 {domain}
        // 占位符，执行层按当次证书主域展开；留空的 ca_path 也在留空补全
        // 范围内。
        assert_eq!(config["fullchain_path"], "/srv/ssl/{domain}.fullchain.cer");
        assert_eq!(config["key_path"], "/srv/ssl/{domain}.key");
        assert_eq!(config["ca_path"], "{domain}.ca.cer");
    }

    #[test]
    fn ssh_blank_paths_are_filled_with_prefixed_names() {
        // 主域已知：留空（空串/纯空白/null）补全为带前缀的真实文件名，
        // 与 certs/ssl/ 落盘命名同源；三字段分别独立补全。
        let steps = normalized_steps(deploy_steps(
            Some(&["example.com"]),
            "ssh",
            json!({
                "credential_id": 1,
                "fullchain_path": "",
                "ca_path": "   ",
                "key_path": null
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["fullchain_path"], "example.com.fullchain.cer");
        assert_eq!(config["ca_path"], "example.com.ca.cer");
        assert_eq!(config["key_path"], "example.com.key");
    }

    #[test]
    fn ssh_wildcard_directory_path_uses_bare_domain() {
        // 通配主域：目录写法补全按去通配裸域名（与留空补全、{domain}
        // 占位符同轨；证书库 certs/ssl/ 落盘的 _wildcard. 命名与部署侧脱钩）。
        let steps = normalized_steps(deploy_steps(
            Some(&["*.example.com"]),
            "ssh",
            json!({ "credential_id": 1, "key_path": "/srv/ssl/" }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["key_path"], "/srv/ssl/example.com.key");
    }

    #[test]
    fn ssh_wildcard_blank_paths_use_bare_domain() {
        // 通配主域：留空补全按去通配裸域名（与 {domain} 占位符语义一致），
        // 而非证书库落盘的 _wildcard 前缀。
        let steps = normalized_steps(deploy_steps(
            Some(&["*.example.com"]),
            "ssh",
            json!({ "credential_id": 1, "fullchain_path": "", "ca_path": "", "key_path": "" }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["fullchain_path"], "example.com.fullchain.cer");
        assert_eq!(config["ca_path"], "example.com.ca.cer");
        assert_eq!(config["key_path"], "example.com.key");
    }

    #[test]
    fn ssh_blank_paths_fall_back_to_domain_placeholder() {
        // 主域未知（无 cert.apply 步骤）：写入 {domain} 占位符，部署
        // 执行期按当次证书主域展开。
        let step = normalized(deploy_step(
            "ssh",
            json!({
                "credential_id": 1,
                "fullchain_path": "",
                "ca_path": "",
                "key_path": ""
            }),
        ));
        let config = &step.input["config"];
        assert_eq!(config["fullchain_path"], "{domain}.fullchain.cer");
        assert_eq!(config["ca_path"], "{domain}.ca.cer");
        assert_eq!(config["key_path"], "{domain}.key");
    }

    #[test]
    fn a_relative_directory_is_filled_too() {
        let step = normalized(deploy_step(
            "local",
            json!({
                "fullchain_path": "certs/ssl/",
                "key_path": "certs/ssl/key.pem"
            }),
        ));
        let config = &step.input["config"];

        assert_eq!(config["fullchain_path"], "certs/ssl/{domain}.fullchain.cer");
        // 非目录写法原样保留。
        assert_eq!(config["key_path"], "certs/ssl/key.pem");
    }

    #[test]
    fn s3_directory_fields_are_filled_and_prefix_is_normalized() {
        let steps = normalized_steps(deploy_steps(
            Some(&["example.com"]),
            "s3",
            json!({
                "credential_id": 1,
                "prefix": "acme",
                "fullchain_filename": "certs/",
                "ca_filename": "certs/",
                "key_filename": "my-keys/"
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];

        assert_eq!(config["prefix"], "acme/");
        assert_eq!(
            config["fullchain_filename"],
            "certs/example.com.fullchain.cer"
        );
        assert_eq!(config["ca_filename"], "certs/example.com.ca.cer");
        assert_eq!(config["key_filename"], "my-keys/example.com.key");
    }

    #[test]
    fn webdav_directory_fields_are_filled_and_base_path_is_normalized() {
        let steps = normalized_steps(deploy_steps(
            Some(&["example.com"]),
            "webdav",
            json!({
                "credential_id": 1,
                "base_path": "/dav/certs/",
                "fullchain_path": "certs/",
                "ca_path": "certs/",
                "key_path": "certs/"
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];

        assert_eq!(config["base_path"], "dav/certs/");
        assert_eq!(config["key_path"], "certs/example.com.key");
        assert_eq!(config["fullchain_path"], "certs/example.com.fullchain.cer");
        assert_eq!(config["ca_path"], "certs/example.com.ca.cer");
    }

    #[test]
    fn unknown_primary_domain_falls_back_to_placeholder_for_s3_webdav() {
        // 主域未知：s3/webdav 目录写法与留空补全均落 `{domain}` 占位模板，
        // 部署执行期按当次证书主域展开（与 local/ssh 同轨）。
        let steps = normalized_steps(deploy_steps(
            None,
            "s3",
            json!({
                "credential_id": 1,
                "fullchain_filename": "certs/",
                "key_filename": ""
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["fullchain_filename"], "certs/{domain}.fullchain.cer");
        assert_eq!(config["key_filename"], "{domain}.key");

        let steps = normalized_steps(deploy_steps(
            None,
            "webdav",
            json!({
                "credential_id": 1,
                "ca_path": "certs/"
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["ca_path"], "certs/{domain}.ca.cer");
        assert_eq!(config["fullchain_path"], "{domain}.fullchain.cer");
    }

    #[test]
    fn blank_s3_webdav_templates_get_bare_domain_defaults() {
        // 留空补全：s3/webdav 模板字段整个留空时，保存层按主域裸域补默认
        // 文件名，与 SSH 留空补全同形（回显即真实生效值）。
        let steps = normalized_steps(deploy_steps(
            Some(&["*.example.com"]),
            "s3",
            json!({
                "credential_id": 1,
                "fullchain_filename": null,
                "ca_filename": " ",
                "key_filename": ""
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["fullchain_filename"], "example.com.fullchain.cer");
        assert_eq!(config["ca_filename"], "example.com.ca.cer");
        assert_eq!(config["key_filename"], "example.com.key");

        let steps = normalized_steps(deploy_steps(
            Some(&["example.com"]),
            "webdav",
            json!({ "credential_id": 1 }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["fullchain_path"], "example.com.fullchain.cer");
        assert_eq!(config["ca_path"], "example.com.ca.cer");
        assert_eq!(config["key_path"], "example.com.key");
    }

    #[test]
    fn domain_placeholder_is_fixed_at_save_when_primary_domain_known() {
        // {domain} 占位符：保存时主域可解析则固化替换入库。
        let steps = normalized_steps(deploy_steps(
            Some(&["sub.example.com"]),
            "ssh",
            json!({
                "credential_id": 1,
                "deploy_dir": "/srv/ssl/{domain}/",
                "fullchain_path": "/srv/ssl/{domain}/fullchain.cer",
                "ca_path": "/srv/ssl/{domain}/ca.cer",
                "key_path": "/srv/ssl/{domain}/site.key",
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["deploy_dir"], "/srv/ssl/sub.example.com/");
        assert_eq!(
            config["fullchain_path"],
            "/srv/ssl/sub.example.com/fullchain.cer"
        );
        assert_eq!(config["key_path"], "/srv/ssl/sub.example.com/site.key");
    }

    #[test]
    fn wildcard_domain_is_stripped_for_the_placeholder() {
        // 通配去通配：*.example.com → example.com（部署侧目录/留空补全与
        // {domain} 占位符同取裸域；证书库落盘的 _wildcard. 命名与部署侧脱钩）。
        let steps = normalized_steps(deploy_steps(
            Some(&["*.example.com"]),
            "ssh",
            json!({
                "credential_id": 1,
                "deploy_dir": "/srv/ssl/{domain}/",
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["deploy_dir"], "/srv/ssl/example.com/");
    }

    #[test]
    fn placeholder_survives_when_primary_domain_unknown() {
        // 保存时无法解析主域：占位符原样保留（部署执行期按材料替换）。
        let steps = normalized_steps(deploy_steps(
            None,
            "ssh",
            json!({
                "credential_id": 1,
                "deploy_dir": "/srv/ssl/{domain}/",
                "fullchain_path": "/srv/ssl/{domain}/fullchain.cer",
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["deploy_dir"], "/srv/ssl/{domain}/");
        assert_eq!(config["fullchain_path"], "/srv/ssl/{domain}/fullchain.cer");
    }

    #[test]
    fn local_supports_deploy_dir_with_placeholder() {
        // local 目标与 SSH 同构：deploy_dir 归一化 + {domain} 固化。
        let steps = normalized_steps(deploy_steps(
            Some(&["*.example.com"]),
            "local",
            json!({
                "deploy_dir": "/data/certs/{domain}",
                "fullchain_path": "fullchain.cer",
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["deploy_dir"], "/data/certs/example.com/");
        assert_eq!(config["fullchain_path"], "fullchain.cer");
    }

    fn deploy_steps(
        apply_domains: Option<&[&str]>,
        target: &str,
        config: serde_json::Value,
    ) -> Vec<PipelineStepInput> {
        let mut steps = Vec::new();
        if let Some(domains) = apply_domains {
            steps.push(PipelineStepInput {
                type_id: "cert.apply".to_owned(),
                input: json!({ "domains": domains }),
                enabled: true,
            });
        }
        steps.push(deploy_step(target, config));
        steps
    }

    fn normalized_steps(mut steps: Vec<PipelineStepInput>) -> Vec<PipelineStepInput> {
        normalize_deploy_inputs(&mut steps);
        steps
    }

    #[test]
    fn wildcard_primary_domain_prefills_bare_names() {
        // 通配主域：目录写法补全按去通配裸域名（local 与 s3/webdav 同轨；
        // 证书库 certs/ssl/ 落盘的 _wildcard. 命名与部署侧脱钩）。
        let steps = normalized_steps(deploy_steps(
            Some(&["*.example.com"]),
            "local",
            json!({
                "fullchain_path": "/tmp/t1/",
                "ca_path": "/tmp/t1/",
                "key_path": "/tmp/t1/"
            }),
        ));

        assert_eq!(
            steps[1].input["config"],
            json!({
                "fullchain_path": "/tmp/t1/example.com.fullchain.cer",
                "ca_path": "/tmp/t1/example.com.ca.cer",
                "key_path": "/tmp/t1/example.com.key"
            })
        );
    }

    #[test]
    fn wildcard_primary_domain_prefills_s3_and_webdav_without_placeholder() {
        let steps = normalized_steps(deploy_steps(
            Some(&["*.example.com"]),
            "s3",
            json!({ "key_filename": "my-keys/" }),
        ));
        assert_eq!(
            steps[1].input["config"]["key_filename"],
            "my-keys/example.com.key"
        );

        let steps = normalized_steps(deploy_steps(
            Some(&["sub.example.com"]),
            "webdav",
            json!({ "ca_path": "certs/" }),
        ));
        assert_eq!(
            steps[1].input["config"]["ca_path"],
            "certs/sub.example.com.ca.cer"
        );
    }

    #[test]
    fn apply_primary_domain_inside_config_is_resolved_too() {
        let steps = vec![
            PipelineStepInput {
                type_id: "cert.apply".to_owned(),
                input: json!({ "config": { "domains": ["example.com"] } }),
                enabled: true,
            },
            deploy_step("local", json!({ "key_path": "/etc/ssl/" })),
        ];
        let steps = normalized_steps(steps);

        assert_eq!(
            steps[1].input["config"]["key_path"],
            "/etc/ssl/example.com.key"
        );
    }

    #[test]
    fn non_directory_values_keep_bare_names_untouched() {
        let steps = normalized_steps(deploy_steps(
            Some(&["*.example.com"]),
            "local",
            json!({
                "fullchain_path": "/tmp/t1/custom.pem",
                "key_path": "/tmp/t1/"
            }),
        ));

        assert_eq!(
            steps[1].input["config"]["fullchain_path"],
            "/tmp/t1/custom.pem"
        );
        assert_eq!(
            steps[1].input["config"]["key_path"],
            "/tmp/t1/example.com.key"
        );
    }

    #[test]
    fn blank_local_paths_get_bare_domain_defaults() {
        // 主域已知：local 的 fullchain/ca/key 留空（空串/纯空白/null）补全
        // 为去通配裸域名的真实文件名，与 ssh 同轨。
        let steps = normalized_steps(deploy_steps(
            Some(&["*.example.com"]),
            "local",
            json!({
                "fullchain_path": "",
                "ca_path": "   ",
                "key_path": null
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["fullchain_path"], "example.com.fullchain.cer");
        assert_eq!(config["ca_path"], "example.com.ca.cer");
        assert_eq!(config["key_path"], "example.com.key");
    }

    #[test]
    fn blank_local_paths_align_to_fullchain_directory() {
        // fullchain 是文件写法时，留空的 ca/key 补全对齐到同目录：与执行层
        // derive_ca_path 的同目录派生语义一致，避免无 deploy_dir 时相对名
        // 落到进程工作目录。
        let steps = normalized_steps(deploy_steps(
            Some(&["example.com"]),
            "local",
            json!({
                "fullchain_path": "/srv/ssl/cert.pem",
                "key_path": "/srv/ssl/key.pem"
            }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["fullchain_path"], "/srv/ssl/cert.pem");
        assert_eq!(config["ca_path"], "/srv/ssl/example.com.ca.cer");
        assert_eq!(config["key_path"], "/srv/ssl/key.pem");

        // key 也留空时跟随 fullchain 同目录。
        let steps = normalized_steps(deploy_steps(
            Some(&["example.com"]),
            "local",
            json!({ "fullchain_path": "/srv/ssl/cert.pem" }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["ca_path"], "/srv/ssl/example.com.ca.cer");
        assert_eq!(config["key_path"], "/srv/ssl/example.com.key");

        // 主域未知：占位模板同样落在 fullchain 同目录。
        let steps = normalized_steps(deploy_steps(
            None,
            "local",
            json!({ "fullchain_path": "/srv/ssl/cert.pem" }),
        ));
        let config = &steps.last().expect("部署步骤应存在").input["config"];
        assert_eq!(config["ca_path"], "/srv/ssl/{domain}.ca.cer");
        assert_eq!(config["key_path"], "/srv/ssl/{domain}.key");
    }

    #[test]
    fn blank_local_paths_fall_back_to_domain_placeholder() {
        // 主域未知（无 cert.apply 步骤）：local 留空补全写 {domain} 占位符，
        // 部署执行期按当次证书主域展开。
        let step = normalized(deploy_step(
            "local",
            json!({ "fullchain_path": "", "key_path": null }),
        ));
        let config = &step.input["config"];
        assert_eq!(config["fullchain_path"], "{domain}.fullchain.cer");
        assert_eq!(config["ca_path"], "{domain}.ca.cer");
        assert_eq!(config["key_path"], "{domain}.key");
    }

    #[test]
    fn non_blank_local_paths_are_left_alone() {
        let step = normalized(deploy_step(
            "local",
            json!({
                "fullchain_path": "/data/certs/fullchain.pem",
                "ca_path": "/data/certs/ca.pem",
                "key_path": "/data/certs/key.pem"
            }),
        ));
        let config = &step.input["config"];

        assert_eq!(config["fullchain_path"], "/data/certs/fullchain.pem");
        assert_eq!(config["ca_path"], "/data/certs/ca.pem");
        assert_eq!(config["key_path"], "/data/certs/key.pem");
    }

    #[test]
    fn other_steps_and_targets_are_not_touched() {
        let apply = PipelineStepInput {
            type_id: "cert.apply".to_owned(),
            input: json!({ "domains": ["example.com"] }),
            enabled: true,
        };
        let unknown = deploy_step("tencent-ssl", json!({ "fullchain_path": "/etc/ssl/" }));

        assert_eq!(normalized(apply.clone()).input, apply.input);
        assert_eq!(normalized(unknown.clone()).input, unknown.input);
    }

    fn apply_step(input: serde_json::Value) -> PipelineStepInput {
        PipelineStepInput {
            type_id: "cert.apply".to_owned(),
            input,
            enabled: true,
        }
    }

    fn normalized_apply(input: serde_json::Value) -> serde_json::Value {
        let mut step = apply_step(input);
        normalize_apply_domains(std::slice::from_mut(&mut step));
        step.input
    }

    #[test]
    fn wildcard_domain_gets_a_bare_domain_appended() {
        assert_eq!(
            normalized_apply(json!({ "domains": ["*.example.com"] }))["domains"],
            json!(["*.example.com", "example.com"])
        );
    }

    #[test]
    fn multi_level_wildcard_strips_one_prefix_layer() {
        assert_eq!(
            normalized_apply(json!({ "domains": ["*.ex1.a.com"] }))["domains"],
            json!(["*.ex1.a.com", "ex1.a.com"])
        );
    }

    #[test]
    fn existing_bare_domain_is_not_duplicated() {
        assert_eq!(
            normalized_apply(json!({ "domains": ["*.example.com", "example.com"] }))["domains"],
            json!(["*.example.com", "example.com"])
        );
    }

    #[test]
    fn non_wildcard_domains_stay_untouched() {
        let input = json!({ "domains": ["a.example.com", "b.example.com"] });
        assert_eq!(normalized_apply(input.clone())["domains"], input["domains"]);
    }

    #[test]
    fn apply_domains_inside_config_are_completed_too() {
        assert_eq!(
            normalized_apply(json!({ "config": { "domains": ["*.example.com"] } }))["config"]["domains"],
            json!(["*.example.com", "example.com"])
        );
    }

    #[test]
    fn ssh_deploy_dir_is_normalized_to_a_trailing_slash() {
        let step = normalized(deploy_step(
            "ssh",
            json!({ "credential_id": 1, "deploy_dir": "/srv/acme/ssl", "key_path": "example.cn.key" }),
        ));
        assert_eq!(step.input["config"]["deploy_dir"], "/srv/acme/ssl/");

        let step = normalized(deploy_step(
            "ssh",
            json!({ "credential_id": 1, "deploy_dir": "/srv/acme/ssl/" }),
        ));
        assert_eq!(step.input["config"]["deploy_dir"], "/srv/acme/ssl/");

        let step = normalized(deploy_step(
            "ssh",
            json!({ "credential_id": 1, "deploy_dir": "   " }),
        ));
        assert_eq!(step.input["config"]["deploy_dir"], "", "空白归一为空");
    }

    #[test]
    fn local_target_normalizes_deploy_dir_like_ssh() {
        // local 新增部署目录字段后与 SSH 同构：归一化为带尾 `/`。
        let step = normalized(deploy_step(
            "local",
            json!({ "deploy_dir": "/srv/acme/ssl", "key_path": "/data/key.pem" }),
        ));
        assert_eq!(
            step.input["config"]["deploy_dir"], "/srv/acme/ssl/",
            "local 目标的 deploy_dir 与 SSH 同口径归一化"
        );
    }
}
