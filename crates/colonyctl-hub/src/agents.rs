//! Agent definitions turned into immutable, content-hashed snapshots
//! (architecture §4, protocol §1.1): the instructions file read as text, skill
//! directories packed into bundles (blobs) and MCP server definitions copied in full.
//! Secret references (`${node:NAME}`) are kept as written; only the node resolves them.
//!
//! A skill named `<name>` is the directory `<data dir>/skills/<name>/`. Its bundle is a
//! deterministic POSIX `ustar` archive of the directory's regular files (sorted paths,
//! mode 0644, time 0), so the same content always gives the same digest.

use std::path::{Path, PathBuf};

use colonyctl_platform::paths::portable_name_problem;
use colonyctl_protocol::Sha256Digest;
use colonyctl_protocol::config::HubConfig;
use colonyctl_protocol::domain::{
    AgentDef, AgentDefSnapshot, ResolvedAgentDef, SkillRef, SnapshotMcpServer, SnapshotRequirements,
};
use colonyctl_protocol::ids::AgentName;
use colonyctl_protocol::node::blob::BlobRef;
use colonyctl_protocol::node::limits;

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
/// ([`colonyctl_platform::paths::portable_name_problem`]), of at most 100 bytes.
fn skill_name_problem(name: &str) -> Option<&'static str> {
    if let Some(why) = portable_name_problem(name) {
        return Some(why);
    }
    (name.len() > 100).then_some("is longer than 100 bytes")
}

/// Packs the regular files under `dir` into a deterministic ustar archive, refusing a
/// bundle that nodes would refuse to unpack (protocol §10): more than
/// [`limits::MAX_SKILL_BUNDLE_FILES`] files or more than [`limits::MAX_SKILL_BUNDLE_BYTES`]
/// bytes packed. The agent's configuration then fails at start and at dispatch, instead of
/// every job of the agent ending as `infra_error` on the node.
pub(crate) fn pack_dir(dir: &Path) -> Result<Vec<u8>, String> {
    pack_dir_within(
        dir,
        limits::MAX_SKILL_BUNDLE_BYTES,
        limits::MAX_SKILL_BUNDLE_FILES,
    )
}

fn pack_dir_within(dir: &Path, max_bytes: u64, max_files: usize) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let mut files = Vec::new();
    collect(dir, "", &mut files)?;
    if files.len() > max_files {
        return Err(format!(
            "{} holds {} files; a skill may hold at most {max_files}",
            dir.display(),
            files.len()
        ));
    }
    files.sort();
    let mut out = Vec::new();
    for relative in files {
        let full = dir.join(&relative);
        let data = std::fs::read(&full).map_err(|e| format!("{}: {e}", full.display()))?;
        out.extend_from_slice(&ustar_header(&relative, data.len() as u64)?);
        out.extend_from_slice(&data);
        let pad = (512 - data.len() % 512) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
        if out.len() as u64 > max_bytes {
            return Err(format!(
                "{} packs to more than {max_bytes} bytes, the most a node unpacks",
                dir.display()
            ));
        }
    }
    out.extend(std::iter::repeat_n(0u8, 1024));
    if out.len() as u64 > max_bytes {
        return Err(format!(
            "{} packs to more than {max_bytes} bytes, the most a node unpacks",
            dir.display()
        ));
    }
    Ok(out)
}

fn collect(dir: &Path, prefix: &str, files: &mut Vec<String>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("{}: a file name is not valid UTF-8", dir.display()))?;
        // Nodes refuse such a path in a bundle (protocol §9): refused here, at start.
        if let Some(why) = portable_name_problem(&name) {
            return Err(format!(
                "{}: the name `{}` {why}, which a node refuses in a skill",
                entry.path().display(),
                name.escape_debug()
            ));
        }
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", entry.path().display()))?;
        if kind.is_dir() {
            collect(&entry.path(), &relative, files)?;
        } else if kind.is_file() {
            files.push(relative);
        } else {
            return Err(format!(
                "{}: skill bundles may only contain files and directories",
                entry.path().display()
            ));
        }
    }
    Ok(())
}

fn ustar_header(path: &str, size: u64) -> Result<[u8; 512], String> {
    let mut header = [0u8; 512];
    let bytes = path.as_bytes();
    if bytes.len() <= 100 {
        header[..bytes.len()].copy_from_slice(bytes);
    } else {
        // Split into prefix (at most 155 bytes) and name (at most 100 bytes) at a `/`.
        let split = path
            .char_indices()
            .filter(|&(i, c)| c == '/' && i <= 155 && bytes.len() - i - 1 <= 100)
            .map(|(i, _)| i)
            .next()
            .ok_or_else(|| format!("path too long for a skill bundle: {path}"))?;
        let (prefix, name) = (&bytes[..split], &bytes[split + 1..]);
        header[..name.len()].copy_from_slice(name);
        header[345..345 + prefix.len()].copy_from_slice(prefix);
    }
    write_octal(&mut header[100..108], 0o644);
    write_octal(&mut header[108..116], 0);
    write_octal(&mut header[116..124], 0);
    write_octal(&mut header[124..136], size);
    write_octal(&mut header[136..148], 0);
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[148..156].copy_from_slice(b"        ");
    let sum: u64 = header.iter().map(|&b| u64::from(b)).sum();
    write_octal(&mut header[148..155], sum);
    header[155] = b' ';
    Ok(header)
}

/// Writes `value` as zero-padded octal digits followed by NUL into `field`.
fn write_octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    let text = text.as_bytes();
    let start = text.len().saturating_sub(digits);
    field[..digits].copy_from_slice(&text[start..]);
    field[digits] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_nodes_would_refuse_are_not_packed() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let skill = dir.path().join("s");
        std::fs::create_dir_all(&skill).unwrap_or_else(|e| panic!("{e}"));
        for i in 0..3 {
            std::fs::write(skill.join(format!("f{i}.md")), "x".repeat(600))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        assert!(pack_dir_within(&skill, 1 << 20, 3).is_ok());
        let files = pack_dir_within(&skill, 1 << 20, 2).unwrap_err();
        assert!(files.contains("holds 3 files"), "{files}");
        let bytes = pack_dir_within(&skill, 4096, 3).unwrap_err();
        assert!(bytes.contains("more than 4096 bytes"), "{bytes}");
    }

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
