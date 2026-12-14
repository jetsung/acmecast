//! 内置的部署目标。

use crate::target::CertMaterials;

pub mod local;
pub mod s3;
pub mod ssh;
pub mod tencent;
pub mod webdav;

pub use local::{LocalInput, LocalTarget};
pub use s3::{S3Input, S3Target};
pub use ssh::{
    BastionConfig, ResolvedSshConfig, RusshConnector, SshAuth, SshAuthSource, SshConnector,
    SshInput, SshTarget, SshTransport, probe_host,
};
pub use tencent::{
    TencentSslInput, TencentSslTarget, format_cert_label, resolve_tencent_credentials,
};
pub use webdav::{WebdavInput, WebdavTarget};

/// 把「以 `/` 结尾视为目录」的字段补全为完整文件路径。
///
/// 空白、缺省与非斜杠后缀保持原样。补全只做字符串拼接、不探测文件系统：
/// 本地与远端（SSH/S3/WebDAV）必须用同一判据，否则保存时的入库结果会和
/// 执行期兜底产生分歧。
pub(crate) fn fill_directory_field(
    config: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    default_name: &str,
) {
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

/// SSH 远端路径的留空补全：字段缺失、null、空串或纯空白时写入默认文件名。
/// 与 [`fill_directory_field`] 的目录判据（`/` 结尾才补全）互补：这里只
/// 兜底「整个留空」的字段。显式 null 与缺失同样视为留空（前端对未填字段
/// 会提交 null）。非字符串的非空值原样保留。
///
/// 默认文件名按去通配裸域名生成（`*.example.com` → `example.com.key`，
/// 与 `{domain}` 占位符语义一致）；带 `{domain}` 占位符的显式模板由执行链
/// 在紧随其后的 [`replace_domain_in_path`] 中按当次证书主域展开。保存层
/// `acmecast-store` 的 `fill_blank_remote_path` 与本函数同口径（两 crate
/// 无依赖，各持一份）。
pub(crate) fn fill_blank_field(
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

/// 归一化对象键/基路径前缀：去空白与首尾 `/`，非空时补一个 `/`。
pub(crate) fn normalize_joined_prefix(
    config: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
) {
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

/// 从证书材料解析主域的**去通配裸域名**（`*.example.com` → `example.com`）。
///
/// 部署侧目录写法与留空补全的统一取值：四文件目标（`local/ssh/s3/webdav`）
/// 的默认文件名都按裸域派生（`example.com.fullchain.cer`），与 `{domain}`
/// 用户模板占位符同语义。证书库 `certs/ssl/` 落盘仍用 `_wildcard.` 前缀
/// （`acmecast-store::filestore::domain_file_prefix`），两侧命名有意脱钩。
pub(crate) fn bare_primary_domain(materials: &CertMaterials) -> Option<String> {
    let leaf = acmecast_cert::parse_pem_leaf(&materials.chain_pem).ok()?;
    let domain = leaf.primary_domain()?;
    let bare = domain.strip_prefix("*.").unwrap_or(domain);
    (!bare.is_empty()).then(|| bare.to_owned())
}

/// 对路径字符串中的 `{domain}` 占位符做替换；裸域名未知时原样保留
/// （占位符是用户显式模板意图，解析不出主域时不臆造域名）。
pub(crate) fn replace_domain_in_path(path: &mut String, bare_domain: Option<&str>) {
    let Some(domain) = bare_domain else {
        return;
    };
    if path.contains("{domain}") {
        *path = path.replace("{domain}", domain);
    }
}

/// 目录补全的三件默认文件名（fullchain / ca / key 顺序）。
///
/// 主域裸域名已知时为 `<bare>.fullchain.cer` 等（`*.example.com` →
/// `example.com.fullchain.cer`，与 `{domain}` 占位符同语义）；未知时回落
/// 静态名 `fullchain.cer` / `ca.cer` / `key`。证书库 `certs/ssl/` 落盘的
/// `_wildcard.` 前缀命名与部署侧无关（有意脱钩）。
pub(crate) fn default_file_names(bare: Option<&str>) -> [String; 3] {
    match bare {
        Some(bare) => [
            format!("{bare}.fullchain.cer"),
            format!("{bare}.ca.cer"),
            format!("{bare}.key"),
        ],
        None => [
            "fullchain.cer".to_owned(),
            "ca.cer".to_owned(),
            "key".to_owned(),
        ],
    }
}

/// 拼接基路径与文件路径，保证衔接处只有且仅有一个 `/`。
///
/// 基路径的尾部 `/` 与文件路径的头部 `/` 都先剥掉再用单个 `/` 衔接，
/// 路径内部的连续 `/` 一并折叠——协议部分（`s3://`、`https://`）在上游
/// 单独组装，不经过这里。
pub(crate) fn join_path(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let path = path.trim_start_matches('/');
    let joined = if base.is_empty() {
        path.to_owned()
    } else if path.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{path}")
    };
    let mut collapsed = String::with_capacity(joined.len());
    let mut prev_slash = false;
    for ch in joined.chars() {
        if ch == '/' {
            if prev_slash {
                continue;
            }
            prev_slash = true;
        } else {
            prev_slash = false;
        }
        collapsed.push(ch);
    }
    collapsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_collapses_the_junction_to_a_single_slash() {
        assert_eq!(join_path("acme/", "/tmp/t3/x.cer"), "acme/tmp/t3/x.cer");
        assert_eq!(join_path("dav/acmecast", "/x.key"), "dav/acmecast/x.key");
        assert_eq!(join_path("", "/a/b"), "a/b");
        assert_eq!(join_path("a//b", "//c//d"), "a/b/c/d");
        assert_eq!(join_path("a/", "b"), "a/b");
    }
}

#[cfg(test)]
mod placeholder_tests {
    use super::replace_domain_in_path;

    #[test]
    fn replaces_every_occurrence_with_bare_domain() {
        let mut path = String::from("/srv/ssl/{domain}/{domain}/site.key");
        replace_domain_in_path(&mut path, Some("example.com"));
        assert_eq!(path, "/srv/ssl/example.com/example.com/site.key");
    }

    #[test]
    fn unknown_domain_leaves_placeholder_as_is() {
        let mut path = String::from("/srv/ssl/{domain}/site.key");
        replace_domain_in_path(&mut path, None);
        assert_eq!(path, "/srv/ssl/{domain}/site.key");
    }

    #[test]
    fn paths_without_placeholder_are_untouched() {
        let mut path = String::from("/srv/ssl/site.key");
        replace_domain_in_path(&mut path, Some("example.com"));
        assert_eq!(path, "/srv/ssl/site.key");
    }
}
