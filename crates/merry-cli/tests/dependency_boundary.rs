use serde_json::Value;
use std::{collections::BTreeSet, path::PathBuf, process::Command};

fn load_workspace_metadata() -> Value {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|path| path.parent())
        .expect("crates/merry-cli should sit under the workspace root");

    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(workspace_root)
        .output()
        .expect("cargo metadata should run");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    serde_json::from_slice(&output.stdout).expect("cargo metadata should be valid JSON")
}

#[test]
fn workspace_dependency_boundaries_and_lower_triangular_layer_order() {
    let metadata = load_workspace_metadata();
    let packages = metadata["packages"]
        .as_array()
        .expect("metadata should include workspace packages");
    let workspace_crates: BTreeSet<&str> = packages
        .iter()
        .filter_map(|pkg| pkg["name"].as_str())
        .collect();

    // 1. `merry-cli` must consume lower layers strictly through the `merry`
    // facade, `merry-app`, and `merry-tui`, including dev-dependencies.
    let cli_pkg = packages
        .iter()
        .find(|pkg| pkg["name"].as_str() == Some("merry-cli"))
        .expect("merry-cli package should exist in workspace metadata");
    let cli_direct_workspace_deps: BTreeSet<&str> = cli_pkg["dependencies"]
        .as_array()
        .expect("merry-cli should list dependencies")
        .iter()
        .filter_map(|dep| dep["name"].as_str())
        .filter(|name| workspace_crates.contains(name))
        .collect();
    let cli_allowed = BTreeSet::from(["merry", "merry-app", "merry-tui"]);
    let cli_forbidden: Vec<&str> = cli_direct_workspace_deps
        .difference(&cli_allowed)
        .copied()
        .collect();
    assert!(
        cli_forbidden.is_empty(),
        "merry-cli must consume lower layers through `merry`, `merry-app`, and `merry-tui` rather than depending directly on lower workspace crates: {cli_forbidden:?} (all direct workspace deps: {cli_direct_workspace_deps:?})"
    );
    assert!(
        cli_direct_workspace_deps.contains("merry"),
        "merry-cli must depend on the `merry` facade"
    );
    assert!(
        cli_direct_workspace_deps.contains("merry-app"),
        "merry-cli must consume shared application config and host wiring through `merry-app`"
    );
    assert!(
        cli_direct_workspace_deps.contains("merry-tui"),
        "merry-cli must consume the interactive TUI through `merry-tui`"
    );

    // 1a. `merry-app` must sit strictly above `merry` and stay free of CLI
    // parsing (`clap`) and UI/terminal rendering crates.
    let app_pkg = packages
        .iter()
        .find(|pkg| pkg["name"].as_str() == Some("merry-app"))
        .expect("merry-app package should exist in workspace metadata");
    let app_all_deps: BTreeSet<&str> = app_pkg["dependencies"]
        .as_array()
        .expect("merry-app should list dependencies")
        .iter()
        .filter_map(|dep| dep["name"].as_str())
        .collect();
    for forbidden in [
        "clap",
        "clap_complete",
        "ratatui",
        "crossterm",
        "arboard",
        "image",
        "pulldown-cmark",
        "syntect",
        "two-face",
        "merry-tui",
        "merry-web",
    ] {
        assert!(
            !app_all_deps.contains(forbidden),
            "merry-app must stay free of CLI/UI dependency `{forbidden}`: {app_all_deps:?}"
        );
    }

    // 1b. `merry-tui` must consume lower layers strictly through `merry` and
    // `merry-app` (plus optional `merry-web`) and stay free of `clap` and
    // Windows ACL FFI (`windows-sys`).
    let tui_pkg = packages
        .iter()
        .find(|pkg| pkg["name"].as_str() == Some("merry-tui"))
        .expect("merry-tui package should exist in workspace metadata");
    let tui_all_deps: BTreeSet<&str> = tui_pkg["dependencies"]
        .as_array()
        .expect("merry-tui should list dependencies")
        .iter()
        .filter_map(|dep| dep["name"].as_str())
        .collect();
    assert!(
        !tui_all_deps.contains("clap") && !tui_all_deps.contains("clap_complete"),
        "merry-tui must remain independent of CLI argument parsing (`clap`): {tui_all_deps:?}"
    );
    assert!(
        !tui_all_deps.contains("windows-sys"),
        "merry-tui must remain free of Windows ACL FFI (`windows-sys` belongs in `merry-app`): {tui_all_deps:?}"
    );
    let tui_direct_workspace_deps: BTreeSet<&str> = tui_all_deps
        .iter()
        .copied()
        .filter(|name| workspace_crates.contains(name))
        .collect();
    let tui_allowed = BTreeSet::from(["merry", "merry-app", "merry-web"]);
    let tui_forbidden: Vec<&str> = tui_direct_workspace_deps
        .difference(&tui_allowed)
        .copied()
        .collect();
    assert!(
        tui_forbidden.is_empty(),
        "merry-tui must consume lower layers through `merry` and `merry-app` rather than depending directly on lower workspace crates: {tui_forbidden:?} (all direct workspace deps: {tui_direct_workspace_deps:?})"
    );
    assert!(
        tui_direct_workspace_deps.contains("merry"),
        "merry-tui must depend on the `merry` facade"
    );

    // 2. Canonical topological order of Merry's workspace crates. Every
    // production dependency edge `crate -> dep` must point strictly earlier in
    // this list (lower-triangular adjacency matrix).
    let topological_order = [
        "merry-core",
        "merry-tools-macros",
        "merry-llm",
        "merry-provider-openai",
        "merry-provider-anthropic",
        "merry-provider-gemini",
        "merry-runtime",
        "merry-process",
        "merry-tools",
        "merry-mcp",
        "merry-coding",
        "merry",
        "merry-app",
        "merry-web",
        "merry-tui",
        "merry-py",
        "merry-uniffi",
        "merry-cli",
    ];
    let rank_of = |name: &str| {
        topological_order
            .iter()
            .position(|candidate| *candidate == name)
            .unwrap_or_else(|| panic!("workspace crate `{name}` is missing from topological_order"))
    };

    let allowed_prod_deps: [(&str, &[&str]); 16] = [
        ("merry-core", &[]),
        ("merry-tools-macros", &[]),
        ("merry-llm", &["merry-core"]),
        ("merry-provider-openai", &["merry-core", "merry-llm"]),
        ("merry-provider-anthropic", &["merry-core", "merry-llm"]),
        ("merry-provider-gemini", &["merry-core", "merry-llm"]),
        (
            "merry-runtime",
            &["merry-core", "merry-llm", "merry-tools-macros"],
        ),
        ("merry-process", &["merry-core", "merry-runtime"]),
        (
            "merry-tools",
            &["merry-core", "merry-runtime", "merry-tools-macros"],
        ),
        ("merry-mcp", &["merry-core", "merry-runtime"]),
        ("merry-web", &["merry-core"]),
        ("merry-app", &["merry"]),
        ("merry-tui", &["merry", "merry-app", "merry-web"]),
        // `merry-llm` is strictly optional under `test-utils`; production
        // builds of `merry-py` consume lower layers solely through `merry`.
        ("merry-py", &["merry", "merry-llm"]),
        ("merry-uniffi", &["merry", "merry-tui"]),
        ("merry-cli", &["merry", "merry-app", "merry-tui"]),
    ];

    for pkg in packages {
        let name = pkg["name"].as_str().expect("package name");
        let pkg_rank = rank_of(name);
        let prod_deps: BTreeSet<&str> = pkg["dependencies"]
            .as_array()
            .expect("dependencies array")
            .iter()
            // Production (normal) dependencies have `kind: null` in cargo metadata.
            .filter(|dep| dep["kind"].is_null())
            .filter_map(|dep| dep["name"].as_str())
            .filter(|dep| workspace_crates.contains(dep))
            .collect();

        for dep in &prod_deps {
            let dep_rank = rank_of(dep);
            assert!(
                dep_rank < pkg_rank,
                "production dependency `{name}` -> `{dep}` violates lower-triangular layer order ({pkg_rank} -> {dep_rank})"
            );
        }

        if let Some((_, allowed)) = allowed_prod_deps
            .iter()
            .find(|(crate_name, _)| *crate_name == name)
        {
            let allowed_set: BTreeSet<&str> = allowed.iter().copied().collect();
            let unexpected: Vec<&str> = prod_deps.difference(&allowed_set).copied().collect();
            assert!(
                unexpected.is_empty(),
                "crate `{name}` gained disallowed production workspace dependencies: {unexpected:?} (allowed: {allowed_set:?})"
            );
        }
    }
}
