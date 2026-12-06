//! Parsing unified diffs into something the UI can render.

/// What a parsed diff line represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// File header noise: `diff --git`, `index`, `---`, `+++`, mode lines…
    Meta,
    /// A `@@ -a,b +c,d @@` header.
    HunkHeader,
    Context,
    Addition,
    Deletion,
    /// `\ No newline at end of file`.
    NoNewline,
}

impl LineKind {
    /// The single character shown in front of the line.
    pub fn marker(self) -> char {
        match self {
            Self::Addition => '+',
            Self::Deletion => '-',
            Self::Context | Self::Meta | Self::HunkHeader | Self::NoNewline => ' ',
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiffLine {
    pub kind: LineKind,
    /// Line number in the old file, for context and deletion lines.
    pub old_no: Option<u64>,
    /// Line number in the new file, for context and addition lines.
    pub new_no: Option<u64>,
    /// The line's text, without the leading `+`/`-`/space marker.
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Hunk {
    /// Index into [`FileDiff::lines`] of the `@@` header.
    pub line: usize,
}

/// A parsed diff for one file.
#[derive(Debug, Clone, Default)]
pub struct FileDiff {
    pub lines: Vec<DiffLine>,
    pub hunks: Vec<Hunk>,
    /// Git said the file is binary and showed no content.
    pub binary: bool,
    pub added: u64,
    pub removed: u64,
    /// Widths of the two line number gutters, so numbers line up.
    pub old_width: usize,
    pub new_width: usize,
}

impl FileDiff {
    /// Parse the output of `git diff` for a single file.
    pub fn parse(text: &str) -> Self {
        let mut diff = FileDiff::default();
        let mut in_hunk = false;
        let mut old_no = 0u64;
        let mut new_no = 0u64;
        let mut old_max = 0usize;
        let mut new_max = 0usize;

        for raw in text.lines() {
            // `@@ -1,4 +1,6 @@ optional context`
            if let Some(header) = raw.strip_prefix("@@") {
                let (old_start, new_start) = parse_hunk_header(header).unwrap_or((0, 0));
                in_hunk = true;
                old_no = old_start;
                new_no = new_start;
                diff.hunks.push(Hunk {
                    line: diff.lines.len(),
                });
                diff.push(LineKind::HunkHeader, None, None, raw);
                continue;
            }

            if !in_hunk {
                if raw.starts_with("Binary files ") || raw.starts_with("GIT binary patch") {
                    diff.binary = true;
                }
                diff.push(LineKind::Meta, None, None, raw);
                continue;
            }

            if let Some(text) = raw.strip_prefix('\\') {
                diff.push(LineKind::NoNewline, None, None, text);
            } else if let Some(text) = raw.strip_prefix('+') {
                diff.added += 1;
                let line = new_no;
                new_no += 1;
                new_max = new_max.max(digits(line));
                diff.push(LineKind::Addition, None, Some(line), text);
            } else if let Some(text) = raw.strip_prefix('-') {
                diff.removed += 1;
                let line = old_no;
                old_no += 1;
                old_max = old_max.max(digits(line));
                diff.push(LineKind::Deletion, Some(line), None, text);
            } else {
                // Context lines start with a space; an empty line is treated as
                // context too, since git always emits the space.
                let text = raw.strip_prefix(' ').unwrap_or(raw);
                let old = old_no;
                let new = new_no;
                old_no += 1;
                new_no += 1;
                old_max = old_max.max(digits(old));
                new_max = new_max.max(digits(new));
                diff.push(LineKind::Context, Some(old), Some(new), text);
            }
        }

        diff.old_width = old_max.max(1);
        diff.new_width = new_max.max(1);
        diff
    }

    fn push(&mut self, kind: LineKind, old_no: Option<u64>, new_no: Option<u64>, text: &str) {
        self.lines.push(DiffLine {
            kind,
            old_no,
            new_no,
            text: text.to_string(),
        });
    }

    /// The range of lines each hunk covers, as `(start, end)` where `end` is
    /// exclusive. Used for folding and for `]c`/`[c`.
    pub fn hunk_ranges(&self) -> Vec<(usize, usize)> {
        self.hunks
            .iter()
            .enumerate()
            .map(|(index, hunk)| {
                let end = self
                    .hunks
                    .get(index + 1)
                    .map_or(self.lines.len(), |next| next.line);
                (hunk.line, end)
            })
            .collect()
    }

    /// Indices of every line that is not hidden by a fold.
    ///
    /// A hunk's `@@` header is always visible so it can be unfolded again.
    pub fn visible_lines(&self, folded: &[bool]) -> Vec<usize> {
        // Hunks are contiguous and in order, so one pass over them does it.
        let mut visible = Vec::with_capacity(self.lines.len());
        let mut next = 0;
        for (hunk, (start, end)) in self.hunk_ranges().into_iter().enumerate() {
            visible.extend(next..start);
            if folded.get(hunk).copied().unwrap_or(false) {
                visible.push(start);
            } else {
                visible.extend(start..end);
            }
            next = end;
        }
        visible.extend(next..self.lines.len());
        visible
    }
}

fn digits(value: u64) -> usize {
    value.checked_ilog10().map_or(1, |log| log as usize + 1)
}

/// Extract the `-a,b` / `+c,d` starts from the remainder of a `@@` line.
fn parse_hunk_header(rest: &str) -> Option<(u64, u64)> {
    let end = rest.find("@@")?;
    let range = rest[..end].trim();
    let mut parts = range.split_whitespace();
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let old_start = old.split(',').next()?.parse().ok()?;
    let new_start = new.split(',').next()?.parse().ok()?;
    Some((old_start, new_start))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
diff --git a/src/main.rs b/src/main.rs
index 1234567..89abcde 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,4 +1,5 @@
 fn main() {
-    println!(\"old\");
+    println!(\"new\");
+    println!(\"added\");
     let x = 1;
 }
";

    #[test]
    fn parses_line_numbers_and_kinds() {
        let diff = FileDiff::parse(SAMPLE);
        let kinds: Vec<_> = diff.lines.iter().map(|line| line.kind).collect();
        assert_eq!(
            kinds,
            vec![
                LineKind::Meta,
                LineKind::Meta,
                LineKind::Meta,
                LineKind::Meta,
                LineKind::HunkHeader,
                LineKind::Context,
                LineKind::Deletion,
                LineKind::Addition,
                LineKind::Addition,
                LineKind::Context,
                LineKind::Context,
            ]
        );

        let deletion = &diff.lines[6];
        assert_eq!(deletion.old_no, Some(2));
        assert_eq!(deletion.new_no, None);

        let addition = &diff.lines[7];
        assert_eq!(addition.new_no, Some(2));
        assert_eq!(addition.old_no, None);

        // The hunk covers old lines 1-4: `fn main`, the deleted line, then the
        // two remaining lines.
        let context = &diff.lines[9];
        assert_eq!(context.old_no, Some(3));
        assert_eq!(context.new_no, Some(4));
    }

    #[test]
    fn counts_and_hunks() {
        let diff = FileDiff::parse(SAMPLE);
        assert_eq!(diff.added, 2);
        assert_eq!(diff.removed, 1);
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!(diff.hunk_ranges(), vec![(4, 11)]);
        // Numbers are right aligned, so the gutter fits the widest number.
        assert_eq!(diff.old_width, 1);
        assert_eq!(diff.new_width, 1);
    }

    #[test]
    fn parses_hunk_header_variants() {
        assert_eq!(parse_hunk_header(" -1,4 +1,6 @@ fn main()"), Some((1, 1)));
        assert_eq!(parse_hunk_header(" -0,0 +1,3 @@"), Some((0, 1)));
        assert_eq!(parse_hunk_header(" -12 +7,2 @@ struct S"), Some((12, 7)));
        assert_eq!(parse_hunk_header(" nonsense"), None);
    }

    #[test]
    fn detects_binary_files() {
        let diff = FileDiff::parse(
            "diff --git a/logo.png b/logo.png\nBinary files a/logo.png and b/logo.png differ\n",
        );
        assert!(diff.binary);
        assert!(diff.hunks.is_empty());
    }

    #[test]
    fn handles_no_newline_marker() {
        let diff = FileDiff::parse("@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n");
        assert_eq!(diff.lines[2].kind, LineKind::NoNewline);
    }

    #[test]
    fn folding_hides_hunk_body_but_keeps_header() {
        let diff = FileDiff::parse(SAMPLE);
        let visible = diff.visible_lines(&[false]);
        assert_eq!(visible.len(), diff.lines.len());

        let folded = diff.visible_lines(&[true]);
        // Everything except the `@@` header at index 4.
        assert_eq!(folded, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn folding_one_of_several_hunks() {
        let diff = FileDiff::parse("meta\n@@ -1 +1 @@\n-a\n+b\n@@ -9 +9 @@\n-c\n+d\n");
        assert_eq!(diff.visible_lines(&[]), (0..7).collect::<Vec<_>>());
        assert_eq!(diff.visible_lines(&[true, false]), vec![0, 1, 4, 5, 6]);
        assert_eq!(diff.visible_lines(&[false, true]), vec![0, 1, 2, 3, 4]);
        assert_eq!(diff.visible_lines(&[true, true]), vec![0, 1, 4]);
    }

    #[test]
    fn digits_counts_decimal_places() {
        for (value, expected) in [(0, 1), (9, 1), (10, 2), (99, 2), (100, 3), (u64::MAX, 20)] {
            assert_eq!(digits(value), expected, "{value}");
        }
    }

    #[test]
    fn rename_headers_are_meta() {
        let diff = FileDiff::parse(
            "diff --git a/old.rs b/new.rs\nsimilarity index 90%\nrename from old.rs\nrename to new.rs\n@@ -1 +1 @@\n-a\n+b\n",
        );
        assert_eq!(diff.lines[1].kind, LineKind::Meta);
        assert_eq!(diff.lines[3].kind, LineKind::Meta);
        assert_eq!(diff.added, 1);
        assert_eq!(diff.removed, 1);
    }
}
