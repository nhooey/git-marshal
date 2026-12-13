//! Shell command analyzer built on `brush-parser`.
//!
//! Walks the real POSIX/Bash AST to extract:
//! - Flattened `SimpleCommand` list with unwrapped words, wrappers (`env`, `sudo`,
//!   `time`, `command`, `builtin`, `exec`), env assignments, and redirections
//! - Stripped heredoc blocks (`<<`, `<<-`, quoted and unquoted delimiters)
//! - Effective working-directory tracking across `cd`, `pushd`, `popd`, `env -C`,
//!   and `sudo -D`
//! - Bounded recursion into subshells `(...)`, command substitutions `$(...)` and
//!   backticks, process substitutions `<(...)` / `>(...)`, and `sh -c` / `bash -lc`
//!   strings up to `max_depth` (default 4).

use std::io::Cursor;

use brush_parser::ast::{
    self, AndOr, AssignmentValue, Command, CommandPrefixOrSuffixItem, CompoundCommand,
    CompoundList, IoFileRedirectKind, IoFileRedirectTarget, IoRedirect, Pipeline,
    ProcessSubstitutionKind,
};
use brush_parser::word::{self, WordPiece, WordPieceWithSource};
use brush_parser::{Parser, ParserOptions};
use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_DEPTH: usize = 4;

const SHELL_WRAPPERS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh"];
const WRAPPERS: &[&str] = &["env", "sudo", "time", "command", "builtin", "exec"];
const ENV_VALUE_FLAGS: &[&str] = &["-u", "--unset", "-C", "--chdir", "-S", "--split-string"];
const ENV_BOOL_FLAGS: &[&str] = &[
    "-i",
    "-",
    "-0",
    "--null",
    "-v",
    "--debug",
    "--ignore-environment",
];
const SUDO_VALUE_FLAGS: &[&str] = &[
    "-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U", "-T", "--user", "--group", "--chdir",
];
const SUDO_BOOL_FLAGS: &[&str] = &[
    "-A", "-b", "-E", "-H", "-i", "-k", "-K", "-n", "-P", "-S", "-s", "-v",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heredoc {
    pub delimiter: String,
    pub strip_tabs: bool,
    pub quoted: bool,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redirection {
    pub op: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleCommand {
    pub words: Vec<String>,
    pub raw_words: Vec<String>,
    pub wrappers: Vec<String>,
    pub env: Vec<(String, String)>,
    pub redirections: Vec<Redirection>,
    pub cwd: String,
    pub depth: usize,
    pub operator_before: String,
}

impl SimpleCommand {
    pub fn argv0(&self) -> &str {
        self.words.first().map(|w| posix_basename(w)).unwrap_or("")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedShell {
    pub commands: Vec<SimpleCommand>,
    pub heredocs: Vec<Heredoc>,
    pub raw: String,
}

#[derive(Debug, Clone)]
struct CwdState {
    cwd: String,
    prev_cwd: String,
    stack: Vec<String>,
}

pub fn posix_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(&last) = parts.last()
                    && last != ".."
                {
                    parts.pop();
                    continue;
                }
                if !abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if abs {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn resolve_path(cwd: &str, target: &str, home: &str) -> String {
    if target.is_empty() {
        return cwd.to_string();
    }
    if target == "~" {
        return if home.is_empty() {
            "~".to_string()
        } else {
            posix_normpath(home)
        };
    }
    if let Some(rest) = target.strip_prefix("~/") {
        return if home.is_empty() {
            posix_normpath(target)
        } else {
            posix_normpath(&format!("{home}/{rest}"))
        };
    }
    if target.starts_with('/') {
        return posix_normpath(target);
    }
    if cwd.is_empty() {
        posix_normpath(target)
    } else {
        posix_normpath(&format!("{cwd}/{target}"))
    }
}

fn update_cwd(words: &[String], state: &CwdState, home: &str) -> CwdState {
    let Some(first) = words.first() else {
        return state.clone();
    };
    match posix_basename(first) {
        "cd" => {
            let args = &words[1..];
            let mut idx = 0;
            while idx < args.len() && args[idx].starts_with('-') && args[idx] != "-" {
                if args[idx] == "--" {
                    idx += 1;
                    break;
                }
                idx += 1;
            }
            if idx >= args.len() {
                let target = if home.is_empty() {
                    "~".to_string()
                } else {
                    posix_normpath(home)
                };
                return CwdState {
                    cwd: target,
                    prev_cwd: state.cwd.clone(),
                    stack: state.stack.clone(),
                };
            }
            let raw_target = &args[idx];
            if raw_target == "-" {
                if !state.prev_cwd.is_empty() {
                    return CwdState {
                        cwd: state.prev_cwd.clone(),
                        prev_cwd: state.cwd.clone(),
                        stack: state.stack.clone(),
                    };
                }
                return state.clone();
            }
            CwdState {
                cwd: resolve_path(&state.cwd, raw_target, home),
                prev_cwd: state.cwd.clone(),
                stack: state.stack.clone(),
            }
        }
        "pushd" => {
            let args = &words[1..];
            let mut idx = 0;
            while idx < args.len() && (args[idx] == "-n" || args[idx] == "--") {
                let stop = args[idx] == "--";
                idx += 1;
                if stop {
                    break;
                }
            }
            if idx < args.len() {
                let new_cwd = resolve_path(&state.cwd, &args[idx], home);
                let mut stack = vec![state.cwd.clone()];
                stack.extend(state.stack.iter().cloned());
                return CwdState {
                    cwd: new_cwd,
                    prev_cwd: state.cwd.clone(),
                    stack,
                };
            }
            state.clone()
        }
        "popd" => {
            if let Some((top, rest)) = state.stack.split_first() {
                return CwdState {
                    cwd: top.clone(),
                    prev_cwd: state.cwd.clone(),
                    stack: rest.to_vec(),
                };
            }
            state.clone()
        }
        _ => state.clone(),
    }
}

fn is_env_assignment(word: &str) -> Option<(String, String)> {
    let (key, val) = word.split_once('=')?;
    let mut chars = key.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((key.to_string(), val.to_string()))
}

struct StrippedCommand {
    words: Vec<String>,
    wrappers: Vec<String>,
    env: Vec<(String, String)>,
    cwd: String,
}

fn strip_wrappers(
    raw_words: &[String],
    initial_wrappers: &[String],
    initial_env: &[(String, String)],
    cwd: &str,
    home: &str,
) -> StrippedCommand {
    let mut idx = 0;
    let n = raw_words.len();
    let mut wrappers = initial_wrappers.to_vec();
    let mut env = initial_env.to_vec();
    let mut eff_cwd = cwd.to_string();

    while idx < n {
        let head = &raw_words[idx];
        if let Some((k, v)) = is_env_assignment(head) {
            env.push((k, v));
            idx += 1;
            continue;
        }
        let base = posix_basename(head);
        if !WRAPPERS.contains(&base) {
            break;
        }
        match base {
            "env" => {
                wrappers.push("env".to_string());
                idx += 1;
                while idx < n {
                    let tok = &raw_words[idx];
                    if tok == "--" {
                        idx += 1;
                        break;
                    }
                    if ENV_VALUE_FLAGS.contains(&tok.as_str()) {
                        if (tok == "-C" || tok == "--chdir") && idx + 1 < n {
                            eff_cwd = resolve_path(&eff_cwd, &raw_words[idx + 1], home);
                        }
                        idx += 2;
                        continue;
                    }
                    if let Some(dir) = tok.strip_prefix("--chdir=") {
                        eff_cwd = resolve_path(&eff_cwd, dir, home);
                        idx += 1;
                        continue;
                    }
                    if tok.starts_with("--unset=") || tok.starts_with("--split-string=") {
                        idx += 1;
                        continue;
                    }
                    if ENV_BOOL_FLAGS.contains(&tok.as_str())
                        || (tok.starts_with('-') && tok.len() > 1 && !tok.starts_with("--"))
                    {
                        idx += 1;
                        continue;
                    }
                    if let Some((k, v)) = is_env_assignment(tok) {
                        env.push((k, v));
                        idx += 1;
                        continue;
                    }
                    break;
                }
            }
            "sudo" => {
                wrappers.push("sudo".to_string());
                idx += 1;
                while idx < n {
                    let tok = &raw_words[idx];
                    if tok == "--" {
                        idx += 1;
                        break;
                    }
                    if SUDO_VALUE_FLAGS.contains(&tok.as_str()) {
                        if (tok == "-D" || tok == "--chdir") && idx + 1 < n {
                            eff_cwd = resolve_path(&eff_cwd, &raw_words[idx + 1], home);
                        }
                        idx += 2;
                        continue;
                    }
                    if let Some(dir) = tok.strip_prefix("--chdir=") {
                        eff_cwd = resolve_path(&eff_cwd, dir, home);
                        idx += 1;
                        continue;
                    }
                    if tok.starts_with("--user=") || tok.starts_with("--group=") {
                        idx += 1;
                        continue;
                    }
                    if SUDO_BOOL_FLAGS.contains(&tok.as_str())
                        || (tok.starts_with('-') && tok.len() > 1 && !tok.starts_with("--"))
                    {
                        idx += 1;
                        continue;
                    }
                    if let Some((k, v)) = is_env_assignment(tok) {
                        env.push((k, v));
                        idx += 1;
                        continue;
                    }
                    break;
                }
            }
            "time" => {
                wrappers.push("time".to_string());
                idx += 1;
                while idx < n && (raw_words[idx] == "-p" || raw_words[idx] == "--") {
                    let stop = raw_words[idx] == "--";
                    idx += 1;
                    if stop {
                        break;
                    }
                }
            }
            "command" => {
                let mut scan = idx + 1;
                let mut is_lookup = false;
                while scan < n && raw_words[scan].starts_with('-') && raw_words[scan] != "--" {
                    if raw_words[scan][1..].contains(['v', 'V']) {
                        is_lookup = true;
                        break;
                    }
                    scan += 1;
                }
                if is_lookup {
                    break;
                }
                wrappers.push("command".to_string());
                idx += 1;
                while idx < n && (raw_words[idx] == "-p" || raw_words[idx] == "--") {
                    let stop = raw_words[idx] == "--";
                    idx += 1;
                    if stop {
                        break;
                    }
                }
            }
            "builtin" => {
                wrappers.push("builtin".to_string());
                idx += 1;
                if idx < n && raw_words[idx] == "--" {
                    idx += 1;
                }
            }
            "exec" => {
                wrappers.push("exec".to_string());
                idx += 1;
                while idx < n {
                    let tok = &raw_words[idx];
                    if tok == "--" {
                        idx += 1;
                        break;
                    }
                    if tok == "-a" {
                        idx += 2;
                        continue;
                    }
                    if tok == "-c" || tok == "-l" {
                        idx += 1;
                        continue;
                    }
                    break;
                }
            }
            _ => break,
        }
    }

    StrippedCommand {
        words: raw_words[idx..].to_vec(),
        wrappers,
        env,
        cwd: eff_cwd,
    }
}

fn is_shell_c_flag(tok: &str) -> bool {
    let Some(rest) = tok.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphabetic()) && rest.contains('c')
}

fn extract_shell_c_script(words: &[String]) -> Option<&str> {
    let first = words.first()?;
    if !SHELL_WRAPPERS.contains(&posix_basename(first)) {
        return None;
    }
    let mut idx = 1;
    while idx < words.len() {
        let tok = &words[idx];
        if tok == "--" {
            return None;
        }
        if is_shell_c_flag(tok) {
            return words.get(idx + 1).map(String::as_str);
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        return None;
    }
    None
}

fn eval_word_pieces(
    raw: &str,
    pieces: &[WordPieceWithSource],
    out: &mut String,
    subs: &mut Vec<String>,
) {
    for wp in pieces {
        match &wp.piece {
            WordPiece::Text(s) | WordPiece::SingleQuotedText(s) | WordPiece::AnsiCQuotedText(s) => {
                out.push_str(s)
            }
            WordPiece::DoubleQuotedSequence(inner)
            | WordPiece::GettextDoubleQuotedSequence(inner) => {
                eval_word_pieces(raw, inner, out, subs);
            }
            WordPiece::CommandSubstitution(cmd) => {
                subs.push(cmd.clone());
                out.push_str("$(");
                out.push_str(cmd);
                out.push(')');
            }
            WordPiece::BackquotedCommandSubstitution(cmd) => {
                subs.push(cmd.clone());
                out.push('`');
                out.push_str(cmd);
                out.push('`');
            }
            WordPiece::EscapeSequence(s) => {
                let unescaped = s.strip_prefix('\\').unwrap_or(s);
                if unescaped != "\n" {
                    out.push_str(unescaped);
                }
            }
            WordPiece::ArithmeticExpression(expr) => {
                out.push_str("$((");
                out.push_str(&expr.value);
                out.push_str("))");
            }
            WordPiece::TildeExpansion(_) | WordPiece::ParameterExpansion(_) => {
                if let Some(slice) = raw.get(wp.start_index..wp.end_index) {
                    out.push_str(slice);
                }
            }
        }
    }
}

fn unquote_word(raw: &str, subs: &mut Vec<String>) -> String {
    match word::parse(raw, &ParserOptions::default()) {
        Ok(pieces) => {
            let mut out = String::new();
            eval_word_pieces(raw, &pieces, &mut out, subs);
            out
        }
        Err(_) => brush_parser::unquote_str(raw),
    }
}

struct Walker<'a> {
    home: &'a str,
    max_depth: usize,
    commands: Vec<SimpleCommand>,
    heredocs: Vec<Heredoc>,
}

impl<'a> Walker<'a> {
    fn walk_str(&mut self, input: &str, state: &CwdState, depth: usize) {
        let mut parser = Parser::new(Cursor::new(input), &ParserOptions::default());
        let Ok(program) = parser.parse_program() else {
            return;
        };
        let mut cur = state.clone();
        for complete_cmd in &program.complete_commands {
            self.walk_compound_list(complete_cmd, &mut cur, depth);
        }
    }

    fn walk_compound_list(&mut self, list: &CompoundList, state: &mut CwdState, depth: usize) {
        let mut next_op = String::new();
        for item in &list.0 {
            self.walk_and_or(&item.0, state, depth, &next_op);
            next_op = match item.1 {
                ast::SeparatorOperator::Async => "&".to_string(),
                ast::SeparatorOperator::Sequence => ";".to_string(),
            };
        }
    }

    fn walk_and_or(
        &mut self,
        list: &ast::AndOrList,
        state: &mut CwdState,
        depth: usize,
        initial_op: &str,
    ) {
        self.walk_pipeline(&list.first, state, depth, initial_op);
        for item in &list.additional {
            match item {
                AndOr::And(pipeline) => self.walk_pipeline(pipeline, state, depth, "&&"),
                AndOr::Or(pipeline) => self.walk_pipeline(pipeline, state, depth, "||"),
            }
        }
    }

    fn walk_pipeline(
        &mut self,
        pipeline: &Pipeline,
        state: &mut CwdState,
        depth: usize,
        initial_op: &str,
    ) {
        let in_pipe = pipeline.seq.len() > 1;
        let initial_wrappers: Vec<String> = if pipeline.timed.is_some() {
            vec!["time".to_string()]
        } else {
            Vec::new()
        };

        for (i, cmd) in pipeline.seq.iter().enumerate() {
            let op_before = if i == 0 { initial_op } else { "|" };
            let wrappers = if i == 0 { &initial_wrappers[..] } else { &[] };
            let mut local_state = state.clone();
            let target_state = if in_pipe {
                &mut local_state
            } else {
                &mut *state
            };
            self.walk_command(cmd, target_state, depth, op_before, wrappers);
        }
    }

    fn walk_command(
        &mut self,
        cmd: &Command,
        state: &mut CwdState,
        depth: usize,
        op_before: &str,
        initial_wrappers: &[String],
    ) {
        match cmd {
            Command::Simple(simple) => {
                self.walk_simple(simple, state, depth, op_before, initial_wrappers);
            }
            Command::Compound(compound, redirects) => {
                if let Some(list) = redirects {
                    let mut dummy_redirs = Vec::new();
                    let mut dummy_subs = Vec::new();
                    let mut proc_subs = Vec::new();
                    for redir in &list.0 {
                        self.collect_redirect(
                            redir,
                            &mut dummy_redirs,
                            &mut dummy_subs,
                            &mut proc_subs,
                        );
                    }
                    self.recurse_subs(&dummy_subs, &proc_subs, state, depth);
                }
                self.walk_compound(compound, state, depth);
            }
            Command::Function(func) => {
                let mut body_state = state.clone();
                if depth < self.max_depth {
                    self.walk_compound(&func.body.0, &mut body_state, depth + 1);
                }
            }
        }
    }

    fn walk_compound(&mut self, compound: &CompoundCommand, state: &mut CwdState, depth: usize) {
        match compound {
            CompoundCommand::Subshell(sub) => {
                if depth < self.max_depth {
                    let mut sub_state = state.clone();
                    self.walk_compound_list(&sub.list, &mut sub_state, depth + 1);
                }
            }
            CompoundCommand::BraceGroup(bg) => {
                self.walk_compound_list(&bg.list, state, depth);
            }
            CompoundCommand::IfClause(ic) => {
                self.walk_compound_list(&ic.condition, state, depth);
                self.walk_compound_list(&ic.then, state, depth);
                if let Some(elses) = &ic.elses {
                    for el in elses {
                        if let Some(cond) = &el.condition {
                            self.walk_compound_list(cond, state, depth);
                        }
                        self.walk_compound_list(&el.body, state, depth);
                    }
                }
            }
            CompoundCommand::WhileClause(wc) | CompoundCommand::UntilClause(wc) => {
                self.walk_compound_list(&wc.0, state, depth);
                self.walk_compound_list(&wc.1.list, state, depth);
            }
            CompoundCommand::ForClause(fc) => {
                self.walk_compound_list(&fc.body.list, state, depth);
            }
            CompoundCommand::ArithmeticForClause(afc) => {
                self.walk_compound_list(&afc.body.list, state, depth);
            }
            CompoundCommand::CaseClause(cc) => {
                for item in &cc.cases {
                    if let Some(cmd_list) = &item.cmd {
                        self.walk_compound_list(cmd_list, state, depth);
                    }
                }
            }
            CompoundCommand::Coprocess(coproc) => {
                let mut sub_state = state.clone();
                self.walk_command(&coproc.body, &mut sub_state, depth, "", &[]);
            }
            CompoundCommand::Arithmetic(_) | CompoundCommand::ExtendedTest(_) => {}
        }
    }

    fn collect_redirect(
        &mut self,
        redir: &IoRedirect,
        out: &mut Vec<Redirection>,
        subs: &mut Vec<String>,
        proc_subs: &mut Vec<ast::SubshellCommand>,
    ) {
        match redir {
            IoRedirect::File(fd, kind, target) => {
                let op = match fd {
                    Some(n) => format!("{n}{kind}"),
                    None => kind.to_string(),
                };
                let target_str = match target {
                    IoFileRedirectTarget::Filename(w) | IoFileRedirectTarget::Duplicate(w) => {
                        unquote_word(&w.value, subs)
                    }
                    IoFileRedirectTarget::Fd(n) => n.to_string(),
                    IoFileRedirectTarget::ProcessSubstitution(pk, sub) => {
                        proc_subs.push(sub.clone());
                        format!("{pk}({sub})")
                    }
                };
                out.push(Redirection {
                    op,
                    target: target_str,
                });
            }
            IoRedirect::OutputAndError(word, append) => {
                let op = if *append { "&>>" } else { "&>" }.to_string();
                let target = unquote_word(&word.value, subs);
                out.push(Redirection { op, target });
            }
            IoRedirect::HereString(fd, word) => {
                let op = match fd {
                    Some(n) => format!("{n}<<<"),
                    None => "<<<".to_string(),
                };
                let target = unquote_word(&word.value, subs);
                out.push(Redirection { op, target });
            }
            IoRedirect::HereDocument(fd, hd) => {
                let op_base = if hd.remove_tabs { "<<-" } else { "<<" };
                let op = match fd {
                    Some(n) => format!("{n}{op_base}"),
                    None => op_base.to_string(),
                };
                let delim = brush_parser::unquote_str(&hd.here_end.value);
                out.push(Redirection {
                    op,
                    target: delim.clone(),
                });
                self.heredocs.push(Heredoc {
                    delimiter: delim,
                    strip_tabs: hd.remove_tabs,
                    quoted: !hd.requires_expansion,
                    body: hd.doc.value.clone(),
                });
            }
        }
    }

    fn recurse_subs(
        &mut self,
        str_subs: &[String],
        proc_subs: &[ast::SubshellCommand],
        state: &CwdState,
        depth: usize,
    ) {
        if depth >= self.max_depth {
            return;
        }
        for sub_str in str_subs {
            self.walk_str(sub_str, state, depth + 1);
        }
        for proc_sub in proc_subs {
            let mut sub_state = state.clone();
            self.walk_compound_list(&proc_sub.list, &mut sub_state, depth + 1);
        }
    }

    fn walk_simple(
        &mut self,
        simple: &ast::SimpleCommand,
        state: &mut CwdState,
        depth: usize,
        op_before: &str,
        initial_wrappers: &[String],
    ) {
        let mut raw_words: Vec<String> = Vec::new();
        let mut env: Vec<(String, String)> = Vec::new();
        let mut redirections: Vec<Redirection> = Vec::new();
        let mut subs: Vec<String> = Vec::new();
        let mut proc_subs: Vec<ast::SubshellCommand> = Vec::new();

        if let Some(prefix) = &simple.prefix {
            for item in &prefix.0 {
                match item {
                    CommandPrefixOrSuffixItem::IoRedirect(r) => {
                        self.collect_redirect(r, &mut redirections, &mut subs, &mut proc_subs);
                    }
                    CommandPrefixOrSuffixItem::AssignmentWord(assign, _) => {
                        let val_str = match &assign.value {
                            AssignmentValue::Scalar(w) => unquote_word(&w.value, &mut subs),
                            AssignmentValue::Array(_) => assign.value.to_string(),
                        };
                        env.push((assign.name.base_name().to_string(), val_str));
                    }
                    CommandPrefixOrSuffixItem::Word(w) => {
                        raw_words.push(unquote_word(&w.value, &mut subs));
                    }
                    CommandPrefixOrSuffixItem::ProcessSubstitution(pk, sub) => {
                        proc_subs.push(sub.clone());
                        let prefix_ch = match pk {
                            ProcessSubstitutionKind::Read => "<",
                            ProcessSubstitutionKind::Write => ">",
                        };
                        raw_words.push(format!("{prefix_ch}({})", sub.list));
                    }
                }
            }
        }

        if let Some(word) = &simple.word_or_name {
            raw_words.push(unquote_word(&word.value, &mut subs));
        }

        if let Some(suffix) = &simple.suffix {
            for item in &suffix.0 {
                match item {
                    CommandPrefixOrSuffixItem::IoRedirect(r) => {
                        self.collect_redirect(r, &mut redirections, &mut subs, &mut proc_subs);
                    }
                    CommandPrefixOrSuffixItem::Word(w) => {
                        raw_words.push(unquote_word(&w.value, &mut subs));
                    }
                    CommandPrefixOrSuffixItem::AssignmentWord(_, w) => {
                        raw_words.push(unquote_word(&w.value, &mut subs));
                    }
                    CommandPrefixOrSuffixItem::ProcessSubstitution(pk, sub) => {
                        proc_subs.push(sub.clone());
                        let prefix_ch = match pk {
                            ProcessSubstitutionKind::Read => "<",
                            ProcessSubstitutionKind::Write => ">",
                        };
                        raw_words.push(format!("{prefix_ch}({})", sub.list));
                    }
                }
            }
        }

        let StrippedCommand {
            words: unwrapped,
            wrappers,
            env: all_env,
            cwd: eff_cwd,
        } = strip_wrappers(&raw_words, initial_wrappers, &env, &state.cwd, self.home);

        let sub_state = CwdState {
            cwd: eff_cwd.clone(),
            prev_cwd: state.prev_cwd.clone(),
            stack: state.stack.clone(),
        };

        if !raw_words.is_empty() || !redirections.is_empty() {
            self.commands.push(SimpleCommand {
                words: unwrapped.clone(),
                raw_words,
                wrappers,
                env: all_env,
                redirections,
                cwd: eff_cwd,
                depth,
                operator_before: op_before.to_string(),
            });
        }

        self.recurse_subs(&subs, &proc_subs, &sub_state, depth);

        if depth < self.max_depth
            && let Some(script) = extract_shell_c_script(&unwrapped)
        {
            self.walk_str(script, &sub_state, depth + 1);
        }

        *state = update_cwd(&unwrapped, state, self.home);
    }
}

/// Parse `command` in one pass using `brush-parser`.
pub fn parse_commands(command: &str, cwd: &str, home: &str, max_depth: usize) -> ParsedShell {
    let initial = CwdState {
        cwd: if cwd.is_empty() {
            String::new()
        } else {
            posix_normpath(cwd)
        },
        prev_cwd: String::new(),
        stack: Vec::new(),
    };
    let mut walker = Walker {
        home,
        max_depth,
        commands: Vec::new(),
        heredocs: Vec::new(),
    };
    walker.walk_str(command, &initial, 0);
    ParsedShell {
        commands: walker.commands,
        heredocs: walker.heredocs,
        raw: command.to_string(),
    }
}

/// True when `op` is a write redirection operator (`>`, `>>`, `>|`, `&>`, `&>>`, `1>`, ...).
pub fn is_write_redirect(op: &str) -> bool {
    matches!(op, ">" | ">>" | ">|" | "&>" | "&>>" | "1>" | "1>>" | "1>|")
}

pub fn redirect_kind_label(kind: &IoFileRedirectKind) -> &'static str {
    match kind {
        IoFileRedirectKind::Read => "<",
        IoFileRedirectKind::Write => ">",
        IoFileRedirectKind::Append => ">>",
        IoFileRedirectKind::ReadAndWrite => "<>",
        IoFileRedirectKind::Clobber => ">|",
        IoFileRedirectKind::DuplicateInput => "<&",
        IoFileRedirectKind::DuplicateOutput => ">&",
    }
}
