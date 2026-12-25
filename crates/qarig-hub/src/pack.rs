//! Packing a directory for nodes: a skill, or one that goes along with a job.

use std::path::Path;

use qarig_platform::paths::portable_name_problem;
use qarig_protocol::node::limits;

/// What a directory is packed as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    /// A skill. Its digest is part of the agent definition, so it is the same whatever the
    /// files' permissions.
    Skill,
    /// Files for a job: which are programs is kept, `.git` is left out.
    Files,
}

impl Content {
    fn name(self) -> &'static str {
        match self {
            Self::Skill => "a skill",
            Self::Files => "a directory sent along with a job",
        }
    }
}

/// Packs the files under `dir` into a deterministic POSIX `ustar` archive, refusing what nodes
/// refuse to unpack (protocol §9, §10): links, names that mean another file on Windows, more
/// than [`limits::MAX_SKILL_BUNDLE_FILES`] files or [`limits::MAX_SKILL_BUNDLE_BYTES`] bytes.
/// Empty directories are left out.
pub fn directory(dir: &Path, content: Content) -> Result<Vec<u8>, String> {
    within(
        dir,
        content,
        limits::MAX_SKILL_BUNDLE_BYTES,
        limits::MAX_SKILL_BUNDLE_FILES,
    )
}

fn within(
    dir: &Path,
    content: Content,
    max_bytes: u64,
    max_files: usize,
) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let mut files = Vec::new();
    collect(dir, "", content, &mut files)?;
    if files.len() > max_files {
        return Err(format!(
            "{} holds {} files; {} may hold at most {max_files}",
            dir.display(),
            files.len(),
            content.name()
        ));
    }
    files.sort();
    let too_large = || {
        format!(
            "{} packs to more than {max_bytes} bytes, the most a node unpacks",
            dir.display()
        )
    };
    let mut out = Vec::new();
    for relative in files {
        let full = dir.join(&relative);
        let unreadable = |e: std::io::Error| format!("{}: {e}", full.display());
        let size = std::fs::metadata(&full).map_err(unreadable)?.len();
        if (out.len() as u64).saturating_add(size) > max_bytes {
            return Err(too_large());
        }
        let data = std::fs::read(&full).map_err(unreadable)?;
        let executable = content == Content::Files && is_executable(&full);
        out.extend_from_slice(&ustar_header(&relative, data.len() as u64, executable)?);
        out.extend_from_slice(&data);
        let pad = (512 - data.len() % 512) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
    }
    out.extend(std::iter::repeat_n(0u8, 1024));
    if out.len() as u64 > max_bytes {
        return Err(too_large());
    }
    Ok(out)
}

/// Whether a file is a program. Windows does not say so of a file.
pub fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o100 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn collect(
    dir: &Path,
    prefix: &str,
    content: Content,
    files: &mut Vec<String>,
) -> Result<(), String> {
    // Like `.git`, but there may be a reason to send one, so it is not left out silently.
    if content == Content::Files
        && dir.join("HEAD").is_file()
        && ["objects", "refs"].iter().all(|d| dir.join(d).is_dir())
    {
        return Err(format!(
            "{} is a bare git repository: pack it into an archive",
            dir.display()
        ));
    }
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("{}: a file name is not valid UTF-8", dir.display()))?;
        // A repository in the job's worktree would keep that from ever being cleaned up.
        if content == Content::Files && name.eq_ignore_ascii_case(".git") {
            continue;
        }
        // Nodes refuse such a path in a bundle (protocol §9).
        if let Some(why) = portable_name_problem(&name) {
            return Err(format!(
                "{}: the name `{}` {why}, which a node refuses in {}",
                entry.path().display(),
                name.escape_debug(),
                content.name()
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
            collect(&entry.path(), &relative, content, files)?;
        } else if kind.is_file() {
            files.push(relative);
        } else {
            return Err(format!(
                "{}: {} may only contain files and directories, no links",
                entry.path().display(),
                content.name()
            ));
        }
    }
    Ok(())
}

fn ustar_header(path: &str, size: u64, executable: bool) -> Result<[u8; 512], String> {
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
            .ok_or_else(|| format!("path too long to pack: {path}"))?;
        let (prefix, name) = (&bytes[..split], &bytes[split + 1..]);
        header[..name.len()].copy_from_slice(name);
        header[345..345 + prefix.len()].copy_from_slice(prefix);
    }
    write_octal(
        &mut header[100..108],
        if executable { 0o755 } else { 0o644 },
    );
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
        assert!(within(&skill, Content::Skill, 1 << 20, 3).is_ok());
        let files = within(&skill, Content::Skill, 1 << 20, 2).unwrap_err();
        assert!(files.contains("holds 3 files"), "{files}");
        let bytes = within(&skill, Content::Skill, 4096, 3).unwrap_err();
        assert!(bytes.contains("more than 4096 bytes"), "{bytes}");
    }

    #[test]
    fn repositories_are_left_out_of_files_for_a_job() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        for path in [".git/HEAD", "a/.git", "a/b.txt"] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap_or(dir.path()))
                .unwrap_or_else(|e| panic!("{e}"));
            std::fs::write(path, "x").unwrap_or_else(|e| panic!("{e}"));
        }
        let packed = directory(dir.path(), Content::Files).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(packed.len(), 512 * 2 + 1024);
        assert!(packed.starts_with(b"a/b.txt\0"));
    }
}
