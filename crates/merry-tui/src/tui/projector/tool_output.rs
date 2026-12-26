//! Decodes tool output into bounded presentation values; never owns runtime state.

use crate::{
    apply_patch_argument::section_header,
    tool_display::format_tool_call_detail,
    tui::{
        process_output::process_output_preview,
        projector::{StartedToolView, mcp_output::parse_mcp_tool_name},
        state::{CommandFailure, CommandView, TimelineItem, ToolOutputPreview},
        tool_error::compact_failed_tool_body,
    },
};
use merry::events::ToolOutput;
use merry::process::ProcessOutputEnvelope;
use merry::tools::{
    APPLY_PATCH_TOOL, READ_FILE_TOOL, WorkspaceReadImageSuccess, WorkspaceReadPdfPagesSuccess,
};
use serde::Deserialize;
use serde_json::Value;

/// Structured TUI-only display specification for a tool row, keeping
/// `merry-app::tool_display` untouched for headless `merry run` CLI output.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolDisplaySpec {
    verb: String,
    target: String,
    metadata: Option<String>,
}

impl ToolDisplaySpec {
    fn new(verb: &str, target: impl Into<String>, metadata: Option<String>) -> Self {
        Self {
            verb: verb.to_owned(),
            target: target.into(),
            metadata: metadata.filter(|meta| !meta.trim().is_empty()),
        }
    }

    fn format_detail(&self) -> String {
        match &self.metadata {
            Some(meta) if !self.target.is_empty() => format!("{}  {meta}", self.target),
            Some(meta) => meta.clone(),
            None => self.target.clone(),
        }
    }

    fn format_title(&self) -> String {
        let detail = self.format_detail();
        if detail.is_empty() {
            self.verb.clone()
        } else {
            format!("{} {detail}", self.verb)
        }
    }
}

pub(super) fn expanded_tool_title(tool: &StartedToolView) -> String {
    if tool.detail.is_empty() {
        tool.title.clone()
    } else {
        format!("{} {}", tool.title, tool.detail)
    }
}

pub(super) fn completed_tool_title(tool: &StartedToolView, status: &str) -> String {
    format!("{} -> {status}", expanded_tool_title(tool))
}

pub(super) fn failed_tool_body(
    diagnostic: Option<&merry::events::ErrorInfo>,
    text: &str,
) -> String {
    diagnostic
        .map(|diagnostic| compact_failed_tool_body(diagnostic.code(), diagnostic.message(), text))
        .unwrap_or_else(|| compact_tool_output(text))
}

pub(super) fn tool_output_text(output: Option<ToolOutput>) -> String {
    match output {
        Some(ToolOutput::Text { text }) => text,
        Some(ToolOutput::Json { json }) => json,
        None => String::new(),
    }
}

pub(super) fn started_tool_title_and_detail(
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> (String, String) {
    let spec = tool_display_spec(name, arguments);
    (spec.verb.clone(), spec.format_detail())
}

fn clean_arg_str(arguments: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .map(crate::text::without_control_chars)
        .filter(|value| !value.is_empty())
}

fn mcp_spec(
    server: &str,
    tool: &str,
    args: Option<&serde_json::Map<String, Value>>,
) -> ToolDisplaySpec {
    let inner = args
        .and_then(format_mcp_compact_args)
        .filter(|s| !s.is_empty());
    let target = match inner {
        Some(args) => format!("{server} · {tool}  {args}"),
        None => format!("{server} · {tool}"),
    };
    ToolDisplaySpec::new("MCP", target, None)
}

fn tool_display_spec(name: &str, arguments: &serde_json::Map<String, Value>) -> ToolDisplaySpec {
    if name == merry::mcp::MCP_CALL_TOOL
        && let (Some(server), Some(tool)) = (
            clean_arg_str(arguments, "server"),
            clean_arg_str(arguments, "tool"),
        )
    {
        return mcp_spec(
            &server,
            &tool,
            arguments.get("arguments").and_then(Value::as_object),
        );
    }
    if let Some((server, tool)) = parse_mcp_tool_name(name) {
        return mcp_spec(server, tool, Some(arguments));
    }

    match name {
        "run_process" => {
            let cmd = arguments
                .get("command")
                .and_then(Value::as_str)
                .map(|c| {
                    crate::text::without_control_chars(c)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|cmd| !cmd.is_empty())
                .unwrap_or_else(|| name.to_owned());
            let meta = clean_arg_str(arguments, "cwd")
                .filter(|cwd| cwd != ".")
                .map(|dir| format!("in {dir}"));
            ToolDisplaySpec::new("Run", cmd, meta)
        }
        READ_FILE_TOOL => {
            let target = clean_arg_str(arguments, "path").unwrap_or_else(|| name.to_owned());
            let meta = match (
                arguments.get("start_line").and_then(Value::as_u64),
                arguments.get("max_lines").and_then(Value::as_u64),
                clean_arg_str(arguments, "pages"),
            ) {
                (Some(s), Some(m), _) if s > 0 && m > 0 => {
                    Some(format!("L{s}–{}", s.saturating_add(m).saturating_sub(1)))
                }
                (Some(s), None, _) if s > 0 => Some(format!("L{s}+")),
                (_, _, Some(pages)) => Some(format!("p.{pages}")),
                _ => None,
            };
            ToolDisplaySpec::new("Read", target, meta)
        }
        APPLY_PATCH_TOOL => {
            let target = arguments
                .get("patch")
                .and_then(Value::as_str)
                .map(|patch| {
                    let paths: Vec<_> = patch
                        .lines()
                        .filter_map(|line| section_header(line).map(|(_, path)| path))
                        .filter(|path| !path.is_empty())
                        .collect();
                    match paths.as_slice() {
                        [] => name.to_owned(),
                        [single] => crate::text::without_control_chars(single),
                        [first, ..] => format!(
                            "{} +{} files",
                            crate::text::without_control_chars(first),
                            paths.len() - 1
                        ),
                    }
                })
                .unwrap_or_else(|| name.to_owned());
            ToolDisplaySpec::new("Patch", target, None)
        }
        merry::mcp::MCP_SEARCH_TOOL
        | "enter_plan_mode"
        | "write_plan"
        | "read_plan"
        | "exit_plan_mode"
        | "handoff_session"
        | "update_todos" => {
            let target = format_tool_call_detail(name, arguments)
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| name.to_owned());
            ToolDisplaySpec::new(tui_tool_title(name), target, None)
        }
        _ => {
            let target = match format_tool_call_detail(name, arguments) {
                Some(detail) if !detail.is_empty() => format!("{name} {detail}"),
                _ => name.to_owned(),
            };
            ToolDisplaySpec::new(tui_tool_title(name), target, None)
        }
    }
}

fn format_mcp_compact_args(arguments: &serde_json::Map<String, Value>) -> Option<String> {
    if arguments.is_empty() {
        return None;
    }
    if arguments.len() == 1
        && let Some(query) = clean_arg_str(arguments, "query")
    {
        return Some(format!("\"{query}\""));
    }
    format_tool_call_detail("mcp_args", arguments)
}

pub(super) fn tui_tool_title(name: &str) -> &'static str {
    if matches!(
        name,
        merry::mcp::MCP_CALL_TOOL | merry::mcp::MCP_SEARCH_TOOL
    ) || parse_mcp_tool_name(name).is_some()
    {
        return "MCP";
    }

    match name {
        "run_process" => "Run",
        READ_FILE_TOOL => "Read",
        "request_permissions" => "Permission",
        "spawn_subagents" => "Delegated",
        "wait_subagents" => "Waited",
        "cancel_subagents" => "Cancelled",
        "read_background_process" => "Process",
        "stop_background_process" => "Stopped",
        "enter_plan_mode" | "write_plan" | "read_plan" | "exit_plan_mode" => "Plan",
        "handoff_session" => "Handoff",
        "update_todos" => "Todos",
        APPLY_PATCH_TOOL => "Patch",
        _ => "Tool",
    }
}

pub(super) fn completed_plan_or_todo_view(
    tool: &StartedToolView,
    output: &str,
) -> Option<TimelineItem> {
    let value: Value = serde_json::from_str(output).ok()?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    match tool.name.as_str() {
        "enter_plan_mode" => {
            let existing = value
                .get("existing_plans")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let body = if existing > 0 {
                format!(
                    "Plan Mode active ({existing} existing plans in session; source edits blocked, plans allowed under .merry/plans/)"
                )
            } else {
                "Plan Mode active (source edits blocked; plans allowed under .merry/plans/)"
                    .to_owned()
            };
            Some(TimelineItem::Expanded {
                title: "Entered Plan Mode".to_owned(),
                body,
                expanded: false,
            })
        }
        "write_plan" => {
            let title = value
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Untitled Plan");
            let file_name = value
                .get("file_name")
                .and_then(Value::as_str)
                .unwrap_or("plan.md");
            let revision = value.get("revision").and_then(Value::as_u64).unwrap_or(1);
            let plan_id = value.get("plan_id").and_then(Value::as_str).unwrap_or("");
            let file_path = value
                .get("file_path")
                .and_then(Value::as_str)
                .unwrap_or(file_name);
            let body = if plan_id.is_empty() {
                file_path.to_owned()
            } else {
                format!("{plan_id} · {file_path}")
            };
            Some(TimelineItem::Expanded {
                title: format!("Plan saved \"{title}\" ({file_name}, v{revision})"),
                body,
                expanded: false,
            })
        }
        "read_plan" => {
            let plan_count = value
                .get("plans")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let selected = value.get("selected").filter(|selected| !selected.is_null());
            let (title, body) = if let Some(selected) = selected {
                let summary = selected.get("summary").unwrap_or(selected);
                let plan_title = summary
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("plan");
                let file_name = summary
                    .get("file_name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let revision = summary.get("revision").and_then(Value::as_u64).unwrap_or(1);
                let content = selected
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let heading = if file_name.is_empty() {
                    format!("Plan read \"{plan_title}\" (v{revision})")
                } else {
                    format!("Plan read \"{plan_title}\" ({file_name}, v{revision})")
                };
                (heading, compact_tool_output(content))
            } else {
                (
                    format!("Plan listed {plan_count} plans"),
                    "No active plan selected.".to_owned(),
                )
            };
            Some(TimelineItem::Expanded {
                title,
                body,
                expanded: false,
            })
        }
        "exit_plan_mode" => {
            let action = value
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("request_review");
            let title = value.get("title").and_then(Value::as_str);
            let file_name = value
                .get("file_name")
                .and_then(Value::as_str)
                .unwrap_or("plan.md");
            let revision = value.get("revision").and_then(Value::as_u64).unwrap_or(1);
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Ready for user review.");
            let heading = match (action, title) {
                ("approve", Some(title)) => {
                    format!("Plan approved \"{title}\" ({file_name}, v{revision})")
                }
                ("approve", None) => "Plan approved".to_owned(),
                ("approve_and_handoff", Some(title)) => {
                    format!("Plan handoff \"{title}\" ({file_name}, v{revision})")
                }
                ("approve_and_handoff", None) => "Plan handoff approved".to_owned(),
                ("abandon", Some(title)) => {
                    format!("Plan abandoned \"{title}\" ({file_name}, v{revision})")
                }
                ("abandon", None) => "Exited Plan Mode".to_owned(),
                (_, Some(title)) => {
                    format!("Plan review \"{title}\" ({file_name}, v{revision})")
                }
                (_, None) => format!("Plan review \"Untitled Plan\" ({file_name}, v{revision})"),
            };
            Some(TimelineItem::Expanded {
                title: heading,
                body: message.to_owned(),
                expanded: false,
            })
        }
        "handoff_session" => {
            let title = value
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Session handoff");
            let mode = value
                .get("launch_mode")
                .and_then(Value::as_str)
                .unwrap_or("orchestrate");
            let file_path = value
                .get("file_path")
                .and_then(Value::as_str)
                .unwrap_or(".merry/handoffs/");
            Some(TimelineItem::Expanded {
                title: format!("Session handoff \"{title}\" ({mode})"),
                body: file_path.to_owned(),
                expanded: false,
            })
        }
        "update_todos" => {
            let count = value.get("count").and_then(Value::as_u64).unwrap_or(0);
            let noun = if count == 1 { "item" } else { "items" };
            let summary = value
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            Some(TimelineItem::Expanded {
                title: format!("Todos updated ({count} {noun})"),
                body: compact_tool_output(summary),
                expanded: false,
            })
        }
        _ => None,
    }
}

pub(super) fn permission_output_bodies(output: &str) -> Option<String> {
    let output = serde_json::from_str::<ProcessOutputEnvelope<'_>>(output).ok()?;
    if output.ok() != Some(true) {
        return None;
    }
    let rationale = output
        .permission_rationale()
        .unwrap_or("permission request was admitted");
    let profile = output.permission_profile_id().unwrap_or("unknown");
    let body = format!("allowed: {rationale}\nprofile: {profile}");
    Some(body)
}

pub(super) fn completed_read_item(tool: &StartedToolView, output: &str) -> TimelineItem {
    let (fallback, fallback_meta) = tool
        .detail
        .split_once("  ")
        .map_or((tool.detail.as_str(), None), |(head, meta)| {
            (head, Some(meta.to_owned()))
        });
    let pick_target = |output_path: &str| {
        let raw = if !fallback.is_empty() && fallback != READ_FILE_TOOL {
            fallback
        } else if !output_path.is_empty() {
            output_path
        } else {
            READ_FILE_TOOL
        };
        crate::tui::text_wrap::truncate_path_left(&crate::text::without_control_chars(raw), 180)
    };

    let (spec, preview) = if let Ok(image) =
        serde_json::from_str::<WorkspaceReadImageSuccess>(output)
        && image.ok
        && image.tool == READ_FILE_TOOL
        && image.kind == "image"
    {
        let summary = if image.resized {
            format!(
                "{} ({}x{} -> {}x{}, {}, {} bytes PNG attached)",
                image.path,
                image.source_width,
                image.source_height,
                image.width,
                image.height,
                image.source_format,
                image.png_bytes
            )
        } else {
            format!(
                "{} ({}x{}, {}, {} bytes PNG attached)",
                image.path, image.width, image.height, image.source_format, image.png_bytes
            )
        };
        (
            ToolDisplaySpec::new(
                "Read",
                pick_target(&image.path),
                Some(format!(
                    "{}×{} {}",
                    image.width, image.height, image.source_format
                )),
            ),
            ToolOutputPreview::new(std::iter::once(summary.as_str()), false),
        )
    } else if let Ok(pdf) = serde_json::from_str::<WorkspaceReadPdfPagesSuccess>(output)
        && pdf.ok
        && pdf.tool == READ_FILE_TOOL
        && pdf.kind == "pdf_pages"
    {
        let summary = format!(
            "{} (PDF: rendered {}/{} pages, {} bytes PNG attached)",
            pdf.path,
            pdf.rendered_pages.len(),
            pdf.total_pages,
            pdf.total_png_bytes
        );
        (
            ToolDisplaySpec::new(
                "Read",
                pick_target(&pdf.path),
                Some(format!(
                    "PDF {}/{} pages",
                    pdf.rendered_pages.len(),
                    pdf.total_pages
                )),
            ),
            ToolOutputPreview::new(std::iter::once(summary.as_str()), false),
        )
    } else if let Ok(text) = serde_json::from_str::<WorkspaceReadFileTextOutput>(output)
        && text.ok
        && text.tool.as_deref() == Some(READ_FILE_TOOL)
    {
        let n = text.lines.unwrap_or_else(|| text.content.lines().count());
        let label = if n == 1 {
            "1 line".to_owned()
        } else {
            format!("{n} lines")
        };
        let meta = match (text.start_line, text.end_line) {
            (Some(s), Some(e)) if s > 0 && e >= s => format!("L{s}–{e} · {label}"),
            _ if n == 0 => "empty".to_owned(),
            _ => label,
        };
        let preview = if text.content.is_empty() {
            ToolOutputPreview::new(
                std::iter::once(format!("{} is empty", text.path).as_str()),
                text.truncated,
            )
        } else {
            ToolOutputPreview::new(text.content.lines(), text.truncated)
        };
        (
            ToolDisplaySpec::new("Read", pick_target(&text.path), Some(meta)),
            preview,
        )
    } else {
        (
            ToolDisplaySpec::new("Read", pick_target(""), fallback_meta),
            ToolOutputPreview::new(output.lines(), false),
        )
    };

    TimelineItem::Read {
        title: spec.format_title(),
        preview,
        expanded: false,
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct WorkspaceReadFileTextOutput {
    pub(super) ok: bool,
    pub(super) tool: Option<String>,
    pub(super) path: String,
    pub(super) content: String,
    #[serde(default)]
    pub(super) start_line: Option<usize>,
    #[serde(default)]
    pub(super) end_line: Option<usize>,
    #[serde(default)]
    pub(super) lines: Option<usize>,
    #[serde(default)]
    pub(super) truncated: bool,
}

pub(super) fn completed_process_view(
    tool: &StartedToolView,
    output: &str,
    exit_code: Option<i64>,
    result: &merry::events::ToolCallResult,
) -> TimelineItem {
    let failure = if result
        .diagnostic()
        .is_some_and(|diagnostic| diagnostic.code() == merry::events::TOOL_CANCELLED_BY_USER_CODE)
    {
        Some(CommandFailure::Cancelled)
    } else if result.status() == merry::events::ToolCallResultStatus::Failed
        && !exit_code.is_some_and(|code| code != 0)
    {
        Some(CommandFailure::Failed)
    } else {
        None
    };
    let mut preview = process_output_preview(output)
        .unwrap_or_else(|| ToolOutputPreview::new(compact_tool_output(output).lines(), false));
    if failure == Some(CommandFailure::Failed) {
        preview = ToolOutputPreview::new(
            failed_tool_body(result.diagnostic(), output).lines(),
            preview.truncated,
        );
    }
    TimelineItem::Command {
        view: CommandView::Finished {
            detail: tool.detail.clone(),
            exit_code,
            failure,
            preview,
            command: tool.command.clone(),
            cwd: tool.cwd.clone(),
            source: crate::tui::user_shell::CommandOutputSource::RuntimeToolCall(
                result.call_id().clone(),
            ),
            elapsed: tool.started_at.map(|started_at| started_at.elapsed()),
            expanded: false,
            user_shell_state: None,
        },
    }
}

pub(super) fn compact_tool_output(output: &str) -> String {
    let output = output.trim();
    if output.is_empty() {
        return String::new();
    }
    let mut compact = crate::text::without_control_chars_keeping_newlines(output)
        .chars()
        .take(600)
        .collect::<String>();
    if output.chars().count() > 600 {
        compact.push_str("...");
    }
    compact
}
