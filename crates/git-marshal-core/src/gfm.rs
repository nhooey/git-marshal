//! Pure GitHub Flavored Markdown (GFM) AST utilities powered by `comrak`.

use std::collections::BTreeSet;

use comrak::nodes::{AstNode, NodeLink, NodeValue};
use comrak::{Arena, Options, format_commonmark, parse_document};

use crate::commit::{
    is_closing_fence, is_comment_marker_line, is_heading, is_list_marker, is_thematic_break,
    opening_fence, parse_trailer_line,
};
use crate::forge::RepoId;

/// A parsed `path:line` or `path:start-end` code reference from an inline code
/// span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReference {
    pub path: String,
    pub start_line: u32,
    pub end_line: Option<u32>,
}

impl CodeReference {
    /// Formats a GitHub blob permalink pinned to `commit_sha`.
    #[must_use]
    pub fn github_blob_url(&self, repo: &RepoId, commit_sha: &str) -> String {
        let fragment = match self.end_line {
            Some(end) => format!("L{}-L{end}", self.start_line),
            None => format!("L{}", self.start_line),
        };
        format!(
            "https://github.com/{}/{}/blob/{commit_sha}/{}#{fragment}",
            repo.owner, repo.name, self.path
        )
    }
}

/// Parses an inline code span of the form `path/to/file.rs:12` or
/// `path/to/file.rs:12-34` without regular expressions.
#[must_use]
pub fn parse_code_reference(span: &str) -> Option<CodeReference> {
    let (raw_path, raw_lines) = span.rsplit_once(':')?;
    if raw_path.is_empty()
        || raw_path.starts_with('/')
        || raw_path.contains("://")
        || raw_path.chars().any(char::is_whitespace)
        || raw_path.contains("..")
    {
        return None;
    }

    // Require a path separator or file extension so bare tokens like `foo:12`
    // are not mistaken for repository paths.
    let looks_like_path = raw_path.contains('/') || raw_path.contains('.');
    if !looks_like_path {
        return None;
    }

    let (start_line, end_line) = match raw_lines.split_once('-') {
        Some((raw_start, raw_end)) => {
            let start = parse_positive_line_number(raw_start)?;
            let end = parse_positive_line_number(raw_end)?;
            if end < start {
                return None;
            }
            (start, Some(end))
        }
        None => (parse_positive_line_number(raw_lines)?, None),
    };

    Some(CodeReference {
        path: raw_path.to_owned(),
        start_line,
        end_line,
    })
}

fn parse_positive_line_number(token: &str) -> Option<u32> {
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let parsed: u32 = token.parse().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Joins soft-wrapped lines inside Markdown prose paragraphs, blockquotes, and
/// list-item continuations while preserving blank lines, headings, fenced code
/// blocks, tables, trailers, HTML comment markers (`[//]: # (...)`), and
/// explicit hard line breaks verbatim.
#[must_use]
pub fn unwrap_paragraphs(markdown: &str) -> String {
    if markdown.is_empty() {
        return String::new();
    }

    let normalized = markdown.replace("\r\n", "\n");
    let has_trailing_newline = normalized.ends_with('\n');
    let lines: Vec<&str> = normalized.lines().collect();
    let trailer_line_indices = pure_trailer_block_indices(&lines);

    let mut out: Vec<String> = Vec::new();
    let mut pending: Option<PendingParagraph> = None;
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim_start();

        // 1. Fenced code block (verbatim).
        if let Some((open_ch, open_len)) = opening_fence(trimmed) {
            flush_pending(&mut pending, &mut out);
            out.push(line.to_owned());
            idx += 1;
            while idx < lines.len() {
                let inner = lines[idx];
                out.push(inner.to_owned());
                idx += 1;
                if is_closing_fence(inner.trim_start(), open_ch, open_len) {
                    break;
                }
            }
            continue;
        }

        // 2. Blank line (paragraph boundary).
        if trimmed.is_empty() {
            flush_pending(&mut pending, &mut out);
            out.push(String::new());
            idx += 1;
            continue;
        }

        // 3. Blockquote block: recursively unwrap inner content while preserving
        //    blockquote structure and paragraph boundaries.
        if trimmed.starts_with('>') {
            flush_pending(&mut pending, &mut out);
            let indent_len = line.len() - trimmed.len();
            let indent = &line[..indent_len];
            let mut inner_lines = Vec::new();
            while idx < lines.len() {
                let candidate = lines[idx];
                let candidate_trimmed = candidate.trim_start();
                let Some(after_gt) = candidate_trimmed.strip_prefix('>') else {
                    break;
                };
                let inner = after_gt.strip_prefix(' ').unwrap_or(after_gt);
                inner_lines.push(inner);
                idx += 1;
            }
            let inner_doc = inner_lines.join("\n");
            let unwrapped_inner = unwrap_paragraphs(&inner_doc);
            for inner_line in unwrapped_inner.split('\n') {
                if inner_line.is_empty() {
                    out.push(format!("{indent}>"));
                } else {
                    out.push(format!("{indent}> {inner_line}"));
                }
            }
            continue;
        }

        // 4. Standalone structural / metadata / trailer lines (verbatim).
        if is_heading(trimmed)
            || is_thematic_break(trimmed)
            || trimmed.starts_with('|')
            || is_comment_marker_line(trimmed)
            || trailer_line_indices.contains(&idx)
            || parse_trailer_line(trimmed).is_some_and(|trailer| trailer.key.contains('-'))
        {
            flush_pending(&mut pending, &mut out);
            out.push(line.to_owned());
            idx += 1;
            continue;
        }

        // 5. List item start (flush previous item/paragraph so separate items
        //    are never merged).
        if is_list_marker(trimmed) {
            flush_pending(&mut pending, &mut out);
            pending = Some(PendingParagraph::start(line));
            idx += 1;
            continue;
        }

        // 6. Regular prose or indented list-item continuation line.
        if let Some(current) = pending.as_mut() {
            if current.hard_break {
                flush_pending(&mut pending, &mut out);
                pending = Some(PendingParagraph::start(line));
            } else {
                current.push_continuation(trimmed, line);
            }
        } else {
            pending = Some(PendingParagraph::start(line));
        }
        idx += 1;
    }

    flush_pending(&mut pending, &mut out);

    let mut result = out.join("\n");
    if has_trailing_newline {
        result.push('\n');
    }
    result
}

struct PendingParagraph {
    text: String,
    hard_break: bool,
}

impl PendingParagraph {
    fn start(line: &str) -> Self {
        let hard_break = is_hard_line_break(line);
        let text = if hard_break {
            line.to_owned()
        } else {
            line.trim_end().to_owned()
        };
        Self { text, hard_break }
    }

    fn push_continuation(&mut self, trimmed_start: &str, raw_line: &str) {
        let hard_break = is_hard_line_break(raw_line);
        let piece = if hard_break {
            trimmed_start
        } else {
            trimmed_start.trim_end()
        };
        self.text.push(' ');
        self.text.push_str(piece);
        self.hard_break = hard_break;
    }
}

fn flush_pending(pending: &mut Option<PendingParagraph>, out: &mut Vec<String>) {
    if let Some(paragraph) = pending.take() {
        out.push(paragraph.text);
    }
}

fn is_hard_line_break(line: &str) -> bool {
    line.ends_with("  ") || line.ends_with('\\')
}

/// Returns line indices that belong to contiguous non-blank blocks where every
/// line parses as a git trailer (`Key: value`), skipping fenced code blocks.
fn pure_trailer_block_indices(lines: &[&str]) -> BTreeSet<usize> {
    let mut indices = BTreeSet::new();
    let mut fence: Option<(char, usize)> = None;
    let mut block_start: Option<usize> = None;
    let mut block_all_trailers = true;

    for (idx, &line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some((open_ch, open_len)) = fence {
            if is_closing_fence(trimmed, open_ch, open_len) {
                fence = None;
            }
            continue;
        }
        if let Some(opened) = opening_fence(trimmed) {
            if let Some(start) = block_start.take()
                && block_all_trailers
            {
                indices.extend(start..idx);
            }
            fence = Some(opened);
            block_all_trailers = true;
            continue;
        }
        if trimmed.is_empty() {
            if let Some(start) = block_start.take()
                && block_all_trailers
            {
                indices.extend(start..idx);
            }
            block_all_trailers = true;
            continue;
        }

        if block_start.is_none() {
            block_start = Some(idx);
            block_all_trailers = true;
        }
        if parse_trailer_line(trimmed).is_none() {
            block_all_trailers = false;
        }
    }

    if let Some(start) = block_start
        && block_all_trailers
    {
        indices.extend(start..lines.len());
    }

    indices
}

/// Replaces inline code spans matching `path:line` or `path:start-end` with
/// pinned GitHub blob permalinks, skipping code blocks and existing links.
#[must_use]
pub fn linkify_code_references(markdown: &str, repo: &RepoId, commit_sha: &str) -> String {
    let arena = Arena::new();
    let options = gfm_options();
    let root = parse_document(&arena, markdown, &options);

    let mut changed = false;
    linkify_node(&arena, root, repo, commit_sha, false, &mut changed);

    if changed {
        render_ast(root, &options)
    } else {
        markdown.to_owned()
    }
}

/// Normalizes a GFM document through the `comrak` AST so cosmetic formatting
/// differences do not appear as body drift.
#[must_use]
pub fn normalize_for_comparison(markdown: &str) -> String {
    let arena = Arena::new();
    let options = gfm_options();
    let root = parse_document(&arena, markdown, &options);

    replace_soft_breaks(root);

    render_ast(root, &options).trim().to_owned()
}

/// Returns `true` when two GFM documents normalize to the same canonical AST
/// rendering.
#[must_use]
pub fn bodies_equivalent(left: &str, right: &str) -> bool {
    normalize_for_comparison(left) == normalize_for_comparison(right)
}

/// Renders a pull request body from an optional commit body (with trailers
/// already stripped), unwrapping paragraphs, linkifying code references against
/// `commit_sha`, and appending an optional footer.
#[must_use]
pub fn render_pull_request_body(
    commit_body: Option<&str>,
    repo: &RepoId,
    commit_sha: &str,
    footer: Option<&str>,
) -> String {
    let rendered_body = commit_body
        .map(str::trim)
        .filter(|body| !body.is_empty())
        .map(|body| {
            let unwrapped = unwrap_paragraphs(body);
            linkify_code_references(&unwrapped, repo, commit_sha)
                .trim()
                .to_owned()
        });

    let rendered_footer = footer
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);

    match (rendered_body, rendered_footer) {
        (Some(body), Some(foot)) => format!("{body}\n\n{foot}"),
        (Some(body), None) => body,
        (None, Some(foot)) => foot,
        (None, None) => String::new(),
    }
}

/// Returns 1-based line numbers within `markdown` that belong to fenced or
/// indented code blocks, GFM tables, HTML blocks, or standalone URL /
/// link-reference definition lines.
#[must_use]
pub fn non_prose_line_numbers(markdown: &str) -> BTreeSet<usize> {
    let arena = Arena::new();
    let options = gfm_options();
    let root = parse_document(&arena, markdown, &options);

    let mut lines = BTreeSet::new();
    collect_non_prose_lines(root, &mut lines);

    for (idx, line) in markdown.replace("\r\n", "\n").lines().enumerate() {
        let trimmed = line.trim();
        if is_standalone_url_or_ref_def(trimmed) {
            lines.insert(idx + 1);
        }
    }

    lines
}

/// Extracts plain prose text segments from `markdown` using the `comrak` GFM
/// AST, skipping code blocks, inline code spans, links/autolinks, images,
/// tables, and raw HTML.
#[must_use]
pub fn extract_prose_text_segments(markdown: &str) -> Vec<String> {
    let arena = Arena::new();
    let options = gfm_options();
    let root = parse_document(&arena, markdown, &options);

    let mut segments = Vec::new();
    collect_prose_segments(root, &mut segments);
    segments
}

fn collect_non_prose_lines<'a>(node: &'a AstNode<'a>, out: &mut BTreeSet<usize>) {
    let data = node.data.borrow();
    if matches!(
        data.value,
        NodeValue::CodeBlock(_) | NodeValue::Table(_) | NodeValue::HtmlBlock(_)
    ) {
        let start = data.sourcepos.start.line;
        let end = data.sourcepos.end.line;
        if start > 0 && end >= start {
            out.extend(start..=end);
        }
        return;
    }
    drop(data);

    for child in node.children() {
        collect_non_prose_lines(child, out);
    }
}

fn collect_prose_segments<'a>(node: &'a AstNode<'a>, out: &mut Vec<String>) {
    let data = node.data.borrow();
    if matches!(
        data.value,
        NodeValue::CodeBlock(_)
            | NodeValue::Code(_)
            | NodeValue::Link(_)
            | NodeValue::Image(_)
            | NodeValue::Table(_)
            | NodeValue::HtmlBlock(_)
            | NodeValue::HtmlInline(_)
    ) {
        return;
    }
    if let NodeValue::Text(text) = &data.value {
        if !text.is_empty() {
            out.push(text.clone());
        }
        return;
    }
    drop(data);

    for child in node.children() {
        collect_prose_segments(child, out);
    }
}

fn is_standalone_url_or_ref_def(trimmed: &str) -> bool {
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("<http://")
        || trimmed.starts_with("<https://")
    {
        return !trimmed.chars().any(char::is_whitespace);
    }

    let Some(rest) = trimmed.strip_prefix('[') else {
        return false;
    };
    let Some((_, after)) = rest.split_once("]:") else {
        return false;
    };
    let target = after.trim_start();
    target.starts_with("http://") || target.starts_with("https://") || target.starts_with('<')
}

fn gfm_options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.tagfilter = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.render.width = 0;
    options
}

fn render_ast<'a>(root: &'a AstNode<'a>, options: &Options<'_>) -> String {
    let mut out = Vec::new();
    let _ = format_commonmark(root, options, &mut out);
    String::from_utf8(out).unwrap_or_default()
}

fn replace_soft_breaks<'a>(node: &'a AstNode<'a>) {
    let children: Vec<&'a AstNode<'a>> = node.children().collect();
    for child in children {
        let is_soft_break = matches!(child.data.borrow().value, NodeValue::SoftBreak);
        if is_soft_break {
            child.data.borrow_mut().value = NodeValue::Text(" ".to_owned());
        } else {
            replace_soft_breaks(child);
        }
    }
}

fn linkify_node<'a>(
    arena: &'a Arena<AstNode<'a>>,
    node: &'a AstNode<'a>,
    repo: &RepoId,
    commit_sha: &str,
    inside_link: bool,
    changed: &mut bool,
) {
    let now_inside_link = inside_link || matches!(node.data.borrow().value, NodeValue::Link(_));

    let children: Vec<&'a AstNode<'a>> = node.children().collect();
    for child in children {
        if !now_inside_link {
            let maybe_code = if let NodeValue::Code(code) = &child.data.borrow().value {
                Some(code.literal.clone())
            } else {
                None
            };

            if let Some(literal) = maybe_code
                && let Some(reference) = parse_code_reference(&literal)
            {
                let link_node = arena.alloc(AstNode::from(NodeValue::Link(NodeLink {
                    url: reference.github_blob_url(repo, commit_sha),
                    title: String::new(),
                })));
                child.insert_before(link_node);
                child.detach();
                link_node.append(child);
                *changed = true;
                continue;
            }
        }

        linkify_node(arena, child, repo, commit_sha, now_inside_link, changed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_repo() -> RepoId {
        RepoId {
            owner: "nhooey".to_owned(),
            name: "git-marshal".to_owned(),
        }
    }

    #[test]
    fn parses_single_line_and_range_code_references() {
        assert_eq!(
            parse_code_reference("crates/git-marshal-core/src/gfm.rs:42"),
            Some(CodeReference {
                path: "crates/git-marshal-core/src/gfm.rs".to_owned(),
                start_line: 42,
                end_line: None,
            })
        );
        assert_eq!(
            parse_code_reference("src/lib.rs:10-25"),
            Some(CodeReference {
                path: "src/lib.rs".to_owned(),
                start_line: 10,
                end_line: Some(25),
            })
        );
        assert_eq!(parse_code_reference("src/lib.rs:25-10"), None);
        assert_eq!(parse_code_reference("foo:12"), None);
        assert_eq!(parse_code_reference("https://example.com:443"), None);
        assert_eq!(parse_code_reference("/abs/path.rs:1"), None);
    }

    #[test]
    fn unwraps_paragraphs_without_disturbing_lists_or_code_blocks() {
        let input = "\
First line of a wrapped
paragraph that continues here.

- List item one
  continues on line two.
- List item two.

```rust
let a = 1;
let b = 2;
```
";

        let output = unwrap_paragraphs(input);
        assert_eq!(
            output,
            "\
First line of a wrapped paragraph that continues here.

- List item one continues on line two.
- List item two.

```rust
let a = 1;
let b = 2;
```
"
        );
        // Round-trip idempotency.
        assert_eq!(unwrap_paragraphs(&output), output);
    }

    #[test]
    fn unwraps_complex_markdown_and_preserves_structure_idempotently() {
        let input = "\
## Summary
First paragraph wraps
across three lines
of normal prose.

Second paragraph also
wraps cleanly.

### Details

- Bullet one wraps onto
  a second indented line
  and a third line.
  - Nested bullet wraps
    onto a continuation.
- Bullet two stays separate.

1. First numbered item
   continues here.
2. Second numbered item.

> Quoted prose wraps
> across two lines.
>
> Second quoted paragraph
> also wraps cleanly.

| Column A | Column B |
| --- | --- |
| value one | value two |

~~~sh
echo \"line one\"
echo \"line two\"
~~~

Assisted-by: antigravity:gemini-4-neon
Co-authored-by: Alice <alice@example.com>

[//]: # (pr-body: generated from abcdef1; digest 0123456789abcdef)
";

        let expected = "\
## Summary
First paragraph wraps across three lines of normal prose.

Second paragraph also wraps cleanly.

### Details

- Bullet one wraps onto a second indented line and a third line.
  - Nested bullet wraps onto a continuation.
- Bullet two stays separate.

1. First numbered item continues here.
2. Second numbered item.

> Quoted prose wraps across two lines.
>
> Second quoted paragraph also wraps cleanly.

| Column A | Column B |
| --- | --- |
| value one | value two |

~~~sh
echo \"line one\"
echo \"line two\"
~~~

Assisted-by: antigravity:gemini-4-neon
Co-authored-by: Alice <alice@example.com>

[//]: # (pr-body: generated from abcdef1; digest 0123456789abcdef)
";

        let output = unwrap_paragraphs(input);
        assert_eq!(output, expected);
        assert_eq!(unwrap_paragraphs(&output), output);
    }

    #[test]
    fn linkifies_inline_code_references_and_skips_existing_links_and_fences() {
        let repo = sample_repo();
        let sha = "abcdef1234567";
        let input = "\
See `src/gfm.rs:10-20` and [`src/lib.rs:1`](https://example.com).

```text
src/gfm.rs:99
```
";

        let output = linkify_code_references(input, &repo, sha);
        assert!(output.contains(
            "[`src/gfm.rs:10-20`](https://github.com/nhooey/git-marshal/blob/abcdef1234567/src/gfm.rs#L10-L20)"
        ));
        assert!(output.contains("[`src/lib.rs:1`](https://example.com)"));
        assert!(output.contains("``` text\nsrc/gfm.rs:99\n```"));
    }

    #[test]
    fn compares_equivalent_gfm_bodies_ignoring_line_wrapping() {
        let wrapped = "This paragraph is\nwrapped across two lines.\n";
        let unwrapped = "This paragraph is wrapped across two lines.\n";
        assert!(bodies_equivalent(wrapped, unwrapped));
        assert!(!bodies_equivalent(wrapped, "Different paragraph.\n"));
    }

    #[test]
    fn renders_pull_request_body_with_links_and_footer() {
        let repo = sample_repo();
        let rendered = render_pull_request_body(
            Some("Fix parsing in\n`src/commit.rs:15`."),
            &repo,
            "1234567890",
            Some("Generated from commit."),
        );
        assert_eq!(
            rendered,
            "Fix parsing in [`src/commit.rs:15`](https://github.com/nhooey/git-marshal/blob/1234567890/src/commit.rs#L15).\n\nGenerated from commit."
        );
    }
}
