//! Talking to the `git` command line.
//!
//! Everything is shelled out to `git`; the only parsing done here is of
//! NUL-separated (`-z`) listing output, which is the most robust format git
//! offers for paths with unusual characters.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use crate::cli::{Options, Target};

/// Well-known hash of the empty tree, used as a fallback.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

#[derive(Debug)]
pub enum GitError {
    Io(std::io::Error),
    /// Git exited non-zero; the message is whatever git printed to stderr.
    Git(String),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitError::Io(error) => write!(f, "could not run git: {error}"),
            GitError::Git(message) => write!(f, "{}", message.trim_end()),
        }
    }
}

impl std::error::Error for GitError {}

impl From<std::io::Error> for GitError {
    fn from(error: std::io::Error) -> Self {
        GitError::Io(error)
    }
}

/// Run git with the given arguments and capture stdout.
fn git(args: &[OsString]) -> Result<Vec<u8>, GitError> {
    run(Command::new("git").args(args))
}

/// Run a prepared git command and capture stdout.
fn run(command: &mut Command) -> Result<Vec<u8>, GitError> {
    let output = command.output()?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stderr.is_empty() {
        return Err(GitError::Git(stderr));
    }
    let command: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    Err(GitError::Git(format!("git {} failed", command.join(" "))))
}

fn git_str(args: &[&str]) -> Result<String, GitError> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    Ok(String::from_utf8_lossy(&git(&args)?).into_owned())
}

/// The hash of the empty tree, computed once via `git mktree` with no input.
fn empty_tree() -> String {
    static CACHE: OnceLock<String> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut child = match Command::new("git")
                .arg("mktree")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
            {
                Ok(child) => child,
                Err(_) => return EMPTY_TREE.to_string(),
            };
            // Closing stdin immediately gives mktree an empty tree to hash.
            drop(child.stdin.take());
            match child.wait_with_output() {
                Ok(output) if output.status.success() => {
                    let hash = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if hash.is_empty() {
                        EMPTY_TREE.to_string()
                    } else {
                        hash
                    }
                }
                _ => EMPTY_TREE.to_string(),
            }
        })
        .clone()
}

/// A private copy of the index in which untracked files are marked
/// intent-to-add, so `git diff` reports them as new files. The user's own
/// index is never written. The copy is deleted when the last clone drops.
#[derive(Debug, Clone)]
struct ScratchIndex {
    dir: Arc<tempfile::TempDir>,
}

impl ScratchIndex {
    fn path(&self) -> PathBuf {
        self.dir.path().join("index")
    }

    /// Build the copy for the repository containing `cwd`, or return `None`
    /// when there are no untracked files and the real index will do.
    fn with_untracked(cwd: &Path) -> Result<Option<ScratchIndex>, GitError> {
        let git_in = |args: &[&str]| run(Command::new("git").current_dir(cwd).args(args));

        // `:/` covers the whole repository, as `git diff` does, even when run
        // from a subdirectory.
        let listing = git_in(&[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--full-name",
            "-z",
            "--",
            ":/",
        ])?;
        // A trailing slash marks a nested repository, which has no diff.
        let untracked: Vec<&[u8]> = listing
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty() && !path.ends_with(b"/"))
            .collect();
        if untracked.is_empty() {
            return Ok(None);
        }

        let text = |bytes: Vec<u8>| {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            text.trim_end_matches(['\r', '\n']).to_string()
        };
        let root = text(git_in(&["rev-parse", "--show-toplevel"])?);
        let source = cwd.join(text(git_in(&["rev-parse", "--git-path", "index"])?));

        let scratch = ScratchIndex {
            dir: Arc::new(tempfile::tempdir()?),
        };
        // A repository with nothing added yet has no index file.
        if source.exists() {
            let bytes = std::fs::read(&source)?;
            std::fs::write(scratch.path(), bytes)?;
            // Git compares file times with the index's own to spot edits made
            // right after it was written; a newer copy would hide them.
            let modified = std::fs::metadata(&source)?.modified()?;
            std::fs::File::options()
                .write(true)
                .open(scratch.path())?
                .set_modified(modified)?;
        }
        let paths = scratch.dir.path().join("untracked");
        std::fs::write(&paths, untracked.join(&0))?;
        run(Command::new("git")
            .current_dir(root)
            .env("GIT_INDEX_FILE", scratch.path())
            .args(["--literal-pathspecs", "add", "--intent-to-add", "--sparse"])
            .arg("--pathspec-file-nul")
            .arg("--pathspec-from-file")
            .arg(&paths))?;
        Ok(Some(scratch))
    }
}

/// What a [`Review`] is diffing, in a form that maps onto git arguments.
#[derive(Debug, Clone)]
enum Scope {
    /// `git diff <revs...>` — one or two revisions, or a range expression.
    Revs(Vec<String>),
    /// `git diff --cached`.
    Staged,
    /// `git diff`, through a scratch index when there are untracked files.
    Worktree(Option<ScratchIndex>),
    /// A forgejo pull request: each file's entry with its patch segment, as
    /// fetched over the instance's API. No git command runs for this scope.
    PullRequest(Vec<(FileEntry, String)>),
}

/// A resolved review: the header text plus everything needed to fetch diffs.
#[derive(Debug, Clone)]
pub struct Review {
    pub title: String,
    pub detail: Option<String>,
    scope: Scope,
    context: u32,
    ignore_all_space: bool,
    no_renames: bool,
}

/// The single letter shown next to a file in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Unmerged,
    Unknown,
}

impl FileStatus {
    pub fn from_code(code: char) -> Self {
        match code {
            'A' => FileStatus::Added,
            'M' => FileStatus::Modified,
            'D' => FileStatus::Deleted,
            'R' => FileStatus::Renamed,
            'C' => FileStatus::Copied,
            'T' => FileStatus::TypeChanged,
            'U' => FileStatus::Unmerged,
            _ => FileStatus::Unknown,
        }
    }

    pub fn letter(self) -> char {
        match self {
            FileStatus::Added => 'A',
            FileStatus::Modified => 'M',
            FileStatus::Deleted => 'D',
            FileStatus::Renamed => 'R',
            FileStatus::Copied => 'C',
            FileStatus::TypeChanged => 'T',
            FileStatus::Unmerged => 'U',
            FileStatus::Unknown => '?',
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FileStatus::Added => "added",
            FileStatus::Modified => "modified",
            FileStatus::Deleted => "deleted",
            FileStatus::Renamed => "renamed",
            FileStatus::Copied => "copied",
            FileStatus::TypeChanged => "type changed",
            FileStatus::Unmerged => "unmerged",
            FileStatus::Unknown => "unknown",
        }
    }
}

/// One changed file, as reported by `git diff --raw`/`--numstat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub status: FileStatus,
    /// The path to diff; for renames this is the new path.
    pub path: PathBuf,
    /// The pre-rename path, when git reported a rename or copy.
    pub old_path: Option<PathBuf>,
    pub added: u64,
    pub removed: u64,
    /// Git reported `- -` in numstat: a binary file with no line counts.
    pub binary: bool,
}

impl FileEntry {
    /// Split the path into a (dim) directory prefix and the file name, e.g.
    /// `src/main.rs` becomes `("src/", "main.rs")`.
    pub fn split_path(&self) -> (String, String) {
        let path = self.path.to_string_lossy();
        match path.rfind('/') {
            Some(index) => (path[..=index].to_string(), path[index + 1..].to_string()),
            None => (String::new(), path.into_owned()),
        }
    }
}

impl Review {
    /// Options shared by every `git diff` invocation.
    fn options(&self) -> Vec<OsString> {
        let mut args = vec![
            OsString::from("diff"),
            OsString::from("--no-color"),
            OsString::from("--no-ext-diff"),
            OsString::from("--no-textconv"),
            // Pin the prefixes so `diff.noprefix` or `diff.mnemonicPrefix` in
            // the user's config cannot change the `diff --git` lines that
            // [`crate::split`] parses.
            OsString::from("--src-prefix=a/"),
            OsString::from("--dst-prefix=b/"),
        ];
        if self.ignore_all_space {
            args.push(OsString::from("-w"));
        }
        if self.no_renames {
            args.push(OsString::from("--no-renames"));
        }
        args
    }

    /// The revision arguments (or `--cached`) for this review's scope.
    fn scope_args(&self) -> Vec<OsString> {
        match &self.scope {
            Scope::Revs(revs) => revs.iter().map(OsString::from).collect(),
            Scope::Staged => vec![OsString::from("--cached")],
            Scope::Worktree(_) => Vec::new(),
            // Never reached: a pull request scope issues no git commands.
            Scope::PullRequest(_) => Vec::new(),
        }
    }

    /// Run a `git diff` for this review, against its scratch index if any.
    fn git(&self, args: &[OsString]) -> Result<Vec<u8>, GitError> {
        let mut command = Command::new("git");
        command.args(args);
        if let Scope::Worktree(Some(index)) = &self.scope {
            command.env("GIT_INDEX_FILE", index.path());
        }
        run(&mut command)
    }

    /// A review of a forgejo pull request. The diff was fetched over the
    /// instance's API, so every listing and patch below is served from
    /// memory instead of git.
    pub fn pull_request(
        title: String,
        detail: Option<String>,
        files: Vec<(FileEntry, String)>,
    ) -> Review {
        Review {
            title,
            detail,
            scope: Scope::PullRequest(files),
            // The instance chooses the diff's shape; these stay inert.
            context: 3,
            ignore_all_space: false,
            no_renames: false,
        }
    }

    /// The stored patch of one file of a pull request review, matched by its
    /// displayed path. `None` for git scopes or unknown paths.
    pub fn pull_request_patch(&self, path: &str) -> Option<&str> {
        match &self.scope {
            Scope::PullRequest(files) => files
                .iter()
                .find(|(entry, _)| entry.path.to_string_lossy() == path)
                .map(|(_, patch)| patch.as_str()),
            _ => None,
        }
    }
}

/// Resolve the command line options into a [`Review`], verifying revisions
/// up front so bad arguments fail before the terminal is touched.
pub fn review(options: &Options) -> Result<Review, GitError> {
    let (scope, title, detail) = match &options.target {
        // Pull requests are resolved by `crate::forgejo::open` before this is
        // called; reaching here would mean the routing was broken.
        Target::PullRequest(_) => {
            return Err(GitError::Git(
                "a pull request review must not be resolved through git".to_string(),
            ));
        }
        Target::Commit(rev) => {
            verify_commit(rev)?;
            // A root commit has no parent: diff it against the empty tree.
            let base = parent_of(rev)?.unwrap_or_else(empty_tree);
            let short = git_str(&["rev-parse", "--short", rev])?.trim().to_string();
            let subject = git_str(&["log", "-1", "--format=%s", rev])?
                .trim()
                .to_string();
            (
                Scope::Revs(vec![base, rev.clone()]),
                format!("{rev} ({short})"),
                Some(subject),
            )
        }
        Target::TwoRevs(a, b) => {
            verify_commit(a)?;
            verify_commit(b)?;
            (
                Scope::Revs(vec![a.clone(), b.clone()]),
                format!("{a}..{b}"),
                None,
            )
        }
        Target::Range(expr) => (Scope::Revs(vec![expr.clone()]), expr.clone(), None),
        Target::Staged => (
            Scope::Staged,
            "staged".to_string(),
            Some("changes in the index".to_string()),
        ),
        Target::Worktree => (
            Scope::Worktree(ScratchIndex::with_untracked(Path::new("."))?),
            "worktree".to_string(),
            Some("unstaged changes and new files".to_string()),
        ),
    };
    Ok(Review {
        title,
        detail,
        scope,
        context: options.context,
        ignore_all_space: options.ignore_all_space,
        no_renames: options.no_renames,
    })
}

/// A [`Review`] that needs no repository, for tests that only render.
#[cfg(test)]
pub fn synthetic_review(title: &str) -> Review {
    Review {
        title: title.to_string(),
        detail: None,
        scope: Scope::Worktree(None),
        context: 3,
        ignore_all_space: false,
        no_renames: false,
    }
}

/// A changed file for tests that only render.
#[cfg(test)]
pub fn synthetic_file(path: &str, added: u64, removed: u64) -> FileEntry {
    FileEntry {
        status: FileStatus::Modified,
        path: PathBuf::from(path),
        old_path: None,
        added,
        removed,
        binary: false,
    }
}

/// Fail unless `rev` resolves to a commit.
fn verify_commit(rev: &str) -> Result<(), GitError> {
    let args: Vec<OsString> = ["rev-parse", "--verify", "--quiet"]
        .iter()
        .map(OsString::from)
        .chain([OsString::from(format!("{rev}^{{commit}}"))])
        .collect();
    let output = Command::new("git").args(&args).output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::Git(format!(
            "not a commit or unknown revision: {rev}"
        )))
    }
}

/// The parent of `rev`, or `None` for root commits.
fn parent_of(rev: &str) -> Result<Option<String>, GitError> {
    let args: Vec<OsString> = ["rev-parse", "--verify", "--quiet"]
        .iter()
        .map(OsString::from)
        .chain([OsString::from(format!("{rev}^"))])
        .collect();
    let output = Command::new("git").args(&args).output()?;
    if output.status.success() {
        Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        ))
    } else {
        Ok(None)
    }
}

/// List the files changed by the review.
pub fn files(review: &Review) -> Result<Vec<FileEntry>, GitError> {
    if let Scope::PullRequest(files) = &review.scope {
        return Ok(files.iter().map(|(entry, _)| entry.clone()).collect());
    }
    let mut raw_args = review.options();
    raw_args.extend(review.scope_args());
    raw_args.push(OsString::from("--raw"));
    raw_args.push(OsString::from("-z"));
    let raw = review.git(&raw_args)?;

    let mut num_args = review.options();
    num_args.extend(review.scope_args());
    num_args.push(OsString::from("--numstat"));
    num_args.push(OsString::from("-z"));
    let numstat = review.git(&num_args)?;

    Ok(join_raw_numstat(
        &parse_raw_z(&raw),
        &parse_numstat_z(&numstat),
    ))
}

/// The unified diff of one file, as raw git output.
pub fn file_diff(review: &Review, entry: &FileEntry) -> Result<String, GitError> {
    if let Scope::PullRequest(files) = &review.scope {
        return files
            .iter()
            .find(|(stored, _)| stored.path == entry.path)
            .map(|(_, patch)| patch.clone())
            .ok_or_else(|| {
                GitError::Git(format!(
                    "the pull request's diff has no patch for {}",
                    entry.path.display()
                ))
            });
    }
    let mut args = review.options();
    args.push(OsString::from(format!("--unified={}", review.context)));
    args.push(OsString::from("--full-index"));
    args.extend(review.scope_args());
    args.push(OsString::from("--"));
    // For renames, include both paths so git can pair them up.
    if let Some(old) = &entry.old_path {
        args.push(literal_pathspec(old));
    }
    args.push(literal_pathspec(&entry.path));
    let output = review.git(&args)?;
    Ok(String::from_utf8_lossy(&output).into_owned())
}

pub fn has_blob_snapshots(review: &Review) -> bool {
    matches!(review.scope, Scope::Revs(_) | Scope::Staged)
}

/// The patch already records the exact endpoints Git compared (including
/// merge bases, renames and index snapshots). Don't resolve moving refs again.
pub fn patch_blob_ids(line: &str) -> Option<(&str, &str)> {
    let mut fields = line.strip_prefix("index ")?.split_whitespace();
    let (old, new) = fields.next()?.split_once("..")?;
    let is_id = |id: &str| matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit());
    if old.len() != new.len()
        || !is_id(old)
        || !is_id(new)
        || !fields.next().is_none_or(is_regular_mode)
    {
        return None;
    }
    Some((old, new))
}

pub fn is_regular_mode(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

pub fn read_blob(id: &str, limit: usize) -> Result<String, &'static str> {
    if id.bytes().all(|b| b == b'0') {
        return Ok(String::new());
    }
    // Resolve only object IDs, not a ref that happens to share the prefix.
    let prefix = format!("--disambiguate={id}");
    let resolve = git_str(&["rev-parse", &prefix]).map_err(|_| "source blob unavailable")?;
    let mut matches = resolve.lines();
    let oid = matches.next().ok_or("source blob unavailable")?;
    if matches.next().is_some() {
        return Err("ambiguous source blob");
    }
    let size = git_str(&["cat-file", "-s", oid]).map_err(|_| "source blob unavailable")?;
    let size = size
        .trim()
        .parse::<usize>()
        .map_err(|_| "invalid blob size")?;
    if size > limit {
        return Err("file too large");
    }
    let bytes = git(&["cat-file".into(), "blob".into(), oid.into()])
        .map_err(|_| "source blob unavailable")?;
    if bytes.contains(&0) {
        return Err("binary source");
    }
    String::from_utf8(bytes).map_err(|_| "non-UTF-8 source")
}

/// A pathspec that names exactly `path`, relative to the repository root.
///
/// `git diff --raw` reports root-relative paths, but plain pathspecs are read
/// relative to the current directory and may contain glob characters, so
/// `top` and `literal` magic are both needed to name the file reliably.
fn literal_pathspec(path: &Path) -> OsString {
    let mut spec = OsString::from(":(top,literal)");
    spec.push(path.as_os_str());
    spec
}

/// Every file's diff as one patch, which is what the model reads and what the
/// split is cut from.
pub fn full_patch(review: &Review) -> Result<String, GitError> {
    if let Scope::PullRequest(files) = &review.scope {
        return Ok(files.iter().map(|(_, patch)| patch.as_str()).collect());
    }
    let mut args = review.options();
    args.push(OsString::from(format!("--unified={}", review.context)));
    args.push(OsString::from("--full-index"));
    args.extend(review.scope_args());
    let output = review.git(&args)?;
    Ok(String::from_utf8_lossy(&output).into_owned())
}

/// Parse `git diff --raw -z`.
///
/// Each record is a header token followed by one path token, or two path
/// tokens for renames/copies:
///
/// ```text
/// :100644 100644 abc1234 def5678 M\0src/main.rs\0
/// :100644 100644 abc1234 abc1234 R100\0old.md\0new.md\0
/// ```
fn parse_raw_z(out: &[u8]) -> Vec<(char, Option<PathBuf>, PathBuf)> {
    let tokens: Vec<&[u8]> = out.split(|byte| *byte == 0).collect();
    let mut entries = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let header = tokens[index];
        index += 1;
        if header.is_empty() {
            continue;
        }
        let header = String::from_utf8_lossy(header);
        // `:<src mode> <dst mode> <src sha> <dst sha> <status>`
        let status_field = header.split(' ').nth(4).unwrap_or("");
        let code = status_field.chars().next().unwrap_or('?');
        let take = |index: &mut usize| -> PathBuf {
            let token = tokens.get(*index).copied().unwrap_or(b"");
            *index += 1;
            PathBuf::from(String::from_utf8_lossy(token).into_owned())
        };
        let (old_path, path) = if matches!(code, 'R' | 'C') {
            (Some(take(&mut index)), take(&mut index))
        } else {
            (None, take(&mut index))
        };
        entries.push((code, old_path, path));
    }
    entries
}

/// Parse `git diff --numstat -z` into `(old, new, added, deleted)` tuples.
///
/// Renames carry an empty path field followed by two NUL-separated paths;
/// binary files report `-` for both counts.
fn parse_numstat_z(out: &[u8]) -> Vec<(PathBuf, PathBuf, Option<u64>, Option<u64>)> {
    let tokens: Vec<&[u8]> = out.split(|byte| *byte == 0).collect();
    let mut entries = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        index += 1;
        if token.is_empty() {
            continue;
        }
        let token = String::from_utf8_lossy(token);
        let mut fields = token.split('\t');
        let added = fields.next().and_then(parse_count);
        let removed = fields.next().and_then(parse_count);
        let path_field = fields.next().unwrap_or("");
        if path_field.is_empty() {
            // Rename: the two paths follow as separate NUL-separated tokens.
            let old = tokens.get(index).copied().unwrap_or(b"");
            let new = tokens.get(index + 1).copied().unwrap_or(b"");
            index += 2;
            entries.push((
                PathBuf::from(String::from_utf8_lossy(old).into_owned()),
                PathBuf::from(String::from_utf8_lossy(new).into_owned()),
                added,
                removed,
            ));
        } else {
            let path = PathBuf::from(path_field);
            entries.push((path.clone(), path, added, removed));
        }
    }
    entries
}

fn parse_count(field: &str) -> Option<u64> {
    if field == "-" {
        None
    } else {
        field.parse().ok()
    }
}

/// Merge the status records with the line counts, matching renames by their
/// `(old, new)` path pair and everything else by path.
fn join_raw_numstat(
    raw: &[(char, Option<PathBuf>, PathBuf)],
    numstat: &[(PathBuf, PathBuf, Option<u64>, Option<u64>)],
) -> Vec<FileEntry> {
    use std::collections::HashMap;

    type Counts<'a> = HashMap<(&'a Path, &'a Path), (Option<u64>, Option<u64>)>;
    let mut counts: Counts<'_> = HashMap::with_capacity(numstat.len());
    for (old, new, added, removed) in numstat {
        counts.insert((old, new), (*added, *removed));
    }

    raw.iter()
        .map(|(code, old_path, path)| {
            let key = (old_path.as_deref().unwrap_or(path), path.as_path());
            let (added, removed) = counts.get(&key).copied().unwrap_or((None, None));
            FileEntry {
                status: FileStatus::from_code(*code),
                path: path.clone(),
                old_path: old_path.clone(),
                added: added.unwrap_or(0),
                removed: removed.unwrap_or(0),
                binary: added.is_none() && removed.is_none(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z(parts: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for part in parts {
            out.extend_from_slice(part);
            out.push(0);
        }
        out
    }

    #[test]
    fn parses_raw_plain_and_rename() {
        let out = z(&[
            b":000000 100644 0000000 3e75765 A",
            b"NEW.md",
            b":100644 100644 ce01362 ce01362 R100",
            b"README.md",
            b"readme.md",
            b":100644 100644 9027818 755fa99 M",
            b"src/main.rs",
        ]);
        assert_eq!(
            parse_raw_z(&out),
            vec![
                ('A', None, PathBuf::from("NEW.md")),
                (
                    'R',
                    Some(PathBuf::from("README.md")),
                    PathBuf::from("readme.md")
                ),
                ('M', None, PathBuf::from("src/main.rs")),
            ]
        );
    }

    #[test]
    fn parses_numstat_binary_and_rename() {
        let out = z(&[
            b"1\t0\tNEW.md",
            b"0\t0\t",
            b"README.md",
            b"readme.md",
            b"-\t-\tlogo.png",
        ]);
        assert_eq!(
            parse_numstat_z(&out),
            vec![
                (
                    PathBuf::from("NEW.md"),
                    PathBuf::from("NEW.md"),
                    Some(1),
                    Some(0)
                ),
                (
                    PathBuf::from("README.md"),
                    PathBuf::from("readme.md"),
                    Some(0),
                    Some(0)
                ),
                (
                    PathBuf::from("logo.png"),
                    PathBuf::from("logo.png"),
                    None,
                    None
                ),
            ]
        );
    }

    #[test]
    fn joins_statuses_with_counts() {
        let raw = vec![(
            'R',
            Some(PathBuf::from("old.txt")),
            PathBuf::from("new.txt"),
        )];
        let numstat = vec![(
            PathBuf::from("old.txt"),
            PathBuf::from("new.txt"),
            Some(3),
            Some(1),
        )];
        let joined = join_raw_numstat(&raw, &numstat);
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].status, FileStatus::Renamed);
        assert_eq!(joined[0].path, PathBuf::from("new.txt"));
        assert_eq!(joined[0].old_path, Some(PathBuf::from("old.txt")));
        assert_eq!(joined[0].added, 3);
        assert_eq!(joined[0].removed, 1);
        assert!(!joined[0].binary);
    }

    #[test]
    fn missing_counts_mean_binary() {
        let raw = vec![('M', None, PathBuf::from("logo.png"))];
        let numstat = vec![(
            PathBuf::from("logo.png"),
            PathBuf::from("logo.png"),
            None,
            None,
        )];
        let joined = join_raw_numstat(&raw, &numstat);
        assert!(joined[0].binary);
        assert_eq!(joined[0].added, 0);
    }

    #[test]
    fn status_round_trips() {
        for code in ['A', 'M', 'D', 'R', 'C', 'T', 'U'] {
            let status = FileStatus::from_code(code);
            assert_eq!(status.letter(), code);
            assert!(!status.label().is_empty());
        }
        assert_eq!(FileStatus::from_code('X'), FileStatus::Unknown);
        assert_eq!(FileStatus::Unknown.letter(), '?');
    }

    #[test]
    fn splits_path_into_directory_and_name() {
        let entry = FileEntry {
            status: FileStatus::Modified,
            path: PathBuf::from("src/app/main.rs"),
            old_path: None,
            added: 0,
            removed: 0,
            binary: false,
        };
        assert_eq!(
            entry.split_path(),
            ("src/app/".to_string(), "main.rs".to_string())
        );

        let root = FileEntry {
            path: PathBuf::from("README.md"),
            ..entry.clone()
        };
        assert_eq!(root.split_path(), (String::new(), "README.md".to_string()));
    }

    #[test]
    fn empty_diff_lists_nothing() {
        assert!(parse_raw_z(b"").is_empty());
        assert!(parse_numstat_z(b"").is_empty());
    }

    /// A pull request review serves everything from memory: the listings and
    /// patches come from what the API returned, and no git command runs.
    #[test]
    fn pull_request_scope_never_calls_git() {
        let entry = FileEntry {
            status: FileStatus::Added,
            path: PathBuf::from("notes.md"),
            old_path: None,
            added: 2,
            removed: 0,
            binary: false,
        };
        let patch = "diff --git a/notes.md b/notes.md\n--- /dev/null\n+++ b/notes.md\n".to_string();
        let review = Review::pull_request(
            "#1 Notes".into(),
            None,
            vec![(entry.clone(), patch.clone())],
        );

        let files = files(&review).unwrap();
        assert_eq!(files, vec![entry.clone()]);
        assert_eq!(file_diff(&review, &files[0]).unwrap(), patch);
        assert_eq!(full_patch(&review).unwrap(), patch);
        assert_eq!(review.pull_request_patch("notes.md"), Some(patch.as_str()));
        assert_eq!(review.pull_request_patch("other.md"), None);

        let missing = FileEntry {
            path: PathBuf::from("other.md"),
            ..entry.clone()
        };
        assert!(file_diff(&review, &missing).is_err());
    }

    #[test]
    fn untracked_files_are_diffed_without_touching_the_index() {
        let repo = tempfile::tempdir().unwrap();
        let sub = repo.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let git_in =
            |args: &[&str]| run(Command::new("git").current_dir(repo.path()).args(args)).unwrap();
        git_in(&["init", "-q"]);
        assert!(ScratchIndex::with_untracked(&sub).unwrap().is_none());

        std::fs::write(repo.path().join(".gitignore"), "ignored\n").unwrap();
        git_in(&["add", ".gitignore"]);
        std::fs::write(repo.path().join("ignored"), "x\n").unwrap();
        std::fs::write(repo.path().join("new [1].txt"), "one\n").unwrap();
        std::fs::write(sub.join("b.txt"), "two\n").unwrap();
        let before = std::fs::read(repo.path().join(".git/index")).unwrap();

        // From a subdirectory, to check the whole repository is covered.
        let index = ScratchIndex::with_untracked(&sub).unwrap().unwrap();
        let out = run(Command::new("git")
            .current_dir(&sub)
            .env("GIT_INDEX_FILE", index.path())
            .args(["diff", "--raw", "-z"]))
        .unwrap();
        assert_eq!(
            parse_raw_z(&out),
            vec![
                ('A', None, PathBuf::from("new [1].txt")),
                ('A', None, PathBuf::from("sub/b.txt")),
            ]
        );
        let after = std::fs::read(repo.path().join(".git/index")).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn a_pull_request_target_is_refused_by_git_resolution() {
        let options = Options {
            target: crate::cli::Target::PullRequest(
                crate::forgejo::PrRef::parse("https://git.example.com/o/r/pulls/1").unwrap(),
            ),
            ..Default::default()
        };
        assert!(review(&options).is_err());
    }
}
