//! Agent definitions turned into immutable, content-hashed snapshots
//! (architecture §4, protocol §1.1): the instructions file read as text, skill
//! directories packed into bundles (blobs) and MCP server definitions copied in full.
//! Secret references (`${node:NAME}`) are kept as written; only the node resolves them.
//!
//! A skill named `<name>` is the directory `<data dir>/skills/<name>/`. Its bundle is a
//! deterministic POSIX `ustar` archive of the directory's regular files (sorted paths,
//! mode 0644, time 0), so the same content always gives the same digest.

use std::path::{Path, PathBuf};

use qarig_platform::paths::portable_name_problem;
use qarig_protocol::Sha256Digest;
use qarig_protocol::config::HubConfig;
use qarig_protocol::domain::{
    AgentDef, AgentDefSnapshot, Effort, ResolvedAgentDef, SkillRef, SnapshotMcpServer,
    SnapshotRequirements,
};
use qarig_protocol::ids::AgentName;
use qarig_protocol::node::blob::BlobRef;

use crate::pack;

/// The directory of skill bundles in the hub's data directory.
pub(crate) const SKILLS_DIR_NAME: &str = "skills";

/// The media type of skill bundles.
pub(crate) const BUNDLE_MEDIA_TYPE: &str = "application/x-tar";

/// A built snapshot and the bundles it refers to.
#[derive(Debug, Clone)]
pub(crate) struct Built {
    /// The snapshot.
    pub snapshot: AgentDefSnapshot,
    /// The skill bundles, in the order of the definition's `skills`.
    pub bundles: Vec<Bundle>,
}

/// A packed skill bundle.
#[derive(Debug, Clone)]
pub(crate) struct Bundle {
    /// Its digest.
    pub sha256: Sha256Digest,
    /// Its bytes.
    pub bytes: Vec<u8>,
}

impl Built {
    /// The blob references `start_job` carries.
    pub(crate) fn bundle_refs(&self) -> Vec<BlobRef> {
        self.bundles
            .iter()
            .map(|b| BlobRef {
                sha256: b.sha256,
                size: b.bytes.len() as u64,
                media_type: Some(BUNDLE_MEDIA_TYPE.to_owned()),
            })
            .collect()
    }
}

/// Builds the snapshot of agent `name` as currently configured. Relative instruction
/// paths are resolved against `data_dir`.
pub(crate) fn build(
    config: &HubConfig,
    data_dir: &Path,
    name: &AgentName,
) -> Result<Built, String> {
    let def = config
        .agents
        .get(name)
        .ok_or_else(|| format!("unknown agent `{name}`"))?;
    build_def(config, data_dir, name, def)
}

fn build_def(
    config: &HubConfig,
    data_dir: &Path,
    name: &AgentName,
    def: &AgentDef,
) -> Result<Built, String> {
    let instructions = match &def.instructions {
        Some(path) => {
            let full = resolve(data_dir, path);
            Some(std::fs::read_to_string(&full).map_err(|e| {
                format!(
                    "agent `{name}`: cannot read instructions {}: {e}",
                    full.display()
                )
            })?)
        }
        None => None,
    };
    let mut skills = Vec::new();
    let mut bundles = Vec::new();
    for skill in &def.skills {
        if let Some(why) = skill_name_problem(skill) {
            return Err(format!(
                "agent `{name}`: invalid skill name `{}`: it {why}",
                skill.escape_debug()
            ));
        }
        let dir = data_dir.join(SKILLS_DIR_NAME).join(skill);
        let bytes = pack_dir(&dir).map_err(|e| format!("agent `{name}`, skill `{skill}`: {e}"))?;
        let sha256 = Sha256Digest::of(&bytes);
        skills.push(SkillRef {
            name: skill.clone(),
            sha256,
            size: bytes.len() as u64,
        });
        bundles.push(Bundle { sha256, bytes });
    }
    let mut mcp = std::collections::BTreeMap::new();
    for server in &def.mcp {
        let server_def = config
            .mcp
            .get(server)
            .ok_or_else(|| format!("agent `{name}` refers to undefined MCP server `{server}`"))?;
        mcp.insert(server.clone(), SnapshotMcpServer::from(server_def));
    }
    let definition = ResolvedAgentDef {
        runtime: def.runtime.clone(),
        model: def.model.clone(),
        effort: def.effort.clone(),
        instructions,
        skills,
        mcp,
        permissions: def.permissions,
        requires: SnapshotRequirements::from(&def.requires),
        verdict: def.verdict,
        user_plugins: def.user_plugins,
    };
    let snapshot =
        AgentDefSnapshot::new(name.clone(), false, definition).map_err(|e| e.to_string())?;
    Ok(Built { snapshot, bundles })
}

/// A definition with another model or effort. It is a definition of its own, with its own hash:
/// analysis tells the two apart.
pub(crate) fn with_model(
    snapshot: AgentDefSnapshot,
    model: Option<&str>,
    effort: Option<&Effort>,
) -> Result<AgentDefSnapshot, String> {
    if model.is_none() && effort.is_none() {
        return Ok(snapshot);
    }
    let mut definition = snapshot.definition;
    if let Some(model) = model {
        definition.model = Some(model.to_owned());
    }
    if let Some(effort) = effort {
        definition.effort = Some(effort.clone());
    }
    AgentDefSnapshot::new(snapshot.name, snapshot.inline, definition).map_err(|e| e.to_string())
}

/// Builds every agent's snapshot: the configuration check done at start.
pub(crate) fn build_all(config: &HubConfig, data_dir: &Path) -> Result<Vec<Built>, String> {
    config
        .agents
        .keys()
        .map(|name| build(config, data_dir, name))
        .collect()
}

fn resolve(data_dir: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        data_dir.join(path)
    }
}

/// Why `name` cannot name a skill, if it cannot: it must be one directory name that means
/// the same directory on every node's platform, as nodes check
/// ([`qarig_platform::paths::portable_name_problem`]), of at most 100 bytes.
fn skill_name_problem(name: &str) -> Option<&'static str> {
    if let Some(why) = portable_name_problem(name) {
        return Some(why);
    }
    (name.len() > 100).then_some("is longer than 100 bytes")
}

/// Packs a skill's directory, refusing a bundle that nodes would refuse to unpack. The agent's
/// configuration then fails at start and at dispatch, instead of every job of the agent ending
/// as `infra_error` on the node.
fn pack_dir(dir: &Path) -> Result<Vec<u8>, String> {
    pack::directory(dir, pack::Content::Skill)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Skill names a node would refuse, because they name another directory on Windows,
    /// fail when the agent is built (at start and at dispatch), on every platform.
    #[test]
    fn skill_names_that_mean_another_directory_on_windows_are_refused() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        for (skill, why) in [
            ("CON", "is a Windows device name"),
            ("nul.kit", "is a Windows device name"),
            ("com3", "is a Windows device name"),
            ("kit.", "ends in a dot or a space"),
            ("kit ", "ends in a dot or a space"),
            ("kit:x", "contains `:`"),
            ("a/b", "contains a path separator"),
        ] {
            let config = HubConfig::from_toml_str(&format!(
                "[agents.t]\nruntime = \"codex\"\nskills = [\"{skill}\"]\n"
            ))
            .unwrap_or_else(|e| panic!("{e}"));
            let error = build(&config, dir.path(), &AgentName::new("t"))
                .err()
                .unwrap_or_else(|| panic!("{skill:?} was accepted"));
            assert!(error.contains("invalid skill name"), "{skill:?}: {error}");
            assert!(error.contains(why), "{skill:?}: {error}");
        }
    }

    /// A file in a skill directory whose name a node would refuse is not packed. Such names
    /// can only be created where they are ordinary names.
    #[cfg(unix)]
    #[test]
    fn file_names_that_mean_another_file_on_windows_are_not_packed() {
        for (file, why) in [
            ("aux.md", "is a Windows device name"),
            ("notes.", "ends in a dot or a space"),
            ("a:b", "contains `:`"),
        ] {
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
            let skill = dir.path().join("kit");
            std::fs::create_dir_all(skill.join("docs")).unwrap_or_else(|e| panic!("{e}"));
            std::fs::write(skill.join("SKILL.md"), "x").unwrap_or_else(|e| panic!("{e}"));
            std::fs::write(skill.join("docs").join(file), "x").unwrap_or_else(|e| panic!("{e}"));
            let error = pack_dir(&skill).unwrap_err();
            assert!(error.contains(why), "{file}: {error}");
        }
    }

    #[test]
    fn bundles_are_deterministic_ustar() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let skill = dir.path().join("kit");
        std::fs::create_dir_all(skill.join("scripts")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(skill.join("SKILL.md"), "# Kit\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(skill.join("scripts").join("run.sh"), "echo hi\n")
            .unwrap_or_else(|e| panic!("{e}"));
        let first = pack_dir(&skill).unwrap_or_else(|e| panic!("{e}"));
        let second = pack_dir(&skill).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(first, second);
        assert_eq!(first.len() % 512, 0);
        assert_eq!(&first[..8], b"SKILL.md");
        assert_eq!(&first[257..263], b"ustar\0");
        // The second file's header follows the first file's padded data.
        assert_eq!(&first[1024..1038], b"scripts/run.sh");
    }

    #[test]
    fn snapshots_carry_instructions_skills_and_mcp_with_secret_references() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(dir.path().join("prompts")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.path().join("prompts").join("t.md"), "Test the login.")
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(dir.path().join("skills").join("kit"))
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.path().join("skills").join("kit").join("SKILL.md"), "x")
            .unwrap_or_else(|e| panic!("{e}"));
        let config = HubConfig::from_toml_str(
            r#"
[agents.t]
runtime = "codex"
instructions = "prompts/t.md"
skills = ["kit"]
mcp = ["mobile"]

[mcp.mobile]
command = "mobile-mcp"
env = { TOKEN = "${node:MOBILE_TOKEN}" }
"#,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let built =
            build(&config, dir.path(), &AgentName::new("t")).unwrap_or_else(|e| panic!("{e}"));
        let def = &built.snapshot.definition;
        assert_eq!(def.instructions.as_deref(), Some("Test the login."));
        assert_eq!(def.skills.len(), 1);
        assert_eq!(built.bundles[0].sha256, def.skills[0].sha256);
        assert_eq!(
            def.mcp["mobile"].env.get("TOKEN").map(String::as_str),
            Some("${node:MOBILE_TOKEN}")
        );
        let again =
            build(&config, dir.path(), &AgentName::new("t")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(again.snapshot.hash, built.snapshot.hash);
        assert!(build(&config, dir.path(), &AgentName::new("missing")).is_err());
    }
}
