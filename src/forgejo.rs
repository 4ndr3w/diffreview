//! Talking to a Forgejo (or Gitea) pull request over its REST API.
//!
//! A review opened from a pull request URL never shells out to `git`: the
//! metadata and the unified diff come from the instance's API, and line
//! comments are posted back as review comments. Everything here is offline
//! testable except the [`Client`], whose requests are plain HTTPS JSON.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use crate::git::{FileEntry, FileStatus, Review};

/// A pull request addressed by its web URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrRef {
    /// `scheme://host[:port]`, with no trailing slash.
    pub host: String,
    pub owner: String,
    pub repo: String,
    /// The pull request's number within the repository.
    pub index: u64,
}

impl PrRef {
    /// Parse `https://host/owner/repo/pulls/12` (or `/pull/12`) into a
    /// [`PrRef`], including links to the `/files` tab. A trailing slash,
    /// `#fragment` or `?query` is ignored.
    pub fn parse(url: &str) -> Result<Self, String> {
        let (host, path) = match url.split_once("://") {
            Some((scheme @ ("http" | "https"), rest)) => {
                let (authority, path) = match rest.find('/') {
                    Some(index) => (&rest[..index], &rest[index..]),
                    None => (rest, "/"),
                };
                if authority.is_empty() {
                    return Err(format!("pull request URL has no host: {url}"));
                }
                (format!("{scheme}://{authority}"), path.to_string())
            }
            _ => return Err(format!("not a pull request URL: {url}")),
        };
        // Drop a fragment or query, then any trailing slashes.
        let path = path.split(['#', '?']).next().unwrap_or("").to_string();
        let path = path.trim_end_matches('/');
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let invalid = || Err(format!("not a pull request URL: {url}"));
        let ([owner, repo, route, number] | [owner, repo, route, number, "files"]) =
            segments.as_slice()
        else {
            return invalid();
        };
        for segment in [*owner, *repo] {
            if segment == "." || segment == ".." {
                return invalid();
            }
        }
        if !matches!(*route, "pulls" | "pull") {
            return invalid();
        }
        let Ok(index) = number.parse::<u64>() else {
            return invalid();
        };
        if index == 0 {
            return invalid();
        }
        Ok(Self {
            host,
            owner: owner.to_string(),
            repo: repo.to_string(),
            index,
        })
    }

    /// The API root for this pull request, without a trailing slash.
    pub fn api_base(&self) -> String {
        format!(
            "{}/api/v1/repos/{}/{}/pulls/{}",
            self.host, self.owner, self.repo, self.index
        )
    }

    /// The URL the pull request is shown at in a browser.
    pub fn web_url(&self) -> String {
        format!(
            "{}/{}/{}/pulls/{}",
            self.host, self.owner, self.repo, self.index
        )
    }
}

/// Why talking to the instance failed. Messages never contain credentials.
#[derive(Debug)]
pub enum ForgejoError {
    /// The instance answered with a non-success status.
    Http(u16, String),
    /// The request could not be completed: DNS, TLS, timeout, or connection.
    Transport(String),
    /// A 2xx answer whose body was not what the API promises.
    BadResponse(String),
}

impl fmt::Display for ForgejoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ForgejoError::Http(status, message) => {
                write!(f, "forgejo returned {status}: {message}")
            }
            ForgejoError::Transport(message) => {
                write!(f, "could not reach forgejo: {message}")
            }
            ForgejoError::BadResponse(message) => {
                write!(f, "unexpected response from forgejo: {message}")
            }
        }
    }
}

impl std::error::Error for ForgejoError {}

/// Where a comment lives on the pull request once it has been posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Remote {
    /// The single-comment review the comment was posted in.
    pub review: u64,
    /// The comment itself, for editing and deleting later.
    pub comment: u64,
}

/// What the API said about the pull request itself.
#[derive(Debug, Clone)]
pub struct PullMeta {
    pub title: String,
    /// The author's login, when the instance reported one.
    pub user: String,
    /// The head commit's full SHA.
    pub head_sha: String,
    /// `open`, `closed`, or anything else the instance uses.
    pub state: String,
}

/// A REST client bound to one pull request. Cheap to clone into threads: the
/// underlying [`ureq::Agent`] is `Send + Sync`.
pub struct Client {
    agent: ureq::Agent,
    pr: PrRef,
    token: Option<String>,
}

impl Client {
    pub fn new(pr: PrRef, token: Option<String>) -> Self {
        // ureq 3 builds agents from a config; status codes are handled by hand
        // below so error bodies can be shown to the user.
        let mut config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(60)));
        if token.as_ref().is_some_and(|token| !token.trim().is_empty()) {
            // A saved credential is for the requested endpoint, never for a
            // URL chosen by its response (even another path on the same host).
            config = config.max_redirects(0);
        }
        let agent = ureq::Agent::from(config.build());
        Self { agent, pr, token }
    }

    pub fn pr(&self) -> &PrRef {
        &self.pr
    }

    /// Whether comments can be posted: writing needs a token, reading a
    /// public pull request does not.
    pub fn has_token(&self) -> bool {
        self.token
            .as_ref()
            .is_some_and(|token| !token.trim().is_empty())
    }

    /// Run one request and return its status and body as text.
    fn call(
        &self,
        method: Method,
        url: &str,
        body: Option<String>,
        accept: &str,
    ) -> Result<(u16, String), ForgejoError> {
        let token = self
            .token
            .as_deref()
            .filter(|token| !token.trim().is_empty())
            .map(str::to_string);
        // ureq 3 gives each builder its own type, so the shapes are spelled
        // out separately; `Post` and `Patch` share one.
        let response = match (method, body) {
            (Method::Get, None) => {
                let mut request = self.agent.get(url).header("Accept", accept);
                if let Some(token) = &token {
                    request = request.header("Authorization", format!("token {token}"));
                }
                request.call()
            }
            (Method::Delete, None) => {
                let mut request = self.agent.delete(url).header("Accept", accept);
                if let Some(token) = &token {
                    request = request.header("Authorization", format!("token {token}"));
                }
                request.call()
            }
            (Method::Post | Method::Patch, Some(body)) => {
                let base = match method {
                    Method::Patch => self.agent.patch(url),
                    _ => self.agent.post(url),
                };
                let mut request = base
                    .header("Accept", accept)
                    .header("Content-Type", "application/json");
                if let Some(token) = &token {
                    request = request.header("Authorization", format!("token {token}"));
                }
                request.send(body)
            }
            // No caller mixes a body with Get or Delete, or leaves Post and
            // Patch without one.
            _ => {
                return Err(ForgejoError::BadResponse(
                    "unsupported request shape".into(),
                ));
            }
        };
        let mut response = response.map_err(|error| ForgejoError::Transport(describe(&error)))?;
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .read_to_string()
            .map_err(|error| ForgejoError::Transport(error.to_string()))?;
        Ok((status, text))
    }

    fn get_json(&self, url: &str) -> Result<Value, ForgejoError> {
        let (status, text) = self.call(Method::Get, url, None, "application/json")?;
        parse_json(status, &text, url)
    }

    /// The pull request's own metadata.
    pub fn fetch_meta(&self) -> Result<PullMeta, ForgejoError> {
        let value = self.get_json(&self.pr.api_base())?;
        let title = value
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .ok_or_else(|| bad("the pull request has no title"))?;
        Ok(PullMeta {
            title: title.to_string(),
            user: value
                .pointer("/user/login")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            head_sha: value
                .pointer("/head/sha")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            state: value
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("open")
                .to_string(),
        })
    }

    /// The pull request's whole diff, in git unified-diff format.
    pub fn fetch_diff(&self) -> Result<String, ForgejoError> {
        let url = format!("{}.diff", self.pr.api_base());
        let (status, text) = self.call(Method::Get, &url, None, "text/plain")?;
        if !(200..300).contains(&status) {
            return Err(http_error(status, &text));
        }
        Ok(text)
    }

    /// Post one inline comment as a single-comment `COMMENT` review, and
    /// return where it landed. Only one of the two positions is set, mirroring
    /// which side of the diff the comment anchors to. Despite the API's name
    /// for them, positions are 1-based line numbers in that side's file.
    pub fn post_comment(
        &self,
        path: &str,
        body: &str,
        old_position: Option<u64>,
        new_position: Option<u64>,
    ) -> Result<Remote, ForgejoError> {
        let mut comment = serde_json::Map::new();
        comment.insert("path".into(), json!(path));
        comment.insert("body".into(), json!(body));
        if let Some(position) = old_position {
            comment.insert("old_position".into(), json!(position));
        }
        if let Some(position) = new_position {
            comment.insert("new_position".into(), json!(position));
        }
        let payload = json!({"event": "COMMENT", "comments": [comment]});
        let url = format!("{}/reviews", self.pr.api_base());
        let (status, text) = self.call(
            Method::Post,
            &url,
            Some(payload.to_string()),
            "application/json",
        )?;
        if !(200..300).contains(&status) {
            return Err(http_error(status, &text));
        }
        let review: Value =
            serde_json::from_str(&text).map_err(|_| bad("the new review was not valid JSON"))?;
        let review_id = review
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("the new review had no id"))?;
        // The comment's own id is needed to edit or delete it later. Some
        // versions embed the posted comments in the review; ask for them
        // when they are not there.
        let embedded = review
            .get("comments")
            .and_then(Value::as_array)
            .and_then(|comments| comments.last())
            .and_then(|comment| comment.get("id"))
            .and_then(Value::as_u64);
        let comment_id = match embedded {
            Some(id) => Some(id),
            None => {
                let url = format!("{}/reviews/{review_id}/comments", self.pr.api_base());
                let list = self.get_json(&url)?;
                list.as_array()
                    .and_then(|comments| comments.last())
                    .and_then(|comment| comment.get("id"))
                    .and_then(Value::as_u64)
            }
        };
        let comment_id = comment_id.ok_or_else(|| bad("the posted review contained no comment"))?;
        Ok(Remote {
            review: review_id,
            comment: comment_id,
        })
    }

    /// Replace the text of a comment that was posted earlier.
    pub fn edit_comment(&self, comment: u64, body: &str) -> Result<(), ForgejoError> {
        let url = format!(
            "{}/api/v1/repos/{}/{}/issues/comments/{}",
            self.pr.host, self.pr.owner, self.pr.repo, comment
        );
        let (status, text) = self.call(
            Method::Patch,
            &url,
            Some(json!({"body": body}).to_string()),
            "application/json",
        )?;
        if !(200..300).contains(&status) {
            return Err(http_error(status, &text));
        }
        Ok(())
    }

    /// Delete a comment that was posted earlier. The review that held it is
    /// removed too once no comments are left, so no empty shell remains.
    pub fn delete_comment(&self, remote: Remote) -> Result<(), ForgejoError> {
        // The dedicated review-comment route is the one that actually removes
        // a review comment: `DELETE /issues/comments/{id}` answers 204 while
        // leaving it in place on Forgejo. Gitea has no dedicated route and
        // answers 404; its generic route does remove review comments.
        let url = format!(
            "{}/reviews/{}/comments/{}",
            self.pr.api_base(),
            remote.review,
            remote.comment
        );
        let (status, text) = self.call(Method::Delete, &url, None, "application/json")?;
        if status == 404 {
            let url = format!(
                "{}/api/v1/repos/{}/{}/issues/comments/{}",
                self.pr.host, self.pr.owner, self.pr.repo, remote.comment
            );
            let (status, text) = self.call(Method::Delete, &url, None, "application/json")?;
            if !(200..300).contains(&status) {
                return Err(http_error(status, &text));
            }
        } else if !(200..300).contains(&status) {
            return Err(http_error(status, &text));
        }
        let list_url = format!("{}/reviews/{}/comments", self.pr.api_base(), remote.review);
        let remaining = self.get_json(&list_url).ok();
        let remaining = remaining.as_ref().and_then(Value::as_array);
        // Gitea before 1.24.6 answers 204 without deleting a review comment.
        if remaining.is_some_and(|comments| {
            comments
                .iter()
                .any(|comment| comment.get("id").and_then(Value::as_u64) == Some(remote.comment))
        }) {
            return Err(bad(
                "the instance accepted the delete but kept the comment; it may be too old",
            ));
        }
        // Best effort: an empty review left behind would show as noise.
        let review_is_now_empty = remaining.is_some_and(|comments| comments.is_empty());
        if review_is_now_empty {
            let review_url = format!("{}/reviews/{}", self.pr.api_base(), remote.review);
            let (status, _) = self.call(Method::Delete, &review_url, None, "application/json")?;
            // 404 only means the instance already dropped it.
            if !(200..300).contains(&status) && status != 404 {
                return Err(http_error(status, ""));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Method {
    Get,
    Post,
    Patch,
    Delete,
}

fn bad(message: &str) -> ForgejoError {
    ForgejoError::BadResponse(message.to_string())
}

fn parse_json(status: u16, text: &str, url: &str) -> Result<Value, ForgejoError> {
    if !(200..300).contains(&status) {
        return Err(http_error(status, text));
    }
    serde_json::from_str(text).map_err(|_| bad(format!("{url} did not answer with JSON").as_str()))
}

/// Turn a failed response into an error, keeping only the instance's own
/// message: bodies can be large or HTML, and headers are never shown.
fn http_error(status: u16, text: &str) -> ForgejoError {
    let message = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| value.get("message").cloned())
        .map(|message| match message {
            Value::String(message) => message,
            other => other.to_string(),
        })
        .unwrap_or_else(|| {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                format!("HTTP {status}")
            } else {
                trimmed.chars().take(200).collect()
            }
        });
    ForgejoError::Http(status, message)
}

/// A transport failure as a short message. ureq's own `Display` never quotes
/// request headers, so the token cannot leak through it.
fn describe(error: &ureq::Error) -> String {
    match error {
        ureq::Error::HostNotFound => "the host could not be resolved".to_string(),
        ureq::Error::Timeout(_) => "the request timed out".to_string(),
        ureq::Error::RedirectFailed => "the instance redirected a write request".to_string(),
        other => other.to_string(),
    }
}

/// Fetch the pull request and build the review its diff describes, plus the
/// client comments would be posted through. Nothing here runs `git`.
pub fn open(pr: &PrRef, token: Option<String>) -> Result<(Review, Client), ForgejoError> {
    let client = Client::new(pr.clone(), token);
    let meta = client.fetch_meta()?;
    let diff = client.fetch_diff()?;
    let files = parse_diff(&diff)?;
    let title = format!("#{} {}", pr.index, meta.title);
    let mut detail = format!("{}/{} · @{}", pr.owner, pr.repo, meta.user);
    if !meta.state.eq_ignore_ascii_case("open") {
        detail.push_str(&format!(" · {}", meta.state));
    }
    if meta.head_sha.len() >= 7 {
        detail.push_str(&format!(" · {}", &meta.head_sha[..7]));
    }
    let review = Review::pull_request(title, Some(detail), files);
    Ok((review, client))
}

/// One file's diff: its entry for the file list plus the raw patch segment.
pub type PrFile = (FileEntry, String);

/// Split a unified diff into per-file entries and their patch segments.
///
/// The format is exactly what `git diff` produces (and what the instance's
/// `.diff` route serves), so [`crate::split`] and [`crate::diff`] parse the
/// segments unchanged. Paths come from the `---`/`+++` header lines and the
/// rename markers, which is more robust than splitting the `diff --git` line
/// on spaces.
pub fn parse_diff(text: &str) -> Result<Vec<PrFile>, ForgejoError> {
    let mut files = Vec::new();
    let mut segment: Vec<&str> = Vec::new();
    let flush = |segment: &mut Vec<&str>, files: &mut Vec<PrFile>| -> Result<(), ForgejoError> {
        if segment.is_empty() {
            return Ok(());
        }
        files.push(parse_segment(segment)?);
        segment.clear();
        Ok(())
    };
    for line in text.lines() {
        if line.starts_with("diff --git ") {
            flush(&mut segment, &mut files)?;
            segment.push(line);
        } else if !segment.is_empty() {
            segment.push(line);
        }
        // Lines before the first `diff --git` are not part of any file.
    }
    flush(&mut segment, &mut files)?;
    Ok(files)
}

/// One `diff --git` segment: header lines, optional hunks, counts.
fn parse_segment(lines: &[&str]) -> Result<PrFile, ForgejoError> {
    let mut old_path: Option<PathBuf> = None;
    let mut new_path: Option<PathBuf> = None;
    let mut status = FileStatus::Modified;
    let mut binary = false;
    let mut added = 0u64;
    let mut removed = 0u64;
    let mut in_hunk = false;

    for line in lines {
        if let Some(header) = line.strip_prefix("diff --git ") {
            // Name both sides from the header itself; the `rename`, `copy`,
            // `---` and `+++` lines below confirm or refine it. Binary
            // segments have no other naming lines, so this is what saves them.
            if let Some((old, new)) = split_git_paths(header) {
                old_path = Some(old);
                new_path = Some(new);
            }
        } else if let Some(path) = strip_header(line, "rename from ") {
            old_path = Some(unquote(path));
            status = FileStatus::Renamed;
        } else if let Some(path) = strip_header(line, "rename to ") {
            new_path = Some(unquote(path));
            status = FileStatus::Renamed;
        } else if let Some(path) = strip_header(line, "copy from ") {
            old_path = Some(unquote(path));
            status = FileStatus::Copied;
        } else if let Some(path) = strip_header(line, "copy to ") {
            new_path = Some(unquote(path));
            status = FileStatus::Copied;
        } else if line.starts_with("new file mode ") {
            status = FileStatus::Added;
        } else if line.starts_with("deleted file mode ") {
            status = FileStatus::Deleted;
        } else if let Some(path) = strip_header(line, "--- ") {
            if path != "/dev/null" {
                old_path = Some(unquote(strip_prefix(path)));
            }
        } else if let Some(path) = strip_header(line, "+++ ") {
            if path != "/dev/null" {
                new_path = Some(unquote(strip_prefix(path)));
            }
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            binary = true;
        } else if line.starts_with("@@") {
            in_hunk = true;
        } else if in_hunk {
            match line.as_bytes().first() {
                // `---`/`+++` headers precede the first hunk, so inside one a
                // leading `-`/`+` is always a content line. `\ No newline`
                // markers count as neither.
                Some(b'+') => added += 1,
                Some(b'-') => removed += 1,
                _ => {}
            }
        }
    }

    let path = new_path
        .or(old_path.clone())
        .ok_or_else(|| bad("a diff segment named no file"))?;
    // A deletion keeps its path on the old side only; a rename reports both.
    let old_path = match status {
        FileStatus::Renamed | FileStatus::Copied => old_path,
        _ if matches!(status, FileStatus::Deleted) => None,
        _ => None,
    };
    Ok((
        FileEntry {
            status,
            path,
            old_path,
            added,
            removed,
            binary,
        },
        // Rebuild the segment exactly as served: lines joined with newlines.
        join_segment(lines),
    ))
}

/// Join a segment's lines back into patch text, ending with a newline when
/// the source did. Concatenating every file's text reproduces the whole diff.
fn join_segment(lines: &[&str]) -> String {
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// The rest of a `prefix` line, when it starts with the prefix.
fn strip_header<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.strip_prefix(prefix)
}

/// Drop the leading `a/` or `b/` git puts on header paths. Quoted paths keep
/// their quotes until [`unquote`]; a path that literally begins `a/` is
/// indistinguishable from the prefix, exactly as in git's own output.
fn strip_prefix(path: &str) -> &str {
    if path.len() > 2
        && (path.starts_with("a/") || path.starts_with("b/"))
        && !path.starts_with('"')
    {
        &path[2..]
    } else {
        path
    }
}

/// Split a `diff --git` header's two paths. Quoted paths are left to the
/// segment's other naming lines: git quotes exactly those with unusual
/// characters, and its own header is ambiguous for anything containing " b/".
fn split_git_paths(header: &str) -> Option<(PathBuf, PathBuf)> {
    let (old, new) = header.split_once(" b/")?;
    let old = old.strip_prefix("a/")?;
    if old.contains('"') || new.contains('"') {
        return None;
    }
    Some((PathBuf::from(old), PathBuf::from(new)))
}

/// Undo git's C-style quoting of paths with unusual characters.
fn unquote(path: &str) -> PathBuf {
    let Some(inner) = path.strip_prefix('"').and_then(|p| p.strip_suffix('"')) else {
        return PathBuf::from(path);
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    PathBuf::from(out)
}

/// Whether a line of the old or new file appears in the file's patch, so an
/// inline comment on it has something to anchor to. The server accepts any
/// line number, even one its diff view never shows.
///
/// Additions and context lines carry new-side numbers; deletions and context
/// lines carry old-side ones.
pub fn patch_contains_line(patch: &str, new_side: bool, line: u64) -> bool {
    let mut old_no = 0u64;
    let mut new_no = 0u64;
    let mut in_hunk = false;
    for raw in patch.lines() {
        if let Some(header) = raw.strip_prefix("@@") {
            // `@@ -old_start,count +new_start,count @@`; only the start
            // numbers matter. A malformed header simply stops matching.
            let mut parts = header.split_whitespace();
            let parse_start = |part: Option<&str>| -> Option<u64> {
                let part = part?.strip_prefix(['-', '+'])?;
                let count = part.split(',').next()?;
                count.parse().ok()
            };
            old_no = parse_start(parts.next()).map_or(old_no, |start| start.saturating_sub(1));
            new_no = parse_start(parts.next()).map_or(new_no, |start| start.saturating_sub(1));
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            // The file's header block.
            continue;
        }
        let (on_old, on_new) = match raw.as_bytes().first() {
            Some(b' ') => (true, true),
            Some(b'+') => (false, true),
            Some(b'-') => (true, false),
            // `\ No newline at end of file` is not a line of either file.
            _ => (false, false),
        };
        old_no += u64::from(on_old);
        new_no += u64::from(on_new);
        if (new_side && on_new && new_no == line) || (!new_side && on_old && old_no == line) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(url: &str) -> PrRef {
        PrRef::parse(url).expect("valid URL")
    }

    #[test]
    fn parses_pull_request_urls() {
        let reference = pr("https://github.com/4ndr3w/diffreview/pulls/12");
        assert_eq!(reference.host, "https://github.com");
        assert_eq!(reference.owner, "4ndr3w");
        assert_eq!(reference.repo, "diffreview");
        assert_eq!(reference.index, 12);
        // The singular form, a port, a trailing slash, fragments and queries.
        let variant = pr("http://localhost:3000/o/r/pull/7/#issue_activity");
        assert_eq!(variant.host, "http://localhost:3000");
        assert_eq!(variant.index, 7);
        assert_eq!(
            pr("https://h/o/r/pulls/1?wip=1").api_base(),
            "https://h/api/v1/repos/o/r/pulls/1"
        );
        assert_eq!(
            reference.web_url(),
            "https://github.com/4ndr3w/diffreview/pulls/12"
        );
    }

    #[test]
    fn parses_files_tab_links_as_the_same_pull_request() {
        let expected = pr("https://git.example.com/o/r/pulls/9");
        for url in [
            "https://git.example.com/o/r/pulls/9/files",
            "https://git.example.com/o/r/pulls/9/files/?w=1#diff-example",
            "https://git.example.com/o/r/pull/9/files",
        ] {
            let actual = pr(url);
            assert_eq!(actual, expected);
            assert_eq!(
                actual.api_base(),
                "https://git.example.com/api/v1/repos/o/r/pulls/9"
            );
            assert_eq!(actual.web_url(), "https://git.example.com/o/r/pulls/9");
        }
    }

    #[test]
    fn rejects_what_is_not_a_pull_request() {
        for url in [
            "https://github.com/4ndr3w/diffreview",
            "https://github.com/4ndr3w/diffreview/src/branch/main",
            "https://git.example.com/o/r/pulls/notanumber",
            "https://git.example.com/o/r/pulls/0",
            "https://git.example.com/o/r/pulls/0/files",
            "https://git.example.com/o/r/pulls/9/files/extra",
            "https://git.example.com/o/r/pulls/9/unrecognized",
            "https://git.example.com/o/r/tree/main",
            "ssh://git.example.com/o/r/pulls/1",
            "https:///o/r/pulls/1",
            "not a url",
        ] {
            assert!(PrRef::parse(url).is_err(), "{url}");
        }
    }

    const PATCH: &str = "\
diff --git a/src/calc.rs b/src/calc.rs
index 1234567..89abcde 100644
--- a/src/calc.rs
+++ b/src/calc.rs
@@ -1,5 +1,6 @@
 use std::fmt;
 
+pub const VERSION: &str = \"2\";
 pub fn add(a: i64, b: i64) -> i64 {
-    a + b
+    a.wrapping_add(b)
 }
diff --git a/notes.md b/notes.md
new file mode 100644
index 0000000..1111111
--- /dev/null
+++ b/notes.md
@@ -0,0 +1,2 @@
+# Notes
+first
diff --git a/old.md b/new.md
similarity index 90%
rename from old.md
rename to new.md
index 2222222..3333333 100644
--- a/old.md
+++ b/new.md
@@ -1,1 +1,1 @@
-then
+now
diff --git a/logo.png b/logo.png
index 4444444..5555555 100644
Binary files a/logo.png and b/logo.png differ
";

    #[test]
    fn splits_a_diff_into_files() {
        let files = parse_diff(PATCH).unwrap();
        assert_eq!(files.len(), 4);

        let (calc, calc_patch) = &files[0];
        assert_eq!(calc.status, FileStatus::Modified);
        assert_eq!(calc.path, PathBuf::from("src/calc.rs"));
        assert_eq!((calc.added, calc.removed), (2, 1));
        assert!(calc_patch.starts_with("diff --git a/src/calc.rs"));

        let (notes, _) = &files[1];
        assert_eq!(notes.status, FileStatus::Added);
        assert_eq!(notes.path, PathBuf::from("notes.md"));
        assert_eq!((notes.added, notes.removed), (2, 0));

        let (rename, _) = &files[2];
        assert_eq!(rename.status, FileStatus::Renamed);
        assert_eq!(rename.path, PathBuf::from("new.md"));
        assert_eq!(
            rename.old_path.as_deref(),
            Some(PathBuf::from("old.md").as_path())
        );

        let (logo, _) = &files[3];
        assert!(logo.binary);
        assert_eq!((logo.added, logo.removed), (0, 0));
    }

    #[test]
    fn segments_reassemble_into_the_whole_diff() {
        let files = parse_diff(PATCH).unwrap();
        let joined: String = files.iter().map(|(_, patch)| patch.as_str()).collect();
        // Everything but a trailing newline is preserved byte for byte.
        assert_eq!(joined.trim_end(), PATCH.trim_end());
    }

    #[test]
    fn an_empty_diff_has_no_files() {
        assert!(parse_diff("").unwrap().is_empty());
    }

    #[test]
    fn finds_lines_of_either_side_in_a_patch() {
        // The hunks start deep in the file and at different lines per side.
        let patch = "\
diff --git a/f.rs b/f.rs
--- a/f.rs
+++ b/f.rs
@@ -200,3 +210,3 @@
 ctx
-deleted
+added
 ctx
@@ -300 +310,2 @@
-old
+new
+last
\\ No newline at end of file
";
        for line in [200, 201, 202, 300] {
            assert!(patch_contains_line(patch, false, line), "old {line}");
        }
        for line in [210, 211, 212, 310, 311] {
            assert!(patch_contains_line(patch, true, line), "new {line}");
        }
        // Patch offsets, the gap between hunks, and lines past the end.
        for line in [1, 2, 199, 203, 299, 301] {
            assert!(!patch_contains_line(patch, false, line), "old {line}");
        }
        for line in [1, 2, 209, 213, 309, 312] {
            assert!(!patch_contains_line(patch, true, line), "new {line}");
        }
    }

    /// Run `act` against a local server that gives `answers` in order, and
    /// return its result with the requests as `METHOD path` and body.
    fn with_server<T>(
        answers: Vec<(u16, &'static str)>,
        act: impl FnOnce(Client) -> T,
    ) -> (T, Vec<(String, String)>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/o/r/pulls/1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, answer) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some(value) = header.to_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request = first.rsplit_once(' ').unwrap().0.to_string();
                seen.push((request, String::from_utf8(body).unwrap()));
                let length = if status == 204 {
                    String::new()
                } else {
                    format!("Content-Length: {}\r\n", answer.len())
                };
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\n{length}Connection: close\r\n\r\n{answer}"
                )
                .unwrap();
            }
            seen
        });
        let result = act(Client::new(pr(&url), Some("t".into())));
        (result, server.join().unwrap())
    }

    #[test]
    fn posts_file_line_numbers() {
        let (result, seen) = with_server(vec![(200, r#"{"id":7}"#), (200, r#"[{"id":9}]"#)], |c| {
            c.post_comment("f.rs", "hi", None, Some(211))
        });
        assert_eq!(
            result.unwrap(),
            Remote {
                review: 7,
                comment: 9
            }
        );
        let body: Value = serde_json::from_str(&seen[0].1).unwrap();
        assert_eq!(
            body["comments"],
            json!([{"path": "f.rs", "body": "hi", "new_position": 211}])
        );
    }

    #[test]
    fn deletes_through_the_generic_route_on_gitea() {
        let remote = Remote {
            review: 7,
            comment: 9,
        };
        let (result, seen) = with_server(
            vec![(404, "{}"), (204, ""), (200, "[]"), (204, "")],
            |client| client.delete_comment(remote),
        );
        result.unwrap();
        assert_eq!(seen[1].0, "DELETE /api/v1/repos/o/r/issues/comments/9");
        assert_eq!(seen[3].0, "DELETE /api/v1/repos/o/r/pulls/1/reviews/7");

        // A 204 that left the comment in place is a failure.
        let (result, _) = with_server(
            vec![(404, "{}"), (204, ""), (200, r#"[{"id":9}]"#)],
            |client| client.delete_comment(remote),
        );
        assert!(result.unwrap_err().to_string().contains("kept the comment"));
    }

    #[test]
    fn quoted_paths_are_unquoted() {
        let patch = "diff --git a/\"weird name.rs\" b/\"weird name.rs\"\n\
                     --- a/\"weird name.rs\"\n+++ b/\"weird name.rs\"\n\
                     @@ -1,1 +1,1 @@\n-a\n+b\n";
        let files = parse_diff(patch).unwrap();
        assert_eq!(files[0].0.path, PathBuf::from("weird name.rs"));
    }
}
