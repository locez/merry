//! Tree-sitter Bash AST parsing for read-only shell classification,
//! security-summary extraction, and pre-execution external path discovery.

use super::git::is_read_only_git_invocation;
use super::shell::{
    BashSecurityAnalysis, ShellPathReference, command_words_have_env_injection, executable_name,
    is_injection_env_key,
};
use crate::{PathAccess, access_policy::normalize_path_lexically};
use std::path::{Component, Path, PathBuf};
use tree_sitter::{Node, Parser, Tree};
use tree_sitter_bash::LANGUAGE as BASH_LANGUAGE;

fn try_parse_bash(script: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&BASH_LANGUAGE.into()).ok()?;
    parser.parse(script, None)
}

/// Parses a strictly plain, expansion-free, redirect-free command sequence
/// joined only by `;`, `|`, `||`, or `&&` (used by the narrow SP3-A shell
/// read-only lane).
pub(super) fn parse_plain_shell_command_sequence(script: &str) -> Option<Vec<Vec<String>>> {
    let tree = try_parse_bash(script)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }

    const ALLOWED_KINDS: &[&str] = &[
        "program",
        "list",
        "pipeline",
        "command",
        "command_name",
        "word",
        "string",
        "string_content",
        "raw_string",
        "number",
        "concatenation",
    ];
    const ALLOWED_PUNCT: &[&str] = &["&&", "||", ";", "|", "\"", "'"];

    let mut stack = vec![root];
    let mut command_nodes = Vec::new();
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if node.is_named() {
            if !ALLOWED_KINDS.contains(&kind) {
                return None;
            }
            if kind == "command" {
                command_nodes.push(node);
            }
        } else if !(ALLOWED_PUNCT.contains(&kind) || kind.trim().is_empty()) {
            return None;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    if command_nodes.is_empty() {
        return None;
    }
    command_nodes.sort_by_key(Node::start_byte);

    let mut commands = Vec::with_capacity(command_nodes.len());
    for command_node in command_nodes {
        let mut words = Vec::new();
        let mut cursor = command_node.walk();
        for child in command_node.children(&mut cursor) {
            if !child.is_named() {
                continue;
            }
            let word = decode_strict_plain_word(child, script)?;
            if word.is_empty() {
                return None;
            }
            words.push(word);
        }
        if words.is_empty() {
            return None;
        }
        commands.push(words);
    }
    Some(commands)
}

fn decode_strict_plain_word(node: Node<'_>, src: &str) -> Option<String> {
    match node.kind() {
        "command_name" => {
            let child = node.named_child(0)?;
            decode_strict_plain_word(child, src)
        }
        "word" | "number" => {
            let text = node.utf8_text(src.as_bytes()).ok()?;
            if text.chars().any(shell_word_character_is_disallowed) {
                return None;
            }
            Some(text.to_owned())
        }
        "raw_string" => {
            let text = node.utf8_text(src.as_bytes()).ok()?;
            text.strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
                .map(str::to_owned)
        }
        "string" => {
            let mut out = String::new();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if !child.is_named() {
                    continue;
                }
                if child.kind() != "string_content" {
                    return None;
                }
                let text = child.utf8_text(src.as_bytes()).ok()?;
                if text.chars().any(|ch| matches!(ch, '$' | '`' | '\\' | '!')) {
                    return None;
                }
                out.push_str(text);
            }
            Some(out)
        }
        "concatenation" => {
            let mut out = String::new();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.is_named() {
                    out.push_str(&decode_strict_plain_word(child, src)?);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn shell_word_character_is_disallowed(character: char) -> bool {
    matches!(
        character,
        '$' | '`'
            | '\\'
            | '<'
            | '>'
            | '('
            | ')'
            | '{'
            | '}'
            | '['
            | ']'
            | '*'
            | '?'
            | '~'
            | '#'
            | '!'
    )
}

/// Parses a bash script into an AST security summary. Returns `None` on syntax
/// errors (such as unclosed quotes) so callers fail closed.
pub(super) fn parse_bash_security_analysis(script: &str) -> Option<BashSecurityAnalysis> {
    let tree = try_parse_bash(script)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }

    let mut stack = vec![root];
    let mut command_nodes = Vec::new();
    let mut env_injection = false;

    while let Some(node) = stack.pop() {
        match node.kind() {
            "command" => command_nodes.push(node),
            "variable_assignment" => {
                if let Some(key) = variable_assignment_key(node, script)
                    && is_injection_env_key(key)
                {
                    env_injection = true;
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    command_nodes.sort_by_key(Node::start_byte);

    let mut commands = Vec::with_capacity(command_nodes.len());
    for command_node in command_nodes {
        let mut words = Vec::new();
        let mut cursor = command_node.walk();
        for child in command_node.children(&mut cursor) {
            if !child.is_named() || is_non_arg_child(child) {
                continue;
            }
            let decoded = decode_security_word(child, script);
            if !decoded.is_empty() {
                words.push(decoded);
            }
        }
        if !words.is_empty() {
            if command_words_have_env_injection(&words) {
                env_injection = true;
            }
            commands.push(words);
        }
    }

    Some(BashSecurityAnalysis {
        commands,
        env_injection,
    })
}

fn variable_assignment_key<'a>(node: Node<'_>, src: &'a str) -> Option<&'a str> {
    if let Some(name_node) = node.child_by_field_name("name")
        && let Ok(text) = name_node.utf8_text(src.as_bytes())
    {
        return Some(text);
    }
    node.utf8_text(src.as_bytes())
        .ok()
        .and_then(|text| text.split('=').next())
}

/// Decodes a command word for security analysis. Expansion-free quotes are
/// unwrapped so `env "LD_PRELOAD=..."` or `"rm"` cannot hide behind quoting;
/// dynamic nodes keep their raw source text so `$VAR`/`$(...)` remain visible.
fn decode_security_word(node: Node<'_>, src: &str) -> String {
    match node.kind() {
        "command_name" => node
            .named_child(0)
            .map(|child| decode_security_word(child, src))
            .unwrap_or_default(),
        "raw_string" => node
            .utf8_text(src.as_bytes())
            .ok()
            .and_then(|text| {
                text.strip_prefix('\'')
                    .and_then(|rest| rest.strip_suffix('\''))
            })
            .unwrap_or_default()
            .to_owned(),
        "string" => {
            let mut out = String::new();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if !child.is_named() {
                    continue;
                }
                if child.kind() == "string_content" {
                    if let Ok(text) = child.utf8_text(src.as_bytes()) {
                        out.push_str(text);
                    }
                } else if let Ok(text) = child.utf8_text(src.as_bytes()) {
                    out.push_str(text);
                }
            }
            out
        }
        "concatenation" => {
            let mut out = String::new();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.is_named() {
                    out.push_str(&decode_security_word(child, src));
                }
            }
            out
        }
        _ => node.utf8_text(src.as_bytes()).unwrap_or("").to_owned(),
    }
}

fn is_non_arg_child(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "variable_assignment" | "file_redirect" | "heredoc_redirect" | "comment"
    )
}

/// Extracts normalized absolute filesystem paths explicitly named by a bash script.
pub(super) fn extract_shell_path_references_from_script(
    script: &str,
    initial_cwd: &Path,
    home: Option<&Path>,
) -> Vec<ShellPathReference> {
    let Some(tree) = try_parse_bash(script).filter(|t| !t.root_node().has_error()) else {
        return Vec::new();
    };
    let (mut nodes, mut stack) = (Vec::new(), vec![tree.root_node()]);
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "command" | "file_redirect") {
            nodes.push(node);
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    nodes.sort_by_key(Node::start_byte);

    let (init, home_buf) = (
        normalize_path_lexically(initial_cwd),
        home.map(normalize_path_lexically),
    );
    let home = home_buf.as_deref();
    let (mut cwd, mut refs) = (init.clone(), Vec::new());
    for node in nodes {
        let rel = !cwd.starts_with(&init);
        if node.kind() == "file_redirect" {
            let mut c = node.walk();
            let ro = node
                .children(&mut c)
                .any(|n| !n.is_named() && n.utf8_text(script.as_bytes()) == Ok("<"));
            if let Some((t, u)) = node
                .child_by_field_name("destination")
                .and_then(|d| decode_path_word(d, script, home))
                && let Some(p) = resolve_path(&t, u, &cwd, home, rel)
            {
                record_ref(&mut refs, p, !ro);
            }
        } else {
            extract_cmd_paths(node, script, &mut cwd, home, rel, &mut refs);
        }
    }
    refs
}

fn extract_cmd_paths(
    node: Node<'_>,
    src: &str,
    cwd: &mut PathBuf,
    home: Option<&Path>,
    rel: bool,
    out: &mut Vec<ShellPathReference>,
) {
    const WRAPPERS: &[&str] = &["command", "nohup", "time", "env"];
    const WRITES: &[&str] = &[
        "mv", "rm", "rmdir", "touch", "mkdir", "tee", "chmod", "chown", "chgrp", "truncate",
        "shred",
    ];
    let mut c = node.walk();
    let words: Vec<Option<(String, bool)>> = node
        .children(&mut c)
        .filter(|n| n.is_named() && !is_non_arg_child(*n))
        .map(|n| decode_path_word(n, src, home))
        .filter(|w| w.as_ref().is_none_or(|(t, _)| !t.is_empty()))
        .collect();
    let mut cmd = words.as_slice();
    while let Some(Some((w, _))) = cmd.first()
        && WRAPPERS.contains(&executable_name(w).as_str())
    {
        let is_env = executable_name(w) == "env";
        cmd = &cmd[1..];
        let skip = cmd.iter().take_while(
            |w| matches!(w, Some((t, _)) if t.starts_with('-') || (is_env && t.contains('='))),
        );
        let n = skip.count();
        cmd = &cmd[n..];
    }
    let Some(Some((first, first_u))) = cmd.first() else {
        return;
    };
    let exec = executable_name(first);
    if (first.contains('/') || first.starts_with('~'))
        && let Some(p) = resolve_path(first, *first_u, cwd, home, rel)
    {
        record_ref(out, p, false);
    }
    if exec == "cd" {
        if let Some(Some((t, u))) = cmd[1..]
            .iter()
            .find(|w| w.as_ref().is_none_or(|(t, _)| !t.starts_with('-')))
            && t != "-"
            && !t.contains(['*', '?', '['])
            && let Some(dir) = resolve_path(t, *u, cwd, home, true)
        {
            record_ref(out, dir.clone(), false);
            *cwd = dir;
        }
        return;
    }
    let write_all = WRITES.contains(&exec.as_str())
        || (exec == "sed"
            && cmd[1..]
                .iter()
                .flatten()
                .any(|(t, _)| t.starts_with("-i") || t.starts_with("--in-place")))
        || (exec == "git"
            && !is_read_only_git_invocation(
                &cmd.iter()
                    .map(|w| w.as_ref().map_or_else(String::new, |(t, _)| t.clone()))
                    .collect::<Vec<_>>(),
            ));
    let dest_only = matches!(exec.as_str(), "cp" | "install" | "ln");
    let paths: Vec<PathBuf> = cmd[1..]
        .iter()
        .flatten()
        .filter_map(|(t, u)| resolve_path(t, *u, cwd, home, rel))
        .collect();
    let last = paths.len().saturating_sub(1);
    for (i, p) in paths.into_iter().enumerate() {
        record_ref(out, p, write_all || (dest_only && i == last && last > 0));
    }
}

fn resolve_path(
    raw_tok: &str,
    tilde: bool,
    cwd: &Path,
    home: Option<&Path>,
    rel: bool,
) -> Option<PathBuf> {
    let tok = if let Some((_, v)) = raw_tok
        .starts_with("--")
        .then(|| raw_tok.split_once('='))
        .flatten()
    {
        v
    } else if raw_tok.len() > 2
        && raw_tok.as_bytes()[0] == b'-'
        && raw_tok.as_bytes()[1].is_ascii_alphabetic()
        && matches!(&raw_tok[2..], r if r.starts_with('/') || r.starts_with("~/") || r == "~")
    {
        &raw_tok[2..]
    } else {
        raw_tok
    };
    if tok.is_empty() || tok.starts_with('-') || tok.contains("://") {
        return None;
    }
    let raw = if tilde
        && let Some(p) = merry_core::host_paths::expand_home_tilde_path_with_home(tok, home)
    {
        p
    } else if Path::new(tok).is_absolute() {
        PathBuf::from(tok)
    } else if rel || tok == ".." || tok.starts_with("../") || tok.starts_with("..\\") {
        cwd.join(tok)
    } else {
        return None;
    };
    let is_glob = |s: &str| s.contains(['*', '?', '[']);
    let had_glob = is_glob(&raw.to_string_lossy());
    let prefix: PathBuf = raw
        .components()
        .take_while(|c| !matches!(c, Component::Normal(p) if is_glob(&p.to_string_lossy())))
        .collect();
    let norm = normalize_path_lexically(&prefix);
    if (had_glob && home == Some(norm.as_path())) || !norm.is_absolute() || norm == Path::new("/") {
        return None;
    }
    Some(norm)
}

fn record_ref(out: &mut Vec<ShellPathReference>, path: PathBuf, rw: bool) {
    let access = if rw {
        PathAccess::ReadWrite
    } else {
        PathAccess::ReadOnly
    };
    match out.iter_mut().find(|e| e.path == path) {
        Some(e) if rw => e.access = PathAccess::ReadWrite,
        Some(_) => {}
        None => out.push(ShellPathReference { path, access }),
    }
}

fn decode_path_word(node: Node<'_>, src: &str, home: Option<&Path>) -> Option<(String, bool)> {
    let txt = |n: Node<'_>| n.utf8_text(src.as_bytes()).ok();
    match node.kind() {
        "command_name" => decode_path_word(node.named_child(0)?, src, home),
        "word" | "number" => Some((txt(node)?.to_owned(), true)),
        "string_content" => Some((txt(node)?.to_owned(), false)),
        "raw_string" => Some((
            txt(node)?
                .strip_prefix('\'')?
                .strip_suffix('\'')?
                .to_owned(),
            false,
        )),
        "simple_expansion" | "expansion" => match (txt(node)?, home) {
            ("$HOME" | "${HOME}", Some(h)) => Some((h.to_string_lossy().into_owned(), true)),
            _ => None,
        },
        "string" | "concatenation" => {
            let concat = node.kind() == "concatenation";
            let (mut out, mut unq) = (String::new(), false);
            let mut c = node.walk();
            for (i, ch) in node.children(&mut c).filter(Node::is_named).enumerate() {
                let (part, pu) = decode_path_word(ch, src, home)?;
                if i == 0 {
                    unq = concat && pu;
                }
                out.push_str(&part);
            }
            Some((out, unq))
        }
        _ => None,
    }
}
