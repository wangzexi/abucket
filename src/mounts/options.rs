pub(crate) fn string(options: &serde_json::Value, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .map(ToString::to_string)
}

pub(crate) fn bool(options: &serde_json::Value, key: &str) -> bool {
    options
        .get(key)
        .and_then(|value| {
            value.as_bool().or_else(|| {
                value
                    .as_str()
                    .map(|value| matches!(value, "true" | "yes" | "1"))
            })
        })
        .unwrap_or(false)
}

pub(crate) fn u64(options: &serde_json::Value, key: &str) -> Option<u64> {
    options
        .get(key)
        .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
}

pub(crate) fn string_list(options: &serde_json::Value, key: &str) -> Vec<String> {
    match options.get(key) {
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .filter_map(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .map(ToString::to_string)
            .collect(),
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => value
            .lines()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    }
}
use anyhow::{Result, bail};

pub(crate) fn secret(options: &serde_json::Value, key: &str) -> Result<Option<String>> {
    resolve_secret(options.get(key), key, |name| std::env::var(name).ok())
}

fn resolve_secret(
    value: Option<&serde_json::Value>,
    key: &str,
    lookup: impl FnOnce(&str) -> Option<String>,
) -> Result<Option<String>> {
    let Some(value) = value else { return Ok(None) };
    let Some(value) = value.as_str() else {
        bail!("options.{key} must be a string");
    };
    resolve_secret_value(value, &format!("options.{key}"), lookup)
}

pub(crate) fn resolve_secret_value(
    value: &str,
    field: &str,
    lookup: impl FnOnce(&str) -> Option<String>,
) -> Result<Option<String>> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    let resolved =
        if let Some(literal) = value.strip_prefix("$${").and_then(|v| v.strip_suffix('}')) {
            format!("${{{literal}}}")
        } else if let Some(name) = value.strip_prefix("${").and_then(|v| v.strip_suffix('}')) {
            if name.is_empty()
                || !name.chars().enumerate().all(|(i, c)| {
                    c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())
                })
            {
                bail!("{field} has an invalid environment variable name");
            }
            lookup(name).ok_or_else(|| {
                anyhow::anyhow!("environment variable {name} for {field} is not set")
            })?
        } else {
            value.to_string()
        };
    if resolved.trim().is_empty() {
        bail!("{field} must not be empty");
    }
    Ok(Some(resolved))
}

#[cfg(test)]
mod secret_tests {
    use super::resolve_secret;
    use serde_json::json;

    #[test]
    fn supports_literals_and_explicit_environment_references() {
        assert_eq!(
            resolve_secret(Some(&json!("literal")), "token", |_| None)
                .unwrap()
                .as_deref(),
            Some("literal")
        );
        assert_eq!(
            resolve_secret(Some(&json!("${EXAMPLE_TOKEN}")), "token", |name| (name
                == "EXAMPLE_TOKEN")
                .then(|| "resolved".into()))
            .unwrap()
            .as_deref(),
            Some("resolved")
        );
        assert!(resolve_secret(Some(&json!("${EXAMPLE_TOKEN}")), "token", |_| None).is_err());
        assert_eq!(
            resolve_secret(Some(&json!("$${EXAMPLE_TOKEN}")), "token", |_| None)
                .unwrap()
                .as_deref(),
            Some("${EXAMPLE_TOKEN}")
        );
        assert_eq!(
            resolve_secret(Some(&json!("prefix-${EXAMPLE_TOKEN}")), "token", |_| None)
                .unwrap()
                .as_deref(),
            Some("prefix-${EXAMPLE_TOKEN}")
        );
        assert!(
            resolve_secret(Some(&json!("${EXAMPLE_TOKEN}")), "token", |_| Some(
                String::new()
            ))
            .is_err()
        );
        assert!(
            resolve_secret(Some(&json!("${BAD-NAME}")), "token", |_| Some(
                "value".into()
            ))
            .is_err()
        );
        assert!(
            resolve_secret(Some(&json!({"env":"EXAMPLE_TOKEN"})), "token", |_| Some(
                "value".into()
            ))
            .is_err()
        );
    }
}
