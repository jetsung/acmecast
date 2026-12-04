//! 初始 schema：建立全部十一张表的最终形态。
//!
//! 本迁移由历史迁移链折叠而来，自正式发版起冻结，作为「空库 → 最终结构」
//! 的唯一基线；后续 schema 变更不再修改本文件，一律新增演进式迁移。
//! 历史折叠明细如下：
//!
//! | 原迁移 | 效果去向 |
//! | --- | --- |
//! | `m20250101 create_core_tables` | 八张核心表的骨架 |
//! | `m20250102/03 create_deployment` + details | `acmecast_deployment`（含 paths/reload_output） |
//! | `m20250104 schedule_renewal_and_trigger_log` | schedule 的 `renewal_domains` + `acmecast_trigger_log` |
//! | `m20250105 pg_timestamptz` | up 末尾的 PG 时区列统一转换 |
//! | `m20250106~14 各 add_*` | 各表补列（remark/description/renewal_threshold_days/output/唯一索引/key_algorithm/archived_at/四路径/capabilities） |
//! | `m20250115 migrate_credential_type_ids` | 丢弃（纯存量数据改写，空库无意义） |
//! | `m20250116 notification_channels` | pipeline 的 `notification_channels` |
//! | `m20250117 proxy_mode`（+backfill） | credential 的 `proxy_mode`（明文列由保存路径直接写入，无回填） |
//! | `m20251121 add_global_schedule` | `acmecast_global_schedule` |
//! | `m20261128 drop_deploy_legacy_aliases` | 丢弃（纯存量数据改写，空库无意义） |
//!
//! 三方言差异集中处理说明：
//!
//! | 关注点 | SQLite | MySQL | PostgreSQL |
//! | --- | --- | --- | --- |
//! | 自增主键 | `INTEGER PRIMARY KEY AUTOINCREMENT` | `BIGINT AUTO_INCREMENT` | `BIGSERIAL` |
//! | 布尔 | `INTEGER` 0/1 | `TINYINT(1)` | `BOOLEAN` |
//! | 时间 | `TEXT`（RFC 3339） | `DATETIME` | `TIMESTAMPTZ`（up 末尾统一转换） |
//! | JSON | `TEXT` | `JSON` | `JSON` |
//! | 默认值 | 由 SeaQuery 内联到 DDL | 同 | 同 |
//!
//! 上述差异均由 SeaQuery 按 backend 自动翻译，因此迁移代码只有一份。
//! 时间统一按 UTC 存储，读取端使用 `chrono::DateTime<Utc>` 解读。
use sea_orm::sea_query::{Alias, ColumnDef, Expr, ForeignKey, ForeignKeyAction, Index, Table};
use sea_orm_migration::prelude::*;

use crate::entity::{
    cert, credential, deployment, global_schedule, history, history_log, pipeline, pipeline_step,
    schedule, storage, trigger_log,
};

/// 初始建表迁移。
#[derive(Debug, DeriveMigrationName)]
pub struct Migration;

// SeaORM 的 `MigrationTrait` 签名在 impl 侧不接受显式生命周期参数
// （`&SchemaManager<'_>` 会触发 E0195 early/late-bound 不匹配），
// 因此此处只能按库的要求省略生命周期。
#[allow(elided_lifetimes_in_paths)]
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.create_table(create_pipeline_table()).await?;
        manager.create_table(create_pipeline_step_table()).await?;
        manager.create_table(create_history_table()).await?;
        manager.create_table(create_history_log_table()).await?;
        manager.create_table(create_storage_table()).await?;
        manager.create_table(create_credential_table()).await?;
        manager.create_table(create_cert_table()).await?;
        manager.create_table(create_schedule_table()).await?;
        manager.create_table(create_deployment_table()).await?;
        manager.create_table(create_trigger_log_table()).await?;
        manager.create_table(create_global_schedule_table()).await?;

        // 所有外键都在各自的 `CREATE TABLE` 语句里内联声明。
        // 不能在这里事后调 `create_foreign_key` 补一个 ALTER TABLE 外键：
        // **SQLite 不支持对已存在的表添加外键约束**，那条路径会直接 panic。
        create_indexes(manager).await?;
        normalize_pg_timestamps(manager).await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in [
            "acmecast_pipeline_step",
            "acmecast_history_log",
            "acmecast_history",
            "acmecast_storage",
            "acmecast_schedule",
            "acmecast_trigger_log",
            "acmecast_deployment",
            "acmecast_global_schedule",
            "acmecast_cert",
            "acmecast_credential",
            "acmecast_pipeline",
        ] {
            manager
                .drop_table(Table::drop().table(Alias::new(table)).to_owned())
                .await?;
        }
        Ok(())
    }
}

/// 字符串列的默认长度。MySQL 的 InnoDB 单列索引有长度上限，
/// 统一用 255 可避免出现索引超长的方言差异。
const TEXT_LEN: u32 = 255;

/// 明文列的默认能力集合：DNS 与部署均可用（与 [`crate::capability`] 同口径）。
const DEFAULT_CAPABILITIES: &str = r#"["dns","deploy"]"#;

/// 明文列的默认出网代理模式：直连（与 `acmecast_core::ProxyMode` 缺省一致）。
const DEFAULT_PROXY_MODE: &str = "direct";

/// `TEXT` / `JSON` 列的默认值必须写成表达式形式 `DEFAULT ('...')`。
///
/// MySQL 拒绝给 BLOB/TEXT/GEOMETRY/JSON 列设字面量默认值（ERROR 1101），
/// 只接受 8.0.13 起的表达式默认值；SeaQuery 对 `Expr::Custom` 这类非
/// `Value` 默认值会自动补括号，三方言（SQLite / MySQL / PostgreSQL）均接受。
fn text_default(value: &str) -> Expr {
    // 值都是本文件内的编译期常量，仍按 SQL 字面量规则转义单引号。
    Expr::cust(format!("'{}'", value.replace('\'', "''")))
}

fn create_pipeline_table() -> TableCreateStatement {
    Table::create()
        .table(pipeline::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(pipeline::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(pipeline::Column::Name)
                .string_len(TEXT_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(pipeline::Column::Enabled)
                .boolean()
                .not_null()
                .default(true),
        )
        .col(ColumnDef::new(pipeline::Column::Description).text())
        // 运行结束接收简讯的通知渠道凭据 ID 列表（JSON 数组文本），空数组不投递。
        .col(
            ColumnDef::new(pipeline::Column::NotificationChannels)
                .text()
                .not_null()
                .default(text_default("[]")),
        )
        .col(
            ColumnDef::new(pipeline::Column::CreatedAt)
                .date_time()
                .not_null(),
        )
        .col(
            ColumnDef::new(pipeline::Column::UpdatedAt)
                .date_time()
                .not_null(),
        )
        .to_owned()
}

fn create_pipeline_step_table() -> TableCreateStatement {
    Table::create()
        .table(pipeline_step::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(pipeline_step::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(pipeline_step::Column::PipelineId)
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(pipeline_step::Column::OrderIndex)
                .integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(pipeline_step::Column::TypeId)
                .string_len(TEXT_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(pipeline_step::Column::Input)
                .json()
                .not_null(),
        )
        .col(
            ColumnDef::new(pipeline_step::Column::Enabled)
                .boolean()
                .not_null()
                .default(true),
        )
        .foreign_key(
            ForeignKey::create()
                .name("fk_step_pipeline")
                .from(pipeline_step::Entity, pipeline_step::Column::PipelineId)
                .to(pipeline::Entity, pipeline::Column::Id)
                .on_delete(ForeignKeyAction::Cascade)
                .on_update(ForeignKeyAction::Cascade),
        )
        .to_owned()
}

fn create_history_table() -> TableCreateStatement {
    Table::create()
        .table(history::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(history::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(history::Column::PipelineId)
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(history::Column::TriggerSource)
                .string_len(32)
                .not_null(),
        )
        .col(
            ColumnDef::new(history::Column::Status)
                .string_len(32)
                .not_null(),
        )
        .col(
            ColumnDef::new(history::Column::StartedAt)
                .date_time()
                .not_null(),
        )
        .col(ColumnDef::new(history::Column::FinishedAt).date_time())
        .col(ColumnDef::new(history::Column::ErrorMessage).text())
        .foreign_key(
            ForeignKey::create()
                .name("fk_history_pipeline")
                .from(history::Entity, history::Column::PipelineId)
                .to(pipeline::Entity, pipeline::Column::Id)
                .on_delete(ForeignKeyAction::Cascade)
                .on_update(ForeignKeyAction::Cascade),
        )
        .to_owned()
}

fn create_history_log_table() -> TableCreateStatement {
    Table::create()
        .table(history_log::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(history_log::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(history_log::Column::HistoryId)
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(history_log::Column::StepIndex)
                .integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(history_log::Column::Level)
                .string_len(16)
                .not_null(),
        )
        .col(
            ColumnDef::new(history_log::Column::Message)
                .text()
                .not_null(),
        )
        // 结构化输出（如腾讯云部署的云端证书 ID）：可空 JSON，
        // MySQL/MariaDB 禁止 JSON 列带 DEFAULT，本列可空无需默认值。
        .col(ColumnDef::new(history_log::Column::Output).json().null())
        .col(
            ColumnDef::new(history_log::Column::CreatedAt)
                .date_time()
                .not_null(),
        )
        .foreign_key(
            ForeignKey::create()
                .name("fk_log_history")
                .from(history_log::Entity, history_log::Column::HistoryId)
                .to(history::Entity, history::Column::Id)
                .on_delete(ForeignKeyAction::Cascade)
                .on_update(ForeignKeyAction::Cascade),
        )
        .to_owned()
}

fn create_storage_table() -> TableCreateStatement {
    Table::create()
        .table(storage::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(storage::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(storage::Column::PipelineId)
                .big_integer()
                .not_null(),
        )
        // `store_key` 而非 `key`：`key` 是 MySQL 保留字。
        .col(
            ColumnDef::new(storage::Column::StoreKey)
                .string_len(TEXT_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(storage::Column::StoreValue)
                .text()
                .not_null(),
        )
        .col(
            ColumnDef::new(storage::Column::UpdatedAt)
                .date_time()
                .not_null(),
        )
        .foreign_key(
            ForeignKey::create()
                .name("fk_storage_pipeline")
                .from(storage::Entity, storage::Column::PipelineId)
                .to(pipeline::Entity, pipeline::Column::Id)
                .on_delete(ForeignKeyAction::Cascade)
                .on_update(ForeignKeyAction::Cascade),
        )
        .to_owned()
}

fn create_credential_table() -> TableCreateStatement {
    Table::create()
        .table(credential::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(credential::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(credential::Column::Name)
                .string_len(TEXT_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(credential::Column::TypeId)
                .string_len(TEXT_LEN)
                .not_null(),
        )
        // 唯一的密文载体：整包加密后的 JSON 文本，永不明文。
        .col(
            ColumnDef::new(credential::Column::EncryptedFields)
                .text()
                .not_null(),
        )
        // 人类可读的用途/归属说明，非敏感、可为空。
        .col(
            ColumnDef::new(credential::Column::Remark)
                .string_len(TEXT_LEN)
                .not_null()
                .default(""),
        )
        // 能力标记（`dns`/`deploy` 子集的 JSON 数组文本）：从加密字段提取的
        // 非敏感信息单独持久化，凭据下拉按能力过滤时无需解密。
        .col(
            ColumnDef::new(credential::Column::Capabilities)
                .text()
                .not_null()
                .default(text_default(DEFAULT_CAPABILITIES)),
        )
        // 出网代理模式明文列（`direct`/`inherit`/`custom`）：列表直读；
        // 代理 URL 本体仍在 `encrypted_fields` 加密保存。保存路径总是写入。
        .col(
            ColumnDef::new(credential::Column::ProxyMode)
                .text()
                .not_null()
                .default(text_default(DEFAULT_PROXY_MODE)),
        )
        .col(
            ColumnDef::new(credential::Column::CreatedAt)
                .date_time()
                .not_null(),
        )
        .col(
            ColumnDef::new(credential::Column::UpdatedAt)
                .date_time()
                .not_null(),
        )
        .to_owned()
}

fn create_cert_table() -> TableCreateStatement {
    Table::create()
        .table(cert::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(cert::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        // 域名集合列上有普通索引；MySQL 的 TEXT 列无法直接建索引，用
        // VARCHAR(768)（utf8mb4 索引长度上限内）。域名集合经规范化去重，
        // 768 字符足以覆盖常规的多 SAN 证书。
        .col(
            ColumnDef::new(cert::Column::Domains)
                .string_len(768)
                .not_null(),
        )
        // 旧布局两路径（保留作旧布局回退读取）与四文件布局路径（对齐
        // acme.sh：$CERT_PATH/$CA_CERT_PATH/$CERT_FULLCHAIN_PATH/$CERT_KEY_PATH）。
        .col(ColumnDef::new(cert::Column::CertPemPath).text().not_null())
        .col(ColumnDef::new(cert::Column::KeyPemPath).text().not_null())
        .col(ColumnDef::new(cert::Column::CertPath).text())
        .col(ColumnDef::new(cert::Column::CaPath).text())
        .col(ColumnDef::new(cert::Column::FullchainPath).text())
        .col(ColumnDef::new(cert::Column::KeyPath).text())
        .col(
            ColumnDef::new(cert::Column::Fingerprint)
                .string_len(TEXT_LEN)
                .not_null()
                .unique_key(),
        )
        .col(ColumnDef::new(cert::Column::Issuer).string_len(TEXT_LEN))
        .col(
            ColumnDef::new(cert::Column::NotBefore)
                .date_time()
                .not_null(),
        )
        .col(
            ColumnDef::new(cert::Column::NotAfter)
                .date_time()
                .not_null(),
        )
        .col(ColumnDef::new(cert::Column::KeyAlgorithm).text())
        // 归档时间：把活跃材料移入 `certs/archived/<指纹>/` 的持久化事实，
        // 空值表示未归档。显式带时区类型，避免 PG 侧的无时区歧义。
        .col(ColumnDef::new(cert::Column::ArchivedAt).timestamp_with_time_zone())
        .col(ColumnDef::new(cert::Column::AcmeAccountAccessId).big_integer())
        .col(ColumnDef::new(cert::Column::RevokedAt).date_time())
        .col(ColumnDef::new(cert::Column::Description).text())
        .col(
            ColumnDef::new(cert::Column::CreatedAt)
                .date_time()
                .not_null(),
        )
        .col(
            ColumnDef::new(cert::Column::UpdatedAt)
                .date_time()
                .not_null(),
        )
        // 外键必须内联在建表语句里：**SQLite 不支持对已存在的表 ALTER 添加外键**，
        // 事后调用 `create_foreign_key` 在 SQLite 上会直接 panic。
        //
        // 用 `SetNull` 而非 `Cascade`：删除凭据时不清掉证书，
        // 由应用层在删除前做引用检查（spec 5.7 要求拒绝删除并列出引用者）。
        .foreign_key(
            ForeignKey::create()
                .name("fk_cert_acme_account")
                .from(cert::Entity, cert::Column::AcmeAccountAccessId)
                .to(credential::Entity, credential::Column::Id)
                .on_delete(ForeignKeyAction::SetNull)
                .on_update(ForeignKeyAction::Cascade),
        )
        .to_owned()
}

fn create_schedule_table() -> TableCreateStatement {
    Table::create()
        .table(schedule::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(schedule::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(schedule::Column::PipelineId)
                .big_integer()
                .not_null()
                .unique_key(),
        )
        .col(ColumnDef::new(schedule::Column::Cron).string_len(128))
        .col(
            ColumnDef::new(schedule::Column::Enabled)
                .boolean()
                .not_null()
                .default(true),
        )
        // spec 9.6：默认跳过补跑，仅在显式配置时才追赶最近一次。
        .col(
            ColumnDef::new(schedule::Column::CatchUp)
                .boolean()
                .not_null()
                .default(false),
        )
        // 到期扫描的负责域名集合（JSON 数组文本）：空表示不参与扫描触发。
        .col(ColumnDef::new(schedule::Column::RenewalDomains).text())
        // 调度级续期阈值（1-90 可空）；空回退全局阈值。
        .col(ColumnDef::new(schedule::Column::RenewalThresholdDays).small_integer())
        .col(ColumnDef::new(schedule::Column::LastTriggeredAt).date_time())
        .col(ColumnDef::new(schedule::Column::NextTriggerAt).date_time())
        .col(
            ColumnDef::new(schedule::Column::UpdatedAt)
                .date_time()
                .not_null(),
        )
        .foreign_key(
            ForeignKey::create()
                .name("fk_schedule_pipeline")
                .from(schedule::Entity, schedule::Column::PipelineId)
                .to(pipeline::Entity, pipeline::Column::Id)
                .on_delete(ForeignKeyAction::Cascade)
                .on_update(ForeignKeyAction::Cascade),
        )
        .to_owned()
}

fn create_deployment_table() -> TableCreateStatement {
    Table::create()
        .table(deployment::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(deployment::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        // 复合索引（target_type + target_key + deployed_at）在 utf8mb4 下
        // 每字符 4 字节，两列各 512 会超过 MySQL 3072 字节的索引上限；
        // 实际内容最长是 "sha256:" + 44 字符的 base64url，256 绰绰有余。
        .col(
            ColumnDef::new(deployment::Column::TargetType)
                .string_len(256)
                .not_null(),
        )
        .col(
            ColumnDef::new(deployment::Column::TargetKey)
                .string_len(256)
                .not_null(),
        )
        .col(
            ColumnDef::new(deployment::Column::Fingerprint)
                .string_len(512)
                .not_null(),
        )
        .col(
            ColumnDef::new(deployment::Column::SkippedWrite)
                .boolean()
                .not_null()
                .default(false),
        )
        // 写入路径列表（JSON 数组）：插入端总是显式提供值，无需列默认。
        // PG 的解码严格要求 jsonb，SQLite/MySQL 的 JSON 列同样承载。
        .col(ColumnDef::new(deployment::Column::Paths).json().not_null())
        // 重载命令的执行输出；未执行（或执行失败）时为空。
        .col(ColumnDef::new(deployment::Column::ReloadOutput).text())
        .col(
            ColumnDef::new(deployment::Column::DeployedAt)
                .date_time()
                .not_null(),
        )
        .to_owned()
}

fn create_trigger_log_table() -> TableCreateStatement {
    Table::create()
        .table(trigger_log::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(trigger_log::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(trigger_log::Column::PipelineId)
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(trigger_log::Column::Source)
                .string_len(32)
                .not_null(),
        )
        .col(ColumnDef::new(trigger_log::Column::Detail).string_len(512))
        .col(
            ColumnDef::new(trigger_log::Column::TriggeredAt)
                .date_time()
                .not_null(),
        )
        .foreign_key(
            ForeignKey::create()
                .name("fk_trigger_log_pipeline")
                .from(trigger_log::Entity, trigger_log::Column::PipelineId)
                .to(pipeline::Entity, pipeline::Column::Id)
                .on_delete(ForeignKeyAction::Cascade)
                .on_update(ForeignKeyAction::Cascade),
        )
        .to_owned()
}

fn create_global_schedule_table() -> TableCreateStatement {
    Table::create()
        .table(global_schedule::Entity)
        .if_not_exists()
        .col(
            ColumnDef::new(global_schedule::Column::Id)
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(ColumnDef::new(global_schedule::Column::Cron).text())
        .col(
            ColumnDef::new(global_schedule::Column::Enabled)
                .boolean()
                .not_null()
                .default(false),
        )
        .col(
            ColumnDef::new(global_schedule::Column::CatchUp)
                .boolean()
                .not_null()
                .default(false),
        )
        .col(ColumnDef::new(global_schedule::Column::LastTriggeredAt).date_time())
        .col(ColumnDef::new(global_schedule::Column::NextTriggerAt).date_time())
        .col(
            ColumnDef::new(global_schedule::Column::NotificationChannels)
                .text()
                .not_null()
                .default(text_default("[]")),
        )
        .col(
            ColumnDef::new(global_schedule::Column::UpdatedAt)
                .date_time()
                .not_null(),
        )
        .to_owned()
}

async fn create_indexes(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    // 步骤表：按流水线 + 顺序检索是最常见路径。
    manager
        .create_index(
            Index::create()
                .name("idx_step_pipeline_order")
                .table(pipeline_step::Entity)
                .col(pipeline_step::Column::PipelineId)
                .col(pipeline_step::Column::OrderIndex)
                .to_owned(),
        )
        .await?;

    // 键值存储：同一流水线内键唯一，也是查询主键。
    manager
        .create_index(
            Index::create()
                .name("idx_storage_pipeline_key")
                .table(storage::Entity)
                .col(storage::Column::PipelineId)
                .col(storage::Column::StoreKey)
                .unique()
                .to_owned(),
        )
        .await?;

    // 历史：按流水线倒序分页。
    manager
        .create_index(
            Index::create()
                .name("idx_history_pipeline_started")
                .table(history::Entity)
                .col(history::Column::PipelineId)
                .col(history::Column::StartedAt)
                .to_owned(),
        )
        .await?;

    // 日志：按历史分页。
    manager
        .create_index(
            Index::create()
                .name("idx_log_history")
                .table(history_log::Entity)
                .col(history_log::Column::HistoryId)
                .col(history_log::Column::StepIndex)
                .to_owned(),
        )
        .await?;

    // 证书：按域名检索、按到期排序。
    manager
        .create_index(
            Index::create()
                .name("idx_cert_domains")
                .table(cert::Entity)
                .col(cert::Column::Domains)
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name("idx_cert_not_after")
                .table(cert::Entity)
                .col(cert::Column::NotAfter)
                .to_owned(),
        )
        .await?;

    // 流水线名称全局唯一。
    manager
        .create_index(
            Index::create()
                .name("idx_pipeline_name_unique")
                .table(pipeline::Entity)
                .col(pipeline::Column::Name)
                .unique()
                .to_owned(),
        )
        .await?;

    // 部署记录：幂等判断与历史查询都按「目标 + 时间」定位。
    manager
        .create_index(
            Index::create()
                .name("idx_deployment_target_time")
                .table(deployment::Entity)
                .col(deployment::Column::TargetType)
                .col(deployment::Column::TargetKey)
                .col(deployment::Column::DeployedAt)
                .to_owned(),
        )
        .await?;

    // 触发记录：按「流水线 + 时间」倒序查询，也是续期去重的依据。
    manager
        .create_index(
            Index::create()
                .name("idx_trigger_log_pipeline_time")
                .table(trigger_log::Entity)
                .col(trigger_log::Column::PipelineId)
                .col(trigger_log::Column::TriggeredAt)
                .to_owned(),
        )
        .await
}

/// 把 PostgreSQL 上所有「无时区」时间戳列统一转换为 `timestamptz`。
///
/// 实体里 `chrono::DateTime<Utc>` 在 PG 侧要求 `timestamptz`，而
/// sea-query 的 `date_time()` 在 PG 生成 `timestamp without time zone`
/// （`archived_at` 一列建表即带时区，不会被本转换命中）。对 MySQL /
/// SQLite 是空操作；转换不移动时间点，只是把「无时区约定为 UTC」
/// 升级为「显式带时区」，不丢信息。
async fn normalize_pg_timestamps(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    use sea_orm::DatabaseBackend;

    if manager.get_database_backend() != DatabaseBackend::Postgres {
        return Ok(());
    }

    let connection = manager.get_connection();
    let rows = connection
        .query_all_raw(sea_orm::Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT table_name, column_name FROM information_schema.columns \
             WHERE table_schema = current_schema() \
               AND data_type = 'timestamp without time zone'",
        ))
        .await?;

    for row in rows {
        let table: String = row.try_get("", "table_name")?;
        let column: String = row.try_get("", "column_name")?;
        // 列名来自 information_schema，不存在外部输入；仍用带引号的
        // 标识符拼接，避免任何大小写折叠或保留字意外。
        let alter = format!("ALTER TABLE \"{table}\" ALTER COLUMN \"{column}\" TYPE timestamptz");
        connection
            .execute_unprepared(&alter)
            .await
            .map_err(|error| DbErr::Custom(format!("转换 {table}.{column} 失败: {error}")))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::sea_query::{MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder};

    /// 把建表语句渲染成指定方言的 DDL 文本，用于断言方言差异。
    fn ddl_sqlite(stmt: &TableCreateStatement) -> String {
        stmt.to_string(SqliteQueryBuilder)
    }
    fn ddl_mysql(stmt: &TableCreateStatement) -> String {
        stmt.to_string(MysqlQueryBuilder)
    }
    fn ddl_postgres(stmt: &TableCreateStatement) -> String {
        stmt.to_string(PostgresQueryBuilder)
    }

    #[test]
    fn cert_table_carries_account_column() {
        // design 决策 6 的核心：证书行必须能直接找到签发账号，
        // 吊销时无需反查流水线。
        let rendered = ddl_sqlite(&create_cert_table());
        assert!(
            rendered.contains("acme_account_access_id"),
            "证书表缺少 acme_account_access_id: {rendered}"
        );
    }

    #[test]
    fn three_dialects_use_distinct_autoincrement_forms() {
        let stmt = create_pipeline_table();
        assert!(
            ddl_sqlite(&stmt).contains("AUTOINCREMENT"),
            "SQLite: {}",
            ddl_sqlite(&stmt)
        );
        assert!(
            ddl_mysql(&stmt).contains("AUTO_INCREMENT"),
            "MySQL: {}",
            ddl_mysql(&stmt)
        );
        // SeaORM 2.0 起 PostgreSQL 用 SQL 标准 identity，不再渲染 bigserial。
        assert!(
            ddl_postgres(&stmt)
                .to_uppercase()
                .contains("GENERATED BY DEFAULT AS IDENTITY"),
            "PostgreSQL: {}",
            ddl_postgres(&stmt)
        );
    }

    #[test]
    fn three_dialects_render_boolean_compatibly() {
        let stmt = create_pipeline_table();
        assert!(ddl_sqlite(&stmt).contains("\"enabled\""));
        assert!(ddl_mysql(&stmt).contains("`enabled`"), "MySQL 用反引号");
        assert!(ddl_postgres(&stmt).contains("\"enabled\""));

        // 布尔在三方言均为非空且都有默认值。
        for rendered in [ddl_sqlite(&stmt), ddl_mysql(&stmt), ddl_postgres(&stmt)] {
            assert!(
                rendered.to_uppercase().contains("DEFAULT"),
                "enabled 应有默认值: {rendered}"
            );
        }
    }

    #[test]
    fn catch_up_defaults_to_false() {
        let stmt = create_schedule_table();
        let sqlite = ddl_sqlite(&stmt).to_lowercase();
        let pg = ddl_postgres(&stmt).to_lowercase();
        let mysql = ddl_mysql(&stmt).to_lowercase();

        // spec 9.6：默认跳过补跑。
        assert!(!sqlite.contains("default 1"), "SQLite: {sqlite}");
        assert!(pg.contains("default false"), "PostgreSQL: {pg}");
        assert!(!mysql.contains("default 1"), "MySQL: {mysql}");
    }

    /// MySQL 拒绝 TEXT/JSON 列的字面量默认值（ERROR 1101），默认值必须带括号
    /// 写成表达式；这条断言锁住该形态，避免回归成 `DEFAULT '[]'`。
    #[test]
    fn text_column_defaults_are_expressions_on_every_dialect() {
        for stmt in [
            create_pipeline_table(),
            create_credential_table(),
            create_global_schedule_table(),
        ] {
            for rendered in [ddl_sqlite(&stmt), ddl_mysql(&stmt), ddl_postgres(&stmt)] {
                assert!(
                    !rendered.contains("DEFAULT '[]'")
                        && !rendered.contains("DEFAULT 'direct'")
                        && !rendered.contains("DEFAULT '[\"dns\",\"deploy\"]'"),
                    "TEXT 列默认值必须是表达式形式: {rendered}"
                );
            }
        }

        let mysql = ddl_mysql(&create_pipeline_table());
        assert!(mysql.contains("DEFAULT ('[]')"), "MySQL: {mysql}");
    }

    #[test]
    fn storage_uses_non_reserved_column_names() {
        let rendered = ddl_mysql(&create_storage_table());
        assert!(rendered.contains("store_key"), "MySQL: {rendered}");
        assert!(
            !rendered.contains("`key`"),
            "不得使用 MySQL 保留字 key 作列名: {rendered}"
        );
    }

    #[test]
    fn all_tables_are_prefixed() {
        for stmt in [
            create_pipeline_table(),
            create_cert_table(),
            create_schedule_table(),
            create_credential_table(),
            create_storage_table(),
            create_history_table(),
            create_history_log_table(),
            create_pipeline_step_table(),
            create_deployment_table(),
            create_trigger_log_table(),
            create_global_schedule_table(),
        ] {
            let rendered = ddl_sqlite(&stmt);
            assert!(rendered.contains("acmecast_"), "表名应有前缀: {rendered}");
        }
    }

    #[test]
    fn cert_fingerprint_is_unique() {
        let rendered = ddl_sqlite(&create_cert_table()).to_lowercase();
        assert!(rendered.contains("unique"), "指纹应唯一: {rendered}");
    }

    #[test]
    fn json_column_renders_on_every_dialect() {
        let stmt = create_pipeline_step_table();
        for rendered in [ddl_sqlite(&stmt), ddl_mysql(&stmt), ddl_postgres(&stmt)] {
            assert!(
                rendered.to_lowercase().contains("json")
                    || rendered.to_lowercase().contains("text"),
                "JSON 列应在三方言上都有对应类型: {rendered}"
            );
        }
    }

    /// 折叠自历史迁移链的最终形态列必须齐备：明文提取列、补全列、
    /// 结构化输出列各自落到对应的表上。
    #[test]
    fn folded_columns_are_present() {
        let credential = ddl_sqlite(&create_credential_table());
        for column in ["remark", "capabilities", "proxy_mode"] {
            assert!(
                credential.contains(column),
                "凭据表缺少 {column}: {credential}"
            );
        }

        let pipeline = ddl_sqlite(&create_pipeline_table());
        assert!(
            pipeline.contains("notification_channels"),
            "流水线表缺少 notification_channels: {pipeline}"
        );

        let schedule = ddl_sqlite(&create_schedule_table());
        for column in ["renewal_domains", "renewal_threshold_days"] {
            assert!(schedule.contains(column), "调度表缺少 {column}: {schedule}");
        }

        let global_schedule = ddl_sqlite(&create_global_schedule_table());
        assert!(
            global_schedule.contains("notification_channels"),
            "全局调度表缺少 notification_channels: {global_schedule}"
        );

        let cert = ddl_sqlite(&create_cert_table());
        for column in [
            "description",
            "key_algorithm",
            "archived_at",
            "cert_path",
            "ca_path",
            "fullchain_path",
            "key_path",
        ] {
            assert!(cert.contains(column), "证书表缺少 {column}: {cert}");
        }

        let history_log = ddl_sqlite(&create_history_log_table());
        assert!(
            history_log.contains("output"),
            "日志表缺少 output: {history_log}"
        );

        let deployment = ddl_sqlite(&create_deployment_table());
        for column in ["paths", "reload_output"] {
            assert!(
                deployment.contains(column),
                "部署表缺少 {column}: {deployment}"
            );
        }
    }
}
