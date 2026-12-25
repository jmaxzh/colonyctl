//! Unpacking (every refusal), the cache and its pruning.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// Writes `value` as zero-padded octal digits followed by NUL, as the hub does.
fn octal_field(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(&text.as_bytes()[text.len() - digits..]);
    field[digits] = 0;
}

/// A ustar header like the hub's, with any type flag and a path of at most 100 bytes.
fn header(path: &str, kind: u8, size: usize) -> [u8; BLOCK] {
    let mut h = [0u8; BLOCK];
    h[..path.len()].copy_from_slice(path.as_bytes());
    octal_field(&mut h[100..108], 0o644);
    octal_field(&mut h[108..116], 0);
    octal_field(&mut h[116..124], 0);
    octal_field(&mut h[124..136], size as u64);
    octal_field(&mut h[136..148], 0);
    h[156] = kind;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    set_checksum(&mut h);
    h
}

/// Computes a header's checksum again, after a test changed it.
fn set_checksum(h: &mut [u8]) {
    h[148..156].copy_from_slice(b"        ");
    let sum: u64 = h[..BLOCK].iter().map(|&b| u64::from(b)).sum();
    octal_field(&mut h[148..155], sum);
    h[155] = b' ';
}

/// An archive of `(path, type flag, content)` entries with the end-of-archive marker.
fn tar(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (path, kind, data) in entries {
        out.extend_from_slice(&header(path, *kind, data.len()));
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
    }
    out.extend_from_slice(&[0u8; 2 * BLOCK]);
    out
}

const SKILL: (&str, u8, &[u8]) = ("SKILL.md", b'0', b"# Kit\n");

fn refusal(archive: &[u8]) -> String {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let dest = dir.path().join("kit");
    match unpack(archive, &dest, None, true) {
        Err(BundleError::Invalid(detail)) => {
            assert!(!dest.exists(), "something was written before the refusal");
            detail
        }
        other => panic!("not refused as invalid: {other:?}"),
    }
}

#[test]
fn unpacks_files_and_directories() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let dest = dir.path().join("skills").join("kit");
    // Left by an earlier preparation of the same attempt: replaced.
    std::fs::create_dir_all(&dest).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(dest.join("old.txt"), "old").unwrap_or_else(|e| panic!("{e}"));
    let archive = tar(&[
        SKILL,
        ("scripts/", b'5', b""),
        ("scripts/run.sh", b'0', b"echo hi\n"),
        ("./docs/notes.md", b'0', b"notes"),
        ("empty/", b'5', b""),
    ]);
    unpack(&archive, &dest, None, true).unwrap_or_else(|e| panic!("{e}"));
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(read(&dest.join("SKILL.md")), "# Kit\n");
    assert_eq!(read(&dest.join("scripts").join("run.sh")), "echo hi\n");
    assert_eq!(read(&dest.join("docs").join("notes.md")), "notes");
    assert!(dest.join("empty").is_dir());
    assert!(!dest.join("old.txt").exists());
}

#[test]
fn refuses_what_a_bundle_may_not_hold() {
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "symbolic link",
            tar(&[SKILL, ("link", b'2', b"")]),
            "`link` is a link",
        ),
        (
            "hard link",
            tar(&[SKILL, ("hard", b'1', b"")]),
            "`hard` is a link",
        ),
        (
            "FIFO",
            tar(&[SKILL, ("pipe", b'6', b"")]),
            "not a regular file or directory",
        ),
        (
            "pax header",
            tar(&[("pax", b'x', b"30 path=/etc/passwd\n"), SKILL]),
            "not a regular file or directory",
        ),
        (
            "absolute path",
            tar(&[SKILL, ("/etc/passwd", b'0', b"x")]),
            "absolute path",
        ),
        (
            "parent directory",
            tar(&[SKILL, ("../escape", b'0', b"x")]),
            "leaves the directory",
        ),
        (
            "parent directory inside",
            tar(&[SKILL, ("a/../../escape", b'0', b"x")]),
            "leaves the directory",
        ),
        (
            "backslash",
            tar(&[SKILL, ("a\\..\\..\\escape", b'0', b"x")]),
            "`\\`, `:`",
        ),
        (
            "drive letter",
            tar(&[SKILL, ("C:/escape", b'0', b"x")]),
            "`\\`, `:`",
        ),
        (
            "empty component",
            tar(&[SKILL, ("a//b", b'0', b"x")]),
            "empty path component",
        ),
        (
            "no SKILL.md at the root",
            tar(&[("sub/SKILL.md", b'0', b"x")]),
            "no SKILL.md at its root",
        ),
        (
            "SKILL.md as a directory",
            tar(&[("SKILL.md/", b'5', b"")]),
            "no SKILL.md at its root",
        ),
        ("duplicate entry", tar(&[SKILL, SKILL]), "appears twice"),
        (
            "device name",
            tar(&[SKILL, ("CON", b'0', b"x")]),
            "`CON` is a Windows device name",
        ),
        (
            "device name with an extension",
            tar(&[SKILL, ("docs/nul.txt", b'0', b"x")]),
            "`nul.txt` is a Windows device name",
        ),
        (
            "device directory",
            tar(&[SKILL, ("lpt1/", b'5', b"")]),
            "`lpt1` is a Windows device name",
        ),
        (
            "trailing dot",
            tar(&[SKILL, ("notes.", b'0', b"x")]),
            "ends in a dot or a space",
        ),
        (
            "trailing space",
            tar(&[SKILL, ("dir /x.md", b'0', b"x")]),
            "ends in a dot or a space",
        ),
    ];
    for (case, archive, expected) in cases {
        let detail = refusal(&archive);
        assert!(detail.contains(expected), "{case}: {detail}");
    }
}

/// A bundle that passes every check but cannot be written (here a file and a directory
/// of one name) leaves nothing of the skill behind: the job directory matches the
/// refusal.
#[test]
fn a_bundle_that_fails_halfway_leaves_no_partial_skill() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let dest = dir.path().join("skills").join("kit");
    let archive = tar(&[SKILL, ("a", b'0', b"file"), ("a/b", b'0', b"x")]);
    match unpack(&archive, &dest, None, true) {
        Err(BundleError::Invalid(detail)) => {
            assert!(detail.contains("`a/b` cannot be written"), "{detail}");
        }
        other => panic!("not refused: {other:?}"),
    }
    assert!(!dest.exists(), "a partly written skill stayed");
    assert!(dir.path().join("skills").is_dir());
}

#[test]
fn refuses_more_than_4096_files() {
    let names: Vec<String> = (0..MAX_BUNDLE_FILES).map(|i| format!("f{i}")).collect();
    let mut entries = vec![SKILL];
    entries.extend(names.iter().map(|n| (n.as_str(), b'0', &b""[..])));
    let detail = refusal(&tar(&entries));
    assert!(detail.contains("more than 4096 files"), "{detail}");
    // 4096 files in all are fine.
    entries.pop();
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    unpack(&tar(&entries), &dir.path().join("kit"), None, true).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn refuses_bundles_over_64_mib() {
    let mut archive = tar(&[SKILL]);
    archive.resize(
        usize::try_from(MAX_BUNDLE_BYTES).unwrap_or(usize::MAX) + 1,
        0,
    );
    let detail = refusal(&archive);
    assert!(detail.contains("more than the 67108864"), "{detail}");
}

#[test]
fn refuses_damaged_archives() {
    let mut checksum = tar(&[SKILL]);
    checksum[0] = b'X';
    assert!(refusal(&checksum).contains("wrong checksum"));

    let mut magic = tar(&[SKILL]);
    magic[257..262].copy_from_slice(b"pkzip");
    assert!(refusal(&magic).contains("not a POSIX ustar archive"));

    let whole = tar(&[SKILL, ("big", b'0', &[7u8; 2000])]);
    let cut = &whole[..BLOCK * 3];
    assert!(refusal(cut).contains("truncated in entry `big`"));
    let no_end = &whole[..whole.len() - 2 * BLOCK];
    assert!(refusal(no_end).contains("no end-of-archive marker"));

    // Base-256 sizes (beyond 8 GiB) are not accepted.
    let mut size = tar(&[SKILL]);
    size[124] = 0x80;
    set_checksum(&mut size);
    assert!(refusal(&size).contains("invalid size"));
}

/// Windows programs open no path longer than 259 characters without long path support,
/// so no entry may get one; the limit applies to the full path, data directory included.
#[test]
fn refuses_paths_too_long_for_programs() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let dest = dir.path().join("kit");
    let base = dest.as_os_str().to_string_lossy().encode_utf16().count();
    // `<dest>/SKILL.md` exactly fits.
    let max = base + 1 + "SKILL.md".len();
    unpack(&tar(&[SKILL]), &dest, Some(max), true).unwrap_or_else(|e| panic!("{e}"));
    let archive = tar(&[SKILL, ("scripts/run.sh", b'0', b"x")]);
    std::fs::remove_dir_all(&dest).unwrap_or_else(|e| panic!("{e}"));
    match unpack(&archive, &dest, Some(max), true) {
        Err(BundleError::Invalid(detail)) => {
            assert!(detail.contains("`scripts/run.sh`"), "{detail}");
            assert!(detail.contains("long path support"), "{detail}");
        }
        other => panic!("not refused: {other:?}"),
    }
    assert!(!dest.exists());
}

#[test]
fn fetch_failures_are_temporary_or_lasting_by_cause() {
    let reason = |error: BundleError| rejection("skill `kit`", &error).reason;
    assert_eq!(
        reason(DownloadError::NotConnected.into()),
        RejectReason::Capacity
    );
    assert_eq!(
        reason(DownloadError::Transport("reset".into()).into()),
        RejectReason::Capacity
    );
    let refused = |status| DownloadError::Refused {
        status,
        message: "x".into(),
    };
    assert_eq!(reason(refused(503).into()), RejectReason::Capacity);
    assert_eq!(reason(refused(404).into()), RejectReason::InvalidRequest);
    assert_eq!(
        reason(DownloadError::TooLong(3).into()),
        RejectReason::InvalidRequest
    );
    assert_eq!(reason(invalid("bad")), RejectReason::InvalidRequest);
    let full = std::io::Error::from(ErrorKind::StorageFull);
    assert_eq!(
        reason(DownloadError::Io(full).into()),
        RejectReason::DiskFull
    );
    let detail = rejection("skill `kit`", &refused(404).into()).detail;
    assert!(
        detail.starts_with("skill `kit`: cannot fetch the bundle"),
        "{detail}"
    );
}

type Fetched = std::pin::Pin<Box<dyn Future<Output = Result<u64, DownloadError>> + Send>>;

/// Writes `bytes` to the path it is given and counts its calls.
fn fetcher<'a>(bytes: &[u8], calls: &'a AtomicUsize) -> impl FnOnce(PathBuf) -> Fetched + 'a {
    let bytes = bytes.to_vec();
    move |path| {
        calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            tokio::fs::write(&path, &bytes).await?;
            Ok(bytes.len() as u64)
        })
    }
}

#[tokio::test]
async fn the_cache_fetches_once_and_checks_every_use() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let cache = BundleCache::new(dir.path());
    let bundle = tar(&[SKILL]);
    let sha = Sha256Digest::of(&bundle);
    let size = bundle.len() as u64;
    let calls = AtomicUsize::new(0);
    let first = cache
        .get(sha, size, fetcher(&bundle, &calls))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        first,
        dir.path()
            .join(BUNDLES_DIR_NAME)
            .join(format!("{}.tar", sha.to_hex()))
    );
    // Cached: the second use fetches nothing.
    let never = |_path: PathBuf| async { Err(DownloadError::NotConnected) };
    let second = cache
        .get(sha, size, never)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(second, first);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // A damaged copy is fetched again.
    std::fs::write(&first, b"damaged").unwrap_or_else(|e| panic!("{e}"));
    cache
        .get(sha, size, fetcher(&bundle, &calls))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(std::fs::read(&first).ok(), Some(bundle));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn bytes_that_do_not_match_the_digest_are_not_cached() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let cache = BundleCache::new(dir.path());
    let bundle = tar(&[SKILL]);
    let sha = Sha256Digest::of(&bundle);
    let calls = AtomicUsize::new(0);
    let mut other = bundle.clone();
    other[BLOCK] = b'!';
    let result = cache
        .get(sha, bundle.len() as u64, fetcher(&other, &calls))
        .await;
    assert!(
        matches!(&result, Err(BundleError::Invalid(d)) if d.contains("do not match")),
        "{result:?}"
    );
    let short = cache
        .get(sha, bundle.len() as u64, fetcher(&bundle[..BLOCK], &calls))
        .await;
    assert!(
        matches!(&short, Err(BundleError::Invalid(d)) if d.contains("instead of")),
        "{short:?}"
    );
    let failed = cache
        .get(sha, bundle.len() as u64, |_path: PathBuf| async {
            Err(DownloadError::Transport("reset".into()))
        })
        .await;
    assert!(matches!(failed, Err(BundleError::Fetch(_))), "{failed:?}");
    let left: Vec<_> = std::fs::read_dir(dir.path().join(BUNDLES_DIR_NAME))
        .map(|entries| entries.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn pruning_keeps_the_bundles_job_directories_list() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(prune(dir.path()).ok(), Some(0), "no cache yet");
    let cache = dir.path().join(BUNDLES_DIR_NAME);
    let (kept, unused) = (Sha256Digest::of(b"kept"), Sha256Digest::of(b"unused"));
    std::fs::create_dir_all(&cache).unwrap_or_else(|e| panic!("{e}"));
    for name in [
        format!("{}.tar", kept.to_hex()),
        format!("{}.tar", unused.to_hex()),
        format!("{}.part", kept.to_hex()),
    ] {
        std::fs::write(cache.join(name), b"x").unwrap_or_else(|e| panic!("{e}"));
    }
    let job = dir.path().join(JobDir::JOBS_DIR_NAME).join("1-1-1");
    std::fs::create_dir_all(&job).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(
        job.join(BUNDLE_LIST_FILE_NAME),
        format!("{}\n", kept.to_hex()),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    // A job directory without bundles.
    std::fs::create_dir_all(dir.path().join(JobDir::JOBS_DIR_NAME).join("2-1-2"))
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(prune(dir.path()).ok(), Some(2));
    let left: Vec<String> = std::fs::read_dir(&cache)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(left, vec![format!("{}.tar", kept.to_hex())]);
}
