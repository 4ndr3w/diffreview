//! Session-only line annotations and their terminal clipboard representation.
use std::io::{self, Write};

use base64::{Engine, engine::general_purpose::STANDARD};

use crate::{diff::DiffLine, forgejo, git::FileEntry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    path: String,
    side: &'static str,
    line: u64,
}

impl Anchor {
    pub fn for_line(file: &FileEntry, row: &DiffLine) -> Option<Self> {
        let (path, side, line) = if let Some(line) = row.new_no {
            (&file.path, "new", line)
        } else {
            (
                file.old_path.as_ref().unwrap_or(&file.path),
                "old",
                row.old_no?,
            )
        };
        Some(Self {
            path: path.display().to_string(),
            side,
            line,
        })
    }

    pub fn label(&self) -> String {
        format!("{}:{} ({})", self.path, self.line, self.side)
    }

    /// Which side of the diff the line is on: `"new"` or `"old"`.
    pub fn side(&self) -> &'static str {
        self.side
    }

    /// The line's number on its side.
    pub fn line(&self) -> u64 {
        self.line
    }
}

#[derive(Debug)]
pub struct Comment {
    pub anchor: Anchor,
    pub text: String,
    /// The commented diff line, with its `+`/`-`/space marker.
    pub quote: String,
    /// Where the comment lives on a forgejo pull request, once posted. Edits
    /// update it and emptying it deletes it; `None` keeps it local, as in a
    /// git review or before a post has succeeded.
    pub remote: Option<forgejo::Remote>,
}

pub fn copy(comments: &[Comment], output: impl Write) -> io::Result<()> {
    let payload = comments
        .iter()
        .map(|comment| format!("{}\n{}", comment.anchor.label(), comment.text))
        .collect::<Vec<_>>()
        .join("\n\n");
    copy_text(&payload, output)
}

/// A diff line as it reads in a patch, marker included.
pub fn quote(row: &DiffLine) -> String {
    format!("{}{}", row.kind.marker(), row.text)
}

/// Write comments for another program to read (`--comments-out`). Each one
/// quotes its line, so it can still be placed after line numbers have moved.
pub fn export(comments: &[Comment], mut output: impl Write) -> io::Result<()> {
    for (index, comment) in comments.iter().enumerate() {
        if index > 0 {
            writeln!(output)?;
        }
        writeln!(output, "{}", comment.anchor.label())?;
        writeln!(output, "> {}", comment.quote)?;
        writeln!(output, "{}", comment.text.trim())?;
    }
    output.flush()
}

/// Send text to the terminal's clipboard with an OSC 52 escape.
pub fn copy_text(text: &str, mut output: impl Write) -> io::Result<()> {
    write!(output, "\x1b]52;c;{}\x1b\\", STANDARD.encode(text))?;
    output.flush()
}
