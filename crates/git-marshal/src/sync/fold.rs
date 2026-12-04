//! Pure `comrak` AST comparison determining whether a hand-edited pull request
//! body's text is already present in the rendered commit body.

use std::collections::BTreeSet;

use comrak::nodes::{AstNode, NodeValue};
use comrak::{Arena, Options, parse_document};

use crate::sync::footer;

/// Returns normalized text blocks from `live` that do not appear in `rendered`,
/// preserving document order without duplicates.
///
/// The invisible `pr-body` footer, a closing attribution line, a closing
/// trailer block, `Stacks on ...` paragraphs, and generated `## Commits (...)`
/// / `## What changes` sections are ignored in `live`.
#[must_use]
pub fn missing_from_render(live: &str, rendered: &str) -> Vec<String> {
    let held = extract_document_blocks(rendered);
    let live_blocks = extract_own_live_blocks(live);

    let mut seen = BTreeSet::new();
    live_blocks
        .into_iter()
        .filter(|block| {
            !held
                .iter()
                .any(|candidate| candidate.contains(block.as_str()))
        })
        .filter(|block| seen.insert(block.clone()))
        .collect()
}

fn extract_document_blocks(markdown: &str) -> Vec<String> {
    let arena = Arena::new();
    let options = gfm_options();
    let root = parse_document(&arena, markdown, &options);
    collect_normalized_blocks(root.children().collect())
}

fn extract_own_live_blocks(live: &str) -> Vec<String> {
    let above = match footer::parse(live) {
        Some(parsed) => parsed.above,
        None => live.replace("\r\n", "\n"),
    };

    let arena = Arena::new();
    let options = gfm_options();
    let root = parse_document(&arena, &above, &options);
    let source_lines: Vec<&str> = above.lines().collect();

    let filtered = without_generated_sections(root.children().collect())
        .into_iter()
        .filter(|node| !is_paragraph_starting_with(node, "Stacks on "))
        .collect::<Vec<_>>();

    let without_attribution = drop_last_if(filtered, |node| is_paragraph_starting_with(node, "🤖"));
    let without_trailers = drop_last_if(without_attribution, |node| {
        is_trailer_block(node, &source_lines)
    });

    collect_normalized_blocks(without_trailers)
}

fn gfm_options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.tagfilter = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options
}

fn collect_normalized_blocks<'a>(top_nodes: Vec<&'a AstNode<'a>>) -> Vec<String> {
    let mut blocks = Vec::new();
    for node in top_nodes {
        collect_blocks_recursive(node, &mut blocks);
    }
    blocks
}

fn collect_blocks_recursive<'a>(node: &'a AstNode<'a>, out: &mut Vec<String>) {
    let extracted = block_text(node);
    if let Some(raw) = extracted {
        let normalized = normalize_whitespace(&raw);
        if !normalized.is_empty() {
            out.push(normalized);
        }
    }

    for child in node.children() {
        collect_blocks_recursive(child, out);
    }
}

fn block_text<'a>(node: &'a AstNode<'a>) -> Option<String> {
    let value = &node.data.borrow().value;
    if matches!(value, NodeValue::Paragraph | NodeValue::Heading(_)) {
        return Some(plain_text(node));
    }
    if let NodeValue::CodeBlock(code) = value {
        return Some(code.literal.clone());
    }
    if let NodeValue::HtmlBlock(html) = value {
        return Some(html.literal.clone());
    }
    if matches!(value, NodeValue::TableRow(_)) {
        let cells: Vec<String> = node.children().map(plain_text).collect();
        return Some(cells.join(" | "));
    }
    None
}

/// Extracts plain text from a Markdown node (inline code as its literal, links
/// as their link text).
#[must_use]
pub fn plain_text<'a>(node: &'a AstNode<'a>) -> String {
    let mut out = String::new();
    collect_plain_text(node, &mut out);
    out
}

fn collect_plain_text<'a>(node: &'a AstNode<'a>, out: &mut String) {
    let value = &node.data.borrow().value;
    if let NodeValue::Text(text) = value {
        out.push_str(text);
        return;
    }
    if let NodeValue::Code(code) = value {
        out.push_str(&code.literal);
        return;
    }
    if matches!(value, NodeValue::SoftBreak | NodeValue::LineBreak) {
        out.push(' ');
        return;
    }
    if let NodeValue::HtmlInline(raw) = value {
        out.push_str(raw);
        return;
    }

    for child in node.children() {
        collect_plain_text(child, out);
    }
}

fn without_generated_sections<'a>(blocks: Vec<&'a AstNode<'a>>) -> Vec<&'a AstNode<'a>> {
    let (kept, _) = blocks
        .into_iter()
        .fold((Vec::new(), false), |(mut kept, skipping), node| {
            if is_generated_heading(node) {
                (kept, true)
            } else if heading_level(node).is_some_and(|level| level <= 2) {
                kept.push(node);
                (kept, false)
            } else if skipping {
                (kept, true)
            } else {
                kept.push(node);
                (kept, false)
            }
        });
    kept
}

fn heading_level<'a>(node: &'a AstNode<'a>) -> Option<u8> {
    if let NodeValue::Heading(heading) = &node.data.borrow().value {
        Some(heading.level)
    } else {
        None
    }
}

fn is_generated_heading<'a>(node: &'a AstNode<'a>) -> bool {
    if heading_level(node) != Some(2) {
        return false;
    }
    let text = plain_text(node);
    let trimmed = text.trim();
    trimmed == "What changes" || (trimmed.starts_with("Commits (") && trimmed.ends_with(')'))
}

fn is_paragraph_starting_with<'a>(node: &'a AstNode<'a>, prefix: &str) -> bool {
    matches!(node.data.borrow().value, NodeValue::Paragraph)
        && plain_text(node).trim_start().starts_with(prefix)
}

fn is_trailer_block<'a>(node: &'a AstNode<'a>, source_lines: &[&str]) -> bool {
    if !matches!(node.data.borrow().value, NodeValue::Paragraph) {
        return false;
    }
    let pos = node.data.borrow().sourcepos;
    if pos.start.line == 0 || pos.end.line < pos.start.line {
        return false;
    }
    let start_idx = pos.start.line - 1;
    let end_idx = pos.end.line.min(source_lines.len());
    let Some(lines) = source_lines.get(start_idx..end_idx) else {
        return false;
    };
    let Some((&first, rest)) = lines.split_first() else {
        return false;
    };

    is_trailer_line(first)
        && rest
            .iter()
            .all(|line| is_trailer_line(line) || line.starts_with(char::is_whitespace))
}

fn is_trailer_line(line: &str) -> bool {
    let token_len = line
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        .count();
    if token_len == 0 {
        return false;
    }
    let rest = line[token_len..].trim_start();
    match rest.strip_prefix(':') {
        Some(after) => after.is_empty() || after.starts_with(char::is_whitespace),
        None => false,
    }
}

fn drop_last_if<'a, F>(mut blocks: Vec<&'a AstNode<'a>>, predicate: F) -> Vec<&'a AstNode<'a>>
where
    F: Fn(&'a AstNode<'a>) -> bool,
{
    if blocks.last().is_some_and(|node| predicate(node)) {
        blocks.pop();
    }
    blocks
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_empty_when_hand_edited_body_is_folded_into_render() {
        let live = "\
Explain why the cache key changed.

See `src/cache.rs:12`.

Stacks on #41

## Commits (2)

- First commit
- Second commit

Co-Authored-By: Alice <alice@example.com>

🤖 Generated with [Claude Code](https://claude.com/claude-code)
";
        let rendered = "\
Explain why the cache key changed.

See [`src/cache.rs:12`](https://github.com/nhooey/git-marshal/blob/abc1234/src/cache.rs#L12).
";
        assert_eq!(missing_from_render(live, rendered), Vec::<String>::new());
    }

    #[test]
    fn reports_missing_blocks_from_hand_edited_body() {
        let live = "\
Explain why the cache key changed.

Extra context written only on GitHub.
";
        let rendered = "Explain why the cache key changed.";
        assert_eq!(
            missing_from_render(live, rendered),
            vec!["Extra context written only on GitHub.".to_owned()]
        );
    }
}
