//! `mini_harness serve skills`: human-facing CLI for operator-managed `main:` and `project:` skills.
//!
//! Writes go through `server::main_agent::skills::SkillDir`, keeping the same atomic 0600 storage,
//! frontmatter validation, secret redaction, symlink checks, and per-project caps as the Admin API.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use harness_agent::skills::{is_valid_skill_name, sanitize};
use server::fleet::store_util;
use server::fleet::tokens::TokenStore;
use server::main_agent::skills::{SkillDir, SkillView};
use server::projects::valid_project_id;
use server::serve_config::{CONFIG_FILE_NAME, ServeConfig};
use server::server_settings::ensure_private_file;

const MAX_SKILL_READ_BYTES: usize = 64 * 1024;

#[derive(Args, Debug)]
pub struct SkillsArgs {
    /// Config file (./serve.toml is used automatically when present)
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Persistent managed token store path (tokens.json)
    #[arg(
        long = "token-store",
        global = true,
        value_name = "PATH",
        env = "MINI_HARNESS_TOKEN_STORE"
    )]
    pub token_store: Option<PathBuf>,

    #[command(subcommand)]
    pub action: SkillsCommand,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
#[group(required = true, multiple = false)]
pub struct SkillInputSource {
    /// Read SKILL.md content from this file
    #[arg(long, value_name = "PATH")]
    pub file: Option<PathBuf>,

    /// Read SKILL.md content from stdin
    #[arg(long)]
    pub stdin: bool,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum SkillsCommand {
    /// List main_agent or project skills
    List {
        /// Target project ID (lists main_agent skills when omitted)
        #[arg(long, value_name = "ID")]
        project: Option<String>,
        /// Output JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Show a skill's SKILL.md metadata and body
    Show {
        /// Skill name ([a-z0-9][a-z0-9-]{0,47})
        name: String,
        /// Target project ID (reads from main_agent skills when omitted)
        #[arg(long, value_name = "ID")]
        project: Option<String>,
        /// Output JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Install or replace a skill from --file or --stdin
    Set {
        /// Skill name ([a-z0-9][a-z0-9-]{0,47})
        name: String,
        #[command(flatten)]
        input: SkillInputSource,
        /// Target project ID (writes to main_agent skills when omitted)
        #[arg(long, value_name = "ID")]
        project: Option<String>,
    },
    /// Delete a skill
    Delete {
        /// Skill name ([a-z0-9][a-z0-9-]{0,47})
        name: String,
        /// Target project ID (deletes from main_agent skills when omitted)
        #[arg(long, value_name = "ID")]
        project: Option<String>,
    },
}

pub fn run(args: SkillsArgs) -> Result<()> {
    let token_store = resolve_token_store(
        args.config.as_deref(),
        args.token_store.as_deref(),
        Some(Path::new(".")),
    )?;
    match args.action {
        SkillsCommand::List { project, json } => {
            let (dir, scope) = open_skill_dir(&token_store, project.as_deref())?;
            let views = list_skills(&dir);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "scope": scope,
                        "skills": views,
                    }))?
                );
            } else if views.is_empty() {
                println!("no skills in {scope}");
            } else {
                let tier = scope_tier(&scope);
                for s in &views {
                    let short_sha = s.sha256.get(..12).unwrap_or(&s.sha256);
                    println!("{tier}:{}  {}  (sha256:{short_sha})", s.name, s.description);
                }
            }
            Ok(())
        }
        SkillsCommand::Show {
            name,
            project,
            json,
        } => {
            let (dir, scope) = open_skill_dir(&token_store, project.as_deref())?;
            let view = get_skill(&dir, &scope, &name)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&view)?);
            } else {
                let tier = scope_tier(&scope);
                println!("id: {tier}:{}", view.name);
                println!("description: {}", view.description);
                println!("sha256: {}", view.sha256);
                println!();
                print!("{}", view.content);
                if !view.content.ends_with('\n') {
                    println!();
                }
            }
            Ok(())
        }
        SkillsCommand::Set {
            name,
            input,
            project,
        } => {
            refuse_if_subagent()?;
            validate_name(&name)?;
            let (dir, scope) = open_skill_dir(&token_store, project.as_deref())?;
            let content = read_skill_input(&input)?;
            let view = put_skill(&dir, &scope, &name, &content)?;
            let tier = scope_tier(&scope);
            let short_sha = view.sha256.get(..12).unwrap_or(&view.sha256);
            println!("saved {tier}:{} (sha256:{short_sha})", view.name);
            Ok(())
        }
        SkillsCommand::Delete { name, project } => {
            refuse_if_subagent()?;
            let (dir, scope) = open_skill_dir(&token_store, project.as_deref())?;
            delete_skill(&dir, &scope, &name)?;
            let tier = scope_tier(&scope);
            println!("deleted {tier}:{name}");
            Ok(())
        }
    }
}

fn scope_tier(scope: &str) -> &'static str {
    if scope == "main" { "main" } else { "project" }
}

/// Mutations are human-only: refuse when running inside a subagent.
fn refuse_if_subagent() -> Result<()> {
    let depth = std::env::var("MINI_HARNESS_SUBAGENT_DEPTH")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    if depth > 0 {
        bail!("serve skills mutations are human-only; refusing inside a subagent");
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<()> {
    if !is_valid_skill_name(name) {
        bail!("skill name must match [a-z0-9][a-z0-9-]{{0,47}}");
    }
    Ok(())
}

fn resolve_token_store(
    config: Option<&Path>,
    token_store: Option<&Path>,
    auto_dir: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(path) = token_store {
        return Ok(path.to_path_buf());
    }
    if let Some(cfg_path) = config {
        let cfg = ServeConfig::load(cfg_path)?;
        return Ok(cfg
            .token_store
            .unwrap_or_else(TokenStore::default_token_store_path));
    }
    if let Some(dir) = auto_dir {
        let auto_cfg = dir.join(CONFIG_FILE_NAME);
        if auto_cfg.is_file() {
            ensure_private_file(&auto_cfg)?;
            let cfg = ServeConfig::load(&auto_cfg)?;
            if let Some(path) = cfg.token_store {
                return Ok(path);
            }
        }
    }
    Ok(TokenStore::default_token_store_path())
}

fn open_skill_dir(token_store: &Path, project: Option<&str>) -> Result<(SkillDir, String)> {
    match project {
        Some(project_id) => {
            if !valid_project_id(project_id) {
                bail!("invalid project id `{project_id}`");
            }
            let dir = SkillDir::project(Some(token_store), project_id)
                .context("cannot resolve project skills directory")?;
            Ok((dir, format!("project:{project_id}")))
        }
        None => {
            let main_root = store_util::sibling(Some(token_store), "main_agent")
                .context("cannot resolve main_agent directory")?;
            Ok((SkillDir::main(&main_root), "main".to_string()))
        }
    }
}

fn sanitize_view(mut view: SkillView) -> SkillView {
    view.description = sanitize(&view.description).replace(['\n', '\r', '\t'], " ");
    view.content = sanitize(&view.content);
    view
}

fn list_skills(dir: &SkillDir) -> Vec<SkillView> {
    dir.list().into_iter().map(sanitize_view).collect()
}

fn get_skill(dir: &SkillDir, scope: &str, name: &str) -> Result<SkillView> {
    validate_name(name)?;
    dir.list()
        .into_iter()
        .find(|s| s.name == name)
        .map(sanitize_view)
        .with_context(|| format!("skill `{scope}:{name}` not found"))
}

fn put_skill(dir: &SkillDir, scope: &str, name: &str, content: &str) -> Result<SkillView> {
    validate_name(name)?;
    dir.put(name, content)
        .map(sanitize_view)
        .map_err(|(code, msg)| {
            anyhow::anyhow!("failed to save skill `{scope}:{name}` ({code}): {msg}")
        })
}

fn delete_skill(dir: &SkillDir, scope: &str, name: &str) -> Result<()> {
    validate_name(name)?;
    match dir.delete(name) {
        Ok(true) => Ok(()),
        Ok(false) => bail!("skill `{scope}:{name}` not found"),
        Err((code, msg)) => bail!("failed to delete skill `{scope}:{name}` ({code}): {msg}"),
    }
}

fn read_limited(reader: impl Read) -> Result<String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_SKILL_READ_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("failed to read skill content")?;
    if bytes.len() > MAX_SKILL_READ_BYTES {
        bail!("SKILL.md exceeds {MAX_SKILL_READ_BYTES} bytes");
    }
    String::from_utf8(bytes).context("SKILL.md is not valid UTF-8")
}

fn read_skill_input(input: &SkillInputSource) -> Result<String> {
    match (&input.file, input.stdin) {
        (Some(path), false) => {
            let file = std::fs::File::open(path)
                .with_context(|| format!("cannot open skill file {}", path.display()))?;
            read_limited(file)
        }
        (None, true) => read_limited(io::stdin().lock()),
        _ => bail!("pass exactly one of --file <path> or --stdin"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_doc(name: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: About {name}\n---\n{body}\n")
    }

    #[test]
    fn skill_dir_round_trip_for_main_and_project_isolates_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("tokens.json");

        let (main_dir, main_scope) = open_skill_dir(&tokens, None).unwrap();
        assert_eq!(main_scope, "main");
        assert!(list_skills(&main_dir).is_empty());

        let (proj_dir, proj_scope) = open_skill_dir(&tokens, Some("alpha")).unwrap();
        assert_eq!(proj_scope, "project:alpha");

        // Invalid project IDs and skill names are rejected.
        assert!(open_skill_dir(&tokens, Some("../main_agent")).is_err());
        assert!(put_skill(&main_dir, &main_scope, "../bad", &valid_doc("bad", "x")).is_err());
        assert!(put_skill(&main_dir, &main_scope, "other", &valid_doc("a", "x")).is_err());

        // Store main and project skills separately.
        let secret = format!("mht_{}", "ef".repeat(24));
        put_skill(
            &main_dir,
            &main_scope,
            "ops",
            &valid_doc("ops", &format!("\u{1b}[31mcheck\u{1b}[0m {secret}")),
        )
        .unwrap();
        put_skill(
            &proj_dir,
            &proj_scope,
            "deploy",
            &valid_doc("deploy", "ship"),
        )
        .unwrap();

        let main_list = list_skills(&main_dir);
        assert_eq!(main_list.len(), 1);
        assert_eq!(main_list[0].name, "ops");
        let proj_list = list_skills(&proj_dir);
        assert_eq!(proj_list.len(), 1);
        assert_eq!(proj_list[0].name, "deploy");

        // Verify disk placement matches `<data>/main_agent/skills` and `<data>/projects/<id>/skills`.
        assert!(dir.path().join("main_agent/skills/ops/SKILL.md").is_file());
        assert!(
            dir.path()
                .join("projects/alpha/skills/deploy/SKILL.md")
                .is_file()
        );

        // `get_skill` returns sanitized content without leaking secrets or ANSI escapes.
        let shown = get_skill(&main_dir, &main_scope, "ops").unwrap();
        assert!(!shown.content.contains(&secret), "{}", shown.content);
        assert!(!shown.content.contains("\u{1b}"), "{}", shown.content);
        assert!(
            shown.content.contains("check [REDACTED]"),
            "{}",
            shown.content
        );

        // Delete removes skill and reports missing on repeat.
        delete_skill(&proj_dir, &proj_scope, "deploy").unwrap();
        assert!(delete_skill(&proj_dir, &proj_scope, "deploy").is_err());
        assert!(get_skill(&proj_dir, &proj_scope, "deploy").is_err());
    }

    #[test]
    fn resolve_token_store_respects_flag_config_and_auto_serve_toml() {
        let dir = tempfile::tempdir().unwrap();
        let explicit = dir.path().join("explicit/tokens.json");
        assert_eq!(
            resolve_token_store(None, Some(&explicit), Some(dir.path())).unwrap(),
            explicit
        );

        let cfg_path = dir.path().join("custom.toml");
        std::fs::write(&cfg_path, "token_store = \"data/tokens.json\"\n").unwrap();
        assert_eq!(
            resolve_token_store(Some(&cfg_path), None, None).unwrap(),
            dir.path().join("data/tokens.json")
        );

        let auto_toml = dir.path().join(CONFIG_FILE_NAME);
        std::fs::write(&auto_toml, "token_store = \"auto_data/tokens.json\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auto_toml, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(
            resolve_token_store(None, None, Some(dir.path())).unwrap(),
            dir.path().join("auto_data/tokens.json")
        );
    }

    #[test]
    fn read_skill_input_reads_file_and_bounds_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SKILL.md");
        let doc = valid_doc("demo", "hello");
        std::fs::write(&path, &doc).unwrap();
        let got = read_skill_input(&SkillInputSource {
            file: Some(path),
            stdin: false,
        })
        .unwrap();
        assert_eq!(got, doc);

        let huge = "x".repeat(MAX_SKILL_READ_BYTES + 1);
        assert!(read_limited(huge.as_bytes()).is_err());
        assert!(read_limited([0xff, 0xfe].as_slice()).is_err());
    }
}
