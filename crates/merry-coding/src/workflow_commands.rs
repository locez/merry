//! Built-in coding workflow slash commands owned by `merry-coding`.
//!
//! These workflows compile into ordinary user-turn prompts so interactive
//! surfaces can trigger structured review flows without mutating the stable
//! system prefix or provider tool catalog (preserving KV cache reuse).

/// Built-in coding workflow command exposed to interactive surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodingWorkflowCommand {
    /// Multi-angle skeptical code review with 3-state verification.
    CodeReview,
    /// High-confidence security audit with explicit false-positive filtering.
    SecurityReview,
    /// Compiles a brief intent into a grounded executable prompt without editing files.
    Expand,
    /// Lifts single-agent restraint and coordinates fractal subagent execution.
    Orchestrate,
}

impl CodingWorkflowCommand {
    /// Canonical slash command name (without leading `/`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::CodeReview => "code-review",
            Self::SecurityReview => "security-review",
            Self::Expand => "expand",
            Self::Orchestrate => "orchestrate",
        }
    }

    /// Secondary slash aliases (without leading `/`).
    #[must_use]
    pub const fn aliases(self) -> &'static [&'static str] {
        match self {
            Self::CodeReview => &["review"],
            Self::SecurityReview => &["sec-review"],
            Self::Expand => &["prompt-expand"],
            Self::Orchestrate => &["swarm"],
        }
    }

    /// Short description for help and completion menus.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::CodeReview => "Review recent changes or a specified target",
            Self::SecurityReview => "Audit recent changes or a target for security risks",
            Self::Expand => "Compile a rough idea into a grounded executable prompt",
            Self::Orchestrate => "Coordinate fractal subagent execution and independent review",
        }
    }

    /// Human-readable optional argument hint.
    #[must_use]
    pub const fn argument_hint(self) -> &'static str {
        match self {
            Self::CodeReview | Self::SecurityReview => "[scope or focus]",
            Self::Expand => "[idea or task]",
            Self::Orchestrate => "[task or goal]",
        }
    }

    /// Renders the user-turn prompt for this workflow command.
    ///
    /// Keeps the stable system prefix and tool definitions unchanged while
    /// structuring multi-angle analysis, skeptical verification, prompt
    /// compilation, or fractal subagent orchestration.
    #[must_use]
    pub fn build_prompt(self, scope_or_focus: Option<&str>) -> String {
        let scope = scope_or_focus
            .map(str::trim)
            .filter(|value| !value.is_empty());
        match self {
            Self::CodeReview => build_code_review_prompt(scope),
            Self::SecurityReview => build_security_review_prompt(scope),
            Self::Expand => build_expand_prompt(scope),
            Self::Orchestrate => build_orchestrate_prompt(scope),
        }
    }
}

/// Shared fractal orchestration launch prompt for `/orchestrate`, `/swarm`, and `/handoff`.
#[must_use]
pub fn orchestrate_launch_instructions() -> &'static str {
    "Orchestrate this task with subagents when `spawn_subagents` is available, lifting default single-agent restraint (for tiny single-file edits, purely sequential steps, or when `spawn_subagents` is unavailable, execute directly):\n\
- **Ground & split proportionally**: run bounded read-only recon first if verified `path:line` and `AGENTS.md` anchors are missing, then fan out across independent domains; for large multi-domain work, authorize domain children to recursively split subtasks in place.\n\
- **Isolate parallel edits**: run a single writer or serial edits directly in the main workspace; for parallel edits in a Git repository, create temporary `.merry/worktrees/<name>` checkouts via `run_process` and pass each child its `working_dir` (outside Git, keep writes serial with parallel read-only children).\n\
- **Converge on real evidence**: brief each child with concrete goals, anchors, and narrow checks; verify returned `changed_paths`, diffs, and executed command output, run independent blind `review` where risk or scope warrants it, integrate worktrees with `git merge` or `git cherry-pick` + `git worktree remove`, and run final verification before reporting."
}

fn build_code_review_prompt(scope: Option<&str>) -> String {
    let phase_zero = match scope {
        Some(target) => format!(
            "## Phase 0 — Gather the scope\n\
Target scope / focus requested by user:\n\
{target}\n\n\
Inspect the requested scope directly (files, commits, diff range, or subsystem) along with its enclosing functions, callers, and invariants."
        ),
        None => "## Phase 0 — Gather the diff\n\
Inspect uncommitted workspace changes first (`git status --short`, `git diff`, `git diff --cached`, and any untracked files). \
If the working tree is clean, inspect the current branch diff against the default branch (`git diff origin/HEAD...HEAD`, falling back to `git diff main...HEAD` or `git diff HEAD~1..HEAD`).".to_owned(),
    };

    format!(
        "Perform a precision-focused, skeptical code review. Every finding you surface must be actionable and worth fixing.\n\n\
{phase_zero}\n\n\
## Delegation rule (context-aware)\n\
- If you authored or edited code in this session, OR the diff spans multiple files / non-trivial logic, AND `spawn_subagents` is available, delegate independent discovery and/or Phase 2 verification to independent `review` subagent(s) (`role: \"review\"`) so they inspect the diff from an unanchored fresh context. Brief them strictly with the scope, diff/files, and known user constraints—never pass optimistic conclusions or self-justifications. Verify key `path:line` citations yourself before presenting the final report.\n\
- If this is already a fresh session reviewing a narrow/single-file target, or subagents are disabled/unavailable, run all phases directly.\n\n\
## Phase 1 — Multi-angle candidate discovery\n\
Inspect the diff from all five angles:\n\
1. **Line-by-line & enclosing-function scan**: Read every hunk line by line and read the enclosing function (unchanged lines re-exposed by the diff are in scope). Ask what input, state, timing, or platform makes each line wrong: inverted conditions, off-by-one, empty/zero/null handling, missing `await`, swallowed errors, copy-paste variable mistakes, unescaped metacharacters.\n\
2. **Removed-behavior audit**: For every line deleted or replaced, name the invariant or guard it enforced and confirm where the new code re-establishes it (dropped guards, lost error paths, narrowed validation, removed test coverage).\n\
3. **Cross-file caller & callee tracing**: Search callers (`rg`) for changed functions/types/contracts and check call sites for broken preconditions, changed return shapes, new errors, or ordering/timing regressions.\n\
   - **Wrapper / proxy delegation**: When code wraps or proxies an inner trait/handler/client, verify forwarded calls hit the delegate directly rather than re-entering the outer registry/session or bypassing/duplicating hooks, locks, or error mapping.\n\
4. **Project rules & conventions (`AGENTS.md`)**: Check applicable `AGENTS.md` files (repo root and ancestor directories of changed files) for clear violations of stated project rules, quoting the exact rule and offending line.\n\
5. **Efficiency & hot-path regressions**: Flag concrete wasted work introduced by the diff (redundant I/O or computation in loops/hot paths, blocking work in async paths, avoidable serialization, long-lived closures retaining large scopes) and name the cheaper alternative.\n\n\
## Phase 2 — Skeptical 3-state verification\n\
Deduplicate overlapping candidates, then verify each remaining candidate against exact source lines (and targeted checks/tests when helpful). Classify each candidate as exactly one of:\n\
- **CONFIRMED**: Can name exact inputs/state that trigger the bug and the wrong output or crash; quote the exact line.\n\
- **PLAUSIBLE**: Real mechanism, trigger depends on timing, environment, or configuration; state exactly what would confirm it.\n\
- **REFUTED**: Factually wrong or already guarded elsewhere — drop it and do not report it.\n\
Keep only **CONFIRMED** and **PLAUSIBLE** findings. For high-risk or wide diffs only (optional — skip on routine/small diffs), run one brief gap-sweep asking what uninspected boundary, failure path, or interaction could still have slipped past Phase 1.\n\n\
## Review constraints\n\
- Read-only review: do not modify production files or apply fixes inline unless the user asks afterward.\n\
- Group repeated occurrences of the exact same mistake into one finding and list all affected `path:line` locations.\n\n\
## Output format\n\
1. **Verdict**: `PASS`, `FAIL`, or `BLOCKED` (naming the exact reviewed scope).\n\
2. **Findings** ordered by severity (`Important` -> `Pre-existing` -> `Nit`), or explicitly state no material issues found:\n\
   - `Important`: bug added or re-exposed by this change that should be fixed before merging (a rare trigger does not lower severity).\n\
   - `Pre-existing`: real bug in unchanged code that this change did not introduce.\n\
   - `Nit`: minor non-blocking issue worth fixing (e.g. a broken `AGENTS.md` rule or misleading diagnostic).\n\
   - For each finding include: `[CONFIRMED|PLAUSIBLE]`, exact `path:line`, and 2-3 concise sentences (user-visible problem -> exact location and trigger -> `Fix:` concrete change).\n\
3. **Verification**: exact commands/checks executed and their outcomes (or what was skipped and why)."
    )
}

fn build_security_review_prompt(scope: Option<&str>) -> String {
    let phase_zero = match scope {
        Some(target) => format!(
            "## Target scope\n\
Target scope / focus requested by user:\n\
{target}\n\n\
Audit the requested scope and trace every trust boundary, untrusted input source, and privileged sink it touches."
        ),
        None => "## Target scope\n\
Audit newly introduced security implications in the pending changes: inspect uncommitted changes first (`git status --short`, `git diff`, `git diff --cached`, and untracked files); if the working tree is clean, inspect the branch diff (`git diff origin/HEAD...HEAD`, falling back to `git diff main...HEAD` or `git diff HEAD~1..HEAD`). Focus on security risks introduced or worsened by these changes rather than unrelated legacy code.".to_owned(),
    };

    format!(
        "Perform a high-confidence security review focused strictly on concrete, exploitable vulnerabilities. Better to report zero findings than flood the review with theoretical noise.\n\n\
{phase_zero}\n\n\
## Delegation rule (context-aware)\n\
- Prefer delegating to independent `review` subagent(s) (`role: \"review\"`) whenever `spawn_subagents` is available and either you authored edits in this session OR the audit spans multiple files / trust boundaries: first identify candidate vulnerabilities from an unanchored context, then run a skeptical false-positive verification pass applying the Hard Exclusions and Confidence >= 8 gate below. Verify key `path:line` citations before presenting the final report.\n\
- If this is already a fresh session auditing a narrow single-file target, or subagents are disabled/unavailable, execute Phases 1-3 directly while strictly enforcing the same false-positive filter.\n\n\
## Phase 1 — Repository security context\n\
Before judging the diff, inspect existing security boundaries, validation/sanitization helpers, permission/sandbox policy, and authentication/authorization patterns in the repository.\n\n\
## Phase 2 — Comparative & dataflow vulnerability analysis\n\
Compare the changed code against existing secure patterns and trace untrusted inputs (`Source -> Sink`) across trust boundaries:\n\
- **Input validation & injection**: command/shell injection, SQL/NoSQL injection, template/XXE injection, XSS (reflected/stored/DOM, excluding auto-escaped framework views unless unsafe escape hatches are used), unsafe deserialization / code execution.\n\
- **AuthN / AuthZ & boundary bypasses**: authentication or authorization bypasses, privilege escalation, session/token validation flaws, sandbox/permission bypasses, untrusted project config weakening global trust policy.\n\
- **Filesystem & network safety**: path traversal, symlink/TOCTOU escapes, SSRF where an attacker controls the host or protocol, unsafe temp files.\n\
- **Crypto, secrets & data exposure**: hardcoded credentials/API keys, weak crypto or broken certificate validation, plaintext logging or API leakage of high-value secrets or PII.\n\
- **Memory safety**: only when actual `unsafe` blocks or FFI boundaries violate soundness invariants.\n\n\
## Phase 3 — False-positive filtering & confidence gate\n\
Read the code directly to verify exploitability; do not edit production files. Automatically exclude findings matching any of these **Hard Exclusions**:\n\
1. Denial of Service (DoS), rate-limiting, CPU/memory exhaustion, or resource/FD leaks.\n\
2. Missing defense-in-depth hardening or theoretical best practices without a concrete exploit path.\n\
3. Theoretical race conditions or timing attacks without a concrete, practical trigger.\n\
4. Outdated third-party dependency advisories (handled separately), test-only files, or Markdown documentation.\n\
5. Memory-safety claims in safe Rust or other memory-safe languages without `unsafe`/FFI.\n\
6. Log spoofing or logging non-secret, non-PII data (such as ordinary URLs); missing audit logs.\n\
7. SSRF where the attacker controls only the URL path (not host or protocol); regex injection / ReDoS.\n\
8. Missing permission checks in untrusted client-side code when enforced server-side.\n\
9. Attacks assuming the attacker already controls trusted local CLI flags or host environment variables (unless the project's threat model explicitly treats them as untrusted).\n\n\
Score every surviving finding from 1 to 10 for exploitability confidence:\n\
- **8-10**: Clear, concrete exploit path verified in code -> **REPORT**.\n\
- **Below 8**: Speculative or unverified -> **DROP**.\n\n\
## Output format\n\
1. **Verdict**: `PASS`, `FAIL`, or `BLOCKED` (naming the exact audited scope).\n\
2. **Findings** (High and concrete Medium findings with confidence >= 8/10 only, ordered by severity; if none survive, explicitly state no high-confidence exploitable vulnerabilities were found):\n\
   - Heading: `### Vuln N: <Category>: path:line`\n\
   - `Severity`: `High` (directly exploitable RCE, auth bypass, sandbox escape, or data breach; local-network exploits still count) or `Medium` (concrete impact under specific conditions)\n\
   - `Confidence`: `<8-10>/10`\n\
   - `Description`: exact flaw and broken trust boundary\n\
   - `Exploit Scenario`: concrete attacker model, input/trigger path, and resulting impact\n\
   - `Recommendation`: minimal, concrete fix aligned with repository patterns\n\
3. **Residual risks**: any trust boundaries in scope that could not be verified from the available code."
    )
}

fn build_expand_prompt(idea: Option<&str>) -> String {
    let target_section = match idea {
        Some(raw) => format!(
            "## User intent to compile\n\
{raw}"
        ),
        None => "## User intent to compile\n\
Compile the most recent unresolved rough idea or task from this conversation. If none exists yet, ask the user for the idea or task in one concise question."
            .to_owned(),
    };

    format!(
        "Compile the user's rough intent into a high-signal, context-grounded executable prompt.\n\n\
{target_section}\n\n\
## Constraints (prompt-level read-only)\n\
- Read-only prompt compilation: do NOT edit files, mutate workspace state, apply patches, or commit changes.\n\
- Run 0-3 bounded read-only reconnaissance rounds (skip recon if the task has no local workspace context) to verify applicable `AGENTS.md` / project rules, exact `path:line` anchors, existing helpers/patterns to reuse or tighten, and real verification commands.\n\
- Auto-classify execution complexity into exactly one tier:\n\
  - **L1 Direct**: narrow single-focus task ready for direct execution.\n\
  - **L2 Plan-First**: multi-file or behavior-shaping design that benefits from explicit plan approval before coding.\n\
  - **L3 Controller**: substantial multi-domain or high-risk effort suited for fractal orchestration (`/orchestrate` or `/swarm`).\n\
- Ask 1-2 crisp, targeted choice questions ONLY when a genuine unresolved architectural or product fork would materially change the prompt; otherwise resolve concrete details from the codebase directly.\n\n\
## Output format\n\
1. **Summary** (2-4 concise lines): complexity tier (`L1 Direct` / `L2 Plan-First` / `L3 Controller`), key grounded anchors, and any genuine open fork (if applicable).\n\
2. **Executable Prompt**: a ready-to-send, dense, self-contained prompt containing the objective, verified `path:line` anchors, scope & non-goals, subtraction/reuse guidance, and exact verification commands."
    )
}

fn build_orchestrate_prompt(goal: Option<&str>) -> String {
    let goal_section = match goal {
        Some(task) => format!(
            "## Goal\n\
{task}"
        ),
        None => "## Goal\n\
Execute and verify the current agreed task or plan from this conversation."
            .to_owned(),
    };

    format!("{}\n\n{goal_section}", orchestrate_launch_instructions())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_command_metadata_and_prompts_are_well_formed() {
        assert_eq!(CodingWorkflowCommand::CodeReview.name(), "code-review");
        assert_eq!(CodingWorkflowCommand::CodeReview.aliases(), &["review"]);
        assert_eq!(
            CodingWorkflowCommand::SecurityReview.name(),
            "security-review"
        );
        assert_eq!(
            CodingWorkflowCommand::SecurityReview.aliases(),
            &["sec-review"]
        );

        let default_code = CodingWorkflowCommand::CodeReview.build_prompt(None);
        assert!(default_code.contains("git diff"));
        assert!(default_code.contains("role: \"review\""));
        assert!(default_code.contains("Removed-behavior audit"));
        assert!(default_code.contains("Cross-file caller & callee tracing"));
        assert!(default_code.contains("Wrapper / proxy delegation"));
        assert!(default_code.contains("re-entering the outer registry/session"));
        assert!(default_code.contains("For high-risk or wide diffs only (optional"));
        assert!(default_code.contains("AGENTS.md"));
        assert!(default_code.contains("CONFIRMED"));
        assert!(default_code.contains("PLAUSIBLE"));
        assert!(default_code.contains("REFUTED"));
        assert!(default_code.contains("Read-only review"));

        let scoped_code = CodingWorkflowCommand::CodeReview.build_prompt(Some("  main..HEAD  "));
        assert!(scoped_code.contains("main..HEAD"));
        assert!(!scoped_code.contains("If the working tree is clean"));

        let blank_security = CodingWorkflowCommand::SecurityReview.build_prompt(Some("   "));
        assert!(blank_security.contains("git diff"));
        assert!(blank_security.contains("Hard Exclusions"));
        assert!(blank_security.contains("Confidence >= 8"));
        assert!(blank_security.contains("Exploit Scenario"));
        assert!(blank_security.contains("path traversal"));

        let scoped_security = CodingWorkflowCommand::SecurityReview
            .build_prompt(Some("crates/merry-tools/src/ssrf.rs"));
        assert!(scoped_security.contains("crates/merry-tools/src/ssrf.rs"));
        assert!(scoped_security.contains("role: \"review\""));

        assert_eq!(CodingWorkflowCommand::Expand.name(), "expand");
        assert_eq!(CodingWorkflowCommand::Expand.aliases(), &["prompt-expand"]);
        assert_eq!(
            CodingWorkflowCommand::Expand.argument_hint(),
            "[idea or task]"
        );
        let expand_prompt = CodingWorkflowCommand::Expand.build_prompt(Some("fix plan modal"));
        assert!(expand_prompt.contains("fix plan modal"));

        assert_eq!(CodingWorkflowCommand::Orchestrate.name(), "orchestrate");
        assert_eq!(CodingWorkflowCommand::Orchestrate.aliases(), &["swarm"]);
        assert_eq!(
            CodingWorkflowCommand::Orchestrate.argument_hint(),
            "[task or goal]"
        );
        let launch = orchestrate_launch_instructions();
        assert!(launch.contains("lifting default single-agent restraint"));
        assert!(launch.contains("recursively split subtasks in place"));
        assert!(launch.contains(".merry/worktrees/<name>"));
        assert!(launch.contains("independent blind `review`"));
        assert!(!launch.contains("context_files"));
        assert!(!launch.contains("write_scope"));
        assert!(!launch.contains("<= 3"));
        assert!(!launch.contains("2-round"));
        assert!(!launch.contains("coder_i"));
        let orch_prompt = CodingWorkflowCommand::Orchestrate.build_prompt(Some("ship slice 1"));
        assert!(orch_prompt.contains(launch));
        assert!(orch_prompt.contains("ship slice 1"));
    }
}
