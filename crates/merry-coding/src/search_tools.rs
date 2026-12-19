//! Action-PATH and host-runner probe for the search tools the coding prompt prefers.
//!
//! The prompt asks for modern search tools because their output is easier to
//! scope and bound than `grep -r` or `find`. Merry probes the PATH that
//! sandboxed actions inherit while it composes the coding profile and merges
//! any extra commands declared by the configured
//! [`merry_runtime::ProcessRunner`], so the model knows which tools are
//! actually invocable without probing `PATH` first.

use merry_process::action_process_path;
use std::{collections::BTreeSet, ffi::OsStr, path::Path};

/// Program names probed on the action PATH, in prompt preference order.
const RIPGREP_PROGRAM: &str = "rg";
const FD_PROGRAMS: [&str; 2] = ["fd", "fdfind"];
/// Maximum number of normalized host extra commands rendered verbatim in the prompt.
pub(crate) const MAX_DISPLAYED_EXTRA_COMMANDS: usize = 64;
/// Maximum byte/character length of a single normalized bare command name.
pub(crate) const MAX_EXTRA_COMMAND_LEN: usize = 64;

/// Which preferred search tools the action PATH and host runner expose.
///
/// The fields are private so callers describe availability through
/// [`SearchToolAvailability::summary_line`] instead of re-deriving prompt text.
#[derive(Debug, Clone)]
pub(crate) struct SearchToolAvailability {
    path_ripgrep: bool,
    path_fd: bool,
    extra_ripgrep: bool,
    extra_fd: bool,
    extra_commands: Vec<String>,
    omitted_extra_commands: usize,
}

impl SearchToolAvailability {
    /// Probes `path` for the preferred search tools and merges optional
    /// runner-declared `extra_commands`.
    ///
    /// `extra_commands` is normalized once at this boundary (trimmed, capped at
    /// [`MAX_EXTRA_COMMAND_LEN`] bytes, restricted to bare ASCII command-name
    /// characters `[A-Za-z0-9_.\-+@:]` to prevent Markdown/prompt breakout,
    /// BiDi/invisible spoofing, or path/shell metacharacters, deduplicated, and
    /// sorted lexicographically). `rg`/`fd` detection uses the full normalized
    /// set before applying the [`MAX_DISPLAYED_EXTRA_COMMANDS`] display cap.
    ///
    /// `file_exists` decides whether one PATH candidate is runnable, which
    /// keeps the probe deterministic in tests and lets callers reuse the host
    /// file check they already rely on.
    pub(crate) fn detect<I, S>(
        path: &OsStr,
        extra_commands: I,
        mut file_exists: impl FnMut(&Path) -> bool,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let path_ripgrep = program_is_on_path(path, &[RIPGREP_PROGRAM], &mut file_exists);
        let path_fd = program_is_on_path(path, &FD_PROGRAMS, &mut file_exists);
        let normalized = normalize_extra_commands(extra_commands);
        let extra_ripgrep = normalized.contains(RIPGREP_PROGRAM);
        let extra_fd = FD_PROGRAMS.iter().any(|name| normalized.contains(*name));
        let total = normalized.len();
        let extra_commands: Vec<String> = normalized
            .into_iter()
            .take(MAX_DISPLAYED_EXTRA_COMMANDS)
            .collect();
        let omitted_extra_commands = total.saturating_sub(extra_commands.len());
        Self {
            path_ripgrep,
            path_fd,
            extra_ripgrep,
            extra_fd,
            extra_commands,
            omitted_extra_commands,
        }
    }

    /// Probes the PATH that sandboxed actions inherit from this process and
    /// merges optional runner-declared `extra_commands`.
    pub(crate) fn probe_action_path<I, S>(extra_commands: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::detect(&action_process_path(), extra_commands, is_executable_file)
    }

    /// Model-visible facts appended to the workspace capability summary.
    ///
    /// The line always starts with a definite availability summary for this
    /// host, including when no modern search tool is present, and appends host
    /// extra-command guidance when the runner declares any.
    pub(crate) fn summary_line(&self) -> String {
        self.summary_line_for_shell(
            merry_runtime::host_shell_name(),
            merry_runtime::host_shell_has_unix_utilities(),
            merry_runtime::host_shell_chain_separator(),
        )
    }

    pub(crate) fn summary_line_for_shell(
        &self,
        shell_name: &str,
        has_unix_utilities: bool,
        chain_separator: &str,
    ) -> String {
        let has_ripgrep = self.path_ripgrep || self.extra_ripgrep;
        let has_fd = self.path_fd || self.extra_fd;
        let any_from_extra =
            (!self.path_ripgrep && self.extra_ripgrep) || (!self.path_fd && self.extra_fd);

        let (prefix, verb) = if any_from_extra {
            ("Available search tools", "available")
        } else {
            ("Action PATH search tools", "installed")
        };
        let (fd_fallback, rg_fallback, both_fallback, shell_suffix) = if has_unix_utilities {
            (
                "bounded `find` commands for path lookup by name",
                "bounded `grep -r` commands for content search",
                "bounded `grep -r` and `find` commands and keep their output small",
                String::new(),
            )
        } else {
            (
                "`rg --files` or bounded `Get-ChildItem` for path lookup",
                "bounded `Select-String` commands for content search",
                "bounded `Select-String` and `Get-ChildItem` commands and keep their output small",
                format!(
                    " Host shell is `{shell_name}` (chain commands with `{chain_separator}`; Unix `grep`/`find`/`sed` are unavailable—use `read_file` for reading files and PowerShell cmdlets when needed)."
                ),
            )
        };

        let search_line = match (has_ripgrep, has_fd) {
            (true, true) => format!(
                "{prefix}: `{RIPGREP_PROGRAM}` and `fd` are {verb}; use them for content search and path lookup.{shell_suffix}"
            ),
            (true, false) => format!(
                "{prefix}: `{RIPGREP_PROGRAM}` is {verb}; use it for content and file search. Neither `fd` nor `fdfind` is {verb} here, so use {fd_fallback}.{shell_suffix}"
            ),
            (false, true) => format!(
                "{prefix}: `fd` is {verb}; use it for path lookup by name. `{RIPGREP_PROGRAM}` is not {verb} here, so use {rg_fallback}.{shell_suffix}"
            ),
            (false, false) => format!(
                "{prefix}: neither `{RIPGREP_PROGRAM}` nor `fd` is installed on the action PATH; use {both_fallback}.{shell_suffix}"
            ),
        };

        match self.format_extra_commands_line(has_unix_utilities) {
            Some(extra_line) => format!("{search_line}\n{extra_line}"),
            None => search_line,
        }
    }

    fn format_extra_commands_line(&self, has_unix_utilities: bool) -> Option<String> {
        if self.extra_commands.is_empty() {
            return None;
        }
        let mut listed = self
            .extra_commands
            .iter()
            .map(|cmd| format!("`{cmd}`"))
            .collect::<Vec<_>>()
            .join(", ");
        if self.omitted_extra_commands > 0 {
            listed.push_str(&format!(", and {} more", self.omitted_extra_commands));
        }
        let lookup_tool = if has_unix_utilities {
            "which"
        } else {
            "Get-Command"
        };
        Some(format!(
            "Host shell extra commands (not managed by `PATH`): {listed}. Invoke these directly by command name through `run_process` without checking `{lookup_tool}` or `PATH` first. This list is not exhaustive; other shell commands may also be available to explore and use."
        ))
    }
}

fn normalize_extra_commands<I, S>(extra_commands: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    extra_commands
        .into_iter()
        .filter_map(|raw| {
            let trimmed = raw.as_ref().trim();
            if trimmed.is_empty()
                || trimmed.len() > MAX_EXTRA_COMMAND_LEN
                || !trimmed.chars().all(|ch| {
                    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '+' | '@' | ':')
                })
            {
                return None;
            }
            Some(trimmed.to_owned())
        })
        .collect()
}

fn program_is_on_path(
    path: &OsStr,
    names: &[&str],
    file_exists: &mut impl FnMut(&Path) -> bool,
) -> bool {
    merry_core::host_paths::find_executable_in_path(path, names, file_exists).is_some()
}

/// Whether one PATH candidate is a file this process could execute.
fn is_executable_file(candidate: &Path) -> bool {
    let Ok(metadata) = candidate.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}
