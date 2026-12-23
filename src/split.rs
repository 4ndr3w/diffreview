//! Splitting one diff into steps that add up to it.
//!
//! The model never writes diff text: it only names hunks. Every sub-diff is
//! then sliced back out of the original patch, so the steps cover the diff
//! exactly by construction. [`repair`] enforces that, [`verify`] reports it,
//! and [`reconstruct`] proves it byte for byte.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// One hunk of a file's patch, addressed by byte offset so it can be sliced
/// back out verbatim.
#[derive(Debug, Clone)]
pub struct HunkSlice {
    /// Byte offset of the first line of the hunk in the file's patch.
    pub start: usize,
    /// Byte offset one past the last line.
    pub end: usize,
    /// The `@@` header line, or empty for a whole-file pseudo-hunk.
    pub header: String,
    pub added: u64,
    pub removed: u64,
}

/// One changed file's patch, split into its header lines and its hunks.
#[derive(Debug, Clone)]
pub struct FilePatch {
    /// The path git reported, for display.
    pub path: String,
    /// The whole patch text; hunks are slices of it.
    pub patch: String,
    /// Bytes before this belong to the header (`diff --git`, `index`, `---`,
    /// `+++`, rename lines). Zero for a patch with no hunks.
    pub header_end: usize,
    /// Always at least one entry: a file with no textual changes (binary,
    /// mode-only) gets a single pseudo-hunk covering the whole patch.
    pub hunks: Vec<HunkSlice>,
    /// True when git showed no textual content for this file.
    pub whole_file: bool,
    pub added: u64,
    pub removed: u64,
}

impl FilePatch {
    /// The meta lines ahead of the first hunk.
    pub fn header(&self) -> &str {
        &self.patch[..self.header_end.min(self.patch.len())]
    }

    /// The id of one hunk: `"<file>.<hunk>"`, or just `"<file>"` for a file
    /// with no hunks. Both are 1-based, matching what the prompt shows.
    pub fn id(&self, file_index: usize, hunk: usize) -> String {
        if self.whole_file {
            return format!("{}", file_index + 1);
        }
        format!("{}.{}", file_index + 1, hunk + 1)
    }

    /// Every hunk id in this file, in order.
    pub fn ids(&self, file_index: usize) -> Vec<String> {
        (0..self.hunks.len())
            .map(|hunk| self.id(file_index, hunk))
            .collect()
    }

    /// The text of one hunk.
    pub fn hunk_text(&self, hunk: usize) -> &str {
        match self.hunks.get(hunk) {
            Some(slice) => &self.patch[slice.start..slice.end],
            None => "",
        }
    }

    /// The patch text this step owns for this file, as something a person or a
    /// model can read on its own: the file's header lines followed by the
    /// hunks it owns, in patch order.
    ///
    /// The header is repeated on every step that touches the file. Chunks are
    /// for display and for prompts; [`reconstructs`] re-slices the hunks
    /// directly rather than concatenating chunks, so the repetition costs
    /// nothing.
    pub fn chunk(&self, owned: &[usize]) -> String {
        if owned.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        out.push_str(self.header());
        let mut hunks: Vec<usize> = owned.to_vec();
        hunks.sort_unstable();
        for hunk in hunks {
            out.push_str(self.hunk_text(hunk));
        }
        out
    }
}

/// Split one file's patch text into a header and its hunks.
pub fn split_file_patch(path: &str, text: &str) -> FilePatch {
    let mut header_end = 0;
    let mut hunks: Vec<HunkSlice> = Vec::new();
    let mut header = String::new();
    let mut start: Option<usize> = None;
    let mut added = 0;
    let mut removed = 0;
    let mut hunk_added = 0;
    let mut hunk_removed = 0;
    let mut offset = 0;

    for line in lines(text) {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let is_header = trimmed.starts_with("@@");
        if header_end == 0 && is_header {
            header_end = offset;
        }
        if is_header {
            if let Some(begin) = start.replace(offset) {
                hunks.push(HunkSlice {
                    start: begin,
                    end: offset,
                    header: std::mem::take(&mut header),
                    added: hunk_added,
                    removed: hunk_removed,
                });
                hunk_added = 0;
                hunk_removed = 0;
            }
            header = trimmed.to_string();
        } else if start.is_some() {
            if trimmed.starts_with('+') {
                hunk_added += 1;
            } else if trimmed.starts_with('-') {
                hunk_removed += 1;
            }
        }
        offset += line.len();
    }

    if let Some(begin) = start {
        hunks.push(HunkSlice {
            start: begin,
            end: text.len(),
            header: std::mem::take(&mut header),
            added: hunk_added,
            removed: hunk_removed,
        });
    }

    // A binary or mode-only change has no hunks; the whole patch is the unit.
    if hunks.is_empty() {
        hunks.push(HunkSlice {
            start: 0,
            end: text.len(),
            header: String::new(),
            added: 0,
            removed: 0,
        });
    }

    for hunk in &hunks {
        added += hunk.added;
        removed += hunk.removed;
    }

    FilePatch {
        path: path.to_string(),
        patch: text.to_string(),
        header_end: if hunks.len() == 1 && hunks[0].start == 0 {
            0
        } else {
            header_end
        },
        whole_file: hunks.len() == 1 && hunks[0].start == 0 && !text.contains("@@"),
        hunks,
        added,
        removed,
    }
}

/// Split a whole patch into per-file patches, cutting on `diff --git` lines.
pub fn split_patch(patch: &str) -> Vec<FilePatch> {
    let mut starts: Vec<usize> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let mut offset = 0;
    for line in lines(patch) {
        if line.starts_with("diff --git ") {
            starts.push(offset);
            paths.push(new_path(line));
        }
        offset += line.len();
    }
    (0..starts.len())
        .map(|index| {
            let start = starts[index];
            let end = starts.get(index + 1).copied().unwrap_or(patch.len());
            split_file_patch(&paths[index], &patch[start..end])
        })
        .collect()
}

/// The `b/` side of a `diff --git a/x b/y` line, unquoted.
///
/// [`crate::git`] pins the `a/` and `b/` prefixes. Git wraps a path in C-style
/// quotes when it contains unusual bytes; an unquoted path may still contain
/// spaces, so the unquoted case prefers the reading where both sides name the
/// same file, which is every diff but a rename.
fn new_path(line: &str) -> String {
    let rest = line
        .strip_prefix("diff --git ")
        .unwrap_or(line)
        .trim_end_matches(['\r', '\n']);

    let b_side: String = if let Some(quoted) = rest.strip_prefix('"') {
        // Quoted `a/` side: the `b/` side follows its closing quote.
        let (_, after) = unquote(quoted);
        let after = after.strip_prefix(' ').unwrap_or(after);
        match after.strip_prefix('"') {
            Some(quoted) => unquote(quoted).0,
            None => after.to_string(),
        }
    } else if let Some(index) = rest.find(" \"") {
        // An unquoted path has no quote characters, so the first ` "` opens
        // the quoted `b/` side.
        unquote(&rest[index + 2..]).0
    } else if let Some(path) = same_path(rest) {
        format!("b/{path}")
    } else {
        match rest.rfind(" b/") {
            Some(index) => rest[index + 1..].to_string(),
            None => rest.to_string(),
        }
    };
    match b_side.strip_prefix("b/") {
        Some(path) => path.to_string(),
        None => b_side,
    }
}

/// For `a/<path> b/<path>` with the same path on both sides, the path.
fn same_path(rest: &str) -> Option<&str> {
    if rest.len() < 5 || rest.len().is_multiple_of(2) {
        return None;
    }
    let half = (rest.len() - 1) / 2;
    if !rest.is_char_boundary(half) || !rest.is_char_boundary(half + 1) {
        return None;
    }
    let (a, b) = (&rest[..half], &rest[half + 1..]);
    let path = a.strip_prefix("a/")?;
    (rest.as_bytes()[half] == b' ' && b.strip_prefix("b/") == Some(path)).then_some(path)
}

/// Decode a C-style quoted string whose opening quote is already consumed.
/// Returns the decoded text and whatever follows the closing quote.
fn unquote(text: &str) -> (String, &str) {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                return (
                    String::from_utf8_lossy(&out).into_owned(),
                    &text[index + 1..],
                );
            }
            b'\\' if index + 1 < bytes.len() => {
                let escape = bytes[index + 1];
                index += 2;
                match escape {
                    b'a' => out.push(0x07),
                    b'b' => out.push(0x08),
                    b't' => out.push(b'\t'),
                    b'n' => out.push(b'\n'),
                    b'v' => out.push(0x0b),
                    b'f' => out.push(0x0c),
                    b'r' => out.push(b'\r'),
                    b'0'..=b'7' => {
                        // Up to three octal digits: one raw byte of the path.
                        let mut value = u32::from(escape - b'0');
                        let mut digits = 1;
                        while digits < 3
                            && index < bytes.len()
                            && matches!(bytes[index], b'0'..=b'7')
                        {
                            value = value * 8 + u32::from(bytes[index] - b'0');
                            index += 1;
                            digits += 1;
                        }
                        out.push(value as u8);
                    }
                    other => out.push(other),
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    (String::from_utf8_lossy(&out).into_owned(), "")
}

/// Lines of `text`, each keeping its trailing newline.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest.find('\n').map_or(rest.len(), |index| index + 1);
        let (line, remainder) = rest.split_at(end);
        rest = remainder;
        Some(line)
    })
}

/// Every hunk id in the patch set, in patch order. This is the only vocabulary
/// the model is allowed to use.
pub fn all_ids(patches: &[FilePatch]) -> Vec<String> {
    patches
        .iter()
        .enumerate()
        .flat_map(|(index, patch)| patch.ids(index))
        .collect()
}

/// A step as the model proposed it, before validation.
#[derive(Debug, Clone)]
pub struct RawStep {
    pub title: String,
    /// Hunk ids, in the order the model listed them.
    pub hunks: Vec<String>,
}

/// A validated step: the hunks it owns, as `(file index, hunk index)`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StepPlan {
    pub title: String,
    pub hunks: Vec<(usize, usize)>,
}

impl StepPlan {
    /// The files this step touches, in the order it first touches them.
    pub fn files(&self) -> Vec<usize> {
        let mut files: Vec<usize> = Vec::new();
        for (file, _) in &self.hunks {
            if !files.contains(file) {
                files.push(*file);
            }
        }
        files
    }

    /// This step's hunk indices within one file, in patch order.
    pub fn hunks_for(&self, file: usize) -> Vec<usize> {
        let mut hunks: Vec<usize> = self
            .hunks
            .iter()
            .filter(|(owner, _)| *owner == file)
            .map(|(_, hunk)| *hunk)
            .collect();
        hunks.sort_unstable();
        hunks
    }
}

/// A step as the reviewer sees it: the hunks it owns plus the notes written
/// for it.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Step {
    /// What the step is and which hunks it owns.
    pub plan: StepPlan,
    pub summary: String,
    /// Why the change is needed and what it sets up.
    pub rationale: String,
    /// Things a reviewer should look at closely.
    pub risks: Vec<String>,
    pub added: u64,
    pub removed: u64,
}

impl Step {
    pub fn title(&self) -> &str {
        &self.plan.title
    }

    pub fn hunks(&self) -> &[(usize, usize)] {
        &self.plan.hunks
    }

    /// The files this step touches, in the order it first touches them.
    pub fn files(&self) -> Vec<usize> {
        self.plan.files()
    }

    /// This step's hunk indices within one file, in patch order.
    pub fn hunks_for(&self, file: usize) -> Vec<usize> {
        self.plan.hunks_for(file)
    }
}

/// Whether `plans` place every hunk of `patches` exactly once, as [`repair`]
/// leaves them. Checks plans that did not just come from it.
pub fn covers<'a>(patches: &[FilePatch], plans: impl Iterator<Item = &'a StepPlan>) -> bool {
    let mut placed: Vec<(usize, usize)> = plans.flat_map(|plan| plan.hunks.clone()).collect();
    placed.sort_unstable();
    let every = patches
        .iter()
        .enumerate()
        .flat_map(|(file, patch)| (0..patch.hunks.len()).map(move |hunk| (file, hunk)));
    placed.into_iter().eq(every)
}

/// How a plan measured up against the patch set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Verification {
    /// Steps after repair.
    pub steps: usize,
    /// Hunks in the diff.
    pub total: usize,
    /// Hunks the model placed in a step itself. Repair parks the rest, so
    /// every hunk ends up in a step either way; this counts only the model's.
    pub assigned: usize,
    /// Ids the model named that are not in the diff.
    pub unknown: Vec<String>,
    /// Ids the model named twice; the first occurrence wins.
    pub duplicates: Vec<String>,
    /// Ids the model never named; parked in a trailing step.
    pub unassigned: Vec<String>,
    /// True when re-slicing the steps reproduces the original patch exactly.
    /// [`repair`] guarantees this by construction, so false means a bug here,
    /// not a bad plan.
    pub reconstructs: bool,
    /// True when every file's hunks stayed in their original order.
    pub order_preserved: bool,
}

impl Verification {
    /// True when the model's own plan partitioned the diff: it placed every
    /// hunk, named no id that does not exist, and the steps reassemble.
    /// Repeated ids are dropped harmlessly and do not count against it.
    pub fn is_complete(&self) -> bool {
        self.assigned == self.total && self.unknown.is_empty() && self.reconstructs
    }

    /// True when repair had to step in.
    pub fn was_repaired(&self) -> bool {
        !self.unknown.is_empty() || !self.duplicates.is_empty() || !self.unassigned.is_empty()
    }

    /// One line for the status bar.
    pub fn label(&self) -> String {
        let mut text = format!(
            "{} step{} · {}/{} hunks",
            self.steps,
            if self.steps == 1 { "" } else { "s" },
            self.assigned,
            self.total
        );
        if self.was_repaired() {
            text.push_str(" · repaired");
        }
        if !self.reconstructs {
            text.push_str(" · does not reassemble");
        } else if self.is_complete() {
            text.push_str(" · verified");
        }
        text
    }

    /// Why [`Verification::is_complete`] is false, as short phrases.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let left_out = self.unassigned.len();
        if left_out > 0 {
            problems.push(format!(
                "the model left out {left_out} of {} hunks",
                self.total
            ));
        }
        if !self.unknown.is_empty() {
            problems.push(format!(
                "the model named {} unknown id{}: {}",
                self.unknown.len(),
                if self.unknown.len() == 1 { "" } else { "s" },
                self.unknown.join(", ")
            ));
        }
        if !self.reconstructs {
            problems.push("the steps do not reassemble to the original diff".to_string());
        }
        problems
    }
}

/// Make a plan partition the patch set exactly.
///
/// Unknown ids are dropped, repeats keep their first occurrence, and hunks the
/// model forgot are parked in a trailing step so nothing goes unreviewed. A
/// plan with no usable steps becomes one step holding the whole diff.
pub fn repair(patches: &[FilePatch], raw: Vec<RawStep>) -> (Vec<StepPlan>, Verification) {
    let mut resolve: HashMap<String, (usize, usize)> = HashMap::new();
    for (file, patch) in patches.iter().enumerate() {
        for hunk in 0..patch.hunks.len() {
            resolve.insert(patch.id(file, hunk), (file, hunk));
        }
    }

    let mut verification = Verification {
        total: patches.iter().map(|patch| patch.hunks.len()).sum(),
        ..Default::default()
    };

    let mut owned: HashSet<(usize, usize)> = HashSet::new();
    let mut steps: Vec<StepPlan> = Vec::new();
    for raw_step in raw {
        let mut mine = Vec::new();
        for id in &raw_step.hunks {
            match resolve.get(id) {
                Some(pair) if owned.insert(*pair) => mine.push(*pair),
                Some(_) => verification.duplicates.push(id.clone()),
                None => verification.unknown.push(id.clone()),
            }
        }
        if !mine.is_empty() {
            steps.push(StepPlan {
                title: raw_step.title.trim().to_string(),
                hunks: mine,
            });
        }
    }

    // Count what the model placed before parking makes it look complete.
    verification.assigned = owned.len();

    // Whatever the model left out still has to be reviewed.
    let mut parked: Vec<(usize, usize)> = Vec::new();
    for (file, patch) in patches.iter().enumerate() {
        for hunk in 0..patch.hunks.len() {
            if owned.insert((file, hunk)) {
                parked.push((file, hunk));
            }
        }
    }
    if !parked.is_empty() {
        verification.unassigned = parked
            .iter()
            .map(|(file, hunk)| patches[*file].id(*file, *hunk))
            .collect();
        // A plan that named nothing at all is one step over the whole diff;
        // anything else is the leftovers tacked onto the end.
        steps.push(StepPlan {
            title: if steps.is_empty() {
                "All changes".to_string()
            } else {
                "Other changes".to_string()
            },
            hunks: parked,
        });
    }

    if steps.is_empty() {
        // Nothing to review at all: an empty diff.
        steps.push(StepPlan {
            title: "All changes".to_string(),
            hunks: Vec::new(),
        });
    }

    verification.steps = steps.len();
    verification.order_preserved = order_preserved(patches, &steps);
    verification.reconstructs = reconstructs(patches, &steps);
    (steps, verification)
}

/// True when each file's hunks appear in their original order across steps.
/// `repair` guarantees every hunk is owned exactly once, so strictly
/// increasing hunks within a file is the whole check.
fn order_preserved(patches: &[FilePatch], steps: &[StepPlan]) -> bool {
    patches.iter().enumerate().all(|(file, patch)| {
        let mine: Vec<usize> = steps
            .iter()
            .flat_map(|step| step.hunks.iter())
            .filter(|(owner, _)| *owner == file)
            .map(|(_, hunk)| *hunk)
            .collect();
        // A partition means every hunk is here exactly once; the order check
        // is that they arrive in increasing order.
        mine.len() == patch.hunks.len() && mine.windows(2).all(|pair| pair[0] < pair[1])
    })
}

/// Rebuild the patch set from the steps and check it is the original, byte for
/// byte.
///
/// Hunks are re-read in *patch* order, not step order: a step may own hunks
/// scattered through a file, and the guarantee we care about is that the steps
/// together hold every hunk exactly once and nothing else. Whether they read in
/// order is a separate question, answered by [`order_preserved`].
pub fn reconstructs(patches: &[FilePatch], steps: &[StepPlan]) -> bool {
    patches.iter().enumerate().all(|(file, patch)| {
        let mut owned: Vec<usize> = steps
            .iter()
            .flat_map(|step| step.hunks.iter())
            .filter(|(owner, _)| *owner == file)
            .map(|(_, hunk)| *hunk)
            .collect();
        let count = owned.len();
        owned.sort_unstable();
        // Duplicates would survive the sort, so require an exact partition.
        if count != patch.hunks.len() {
            return false;
        }
        let mut rebuilt = String::from(patch.header());
        for hunk in &owned {
            rebuilt.push_str(patch.hunk_text(*hunk));
        }
        rebuilt == patch.patch
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_FILES: &str = "\
diff --git a/src/main.rs b/src/main.rs
index 1111111..2222222 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,4 @@
 fn main() {
-    old();
+    new();
+    more();
 }
@@ -10,2 +11,3 @@
 a
-b
+b
+c
diff --git a/README.md b/README.md
index 3333333..4444444 100644
--- a/README.md
+++ b/README.md
@@ -1 +1 @@
-old readme
+new readme
";

    fn patches() -> Vec<FilePatch> {
        split_patch(TWO_FILES)
    }

    #[test]
    fn splits_patch_into_files_and_hunks() {
        let patches = patches();
        assert_eq!(patches.len(), 2);
        assert_eq!(patches[0].path, "src/main.rs");
        assert_eq!(patches[1].path, "README.md");
        assert_eq!(patches[0].hunks.len(), 2);
        assert_eq!(patches[0].added, 4);
        assert_eq!(patches[0].removed, 2);
        assert!(patches[0].header().starts_with("diff --git"));
        assert!(!patches[0].header().contains("@@"));
    }

    #[test]
    fn ids_are_stable() {
        assert_eq!(
            all_ids(&patches()),
            vec!["1.1".to_string(), "1.2".to_string(), "2.1".to_string()]
        );
    }

    #[test]
    fn header_plus_hunks_is_the_whole_patch() {
        for patch in patches() {
            let mut rebuilt = String::from(patch.header());
            for hunk in 0..patch.hunks.len() {
                rebuilt.push_str(patch.hunk_text(hunk));
            }
            assert_eq!(rebuilt, patch.patch);
        }
    }

    #[test]
    fn chunk_is_readable_on_its_own() {
        let patches = patches();
        let first = patches[0].chunk(&[0]);
        assert!(first.starts_with("diff --git"));
        assert!(first.contains("@@ -1,3"));
        assert!(!first.contains("@@ -10,2"));

        // A step holding only the second hunk still names its file, otherwise
        // the diff pane would show hunks with no context.
        let second = patches[0].chunk(&[1]);
        assert!(second.starts_with("diff --git"));
        assert!(second.contains("@@ -10,2"));
        assert!(!second.contains("@@ -1,3"));

        // Hunks arrive in patch order no matter what order the model listed.
        let both = patches[0].chunk(&[1, 0]);
        assert!(both.find("@@ -1,3") < both.find("@@ -10,2"));
        assert_eq!(both, patches[0].chunk(&[0, 1]));
    }

    #[test]
    fn binary_file_is_one_pseudo_hunk() {
        let patch = split_file_patch(
            "logo.png",
            "diff --git a/logo.png b/logo.png\nindex 111..222 100644\nBinary files a/logo.png and b/logo.png differ\n",
        );
        assert!(patch.whole_file);
        assert_eq!(patch.ids(0), vec!["1".to_string()]);
        assert_eq!(patch.header(), "");
        assert_eq!(patch.chunk(&[0]), patch.patch);
        assert_eq!(patch.chunk(&[]), "");
    }

    #[test]
    fn repair_drops_unknown_and_duplicated_ids() {
        let patches = patches();
        let raw = vec![
            RawStep {
                title: "First".into(),
                hunks: vec!["1.1".into(), "9.9".into(), "1.1".into()],
            },
            RawStep {
                title: "Second".into(),
                hunks: vec!["1.2".into(), "2.1".into()],
            },
        ];
        let (steps, verification) = repair(&patches, raw);
        assert_eq!(steps[0].hunks, vec![(0, 0)]);
        assert_eq!(steps[1].hunks, vec![(0, 1), (1, 0)]);
        assert_eq!(steps.len(), 2);
        assert_eq!(verification.unknown, vec!["9.9".to_string()]);
        assert_eq!(verification.duplicates, vec!["1.1".to_string()]);
        assert!(verification.unassigned.is_empty());
        assert_eq!(verification.assigned, 3);
        assert_eq!(verification.total, 3);
        assert!(verification.was_repaired());
    }

    #[test]
    fn repair_parks_unassigned_hunks() {
        let patches = patches();
        let raw = vec![RawStep {
            title: "Only one".into(),
            hunks: vec!["1.1".into()],
        }];
        let (steps, verification) = repair(&patches, raw);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1].title, "Other changes");
        assert_eq!(steps[1].hunks, vec![(0, 1), (1, 0)]);
        assert_eq!(verification.unassigned.len(), 2);
        // Parking keeps every hunk reviewable, but the model's plan was not
        // complete, and the verification must not say otherwise.
        assert_eq!(verification.assigned, 1);
        assert_eq!(verification.total, 3);
        assert!(verification.reconstructs);
        assert!(!verification.is_complete());
        assert!(!verification.label().contains("verified"));
        assert_eq!(
            verification.problems(),
            vec!["the model left out 2 of 3 hunks".to_string()]
        );
    }

    #[test]
    fn empty_plan_becomes_one_step() {
        let patches = patches();
        let (steps, verification) = repair(&patches, Vec::new());
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].title, "All changes");
        assert_eq!(steps[0].hunks.len(), 3);
        assert_eq!(verification.assigned, 0);
        assert!(!verification.is_complete());
        assert_eq!(verification.label(), "1 step · 0/3 hunks · repaired");
    }

    #[test]
    fn unknown_ids_are_reported_as_the_problem() {
        let patches = patches();
        let raw = vec![RawStep {
            title: "All".into(),
            hunks: vec!["1.1".into(), "1.2".into(), "2.1".into(), "7.7".into()],
        }];
        let (_, verification) = repair(&patches, raw);
        assert_eq!(verification.assigned, verification.total);
        assert!(!verification.is_complete());
        assert_eq!(
            verification.problems(),
            vec!["the model named 1 unknown id: 7.7".to_string()]
        );
    }

    #[test]
    fn clean_plan_verifies() {
        let patches = patches();
        let raw = vec![
            RawStep {
                title: "Refactor main".into(),
                hunks: vec!["1.1".into(), "1.2".into()],
            },
            RawStep {
                title: "Update docs".into(),
                hunks: vec!["2.1".into()],
            },
        ];
        let (steps, verification) = repair(&patches, raw);
        assert_eq!(steps.len(), 2);
        assert!(verification.is_complete());
        assert!(verification.reconstructs);
        assert!(verification.order_preserved);
        assert!(!verification.was_repaired());
    }

    #[test]
    fn interleaved_hunks_break_order_but_not_coverage() {
        let patches = patches();
        let raw = vec![
            RawStep {
                title: "Second half first".into(),
                hunks: vec!["1.2".into()],
            },
            RawStep {
                title: "First half".into(),
                hunks: vec!["1.1".into(), "2.1".into()],
            },
        ];
        let (steps, verification) = repair(&patches, raw);
        // Still a partition: nothing lost, nothing duplicated, and the hunks
        // still add up to the original diff.
        assert_eq!(verification.assigned, verification.total);
        assert!(verification.unassigned.is_empty());
        assert!(verification.reconstructs);
        assert!(verification.is_complete());
        // But the file no longer re-reads in order, which is a readability
        // complaint rather than a correctness one.
        assert!(!verification.order_preserved);
        let _ = steps;
    }

    #[test]
    fn a_missing_hunk_fails_reconstruction() {
        let patches = patches();
        // Reach past `repair` to check the verifier actually catches a gap.
        let steps = vec![StepPlan {
            title: "Only the first".into(),
            hunks: vec![(0, 0)],
        }];
        assert!(!reconstructs(&patches, &steps));

        let complete = vec![StepPlan {
            title: "Everything".into(),
            hunks: vec![(0, 0), (0, 1), (1, 0)],
        }];
        assert!(reconstructs(&patches, &complete));
    }

    #[test]
    fn paths_come_from_the_b_side() {
        assert_eq!(new_path("diff --git a/src/a.rs b/src/a.rs"), "src/a.rs");
        assert_eq!(new_path("diff --git a/x b/y/z w.rs"), "y/z w.rs");
    }

    #[test]
    fn paths_with_spaces_and_b_slash_inside() {
        assert_eq!(new_path("diff --git a/a b/c b/a b/c\n"), "a b/c");
        assert_eq!(
            new_path("diff --git a/my file.rs b/my file.rs"),
            "my file.rs"
        );
    }

    #[test]
    fn quoted_paths_are_decoded() {
        assert_eq!(
            new_path("diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"\n"),
            "café.txt"
        );
        assert_eq!(new_path("diff --git a/plain \"b/tab\\there\""), "tab\there");
        assert_eq!(new_path("diff --git \"a/q\\\"x\" b/plain"), "plain");
    }
}
