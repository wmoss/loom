//! Bounded, typed worktree changes relative to a session's branch base.
//!
//! The base is a stored name (`main`, `origin/main`) resolved here to the fork
//! point nearest `HEAD` across the local and remote-tracking refs it can name.
//! Git supplies inventories and a no-driver patch. Parsing, bounds, path
//! display, and anchor validation are deterministic and side-effect free.

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{CString, OsStr, OsString};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::time::Instant;
use weaver_api::{
    ChangeAnchorDto, ChangeAnchorInputDto, ChangeBaseDto, ChangeBaseUnavailableReasonDto,
    ChangeContentDto, ChangeContentModeDto, ChangeFileContentDto, ChangeFileDto,
    ChangeFileStatusDto, ChangeHunkDto, ChangeLimitsDto, ChangeLineDto, ChangeLineKindDto,
    ChangePathDto, ChangeScopeDto, ChangeSetDto, ChangeSideDto, ChangeSourceDto, ChangeTotalsDto,
    CommitItemDto, CommitsView, ContentLineDto, HighlightSpanDto,
};
use weaver_core::review::ChangeLineAnchor;

use crate::highlight;

pub const MAX_FILES: usize = 100;
pub const MAX_HUNKS_PER_FILE: usize = 50;
pub const MAX_LINES_PER_FILE: usize = 1_000;
pub const MAX_TOTAL_LINES: usize = 8_000;
pub const MAX_LINE_BYTES: usize = 2_048;
const MAX_INVENTORY_BYTES: usize = 8 * 1024 * 1024;
const MAX_PATCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_UNTRACKED_RENDER_BYTES: u64 = 512 * 1024;
const MAX_IDENTITY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXCLUDE_BYTES: u64 = 256 * 1024;
const MAX_SAFE_CONFIG_BYTES: usize = 4 * 1024;
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);

// --- Review-scope constants (Phase 2 code-review surface) ------------------

/// The empty tree object git special-cases as a root commit's parent.
const EMPTY_TREE_OID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// Cap for one on-demand content read: above it a file reports `Oversize`
/// cleanly instead of exhausting memory.
pub const MAX_CONTENT_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Above this many lines a file side is not served line-wise at all.
pub const MAX_CONTENT_FILE_LINES: usize = 100_000;
/// One content expansion request serves at most this many lines.
pub const MAX_CONTENT_RANGE_LINES: u32 = 500;
/// An anchor may span at most this many lines (bounded stored anchor).
pub const MAX_ANCHOR_RANGE_LINES: u32 = 200;
/// Branch-commit listings: bounded, with an exact `total_count` alongside.
pub const MAX_COMMIT_LIMIT: u32 = 500;
pub const DEFAULT_COMMIT_LIMIT: u32 = 100;
/// Per-file budget for the full diff of one previously truncated file.
const FULL_DIFF_HUNKS: usize = 200;
const FULL_DIFF_LINES: usize = 10_000;
/// Files whose whole diff adds+deletes more than this many lines are
/// flagged `generated` so the UI starts them collapsed.
const GENERATED_LINE_CEILING: u32 = 500;

/// The initial per-file render budget for `sessions.changes`.
const INITIAL_BUDGET: RenderBudget = RenderBudget {
    max_hunks: MAX_HUNKS_PER_FILE,
    max_lines_per_file: MAX_LINES_PER_FILE,
};
/// The relaxed budget for one file's full diff, loaded on demand.
const FULL_FILE_BUDGET: RenderBudget = RenderBudget {
    max_hunks: FULL_DIFF_HUNKS,
    max_lines_per_file: FULL_DIFF_LINES,
};

/// Per-file hunk/line ceilings for one patch render pass.
#[derive(Clone, Copy)]
struct RenderBudget {
    max_hunks: usize,
    max_lines_per_file: usize,
}

#[derive(Debug)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
    timed_out: bool,
}

#[derive(Debug)]
struct RawFile {
    status: ChangeFileStatusDto,
    path: Vec<u8>,
    old_path: Option<Vec<u8>>,
    gitlink: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct NumStat {
    additions: Option<u32>,
    deletions: Option<u32>,
}

struct GitBoundary {
    common_dir: tempfile::TempDir,
    work_tree: PathBuf,
    git_dir: PathBuf,
    object_dir: PathBuf,
    index_path: PathBuf,
}

struct GitProcessGroup {
    child: Option<tokio::process::Child>,
    pgid: Option<i32>,
}

impl GitProcessGroup {
    fn new(child: tokio::process::Child) -> Self {
        let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
        Self {
            child: Some(child),
            pgid,
        }
    }

    fn child(&mut self) -> &mut tokio::process::Child {
        self.child.as_mut().expect("Git child is present")
    }

    fn kill(&self) {
        if let Some(pgid) = self.pgid {
            // SAFETY: Git was spawned with process_group(0), so its pid is the
            // pgid and a negative target kills Git plus any helper descendants.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }

    async fn kill_and_reap(&mut self) {
        self.kill();
        if let Some(child) = self.child.as_mut() {
            let _ = tokio::time::timeout(GIT_CLEANUP_TIMEOUT, child.wait()).await;
        }
        self.disarm();
    }

    fn disarm(&mut self) {
        self.pgid = None;
        self.child = None;
    }
}

impl Drop for GitProcessGroup {
    fn drop(&mut self) {
        self.kill();
        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(GIT_CLEANUP_TIMEOUT, child.wait()).await;
            });
        }
    }
}

fn hardened_git(work_dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(work_dir)
        .args([
            "-c",
            "color.ui=false",
            "-c",
            "diff.autoRefreshIndex=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
            "-c",
            "diff.submodule=short",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_REPLACE_REF_BASE")
        .env_remove("GIT_NAMESPACE")
        .env_remove("GIT_SHALLOW_FILE")
        .env_remove("GIT_GRAFT_FILE")
        .env_remove("GIT_CEILING_DIRECTORIES")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_DIFF_OPTS")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    command
}

impl GitBoundary {
    fn command(&self) -> Command {
        let mut command = hardened_git(&self.work_tree);
        command
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_COMMON_DIR", self.common_dir.path())
            .env("GIT_WORK_TREE", &self.work_tree)
            .env("GIT_OBJECT_DIRECTORY", &self.object_dir)
            .env("GIT_INDEX_FILE", &self.index_path);
        command
    }
}

async fn capture_git_status(
    mut command: Command,
    label: &str,
    retain: usize,
) -> Result<(Capture, bool)> {
    let mut child = command
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning git {label}"))?;
    let stdout = child.stdout.take().context("capturing git stdout")?;
    let mut group = GitProcessGroup::new(child);
    let mut reader = BufReader::new(stdout);
    let mut bytes = Vec::with_capacity(retain.min(64 * 1024));
    let mut chunk = vec![0_u8; 32 * 1024];
    let deadline = Instant::now() + GIT_COMMAND_TIMEOUT;
    let result = tokio::time::timeout_at(deadline, async {
        loop {
            let read = reader.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            let room = retain.saturating_sub(bytes.len());
            bytes.extend_from_slice(&chunk[..read.min(room)]);
            if read > room {
                return Ok::<_, anyhow::Error>(None);
            }
        }
        let status = group.child().wait().await?;
        Ok::<_, anyhow::Error>(Some(status.success()))
    })
    .await;
    let timed_out = result.is_err();
    match result {
        Ok(Ok(Some(success))) => {
            group.disarm();
            Ok((
                Capture {
                    bytes,
                    truncated: false,
                    timed_out: false,
                },
                success,
            ))
        }
        Ok(Ok(None)) | Err(_) => {
            group.kill_and_reap().await;
            Ok((
                Capture {
                    bytes,
                    truncated: true,
                    timed_out,
                },
                false,
            ))
        }
        Ok(Err(error)) => {
            group.kill_and_reap().await;
            Err(error)
        }
    }
}

async fn capture_git(boundary: &GitBoundary, args: &[&str], retain: usize) -> Result<Capture> {
    let mut command = boundary.command();
    command.args(args);
    let (capture, success) = capture_git_status(command, &args.join(" "), retain).await?;
    if !success && !capture.truncated {
        bail!("git {} failed", args.join(" "));
    }
    Ok(capture)
}

async fn capture_diff(boundary: &GitBoundary, args: &[&str], retain: usize) -> Result<Capture> {
    let mut full = vec![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--ignore-submodules=dirty",
        "--submodule=short",
    ];
    full.extend_from_slice(args);
    capture_git(boundary, &full, retain).await
}

async fn bootstrap_text(work_dir: &Path, args: &[&str]) -> Result<Option<String>> {
    let mut command = hardened_git(work_dir);
    command.args(args);
    let (capture, success) = capture_git_status(command, &args.join(" "), 4 * 1024).await?;
    if capture.timed_out {
        bail!("git {} exceeded its deadline", args.join(" "));
    }
    if capture.truncated {
        bail!("git identity output exceeded its bound");
    }
    if !success {
        return Ok(None);
    }
    let value = String::from_utf8(capture.bytes).context("git identity was not UTF-8")?;
    let value = value.trim().to_string();
    Ok((!value.is_empty()).then_some(value))
}

fn git_bool(value: &str) -> Option<&'static str> {
    match value {
        "" | "1" | "yes" | "on" | "true" => Some("true"),
        "0" | "no" | "off" | "false" => Some("false"),
        _ => None,
    }
}

async fn bootstrap_safe_config(work_dir: &Path) -> Result<String> {
    let mut config_command = hardened_git(work_dir);
    config_command.args([
        "config",
        "--includes",
        "--null",
        "--get-regexp",
        r"^core\.(filemode|ignorecase|symlinks|precomposeunicode|autocrlf|eol|safecrlf)$",
    ]);
    let (capture, success) = capture_git_status(
        config_command,
        "config --get-regexp core",
        MAX_SAFE_CONFIG_BYTES,
    )
    .await?;
    if capture.timed_out || capture.truncated || (!success && !capture.bytes.is_empty()) {
        bail!("safe Git configuration could not be bounded");
    }
    let mut values = BTreeMap::new();
    for record in nul_records(&capture.bytes) {
        let record = std::str::from_utf8(record).context("safe Git configuration was not UTF-8")?;
        let (key, value) = record
            .split_once('\n')
            .context("safe Git configuration record was malformed")?;
        let key = key.to_ascii_lowercase();
        let value = value.to_ascii_lowercase();
        let normalized = match key.as_str() {
            "core.filemode" | "core.ignorecase" | "core.symlinks" | "core.precomposeunicode" => {
                git_bool(&value)
            }
            "core.autocrlf" if value == "input" => Some("input"),
            "core.autocrlf" => git_bool(&value),
            "core.eol" if matches!(value.as_str(), "lf" | "crlf" | "native") => {
                Some(value.as_str())
            }
            "core.safecrlf" if value == "warn" => Some("warn"),
            "core.safecrlf" => git_bool(&value),
            _ => None,
        }
        .with_context(|| format!("invalid safe Git configuration {key}"))?;
        values.insert(key, normalized.to_string());
    }
    let mut config = String::new();
    for (key, value) in values {
        config.push_str(key.strip_prefix("core.").expect("validated core key"));
        config.push_str(" = ");
        config.push_str(&value);
        config.push('\n');
    }
    Ok(config)
}

fn absolute_git_path(work_tree: &Path, path: String) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        work_tree.join(path)
    }
}

impl GitBoundary {
    async fn load(work_dir: &Path) -> Result<Self> {
        let work_tree = std::fs::canonicalize(work_dir).context("resolving Git worktree")?;
        let git_dir = bootstrap_text(&work_tree, &["rev-parse", "--absolute-git-dir"])
            .await?
            .map(PathBuf::from)
            .context("Git directory is unavailable")?;
        let git_dir = std::fs::canonicalize(git_dir).context("resolving Git directory")?;
        let real_common = bootstrap_text(&work_tree, &["rev-parse", "--git-common-dir"])
            .await?
            .map(|path| absolute_git_path(&work_tree, path))
            .context("Git common directory is unavailable")?;
        let real_common =
            std::fs::canonicalize(real_common).context("resolving Git common directory")?;
        let object_dir = bootstrap_text(&work_tree, &["rev-parse", "--git-path", "objects"])
            .await?
            .map(|path| absolute_git_path(&work_tree, path))
            .context("Git object directory is unavailable")?;
        let object_dir =
            std::fs::canonicalize(object_dir).context("resolving Git object directory")?;
        let index_path = bootstrap_text(&work_tree, &["rev-parse", "--git-path", "index"])
            .await?
            .map(|path| absolute_git_path(&work_tree, path))
            .context("Git index path is unavailable")?;
        let index_path = match std::fs::canonicalize(&index_path) {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let parent = index_path.parent().context("Git index has no parent")?;
                std::fs::canonicalize(parent)
                    .context("resolving Git index parent")?
                    .join(
                        index_path
                            .file_name()
                            .context("Git index has no file name")?,
                    )
            }
            Err(error) => return Err(error).context("resolving Git index"),
        };
        let object_format =
            bootstrap_text(&work_tree, &["rev-parse", "--show-object-format=storage"])
                .await?
                .context("Git object format is unavailable")?;
        let mut config = match object_format.as_str() {
            "sha1" => "[core]\nrepositoryformatversion = 0\nbare = false\n".to_string(),
            "sha256" => "[core]\nrepositoryformatversion = 1\nbare = false\n".to_string(),
            format => bail!("unsupported Git object format {format}"),
        };
        config.push_str(&bootstrap_safe_config(&work_tree).await?);
        if object_format == "sha256" {
            config.push_str("[extensions]\nobjectFormat = sha256\n");
        }
        let common_dir = tempfile::tempdir().context("creating bounded Git common directory")?;
        let info_dir = common_dir.path().join("info");
        std::fs::create_dir(&info_dir).context("creating bounded Git info directory")?;
        std::fs::create_dir_all(common_dir.path().join("refs/heads"))
            .context("creating bounded Git heads directory")?;
        std::fs::create_dir(common_dir.path().join("refs/tags"))
            .context("creating bounded Git tags directory")?;
        std::fs::write(common_dir.path().join("config"), config)
            .context("writing bounded Git configuration")?;
        std::fs::write(info_dir.join("attributes"), b"* !filter !diff\n")
            .context("writing bounded Git attributes")?;
        match safe_file(&real_common, b"info/exclude")? {
            Some((file, initial)) => {
                if initial.len() > MAX_EXCLUDE_BYTES {
                    bail!("Git info/exclude exceeded its safe read bound");
                }
                let mut file = tokio::fs::File::from_std(file);
                let mut bytes = vec![0_u8; initial.len() as usize];
                file.read_exact(&mut bytes).await?;
                let mut extra = [0_u8; 1];
                if file.read(&mut extra).await? != 0
                    || !same_metadata(&initial, &file.metadata().await?)
                {
                    bail!("Git info/exclude changed while being read");
                }
                std::fs::write(info_dir.join("exclude"), bytes)
                    .context("copying bounded Git excludes")?;
            }
            None if real_common.join("info/exclude").try_exists()? => {
                bail!("Git info/exclude is not a safe regular file");
            }
            None => {}
        }
        Ok(Self {
            common_dir,
            work_tree,
            git_dir,
            object_dir,
            index_path,
        })
    }
}

fn hash_record(hasher: &mut Sha256, tag: &[u8], bytes: &[u8]) {
    hasher.update(b"weaver-change-record-v1");
    hasher.update((tag.len() as u64).to_be_bytes());
    hasher.update(tag);
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn path_dto(raw: &[u8]) -> ChangePathDto {
    let mut display = String::new();
    for byte in raw {
        match byte {
            b' '..=b'~' if *byte != b'\\' => display.push(*byte as char),
            b'\\' => display.push_str("\\\\"),
            _ => display.push_str(&format!("\\x{byte:02x}")),
        }
    }
    ChangePathDto {
        bytes: URL_SAFE_NO_PAD.encode(raw),
        display,
    }
}

fn decode_path(path: &ChangePathDto) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(&path.bytes)
        .context("change path identity is not valid base64url")
}

fn validate_path(raw: &[u8]) -> Result<()> {
    if raw.is_empty() || raw.contains(&0) {
        bail!("change path is empty or contains NUL");
    }
    let relative = Path::new(OsStr::from_bytes(raw));
    if relative.is_absolute()
        || relative.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        bail!("change path escapes the worktree");
    }
    Ok(())
}

fn safe_file(work_dir: &Path, raw: &[u8]) -> Result<Option<(std::fs::File, std::fs::Metadata)>> {
    validate_path(raw)?;
    let mut directory = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(work_dir)
    {
        Ok(root) => root,
        Err(_) => return Ok(None),
    };
    let mut components = Path::new(OsStr::from_bytes(raw))
        .components()
        .filter_map(|part| match part {
            Component::Normal(value) => Some(value),
            _ => None,
        })
        .peekable();
    while let Some(component) = components.next() {
        let component = CString::new(component.as_bytes())?;
        let leaf = components.peek().is_none();
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | if leaf {
                libc::O_NONBLOCK
            } else {
                libc::O_DIRECTORY
            };
        // SAFETY: the owned directory descriptor and CString remain valid.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), component.as_ptr(), flags) };
        if fd < 0 {
            return Ok(None);
        }
        // SAFETY: a successful openat returns a new owned descriptor.
        let opened = unsafe { std::fs::File::from_raw_fd(fd) };
        if leaf {
            let metadata = opened.metadata()?;
            return Ok(metadata.is_file().then_some((opened, metadata)));
        }
        directory = opened;
    }
    Ok(None)
}

fn metadata_identity(metadata: &std::fs::Metadata) -> Vec<u8> {
    let fields = [
        metadata.dev(),
        metadata.ino(),
        metadata.mode() as u64,
        metadata.len(),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
        metadata.ctime() as u64,
        metadata.ctime_nsec() as u64,
    ];
    fields
        .iter()
        .flat_map(|field| field.to_be_bytes())
        .collect()
}

fn same_metadata(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    metadata_identity(left) == metadata_identity(right)
}

fn nul_records(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|item| !item.is_empty())
}

fn parse_raw_files(bytes: &[u8]) -> Vec<RawFile> {
    let mut records = nul_records(bytes);
    let mut files = Vec::new();
    while let Some(header) = records.next() {
        let Some(code) = header.rsplit(|byte| *byte == b' ').next() else {
            continue;
        };
        let letter = code.first().copied().unwrap_or(b'M');
        let Some(first_path) = records.next() else {
            break;
        };
        let (old_path, path) = if matches!(letter, b'R' | b'C') {
            let Some(new_path) = records.next() else {
                break;
            };
            (Some(first_path.to_vec()), new_path.to_vec())
        } else {
            (None, first_path.to_vec())
        };
        let status = match letter {
            b'A' => ChangeFileStatusDto::Added,
            b'D' => ChangeFileStatusDto::Deleted,
            b'R' => ChangeFileStatusDto::Renamed,
            b'C' => ChangeFileStatusDto::Copied,
            b'T' => ChangeFileStatusDto::TypeChanged,
            _ => ChangeFileStatusDto::Modified,
        };
        let gitlink = header
            .split(|byte| *byte == b' ')
            .nth(1)
            .is_some_and(|mode| mode == b"160000");
        files.push(RawFile {
            status,
            path,
            old_path,
            gitlink,
        });
    }
    files
}

fn parse_numstat(bytes: &[u8]) -> BTreeMap<Vec<u8>, NumStat> {
    let mut records = bytes.split(|byte| *byte == 0);
    let mut result = BTreeMap::new();
    while let Some(record) = records.next() {
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(3, |byte| *byte == b'\t');
        let added = fields.next().unwrap_or_default();
        let deleted = fields.next().unwrap_or_default();
        let mut path = fields.next().unwrap_or_default();
        if path.is_empty() {
            // Rename/copy under `-z`: the following two records are old/new.
            let _old = records.next();
            path = records.next().unwrap_or_default();
        }
        result.insert(
            path.to_vec(),
            NumStat {
                additions: std::str::from_utf8(added).ok().and_then(|v| v.parse().ok()),
                deletions: std::str::from_utf8(deleted)
                    .ok()
                    .and_then(|v| v.parse().ok()),
            },
        );
    }
    result
}

fn source_paths(bytes: &[u8]) -> BTreeSet<Vec<u8>> {
    nul_records(bytes).map(ToOwned::to_owned).collect()
}

fn sanitize_text(value: &str, limit: usize) -> (String, bool) {
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch == '\t' || !ch.is_control() {
                ch
            } else {
                '\u{fffd}'
            }
        })
        .collect();
    if cleaned.len() <= limit {
        return (cleaned, false);
    }
    let mut end = limit;
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}…", &cleaned[..end]), true)
}

fn parse_range(value: &str) -> Option<(u32, u32)> {
    let value = value.trim_start_matches(['-', '+']);
    let mut parts = value.splitn(2, ',');
    let start = parts.next()?.parse().ok()?;
    let count = parts.next().and_then(|part| part.parse().ok()).unwrap_or(1);
    Some((start, count))
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let mut ranges = rest[..end].split_whitespace();
    let (old_start, _) = parse_range(ranges.next()?)?;
    let (new_start, _) = parse_range(ranges.next()?)?;
    Some((old_start, new_start))
}

fn patch_sections(patch: &[u8]) -> VecDeque<&[u8]> {
    let marker = b"diff --git ";
    let mut starts = Vec::new();
    let mut offset = 0;
    while let Some(index) = patch[offset..]
        .windows(marker.len())
        .position(|window| window == marker)
    {
        let start = offset + index;
        if start == 0 || patch[start - 1] == b'\n' {
            starts.push(start);
        }
        offset = start + marker.len();
    }
    let mut sections = VecDeque::new();
    for (index, start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(patch.len());
        sections.push_back(&patch[*start..end]);
    }
    sections
}

fn parse_hunks(
    section: &[u8],
    remaining_total: &mut usize,
    budget: RenderBudget,
) -> (ChangeContentDto, Vec<ChangeHunkDto>, bool) {
    let text = String::from_utf8_lossy(section);
    if text.contains("\nBinary files ") || text.contains("\nGIT binary patch") {
        return (ChangeContentDto::Binary, Vec::new(), false);
    }
    let mut hunks = Vec::new();
    let mut current: Option<ChangeHunkDto> = None;
    let mut old_line = 0;
    let mut new_line = 0;
    let mut file_lines = 0;
    let mut truncated = false;
    for line in text.lines() {
        if let Some((old_start, new_start)) = parse_hunk_header(line) {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }
            if hunks.len() >= budget.max_hunks {
                truncated = true;
                break;
            }
            old_line = old_start;
            new_line = new_start;
            let (header, cut) = sanitize_text(line, MAX_LINE_BYTES);
            truncated |= cut;
            current = Some(ChangeHunkDto {
                header,
                lines: Vec::new(),
                truncated: false,
            });
            continue;
        }
        let Some(hunk) = current.as_mut() else {
            continue;
        };
        if line == "\\ No newline at end of file" {
            continue;
        }
        let Some(prefix) = line.as_bytes().first().copied() else {
            continue;
        };
        let (kind, old, new) = match prefix {
            b'+' => {
                let current_new = new_line;
                new_line += 1;
                (ChangeLineKindDto::Addition, None, Some(current_new))
            }
            b'-' => {
                let current_old = old_line;
                old_line += 1;
                (ChangeLineKindDto::Deletion, Some(current_old), None)
            }
            b' ' => {
                let current_old = old_line;
                let current_new = new_line;
                old_line += 1;
                new_line += 1;
                (
                    ChangeLineKindDto::Context,
                    Some(current_old),
                    Some(current_new),
                )
            }
            _ => continue,
        };
        if file_lines >= budget.max_lines_per_file || *remaining_total == 0 {
            hunk.truncated = true;
            truncated = true;
            break;
        }
        let body = line.get(1..).unwrap_or_default();
        let (text, cut) = sanitize_text(body, MAX_LINE_BYTES);
        hunk.truncated |= cut;
        truncated |= cut;
        hunk.lines.push(ChangeLineDto {
            kind,
            old_line: old,
            new_line: new,
            text,
            text_truncated: cut,
            tokens: None,
            changed_spans: Vec::new(),
        });
        file_lines += 1;
        *remaining_total -= 1;
    }
    if let Some(hunk) = current {
        hunks.push(hunk);
    }
    (ChangeContentDto::Text, hunks, truncated)
}

enum HashPathResult {
    Complete(Option<u32>),
    Incomplete,
}

async fn hash_path(
    work_dir: &Path,
    raw: &[u8],
    hasher: &mut Sha256,
    remaining: &mut u64,
) -> Result<HashPathResult> {
    hash_record(hasher, b"path", raw);
    match safe_file(work_dir, raw)? {
        None => Ok(HashPathResult::Incomplete),
        Some((file, initial)) => {
            if initial.len() > *remaining {
                return Ok(HashPathResult::Incomplete);
            }
            *remaining -= initial.len();
            hash_record(hasher, b"kind", b"file");
            hash_record(hasher, b"file-stat", &metadata_identity(&initial));
            hash_record(hasher, b"content-length", &initial.len().to_be_bytes());

            let mut file = tokio::fs::File::from_std(file);
            let mut chunk = [0_u8; 32 * 1024];
            let mut left = initial.len();
            let mut lines = 0_u64;
            let mut last = 0_u8;
            let mut binary = false;
            while left > 0 {
                let wanted = left.min(chunk.len() as u64) as usize;
                if file.read_exact(&mut chunk[..wanted]).await.is_err() {
                    return Ok(HashPathResult::Incomplete);
                }
                hash_record(hasher, b"file-chunk", &chunk[..wanted]);
                lines += chunk[..wanted]
                    .iter()
                    .filter(|byte| **byte == b'\n')
                    .count() as u64;
                binary |= chunk[..wanted].contains(&0);
                last = chunk[wanted - 1];
                left -= wanted as u64;
            }
            let mut extra = [0_u8; 1];
            if file.read(&mut extra).await? != 0 {
                return Ok(HashPathResult::Incomplete);
            }
            let final_metadata = file.metadata().await?;
            if !same_metadata(&initial, &final_metadata) {
                return Ok(HashPathResult::Incomplete);
            }
            if initial.len() > 0 && last != b'\n' {
                lines += 1;
            }
            Ok(HashPathResult::Complete(
                (!binary).then_some(lines.min(u32::MAX as u64) as u32),
            ))
        }
    }
}

async fn untracked_file(
    work_dir: &Path,
    raw: &[u8],
    sources: Vec<ChangeSourceDto>,
    remaining_total: &mut usize,
) -> Result<ChangeFileDto> {
    let mut file = ChangeFileDto {
        status: ChangeFileStatusDto::Untracked,
        path: path_dto(raw),
        old_path: None,
        sources,
        additions: None,
        deletions: None,
        content: ChangeContentDto::Unsupported,
        hunks: Vec::new(),
        truncated: false,
        old_line_count: 0,
        new_line_count: 0,
        language: None,
        generated: false,
    };
    let (handle, metadata) = match safe_file(work_dir, raw)? {
        Some(file) => file,
        None => return Ok(file),
    };
    if metadata.len() > MAX_UNTRACKED_RENDER_BYTES {
        file.content = ChangeContentDto::Oversize;
        file.truncated = true;
        return Ok(file);
    }
    let mut handle = tokio::fs::File::from_std(handle);
    let mut bytes = vec![0_u8; metadata.len() as usize];
    if handle.read_exact(&mut bytes).await.is_err() {
        file.truncated = true;
        return Ok(file);
    }
    let mut extra = [0_u8; 1];
    if handle.read(&mut extra).await? != 0 || !same_metadata(&metadata, &handle.metadata().await?) {
        file.truncated = true;
        return Ok(file);
    }
    if bytes.contains(&0) {
        file.content = ChangeContentDto::Binary;
        return Ok(file);
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    file.additions = Some(lines.len().min(u32::MAX as usize) as u32);
    let mut rendered = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index >= MAX_LINES_PER_FILE || *remaining_total == 0 {
            file.truncated = true;
            break;
        }
        let (text, cut) = sanitize_text(line, MAX_LINE_BYTES);
        file.truncated |= cut;
        rendered.push(ChangeLineDto {
            kind: ChangeLineKindDto::Addition,
            old_line: None,
            new_line: Some((index + 1) as u32),
            text,
            text_truncated: cut,
            tokens: None,
            changed_spans: Vec::new(),
        });
        *remaining_total -= 1;
    }
    file.content = ChangeContentDto::Text;
    if !rendered.is_empty() {
        file.hunks.push(ChangeHunkDto {
            header: format!("@@ -0,0 +1,{} @@", lines.len()),
            lines: rendered,
            truncated: file.truncated,
        });
    }
    Ok(file)
}

async fn hash_index(path: &Path, hasher: &mut Sha256) -> Result<bool> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            hash_record(hasher, b"index-state", b"absent");
            return Ok(true);
        }
        Err(_) => return Ok(false),
    };
    let initial = file.metadata()?;
    if !initial.is_file() || initial.len() > MAX_INDEX_BYTES {
        return Ok(false);
    }
    let mut file = tokio::fs::File::from_std(file);
    let mut bytes = vec![0_u8; initial.len() as usize];
    if file.read_exact(&mut bytes).await.is_err() {
        return Ok(false);
    }
    let mut extra = [0_u8; 1];
    if file.read(&mut extra).await? != 0 || !same_metadata(&initial, &file.metadata().await?) {
        return Ok(false);
    }
    hash_record(hasher, b"index-stat", &metadata_identity(&initial));
    hash_record(hasher, b"index-bytes", &bytes);
    Ok(true)
}

struct StateCapture {
    final_raw: Capture,
    numstat: Capture,
    committed: Capture,
    staged: Capture,
    unstaged: Capture,
    untracked_paths: Vec<Vec<u8>>,
    untracked_additions: u32,
    identity: Option<[u8; 32]>,
}

async fn capture_state(
    boundary: &GitBoundary,
    base_reference: &str,
    base_oid: &str,
    head_oid: &str,
) -> Result<StateCapture> {
    macro_rules! diff {
        ($args:expr) => {
            async { capture_diff(boundary, $args, MAX_INVENTORY_BYTES).await }
        };
    }
    let (final_raw, numstat, committed, staged, unstaged, untracked) = tokio::try_join!(
        diff!(&[
            "--raw",
            "--full-index",
            "--find-renames",
            "-z",
            base_oid,
            "--"
        ]),
        diff!(&["--numstat", "--find-renames", "-z", base_oid, "--"]),
        diff!(&[
            "--name-only",
            "--find-renames",
            "-z",
            base_oid,
            head_oid,
            "--"
        ]),
        diff!(&[
            "--cached",
            "--name-only",
            "--find-renames",
            "-z",
            head_oid,
            "--"
        ]),
        diff!(&["--name-only", "--find-renames", "-z", "--"]),
        capture_git(
            boundary,
            &["ls-files", "--others", "--exclude-standard", "-z", "--"],
            MAX_INVENTORY_BYTES,
        ),
    )?;
    let truncated = [
        &final_raw, &numstat, &committed, &staged, &unstaged, &untracked,
    ]
    .iter()
    .any(|capture| capture.truncated);
    let untracked_paths: Vec<Vec<u8>> = nul_records(&untracked.bytes)
        .map(ToOwned::to_owned)
        .collect();
    let mut untracked_additions = 0;
    let mut identity = None;
    if !truncated {
        let mut hasher = Sha256::new();
        hash_record(&mut hasher, b"schema", b"changes-state-v2");
        hash_record(&mut hasher, b"base-reference", base_reference.as_bytes());
        hash_record(&mut hasher, b"base-oid", base_oid.as_bytes());
        hash_record(&mut hasher, b"head-oid", head_oid.as_bytes());
        for (tag, capture) in [
            (b"final-raw".as_slice(), &final_raw),
            (b"numstat".as_slice(), &numstat),
            (b"committed".as_slice(), &committed),
            (b"staged".as_slice(), &staged),
            (b"unstaged".as_slice(), &unstaged),
            (b"untracked".as_slice(), &untracked),
        ] {
            hash_record(&mut hasher, tag, &capture.bytes);
        }
        let mut complete = hash_index(&boundary.index_path, &mut hasher).await?;
        let mut remaining = MAX_IDENTITY_BYTES;
        let raw_files = parse_raw_files(&final_raw.bytes);
        for file in raw_files
            .iter()
            .filter(|file| file.status != ChangeFileStatusDto::Deleted && !file.gitlink)
        {
            match hash_path(&boundary.work_tree, &file.path, &mut hasher, &mut remaining).await? {
                HashPathResult::Complete(_) => {}
                HashPathResult::Incomplete => complete = false,
            }
        }
        for path in &untracked_paths {
            match hash_path(&boundary.work_tree, path, &mut hasher, &mut remaining).await? {
                HashPathResult::Complete(Some(lines)) => {
                    untracked_additions += lines;
                }
                HashPathResult::Complete(None) => {}
                HashPathResult::Incomplete => complete = false,
            }
        }
        if complete {
            identity = Some(hasher.finalize().into());
        }
    }
    Ok(StateCapture {
        final_raw,
        numstat,
        committed,
        staged,
        unstaged,
        untracked_paths,
        untracked_additions,
        identity,
    })
}

fn limits() -> ChangeLimitsDto {
    ChangeLimitsDto {
        max_files: MAX_FILES as u32,
        max_hunks_per_file: MAX_HUNKS_PER_FILE as u32,
        max_lines_per_file: MAX_LINES_PER_FILE as u32,
        max_total_lines: MAX_TOTAL_LINES as u32,
        max_line_bytes: MAX_LINE_BYTES as u32,
    }
}

/// Full ref paths a stored base name can legitimately name, most likely first.
///
/// A session's `base_branch` is stored the way a person names it — `origin/main`
/// whenever the launch base resolved against a remote (the common case for a
/// cloned repo), plain `main` for a local-only checkout — so resolving it as a
/// local head alone leaves every remote-tracking base unresolvable. A name that
/// is already fully qualified is taken as-is.
fn base_ref_candidates(base_reference: &str) -> Vec<String> {
    if base_reference.starts_with("refs/") {
        return vec![base_reference.to_string()];
    }
    let mut candidates = vec![
        // The base as a local branch, and as an already remote-qualified name.
        format!("refs/heads/{base_reference}"),
        format!("refs/remotes/{base_reference}"),
    ];
    if !base_reference.starts_with("origin/") {
        // Plus origin's counterpart of a branch name — the ref a branch that has
        // been rebased since it forked usually really sits on.
        candidates.push(format!("refs/remotes/origin/{base_reference}"));
    }
    candidates
}

/// Strip the ref namespace for display: `refs/remotes/origin/main` → `origin/main`.
fn short_ref(reference: &str) -> String {
    ["refs/heads/", "refs/remotes/"]
        .iter()
        .find_map(|prefix| reference.strip_prefix(prefix))
        .unwrap_or(reference)
        .to_string()
}

/// The fork point a change set is taken from, plus the ref state it was derived
/// from so a concurrent ref move is caught by the stability re-read.
#[derive(Debug, PartialEq, Eq)]
struct ResolvedBase {
    /// Display form of the ref the merge-base came from.
    reference: String,
    /// Every candidate ref that resolved, with its tip.
    tips: Vec<(String, String)>,
    /// Merge-base of `HEAD` with the chosen ref.
    oid: String,
}

/// Does `ancestor` reach `descendant`? (`--is-ancestor` answers by exit status.)
async fn is_ancestor(work_dir: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let mut command = hardened_git(work_dir);
    command.args(["merge-base", "--is-ancestor", ancestor, descendant]);
    let (capture, success) =
        capture_git_status(command, "merge-base --is-ancestor", 4 * 1024).await?;
    if capture.timed_out {
        bail!("git merge-base --is-ancestor exceeded its deadline");
    }
    Ok(success)
}

/// Resolve the base name to a fork point without fetching or moving Git state.
///
/// Every candidate ref that exists is merge-based against `HEAD`, and the fork
/// point *nearest* `HEAD` wins. A weaver branch forks from the local base but is
/// then usually rebased onto the remote one, so the local ref goes stale as soon
/// as nobody checks it out to pull; diffing from the stale ref would replay every
/// intervening upstream commit as this branch's own work.
async fn resolve_base(
    work_dir: &Path,
    base_reference: &str,
    head_oid: &str,
) -> Result<std::result::Result<ResolvedBase, ChangeBaseUnavailableReasonDto>> {
    let mut tips = Vec::new();
    for candidate in base_ref_candidates(base_reference) {
        let spec = format!("{candidate}^{{commit}}");
        if let Some(tip) = bootstrap_text(work_dir, &["rev-parse", "--verify", &spec]).await? {
            tips.push((candidate, tip));
        }
    }
    if tips.is_empty() {
        return Ok(Err(ChangeBaseUnavailableReasonDto::MissingBase));
    }
    let mut best: Option<(String, String)> = None;
    for (candidate, tip) in &tips {
        let Some(merge_base) = bootstrap_text(work_dir, &["merge-base", head_oid, tip]).await?
        else {
            continue; // Unrelated history on this candidate; another may still reach HEAD.
        };
        let nearer = match &best {
            None => true,
            Some((_, previous)) => is_ancestor(work_dir, previous, &merge_base).await?,
        };
        if nearer {
            best = Some((short_ref(candidate), merge_base));
        }
    }
    let Some((reference, oid)) = best else {
        return Ok(Err(ChangeBaseUnavailableReasonDto::NoMergeBase));
    };
    Ok(Ok(ResolvedBase {
        reference,
        tips,
        oid,
    }))
}

fn unavailable(
    reference: &str,
    reason: ChangeBaseUnavailableReasonDto,
    head_oid: Option<String>,
    scope: &ChangeScopeDto,
) -> ChangeSetDto {
    ChangeSetDto {
        version: None,
        base: ChangeBaseDto::Unavailable {
            reference: reference.to_string(),
            reason,
        },
        head_oid,
        totals: ChangeTotalsDto::default(),
        files: Vec::new(),
        truncated: false,
        limits: limits(),
        scope: scope.clone(),
        snapshot_id: None,
    }
}

// --- Scoped file-content reads ----------------------------------------------

/// A bounded read of one file side: the bytes retained (up to
/// [`MAX_CONTENT_FILE_BYTES`]) and whether more existed past the cap.
struct CappedRead {
    bytes: Vec<u8>,
    truncated: bool,
}

/// Where one side of a scoped change is read from.
#[derive(Clone)]
enum SideSource {
    /// A git blob, addressed as `rev:path` (the index as `:0:path`).
    Blob(String),
    /// The working tree.
    Worktree,
    /// The side does not exist in this scope (e.g. no merge-base).
    Missing,
}

/// One side of a changed file: its exact line count and, when it can be done
/// correctly, the full-file highlight table.
struct SideText {
    line_count: u32,
    tokens: Option<Arc<highlight::LineTokens>>,
}

/// The endpoints one scope reads file content from, plus the rev args that
/// reproduce the scope's diff for a single path.
struct ScopeSides {
    old: SideSource,
    new: SideSource,
    /// `Some(full sha)` when the scope pins an immutable commit.
    commit: Option<String>,
    /// Rev args for `git diff` (`[]` = index vs worktree).
    diff_revs: Vec<String>,
}

/// Read a git blob addressed `rev:path` through the hardened boundary. The
/// path travels as one raw argv entry, so any non-NUL byte is safe.
async fn read_blob_bytes(
    boundary: &GitBoundary,
    rev: &str,
    path: &[u8],
) -> Result<Option<CappedRead>> {
    let mut spec = OsString::from(format!("{rev}:"));
    spec.push(OsStr::from_bytes(path));
    let mut spec_command = boundary.command();
    spec_command.args(["cat-file", "blob"]).arg(&spec);
    let (capture, success) = capture_git_status(
        spec_command,
        "cat-file blob <rev>:<path>",
        MAX_CONTENT_FILE_BYTES,
    )
    .await?;
    if capture.timed_out {
        bail!("git cat-file exceeded its deadline");
    }
    if !success && !capture.truncated {
        // The object is absent on this side (added file, deleted file).
        return Ok(None);
    }
    Ok(Some(CappedRead {
        bytes: capture.bytes,
        truncated: capture.truncated,
    }))
}

/// Read a worktree file through the hardened path walker, capped.
async fn read_worktree_bytes(work_dir: &Path, path: &[u8]) -> Result<Option<CappedRead>> {
    let Some((file, _metadata)) = safe_file(work_dir, path)? else {
        return Ok(None);
    };
    let mut file = tokio::fs::File::from_std(file);
    let mut bytes = Vec::new();
    let mut chunk = vec![0_u8; 32 * 1024];
    loop {
        let read = file
            .read(&mut chunk)
            .await
            .context("reading a changed file")?;
        if read == 0 {
            return Ok(Some(CappedRead {
                bytes,
                truncated: false,
            }));
        }
        let room = MAX_CONTENT_FILE_BYTES.saturating_sub(bytes.len());
        if read > room {
            bytes.extend_from_slice(&chunk[..room]);
            return Ok(Some(CappedRead {
                bytes,
                truncated: true,
            }));
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
}

async fn read_side(
    boundary: &GitBoundary,
    source: &SideSource,
    path: &[u8],
) -> Result<Option<CappedRead>> {
    match source {
        SideSource::Blob(rev) => read_blob_bytes(boundary, rev, path).await,
        SideSource::Worktree => read_worktree_bytes(&boundary.work_tree, path).await,
        SideSource::Missing => Ok(None),
    }
}

/// Resolve one path's raw diff entry in a scope, rename-aware. The scope's
/// full raw diff is parsed — a pathspec-limited diff would hide renames.
async fn scope_raw_entry(
    boundary: &GitBoundary,
    sides: &ScopeSides,
    path: &[u8],
) -> Result<Option<RawFile>> {
    let mut args: Vec<&str> = vec!["--raw", "--full-index", "--find-renames", "-z"];
    args.extend(sides.diff_revs.iter().map(String::as_str));
    args.push("--");
    let raw = capture_diff(boundary, &args, MAX_INVENTORY_BYTES).await?;
    Ok(parse_raw_files(&raw.bytes)
        .into_iter()
        .find(|file| file.path == path || file.old_path.as_deref() == Some(path)))
}

/// Read a file's old side, rename-aware: when the path itself does not
/// resolve in the old tree, the scope's raw diff entry names the file's
/// previous path, and that is read instead.
async fn read_old_side(
    boundary: &GitBoundary,
    sides: &ScopeSides,
    path: &[u8],
) -> Result<Option<CappedRead>> {
    if let Some(read) = read_side(boundary, &sides.old, path).await? {
        return Ok(Some(read));
    }
    match scope_raw_entry(boundary, sides, path).await? {
        Some(entry) => match entry.old_path {
            Some(old_path) => read_side(boundary, &sides.old, &old_path).await,
            None => Ok(None),
        },
        None => Ok(None),
    }
}

/// Read one side of a file in a scope, rename-aware on the old side.
async fn read_side_for(
    boundary: &GitBoundary,
    sides: &ScopeSides,
    side: ChangeSideDto,
    path: &[u8],
) -> Result<Option<CappedRead>> {
    match side {
        ChangeSideDto::Old => read_old_side(boundary, sides, path).await,
        ChangeSideDto::New => read_side(boundary, &sides.new, path).await,
    }
}

/// Is this path an untracked file of the current worktree? Guards the
/// full-diff fallback so an unchanged tracked file is never fabricated into
/// a whole-file addition.
async fn is_untracked_path(boundary: &GitBoundary, path: &[u8]) -> Result<bool> {
    let mut command = boundary.command();
    command
        .args(["ls-files", "--others", "--exclude-standard", "-z", "--"])
        .arg(OsStr::from_bytes(path));
    let (capture, success) =
        capture_git_status(command, "ls-files --others <path>", 64 * 1024).await?;
    if capture.timed_out {
        bail!("git ls-files exceeded its deadline");
    }
    Ok(success && !capture.bytes.is_empty())
}

/// Exact 1-based line count of a capped read (a prefix count when the file
/// exceeded the cap).
fn count_lines(bytes: &[u8], read_truncated: bool) -> u32 {
    let mut lines = bytes.iter().filter(|byte| **byte == b'\n').count() as u32;
    if !read_truncated && !bytes.is_empty() && bytes.last() != Some(&b'\n') {
        lines += 1;
    }
    lines
}

/// One side's line count and highlight table from its capped read. Binary,
/// invalid-UTF-8, and oversized files get no tokens — plain, never wrong.
fn side_text(read: &CappedRead, path: &[u8]) -> SideText {
    let line_count = count_lines(&read.bytes, read.truncated);
    let tokens = if read.truncated || read.bytes.contains(&0) {
        None
    } else {
        std::str::from_utf8(&read.bytes)
            .ok()
            .and_then(|content| highlight::highlight_for_file(content, path))
    };
    SideText { line_count, tokens }
}

/// The lines of a file side exactly as the change view serves them: lossy
/// UTF-8, control characters sanitized, each line bounded. Anchors hash the
/// same text the reviewer saw, so validation and serving must agree on it.
fn sanitized_lines(bytes: &[u8]) -> Vec<String> {
    sanitized_lines_with_cut(bytes)
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

/// [`sanitized_lines`], keeping whether each served line was truncated by
/// the line bound — token spans on a truncated line would carry offsets
/// that no longer match the served text.
fn sanitized_lines_with_cut(bytes: &[u8]) -> Vec<(String, bool)> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|line| {
            let (text, cut) = sanitize_text(line, MAX_LINE_BYTES);
            (text, cut)
        })
        .collect()
}

fn table_lookup(side: Option<&SideText>, line: u32) -> Option<Vec<HighlightSpanDto>> {
    let tokens = side?.tokens.as_ref()?;
    let index = line.checked_sub(1)? as usize;
    tokens.get(index)?.clone()
}

/// Attach full-file highlight tokens to every rendered hunk line, and
/// intra-line word-diff spans to paired deletion/addition lines.
fn attach_line_tokens(file: &mut ChangeFileDto, old: Option<&SideText>, new: Option<&SideText>) {
    for hunk in file.hunks.iter_mut() {
        for line in hunk.lines.iter_mut() {
            // A line whose served text was truncated cannot carry honest
            // token offsets, whatever its rendered length.
            if line.text_truncated || line.text.len() > MAX_LINE_BYTES {
                line.tokens = None;
                continue;
            }
            let (side, number) = match line.kind {
                ChangeLineKindDto::Deletion => (old, line.old_line),
                ChangeLineKindDto::Addition => (new, line.new_line),
                ChangeLineKindDto::Context => (new.or(old), line.new_line.or(line.old_line)),
            };
            line.tokens = number.and_then(|number| table_lookup(side, number));
        }
        mark_word_spans(hunk);
    }
}

/// Pair each run of deletions with the additions that follow it and mark the
/// exact changed words on both lines.
fn mark_word_spans(hunk: &mut ChangeHunkDto) {
    let lines = &mut hunk.lines;
    let mut index = 0;
    while index < lines.len() {
        if lines[index].kind != ChangeLineKindDto::Deletion {
            index += 1;
            continue;
        }
        let del_start = index;
        while index < lines.len() && lines[index].kind == ChangeLineKindDto::Deletion {
            index += 1;
        }
        let del_end = index;
        while index < lines.len() && lines[index].kind == ChangeLineKindDto::Addition {
            index += 1;
        }
        let pairs = (del_end - del_start).min(index - del_end);
        for pair in 0..pairs {
            let (deletion, addition) = (&lines[del_start + pair], &lines[del_end + pair]);
            if deletion.text == addition.text
                || deletion.text_truncated
                || addition.text_truncated
                || deletion.text.len() > MAX_LINE_BYTES
                || addition.text.len() > MAX_LINE_BYTES
            {
                continue;
            }
            let spans = highlight::word_diff(&deletion.text, &addition.text);
            lines[del_start + pair].changed_spans = spans.old;
            lines[del_end + pair].changed_spans = spans.new;
        }
    }
}

/// Lockfiles, minified bundles, generated code, and very large rewrites start
/// collapsed in the file rail.
fn is_generated_file(path: &[u8], additions: Option<u32>, deletions: Option<u32>) -> bool {
    let lower: Vec<u8> = path.iter().map(|byte| byte.to_ascii_lowercase()).collect();
    let name = lower.rsplit(|byte| *byte == b'/').next().unwrap_or(&lower);
    const GENERATED_NAMES: &[&[u8]] = &[
        b"cargo.lock",
        b"package-lock.json",
        b"pnpm-lock.yaml",
        b"yarn.lock",
        b"go.sum",
        b"composer.lock",
        b"poetry.lock",
        b"gemfile.lock",
        b"flake.lock",
    ];
    if GENERATED_NAMES.contains(&name) {
        return true;
    }
    if name.windows(5).any(|window| window == b".min.") {
        return true;
    }
    if name.windows(11).any(|window| window == b".generated.") {
        return true;
    }
    if path == b"frontend/src/api/generated.ts" {
        return true;
    }
    additions
        .unwrap_or(0)
        .saturating_add(deletions.unwrap_or(0))
        > GENERATED_LINE_CEILING
}

/// Stamp the response-identity version over the rendered change set.
fn stamp_version(changes: &mut ChangeSetDto, state_identity: &[u8]) -> Result<()> {
    let rendered = serde_json::to_vec(changes).context("serializing stable change response")?;
    let mut hasher = Sha256::new();
    hash_record(&mut hasher, b"state-identity", state_identity);
    hash_record(&mut hasher, b"rendered-response", &rendered);
    changes.version = Some(format!("changes-v1:{}", hex::encode(hasher.finalize())));
    Ok(())
}

/// Resolve which side endpoints and diff revs a scope names. `All` with no
/// resolvable base keeps a worktree `new` side but a `Missing` old side, so
/// new-side anchor validation still works.
async fn resolve_sides(
    boundary: &GitBoundary,
    base_reference: &str,
    scope: &ChangeScopeDto,
) -> Result<ScopeSides> {
    let work_dir = &boundary.work_tree;
    match scope {
        ChangeScopeDto::All => {
            let head_oid = bootstrap_text(work_dir, &["rev-parse", "--verify", "HEAD"]).await?;
            let merge_base = match head_oid {
                Some(head_oid) => resolve_base(work_dir, base_reference, &head_oid)
                    .await?
                    .ok()
                    .map(|base| base.oid),
                None => None,
            };
            Ok(ScopeSides {
                old: merge_base
                    .clone()
                    .map(SideSource::Blob)
                    .unwrap_or(SideSource::Missing),
                new: SideSource::Worktree,
                commit: None,
                diff_revs: merge_base.into_iter().collect(),
            })
        }
        ChangeScopeDto::Commit { sha } => {
            let full_sha = bootstrap_text(
                work_dir,
                &["rev-parse", "--verify", &format!("{sha}^{{commit}}")],
            )
            .await?
            .with_context(|| format!("commit {sha} is not present in this repository"))?;
            if !is_ancestor(work_dir, &full_sha, "HEAD").await? {
                bail!("commit {sha} is not on this branch");
            }
            let parent = bootstrap_text(
                work_dir,
                &["rev-parse", "--verify", &format!("{full_sha}^1")],
            )
            .await?
            .unwrap_or_else(|| EMPTY_TREE_OID.to_string());
            Ok(ScopeSides {
                old: SideSource::Blob(parent.clone()),
                new: SideSource::Blob(full_sha.clone()),
                commit: Some(full_sha.clone()),
                diff_revs: vec![parent, full_sha],
            })
        }
        ChangeScopeDto::Unstaged => Ok(ScopeSides {
            old: SideSource::Blob(":0".to_string()),
            new: SideSource::Worktree,
            commit: None,
            diff_revs: Vec::new(),
        }),
    }
}

// --- Scoped change-set loading ----------------------------------------------

struct UnstagedCapture {
    final_raw: Capture,
    numstat: Capture,
    untracked_paths: Vec<Vec<u8>>,
    untracked_additions: u32,
    identity: Option<[u8; 32]>,
}

/// Capture the unstaged (index vs worktree) inventory plus untracked files,
/// with a stat+content fingerprint for no-op refresh detection.
async fn capture_unstaged(boundary: &GitBoundary) -> Result<UnstagedCapture> {
    let (final_raw, numstat, untracked) = tokio::try_join!(
        capture_diff(
            boundary,
            &["--raw", "--full-index", "--find-renames", "-z", "--"],
            MAX_INVENTORY_BYTES
        ),
        capture_diff(
            boundary,
            &["--numstat", "--find-renames", "-z", "--"],
            MAX_INVENTORY_BYTES
        ),
        capture_git(
            boundary,
            &["ls-files", "--others", "--exclude-standard", "-z", "--"],
            MAX_INVENTORY_BYTES
        ),
    )?;
    let untracked_paths: Vec<Vec<u8>> = nul_records(&untracked.bytes)
        .map(ToOwned::to_owned)
        .collect();
    let mut untracked_additions = 0;
    let mut identity = None;
    if ![&final_raw, &numstat, &untracked]
        .iter()
        .any(|capture| capture.truncated)
    {
        let mut hasher = Sha256::new();
        hash_record(&mut hasher, b"schema", b"changes-state-unstaged-v1");
        hash_record(&mut hasher, b"final-raw", &final_raw.bytes);
        hash_record(&mut hasher, b"numstat", &numstat.bytes);
        hash_record(&mut hasher, b"untracked", &untracked.bytes);
        let mut complete = hash_index(&boundary.index_path, &mut hasher).await?;
        let mut remaining = MAX_IDENTITY_BYTES;
        for file in parse_raw_files(&final_raw.bytes)
            .iter()
            .filter(|file| file.status != ChangeFileStatusDto::Deleted && !file.gitlink)
        {
            match hash_path(&boundary.work_tree, &file.path, &mut hasher, &mut remaining).await? {
                HashPathResult::Complete(_) => {}
                HashPathResult::Incomplete => complete = false,
            }
        }
        for path in &untracked_paths {
            match hash_path(&boundary.work_tree, path, &mut hasher, &mut remaining).await? {
                HashPathResult::Complete(Some(lines)) => untracked_additions += lines,
                HashPathResult::Complete(None) => {}
                HashPathResult::Incomplete => complete = false,
            }
        }
        if complete {
            identity = Some(hasher.finalize().into());
        }
    }
    Ok(UnstagedCapture {
        final_raw,
        numstat,
        untracked_paths,
        untracked_additions,
        identity,
    })
}

async fn load_all_once(
    boundary: &GitBoundary,
    base_reference: &str,
) -> Result<(ChangeSetDto, bool)> {
    let work_dir = &boundary.work_tree;
    let Some(head_oid) = bootstrap_text(work_dir, &["rev-parse", "--verify", "HEAD"]).await? else {
        return Ok((
            unavailable(
                base_reference,
                ChangeBaseUnavailableReasonDto::UnbornHead,
                None,
                &ChangeScopeDto::All,
            ),
            true,
        ));
    };
    let base = match resolve_base(work_dir, base_reference, &head_oid).await? {
        Ok(base) => base,
        Err(reason) => {
            return Ok((
                unavailable(base_reference, reason, Some(head_oid), &ChangeScopeDto::All),
                true,
            ));
        }
    };
    let base_oid = base.oid.clone();
    let state = capture_state(boundary, &base.reference, &base_oid, &head_oid).await?;
    let mut raw_files = parse_raw_files(&state.final_raw.bytes);

    let patch = capture_diff(
        boundary,
        &["--patch", "--find-renames", "--unified=3", &base_oid, "--"],
        MAX_PATCH_BYTES,
    )
    .await?;
    let mut sections = patch_sections(&patch.bytes);
    let stats = parse_numstat(&state.numstat.bytes);
    let committed = source_paths(&state.committed.bytes);
    let staged = source_paths(&state.staged.bytes);
    let unstaged = source_paths(&state.unstaged.bytes);
    let untracked_set: BTreeSet<Vec<u8>> = state.untracked_paths.iter().cloned().collect();

    for path in &state.untracked_paths {
        if !raw_files.iter().any(|file| file.path == *path) {
            raw_files.push(RawFile {
                status: ChangeFileStatusDto::Untracked,
                path: path.clone(),
                old_path: None,
                gitlink: false,
            });
        }
    }
    let total_files = raw_files.len().min(u32::MAX as usize) as u32;
    let mut remaining_total = MAX_TOTAL_LINES;
    let mut files = Vec::new();
    for raw in raw_files.iter().take(MAX_FILES) {
        let mut sources = Vec::new();
        if committed.contains(&raw.path) {
            sources.push(ChangeSourceDto::Committed);
        }
        if staged.contains(&raw.path) {
            sources.push(ChangeSourceDto::Staged);
        }
        if unstaged.contains(&raw.path) {
            sources.push(ChangeSourceDto::Unstaged);
        }
        if untracked_set.contains(&raw.path) {
            sources.push(ChangeSourceDto::Untracked);
        }
        if raw.status == ChangeFileStatusDto::Untracked {
            files.push(untracked_file(work_dir, &raw.path, sources, &mut remaining_total).await?);
            continue;
        }
        let section = sections.pop_front().unwrap_or_default();
        let (content, hunks, section_truncated) =
            parse_hunks(section, &mut remaining_total, INITIAL_BUDGET);
        let stat = stats.get(&raw.path).copied().unwrap_or_default();
        files.push(ChangeFileDto {
            status: raw.status,
            path: path_dto(&raw.path),
            old_path: raw.old_path.as_deref().map(path_dto),
            sources,
            additions: stat.additions,
            deletions: stat.deletions,
            content,
            hunks,
            truncated: section_truncated || (patch.truncated && sections.is_empty()),
            old_line_count: 0,
            new_line_count: 0,
            language: None,
            generated: false,
        });
    }
    let rendered_files = raw_files.len().min(MAX_FILES);
    enrich_files(
        boundary,
        &raw_files[..rendered_files],
        &mut files,
        &SideSource::Blob(base_oid.clone()),
        &SideSource::Worktree,
    )
    .await?;
    let totals = ChangeTotalsDto {
        files: total_files,
        additions: stats
            .values()
            .filter_map(|stat| stat.additions)
            .chain(std::iter::once(state.untracked_additions))
            .sum(),
        deletions: stats.values().filter_map(|stat| stat.deletions).sum(),
        truncated: state.identity.is_none(),
    };
    let mut changes = ChangeSetDto {
        version: None,
        base: ChangeBaseDto::Available {
            reference: base.reference.clone(),
            oid: base_oid.clone(),
        },
        head_oid: Some(head_oid.clone()),
        totals,
        truncated: state.identity.is_none()
            || patch.truncated
            || raw_files.len() > MAX_FILES
            || remaining_total == 0,
        files,
        limits: limits(),
        scope: ChangeScopeDto::All,
        snapshot_id: state.identity.map(hex::encode),
    };
    let Some(identity) = state.identity.filter(|_| !patch.timed_out) else {
        return Ok((changes, true));
    };

    let post = capture_state(boundary, &base.reference, &base_oid, &head_oid).await?;
    let head_after = bootstrap_text(work_dir, &["rev-parse", "--verify", "HEAD"]).await?;
    let base_after = resolve_base(work_dir, base_reference, &head_oid).await?;
    let stable = post.identity == Some(identity)
        && head_after.as_deref() == Some(head_oid.as_str())
        && base_after.as_ref().ok() == Some(&base);
    if !stable {
        changes.truncated = true;
        changes.totals.truncated = true;
        return Ok((changes, false));
    }

    stamp_version(&mut changes, &identity)?;
    Ok((changes, true))
}

async fn load_commit_once(
    boundary: &GitBoundary,
    _base_reference: &str,
    sha: &str,
) -> Result<(ChangeSetDto, bool)> {
    let work_dir = &boundary.work_tree;
    let sides = resolve_sides(
        boundary,
        "",
        &ChangeScopeDto::Commit {
            sha: sha.to_string(),
        },
    )
    .await?;
    let (parent, full_sha) = match (&sides.old, &sides.new) {
        (SideSource::Blob(parent), SideSource::Blob(full_sha)) => {
            (parent.clone(), full_sha.clone())
        }
        _ => bail!("commit scope did not resolve to blob sides"),
    };
    let raw_args: Vec<&str> = vec![
        "--raw",
        "--full-index",
        "--find-renames",
        "-z",
        &parent,
        &full_sha,
        "--",
    ];
    let numstat_args: Vec<&str> = vec![
        "--numstat",
        "--find-renames",
        "-z",
        &parent,
        &full_sha,
        "--",
    ];
    let (final_raw, numstat) = tokio::try_join!(
        capture_diff(boundary, &raw_args, MAX_INVENTORY_BYTES),
        capture_diff(boundary, &numstat_args, MAX_INVENTORY_BYTES)
    )?;
    let patch_args: Vec<&str> = vec![
        "--patch",
        "--find-renames",
        "--unified=3",
        &parent,
        &full_sha,
        "--",
    ];
    let patch = capture_diff(boundary, &patch_args, MAX_PATCH_BYTES).await?;
    let head_oid = bootstrap_text(work_dir, &["rev-parse", "--verify", "HEAD"]).await?;
    let short = &full_sha[..full_sha.len().min(12)];

    let raw_files = parse_raw_files(&final_raw.bytes);
    let mut sections = patch_sections(&patch.bytes);
    let stats = parse_numstat(&numstat.bytes);
    let mut remaining_total = MAX_TOTAL_LINES;
    let mut files = Vec::new();
    for raw in raw_files.iter().take(MAX_FILES) {
        let section = sections.pop_front().unwrap_or_default();
        let (content, hunks, section_truncated) =
            parse_hunks(section, &mut remaining_total, INITIAL_BUDGET);
        let stat = stats.get(&raw.path).copied().unwrap_or_default();
        files.push(ChangeFileDto {
            status: raw.status,
            path: path_dto(&raw.path),
            old_path: raw.old_path.as_deref().map(path_dto),
            sources: vec![ChangeSourceDto::Committed],
            additions: stat.additions,
            deletions: stat.deletions,
            content,
            hunks,
            truncated: section_truncated || (patch.truncated && sections.is_empty()),
            old_line_count: 0,
            new_line_count: 0,
            language: None,
            generated: false,
        });
    }
    let rendered_files = raw_files.len().min(MAX_FILES);
    enrich_files(
        boundary,
        &raw_files[..rendered_files],
        &mut files,
        &SideSource::Blob(parent.clone()),
        &SideSource::Blob(full_sha.clone()),
    )
    .await?;
    let totals = ChangeTotalsDto {
        files: raw_files.len().min(u32::MAX as usize) as u32,
        additions: stats.values().filter_map(|stat| stat.additions).sum(),
        deletions: stats.values().filter_map(|stat| stat.deletions).sum(),
        truncated: false,
    };
    let truncated = final_raw.truncated
        || numstat.truncated
        || patch.truncated
        || raw_files.len() > MAX_FILES
        || remaining_total == 0;
    let mut changes = ChangeSetDto {
        version: None,
        base: ChangeBaseDto::Available {
            reference: format!("commit:{short}^1"),
            oid: parent.clone(),
        },
        head_oid,
        totals,
        truncated,
        files,
        limits: limits(),
        scope: ChangeScopeDto::Commit {
            sha: full_sha.clone(),
        },
        snapshot_id: Some(format!("commit:{full_sha}")),
    };
    // The commit is immutable; stability only means it still resolves.
    let still_present = bootstrap_text(
        work_dir,
        &["rev-parse", "--verify", &format!("{full_sha}^{{commit}}")],
    )
    .await?
    .is_some();
    if !still_present {
        return Ok((changes, false));
    }
    let state_key = format!("commit:{full_sha}");
    stamp_version(&mut changes, state_key.as_bytes())?;
    Ok((changes, true))
}

async fn load_unstaged_once(
    boundary: &GitBoundary,
    _base_reference: &str,
) -> Result<(ChangeSetDto, bool)> {
    let work_dir = &boundary.work_tree;
    let Some(head_oid) = bootstrap_text(work_dir, &["rev-parse", "--verify", "HEAD"]).await? else {
        return Ok((
            unavailable(
                "index",
                ChangeBaseUnavailableReasonDto::UnbornHead,
                None,
                &ChangeScopeDto::Unstaged,
            ),
            true,
        ));
    };
    let state = capture_unstaged(boundary).await?;
    let mut raw_files = parse_raw_files(&state.final_raw.bytes);
    for path in &state.untracked_paths {
        if !raw_files.iter().any(|file| file.path == *path) {
            raw_files.push(RawFile {
                status: ChangeFileStatusDto::Untracked,
                path: path.clone(),
                old_path: None,
                gitlink: false,
            });
        }
    }

    let patch = capture_diff(
        boundary,
        &["--patch", "--find-renames", "--unified=3", "--"],
        MAX_PATCH_BYTES,
    )
    .await?;
    let mut sections = patch_sections(&patch.bytes);
    let stats = parse_numstat(&state.numstat.bytes);
    let mut remaining_total = MAX_TOTAL_LINES;
    let mut files = Vec::new();
    for raw in raw_files.iter().take(MAX_FILES) {
        let sources = if raw.status == ChangeFileStatusDto::Untracked {
            vec![ChangeSourceDto::Untracked]
        } else {
            vec![ChangeSourceDto::Unstaged]
        };
        if raw.status == ChangeFileStatusDto::Untracked {
            files.push(untracked_file(work_dir, &raw.path, sources, &mut remaining_total).await?);
            continue;
        }
        let section = sections.pop_front().unwrap_or_default();
        let (content, hunks, section_truncated) =
            parse_hunks(section, &mut remaining_total, INITIAL_BUDGET);
        let stat = stats.get(&raw.path).copied().unwrap_or_default();
        files.push(ChangeFileDto {
            status: raw.status,
            path: path_dto(&raw.path),
            old_path: raw.old_path.as_deref().map(path_dto),
            sources,
            additions: stat.additions,
            deletions: stat.deletions,
            content,
            hunks,
            truncated: section_truncated || (patch.truncated && sections.is_empty()),
            old_line_count: 0,
            new_line_count: 0,
            language: None,
            generated: false,
        });
    }
    let rendered_files = raw_files.len().min(MAX_FILES);
    enrich_files(
        boundary,
        &raw_files[..rendered_files],
        &mut files,
        &SideSource::Blob(":0".to_string()),
        &SideSource::Worktree,
    )
    .await?;
    let total_files = raw_files.len().min(u32::MAX as usize) as u32;
    let totals = ChangeTotalsDto {
        files: total_files,
        additions: stats
            .values()
            .filter_map(|stat| stat.additions)
            .chain(std::iter::once(state.untracked_additions))
            .sum(),
        deletions: stats.values().filter_map(|stat| stat.deletions).sum(),
        truncated: state.identity.is_none(),
    };
    let mut changes = ChangeSetDto {
        version: None,
        base: ChangeBaseDto::Available {
            reference: "index".to_string(),
            oid: head_oid.clone(),
        },
        head_oid: Some(head_oid.clone()),
        totals,
        truncated: state.identity.is_none()
            || patch.truncated
            || raw_files.len() > MAX_FILES
            || remaining_total == 0,
        files,
        limits: limits(),
        scope: ChangeScopeDto::Unstaged,
        snapshot_id: state.identity.map(hex::encode),
    };
    let Some(identity) = state.identity.filter(|_| !patch.timed_out) else {
        return Ok((changes, true));
    };
    let post = capture_unstaged(boundary).await?;
    let head_after = bootstrap_text(work_dir, &["rev-parse", "--verify", "HEAD"]).await?;
    let stable =
        post.identity == Some(identity) && head_after.as_deref() == Some(head_oid.as_str());
    if !stable {
        changes.truncated = true;
        changes.totals.truncated = true;
        return Ok((changes, false));
    }
    stamp_version(&mut changes, &identity)?;
    Ok((changes, true))
}

/// Fill in line counts, language, generated flags, highlight tokens, and
/// word-diff spans for the rendered files, reading each side through the
/// hardened boundary.
async fn enrich_files(
    boundary: &GitBoundary,
    raw_files: &[RawFile],
    files: &mut [ChangeFileDto],
    old_source: &SideSource,
    new_source: &SideSource,
) -> Result<()> {
    for (raw, file) in raw_files.iter().zip(files.iter_mut()) {
        if raw.gitlink {
            continue; // submodules carry no renderable text
        }
        file.language = highlight::language_for_path(&raw.path);
        if file.content == ChangeContentDto::Binary {
            continue;
        }
        let old = if matches!(
            raw.status,
            ChangeFileStatusDto::Added | ChangeFileStatusDto::Untracked
        ) {
            None
        } else {
            let path = raw.old_path.as_deref().unwrap_or(&raw.path);
            read_side(boundary, old_source, path)
                .await?
                .map(|read| side_text(&read, path))
        };
        let new = if raw.status == ChangeFileStatusDto::Deleted {
            None
        } else {
            read_side(boundary, new_source, &raw.path)
                .await?
                .map(|read| side_text(&read, &raw.path))
        };
        file.old_line_count = old.as_ref().map_or(0, |side| side.line_count);
        file.new_line_count = new.as_ref().map_or(0, |side| side.line_count);
        attach_line_tokens(file, old.as_ref(), new.as_ref());
        file.generated = is_generated_file(&raw.path, file.additions, file.deletions);
    }
    Ok(())
}

/// Read one session worktree without fetching or changing Git state.
pub async fn load(work_dir: &Path, base_reference: &str) -> Result<ChangeSetDto> {
    load_scoped(work_dir, base_reference, &ChangeScopeDto::All).await
}

/// Read one scope of a session's worktree: the branch's whole state
/// (`All`), one commit's own changes (`Commit`), or the unstaged edits
/// (`Unstaged`).
pub async fn load_scoped(
    work_dir: &Path,
    base_reference: &str,
    scope: &ChangeScopeDto,
) -> Result<ChangeSetDto> {
    let boundary = GitBoundary::load(work_dir).await?;
    for attempt in 0..2 {
        let (mut changes, stable) = match scope {
            ChangeScopeDto::All => load_all_once(&boundary, base_reference).await?,
            ChangeScopeDto::Commit { sha } => {
                load_commit_once(&boundary, base_reference, sha).await?
            }
            ChangeScopeDto::Unstaged => load_unstaged_once(&boundary, base_reference).await?,
        };
        if stable {
            return Ok(changes);
        }
        if attempt == 1 {
            changes.version = None;
            changes.truncated = true;
            changes.totals.truncated = true;
            return Ok(changes);
        }
    }
    unreachable!("bounded change read always returns or retries once")
}

/// Validate a mutable comment anchor against the exact snapshot on screen.
pub fn validate_anchor(
    changes: &ChangeSetDto,
    version: &str,
    anchor: &ChangeAnchorDto,
) -> Result<ChangeAnchorDto> {
    if changes.version.as_deref() != Some(version) {
        bail!("change-set version moved; refresh before anchoring");
    }
    if anchor.start_line == 0 || anchor.end_line < anchor.start_line {
        bail!("change anchor range is invalid");
    }
    let identity = decode_path(&anchor.path)?;
    let file = changes
        .files
        .iter()
        .find(|file| decode_path(&file.path).ok().as_deref() == Some(identity.as_slice()))
        .context("change anchor path is not present in this version")?;
    let count = (anchor.end_line - anchor.start_line + 1) as usize;
    for hunk in &file.hunks {
        let eligible: Vec<_> = hunk
            .lines
            .iter()
            .filter(|line| line_number(line, anchor.side).is_some())
            .collect();
        let Some(first) = eligible
            .iter()
            .position(|line| line_number(line, anchor.side) == Some(anchor.start_line))
        else {
            continue;
        };
        let Some(selected) = eligible.get(first..first.saturating_add(count)) else {
            continue;
        };
        let contiguous = selected.iter().enumerate().all(|(offset, line)| {
            let expected = anchor.start_line.checked_add(offset as u32);
            line_number(line, anchor.side) == expected
        });
        if contiguous {
            return Ok(ChangeAnchorDto {
                path: file.path.clone(),
                side: anchor.side,
                start_line: anchor.start_line,
                end_line: anchor.end_line,
                hunk_header: hunk.header.clone(),
                context_before: eligible[first.saturating_sub(2)..first]
                    .iter()
                    .map(|line| line.text.clone())
                    .collect(),
                selected: selected.iter().map(|line| line.text.clone()).collect(),
                context_after: eligible[first + count..]
                    .iter()
                    .take(2)
                    .map(|line| line.text.clone())
                    .collect(),
            });
        }
    }
    bail!("change anchor does not name a contiguous visible line range")
}

fn line_number(line: &ChangeLineDto, side: ChangeSideDto) -> Option<u32> {
    match side {
        ChangeSideDto::Old => line.old_line,
        ChangeSideDto::New => line.new_line,
    }
}

// --- Branch commits ---------------------------------------------------------

/// List the session's branch commits over its merge-base, newest first,
/// bounded by `limit` (0 = the default of 100, capped at 500) with the exact
/// `total_count` and a `truncated` flag beside it.
pub async fn commits(work_dir: &Path, base_reference: &str, limit: u32) -> Result<CommitsView> {
    let boundary = GitBoundary::load(work_dir).await?;
    let limit = if limit == 0 {
        DEFAULT_COMMIT_LIMIT
    } else {
        limit.min(MAX_COMMIT_LIMIT)
    };
    let work_dir = &boundary.work_tree;
    for attempt in 0..2 {
        let Some(head_oid) = bootstrap_text(work_dir, &["rev-parse", "--verify", "HEAD"]).await?
        else {
            return Ok(CommitsView {
                base: ChangeBaseDto::Unavailable {
                    reference: base_reference.to_string(),
                    reason: ChangeBaseUnavailableReasonDto::UnbornHead,
                },
                commits: Vec::new(),
                total_count: 0,
                truncated: false,
            });
        };
        let view = match resolve_base(work_dir, base_reference, &head_oid).await? {
            Ok(base) => {
                let merge_base = base.oid.clone();
                let range = format!("{merge_base}..{head_oid}");
                let count =
                    bootstrap_text(work_dir, &["rev-list", "--count", "--first-parent", &range])
                        .await?
                        .and_then(|value| value.parse::<u32>().ok())
                        .context("git rev-list --count returned no count")?;
                let log = capture_git(
                    &boundary,
                    &[
                        "log",
                        "-z",
                        "--first-parent",
                        "-n",
                        &limit.to_string(),
                        "--format=%H%x1f%h%x1f%s%x1f%b%x1f%an%x1f%ae%x1f%aI",
                        &range,
                    ],
                    MAX_INVENTORY_BYTES,
                )
                .await?;
                let commits = parse_commit_log(&log.bytes);
                CommitsView {
                    base: ChangeBaseDto::Available {
                        reference: base.reference.clone(),
                        oid: merge_base,
                    },
                    commits,
                    total_count: count,
                    truncated: count > limit || log.truncated,
                }
            }
            Err(reason) => CommitsView {
                base: ChangeBaseDto::Unavailable {
                    reference: base_reference.to_string(),
                    reason,
                },
                commits: Vec::new(),
                total_count: 0,
                truncated: false,
            },
        };
        let head_after = bootstrap_text(work_dir, &["rev-parse", "--verify", "HEAD"]).await?;
        if head_after.as_deref() == Some(head_oid.as_str()) || attempt == 1 {
            return Ok(view);
        }
    }
    unreachable!("bounded commit listing always returns or retries once")
}

/// Parse `git log -z --format=%H%x1f%h%x1f%s%x1f%b%x1f%an%x1f%ae%x1f%aI`
/// records into commit items.
fn parse_commit_log(bytes: &[u8]) -> Vec<CommitItemDto> {
    let text = String::from_utf8_lossy(bytes);
    text.split('\0')
        .filter(|record| !record.trim_matches('\n').is_empty())
        .filter_map(|record| {
            let mut fields = record.splitn(7, '\x1f');
            let sha = fields.next()?.trim().to_string();
            let short_sha = fields.next()?.trim().to_string();
            let subject = fields.next()?.trim().to_string();
            let body = fields.next().unwrap_or_default().trim().to_string();
            let author_name = fields.next()?.trim().to_string();
            let author_email = fields.next()?.trim().to_string();
            let authored_at = fields.next()?.trim().to_string();
            if sha.is_empty() {
                return None;
            }
            Some(CommitItemDto {
                sha,
                short_sha,
                subject,
                body,
                author_name,
                author_email,
                authored_at,
            })
        })
        .collect()
}

// --- On-demand file content -------------------------------------------------

fn side_label(side: ChangeSideDto) -> &'static str {
    match side {
        ChangeSideDto::Old => "old",
        ChangeSideDto::New => "new",
    }
}

/// Read one file's side in one scope, on demand:
///
/// * [`ChangeContentModeDto::Hunks`] loads the **full diff** of a single
///   previously truncated file (relaxed per-file budget, rename-aware,
///   highlight tokens on every line, both sides read from their true
///   trees);
/// * [`ChangeContentModeDto::Lines`] serves the expanded context range
///   `[start_line, end_line]`, bounded to [`MAX_CONTENT_RANGE_LINES`]
///   lines, with exact full-file highlight tokens so a line expanded from
///   outside a hunk highlights exactly as it would in place.
pub async fn load_content(
    work_dir: &Path,
    base_reference: &str,
    scope: &ChangeScopeDto,
    path_bytes: &str,
    side: ChangeSideDto,
    mode: &ChangeContentModeDto,
) -> Result<ChangeFileContentDto> {
    let boundary = GitBoundary::load(work_dir).await?;
    let raw = URL_SAFE_NO_PAD
        .decode(path_bytes)
        .context("change path identity is not valid base64url")?;
    validate_path(&raw)?;
    let sides = resolve_sides(&boundary, base_reference, scope).await?;
    let path = path_dto(&raw);
    let language = highlight::language_for_path(&raw);
    let scope = scope.clone();
    let read = read_side_for(&boundary, &sides, side, &raw).await?;
    let Some(read) = read else {
        bail!(
            "the file is not present on the {} side in this scope",
            side_label(side)
        );
    };
    let binary = read.bytes.contains(&0);
    if binary || read.truncated {
        return Ok(ChangeFileContentDto {
            path,
            scope,
            side,
            lines: Vec::new(),
            total_line_count: 0,
            language,
            content: if binary {
                ChangeContentDto::Binary
            } else {
                ChangeContentDto::Oversize
            },
            hunks: None,
            truncated: read.truncated,
        });
    }
    // Enforce the line ceiling before any line-wise materialization.
    if count_lines(&read.bytes, false) > MAX_CONTENT_FILE_LINES as u32 {
        return Ok(ChangeFileContentDto {
            path,
            scope,
            side,
            lines: Vec::new(),
            total_line_count: 0,
            language,
            content: ChangeContentDto::Oversize,
            hunks: None,
            truncated: true,
        });
    }

    match mode {
        // Full diff of this one file (previously truncated in the initial
        // view).
        ChangeContentModeDto::Hunks => {
            let full = load_content_full_diff(&boundary, &sides, &raw, &read).await?;
            let total_on_side = match side {
                ChangeSideDto::Old => full.old_line_count,
                ChangeSideDto::New => full.new_line_count,
            };
            Ok(ChangeFileContentDto {
                path,
                scope,
                side,
                lines: Vec::new(),
                total_line_count: total_on_side,
                language,
                content: full.content,
                hunks: Some(full.hunks),
                truncated: full.truncated,
            })
        }
        // Expanded context range.
        ChangeContentModeDto::Lines {
            start_line,
            end_line,
        } => {
            let (start_line, end_line) = (*start_line, *end_line);
            if start_line == 0 || end_line < start_line {
                bail!("content range is invalid; lines are 1-based");
            }
            let lines = sanitized_lines_with_cut(&read.bytes);
            let total_line_count = lines.len().min(u32::MAX as usize) as u32;
            let mut end = end_line.min(start_line.saturating_add(MAX_CONTENT_RANGE_LINES - 1));
            end = end.min(total_line_count);
            let truncated = end < end_line || start_line > total_line_count;
            let tokens = side_text(&read, &raw).tokens;
            let mut rendered = Vec::new();
            if start_line <= total_line_count {
                for number in start_line..=end {
                    let (text, cut) = lines[(number - 1) as usize].clone();
                    let line_tokens = if cut || text.len() > MAX_LINE_BYTES {
                        None
                    } else {
                        tokens.as_ref().and_then(|table| {
                            table
                                .get((number - 1) as usize)
                                .and_then(|spans| spans.clone())
                        })
                    };
                    rendered.push(ContentLineDto {
                        line_number: number,
                        text,
                        tokens: line_tokens,
                    });
                }
            }
            Ok(ChangeFileContentDto {
                path,
                scope,
                side,
                lines: rendered,
                total_line_count,
                language,
                content: ChangeContentDto::Text,
                hunks: None,
                truncated,
            })
        }
    }
}

/// The complete diff of one file: content kind, full hunks with tokens and
/// word-diff spans, bounded flags, and each side's line count.
struct FullDiff {
    content: ChangeContentDto,
    hunks: Vec<ChangeHunkDto>,
    truncated: bool,
    old_line_count: u32,
    new_line_count: u32,
}

async fn load_content_full_diff(
    boundary: &GitBoundary,
    sides: &ScopeSides,
    raw: &[u8],
    read: &CappedRead,
) -> Result<FullDiff> {
    // Resolve the file's raw entry from the scope's *full* raw diff. A
    // pathspec-limited diff loses rename detection, and with it the old
    // path, the deletion lines, and the old side's tokens.
    let mut raw_args: Vec<&str> = vec!["--raw", "--full-index", "--find-renames", "-z"];
    raw_args.extend(sides.diff_revs.iter().map(String::as_str));
    raw_args.push("--");
    let raw_capture = capture_diff(boundary, &raw_args, MAX_INVENTORY_BYTES).await?;
    let raws = parse_raw_files(&raw_capture.bytes);
    let position = raws
        .iter()
        .position(|file| file.path == raw || file.old_path.as_deref() == Some(raw));

    // An unchanged tracked file has no raw entry and must not be fabricated
    // into a whole-file addition: only genuinely untracked files render
    // that way, and never in the immutable commit scope.
    if position.is_none() && (sides.commit.is_some() || !is_untracked_path(boundary, raw).await?) {
        bail!("the file is unchanged in this scope");
    }

    // Read both sides from their true trees — the requested side's read is
    // never substituted for the other side.
    let (old_text, new_text) = match position.map(|index| &raws[index]) {
        Some(entry) => {
            let old_text = if entry.status == ChangeFileStatusDto::Added {
                None
            } else {
                let old_path = entry.old_path.as_deref().unwrap_or(raw);
                read_side(boundary, &sides.old, old_path)
                    .await?
                    .map(|old_read| side_text(&old_read, old_path))
            };
            let new_text = if entry.status == ChangeFileStatusDto::Deleted {
                None
            } else {
                read_side(boundary, &sides.new, &entry.path)
                    .await?
                    .map(|new_read| side_text(&new_read, &entry.path))
            };
            (old_text, new_text)
        }
        // A verified-untracked file: only the new (worktree) side exists.
        None => (None, Some(side_text(read, raw))),
    };

    let (content, mut hunks, truncated) = if let Some(index) = position {
        // The full patch's sections follow the raw list's order (the same
        // traversal git uses for both), so the entry's index selects this
        // file's section — rename header, deletion lines and all.
        let mut patch_args: Vec<&str> = vec!["--patch", "--find-renames", "--unified=3"];
        patch_args.extend(sides.diff_revs.iter().map(String::as_str));
        patch_args.push("--");
        let patch = capture_diff(boundary, &patch_args, MAX_PATCH_BYTES).await?;
        let section = patch_sections(&patch.bytes).into_iter().nth(index);
        match section {
            Some(section) => {
                let mut remaining_total = FULL_DIFF_LINES;
                let (content, hunks, truncated) =
                    parse_hunks(section, &mut remaining_total, FULL_FILE_BUDGET);
                (content, hunks, truncated || patch.truncated)
            }
            None => (ChangeContentDto::Text, Vec::new(), true),
        }
    } else {
        // An untracked file renders as one whole-file addition hunk.
        let lines = sanitized_lines_with_cut(&read.bytes);
        let mut rendered = Vec::new();
        let mut file_truncated = false;
        for (index, (text, cut)) in lines.iter().enumerate() {
            if index >= FULL_DIFF_LINES {
                file_truncated = true;
                break;
            }
            file_truncated |= cut;
            rendered.push(ChangeLineDto {
                kind: ChangeLineKindDto::Addition,
                old_line: None,
                new_line: Some((index + 1) as u32),
                text: text.clone(),
                text_truncated: *cut,
                tokens: None,
                changed_spans: Vec::new(),
            });
        }
        let hunk = ChangeHunkDto {
            header: format!("@@ -0,0 +1,{} @@", lines.len()),
            lines: rendered,
            truncated: file_truncated,
        };
        (ChangeContentDto::Text, vec![hunk], file_truncated)
    };

    // Attach exact full-file tokens and word-diff spans to every hunk line.
    for hunk in hunks.iter_mut() {
        for line in hunk.lines.iter_mut() {
            if line.text_truncated || line.text.len() > MAX_LINE_BYTES {
                line.tokens = None;
                continue;
            }
            let (tokens, number) = match line.kind {
                ChangeLineKindDto::Deletion => (old_text.as_ref(), line.old_line),
                ChangeLineKindDto::Addition => (new_text.as_ref(), line.new_line),
                ChangeLineKindDto::Context => (
                    new_text.as_ref().or(old_text.as_ref()),
                    line.new_line.or(line.old_line),
                ),
            };
            line.tokens = number
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| {
                    tokens
                        .and_then(|side| side.tokens.as_ref())
                        .and_then(|table| table.get(index as usize))
                        .and_then(|spans| spans.clone())
                });
        }
        mark_word_spans(hunk);
    }

    Ok(FullDiff {
        content,
        hunks,
        truncated,
        old_line_count: old_text.as_ref().map_or(0, |text| text.line_count),
        new_line_count: new_text.as_ref().map_or(0, |text| text.line_count),
    })
}

// --- Single-file anchor validation ------------------------------------------

/// The server-derived anchor for a change comment: the reviewer's selection
/// re-read, verified, and re-derived from the exact snapshot it names.
/// Client-supplied text is never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedChangeAnchor {
    /// URL-safe base64 of the exact repo-relative Git path bytes.
    pub path_bytes: String,
    pub path_display: String,
    pub side: ChangeSideDto,
    pub start_line: u32,
    pub end_line: u32,
    pub selected: Vec<String>,
    /// Up to two lines directly above the selection, nearest last.
    pub context_before: Vec<String>,
    /// Up to two lines directly below the selection, nearest first.
    pub context_after: Vec<String>,
    /// The snapshot identity the anchor was validated against: the commit
    /// sha for a commit scope, or `blob:<12>` of the file's content for the
    /// drifting scopes.
    pub subject_version: String,
}

/// Validate a change-comment anchor against the exact snapshot its scope
/// names, reading **only** the target file — an edit to any unrelated file
/// never blocks commenting. The selection may sit on any line of the file,
/// including context expanded from outside git's default hunks. Positions
/// and text from the client are never trusted: the server re-reads the
/// lines and verifies their SHA-256 before anything is stored.
pub async fn validate_and_derive_anchor(
    work_dir: &Path,
    base_reference: &str,
    input: &ChangeAnchorInputDto,
) -> Result<DerivedChangeAnchor> {
    let boundary = GitBoundary::load(work_dir).await?;
    let raw = URL_SAFE_NO_PAD
        .decode(&input.path_bytes)
        .context("change path identity is not valid base64url")?;
    validate_path(&raw)?;
    let sides = resolve_sides(&boundary, base_reference, &input.scope).await?;
    let read = read_side_for(&boundary, &sides, input.side, &raw)
        .await?
        .with_context(|| {
            format!(
                "the anchored file is not present on the {} side in this scope",
                side_label(input.side)
            )
        })?;
    if read.truncated {
        bail!("the anchored file exceeds the readable size bound");
    }
    if read.bytes.contains(&0) {
        bail!("the anchored file is binary");
    }
    // The line ceiling is enforced before materializing the file's lines.
    if count_lines(&read.bytes, false) > MAX_CONTENT_FILE_LINES as u32 {
        bail!("the anchored file exceeds the readable line bound");
    }
    let lines = sanitized_lines(&read.bytes);
    if input.start_line == 0 || input.end_line < input.start_line {
        bail!("change anchor range is invalid");
    }
    if input.end_line - input.start_line >= MAX_ANCHOR_RANGE_LINES {
        bail!("change anchor range is too wide");
    }
    if input.end_line as usize > lines.len() {
        bail!("change anchor range is outside the file");
    }
    let start = (input.start_line - 1) as usize;
    let end = input.end_line as usize;
    let selected: Vec<String> = lines[start..end].to_vec();

    let mut hasher = Sha256::new();
    hasher.update(selected.join("\n").as_bytes());
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(&input.expected_text_hash) {
        bail!("anchored lines changed; refresh to comment on the current text");
    }

    let context_before = lines[start.saturating_sub(2)..start].to_vec();
    let context_after = lines[end..(end + 2).min(lines.len())].to_vec();
    let subject_version = match &sides.commit {
        Some(sha) => sha.clone(),
        None => {
            let mut hasher = Sha256::new();
            hasher.update(&read.bytes);
            let digest = hex::encode(hasher.finalize());
            format!("blob:{}", &digest[..12])
        }
    };
    let path = path_dto(&raw);
    Ok(DerivedChangeAnchor {
        path_bytes: path.bytes,
        path_display: path.display,
        side: input.side,
        start_line: input.start_line,
        end_line: input.end_line,
        selected,
        context_before,
        context_after,
        subject_version,
    })
}

// --- Content-keyed staleness -------------------------------------------------

/// Is a stored change-comment anchor stale? Staleness is content-keyed,
/// never revision-keyed: the anchor is judged against the current `All`
/// scope's file lines on its side. Unchanged or relocated lines are fresh
/// (`false`); only genuinely modified or missing content is stale.
///
/// The exact four-step algorithm: (1) exact position match, (2) unique
/// content+context relocation, (3) in-place modification, (4) gone. A
/// comment on unchanged code is indistinguishable from a fresh one no
/// matter how many revisions passed.
pub async fn is_change_anchor_stale(
    work_dir: &Path,
    base_reference: &str,
    anchor: &ChangeLineAnchor,
) -> Result<bool> {
    let boundary = GitBoundary::load(work_dir).await?;
    let raw = URL_SAFE_NO_PAD
        .decode(&anchor.path_bytes)
        .context("change path identity is not valid base64url")?;
    validate_path(&raw)?;
    let side = match anchor.side.as_str() {
        "old" => ChangeSideDto::Old,
        "new" => ChangeSideDto::New,
        other => bail!("unknown anchor side {other:?}"),
    };
    let sides = resolve_sides(&boundary, base_reference, &ChangeScopeDto::All).await?;
    let Some(read) = read_side_for(&boundary, &sides, side, &raw).await? else {
        // The file left the scope entirely: unplaceable, and stale.
        return Ok(true);
    };
    if read.truncated || read.bytes.contains(&0) {
        // Content beyond judging, or no longer text: honestly stale.
        return Ok(true);
    }
    // A file past the line ceiling cannot be judged line-wise: stale rather
    // than guessing, and checked before materializing its lines.
    if count_lines(&read.bytes, false) > MAX_CONTENT_FILE_LINES as u32 {
        return Ok(true);
    }
    let lines = sanitized_lines(&read.bytes);
    let selected = &anchor.selected;
    if selected.is_empty() || anchor.end_line < anchor.start_line {
        return Ok(true);
    }
    // (1) Exact position match.
    if anchor.start_line >= 1 && anchor.end_line as usize <= lines.len() {
        let start = (anchor.start_line - 1) as usize;
        let end = anchor.end_line as usize;
        if lines.len() >= end && lines[start..end] == selected[..] {
            return Ok(false);
        }
    }
    // (2) Content + context relocation, when the match is unique.
    if relocate_lines(
        &lines,
        selected,
        &anchor.context_before,
        &anchor.context_after,
    ) {
        return Ok(false);
    }
    // (3) Modified in place, or (4) the lines are gone: stale either way.
    Ok(true)
}

/// The relocation half of the placement algorithm: does `selected` occur
/// exactly once in `lines` (or uniquely, resolved by scoring the recorded
/// context)? Ambiguous matches stay stale rather than guess.
fn relocate_lines(
    lines: &[String],
    selected: &[String],
    context_before: &[String],
    context_after: &[String],
) -> bool {
    let length = selected.len();
    if length == 0 || length > lines.len() {
        return false;
    }
    let mut matches = Vec::new();
    for start in 0..=(lines.len() - length) {
        if lines[start..start + length] == *selected {
            matches.push(start);
            if matches.len() > 16 {
                break; // pathological repetition; refuse to guess
            }
        }
    }
    match matches.len() {
        0 | 1 => matches.len() == 1,
        _ => {
            // More than one candidate: score each by the recorded context.
            let mut best_score = 0_usize;
            let mut best_count = 0_usize;
            for &start in &matches {
                let mut score = 0_usize;
                for (offset, expected) in context_before.iter().rev().enumerate() {
                    match start.checked_sub(offset + 1) {
                        Some(position)
                            if position < lines.len() && &lines[position] == expected =>
                        {
                            score += 1;
                        }
                        _ => break,
                    }
                }
                for (offset, expected) in context_after.iter().enumerate() {
                    let position = start + length + offset;
                    if position >= lines.len() || &lines[position] != expected {
                        break;
                    }
                    score += 1;
                }
                if score > best_score {
                    best_score = score;
                    best_count = 1;
                } else if score == best_score {
                    best_count += 1;
                }
            }
            best_score >= 1 && best_count == 1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use weaver_api::InlineChangeSpanDto;

    #[test]
    fn parses_typed_hunks_and_enforces_side_ranges() {
        let patch = b"diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -2,2 +2,3 @@ fn main() {\n same\n-old\n+new\n+next\n";
        let mut remaining = 100;
        let (content, hunks, truncated) = parse_hunks(
            patch_sections(patch).pop_front().unwrap(),
            &mut remaining,
            INITIAL_BUDGET,
        );
        assert_eq!(content, ChangeContentDto::Text);
        assert!(!truncated);
        assert_eq!(hunks[0].lines[1].old_line, Some(3));
        assert_eq!(hunks[0].lines[2].new_line, Some(3));

        let path = path_dto(b"src/a.rs");
        let changes = ChangeSetDto {
            version: Some("changes-v1:test".to_string()),
            base: ChangeBaseDto::Available {
                reference: "main".to_string(),
                oid: "base".to_string(),
            },
            head_oid: Some("head".to_string()),
            totals: ChangeTotalsDto::default(),
            files: vec![ChangeFileDto {
                status: ChangeFileStatusDto::Modified,
                path: path.clone(),
                old_path: None,
                sources: vec![ChangeSourceDto::Unstaged],
                additions: Some(2),
                deletions: Some(1),
                content,
                hunks,
                truncated: false,
                old_line_count: 0,
                new_line_count: 0,
                language: None,
                generated: false,
            }],
            truncated: false,
            limits: limits(),
            scope: ChangeScopeDto::All,
            snapshot_id: None,
        };
        let anchor = ChangeAnchorDto {
            path: ChangePathDto {
                bytes: path.bytes,
                display: "spoofed.rs".to_string(),
            },
            side: ChangeSideDto::New,
            start_line: 3,
            end_line: 4,
            hunk_header: "@@ spoofed @@".to_string(),
            context_before: vec!["spoofed before".to_string()],
            selected: vec!["spoofed selection".to_string()],
            context_after: vec!["spoofed after".to_string()],
        };
        let canonical = validate_anchor(&changes, "changes-v1:test", &anchor).unwrap();
        assert_eq!(canonical.path.display, "src/a.rs");
        assert_eq!(canonical.hunk_header, "@@ -2,2 +2,3 @@ fn main() {");
        assert_eq!(canonical.context_before, vec!["same"]);
        assert_eq!(canonical.selected, vec!["new", "next"]);
        assert!(canonical.context_after.is_empty());
        let wrong_side = ChangeAnchorDto {
            side: ChangeSideDto::Old,
            ..anchor
        };
        assert!(validate_anchor(&changes, "changes-v1:test", &wrong_side).is_err());
    }

    #[test]
    fn paths_round_trip_without_control_or_utf8_loss() {
        let raw = b"bad\n\xff.rs";
        let path = path_dto(raw);
        assert_eq!(decode_path(&path).unwrap(), raw);
        assert_eq!(path.display, "bad\\x0a\\xff.rs");
    }

    #[test]
    fn bounds_long_lines_and_file_line_count() {
        let long = "x".repeat(MAX_LINE_BYTES + 50);
        let patch = format!("diff --git a/a b/a\n@@ -1 +1 @@\n-{long}\n+{long}\n");
        let mut remaining = 1;
        let (_, hunks, truncated) = parse_hunks(patch.as_bytes(), &mut remaining, INITIAL_BUDGET);
        assert!(truncated);
        assert!(hunks[0].truncated);
        assert!(hunks[0].lines[0].text.ends_with('…'));
        assert_eq!(hunks[0].lines.len(), 1);
    }

    fn git_setup(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn commit(dir: &Path, name: &str) -> String {
        std::fs::write(dir.join(name), format!("{name}\n")).unwrap();
        git_setup(dir, &["add", "-A"]);
        git_setup(dir, &["commit", "-q", "-m", name]);
        git_setup(dir, &["rev-parse", "HEAD"])
    }

    fn repo(tmp: &tempfile::TempDir) -> &Path {
        let dir = tmp.path();
        git_setup(dir, &["init", "-q", "-b", "main"]);
        git_setup(dir, &["config", "user.email", "t@t.t"]);
        git_setup(dir, &["config", "user.name", "t"]);
        dir
    }

    fn base_view(changes: &ChangeSetDto) -> (&str, Option<&str>) {
        match &changes.base {
            ChangeBaseDto::Available { reference, oid } => (reference, Some(oid.as_str())),
            ChangeBaseDto::Unavailable { reference, .. } => (reference, None),
        }
    }

    fn paths(changes: &ChangeSetDto) -> Vec<String> {
        changes
            .files
            .iter()
            .map(|file| file.path.display.clone())
            .collect()
    }

    /// Sessions store their base the way it was resolved at launch —
    /// `origin/main` for any repo with a remote — so the change set has to reach
    /// remote-tracking refs, not just local heads.
    #[tokio::test]
    async fn remote_tracking_base_resolves_to_its_fork_point() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(&tmp);
        let upstream = commit(dir, "base.txt");
        git_setup(dir, &["update-ref", "refs/remotes/origin/main", &upstream]);
        git_setup(dir, &["checkout", "-q", "-b", "weaver/work"]);
        commit(dir, "mine.txt");
        std::fs::write(dir.join("dirty.txt"), "dirty\n").unwrap();

        let changes = load(dir, "origin/main").await.unwrap();
        assert_eq!(
            base_view(&changes),
            ("origin/main", Some(upstream.as_str()))
        );
        assert_eq!(paths(&changes), vec!["mine.txt", "dirty.txt"]);
    }

    /// A local base left behind by an upstream rebase must not drag the commits
    /// the branch was rebased onto into its diff: the fork point nearest `HEAD`
    /// wins, here the remote-tracking ref.
    #[tokio::test]
    async fn stale_local_base_yields_to_the_fresher_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(&tmp);
        let fork = commit(dir, "base.txt");
        let upstream = commit(dir, "upstream.txt");
        git_setup(dir, &["update-ref", "refs/remotes/origin/main", &upstream]);
        git_setup(dir, &["checkout", "-q", "-b", "weaver/work"]);
        commit(dir, "mine.txt");
        // Local `main` is stale at the pre-rebase fork point.
        git_setup(dir, &["update-ref", "refs/heads/main", &fork]);

        let changes = load(dir, "main").await.unwrap();
        assert_eq!(
            base_view(&changes),
            ("origin/main", Some(upstream.as_str()))
        );
        assert_eq!(paths(&changes), vec!["mine.txt"]);
    }

    /// A base naming no ref at all stays honestly unavailable.
    #[tokio::test]
    async fn unresolvable_base_reports_missing_base() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(&tmp);
        commit(dir, "base.txt");

        let changes = load(dir, "origin/nope").await.unwrap();
        assert!(matches!(
            changes.base,
            ChangeBaseDto::Unavailable {
                reason: ChangeBaseUnavailableReasonDto::MissingBase,
                ..
            }
        ));
        assert_eq!(base_view(&changes), ("origin/nope", None));
    }

    #[test]
    fn framed_identity_separates_cross_file_boundaries() {
        fn legacy(files: &[(&[u8], &[u8])]) -> Vec<u8> {
            let mut bytes = Vec::new();
            for (path, content) in files {
                bytes.extend_from_slice(path);
                bytes.extend_from_slice(b"file\0");
                bytes.extend_from_slice(content);
            }
            bytes
        }

        fn framed(files: &[(&[u8], &[u8])]) -> Vec<u8> {
            let mut hasher = Sha256::new();
            for (path, content) in files {
                hash_record(&mut hasher, b"path", path);
                hash_record(&mut hasher, b"kind", b"file");
                hash_record(
                    &mut hasher,
                    b"content-length",
                    &(content.len() as u64).to_be_bytes(),
                );
                hash_record(&mut hasher, b"file-chunk", content);
            }
            hasher.finalize().to_vec()
        }

        let combined = b"xbfile\0y";
        let split = [(b"a".as_slice(), b"x".as_slice()), (b"b", b"y")];
        let joined = [(b"a".as_slice(), combined.as_slice())];
        assert_eq!(legacy(&split), legacy(&joined));
        assert_ne!(framed(&split), framed(&joined));
    }

    // --- Phase 2: scopes, commits, on-demand content, anchors ----------------

    fn sha256_hex(text: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        hex::encode(hasher.finalize())
    }

    fn file_by_display<'a>(changes: &'a ChangeSetDto, display: &str) -> &'a ChangeFileDto {
        changes
            .files
            .iter()
            .find(|file| file.path.display == display)
            .unwrap_or_else(|| panic!("no file {display}"))
    }

    /// A small session repo: `main` holds the base commit, the checked-out
    /// branch `weaver/work` is one commit ahead with a mid-file edit.
    async fn session_repo(tmp: &tempfile::TempDir) -> (&Path, String) {
        let dir = repo(tmp);
        let base: Vec<String> = (1..=40)
            .map(|number| format!("let v{number} = {number};"))
            .collect();
        std::fs::write(dir.join("lib.rs"), format!("{}\n", base.join("\n"))).unwrap();
        let base_sha = commit(dir, "base.txt");
        git_setup(dir, &["checkout", "-q", "-b", "weaver/work"]);
        std::fs::write(
            dir.join("lib.rs"),
            format!(
                "{}\n",
                base.iter()
                    .enumerate()
                    .map(|(index, line)| {
                        if index == 19 {
                            "let v20 = 200;".to_string()
                        } else {
                            line.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        )
        .unwrap();
        git_setup(dir, &["commit", "-q", "-am", "edit v20"]);
        (dir, base_sha)
    }

    #[tokio::test]
    async fn all_scope_enriches_counts_language_tokens_and_word_spans() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, _base) = session_repo(&tmp).await;
        std::fs::write(dir.join("Cargo.lock"), "[[package]]\n".repeat(3)).unwrap();

        let changes = load(dir, "main").await.unwrap();
        assert_eq!(changes.scope, ChangeScopeDto::All);
        assert!(
            changes.snapshot_id.is_some(),
            "the fingerprint identity is exposed"
        );

        let lib = file_by_display(&changes, "lib.rs");
        assert_eq!(lib.old_line_count, 40);
        assert_eq!(lib.new_line_count, 40);
        assert_eq!(lib.language.as_deref(), Some("Rust"));
        assert!(!lib.generated);
        assert_eq!(lib.sources, vec![ChangeSourceDto::Committed]);
        let hunk = &lib.hunks[0];
        // Every rendered line carries full-file tokens: -U3 context around
        // line 20 and both sides of the edit.
        assert!(hunk.lines.iter().all(|line| line.tokens.is_some()));
        assert!(
            hunk.lines.iter().any(|line| line
                .tokens
                .as_deref()
                .is_some_and(|spans| !spans.is_empty())),
            "the `let` keyword line is highlighted"
        );
        // The paired deletion/addition lines carry exact word-diff spans.
        let deletion = hunk
            .lines
            .iter()
            .find(|line| line.kind == ChangeLineKindDto::Deletion)
            .unwrap();
        let addition = hunk
            .lines
            .iter()
            .find(|line| line.kind == ChangeLineKindDto::Addition)
            .unwrap();
        assert_eq!(deletion.text, "let v20 = 20;");
        assert_eq!(addition.text, "let v20 = 200;");
        assert!(!deletion.changed_spans.is_empty());
        assert!(!addition.changed_spans.is_empty());
        assert_eq!(
            deletion.changed_spans[0],
            InlineChangeSpanDto { start: 10, end: 13 }
        );
        assert_eq!(
            addition.changed_spans[0],
            InlineChangeSpanDto { start: 10, end: 14 }
        );

        let lock = file_by_display(&changes, "Cargo.lock");
        assert_eq!(lock.status, ChangeFileStatusDto::Untracked);
        assert!(lock.generated, "lockfiles are flagged generated");
        assert_eq!(lock.sources, vec![ChangeSourceDto::Untracked]);
    }

    #[tokio::test]
    async fn commit_scope_covers_root_and_merge_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(&tmp);
        std::fs::write(dir.join("lib.rs"), "fn one() {\n    let a = 1;\n}\n").unwrap();
        git_setup(dir, &["add", "-A"]);
        git_setup(dir, &["commit", "-q", "-m", "root"]);
        let root = git_setup(dir, &["rev-parse", "HEAD"]);
        std::fs::write(
            dir.join("lib.rs"),
            "fn one() {\n    let a = 2;\n}\n\nfn two() {}\n",
        )
        .unwrap();
        git_setup(dir, &["commit", "-q", "-am", "second"]);
        let second = git_setup(dir, &["rev-parse", "HEAD"]);

        // The root commit diffs against the empty tree.
        let changes = load_scoped(dir, "main", &ChangeScopeDto::Commit { sha: root.clone() })
            .await
            .unwrap();
        assert_eq!(
            changes.snapshot_id.as_deref(),
            Some(format!("commit:{root}").as_str())
        );
        assert_eq!(paths(&changes), vec!["lib.rs"]);
        let file = &changes.files[0];
        assert_eq!(file.status, ChangeFileStatusDto::Added);
        assert_eq!(file.sources, vec![ChangeSourceDto::Committed]);
        assert_eq!(file.old_line_count, 0);
        assert_eq!(file.new_line_count, 3);
        assert_eq!(file.language.as_deref(), Some("Rust"));
        assert!(file.hunks[0].lines.iter().all(|line| line.tokens.is_some()));

        // An ordinary commit pairs deletion/addition lines with word spans.
        let changes = load_scoped(dir, "main", &ChangeScopeDto::Commit { sha: second })
            .await
            .unwrap();
        let file = &changes.files[0];
        assert_eq!(file.status, ChangeFileStatusDto::Modified);
        assert_eq!(file.old_line_count, 3);
        assert_eq!(file.new_line_count, 5);
        let hunk = &file.hunks[0];
        let deletion = hunk
            .lines
            .iter()
            .find(|line| line.kind == ChangeLineKindDto::Deletion)
            .unwrap();
        let addition = hunk
            .lines
            .iter()
            .find(|line| line.kind == ChangeLineKindDto::Addition)
            .unwrap();
        assert_eq!(deletion.text, "    let a = 1;");
        assert_eq!(addition.text, "    let a = 2;");
        assert_eq!(deletion.old_line, Some(2));
        assert_eq!(addition.new_line, Some(2));
        assert!(
            deletion.tokens.is_some(),
            "deletion lines highlight from the old file"
        );
        assert!(!deletion.changed_spans.is_empty());
        assert!(!addition.changed_spans.is_empty());

        // A merge commit scopes to its first parent's changes alone.
        git_setup(dir, &["checkout", "-q", "-b", "topic"]);
        std::fs::write(dir.join("topic.txt"), "topic\n").unwrap();
        git_setup(dir, &["add", "-A"]);
        git_setup(dir, &["commit", "-q", "-m", "topic"]);
        git_setup(dir, &["checkout", "-q", "main"]);
        std::fs::write(dir.join("mainline.txt"), "mainline\n").unwrap();
        git_setup(dir, &["add", "-A"]);
        git_setup(dir, &["commit", "-q", "-m", "mainline"]);
        git_setup(dir, &["merge", "-q", "--no-ff", "topic", "-m", "merge"]);
        let merge = git_setup(dir, &["rev-parse", "HEAD"]);
        let changes = load_scoped(dir, "main", &ChangeScopeDto::Commit { sha: merge })
            .await
            .unwrap();
        assert_eq!(paths(&changes), vec!["topic.txt"]);
        assert_eq!(changes.files[0].status, ChangeFileStatusDto::Added);

        // A sha that does not name a commit on this branch is refused.
        let bogus = load_scoped(
            dir,
            "main",
            &ChangeScopeDto::Commit {
                sha: "0".repeat(40),
            },
        )
        .await;
        assert!(bogus.is_err());
    }

    #[tokio::test]
    async fn unstaged_scope_lists_unstaged_and_untracked_but_not_staged() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(&tmp);
        commit(dir, "base.txt");
        // A staged-then-modified file shows as unstaged with an index old side.
        std::fs::write(dir.join("modified.txt"), "original\nline\n").unwrap();
        git_setup(dir, &["add", "modified.txt"]);
        std::fs::write(dir.join("modified.txt"), "original\nchanged\n").unwrap();
        // A staged-only file is invisible in the unstaged scope.
        std::fs::write(dir.join("staged.txt"), "staged\n").unwrap();
        git_setup(dir, &["add", "staged.txt"]);
        // Untracked files are part of the unstaged scope.
        std::fs::write(dir.join("untracked.rs"), "fn u() {}\n").unwrap();

        let changes = load_scoped(dir, "main", &ChangeScopeDto::Unstaged)
            .await
            .unwrap();
        assert_eq!(changes.scope, ChangeScopeDto::Unstaged);
        assert!(changes.snapshot_id.is_some());
        assert_eq!(base_view(&changes).0, "index");
        let names = paths(&changes);
        assert!(names.contains(&"modified.txt".to_string()));
        assert!(names.contains(&"untracked.rs".to_string()));
        assert!(!names.contains(&"staged.txt".to_string()));
        assert!(!names.contains(&"base.txt".to_string()));

        let modified = file_by_display(&changes, "modified.txt");
        assert_eq!(modified.sources, vec![ChangeSourceDto::Unstaged]);
        assert_eq!(modified.old_line_count, 2, "the old side is the index blob");
        assert_eq!(modified.new_line_count, 2);
        let hunk = &modified.hunks[0];
        let deletion = hunk
            .lines
            .iter()
            .find(|line| line.kind == ChangeLineKindDto::Deletion)
            .unwrap();
        let addition = hunk
            .lines
            .iter()
            .find(|line| line.kind == ChangeLineKindDto::Addition)
            .unwrap();
        assert_eq!(deletion.text, "line");
        assert_eq!(addition.text, "changed");
        assert!(!deletion.changed_spans.is_empty());
        assert!(!addition.changed_spans.is_empty());

        let untracked = file_by_display(&changes, "untracked.rs");
        assert_eq!(untracked.sources, vec![ChangeSourceDto::Untracked]);
        assert_eq!(untracked.old_line_count, 0);
        assert_eq!(untracked.new_line_count, 1);
        assert_eq!(untracked.language.as_deref(), Some("Rust"));
        assert!(untracked.hunks[0].lines[0].tokens.is_some());
    }

    #[tokio::test]
    async fn commits_list_is_exact_and_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(&tmp);
        let base = commit(dir, "base.txt");
        git_setup(dir, &["checkout", "-q", "-b", "weaver/work"]);
        commit(dir, "one.txt");
        commit(dir, "two.txt");
        let third = commit(dir, "three.txt");

        let view = commits(dir, "main", 0).await.unwrap();
        assert_eq!(view.total_count, 3);
        assert!(!view.truncated);
        assert_eq!(view.commits.len(), 3);
        assert_eq!(view.commits[0].sha, third, "newest first");
        assert_eq!(view.commits[0].subject, "three.txt");
        assert!(!view.commits[0].author_name.is_empty());
        assert!(!view.commits[0].authored_at.is_empty());
        assert_eq!(base_view_of(&view.base), ("main", Some(base.as_str())));

        let view = commits(dir, "main", 2).await.unwrap();
        assert_eq!(view.total_count, 3);
        assert!(view.truncated);
        assert_eq!(view.commits.len(), 2);

        // A multi-line message parses into subject + body.
        std::fs::write(dir.join("four.txt"), "four\n").unwrap();
        git_setup(dir, &["add", "-A"]);
        git_setup(
            dir,
            &["commit", "-q", "-m", "subject line", "-m", "body para"],
        );
        let view = commits(dir, "main", 10).await.unwrap();
        assert_eq!(view.total_count, 4);
        assert_eq!(view.commits[0].subject, "subject line");
        assert_eq!(view.commits[0].body, "body para");
    }

    fn base_view_of(base: &ChangeBaseDto) -> (&str, Option<&str>) {
        match base {
            ChangeBaseDto::Available { reference, oid } => (reference, Some(oid.as_str())),
            ChangeBaseDto::Unavailable { reference, .. } => (reference, None),
        }
    }

    #[tokio::test]
    async fn load_content_expands_context_outside_hunks_with_exact_tokens() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, _base) = session_repo(&tmp).await;
        let path = path_dto(b"lib.rs");

        // The initial view's -U3 hunks do not cover line 35.
        let changes = load(dir, "main").await.unwrap();
        let lib = file_by_display(&changes, "lib.rs");
        assert!(
            lib.hunks[0]
                .lines
                .iter()
                .all(|line| line.new_line != Some(35)),
            "line 35 is outside the rendered hunk"
        );

        // Expansion reveals real file text around it, highlighted.
        let content = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path.bytes,
            ChangeSideDto::New,
            &ChangeContentModeDto::Lines {
                start_line: 33,
                end_line: 37,
            },
        )
        .await
        .unwrap();
        assert_eq!(content.total_line_count, 40);
        assert_eq!(content.language.as_deref(), Some("Rust"));
        assert!(!content.truncated);
        assert_eq!(
            content
                .lines
                .iter()
                .map(|line| (line.line_number, line.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (33, "let v33 = 33;"),
                (34, "let v34 = 34;"),
                (35, "let v35 = 35;"),
                (36, "let v36 = 36;"),
                (37, "let v37 = 37;"),
            ]
        );
        assert!(content.lines.iter().all(|line| line.tokens.is_some()));

        // The old side serves the merge-base blob.
        let content = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path.bytes,
            ChangeSideDto::Old,
            &ChangeContentModeDto::Lines {
                start_line: 20,
                end_line: 20,
            },
        )
        .await
        .unwrap();
        assert_eq!(content.lines[0].text, "let v20 = 20;");

        // Ranges are bounded per call, both by the request cap and by the
        // file's own length.
        let content = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path.bytes,
            ChangeSideDto::New,
            &ChangeContentModeDto::Lines {
                start_line: 1,
                end_line: 1000,
            },
        )
        .await
        .unwrap();
        assert!(content.truncated);
        assert_eq!(content.lines.len(), 40);

        let long: Vec<String> = (1..=600)
            .map(|number| format!("let l{number} = {number};"))
            .collect();
        std::fs::write(dir.join("long.rs"), format!("{}\n", long.join("\n"))).unwrap();
        let content = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path_dto(b"long.rs").bytes,
            ChangeSideDto::New,
            &ChangeContentModeDto::Lines {
                start_line: 1,
                end_line: 600,
            },
        )
        .await
        .unwrap();
        assert_eq!(content.total_line_count, 600);
        assert!(content.truncated);
        assert_eq!(
            content.lines.len(),
            MAX_CONTENT_RANGE_LINES as usize,
            "one expansion request serves at most the bounded range"
        );
        assert_eq!(content.lines.last().unwrap().line_number, 500);

        // A missing path is refused, not fabricated.
        let missing = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path_dto(b"nope.rs").bytes,
            ChangeSideDto::New,
            &ChangeContentModeDto::Lines {
                start_line: 1,
                end_line: 1,
            },
        )
        .await;
        assert!(missing.is_err());
    }

    #[tokio::test]
    async fn load_content_full_diff_serves_a_truncated_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(&tmp);
        // A diff wide enough to exceed the initial per-file render budget:
        // 1,050 changed lines in one -U3 hunk.
        let base: Vec<String> = (1..=1_100)
            .map(|number| format!("let v{number} = {number};"))
            .collect();
        std::fs::write(dir.join("big.rs"), format!("{}\n", base.join("\n"))).unwrap();
        let _base_sha = commit(dir, "base.txt");
        git_setup(dir, &["checkout", "-q", "-b", "weaver/work"]);
        let edited: Vec<String> = (1..=1_100)
            .map(|number| {
                if (26..=1_075).contains(&number) {
                    format!("let v{number} = {number}00;")
                } else {
                    format!("let v{number} = {number};")
                }
            })
            .collect();
        std::fs::write(dir.join("big.rs"), format!("{}\n", edited.join("\n"))).unwrap();
        git_setup(dir, &["commit", "-q", "-am", "wide edit"]);

        let changes = load(dir, "main").await.unwrap();
        let big = file_by_display(&changes, "big.rs");
        assert!(big.truncated, "the initial render is line-bounded");
        assert_eq!(big.old_line_count, 1_100);
        assert_eq!(big.new_line_count, 1_100);

        // Full-diff mode loads the complete file diff with tokens on it.
        let content = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &big.path.bytes,
            ChangeSideDto::New,
            &ChangeContentModeDto::Hunks,
        )
        .await
        .unwrap();
        assert_eq!(content.total_line_count, 1_100);
        let hunks = content.hunks.expect("full diff mode returns hunks");
        assert!(!content.truncated);
        let rendered: usize = hunks.iter().map(|hunk| hunk.lines.len()).sum();
        // 3 context + 1,050 deletions + 1,050 additions + 3 context.
        assert_eq!(rendered, 2_106, "the whole -U3 hunk is served");
        assert!(hunks
            .iter()
            .flat_map(|hunk| hunk.lines.iter())
            .all(|line| line.tokens.is_some()));
        assert!(hunks
            .iter()
            .flat_map(|hunk| hunk.lines.iter())
            .any(|line| !line.changed_spans.is_empty()));
    }

    #[tokio::test]
    async fn anchors_validate_on_expanded_lines_with_single_file_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, _base) = session_repo(&tmp).await;
        let path = path_dto(b"lib.rs");

        // The reviewer anchors on line 35 — outside the -U3 hunk, reached
        // only through context expansion.
        let selected = "let v35 = 35;";
        let input = ChangeAnchorInputDto {
            scope: ChangeScopeDto::All,
            path_bytes: path.bytes.clone(),
            side: ChangeSideDto::New,
            start_line: 35,
            end_line: 35,
            expected_text_hash: sha256_hex(selected),
        };
        let derived = validate_and_derive_anchor(dir, "main", &input)
            .await
            .unwrap();
        assert_eq!(derived.path_display, "lib.rs");
        assert_eq!(derived.selected, vec![selected.to_string()]);
        assert_eq!(
            derived.context_before,
            vec!["let v33 = 33;".to_string(), "let v34 = 34;".to_string()]
        );
        assert_eq!(
            derived.context_after,
            vec!["let v36 = 36;".to_string(), "let v37 = 37;".to_string()]
        );
        assert!(derived.subject_version.starts_with("blob:"));

        // Edits to unrelated files never block commenting.
        std::fs::write(dir.join("other.txt"), "unrelated edit\n").unwrap();
        assert!(
            validate_and_derive_anchor(dir, "main", &input)
                .await
                .is_ok(),
            "an unrelated file edit must not invalidate the anchor"
        );

        // A mismatched text hash is rejected: the client's view was stale.
        let stale = ChangeAnchorInputDto {
            expected_text_hash: sha256_hex("let v35 = 350;"),
            ..input.clone()
        };
        assert!(validate_and_derive_anchor(dir, "main", &stale)
            .await
            .is_err());

        // Ranges outside the file and inverted ranges are rejected.
        let outside = ChangeAnchorInputDto {
            start_line: 39,
            end_line: 41,
            expected_text_hash: sha256_hex("x"),
            ..input.clone()
        };
        assert!(validate_and_derive_anchor(dir, "main", &outside)
            .await
            .is_err());
        let inverted = ChangeAnchorInputDto {
            start_line: 10,
            end_line: 5,
            expected_text_hash: sha256_hex("x"),
            ..input.clone()
        };
        assert!(validate_and_derive_anchor(dir, "main", &inverted)
            .await
            .is_err());

        // A multi-line selection hashes the \n-joined lines exactly as the
        // client observed them.
        let input = ChangeAnchorInputDto {
            start_line: 33,
            end_line: 34,
            expected_text_hash: sha256_hex("let v33 = 33;\nlet v34 = 34;"),
            ..input.clone()
        };
        let derived = validate_and_derive_anchor(dir, "main", &input)
            .await
            .unwrap();
        assert_eq!(derived.selected.len(), 2);

        // The commit scope pins subject_version to the commit sha.
        let head = git_setup(dir, &["rev-parse", "HEAD"]);
        let input = ChangeAnchorInputDto {
            scope: ChangeScopeDto::Commit { sha: head.clone() },
            start_line: 35,
            end_line: 35,
            expected_text_hash: sha256_hex(selected),
            ..input.clone()
        };
        let derived = validate_and_derive_anchor(dir, "main", &input)
            .await
            .unwrap();
        assert_eq!(derived.subject_version, head);
    }

    fn anchor_for(
        path: &ChangePathDto,
        side: &str,
        start_line: u32,
        end_line: u32,
        selected: Vec<&str>,
        before: Vec<&str>,
        after: Vec<&str>,
    ) -> ChangeLineAnchor {
        ChangeLineAnchor {
            path_bytes: path.bytes.clone(),
            path_display: path.display.clone(),
            side: side.to_string(),
            start_line,
            end_line,
            hunk_header: String::new(),
            context_before: before.iter().map(|line| line.to_string()).collect(),
            selected: selected.iter().map(|line| line.to_string()).collect(),
            context_after: after.iter().map(|line| line.to_string()).collect(),
        }
    }

    #[tokio::test]
    async fn anchor_staleness_relocates_shifted_lines_and_flags_real_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, _base) = session_repo(&tmp).await;
        let path = path_dto(b"lib.rs");

        let anchor = anchor_for(
            &path,
            "new",
            10,
            11,
            vec!["let v10 = 10;", "let v11 = 11;"],
            vec!["let v08 = 8;", "let v09 = 9;"],
            vec!["let v12 = 12;", "let v13 = 13;"],
        );

        // Unchanged content: never stale, no matter the revisions passed.
        assert!(!is_change_anchor_stale(dir, "main", &anchor).await.unwrap());

        // Lines shifted by an insertion above relocate uniquely: not stale.
        let shifted: Vec<String> = (1..=43)
            .map(|number| {
                if number <= 3 {
                    format!("let head{number} = {number};")
                } else {
                    format!("let v{} = {};", number - 3, number - 3)
                }
            })
            .collect();
        std::fs::write(dir.join("lib.rs"), format!("{}\n", shifted.join("\n"))).unwrap();
        assert!(
            !is_change_anchor_stale(dir, "main", &anchor).await.unwrap(),
            "a shifted-but-unchanged anchor relocates instead of going stale"
        );

        // Editing the anchored line's content in place is honestly stale.
        let edited: Vec<String> = (1..=40)
            .map(|number| {
                if number == 10 {
                    "let v10 = 999;".to_string()
                } else {
                    format!("let v{number} = {number};")
                }
            })
            .collect();
        std::fs::write(dir.join("lib.rs"), format!("{}\n", edited.join("\n"))).unwrap();
        assert!(is_change_anchor_stale(dir, "main", &anchor).await.unwrap());

        // Deleting the anchored lines is stale.
        let deleted: Vec<String> = (1..=40)
            .filter(|number| *number < 10 || *number > 11)
            .map(|number| format!("let v{number} = {number};"))
            .collect();
        std::fs::write(dir.join("lib.rs"), format!("{}\n", deleted.join("\n"))).unwrap();
        assert!(is_change_anchor_stale(dir, "main", &anchor).await.unwrap());

        // The file leaving the worktree entirely is stale, not an error.
        std::fs::remove_file(dir.join("lib.rs")).unwrap();
        assert!(is_change_anchor_stale(dir, "main", &anchor).await.unwrap());

        // The old side is judged against the merge-base blob: a worktree
        // edit never makes an old-side anchor stale by itself.
        let tmp2 = tempfile::tempdir().unwrap();
        let (dir, _base) = session_repo(&tmp2).await;
        let old_anchor = anchor_for(
            &path,
            "old",
            10,
            10,
            vec!["let v10 = 10;"],
            vec!["let v08 = 8;", "let v09 = 9;"],
            vec!["let v11 = 11;"],
        );
        assert!(!is_change_anchor_stale(dir, "main", &old_anchor)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn ambiguous_relocation_needs_context_to_resolve() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(&tmp);
        // `dup` appears twice with different surrounding context.
        let body = "let a = 1;\ndup\nlet b = 2;\nlet c = 3;\ndup\nlet d = 4;\n";
        std::fs::write(dir.join("dup.rs"), body).unwrap();
        commit(dir, "base.txt");

        let path = path_dto(b"dup.rs");
        // An anchor whose recorded position no longer holds `dup`, with no
        // context recorded: two equal matches, nothing to choose between.
        let ambiguous = anchor_for(&path, "new", 1, 1, vec!["dup"], vec![], vec![]);
        assert!(
            is_change_anchor_stale(dir, "main", &ambiguous)
                .await
                .unwrap(),
            "two equal matches without context must not guess"
        );

        // Context pins the second occurrence: relocated, still fresh.
        let pinned = anchor_for(
            &path,
            "new",
            1,
            1,
            vec!["dup"],
            vec!["let c = 3;"],
            vec!["let d = 4;"],
        );
        assert!(!is_change_anchor_stale(dir, "main", &pinned).await.unwrap());

        // Ambiguous context in a mirrored file stays stale rather than
        // guessing between the equal candidates.
        let mirrored = "x\ndup\nx\ndup\nx\n";
        std::fs::write(dir.join("dup.rs"), mirrored).unwrap();
        let mirrored_anchor = anchor_for(&path, "new", 1, 1, vec!["dup"], vec!["x"], vec!["x"]);
        assert!(is_change_anchor_stale(dir, "main", &mirrored_anchor)
            .await
            .unwrap());
    }

    /// A session repo whose branch renames `old.rs` to `new.rs` and edits one
    /// line inside it.
    async fn renamed_repo(tmp: &tempfile::TempDir) -> &Path {
        let dir = repo(tmp);
        let base = "let a1 = 1;\nlet a2 = 2;\nlet a3 = 3;\nlet a4 = 4;\nlet a5 = 5;\n";
        std::fs::write(dir.join("old.rs"), base).unwrap();
        let _base_sha = commit(dir, "base.txt");
        git_setup(dir, &["checkout", "-q", "-b", "weaver/work"]);
        git_setup(dir, &["mv", "old.rs", "new.rs"]);
        std::fs::write(
            dir.join("new.rs"),
            "let a1 = 1;\nlet a2 = 20;\nlet a3 = 3;\nlet a4 = 4;\nlet a5 = 5;\n",
        )
        .unwrap();
        git_setup(dir, &["commit", "-q", "-am", "rename and edit"]);
        dir
    }

    #[tokio::test]
    async fn full_diff_of_a_renamed_file_keeps_old_side_lines_tokens_and_spans() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = renamed_repo(&tmp).await;

        // The all-scope view knows the rename and both sides' line counts.
        let changes = load(dir, "main").await.unwrap();
        let file = file_by_display(&changes, "new.rs");
        assert_eq!(file.status, ChangeFileStatusDto::Renamed);
        assert_eq!(file.old_path.as_ref().unwrap().display, "old.rs");
        assert_eq!(file.old_line_count, 5);
        assert_eq!(file.new_line_count, 5);

        // Full diff requested on the OLD side, addressed by the NEW path:
        // the old tree has no `new.rs`, so the rename must be resolved to
        // read and highlight both sides from their true trees.
        let content = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path_dto(b"new.rs").bytes,
            ChangeSideDto::Old,
            &ChangeContentModeDto::Hunks,
        )
        .await
        .unwrap();
        assert_eq!(content.total_line_count, 5, "the old side has 5 lines");
        let hunks = content.hunks.expect("full diff mode returns hunks");
        let deletion = hunks
            .iter()
            .flat_map(|hunk| hunk.lines.iter())
            .find(|line| line.kind == ChangeLineKindDto::Deletion)
            .expect("the rename keeps its deletion lines");
        assert_eq!(deletion.text, "let a2 = 2;");
        assert_eq!(deletion.old_line, Some(2));
        assert!(
            deletion.tokens.is_some(),
            "deletion lines highlight from the renamed old tree"
        );
        assert!(!deletion.changed_spans.is_empty());
        let addition = hunks
            .iter()
            .flat_map(|hunk| hunk.lines.iter())
            .find(|line| line.kind == ChangeLineKindDto::Addition)
            .expect("the edit keeps its addition line");
        assert_eq!(addition.text, "let a2 = 20;");
        assert!(
            addition.tokens.is_some(),
            "addition lines highlight from the NEW tree even when side == Old was requested"
        );
        assert!(!addition.changed_spans.is_empty());

        // Addressing the same full diff through the old path resolves it too.
        let content = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path_dto(b"old.rs").bytes,
            ChangeSideDto::Old,
            &ChangeContentModeDto::Hunks,
        )
        .await
        .unwrap();
        assert_eq!(
            content.hunks.expect("hunks").len(),
            hunks.len(),
            "the same rename section is served either way it is addressed"
        );
        assert_eq!(content.total_line_count, 5);
    }

    #[tokio::test]
    async fn old_side_anchors_on_renamed_files_validate_and_stay_fresh() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = renamed_repo(&tmp).await;

        // Commenting on the old side of the renamed file, addressed by the
        // new path the reviewer was looking at.
        let input = ChangeAnchorInputDto {
            scope: ChangeScopeDto::All,
            path_bytes: path_dto(b"new.rs").bytes,
            side: ChangeSideDto::Old,
            start_line: 2,
            end_line: 2,
            expected_text_hash: sha256_hex("let a2 = 2;"),
        };
        let derived = validate_and_derive_anchor(dir, "main", &input)
            .await
            .unwrap();
        assert_eq!(derived.selected, vec!["let a2 = 2;".to_string()]);
        assert_eq!(derived.context_before, vec!["let a1 = 1;".to_string()]);
        assert_eq!(
            derived.context_after,
            vec!["let a3 = 3;".to_string(), "let a4 = 4;".to_string()]
        );

        // The same selection addressed through the old path validates too.
        let input_by_old_path = ChangeAnchorInputDto {
            path_bytes: path_dto(b"old.rs").bytes,
            ..input.clone()
        };
        assert!(validate_and_derive_anchor(dir, "main", &input_by_old_path)
            .await
            .is_ok());

        // A stale hash is still rejected on the renamed old side.
        let stale = ChangeAnchorInputDto {
            expected_text_hash: sha256_hex("let a2 = 20;"),
            ..input.clone()
        };
        assert!(validate_and_derive_anchor(dir, "main", &stale)
            .await
            .is_err());

        // Staleness of an old-side anchor on the renamed file: the old side
        // is the merge-base blob, so the anchor holds.
        let anchor = anchor_for(
            &path_dto(b"new.rs"),
            "old",
            2,
            2,
            vec!["let a2 = 2;"],
            vec!["let a1 = 1;"],
            vec!["let a3 = 3;"],
        );
        assert!(
            !is_change_anchor_stale(dir, "main", &anchor).await.unwrap(),
            "the renamed old side is read at its previous path"
        );
    }

    #[tokio::test]
    async fn line_ceiling_reports_oversize_before_materializing_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = repo(&tmp);
        commit(dir, "base.txt");
        let huge: Vec<String> = (1..=(MAX_CONTENT_FILE_LINES + 1))
            .map(|number| format!("let h{number} = {number};"))
            .collect();
        std::fs::write(dir.join("huge.rs"), format!("{}\n", huge.join("\n"))).unwrap();
        let path = path_dto(b"huge.rs");

        // Expansion degrades to `Oversize` without serving lines.
        let content = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path.bytes,
            ChangeSideDto::New,
            &ChangeContentModeDto::Lines {
                start_line: 1,
                end_line: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(content.content, ChangeContentDto::Oversize);
        assert!(content.truncated);
        assert!(content.lines.is_empty());
        assert_eq!(content.total_line_count, 0);

        // Anchor validation on such a file is refused cleanly.
        let input = ChangeAnchorInputDto {
            scope: ChangeScopeDto::All,
            path_bytes: path.bytes.clone(),
            side: ChangeSideDto::New,
            start_line: 1,
            end_line: 1,
            expected_text_hash: sha256_hex("let h1 = 1;"),
        };
        assert!(validate_and_derive_anchor(dir, "main", &input)
            .await
            .is_err());

        // A stored anchor on it cannot be judged: honestly stale.
        let anchor = anchor_for(&path, "new", 1, 1, vec!["let h1 = 1;"], vec![], vec![]);
        assert!(is_change_anchor_stale(dir, "main", &anchor).await.unwrap());
    }

    #[tokio::test]
    async fn full_diff_of_an_unchanged_tracked_file_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, _base) = session_repo(&tmp).await;
        // `base.txt` exists in the worktree but is unchanged against the
        // scope: no whole-file addition may be fabricated for it.
        let result = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path_dto(b"base.txt").bytes,
            ChangeSideDto::New,
            &ChangeContentModeDto::Hunks,
        )
        .await;
        assert!(
            result.is_err(),
            "an unchanged tracked file has no diff to serve"
        );

        // A genuinely untracked file still renders its whole-file addition.
        std::fs::write(dir.join("fresh.rs"), "fn fresh() {}\n").unwrap();
        let content = load_content(
            dir,
            "main",
            &ChangeScopeDto::All,
            &path_dto(b"fresh.rs").bytes,
            ChangeSideDto::New,
            &ChangeContentModeDto::Hunks,
        )
        .await
        .unwrap();
        let hunks = content.hunks.expect("untracked files serve hunks");
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].lines.len(), 1);
        assert_eq!(hunks[0].lines[0].text, "fn fresh() {}");
        assert!(hunks[0].lines[0].tokens.is_some());
    }
}
