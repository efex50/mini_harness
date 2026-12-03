//! U5 `serve.toml`: a small TOML subset (flat keys or one `[server]` table; strings, integers,
//! booleans and string arrays), parsed without extra dependencies.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};

use crate::admin::recording::ShellRecording;
use crate::config::{BackendPreset, parse_backend_name};
use crate::profile::SecurityProfile;

pub const CONFIG_FILE_NAME: &str = "serve.toml";

#[derive(Debug, Clone, PartialEq, Eq)]
enum TomlValue {
    Str(String),
    Int(i64),
    Bool(bool),
    Array(Vec<String>),
}

/// Contents of `serve.toml`. Relative paths are resolved against the file's directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServeConfig {
    pub profile: Option<SecurityProfile>,
    pub listen: Option<String>,
    pub backend: Option<BackendPreset>,
    pub cmd: Option<String>,
    pub admin_listen: Option<String>,
    pub admin_host: Vec<String>,
    pub admin_insecure: Option<bool>,
    pub admin_token_file: Option<PathBuf>,
    pub token_file: Option<PathBuf>,
    pub worker_token_file: Option<PathBuf>,
    pub ctl_token_file: Option<PathBuf>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub token_store: Option<PathBuf>,
    pub audit_log: Option<PathBuf>,
    pub no_audit_log: Option<bool>,
    pub max_acp: Option<usize>,
    pub remote_idle_release_secs: Option<u64>,
    pub allow_agent_tools: Option<bool>,
    pub admin_agent_autoapprove: Option<bool>,
    pub require_worker_approval: Option<bool>,
    pub disable_legacy_worker_token: Option<bool>,
    pub shell_recording: Option<ShellRecording>,
    pub shell_record_input: Option<bool>,
    pub proxy_protocol_from: Vec<String>,
    pub guacd_addr: Option<String>,
}

impl ServeConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let mut cfg =
            Self::parse(&raw).with_context(|| format!("invalid config {}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new(""));
        for p in [
            &mut cfg.admin_token_file,
            &mut cfg.token_file,
            &mut cfg.worker_token_file,
            &mut cfg.ctl_token_file,
            &mut cfg.tls_cert,
            &mut cfg.tls_key,
            &mut cfg.token_store,
            &mut cfg.audit_log,
        ]
        .into_iter()
        .flatten()
        {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        }
        Ok(cfg)
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let mut cfg = Self::default();
        let mut seen = std::collections::HashSet::new();
        let mut lines = raw.lines().enumerate();
        while let Some((index, line)) = lines.next() {
            let number = index + 1;
            let mut text = strip_comment(line).trim().to_string();
            if text.is_empty() {
                continue;
            }
            if text.starts_with('[') {
                if text != "[server]" {
                    bail!("line {number}: unknown table `{text}` (only [server] is supported)");
                }
                continue;
            }
            // Arrays may span several lines.
            while text
                .split_once('=')
                .is_some_and(|(_, v)| v.trim().starts_with('[') && !v.trim().ends_with(']'))
            {
                let Some((_, next)) = lines.next() else {
                    bail!("line {number}: unterminated array");
                };
                text.push(' ');
                text.push_str(strip_comment(next).trim());
            }
            let (key, value) = text
                .split_once('=')
                .ok_or_else(|| anyhow!("line {number}: expected `key = value`"))?;
            let key = key.trim();
            if !seen.insert(key.to_string()) {
                bail!("line {number}: duplicate key `{key}`");
            }
            let value = parse_value(value.trim()).with_context(|| format!("line {number}"))?;
            cfg.set(key, value)
                .with_context(|| format!("line {number}: key `{key}`"))?;
        }
        Ok(cfg)
    }

    fn set(&mut self, key: &str, value: TomlValue) -> anyhow::Result<()> {
        let string = |v: TomlValue| match v {
            TomlValue::Str(s) => Ok(s),
            _ => Err(anyhow!("expected a string")),
        };
        let path = |v: TomlValue| string(v).map(PathBuf::from);
        let boolean = |v: TomlValue| match v {
            TomlValue::Bool(b) => Ok(b),
            _ => Err(anyhow!("expected true or false")),
        };
        let uint = |v: TomlValue| match v {
            TomlValue::Int(i) => u64::try_from(i).map_err(|_| anyhow!("must not be negative")),
            _ => Err(anyhow!("expected an integer")),
        };
        let list = |v: TomlValue| match v {
            TomlValue::Array(a) => Ok(a),
            TomlValue::Str(s) => Ok(vec![s]),
            _ => Err(anyhow!("expected an array of strings")),
        };
        match key {
            "profile" => {
                let s = string(value)?;
                self.profile = Some(
                    <SecurityProfile as clap::ValueEnum>::from_str(&s, true)
                        .map_err(|_| anyhow!("expected dev, lan or internet"))?,
                );
            }
            "listen" => self.listen = Some(string(value)?),
            "backend" => self.backend = Some(parse_backend_name(&string(value)?)?),
            "cmd" => self.cmd = Some(string(value)?),
            "admin_listen" => self.admin_listen = Some(string(value)?),
            "admin_host" => self.admin_host = list(value)?,
            "admin_insecure" => self.admin_insecure = Some(boolean(value)?),
            "admin_token_file" => self.admin_token_file = Some(path(value)?),
            "token_file" => self.token_file = Some(path(value)?),
            "worker_token_file" => self.worker_token_file = Some(path(value)?),
            "ctl_token_file" => self.ctl_token_file = Some(path(value)?),
            "tls_cert" => self.tls_cert = Some(path(value)?),
            "tls_key" => self.tls_key = Some(path(value)?),
            "token_store" => self.token_store = Some(path(value)?),
            "audit_log" => self.audit_log = Some(path(value)?),
            "no_audit_log" => self.no_audit_log = Some(boolean(value)?),
            "max_acp" => self.max_acp = Some(usize::try_from(uint(value)?)?),
            "remote_idle_release_secs" => self.remote_idle_release_secs = Some(uint(value)?),
            "allow_agent_tools" => self.allow_agent_tools = Some(boolean(value)?),
            "admin_agent_autoapprove" => self.admin_agent_autoapprove = Some(boolean(value)?),
            "require_worker_approval" => self.require_worker_approval = Some(boolean(value)?),
            "disable_legacy_worker_token" => {
                self.disable_legacy_worker_token = Some(boolean(value)?);
            }
            "shell_recording" => {
                let s = string(value)?;
                self.shell_recording = Some(
                    <ShellRecording as clap::ValueEnum>::from_str(&s, true)
                        .map_err(|_| anyhow!("expected off, optional or required"))?,
                );
            }
            "shell_record_input" => self.shell_record_input = Some(boolean(value)?),
            "proxy_protocol_from" => self.proxy_protocol_from = list(value)?,
            "guacd_addr" => {
                let s = string(value)?;
                crate::admin::rdp::parse_guacd_addr(&s)?;
                self.guacd_addr = Some(s);
            }
            _ => bail!("unknown key"),
        }
        Ok(())
    }
}

/// Removes a trailing `#` comment that is not inside a quoted string.
fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..i],
            None => {}
        }
    }
    line
}

/// Parses one quoted string at the start of `s`, returning it and the remainder.
fn parse_string(s: &str) -> anyhow::Result<(String, &str)> {
    let mut chars = s.char_indices();
    let quote = match chars.next() {
        Some((_, q @ ('"' | '\''))) => q,
        _ => bail!("expected a quoted string"),
    };
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        if c == quote {
            return Ok((out, &s[i + 1..]));
        }
        if c == '\\' && quote == '"' {
            out.push(match chars.next() {
                Some((_, '"')) => '"',
                Some((_, '\\')) => '\\',
                Some((_, 'n')) => '\n',
                Some((_, 't')) => '\t',
                _ => bail!("unsupported escape sequence"),
            });
        } else {
            out.push(c);
        }
    }
    bail!("unterminated string")
}

fn parse_value(s: &str) -> anyhow::Result<TomlValue> {
    if s.starts_with(['"', '\'']) {
        let (value, rest) = parse_string(s)?;
        if !rest.trim().is_empty() {
            bail!("unexpected text after string");
        }
        return Ok(TomlValue::Str(value));
    }
    if let Some(inner) = s.strip_prefix('[') {
        let mut rest = inner
            .strip_suffix(']')
            .ok_or_else(|| anyhow!("unterminated array"))?
            .trim();
        let mut items = Vec::new();
        while !rest.is_empty() {
            let (item, after) = parse_string(rest)?;
            items.push(item);
            let after = after.trim_start();
            rest = match after.strip_prefix(',') {
                Some(next) => next.trim_start(),
                None if after.is_empty() => after,
                None => bail!("expected `,` between array items"),
            };
        }
        return Ok(TomlValue::Array(items));
    }
    match s {
        "true" => Ok(TomlValue::Bool(true)),
        "false" => Ok(TomlValue::Bool(false)),
        _ => s
            .parse()
            .map(TomlValue::Int)
            .map_err(|_| anyhow!("unsupported value `{s}` (quote strings)")),
    }
}

/// Quotes `s` as a TOML basic string.
pub fn toml_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tables_comments_and_multiline_arrays() {
        let cfg = ServeConfig::parse(
            r##"
# comment
[server]
profile = "lan"            # trailing comment
listen = '0.0.0.0:7878'
max_acp = 3
admin_insecure = false
admin_host = [
  "a.example",  # first
  "b#c",
]
proxy_protocol_from = ["127.0.0.1/32", "::1/128"]
shell_recording = "required"
cmd = "echo \"hi\""
"##,
        )
        .unwrap();
        assert_eq!(cfg.profile, Some(SecurityProfile::Lan));
        assert_eq!(cfg.listen.as_deref(), Some("0.0.0.0:7878"));
        assert_eq!(cfg.max_acp, Some(3));
        assert_eq!(cfg.admin_insecure, Some(false));
        assert_eq!(cfg.admin_host, ["a.example", "b#c"]);
        assert_eq!(cfg.proxy_protocol_from.len(), 2);
        assert_eq!(cfg.shell_recording, Some(ShellRecording::Required));
        assert_eq!(cfg.cmd.as_deref(), Some("echo \"hi\""));
    }

    #[test]
    fn guacd_addr_is_validated() {
        let cfg = ServeConfig::parse("guacd_addr = \"127.0.0.1:4822\"").unwrap();
        assert_eq!(cfg.guacd_addr.as_deref(), Some("127.0.0.1:4822"));
        assert!(ServeConfig::parse("guacd_addr = \"192.0.2.1:4822\"").is_err());
    }

    #[test]
    fn rejects_typos_and_bad_types() {
        for bad in [
            "requre_worker_approval = true",
            "max_acp = \"3\"",
            "max_acp = -1",
            "[admin]",
            "listen = unquoted",
            "listen = \"a\"\nlisten = \"b\"",
            "profile = \"prod\"",
            "admin_host = [\"a\" \"b\"]",
            "admin_host = [",
        ] {
            assert!(ServeConfig::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn relative_paths_resolve_against_the_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE_NAME);
        std::fs::write(
            &path,
            "token_store = \"tokens.json\"\ntls_cert = \"/abs/c\"\n",
        )
        .unwrap();
        let cfg = ServeConfig::load(&path).unwrap();
        assert_eq!(cfg.token_store.unwrap(), dir.path().join("tokens.json"));
        assert_eq!(cfg.tls_cert.unwrap(), PathBuf::from("/abs/c"));
    }
}
