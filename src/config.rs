use std::{
    collections::{HashMap, HashSet},
    env,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::mounts::normalize_virtual_path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ServiceConfig {
    #[serde(default = "default_bucket")]
    pub(crate) bucket: String,
    #[serde(default = "default_mounts")]
    pub(crate) mounts: Vec<MountConfig>,
    #[serde(default)]
    pub(crate) users: Vec<UserConfig>,
    #[serde(default)]
    pub(crate) rules: Vec<AuthRule>,
    #[serde(default)]
    pub(crate) cache: CacheConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct MountConfig {
    #[serde(rename = "type")]
    pub(crate) mount_type: String,
    pub(crate) path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) root_path: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub(crate) options: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserConfig {
    pub(crate) access_key_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) secret_access_key: Option<String>,
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
}

impl UserConfig {
    pub(crate) fn resolved_secret(&self) -> Result<Option<String>> {
        let Some(secret) = &self.secret_access_key else {
            return Ok(None);
        };
        crate::mounts::options::resolve_secret_value(secret, "secret_access_key", |name| {
            env::var(name).ok()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct AuthRule {
    pub(crate) user: String,
    pub(crate) paths: Vec<String>,
    pub(crate) actions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CacheConfig {
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
    #[serde(default = "default_cache_ttl_seconds")]
    pub(crate) ttl_seconds: u64,
    #[serde(default = "default_cache_max_bytes")]
    pub(crate) max_bytes: u64,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            bucket: default_bucket(),
            mounts: default_mounts(),
            users: Vec::new(),
            rules: Vec::new(),
            cache: CacheConfig::default(),
        }
    }
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ttl_seconds: default_cache_ttl_seconds(),
            max_bytes: default_cache_max_bytes(),
        }
    }
}

pub(crate) fn default_mounts() -> Vec<MountConfig> {
    vec![MountConfig {
        path: "/api/config.yaml".to_string(),
        mount_type: "system_config".to_string(),
        root_path: None,
        options: Value::Null,
    }]
}

fn default_true() -> bool {
    true
}

fn default_cache_max_bytes() -> u64 {
    50 * 1024 * 1024 * 1024
}

fn default_cache_ttl_seconds() -> u64 {
    600
}

fn default_bucket() -> String {
    "abucket".to_string()
}

pub(crate) fn config_path() -> Result<PathBuf> {
    if let Ok(path) = env::var("ABUCKET_CONFIG") {
        return Ok(PathBuf::from(path));
    }
    let home = env::var("HOME").context("HOME is required when ABUCKET_CONFIG is not set")?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("abucket")
        .join("config.yaml"))
}

pub(crate) fn mount_root_path(mount: &MountConfig) -> &str {
    mount.root_path.as_deref().unwrap_or("")
}

pub(crate) fn load_or_init_config(config_path: &Path) -> Result<ServiceConfig> {
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if config_path.exists() {
        let raw = std::fs::read(config_path)
            .with_context(|| format!("failed to read config {}", config_path.display()))?;
        let config = normalize_config(parse_config_yaml(&raw)?)?;
        return Ok(config);
    }
    let config = normalize_config(ServiceConfig::default())?;
    save_config_to_file(config_path, &config)?;
    Ok(config)
}

pub(crate) fn save_config_to_file(config_path: &Path, config: &ServiceConfig) -> Result<()> {
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let raw = serde_yaml::to_string(config)?;
    let tmp = config_path.with_extension("yaml.tmp");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&tmp)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(raw.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, config_path)
        .with_context(|| format!("failed to replace config {}", config_path.display()))?;
    Ok(())
}

pub(crate) fn parse_config_yaml(bytes: &[u8]) -> Result<ServiceConfig> {
    Ok(serde_yaml::from_slice(bytes)?)
}

/*
 * The configuration is intentionally a single YAML document. Keep the
 * persistence boundary here so runtime updates and token refreshes use the
 * same atomic write path.
 */

pub(crate) fn normalize_config(mut config: ServiceConfig) -> Result<ServiceConfig> {
    for mount in &mut config.mounts {
        if mount.mount_type == "system_config" {
            mount.root_path = None;
        }
    }
    validate_config(&config)?;
    Ok(config)
}

pub(crate) fn commented_yaml(
    config: &ServiceConfig,
    public_base_url: &str,
    config_path: &str,
) -> Result<String> {
    let mut public = config.clone();
    for user in &mut public.users {
        if user
            .secret_access_key
            .as_deref()
            .is_some_and(|value| !is_env_reference(value))
        {
            user.secret_access_key = None;
        }
    }
    for mount in &mut public.mounts {
        if let Some(options) = mount.options.as_object_mut() {
            for field in mount_secret_fields(&mount.mount_type) {
                if options
                    .get(*field)
                    .is_some_and(|value| !value.as_str().is_some_and(is_env_reference))
                {
                    options.remove(*field);
                }
            }
        }
    }
    let yaml = serde_yaml::to_string(&public)?;
    Ok(format!(
        "{}{}",
        config_yaml_comments(public_base_url, config_path),
        yaml
    ))
}

pub(crate) fn retain_hidden_secrets(config: &mut ServiceConfig, current: &ServiceConfig) {
    for user in &mut config.users {
        if user.secret_access_key.is_none() {
            user.secret_access_key = current
                .users
                .iter()
                .find(|previous| previous.access_key_id == user.access_key_id)
                .and_then(|previous| previous.secret_access_key.clone());
        }
    }

    for mount in &mut config.mounts {
        let Some(previous) = current.mounts.iter().find(|previous| {
            previous.path == mount.path
                && previous.mount_type == mount.mount_type
                && previous.root_path == mount.root_path
        }) else {
            continue;
        };
        for field in mount_secret_fields(&mount.mount_type) {
            if mount.options.get(*field).is_none() {
                if let Some(value) = previous.options.get(*field) {
                    // An absent options map is valid input for mounts with optional options.
                    if mount.options.is_null() {
                        mount.options = Value::Object(Default::default());
                    }
                    if let Some(options) = mount.options.as_object_mut() {
                        options.insert((*field).to_string(), value.clone());
                    }
                }
            }
        }
    }
}

fn is_env_reference(value: &str) -> bool {
    value
        .strip_prefix("${")
        .and_then(|name| name.strip_suffix('}'))
        .is_some_and(|name| {
            !name.is_empty()
                && name.chars().enumerate().all(|(index, ch)| {
                    ch == '_' || ch.is_ascii_alphabetic() || (index > 0 && ch.is_ascii_digit())
                })
        })
}

fn mount_secret_fields(mount_type: &str) -> &'static [&'static str] {
    match mount_type {
        "s3" => &["secret_key", "session_token"],
        "github_releases" => &["token"],
        "quark_open" => &["access_token", "refresh_token", "sign_key"],
        _ => &[],
    }
}

fn config_yaml_comments(public_base_url: &str, config_path: &str) -> String {
    format!(
        r#"# abucket config
# This is the live service config. Comments are ignored on PUT.
#
# bucket: path-style S3 bucket name used by clients. Default: abucket.
# mounts: ordered mount table. Later mounts have higher priority.
# mounts[].path: service path, must start with /. Example: /quark or /pub
# mounts[].type: quark_open, system_config, url_tree, github_releases, or s3.
# mounts[].root_path: only for mounts backed by a remote tree.
#   Mount field details are documented where they are parsed: src/mounts/*.rs.
#   system_config does not use root_path; path is the config file path.
# Disable a mount by commenting it out of this YAML.
# mounts[].options:
#   Mount-specific fields live here. Read src/mounts/*.rs for exact meaning.
#   S3 access_key, secret_key, session_token and github_releases token may use
#   ${{VARIABLE_NAME}} instead of a literal; the variable must be set.
#   hide_from_parent: optional boolean. Hides this mount only from its parent directory listing.
#     Direct requests to path still resolve normally and still use rules.
#     This is discoverability control, not a security boundary.
#   use {{}} or null when unused.
# system_config note:
#   path is one mounted file path, not a directory. Example: {config_path}
#   if you move this path, rules must target the new path; the old path will 404.
#
# users[].access_key_id: identifier used by Web, S3 and rules.
# users[].secret_access_key: secret value or ${{VARIABLE_NAME}} reference.
#   GET omits literal secrets. PUT keeps omitted secrets for existing users and mounts.
# rules: default-deny allow-list.
# rules[].user: anonymous or an access_key_id from users.
# rules[].paths: service paths such as /public, /public/*, or /*.
# rules[].actions: ListBucket, HeadObject, GetObject, PutObject, DeleteObject, or *.
#   /public/* matches descendants at any depth, but not /public itself.
#   To manage live config, explicitly grant GetObject or PutObject on {config_path}.
# rules only grant access; writable paths still need a writable mount.
#
# cache.enabled: enable local tree cache for ListBucket responses and object GET/HEAD reads.
#   GitHub release mounts also cache mount metadata behind the same TTL.
# cache.ttl_seconds: cached freshness window. Default: 600.
# cache.max_bytes: max local cache size in bytes; it is not backend capacity.
#
# `abucket` is an S3-style file API with one mounted system config file.
#
# Examples:
#   curl -u '<id>:<secret>' '{public_base_url}{config_path}'
#   curl -X PUT -u '<id>:<secret>' --data @config.yaml '{public_base_url}{config_path}'
#   curl -I -u '<id>:<secret>' '{public_base_url}/public/example.txt'
#   curl -u '<id>:<secret>' '{public_base_url}/?list-type=2&delimiter=/&prefix=public/'
#   curl -X PUT -u '<id>:<secret>' -T ./example.txt '{public_base_url}/public/example.txt'
#   curl -H 'Accept: text/html' '{public_base_url}/public/'
#   curl -H 'Accept: application/xml' '{public_base_url}/public/'

"#
    )
}

pub(crate) fn validate_config(config: &ServiceConfig) -> Result<()> {
    validate_bucket(&config.bucket)?;
    if config.mounts.is_empty() {
        bail!("config.mounts must contain at least one mount");
    }
    if config.cache.ttl_seconds == 0 {
        bail!("cache.ttl_seconds must be greater than 0");
    }
    let mut paths = HashMap::new();
    let mut has_system_config = false;
    for mount in &config.mounts {
        validate_abs_path(&mount.path, "path")?;
        if !matches!(
            mount.mount_type.as_str(),
            "quark_open" | "system_config" | "url_tree" | "github_releases" | "s3"
        ) {
            bail!("unsupported mount type '{}'", mount.mount_type);
        }
        match mount.mount_type.as_str() {
            "quark_open" => {
                let Some(root_path) = mount.root_path.as_deref() else {
                    bail!("{} mounts need root_path", mount.mount_type);
                };
                validate_abs_path(root_path, "root_path")?;
                for key in [
                    "access_token",
                    "refresh_token",
                    "app_id",
                    "sign_key",
                    "refresh_url",
                    "root_fid",
                ] {
                    if let Some(value) = mount.options.get(key)
                        && !value.is_string()
                    {
                        bail!("options.{key} must be a string");
                    }
                }
                if mount
                    .options
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .is_none()
                {
                    bail!("quark_open mounts need options.refresh_token");
                }
                if let Some(refresh_url) = mount.options.get("refresh_url").and_then(Value::as_str)
                {
                    validate_http_url(refresh_url, "options.refresh_url")?;
                }
                if let Some(value) = mount.options.get("hide_from_parent")
                    && !value.is_boolean()
                    && !value.is_string()
                {
                    bail!("options.hide_from_parent must be a boolean");
                }
            }
            "url_tree" => {
                let Some(root_path) = mount.root_path.as_deref() else {
                    bail!("url_tree mounts need root_path");
                };
                validate_http_url(root_path, "root_path")?;
                if let Some(proxy) = mount.options.get("proxy").and_then(|value| value.as_str()) {
                    validate_http_url(proxy, "options.proxy")?;
                }
            }
            "github_releases" => {
                if mount
                    .root_path
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
                    && mount
                        .options
                        .get("repo")
                        .and_then(|value| value.as_str())
                        .is_none()
                {
                    bail!("github_releases needs root_path or options.repo in owner/repo form");
                }
                for key in ["repo", "proxy"] {
                    if let Some(value) = mount.options.get(key)
                        && !value.is_string()
                    {
                        bail!("options.{key} must be a string");
                    }
                }
                crate::mounts::options::secret(&mount.options, "token")?;
                if let Some(proxy) = mount.options.get("proxy").and_then(|value| value.as_str()) {
                    validate_http_url(proxy, "options.proxy")?;
                }
                if let Some(value) = mount.options.get("show_source_code")
                    && !value.is_boolean()
                    && !value.is_string()
                {
                    bail!("options.show_source_code must be a boolean");
                }
                if let Some(value) = mount.options.get("asset_allow") {
                    match value {
                        Value::Array(values) => {
                            if !values.iter().all(Value::is_string) {
                                bail!("options.asset_allow entries must be strings");
                            }
                        }
                        Value::String(_) => {}
                        _ => bail!("options.asset_allow must be a list of strings"),
                    }
                }
            }
            "system_config" => {
                if mount.root_path.is_some() {
                    bail!("system_config mounts do not use root_path");
                }
                if normalize_virtual_path(&mount.path) == "/" {
                    bail!("system_config path must be a file path, not /");
                }
            }
            "s3" => {
                if let Some(root_path) = mount.root_path.as_deref() {
                    validate_abs_path(root_path, "root_path")?;
                }
                for key in ["endpoint", "bucket", "region", "proxy"] {
                    if let Some(value) = mount.options.get(key)
                        && !value.is_string()
                    {
                        bail!("options.{key} must be a string");
                    }
                }
                for key in ["endpoint", "bucket"] {
                    if mount
                        .options
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .is_none()
                    {
                        bail!("s3 mounts need options.{key}");
                    }
                }
                for key in ["access_key", "secret_key"] {
                    if crate::mounts::options::secret(&mount.options, key)?.is_none() {
                        bail!("s3 mounts need options.{key}");
                    }
                }
                crate::mounts::options::secret(&mount.options, "session_token")?;
                if let Some(proxy) = mount.options.get("proxy").and_then(Value::as_str) {
                    validate_http_url(proxy, "options.proxy")?;
                }
                for key in ["hide_from_parent"] {
                    if let Some(value) = mount.options.get(key)
                        && !value.is_boolean()
                        && !value.is_string()
                    {
                        bail!("options.{key} must be a boolean");
                    }
                }
            }
            _ => unreachable!(),
        }
        if mount.mount_type == "system_config" {
            has_system_config = true;
        }
        if let Some(existing_type) = paths.insert(mount.path.clone(), mount.mount_type.clone())
            && (existing_type != "github_releases" || mount.mount_type != "github_releases")
        {
            bail!("duplicate path '{}'", mount.path);
        }
    }
    if !has_system_config {
        bail!("config.mounts must contain at least one system_config mount");
    }

    let mut ids = HashSet::new();
    for user in &config.users {
        let id = &user.access_key_id;
        if id.is_empty()
            || !id
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b"-_".contains(&ch))
        {
            bail!("access_key_id must contain only ASCII letters, digits, hyphens or underscores");
        }
        if id == "anonymous" || !ids.insert(id) {
            bail!("duplicate or reserved access_key_id '{id}'");
        }
        if user.enabled
            && user
                .resolved_secret()?
                .is_none_or(|secret| secret.len() < 8)
        {
            bail!("user '{id}' needs a secret_access_key of at least 8 bytes");
        }
    }

    for rule in &config.rules {
        if rule.user != "anonymous" && !ids.contains(&rule.user) {
            bail!("rule references missing user '{}'", rule.user);
        }
        if rule.actions.is_empty() || rule.paths.is_empty() {
            bail!("rules need non-empty actions and paths");
        }
        for action in &rule.actions {
            if action != "*"
                && !matches!(
                    action.as_str(),
                    "ListBucket" | "HeadObject" | "GetObject" | "PutObject" | "DeleteObject"
                )
            {
                bail!("unsupported action '{}'", action);
            }
        }
        for path in &rule.paths {
            if path != "*" && !path.starts_with('/') {
                bail!("path '{}' must start with / or be *", path);
            }
        }
    }
    Ok(())
}

fn validate_bucket(bucket: &str) -> Result<()> {
    if bucket.trim().is_empty() {
        bail!("bucket cannot be empty");
    }
    if bucket.contains('/') {
        bail!("bucket cannot contain /");
    }
    Ok(())
}

fn validate_abs_path(path: &str, field: &str) -> Result<()> {
    if !path.starts_with('/') {
        bail!("{field} must start with /");
    }
    if path.split('/').any(|p| p == "..") {
        bail!("{field} cannot contain ..");
    }
    Ok(())
}

fn validate_http_url(url: &str, field: &str) -> Result<()> {
    let parsed = Url::parse(url).with_context(|| format!("{field} must be a valid URL"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        bail!("{field} must use http or https");
    }
    Ok(())
}
