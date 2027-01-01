//! Behavior tests for the `apply_patch` tool.
//!
//! The suite is split by responsibility so a failure points at one area:
//! file operations, envelope grammar, diagnostics, and workspace scope.

use super::*;

mod add;
mod delete;
mod diagnostics;
mod grammar;
mod scope;
mod sections;
mod update;

#[test]
fn anchored_hunks_disambiguate_and_fail_closed() {
    let temp = TempWorkspace::new("patch-anchors");
    let p = |n| "  pass\n".repeat(n);
    let (p8, p28, p35) = (p(8), p(28), p(35));
    let app = format!("def a():\n  r = 0\ndef target():\n{p8}  r = 0\n{p28}def b():\n  r = 0\n");
    let mod_py = "class A:\n  def f(self):\n    x = 1\n  def s(self):\n    pass\nclass B:\n  def f(self):\n    x = 1\n  def s(self):\n    pass\n";
    let f_py = format!("def a():\n  x = 1\n  x = 1\ndef t():\n{p35}  far()\ndef b():\n  x = 1\n");
    let shadow = "def f(self):\n  pass\nclass A:\n  def f(self):\n    x = 1\n";
    temp.write_text("app.py", &app);
    temp.write_text("mod.py", mod_py);
    temp.write_text("f.py", &f_py);
    temp.write_text("s.py", shadow);
    let (tools, ok) = (tools_for(temp.path()), ToolCallResultStatus::Succeeded);
    let apply = |file: &str, body: &str| {
        let raw = format!("*** Begin Patch\n*** Update File: {file}\n{body}\n*** End Patch");
        patch_text_outcome(&tools, &raw)
    };
    let fail = |file, body, code| {
        let out = apply(file, body);
        assert_failed_json_for_tool(&out, APPLY_PATCH_TOOL, code, Some(file), temp.path());
        out.diagnostic().expect("diag").message().to_owned()
    };
    let out = apply("app.py", "@@\n def target():\n@@\n-  r = 0\n+  r = 1");
    assert_eq!(out.status(), ok);
    let up = read_text(&temp.path().join("app.py"));
    assert_eq!(up.matches("r = 0").count(), 2);
    assert_eq!(up.matches("r = 1").count(), 1);
    let ch = &json_content(&out)["changes"][0];
    assert!(ch.get("ignored_context_hunks").is_none());
    let h = "@@ class B:\n@@ def f(self):\n-    x = 1\n+    x = 2\n   def s(self):";
    assert_eq!(apply("mod.py", h).status(), ok);
    let after = read_text(&temp.path().join("mod.py"));
    assert!(after.contains("class A:\n  def f(self):\n    x = 1\n"));
    assert!(after.contains("class B:\n  def f(self):\n    x = 2\n  def s(self):\n"));
    let (amb, abs) = (ERROR_PREIMAGE_AMBIGUOUS, ERROR_PREIMAGE_ABSENT);
    fail("s.py", "@@ def f(self):\n-    x = 1\n+    x = 2", amb);
    fail("f.py", "@@ -1,3 +1,3 @@ def b():\n-  x = 1\n+  x = 2", amb);
    let stale = fail("f.py", "@@ def t():\n-  x = 1\n+  x = 2", abs);
    assert!(stale.contains("within 30 lines") && stale.contains("next match"));
    fail("f.py", "@@ def a():\n-  x = 1\n+  x = 2", amb);
    let dg = "@@ def a():\n-  pass\n+  pass\n@@ def orphan():";
    fail("f.py", dg, ERROR_PATCH_SYNTAX);
    let far = apply("f.py", "@@ def t():\n-  far()\n+  far2()");
    assert_eq!(far.status(), ok);
    assert!(read_text(&temp.path().join("f.py")).contains("far2()"));
}
