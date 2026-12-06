//! Difftastic's output only decorates canonical Git patch rows.
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    ops::Range,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::diff::{DiffLine, LineKind};

/// Difftastic's own default `--byte-limit`; past it there is no structural diff.
/// Below it, the timeout and difft's graph limit bound the cost.
pub const BYTE_LIMIT: usize = 1_000_000;
const OUTPUT_LIMIT: u64 = 32 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
type Failure = &'static str;

#[derive(Debug)]
pub struct Syntax {
    old: Side,
    new: Side,
    unchanged: bool,
}

#[derive(Debug)]
struct Side {
    lines: Vec<String>,
    changed: Vec<Vec<Range<usize>>>,
}

impl Side {
    fn new(source: &str) -> Self {
        let lines: Vec<_> = source.split('\n').map(str::to_owned).collect();
        let changed = vec![Vec::new(); lines.len()];
        Self { lines, changed }
    }

    fn spans(&self, number: u64, text: &str) -> Option<&[Range<usize>]> {
        let i = usize::try_from(number.checked_sub(1)?).ok()?;
        (self.lines.get(i)? == text).then(|| self.changed[i].as_slice())
    }

    fn add(&mut self, row: Row) -> Result<(), Failure> {
        let line = self
            .lines
            .get(row.line_number)
            .ok_or("invalid difft line")?;
        for change in row.changes {
            let range = change.start..change.end;
            if range.is_empty() || line.get(range.clone()) != Some(change.content.as_str()) {
                return Err("difft spans do not match source");
            }
            self.changed[row.line_number].push(range);
        }
        Ok(())
    }

    fn finish(&mut self) {
        for line in &mut self.changed {
            line.sort_unstable_by_key(|r| (r.start, r.end));
        }
    }

    fn whole_file(&mut self) {
        for (line, spans) in self.lines.iter().zip(&mut self.changed) {
            if !line.is_empty() {
                spans.push(0..line.len());
            }
        }
    }
}

impl Syntax {
    pub fn spans(&self, row: &DiffLine) -> Option<&[Range<usize>]> {
        match row.kind {
            LineKind::Deletion => self.old.spans(row.old_no?, &row.text),
            LineKind::Addition => self.new.spans(row.new_no?, &row.text),
            _ => None,
        }
    }

    pub fn is_unchanged(&self) -> bool {
        self.unchanged
    }
}

#[derive(Deserialize)]
struct Report {
    language: String,
    status: Status,
    #[serde(default)]
    chunks: Vec<Vec<Pair>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Changed,
    Unchanged,
    Created,
    Deleted,
}

#[derive(Deserialize)]
struct Pair {
    lhs: Option<Row>,
    rhs: Option<Row>,
}

#[derive(Deserialize)]
struct Row {
    line_number: usize,
    changes: Vec<Change>,
}

#[derive(Deserialize)]
struct Change {
    start: usize,
    end: usize,
    content: String,
}

fn decode(data: &[u8], old: &str, new: &str) -> Result<Syntax, Failure> {
    // Single-file JSON is an object in the tested release. Unknown schemas
    // fail closed, as do columns that don't match source byte-for-byte.
    let report: Report = serde_json::from_slice(data).map_err(|_| "invalid difft JSON")?;
    if report.language == "Text"
        || report.language.starts_with("Text (")
        || report.language == "Binary"
    {
        return Err("difft did not produce a structural diff");
    }
    let mut result = Syntax {
        old: Side::new(old),
        new: Side::new(new),
        unchanged: false,
    };
    match report.status {
        Status::Unchanged => result.unchanged = true,
        Status::Created if old.is_empty() => result.new.whole_file(),
        Status::Deleted if new.is_empty() => result.old.whole_file(),
        Status::Changed if !report.chunks.is_empty() => {
            for pair in report.chunks.into_iter().flatten() {
                if let Some(row) = pair.lhs {
                    result.old.add(row)?;
                }
                if let Some(row) = pair.rhs {
                    result.new.add(row)?;
                }
            }
            result.old.finish();
            result.new.finish();
            if result
                .old
                .changed
                .iter()
                .chain(&result.new.changed)
                .all(Vec::is_empty)
            {
                return Err("difft reported no usable spans");
            }
        }
        _ => return Err("unexpected difft status"),
    }
    Ok(result)
}

pub fn compare(path: &Path, old: &str, new: &str) -> Result<Syntax, Failure> {
    compare_with(OsStr::new("difft"), path, old, new, TIMEOUT)
}

fn compare_with(
    program: &OsStr,
    path: &Path,
    old: &str,
    new: &str,
    timeout: Duration,
) -> Result<Syntax, Failure> {
    if old.len().max(new.len()) > BYTE_LIMIT {
        return Err("file too large");
    }
    let name = path.file_name().ok_or("missing filename")?;
    // Match the patch parser's CRLF normalization without changing tabs or Unicode.
    let (old, new) = (old.replace("\r\n", "\n"), new.replace("\r\n", "\n"));
    let temp = tempfile::tempdir().map_err(|_| "could not create difft workspace")?;
    let stage = |dir, text: &str| {
        let dir = temp.path().join(dir);
        std::fs::create_dir(&dir)?;
        let file = dir.join(name);
        std::fs::write(&file, text)?;
        Ok::<_, io::Error>(file)
    };
    let left = stage("old", &old).map_err(|_| "could not stage difft input")?;
    let right = stage("new", &new).map_err(|_| "could not stage difft input")?;
    let output = temp.path().join("result.json");
    let stdout = File::create(&output).map_err(|_| "could not stage difft output")?;
    let mut command = Command::new(program);
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("DFT_")
        {
            command.env_remove(key);
        }
    }
    let mut child = command
        .env("DFT_UNSTABLE", "yes")
        .args(["--display", "json", "--color", "never", "--"])
        .arg(left)
        .arg(right)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                "difft not found on PATH"
            } else {
                "could not run difft"
            }
        })?;
    let start = Instant::now();
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break Ok(()),
            Ok(Some(_)) => break Err("difft failed"),
            Err(_) => break Err("could not wait for difft"),
            Ok(None) => {}
        }
        if start.elapsed() >= timeout {
            break Err("difft timed out");
        }
        if output.metadata().is_ok_and(|m| m.len() > OUTPUT_LIMIT) {
            break Err("difft output too large");
        }
        thread::sleep(Duration::from_millis(10));
    };
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result?;
    let mut data = Vec::new();
    File::open(&output)
        .and_then(|f| f.take(OUTPUT_LIMIT + 1).read_to_end(&mut data))
        .map_err(|_| "could not read difft output")?;
    if data.len() as u64 > OUTPUT_LIMIT {
        return Err("difft output too large");
    }
    decode(&data, &old, &new)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn difftastic_reflow_maps_utf8_spans_by_side_and_line() {
        let old = "fn café() { let x = 1; }\n";
        let new = "fn café() {\n    let x = 2;\n}\n";
        let data = r#"{"language":"Rust","status":"changed","chunks":[[{"rhs":{"line_number":1,"changes":[{"start":12,"end":13,"content":"2"}]}},{"lhs":{"line_number":0,"changes":[{"start":21,"end":22,"content":"1"}]},"rhs":{"line_number":0,"changes":[]}}]]}"#;
        let result = decode(data.as_bytes(), old, new).unwrap();
        assert_eq!(
            result.old.spans(1, old.trim_end()).unwrap(),
            std::slice::from_ref(&(21..22))
        );
        assert_eq!(
            result.new.spans(2, "    let x = 2;").unwrap(),
            std::slice::from_ref(&(12..13))
        );
    }

    #[test]
    fn reports_format_only_without_hiding_patch_rows() {
        let syntax = decode(br#"{"language":"Rust","status":"unchanged"}"#, "a", " a").unwrap();
        assert!(syntax.is_unchanged());
        assert_eq!(syntax.new.spans(1, " a"), Some([].as_slice()));
    }

    #[test]
    #[ignore = "requires standalone difft on PATH"]
    fn standalone_difft_preserves_tabs_crlf_and_utf8_token_offsets() {
        let old = "fn café() {\r\n\tlet x = 1;\r\n}\r\n";
        let new = "fn café() {\r\n\tlet x = 2;\r\n}\r\n";
        let syntax = compare(Path::new("retry.rs"), old, new).unwrap();
        let text = "\tlet x = 2;";
        let changed: Vec<_> = syntax
            .new
            .spans(2, text)
            .unwrap()
            .iter()
            .map(|r| &text[r.clone()])
            .collect();
        assert_eq!(changed, ["2"]);
    }

    #[test]
    fn rejects_plain_text_and_invalid_byte_ranges() {
        assert!(
            decode(
                br#"{"language":"Text (exceeded limit)","status":"changed"}"#,
                "a",
                "b"
            )
            .is_err()
        );
        let data = br#"{"language":"Rust","status":"changed","chunks":[[{"rhs":{"line_number":0,"changes":[{"start":1,"end":2,"content":"x"}]}}]]}"#;
        assert!(decode(data, "", "é").is_err());
    }

    #[test]
    fn tolerates_a_missing_difft_binary() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let result = compare_with(
            missing.as_os_str(),
            Path::new("a.rs"),
            "old",
            "new",
            TIMEOUT,
        );
        assert_eq!(result.unwrap_err(), "difft not found on PATH");
    }

    #[cfg(unix)]
    #[test]
    fn stops_difft_when_it_exceeds_its_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("slow-difft");
        std::fs::write(&program, "#!/bin/sh\nexec sleep 10\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = compare_with(
            program.as_os_str(),
            Path::new("a.rs"),
            "old",
            "new",
            Duration::from_millis(40),
        );
        assert_eq!(result.unwrap_err(), "difft timed out");
    }
}
