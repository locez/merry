use crate::process::{
    ProcessActionIntent, ProcessEnvPolicy, ProcessIntentClass, classify_process_intent,
    requires_process_action_review,
};

fn intent_for(argv: &[&str]) -> ProcessActionIntent {
    ProcessActionIntent::new(
        argv.iter().copied().map(str::to_owned).collect(),
        None,
        ProcessEnvPolicy::empty(),
        None,
        1024,
        1024,
    )
    .expect("valid process intent")
}

#[test]
fn plain_shell_rm_and_read_only_wrappers_classify_via_bash_ast() {
    let plain_rm = intent_for(&["sh", "-c", "rm temp.txt"]);
    assert_ne!(
        classify_process_intent(&plain_rm),
        ProcessIntentClass::Forbidden,
        "plain rm inside sh -c should not be classified forbidden"
    );
    assert!(!requires_process_action_review(&plain_rm));

    for argv in [
        &["bash", "-lc", "rg ProcessRunner | wc -l"][..],
        &[
            "sh",
            "-c",
            "sed -n '1,5p' crates/merry-runtime/src/process.rs | wc -l",
        ][..],
        &["zsh", "-lc", "rg ProcessRunner && pwd"][..],
    ] {
        assert_eq!(
            classify_process_intent(&intent_for(argv)),
            ProcessIntentClass::Informational,
            "plain read-only shell wrapper should classify Informational: {argv:?}"
        );
    }

    for argv in [
        &["/tmp/sh", "-c", "echo unsafe"][..],
        &["./bash", "-lc", "echo unsafe"][..],
        &["bash", "-lc", "rg ProcessRunner > out.txt"][..],
        &["bash", "-lc", "echo $(pwd)"][..],
        &["bash", "-lc", "(pwd)"][..],
        &["bash", "-lc", "rg ProcessRunner | tee out.txt"][..],
        &["/bin/bash", "-lc", "rg ProcessRunner | wc -l"][..],
        &[
            "bash",
            "-lc",
            "HOME=.merry/local/home cargo check --all-targets -p merry-runtime",
        ][..],
    ] {
        assert_eq!(
            classify_process_intent(&intent_for(argv)),
            ProcessIntentClass::Unknown,
            "non-read-only, non-forbidden shell wrapper should classify Unknown: {argv:?}"
        );
    }
}

#[test]
fn shell_forbidden_classification_ignores_non_executable_arguments_and_catches_nested_commands() {
    for argv in [
        &["bash", "-lc", "rg rm src/ 2>&1"][..],
        &["bash", "-lc", "echo \"use bash and sudo\" 2>&1"][..],
        &["bash", "-lc", "git log --grep=\"reset\" 2>&1 | head -n 20"][..],
        &["bash", "-lc", "rm temp.txt 2>&1"][..],
        &["bash", "-lc", "git stash list"][..],
        &["bash", "-lc", "git stash show"][..],
    ] {
        let intent = intent_for(argv);
        assert!(
            !requires_process_action_review(&intent),
            "ordinary command should not false-trigger forbidden review: {:?}",
            intent.argv()
        );
    }

    for argv in [
        &["bash", "-lc", "echo \"$(rm -rf target)\""][..],
        &["bash", "-lc", "echo `sudo id`"][..],
        &["bash", "-lc", "if true; then rm -rf target; fi"][..],
        &["bash", "-lc", "env FOO=1 timeout 5 sudo ls"][..],
        &["bash", "-lc", "git -C subdir reset --hard"][..],
        &["bash", "-lc", "rm -f $TARGET"][..],
        &["bash", "-lc", "rm -f *.rs"][..],
        &["bash", "-lc", "git stash drop"][..],
        &["bash", "-lc", "echo \"unclosed quote rm -rf target"][..],
    ] {
        let intent = intent_for(argv);
        assert!(
            requires_process_action_review(&intent),
            "nested/dynamic forbidden command must stay reviewed: {:?}",
            intent.argv()
        );
    }
}

#[test]
fn tree_sitter_bash_analysis_detects_env_injection_and_ignores_comments_or_quoted_literals() {
    for argv in [
        &["bash", "-lc", "LD_PRELOAD=/tmp/evil.so cargo test"][..],
        &[
            "bash",
            "-lc",
            "export GIT_CONFIG_PARAMETERS=\"core.pager=evil\" && git status",
        ][..],
        &["bash", "-lc", "env \"LD_PRELOAD=/tmp/evil.so\" cargo test"][..],
        &["bash", "-lc", "env -S \"sudo id\""][..],
        &["env", "DYLD_INSERT_LIBRARIES=/tmp/evil.dylib", "cargo"][..],
    ] {
        let intent = intent_for(argv);
        assert!(
            requires_process_action_review(&intent),
            "env injection must require action review: {:?}",
            intent.argv()
        );
    }

    for argv in [
        &["bash", "-lc", "echo '$(literal not executed)'"][..],
        &["bash", "-lc", "git status # comment mentioning rm -rf"][..],
    ] {
        let intent = intent_for(argv);
        assert!(
            !requires_process_action_review(&intent),
            "single-quoted literals and comments must not trigger action review: {:?}",
            intent.argv()
        );
    }
}

#[test]
fn extract_shell_path_references_handles_home_external_globs_and_access_levels() {
    use crate::{PathAccess as A, ShellPathReference as R, extract_shell_path_references};
    use std::path::{Path, PathBuf};
    const RO: A = A::ReadOnly;
    const RW: A = A::ReadWrite;

    let (ws, home) = (Path::new("/h/w/m"), Path::new("/h"));
    let cases: &[(&str, &[(&str, A)])] = &[
        (
            "cat ~/.cfg/g $HOME/.z \"${HOME}/a b\"",
            &[("/h/.cfg/g", RO), ("/h/.z", RO), ("/h/a b", RO)],
        ),
        (
            "diff --cfg=/o/c -C/s/r ../../sib/f",
            &[("/o/c", RO), ("/s/r", RO), ("/h/sib/f", RO)],
        ),
        ("echo '$HOME/.s' '~/.s' https://x.io/a $X/f", &[]),
        ("ls ~/.cfg/g/*.c", &[("/h/.cfg/g", RO)]),
        ("ls ~/*", &[]),
        ("echo hi > ~/.cfg/out", &[("/h/.cfg/out", RW)]),
        (
            "cp ~/.cfg/a ~/.cfg/b",
            &[("/h/.cfg/a", RO), ("/h/.cfg/b", RW)],
        ),
        ("sed -i 's/a/b/' ~/.cfg/c", &[("/h/.cfg/c", RW)]),
        ("git -C /o/r status", &[("/o/r", RO)]),
        (
            "git -C /o/r status && git -C /o/r checkout main",
            &[("/o/r", RW)],
        ),
        (
            "cd ~/.cfg/nv && cat init.lua",
            &[("/h/.cfg/nv", RO), ("/h/.cfg/nv/init.lua", RO)],
        ),
    ];
    for (cmd, want) in cases {
        let got = extract_shell_path_references(&intent_for(&["bash", "-lc", cmd]), ws, Some(home));
        let want: Vec<_> = want
            .iter()
            .map(|(p, a)| R {
                path: PathBuf::from(p),
                access: *a,
            })
            .collect();
        assert_eq!(got, want, "cmd: {cmd}");
    }
}
