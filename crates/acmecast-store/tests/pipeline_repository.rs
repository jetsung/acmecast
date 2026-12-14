//! 6.1 流水线定义与持久化。
//!
//! spec 场景「保存含多步骤的流水线」要求：持久化后重新读取，**步骤顺序与各步输入
//! 保持不变**。这里另外把启用状态与级联删除一并钉住——它们同样是「定义」的一部分。

use acmecast_store::entity::pipeline_step;
use acmecast_store::repository::{PipelineInput, PipelineRepository, PipelineStepInput};
use acmecast_store::{Error, migrate};
use sea_orm::{Database, DatabaseConnection, EntityTrait};

async fn setup() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("应能连上内存库");
    migrate(&db).await.expect("迁移应成功");
    db
}

/// 造一个步骤；输入里刻意带上域名，便于断言「各步输入保持不变」。
fn step(type_id: &str, domains: &[&str]) -> PipelineStepInput {
    PipelineStepInput {
        type_id: type_id.to_owned(),
        input: serde_json::json!({ "domains": domains }),
        enabled: true,
    }
}

/// 造一个 `cert.apply` 步骤：保存校验要求它必存且居首，走 `save()` 的
/// 用例都在步骤数组头部带上它。空域名 = 主域未知，让「主域未知」语义的
/// 归一化断言（静态文件名回落）不受影响。
fn apply_step() -> PipelineStepInput {
    step("cert.apply", &[])
}

fn pipeline(name: &str, steps: Vec<PipelineStepInput>) -> PipelineInput {
    PipelineInput {
        name: name.to_owned(),
        description: None,
        enabled: true,
        notification_channels: Vec::new(),
        steps,
    }
}

// ---- Scenario: 保存含多步骤的流水线 ----

#[tokio::test]
async fn a_multi_step_pipeline_round_trips_with_its_order_and_inputs() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let id = repo
        .save(
            None,
            pipeline(
                "签发并部署",
                vec![
                    step("cert.apply", &["example.com"]),
                    step("cert.deploy.local", &[]),
                ],
            ),
        )
        .await
        .expect("应能保存");

    let found = repo.find(id).await.expect("应能读取").expect("应存在");

    assert_eq!(found.name, "签发并部署");
    assert_eq!(found.steps.len(), 2, "两个步骤都应落库");
    // 顺序与各步输入，逐项对照输入。
    assert_eq!(found.steps[0].type_id, "cert.apply");
    assert_eq!(found.steps[0].order_index, 0);
    assert_eq!(
        found.steps[0].input,
        serde_json::json!({ "domains": ["example.com"] }),
        "输入应原样保留"
    );
    assert_eq!(found.steps[1].type_id, "cert.deploy.local");
    assert_eq!(found.steps[1].order_index, 1);
}

#[tokio::test]
async fn step_order_comes_from_position_in_the_input_array() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    // 输入里没有 order_index 这种字段——顺序完全由位置决定，
    // 因此不可能出现「数组里排第一、字段写着 5」的自相矛盾。
    let id = repo
        .save(
            None,
            pipeline(
                "三步",
                vec![apply_step(), step("a", &[]), step("b", &[]), step("c", &[])],
            ),
        )
        .await
        .unwrap();

    let found = repo.find(id).await.unwrap().unwrap();
    let order: Vec<i32> = found.steps.iter().map(|s| s.order_index).collect();
    let types: Vec<&str> = found.steps.iter().map(|s| s.type_id.as_str()).collect();

    assert_eq!(order, vec![0, 1, 2, 3]);
    assert_eq!(
        types,
        vec!["cert.apply", "a", "b", "c"],
        "读取顺序应与写入顺序一致"
    );
}

#[tokio::test]
async fn enable_flags_are_persisted_at_both_levels() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let mut input = pipeline(
        "半停用",
        vec![
            PipelineStepInput {
                enabled: true,
                ..apply_step()
            },
            PipelineStepInput {
                enabled: true,
                ..step("keep", &[])
            },
            PipelineStepInput {
                enabled: false,
                ..step("skip", &[])
            },
        ],
    );
    input.enabled = false;

    let id = repo.save(None, input).await.unwrap();
    let found = repo.find(id).await.unwrap().unwrap();

    assert!(!found.enabled, "流水线级开关应落库");
    assert!(found.steps[0].enabled, "单步开关应落库");
    assert!(!found.steps[2].enabled, "停用的步骤不应被当成启用的");
}

// ---- 更新语义 ----

#[tokio::test]
async fn updating_replaces_the_whole_step_set() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let id = repo
        .save(
            None,
            pipeline("原名", vec![apply_step(), step("a", &[]), step("b", &[])]),
        )
        .await
        .unwrap();

    // 改成三个步骤：旧的应被整体替换，而不是与新的混在一起。
    repo.save(
        Some(id),
        pipeline(
            "新名",
            vec![apply_step(), step("x", &[]), step("y", &[]), step("z", &[])],
        ),
    )
    .await
    .expect("应能更新");

    let found = repo.find(id).await.unwrap().unwrap();
    assert_eq!(found.name, "新名");
    assert_eq!(found.id, id, "更新不该产生新记录");
    let types: Vec<&str> = found.steps.iter().map(|s| s.type_id.as_str()).collect();
    assert_eq!(
        types,
        vec!["cert.apply", "x", "y", "z"],
        "步骤集合应被整体替换"
    );
}

#[tokio::test]
async fn updating_a_missing_pipeline_reports_not_found() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let err = repo
        .save(
            Some(4242),
            pipeline("不存在", vec![apply_step(), step("a", &[])]),
        )
        .await
        .expect_err("更新不存在的流水线应报错");

    assert!(
        matches!(&err, Error::NotFound { entity, .. } if entity == "流水线"),
        "{err:?}"
    );
    assert!(repo.list().await.unwrap().is_empty(), "不应留下半条记录");
}

// ---- 删除与级联 ----

#[tokio::test]
async fn deleting_a_pipeline_cascades_to_its_steps() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let doomed = repo
        .save(
            None,
            pipeline("待删", vec![apply_step(), step("a", &[]), step("b", &[])]),
        )
        .await
        .unwrap();
    let kept = repo
        .save(None, pipeline("保留", vec![apply_step(), step("c", &[])]))
        .await
        .unwrap();

    assert!(repo.delete(doomed).await.unwrap(), "删除应报告确实删掉了");

    // 目标流水线的步骤应随外键级联一并清掉。
    assert!(repo.find(doomed).await.unwrap().is_none());
    let orphans = pipeline_step::Entity::find()
        .all(&db)
        .await
        .expect("应能查询步骤表");
    assert_eq!(orphans.len(), 2, "只应剩下另一条流水线的步骤");
    assert_eq!(orphans[0].pipeline_id, kept, "留下的应是无关那条的步骤");

    // 重复删除报告「没删到」，而不是报错。
    assert!(!repo.delete(doomed).await.unwrap());
}

// ---- 输入校验 ----

#[tokio::test]
async fn a_pipeline_needs_a_name() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let err = repo
        .save(None, pipeline("   ", vec![step("a", &[])]))
        .await
        .expect_err("空白名称应被拒绝");
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
}

#[tokio::test]
async fn a_pipeline_needs_at_least_one_step() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let err = repo
        .save(None, pipeline("空的", vec![]))
        .await
        .expect_err("空步骤应被拒绝");
    assert!(
        err.to_string().contains("至少需要一个步骤"),
        "错误应说明原因: {err}"
    );
}

#[tokio::test]
async fn a_step_needs_a_task_type() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let err = repo
        .save(
            None,
            pipeline(
                "缺类型",
                vec![apply_step(), step("a", &[]), step("  ", &[])],
            ),
        )
        .await
        .expect_err("缺任务类型应被拒绝");
    assert!(
        err.to_string().contains("第 3 个步骤"),
        "错误应指出是第几步: {err}"
    );

    // 被拒绝的保存不该留下半条记录——整个定义在一个事务里。
    assert!(repo.list().await.unwrap().is_empty(), "失败应整体回滚");
}

#[tokio::test]
async fn blank_descriptions_become_none() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let mut input = pipeline("有描述", vec![apply_step(), step("a", &[])]);
    input.description = Some("   ".to_owned());
    let id = repo.save(None, input).await.unwrap();

    assert_eq!(
        repo.find(id).await.unwrap().unwrap().description,
        None,
        "空白描述不应在库里留下「有值但是空的」状态"
    );
}

// ---- 名称唯一 ----

#[tokio::test]
async fn duplicate_pipeline_name_is_rejected() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    repo.save(None, pipeline("唯一名", vec![apply_step(), step("a", &[])]))
        .await
        .unwrap();

    let err = repo
        .save(None, pipeline("唯一名", vec![apply_step(), step("a", &[])]))
        .await
        .expect_err("同名应被拒绝");
    assert!(matches!(err, Error::Conflict(_)), "{err:?}");
    assert!(err.to_string().contains("已存在"), "{err}");
}

#[tokio::test]
async fn pipeline_name_is_trimmed_for_uniqueness() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    repo.save(None, pipeline("去空白", vec![apply_step(), step("a", &[])]))
        .await
        .unwrap();

    let err = repo
        .save(
            None,
            pipeline("  去空白  ", vec![apply_step(), step("a", &[])]),
        )
        .await
        .expect_err("去空白后同名应被拒绝");
    assert!(matches!(err, Error::Conflict(_)), "{err:?}");
}

#[tokio::test]
async fn updating_to_an_existing_name_is_rejected() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let a = repo
        .save(None, pipeline("A", vec![apply_step(), step("a", &[])]))
        .await
        .unwrap();
    let b = repo
        .save(None, pipeline("B", vec![apply_step(), step("a", &[])]))
        .await
        .unwrap();

    let err = repo
        .save(Some(b), pipeline("A", vec![apply_step(), step("a", &[])]))
        .await
        .expect_err("更新为已占用名称应被拒绝");
    assert!(matches!(err, Error::Conflict(_)), "{err:?}");

    // 被拒绝的更新不该改动原记录。
    assert_eq!(repo.find(b).await.unwrap().unwrap().name, "B");
    assert_eq!(repo.find(a).await.unwrap().unwrap().name, "A");
}

#[tokio::test]
async fn updating_with_same_name_is_allowed() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let id = repo
        .save(None, pipeline("自更", vec![apply_step(), step("a", &[])]))
        .await
        .unwrap();

    // 自身更新保持同名应放行（排除自身判重）。
    repo.save(
        Some(id),
        pipeline("自更", vec![apply_step(), step("b", &[])]),
    )
    .await
    .expect("自身同名更新应成功");
}

// ---- 步骤次数约束 ----

#[tokio::test]
async fn cert_apply_is_limited_to_one() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let err = repo
        .save(
            None,
            pipeline(
                "双申请",
                vec![step("cert.apply", &[]), step("cert.apply", &[])],
            ),
        )
        .await
        .expect_err("cert.apply 超限应被拒绝");
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
    assert!(err.to_string().contains("cert.apply"), "{err}");
}

#[tokio::test]
async fn cert_deploy_can_appear_multiple_times() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let id = repo
        .save(
            None,
            pipeline(
                "多部署",
                vec![
                    apply_step(),
                    step("cert.deploy", &[]),
                    step("cert.deploy", &[]),
                ],
            ),
        )
        .await
        .expect("cert.deploy 多次应放行");

    let found = repo.find(id).await.unwrap().unwrap();
    assert_eq!(found.steps.len(), 3);
}

#[tokio::test]
async fn pipeline_with_one_apply_and_two_deploys_is_allowed() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let id = repo
        .save(
            None,
            pipeline(
                "合规组合",
                vec![
                    step("cert.apply", &[]),
                    step("cert.deploy", &[]),
                    step("cert.deploy", &[]),
                ],
            ),
        )
        .await
        .expect("合规组合应成功");

    assert_eq!(repo.find(id).await.unwrap().unwrap().steps.len(), 3);
}

// ---- cert.apply 必存且居首 ----

#[tokio::test]
async fn a_pipeline_without_cert_apply_is_rejected() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let err = repo
        .save(None, pipeline("纯部署", vec![step("cert.deploy", &[])]))
        .await
        .expect_err("不含 cert.apply 应被拒绝");
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
    assert!(
        err.to_string()
            .contains("流水线必须以 cert.apply 作为第一个步骤"),
        "错误信息应指明必存且居首: {err}"
    );
    assert!(repo.list().await.unwrap().is_empty(), "失败应整体回滚");
}

#[tokio::test]
async fn an_apply_not_in_the_first_position_is_rejected() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let err = repo
        .save(
            None,
            pipeline("居后申请", vec![step("cert.deploy", &[]), apply_step()]),
        )
        .await
        .expect_err("cert.apply 不在首位应被拒绝");
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
    assert!(
        err.to_string()
            .contains("流水线必须以 cert.apply 作为第一个步骤"),
        "错误信息应指明必存且居首: {err}"
    );
    assert!(repo.list().await.unwrap().is_empty(), "失败应整体回滚");
}

#[tokio::test]
async fn an_apply_in_the_first_position_is_accepted() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let id = repo
        .save(
            None,
            pipeline("合规首步", vec![apply_step(), step("cert.deploy", &[])]),
        )
        .await
        .expect("cert.apply 居首应放行");

    let found = repo.find(id).await.unwrap().unwrap();
    assert_eq!(found.steps[0].type_id, "cert.apply");
    assert_eq!(found.steps[0].order_index, 0);
}

#[tokio::test]
async fn a_disabled_first_apply_step_is_rejected() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    // cert.apply 居首但启用关闭：首位步骤被关掉，流水线名存实亡，应拒绝。
    let err = repo
        .save(
            None,
            pipeline(
                "首位申请被停用",
                vec![
                    PipelineStepInput {
                        type_id: "cert.apply".to_owned(),
                        input: serde_json::json!({ "domains": [] }),
                        enabled: false,
                    },
                    step("cert.deploy", &[]),
                ],
            ),
        )
        .await
        .expect_err("cert.apply 启用关闭应被拒绝");
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
    assert!(
        err.to_string().contains("必须保持启用"),
        "错误信息应指明必须保持启用: {err}"
    );
    assert!(repo.list().await.unwrap().is_empty(), "失败应整体回滚");
}

// ---- 通知渠道 ----

#[tokio::test]
async fn notification_channels_round_trip_and_replace_on_update() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let mut input = pipeline("带通知", vec![apply_step(), step("a", &[])]);
    input.notification_channels = vec![1, 3];
    let id = repo.save(None, input).await.unwrap();

    let found = repo.find(id).await.unwrap().unwrap();
    assert_eq!(found.notification_channels, vec![1, 3], "ID 列表应原样往返");

    // 列表概要同样带该字段，列表页无需再查详情。
    let summaries = repo.list().await.unwrap();
    assert_eq!(summaries[0].notification_channels, vec![1, 3]);

    // 更新语义与步骤集合一致：以本次输入为准整体替换。
    let mut updated = pipeline("带通知", vec![apply_step(), step("a", &[])]);
    updated.notification_channels = vec![7];
    repo.save(Some(id), updated).await.unwrap();
    let after = repo.find(id).await.unwrap().unwrap();
    assert_eq!(after.notification_channels, vec![7]);
}

// ---- 列表 ----

#[tokio::test]
async fn list_reports_step_counts() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    repo.save(None, pipeline("甲", vec![apply_step(), step("a", &[])]))
        .await
        .unwrap();
    repo.save(
        None,
        pipeline(
            "乙",
            vec![apply_step(), step("a", &[]), step("b", &[]), step("c", &[])],
        ),
    )
    .await
    .unwrap();

    let summaries = repo.list().await.unwrap();
    assert_eq!(summaries.len(), 2);
    let names: Vec<&str> = summaries.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["乙", "甲"], "列表按主键降序");
    assert_eq!(summaries[0].step_count, 4);
    assert_eq!(summaries[1].step_count, 2);
}

#[tokio::test]
async fn list_reports_apply_domains_and_empty_for_the_rest() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    repo.save(
        None,
        pipeline("带域名", vec![step("cert.apply", &["*.example.com"])]),
    )
    .await
    .unwrap();
    // 「无申请」流水线不再可保存（cert.apply 必存）；空域名集合的
    // cert.apply 覆盖同一读取路径：无有效域名时概要域名为空。
    repo.save(None, pipeline("空域名", vec![step("cert.apply", &[])]))
        .await
        .unwrap();

    let summaries = repo.list().await.unwrap();
    // 列表按主键降序：后保存的「空域名」在前。
    assert_eq!(
        summaries[0].domains,
        Vec::<String>::new(),
        "cert.apply 无有效域名时概要域名为空"
    );
    // 保存归一化已把通配裸域补入库：列表概要如实返回补全后的集合。
    assert_eq!(
        summaries[1].domains,
        vec!["*.example.com".to_owned(), "example.com".to_owned()],
        "cert.apply 的域名应进列表概要"
    );
}

#[tokio::test]
async fn list_reports_apply_domains_wrapped_in_config_too() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    // 前端编辑器把 cert.apply 输入包在 config 里；列表概要与运行历史
    // 响应的域名解析必须同时覆盖这一形态。
    repo.save(
        None,
        pipeline(
            "config 包裹",
            vec![PipelineStepInput {
                type_id: "cert.apply".to_owned(),
                input: serde_json::json!({ "config": { "domains": ["a.example.com"] } }),
                enabled: true,
            }],
        ),
    )
    .await
    .unwrap();

    let summaries = repo.list().await.unwrap();
    assert_eq!(
        summaries[0].domains,
        vec!["a.example.com".to_owned()],
        "config 包裹的 cert.apply 域名也应进列表概要"
    );
}

// ---- 部署目录路径归一化 ----

fn deploy_step(target: &str, config: serde_json::Value) -> PipelineStepInput {
    PipelineStepInput {
        type_id: "cert.deploy".to_owned(),
        input: serde_json::json!({ "target": target, "config": config }),
        enabled: true,
    }
}

#[tokio::test]
async fn deploy_directory_paths_are_filled_before_persisting() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let id = repo
        .save(
            None,
            pipeline(
                "目录部署",
                vec![
                    // 空域名的 cert.apply：仅满足「必存且居首」，主域保持未知，
                    // 让下方「主域未知时静态名回落/目录写法原样」的断言不变。
                    apply_step(),
                    deploy_step(
                        "local",
                        serde_json::json!({
                            "fullchain_path": "/data/certs/ssl/",
                            "ca_path": "/data/certs/ssl/",
                            "key_path": "/data/certs/ssl/"
                        }),
                    ),
                    deploy_step(
                        "s3",
                        serde_json::json!({
                            "credential_id": 1,
                            "prefix": "acme",
                            "key_filename": "my-keys/"
                        }),
                    ),
                    deploy_step(
                        "webdav",
                        serde_json::json!({
                            "credential_id": 1,
                            "cert_path": "certs/"
                        }),
                    ),
                ],
            ),
        )
        .await
        .expect("应能保存");

    let found = repo.find(id).await.unwrap().unwrap();
    // 主域未知：local 目录写法回落 `{domain}` 占位模板入库（部署执行期按
    // 部署证书主域展开）。
    assert_eq!(
        found.steps[1].input["config"],
        serde_json::json!({
            "fullchain_path": "/data/certs/ssl/{domain}.fullchain.cer",
            "ca_path": "/data/certs/ssl/{domain}.ca.cer",
            "key_path": "/data/certs/ssl/{domain}.key"
        }),
        "本地目录应补全后入库"
    );
    assert_eq!(
        found.steps[2].input["config"]["prefix"], "acme/",
        "prefix 应归一化"
    );
    // 主域未知时 s3/webdav 的目录写法与留空输入均落 `{domain}` 占位模板
    // 入库（部署执行期按部署证书主域展开），与 local/ssh 同轨。
    assert_eq!(
        found.steps[2].input["config"]["key_filename"], "my-keys/{domain}.key",
        "主域未知时 s3 目录写法落占位模板"
    );
    // 存量 `cert_path` 别名在保存时并入 `fullchain_path`（新字段优先）。
    assert_eq!(
        found.steps[3].input["config"]["fullchain_path"], "certs/{domain}.fullchain.cer",
        "主域未知时 webdav 目录写法落占位模板"
    );
    assert!(
        found.steps[3].input["config"].get("cert_path").is_none(),
        "旧别名键不应残留入库"
    );
}

#[tokio::test]
async fn non_directory_and_other_step_inputs_survive_untouched() {
    let db = setup().await;
    let repo = PipelineRepository::new(&db);

    let id = repo
        .save(
            None,
            pipeline(
                "混合",
                vec![
                    step("cert.apply", &["example.com"]),
                    deploy_step(
                        "local",
                        serde_json::json!({
                            "fullchain_path": "/data/certs/fullchain.pem",
                            "ca_path": "  ",
                            "key_path": "/data/certs/key.pem"
                        }),
                    ),
                ],
            ),
        )
        .await
        .expect("应能保存");

    let found = repo.find(id).await.unwrap().unwrap();
    assert_eq!(
        found.steps[0].input,
        serde_json::json!({ "domains": ["example.com"] }),
        "非 cert.deploy 步骤不应被改写"
    );
    // 非目录路径原样；纯空白的 ca_path 按留空补全落裸域默认名，并对齐到
    // fullchain 同目录（三路径与 ssh 同轨）。
    assert_eq!(
        found.steps[1].input["config"],
        serde_json::json!({
            "fullchain_path": "/data/certs/fullchain.pem",
            "ca_path": "/data/certs/example.com.ca.cer",
            "key_path": "/data/certs/key.pem"
        }),
        "非目录与空白值按新语义处理"
    );
}
