//! Reading and writing `~/.hermes/.env` without ever exposing values.
//!
//! - Key lookups check the default profile's `~/.hermes/.env` first, then the
//!   `default` profile's `.env` as a fallback.
//! - Writes replace the matching `KEY=...` line in place, preserve every other line,
//!   create the file if missing, and always leave it mode 0600.

use crate::state;
use std::fs;
use std::fs::OpenOptions;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Permissions for `.env` files written by this tool.
#[cfg(unix)]
pub const ENV_MODE: u32 = 0o600;

/// A key found in an env file. `source` is home-relative where possible.
#[derive(Debug, Clone)]
pub struct KeyHit {
    pub env_var: String,
    pub value: String,
    pub source: String,
}

/// Split an env-file line into `(key, value)`. Handles `KEY=value`, `export KEY=value`,
/// leading whitespace, and surrounding single or double quotes on the value.
pub fn parse_line_key(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || trimmed.is_empty() {
        return None;
    }
    let body = trimmed.strip_prefix("export ").map(str::trim_start).unwrap_or(trimmed);
    let (key, value) = body.split_once('=')?;
    let key = key.trim();
    if !valid_env_name(key) {
        return None;
    }
    let value = value.trim();
    let value = if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    };
    Some((key, value))
}

/// Env variable names: ASCII `[A-Za-z_][A-Za-z0-9_]*`.
pub fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Reject values that would break a single `KEY=value` line. Never echoes the value.
pub fn validate_key_value(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err("key is empty".into());
    }
    if value.len() > 4096 {
        return Err("key is longer than 4096 bytes".into());
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("key contains whitespace or control characters".into());
    }
    if value.contains('"') || value.contains('\'') || value.contains('\\') {
        return Err("key contains quote or backslash characters".into());
    }
    if !value.is_ascii() {
        return Err("key is not ASCII".into());
    }
    Ok(())
}

/// Last four characters prefixed with `...`; keys of four characters or fewer are fully masked.
pub fn mask_suffix(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 4 {
        return "...".to_string();
    }
    format!("...{}", chars[chars.len() - 4..].iter().collect::<String>())
}

fn source_label(path: &Path) -> String {
    let home = state::home_dir();
    match path.strip_prefix(&home) {
        Ok(rel) => rel.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

/// Look up one key in a single env file.
pub fn lookup_in_file(path: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut found = None;
    for line in text.lines() {
        if let Some((k, v)) = parse_line_key(line) {
            if k == key {
                found = Some(v.to_string());
            }
        }
    }
    found
}

/// Look up a key in one file, returning a [`KeyHit`] with its source.
pub fn lookup_hit_in_file(path: &Path, key: &str) -> Option<KeyHit> {
    lookup_in_file(path, key).map(|value| KeyHit { env_var: key.to_string(), value, source: source_label(path) })
}

/// Look up any of `keys` (in order) across `~/.hermes/.env` first, then the fallback
/// profile env files. Empty values are treated as absent.
pub fn lookup_any(primary: &str, alternates: &[String]) -> Option<KeyHit> {
    let mut keys: Vec<&str> = vec![primary];
    keys.extend(alternates.iter().map(String::as_str));
    let mut candidates: Vec<PathBuf> = vec![state::env_path()];
    candidates.extend(state::fallback_env_paths());
    for path in candidates {
        for key in &keys {
            if let Some(hit) = lookup_hit_in_file(&path, key) {
                if !hit.value.is_empty() {
                    return Some(hit);
                }
            }
        }
    }
    None
}

/// Look up a single env variable.
pub fn lookup_var(key: &str) -> Option<KeyHit> {
    lookup_any(key, &[])
}

fn tmp_path(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "env".into());
    let tmp_name = format!(".{name}.tmp.{}", std::process::id());
    match path.parent() {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

/// Insert or update `key=value` in `path`. Returns `Ok(true)` when an existing line was
/// replaced, `Ok(false)` when the line was appended. Other lines are preserved byte for byte.
pub fn upsert_var(path: &Path, key: &str, value: &str) -> io::Result<bool> {
    if !valid_env_name(key) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid env variable name"));
    }
    validate_key_value(value).map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m))?;

    let existing = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    let mut replaced = false;
    for line in lines.iter_mut() {
        if let Some((k, _)) = parse_line_key(line) {
            if k == key {
                *line = format!("{key}={value}");
                replaced = true;
                break;
            }
        }
    }
    if !replaced {
        lines.push(format!("{key}={value}"));
    }
    let mut out = lines.join("\n");
    out.push('\n');

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = tmp_path(path);
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        opts.mode(ENV_MODE);
        let mut file = opts.open(&tmp)?;
        file.write_all(out.as_bytes())?;
        file.sync_all().ok();
    }
    #[cfg(unix)]
    {
        fs::set_permissions(&tmp, fs::Permissions::from_mode(ENV_MODE))?;
    }
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(ENV_MODE))?;
    }
    Ok(replaced)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("free-council-unit-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_plain_export_and_quoted_lines() {
        assert_eq!(parse_line_key("OPENROUTER_API_KEY=abc123"), Some(("OPENROUTER_API_KEY", "abc123")));
        assert_eq!(parse_line_key("export GROQ_API_KEY=gsk_x"), Some(("GROQ_API_KEY", "gsk_x")));
        assert_eq!(parse_line_key("  HF_TOKEN=\"hf_quoted\""), Some(("HF_TOKEN", "hf_quoted")));
        assert_eq!(parse_line_key("# KEY=nope"), None);
        assert_eq!(parse_line_key("not a line"), None);
        assert_eq!(parse_line_key("1BAD=1"), None);
    }

    #[test]
    fn validates_values() {
        assert!(validate_key_value("sk-or-v1-abc_DEF.123").is_ok());
        assert!(validate_key_value("").is_err());
        assert!(validate_key_value("has space").is_err());
        assert!(validate_key_value("line\nbreak").is_err());
        assert!(validate_key_value("quote\"inside").is_err());
        assert!(validate_key_value(&"x".repeat(5000)).is_err());
    }

    #[test]
    fn mask_keeps_only_last_four() {
        assert_eq!(mask_suffix(concat!("sk-or-v1", "-1234567", "890abcd")), "...abcd");
        assert_eq!(mask_suffix("abcd"), "...");
        assert_eq!(mask_suffix("abcde"), "...bcde");
    }

    #[test]
    fn upsert_creates_file_with_0600() {
        let dir = scratch("create");
        let path = dir.join(".env");
        let replaced = upsert_var(&path, "GROQ_API_KEY", "gsk_test_1234").unwrap();
        assert!(!replaced);
        assert_eq!(lookup_in_file(&path, "GROQ_API_KEY").as_deref(), Some("gsk_test_1234"));
        #[cfg(unix)]
        {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_replaces_in_place_and_preserves_other_lines() {
        let dir = scratch("preserve");
        let path = dir.join("nested").join(".env");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# comment\nOPENROUTER_API_KEY=old\nSIGNAL_HTTP_URL=http://x\nGOOGLE_API_KEY=keep\n").unwrap();
        let replaced = upsert_var(&path, "OPENROUTER_API_KEY", "new-value-9999").unwrap();
        assert!(replaced);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "# comment\nOPENROUTER_API_KEY=new-value-9999\nSIGNAL_HTTP_URL=http://x\nGOOGLE_API_KEY=keep\n"
        );
        // Updating a missing key appends.
        assert!(!upsert_var(&path, "GROQ_API_KEY", "gsk_appended").unwrap());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with("GOOGLE_API_KEY=keep\nGROQ_API_KEY=gsk_appended\n"));
        #[cfg(unix)]
        {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_rejects_bad_names_and_values_without_echoing() {
        let dir = scratch("reject");
        let path = dir.join(".env");
        let err = upsert_var(&path, "BAD NAME", "val").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let err = upsert_var(&path, "GROQ_API_KEY", "secret with space").unwrap_err();
        assert!(!err.to_string().contains("secret"));
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
