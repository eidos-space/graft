use graft::remote::RemoteConfig;

use crate::error::ErrCtx;

fn invalid(msg: impl Into<String>) -> ErrCtx {
    ErrCtx::InvalidCommand(msg.into().into())
}

pub(crate) fn parse_remote_config_uri(uri: &str) -> Result<RemoteConfig, ErrCtx> {
    if uri.is_empty() {
        return Err(invalid("remote URI must not be empty"));
    }
    Ok(if uri == "memory" {
        RemoteConfig::Memory
    } else if let Some(root) = uri.strip_prefix("fs://") {
        RemoteConfig::Fs { root: root.to_string() }
    } else if let Some(rest) = uri
        .strip_prefix("s3://")
        .or_else(|| uri.strip_prefix("s3_compatible://"))
    {
        let (path, endpoint) = parse_s3_remote_uri_query(rest)?;
        let (bucket, prefix) = path
            .split_once('/')
            .map_or((path, None), |(bucket, prefix)| (bucket, Some(prefix)));
        if bucket.is_empty() {
            return Err(invalid("S3 remote URI must include a bucket"));
        }
        RemoteConfig::S3Compatible {
            bucket: bucket.to_string(),
            prefix: prefix.filter(|p| !p.is_empty()).map(ToString::to_string),
            endpoint,
        }
    } else if let Some(rest) = uri
        .strip_prefix("https://")
        .or_else(|| uri.strip_prefix("graft+https://"))
    {
        let (path, token_env) = parse_http_remote_uri_query(rest)?;
        RemoteConfig::Http {
            url: format!("https://{path}"),
            token_env,
        }
    } else if let Some(rest) = uri.strip_prefix("graft+http://") {
        let (path, token_env) = parse_http_remote_uri_query(rest)?;
        RemoteConfig::Http { url: format!("http://{path}"), token_env }
    } else {
        return Err(invalid(
            "remote URI must start with memory, fs://, s3://, s3_compatible://, https://, graft+https://, or graft+http://",
        ));
    })
}

fn parse_s3_remote_uri_query(uri: &str) -> Result<(&str, Option<String>), ErrCtx> {
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    if query.is_empty() {
        return Ok((path, None));
    }
    let mut endpoint = None;
    for part in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        match key {
            "endpoint" => {
                if value.is_empty() {
                    return Err(invalid("S3 remote endpoint must not be empty"));
                }
                if endpoint.replace(value.to_string()).is_some() {
                    return Err(invalid("S3 remote endpoint specified more than once"));
                }
            }
            _ => {
                return Err(invalid(format!(
                    "unsupported S3 remote URI query parameter `{key}`"
                )));
            }
        }
    }
    Ok((path, endpoint))
}

fn parse_http_remote_uri_query(uri: &str) -> Result<(&str, Option<String>), ErrCtx> {
    if uri.contains('#') {
        return Err(invalid("Graft HTTP remote URI must not include a fragment"));
    }
    let (location, query) = uri
        .split_once('?')
        .map_or((uri, None), |(l, q)| (l, Some(q)));
    validate_http_remote_location(location)?;
    let token_env = query.map(parse_http_remote_query).transpose()?.flatten();
    Ok((location, token_env))
}

fn validate_http_remote_location(location: &str) -> Result<(), ErrCtx> {
    let Some((authority, repository_path)) = location.split_once('/') else {
        return Err(invalid(
            "Graft HTTP remote URI must include an authority and repository path",
        ));
    };
    if repository_path.is_empty() {
        return Err(invalid(
            "Graft HTTP remote URI must include an authority and repository path",
        ));
    }
    if authority.is_empty() {
        return Err(invalid(
            "Graft HTTP remote URI must include an authority and repository path",
        ));
    }
    if authority.contains('@') {
        return Err(invalid("Graft HTTP remote URI must not include userinfo"));
    }
    if authority.contains('\\')
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid("Graft HTTP remote URI has an invalid authority"));
    }
    let valid_port = |p: &str| {
        !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()
    };
    let valid = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']').is_some_and(|(host, suffix)| {
            host.parse::<std::net::Ipv6Addr>().is_ok()
                && (suffix.is_empty() || suffix.strip_prefix(':').is_some_and(valid_port))
        })
    } else {
        let (host, port) = authority
            .rsplit_once(':')
            .map_or((authority, None), |(h, p)| (h, Some(p)));
        !host.is_empty() && !host.contains([':', '[', ']']) && port.is_none_or(valid_port)
    };
    if !valid {
        return Err(invalid("Graft HTTP remote URI has an invalid authority"));
    }
    if repository_path.contains('\\') {
        return Err(invalid(
            "Graft HTTP remote repository path must not contain backslashes",
        ));
    }
    for seg in repository_path.split('/') {
        if seg.is_empty() {
            return Err(invalid(
                "Graft HTTP remote repository path must not contain empty segments",
            ));
        }
        if matches!(seg, "." | "..")
            || seg.eq_ignore_ascii_case("%2e")
            || seg.eq_ignore_ascii_case(".%2e")
            || seg.eq_ignore_ascii_case("%2e.")
            || seg.eq_ignore_ascii_case("%2e%2e")
        {
            return Err(invalid(
                "Graft HTTP remote repository path must not contain dot segments",
            ));
        }
    }
    Ok(())
}

fn parse_http_remote_query(query: &str) -> Result<Option<String>, ErrCtx> {
    if query.is_empty() {
        return Err(invalid(
            "Graft HTTP remote URI query must contain token_env",
        ));
    }
    let mut token_env = None;
    for part in query.split('&') {
        if part.is_empty() {
            return Err(invalid(
                "Graft HTTP remote URI query must not contain empty parameters",
            ));
        }
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        match key {
            "token_env" => {
                if value.is_empty() {
                    return Err(invalid("Graft HTTP remote token_env must not be empty"));
                }
                if token_env.replace(value.to_string()).is_some() {
                    return Err(invalid(
                        "Graft HTTP remote token_env specified more than once",
                    ));
                }
            }
            _ => {
                return Err(invalid(format!(
                    "unsupported Graft HTTP remote URI query parameter `{key}`"
                )));
            }
        }
    }
    Ok(token_env)
}

pub(crate) fn parse_upstream_ref(value: &str) -> Result<(String, String), ErrCtx> {
    let (remote, branch) = value
        .split_once('/')
        .ok_or_else(|| invalid("upstream must be in the form: `remote/branch`"))?;
    if remote.is_empty() || branch.is_empty() {
        return Err(invalid("upstream must be in the form: `remote/branch`"));
    }
    Ok((remote.to_string(), branch.to_string()))
}

pub(crate) fn split_remote_branch_or_refspec(
    remote: Option<String>,
    branch: Option<String>,
    all: bool,
) -> (Option<String>, Option<String>, Option<String>) {
    let looks_like_refspec = |v: &str| {
        let v = v.strip_prefix('+').unwrap_or(v);
        v.contains(':') || v.contains('*') || v.starts_with("refs/")
    };
    if all {
        return (remote, None, None);
    }
    match (remote, branch) {
        (None, None) => (None, None, None),
        (Some(r), None) if looks_like_refspec(&r) => (None, None, Some(r)),
        (Some(r), None) => (Some(r), None, None),
        (Some(r), Some(b)) if looks_like_refspec(&b) => (Some(r), None, Some(b)),
        (Some(r), Some(b)) => (Some(r), Some(b), None),
        (None, Some(b)) if looks_like_refspec(&b) => (Some("origin".into()), None, Some(b)),
        (None, Some(b)) => (Some("origin".into()), Some(b), None),
    }
}

pub(crate) fn parse_row_identity(
    value: &str,
) -> Result<crate::row_level_diff::RowIdentity, ErrCtx> {
    if let Ok(rowid) = value.parse::<i64>() {
        return Ok(crate::row_level_diff::RowIdentity::Rowid(rowid));
    }
    let object: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(value).map_err(|_| {
            invalid("resolve --row identity must be an integer rowid or a JSON primary-key object")
        })?;
    if object.is_empty() {
        return Err(invalid(
            "resolve --row primary-key object must not be empty",
        ));
    }
    let mut key = Vec::with_capacity(object.len());
    for (column, value) in object {
        key.push(crate::row_level_diff::PrimaryKeyPart {
            column,
            value: primary_key_value_from_json(value)?,
        });
    }
    Ok(crate::row_level_diff::RowIdentity::PrimaryKey(key))
}

fn primary_key_value_from_json(
    value: serde_json::Value,
) -> Result<crate::row_level_diff::PrimaryKeyValue, ErrCtx> {
    use crate::row_level_diff::PrimaryKeyValue;
    match value {
        serde_json::Value::Null => Ok(PrimaryKeyValue::Null),
        serde_json::Value::Bool(_) | serde_json::Value::Array(_) => Err(invalid(
            "resolve --row primary-key values must be null, numbers, strings, or {$blob: hex}",
        )),
        serde_json::Value::Number(number) => number
            .as_i64()
            .map(PrimaryKeyValue::Integer)
            .or_else(|| {
                number.as_f64().map(|v| {
                    let normalized = if v == 0.0 { 0.0 } else { v };
                    PrimaryKeyValue::Real(normalized.to_bits())
                })
            })
            .ok_or_else(|| invalid("resolve --row primary-key number is out of range")),
        serde_json::Value::String(v) => Ok(PrimaryKeyValue::Text(v)),
        serde_json::Value::Object(mut object) => {
            let Some(serde_json::Value::String(hex)) = object.remove("$blob") else {
                return Err(invalid(
                    "resolve --row primary-key objects must use {$blob: hex}",
                ));
            };
            if !object.is_empty() || hex.len() % 2 != 0 {
                return Err(invalid("resolve --row $blob must be even-length hex"));
            }
            let bytes = (0..hex.len())
                .step_by(2)
                .map(|i| {
                    u8::from_str_radix(&hex[i..i + 2], 16)
                        .map_err(|_| invalid("resolve --row $blob must be valid hex"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(PrimaryKeyValue::Blob(bytes))
        }
    }
}
