//! 根据相同起始行的修改前后原文计算差异块和统一补丁。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

pub use similar::ChangeTag;
use similar::TextDiff;

#[derive(Debug, Clone, PartialEq)]
pub struct DiffLine {
    pub text: String,
    pub lo: usize,
    pub ln: usize,
    pub tag: ChangeTag,
}

pub type DiffHunk = Vec<DiffLine>;

/// Unchanged lines kept on each side of a change
const MAX_CONTEXT: usize = 3;

/// Whole-file diffs run on the render thread; past this `similar` returns a coarser but still correct diff
const WHOLE_FILE_DIFF_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
pub fn diff_hunks_from_strings(old_text: &str, new_text: &str, start_line: usize) -> Vec<DiffHunk> {
    let diff = TextDiff::configure()
        .timeout(WHOLE_FILE_DIFF_TIMEOUT)
        .diff_lines(old_text, new_text);

    diff.grouped_ops(MAX_CONTEXT)
        .iter()
        .map(|group| {
            let mut hunk = DiffHunk::new();
            for op in group {
                let mut lo = op.old_range().start.saturating_add(start_line);
                let mut ln = op.new_range().start.saturating_add(start_line);
                for change in diff.iter_changes(op) {
                    let tag = change.tag();
                    hunk.push(DiffLine {
                        text: change.value().to_owned(),
                        lo,
                        ln,
                        tag,
                    });
                    match tag {
                        ChangeTag::Equal => {
                            lo = lo.saturating_add(1);
                            ln = ln.saturating_add(1);
                        }
                        ChangeTag::Delete => lo = lo.saturating_add(1),
                        ChangeTag::Insert => ln = ln.saturating_add(1),
                    }
                }
            }
            hunk
        })
        .collect()
}

/// Generate a unified diff patch string from diff hunks.
/// Produces output suitable for `git apply` or clipboard sharing:
pub fn diff_hunks_to_patch(path: &str, hunks: &[DiffHunk]) -> String {
    if hunks.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    out.push_str(&format!("--- a/{path}\n"));
    out.push_str(&format!("+++ b/{path}\n"));

    for hunk in hunks {
        if hunk.is_empty() {
            continue;
        }

        // Compute hunk header: @@ -old_start,old_count +new_start,new_count @@
        let old_start = hunk
            .iter()
            .filter(|l| l.tag != ChangeTag::Insert)
            .map(|l| l.lo)
            .next()
            .unwrap_or(1);
        let new_start = hunk
            .iter()
            .filter(|l| l.tag != ChangeTag::Delete)
            .map(|l| l.ln)
            .next()
            .unwrap_or(1);
        let old_count = hunk.iter().filter(|l| l.tag != ChangeTag::Insert).count();
        let new_count = hunk.iter().filter(|l| l.tag != ChangeTag::Delete).count();

        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));

        for line in hunk {
            let prefix = match line.tag {
                ChangeTag::Equal => ' ',
                ChangeTag::Insert => '+',
                ChangeTag::Delete => '-',
            };
            let text = line.text.trim_end_matches(['\r', '\n']);
            out.push(prefix);
            out.push_str(text);
            out.push('\n');
        }
    }

    out
}
