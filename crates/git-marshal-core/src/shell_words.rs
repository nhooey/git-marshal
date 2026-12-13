//! Pure POSIX shell command tokenizer, heredoc extractor, wrapper/env
//! unwrapper, `cd`/`pushd`/`popd` CWD tracker, and bounded recursive parser.

/// Maximum recursion depth for subshells, command substitutions, and
/// `sh -c`/`bash -lc` invocations.
pub const MAX_RECURSION_DEPTH: usize = 4;

/// A single shell redirection attached to a simple command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirection {
    pub op: String,
    pub target: String,
}

/// A parsed heredoc body stripped from the command stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHeredoc {
    pub delimiter: String,
    pub strip_tabs: bool,
    pub quoted: bool,
    pub body: String,
}

/// A single extracted simple command with unwrapped wrappers, env assignments,
/// redirections, tracked working directory, recursion depth, and preceding
/// list/pipeline operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    pub words: Vec<String>,
    pub wrappers: Vec<String>,
    pub env: Vec<(String, String)>,
    pub redirections: Vec<Redirection>,
    pub cwd: String,
    pub depth: usize,
    pub operator_before: String,
}

/// Full result of parsing a shell command string.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellParseResult {
    pub commands: Vec<ParsedCommand>,
    pub heredocs: Vec<ParsedHeredoc>,
}

/// Parses `command` starting from `cwd` and optional `home` directory,
/// returning all extracted simple commands (up to [`MAX_RECURSION_DEPTH`]) and
/// stripped heredoc bodies.
#[must_use]
pub fn parse_shell_commands(command: &str, cwd: &str, home: Option<&str>) -> ShellParseResult {
    let mut state = CwdState {
        cwd: cwd.to_owned(),
        oldpwd: None,
        home: home.unwrap_or(cwd).to_owned(),
        dir_stack: Vec::new(),
    };
    let mut out = ShellParseResult::default();
    parse_into(command, 0, &mut state, &mut out);
    out
}

#[derive(Debug, Clone)]
struct CwdState {
    cwd: String,
    oldpwd: Option<String>,
    home: String,
    dir_stack: Vec<String>,
}

#[derive(Debug, Clone)]
struct PendingHeredoc {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
}

#[derive(Debug, Clone)]
struct RawToken {
    text: String,
    quoted: bool,
    substitutions: Vec<String>,
}

#[derive(Debug, Clone)]
struct RawCommand {
    tokens: Vec<RawToken>,
    redirections: Vec<Redirection>,
    operator_before: String,
}

fn parse_into(input: &str, depth: usize, cwd_state: &mut CwdState, out: &mut ShellParseResult) {
    if depth > MAX_RECURSION_DEPTH {
        return;
    }

    let chars: Vec<char> = input.chars().collect();
    let mut idx = 0usize;
    let mut current_tokens: Vec<RawToken> = Vec::new();
    let mut current_redirs: Vec<Redirection> = Vec::new();
    let mut pending_heredocs: Vec<PendingHeredoc> = Vec::new();
    let mut operator_before = String::new();

    while idx < chars.len() {
        let ch = chars[idx];

        // Line continuation outside quotes.
        if ch == '\\' && chars.get(idx + 1) == Some(&'\n') {
            idx += 2;
            continue;
        }

        // Newline terminates command and consumes queued heredoc bodies.
        if ch == '\n' {
            flush_raw_command(
                &mut current_tokens,
                &mut current_redirs,
                &operator_before,
                depth,
                cwd_state,
                out,
            );
            operator_before = "\n".to_owned();
            idx += 1;

            if !pending_heredocs.is_empty() {
                let queued = std::mem::take(&mut pending_heredocs);
                for hd in queued {
                    let body = consume_heredoc_body(&chars, &mut idx, &hd);
                    out.heredocs.push(ParsedHeredoc {
                        delimiter: hd.delimiter,
                        strip_tabs: hd.strip_tabs,
                        quoted: hd.quoted,
                        body,
                    });
                }
            }
            continue;
        }

        // Horizontal whitespace.
        if ch.is_whitespace() {
            idx += 1;
            continue;
        }

        // Shell comment at token start.
        if ch == '#' {
            while idx < chars.len() && chars[idx] != '\n' {
                idx += 1;
            }
            continue;
        }

        // Subshell `(...)`.
        if ch == '(' {
            flush_raw_command(
                &mut current_tokens,
                &mut current_redirs,
                &operator_before,
                depth,
                cwd_state,
                out,
            );
            let inner = extract_balanced_group(&chars, &mut idx, '(', ')');
            if depth < MAX_RECURSION_DEPTH {
                let mut sub_state = cwd_state.clone();
                parse_into(&inner, depth + 1, &mut sub_state, out);
            }
            continue;
        }

        if ch == ')' {
            idx += 1;
            continue;
        }

        // Command separators (`&&`, `||`, `;`, `|`, `&`).
        if matches!(ch, ';' | '|' | '&') {
            flush_raw_command(
                &mut current_tokens,
                &mut current_redirs,
                &operator_before,
                depth,
                cwd_state,
                out,
            );
            if ch == '&' && chars.get(idx + 1) == Some(&'&') {
                operator_before = "&&".to_owned();
                idx += 2;
            } else if ch == '|' && chars.get(idx + 1) == Some(&'|') {
                operator_before = "||".to_owned();
                idx += 2;
            } else {
                operator_before = ch.to_string();
                idx += 1;
            }
            continue;
        }

        // Redirections (with optional leading file descriptor digits).
        if let Some((op, is_heredoc, strip_tabs)) = try_read_redirection_op(&chars, &mut idx) {
            skip_horizontal_ws(&chars, &mut idx);
            if let Some(target_tok) = read_word(&chars, &mut idx) {
                if is_heredoc {
                    pending_heredocs.push(PendingHeredoc {
                        delimiter: target_tok.text.clone(),
                        strip_tabs,
                        quoted: target_tok.quoted,
                    });
                }
                current_redirs.push(Redirection {
                    op,
                    target: target_tok.text,
                });
            }
            continue;
        }

        // Regular word token.
        if let Some(tok) = read_word(&chars, &mut idx) {
            current_tokens.push(tok);
        } else {
            idx += 1;
        }
    }

    flush_raw_command(
        &mut current_tokens,
        &mut current_redirs,
        &operator_before,
        depth,
        cwd_state,
        out,
    );
}

fn flush_raw_command(
    tokens: &mut Vec<RawToken>,
    redirs: &mut Vec<Redirection>,
    operator_before: &str,
    depth: usize,
    cwd_state: &mut CwdState,
    out: &mut ShellParseResult,
) {
    if tokens.is_empty() && redirs.is_empty() {
        return;
    }

    let raw = RawCommand {
        tokens: std::mem::take(tokens),
        redirections: std::mem::take(redirs),
        operator_before: operator_before.to_owned(),
    };

    let all_substs: Vec<String> = raw
        .tokens
        .iter()
        .flat_map(|t| t.substitutions.iter().cloned())
        .collect();

    let raw_words: Vec<String> = raw.tokens.into_iter().map(|t| t.text).collect();
    let trimmed_words = strip_leading_keywords(&raw_words);
    if trimmed_words.is_empty() {
        return;
    }

    let unwrapped = unwrap_wrappers_and_env(trimmed_words);
    if unwrapped.words.is_empty() {
        return;
    }

    let cmd_cwd = unwrapped.scoped_chdir.as_deref().map_or_else(
        || cwd_state.cwd.clone(),
        |dir| normalize_posix_path(&cwd_state.cwd, dir),
    );

    let shell_c_script = extract_shell_c_script(&unwrapped.words);

    let parsed_cmd = ParsedCommand {
        words: unwrapped.words.clone(),
        wrappers: unwrapped.wrappers,
        env: unwrapped.env,
        redirections: raw.redirections,
        cwd: cmd_cwd.clone(),
        depth,
        operator_before: raw.operator_before,
    };
    out.commands.push(parsed_cmd);

    // Update persistent CWD state for `cd`/`pushd`/`popd` (when not scoped by `env -C`).
    if unwrapped.scoped_chdir.is_none() {
        apply_cwd_builtin(&unwrapped.words, cwd_state);
    }

    // Recurse into command substitutions found inside words.
    if depth < MAX_RECURSION_DEPTH {
        for subst in all_substs {
            let mut sub_state = cwd_state.clone();
            sub_state.cwd = cmd_cwd.clone();
            parse_into(&subst, depth + 1, &mut sub_state, out);
        }

        if let Some(script) = shell_c_script {
            let mut sub_state = cwd_state.clone();
            sub_state.cwd = cmd_cwd;
            parse_into(&script, depth + 1, &mut sub_state, out);
        }
    }
}

fn strip_leading_keywords(words: &[String]) -> &[String] {
    const LEADING_KEYWORDS: &[&str] = &[
        "if", "then", "else", "elif", "fi", "do", "done", "while", "until", "for", "case", "esac",
        "{", "}", "!",
    ];
    let mut slice = words;
    while let Some((first, rest)) = slice.split_first() {
        if LEADING_KEYWORDS.contains(&first.as_str()) {
            slice = rest;
        } else {
            break;
        }
    }
    slice
}

struct UnwrappedCommand {
    words: Vec<String>,
    wrappers: Vec<String>,
    env: Vec<(String, String)>,
    scoped_chdir: Option<String>,
}

fn unwrap_wrappers_and_env(words: &[String]) -> UnwrappedCommand {
    let mut wrappers = Vec::new();
    let mut env = Vec::new();
    let mut scoped_chdir: Option<String> = None;
    let mut idx = 0usize;

    loop {
        // Consume leading `VAR=val` assignments.
        while idx < words.len() {
            if let Some((k, v)) = split_env_assignment(&words[idx]) {
                env.push((k.to_owned(), v.to_owned()));
                idx += 1;
            } else {
                break;
            }
        }

        let Some(program) = words.get(idx) else {
            break;
        };
        let bin = program.rsplit('/').next().unwrap_or(program.as_str());

        match bin {
            "env" => {
                wrappers.push("env".to_owned());
                idx += 1;
                while idx < words.len() {
                    let arg = words[idx].as_str();
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if arg == "-C" || arg == "--chdir" {
                        if let Some(dir) = words.get(idx + 1) {
                            scoped_chdir = Some(dir.clone());
                        }
                        idx += 2;
                    } else if let Some(dir) = arg.strip_prefix("--chdir=") {
                        scoped_chdir = Some(dir.to_owned());
                        idx += 1;
                    } else if matches!(arg, "-u" | "--unset" | "-S" | "--split-string") {
                        idx += 2;
                    } else if arg.starts_with('-') {
                        idx += 1;
                    } else if let Some((k, v)) = split_env_assignment(arg) {
                        env.push((k.to_owned(), v.to_owned()));
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "sudo" => {
                wrappers.push("sudo".to_owned());
                idx += 1;
                while idx < words.len() {
                    let arg = words[idx].as_str();
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(
                        arg,
                        "-u" | "-g" | "-p" | "-r" | "-t" | "-C" | "-D" | "-h" | "-T"
                    ) {
                        idx += 2;
                    } else if arg.starts_with('-') {
                        idx += 1;
                    } else if let Some((k, v)) = split_env_assignment(arg) {
                        env.push((k.to_owned(), v.to_owned()));
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "time" => {
                wrappers.push("time".to_owned());
                idx += 1;
                while idx < words.len() {
                    let arg = words[idx].as_str();
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(arg, "-f" | "-o") {
                        idx += 2;
                    } else if arg.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "command" => {
                // `command -v` and `command -V` are lookup builtins, not wrappers.
                let mut probe = idx + 1;
                let mut is_lookup = false;
                while probe < words.len() {
                    let arg = words[probe].as_str();
                    if arg == "--" {
                        probe += 1;
                        break;
                    }
                    if arg == "-v" || arg == "-V" {
                        is_lookup = true;
                        break;
                    }
                    if arg.starts_with('-') {
                        probe += 1;
                    } else {
                        break;
                    }
                }
                if is_lookup {
                    break;
                }
                wrappers.push("command".to_owned());
                idx = probe;
            }
            "builtin" | "nohup" | "noglob" => {
                wrappers.push(bin.to_owned());
                idx += 1;
                if words.get(idx).is_some_and(|w| w == "--") {
                    idx += 1;
                }
            }
            "exec" => {
                wrappers.push("exec".to_owned());
                idx += 1;
                while idx < words.len() {
                    let arg = words[idx].as_str();
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if arg == "-a" {
                        idx += 2;
                    } else if arg.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            _ => break,
        }
    }

    UnwrappedCommand {
        words: words.get(idx..).unwrap_or(&[]).to_vec(),
        wrappers,
        env,
        scoped_chdir,
    }
}

fn split_env_assignment(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once('=')?;
    let mut chars = name.chars();
    let first = chars.next()?;
    if (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        Some((name, value))
    } else {
        None
    }
}

fn extract_shell_c_script(words: &[String]) -> Option<String> {
    let (program, args) = words.split_first()?;
    let bin = program.rsplit('/').next().unwrap_or(program.as_str());
    if !matches!(bin, "sh" | "bash" | "zsh" | "dash" | "ksh") {
        return None;
    }

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            break;
        }
        if arg == "-c" || is_short_flag_bundle_with_c(arg) {
            return args.get(idx + 1).cloned();
        }
        if !arg.starts_with('-') {
            break;
        }
        idx += 1;
    }
    None
}

fn is_short_flag_bundle_with_c(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty()
        && !rest.starts_with('-')
        && rest.bytes().all(|b| b.is_ascii_alphabetic())
        && rest.contains('c')
}

fn apply_cwd_builtin(words: &[String], state: &mut CwdState) {
    let Some((cmd, args)) = words.split_first() else {
        return;
    };
    match cmd.as_str() {
        "cd" => {
            let target = args
                .iter()
                .find(|arg| arg.as_str() != "-L" && arg.as_str() != "-P" && arg.as_str() != "--");
            match target.map(String::as_str) {
                None | Some("~") => {
                    state.oldpwd = Some(state.cwd.clone());
                    state.cwd = state.home.clone();
                }
                Some("-") => {
                    if let Some(prev) = state.oldpwd.replace(state.cwd.clone()) {
                        state.cwd = prev;
                    }
                }
                Some(path) => {
                    state.oldpwd = Some(state.cwd.clone());
                    state.cwd = normalize_posix_path(&state.cwd, path);
                }
            }
        }
        "pushd" => {
            if let Some(target) = args.iter().find(|arg| !arg.starts_with('-')) {
                state.dir_stack.push(state.cwd.clone());
                state.cwd = normalize_posix_path(&state.cwd, target);
            }
        }
        "popd" => {
            if let Some(prev) = state.dir_stack.pop() {
                state.cwd = prev;
            }
        }
        _ => {}
    }
}

fn normalize_posix_path(base: &str, target: &str) -> String {
    let combined = if target.starts_with('/') {
        target.to_owned()
    } else if base.ends_with('/') {
        format!("{base}{target}")
    } else {
        format!("{base}/{target}")
    };

    let mut stack: Vec<&str> = Vec::new();
    for segment in combined.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                let _ = stack.pop();
            }
            part => stack.push(part),
        }
    }

    if stack.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", stack.join("/"))
    }
}

fn skip_horizontal_ws(chars: &[char], idx: &mut usize) {
    while *idx < chars.len() && (chars[*idx] == ' ' || chars[*idx] == '\t') {
        *idx += 1;
    }
}

fn try_read_redirection_op(chars: &[char], idx: &mut usize) -> Option<(String, bool, bool)> {
    let start = *idx;
    let mut pos = start;

    while pos < chars.len() && chars[pos].is_ascii_digit() {
        pos += 1;
    }
    let fd_prefix: String = chars[start..pos].iter().collect();

    let &ch = chars.get(pos)?;
    if ch != '<' && ch != '>' {
        return None;
    }

    // Bare digits must be immediately adjacent to `<` or `>`.
    if ch == '<' {
        if chars.get(pos + 1) == Some(&'<') && chars.get(pos + 2) == Some(&'<') {
            *idx = pos + 3;
            return Some((format!("{fd_prefix}<<<"), false, false));
        }
        if chars.get(pos + 1) == Some(&'<') && chars.get(pos + 2) == Some(&'-') {
            *idx = pos + 3;
            return Some((format!("{fd_prefix}<<-"), true, true));
        }
        if chars.get(pos + 1) == Some(&'<') {
            *idx = pos + 2;
            return Some((format!("{fd_prefix}<<"), true, false));
        }
        if matches!(chars.get(pos + 1), Some('&' | '>')) {
            let next = chars[pos + 1];
            *idx = pos + 2;
            return Some((format!("{fd_prefix}<{next}"), false, false));
        }
        *idx = pos + 1;
        return Some((format!("{fd_prefix}<"), false, false));
    }

    // `ch == '>'`
    if chars.get(pos + 1) == Some(&'>') {
        *idx = pos + 2;
        return Some((format!("{fd_prefix}>>"), false, false));
    }
    if matches!(chars.get(pos + 1), Some('&' | '|')) {
        let next = chars[pos + 1];
        *idx = pos + 2;
        return Some((format!("{fd_prefix}>{next}"), false, false));
    }
    *idx = pos + 1;
    Some((format!("{fd_prefix}>"), false, false))
}

fn read_word(chars: &[char], idx: &mut usize) -> Option<RawToken> {
    let mut text = String::new();
    let mut quoted = false;
    let mut substitutions = Vec::new();
    let mut consumed = false;

    while *idx < chars.len() {
        let ch = chars[*idx];

        if ch == '\\' && chars.get(*idx + 1) == Some(&'\n') {
            *idx += 2;
            continue;
        }

        if ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '(' | ')' | '<' | '>') {
            break;
        }

        consumed = true;
        match ch {
            '\'' => {
                quoted = true;
                *idx += 1;
                while *idx < chars.len() && chars[*idx] != '\'' {
                    text.push(chars[*idx]);
                    *idx += 1;
                }
                if *idx < chars.len() {
                    *idx += 1;
                }
            }
            '"' => {
                quoted = true;
                *idx += 1;
                while *idx < chars.len() && chars[*idx] != '"' {
                    let cur = chars[*idx];
                    if cur == '\\' && *idx + 1 < chars.len() {
                        let next = chars[*idx + 1];
                        if next == '\n' {
                            *idx += 2;
                        } else if matches!(next, '"' | '\\' | '$' | '`') {
                            text.push(next);
                            *idx += 2;
                        } else {
                            text.push('\\');
                            text.push(next);
                            *idx += 2;
                        }
                    } else if cur == '$' && chars.get(*idx + 1) == Some(&'(') {
                        *idx += 1;
                        let inner = extract_balanced_group(chars, idx, '(', ')');
                        text.push_str("$(");
                        text.push_str(&inner);
                        text.push(')');
                        substitutions.push(inner);
                    } else if cur == '`' {
                        let inner = extract_backtick(chars, idx);
                        text.push('`');
                        text.push_str(&inner);
                        text.push('`');
                        substitutions.push(inner);
                    } else {
                        text.push(cur);
                        *idx += 1;
                    }
                }
                if *idx < chars.len() {
                    *idx += 1;
                }
            }
            '\\' => {
                quoted = true;
                if *idx + 1 < chars.len() {
                    text.push(chars[*idx + 1]);
                    *idx += 2;
                } else {
                    *idx += 1;
                }
            }
            '$' if chars.get(*idx + 1) == Some(&'(') => {
                *idx += 1;
                let inner = extract_balanced_group(chars, idx, '(', ')');
                text.push_str("$(");
                text.push_str(&inner);
                text.push(')');
                substitutions.push(inner);
            }
            '`' => {
                let inner = extract_backtick(chars, idx);
                text.push('`');
                text.push_str(&inner);
                text.push('`');
                substitutions.push(inner);
            }
            other => {
                text.push(other);
                *idx += 1;
            }
        }
    }

    consumed.then_some(RawToken {
        text,
        quoted,
        substitutions,
    })
}

fn extract_balanced_group(chars: &[char], idx: &mut usize, open: char, close: char) -> String {
    let mut inner = String::new();
    if chars.get(*idx) != Some(&open) {
        return inner;
    }
    *idx += 1;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;

    while *idx < chars.len() && depth > 0 {
        let ch = chars[*idx];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            inner.push(ch);
            *idx += 1;
        } else if in_double {
            if ch == '\\' && *idx + 1 < chars.len() {
                inner.push(ch);
                inner.push(chars[*idx + 1]);
                *idx += 2;
            } else {
                if ch == '"' {
                    in_double = false;
                }
                inner.push(ch);
                *idx += 1;
            }
        } else {
            if ch == '\\' && *idx + 1 < chars.len() {
                inner.push(ch);
                inner.push(chars[*idx + 1]);
                *idx += 2;
                continue;
            }
            if ch == '\'' {
                in_single = true;
                inner.push(ch);
                *idx += 1;
            } else if ch == '"' {
                in_double = true;
                inner.push(ch);
                *idx += 1;
            } else if ch == open {
                depth += 1;
                inner.push(ch);
                *idx += 1;
            } else if ch == close {
                depth -= 1;
                if depth > 0 {
                    inner.push(ch);
                }
                *idx += 1;
            } else {
                inner.push(ch);
                *idx += 1;
            }
        }
    }

    inner
}

fn extract_backtick(chars: &[char], idx: &mut usize) -> String {
    let mut inner = String::new();
    if chars.get(*idx) != Some(&'`') {
        return inner;
    }
    *idx += 1;
    while *idx < chars.len() && chars[*idx] != '`' {
        if chars[*idx] == '\\' && *idx + 1 < chars.len() {
            inner.push(chars[*idx + 1]);
            *idx += 2;
        } else {
            inner.push(chars[*idx]);
            *idx += 1;
        }
    }
    if *idx < chars.len() {
        *idx += 1;
    }
    inner
}

fn consume_heredoc_body(chars: &[char], idx: &mut usize, hd: &PendingHeredoc) -> String {
    let mut body = String::new();
    while *idx < chars.len() {
        let line_start = *idx;
        while *idx < chars.len() && chars[*idx] != '\n' {
            *idx += 1;
        }
        let has_newline = *idx < chars.len() && chars[*idx] == '\n';
        let raw_line: String = chars[line_start..*idx].iter().collect();
        if has_newline {
            *idx += 1;
        }

        let stripped_line = if hd.strip_tabs {
            raw_line.trim_start_matches('\t')
        } else {
            raw_line.as_str()
        };

        if stripped_line == hd.delimiter {
            break;
        }

        body.push_str(stripped_line);
        if has_newline {
            body.push('\n');
        }
    }
    body
}
