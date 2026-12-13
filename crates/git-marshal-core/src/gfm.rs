//! Pure GitHub Flavored Markdown (GFM) AST utilities powered by `comrak`.

use std::collections::BTreeSet;

use comrak::nodes::{AstNode, NodeLink, NodeValue};
use comrak::{Arena, Options, format_commonmark, parse_document};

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

/// Joins soft-wrapped lines inside GFM paragraphs while preserving headings,
/// lists, blockquotes, tables, hard line breaks, and code blocks.
#[must_use]
pub fn unwrap_paragraphs(markdown: &str) -> String {
    let arena = Arena::new();
    let options = gfm_options();
    let root = parse_document(&arena, markdown, &options);

    replace_soft_breaks(root);

    render_ast(root, &options)
}

/// Replaces inline code spans matching `path:line` or `path:start-end` with
/// pinned GitHub blob permalinks, skipping code blocks and existing links.
#[must_use]
pub fn linkify_code_references(markdown: &str, repo: &RepoId, commit_sha: &str) -> String {
    let arena = Arena::new();
    let options = gfm_options();
    let root = parse_document(&arena, markdown, &options);

    linkify_node(&arena, root, repo, commit_sha, false);

    render_ast(root, &options)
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
                continue;
            }
        }

        linkify_node(arena, child, repo, commit_sha, now_inside_link);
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
        assert!(output.contains("First line of a wrapped paragraph that continues here."));
        assert!(output.contains("List item one continues on line two."));
        assert!(output.contains("``` rust\nlet a = 1;\nlet b = 2;\n```"));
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
