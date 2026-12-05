use super::check::{compress_plain, env_hint, parse_diags, render_diags, test_summary};
use super::search::builtin_search;
use super::symbols::{find_symbol, qualified};
use super::*;
use std::path::PathBuf;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vireo-ci-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

const RS: &str = "use std::fmt;\n\n/// Doc for foo\n#[inline]\nfn foo(x: i32) -> i32 {\n    x + 1\n}\n\nstruct Bar;\n\nimpl Bar {\n    fn baz(&self) -> bool {\n        true\n    }\n}\n";

#[test]
fn outline_and_symbol_ranges() {
    let ws = tmp("outline");
    std::fs::write(ws.join("a.rs"), RS).unwrap();
    let o = outline(&ws, "a.rs", None).unwrap();
    assert!(o.contains("fn foo(x: i32) -> i32"), "{o}");
    assert!(o.contains("  ["), "nested method expected: {o}");
    let syms = symbols(Lang::Rust, RS);
    let foo = find_symbol(&syms, "fn foo").unwrap();
    assert_eq!((foo.start, foo.end), (2, 6), "doc comment + attribute are included");
    let baz = find_symbol(&syms, "Bar::baz").unwrap();
    assert_eq!(baz.container.as_deref(), Some("Bar"));
}

#[test]
fn hashline_edit_replace_drift_and_syntax_warning() {
    let ws = tmp("edit");
    std::fs::write(ws.join("a.rs"), RS).unwrap();
    let v = view(&ws, "a.rs", Some("5..7"), None).unwrap();
    let l5 = v.lines().nth(1).unwrap().split('|').next().unwrap().to_string();
    let l7 = v.lines().nth(3).unwrap().split('|').next().unwrap().to_string();
    let mut shifted = String::from("// a\n// b\n// c\n");
    shifted.push_str(RS);
    std::fs::write(ws.join("a.rs"), &shifted).unwrap();
    let r = hashline_edit(&ws, "a.rs", "replace", &l5, Some(&l7), "fn foo(x: i32) -> i32 {\n    x + 2\n}", None).unwrap();
    assert!(r.contains("lines 8..10"), "{r}");
    assert!(std::fs::read_to_string(ws.join("a.rs")).unwrap().contains("x + 2"));
    let anchor = format!("8#{}", line_hash("fn foo(x: i32) -> i32 {"));
    let r = hashline_edit(&ws, "a.rs", "replace", &anchor, None, "fn foo(x: i32) -> i32 {{{", None).unwrap();
    assert!(r.contains("syntax error"), "{r}");
}

#[test]
fn stale_and_malformed_anchors_show_live_snippets() {
    let ws = tmp("stale");
    let lines: String = (1..=30).map(|i| format!("let v{i} = {i};\n")).collect();
    std::fs::write(ws.join("a.rs"), &lines).unwrap();
    // Stale single anchor
    let err = hashline_edit(&ws, "a.rs", "replace", "5#ff", None, "x", None).unwrap_err();
    assert!(err.contains("no longer match") && err.contains("let v5 = 5;"), "{err}");
    // Malformed hex anchor shows real lines around line 12
    let err = hashline_edit(&ws, "a.rs", "replace", "12#zz", None, "x", None).unwrap_err();
    assert!(err.contains("bad anchor") && err.contains("let v12 = 12;"), "{err}");
    // Distant end anchor typo shows lines near line 25 (not clipped to start!)
    let s1 = format!("1#{}", line_hash("let v1 = 1;"));
    let err = hashline_edit(&ws, "a.rs", "replace", &s1, Some("25#00"), "x", None).unwrap_err();
    assert!(err.contains("end anchor") && err.contains("let v25 = 25;"), "{err}");
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap(), lines);
}

#[test]
fn crlf_is_preserved_and_prefixes_stripped() {
    let ws = tmp("crlf");
    std::fs::write(ws.join("a.ts"), "const a = 1;\r\nconst b = 2;\r\n").unwrap();
    let anchor = format!("1#{}", line_hash("const a = 1;"));
    hashline_edit(&ws, "a.ts", "replace", &anchor, None, &format!("1#{}|const a = 9;\nconst c = 3;", line_hash("x")), None)
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.join("a.ts")).unwrap(),
        "const a = 9;\r\nconst c = 3;\r\nconst b = 2;\r\n"
    );
}

#[test]
fn symbol_replace_and_ts_outline() {
    let ws = tmp("sym");
    std::fs::write(ws.join("a.rs"), RS).unwrap();
    let r = symbol_op(&ws, "a.rs", "Bar::baz", "replace", "    fn baz(&self) -> bool {\n        false\n    }", None).unwrap();
    assert!(r.contains("Replaced Bar::baz"), "{r}");
    assert!(std::fs::read_to_string(ws.join("a.rs")).unwrap().contains("false"));
    let ts = "export interface A { x: number }\n/** doc */\nexport const f = (a: number) => a;\nexport class K {\n  m() { return 1; }\n}\n";
    std::fs::write(ws.join("b.ts"), ts).unwrap();
    let o = outline(&ws, "b.ts", None).unwrap();
    assert!(o.contains("interface A") && o.contains("const f") && o.contains("class K") && o.contains("  ["), "{o}");
    let py = "import os\n\n@dec\ndef f():\n    pass\n\nclass C:\n    def m(self):\n        pass\n";
    std::fs::write(ws.join("c.py"), py).unwrap();
    let o = outline(&ws, "c.py", None).unwrap();
    assert!(o.contains("def f") && o.contains("class C") && o.contains("def m"), "{o}");
}

#[test]
fn repo_map_ranks_by_query() {
    let ws = tmp("map");
    std::fs::write(ws.join("a.rs"), RS).unwrap();
    std::fs::write(ws.join("b.rs"), "fn other() {}\n").unwrap();
    let m = repo_map(&ws, Some("baz"), None).unwrap();
    assert!(m.starts_with("a.rs") && !m.contains("b.rs"), "{m}");
    assert!(repo_map(&ws, None, None).unwrap().contains("b.rs"));
}

#[test]
fn diagnostics_are_compressed() {
    let ws = tmp("diag");
    std::fs::write(ws.join("a.ts"), "let a: number = 'x';\nlet b = 2;\n").unwrap();
    let raw = "a.ts(1,5): error TS2322: Type 'string' is not assignable to type 'number'.\na.ts(1,5): error TS2322: Type 'string' is not assignable to type 'number'.\n";
    let d = parse_diags(raw, "");
    assert_eq!(d.len(), 1, "deduped");
    let r = render_diags(&ws, &d, "tsc", 0.5, false);
    assert!(
        r.contains("a.ts:1:5 [TS2322]")
            && (r.contains(&format!(">  1#{}|", line_hash("let a: number = 'x';"))) || r.contains("1#")),
        "{r}"
    );
}

#[test]
fn markdown_outline_skips_code_fences() {
    let ws = tmp("md");
    std::fs::write(ws.join("R.md"), "# T\n\n```\n# not a heading\n```\n\n## Sec\ntext\n").unwrap();
    let r = outline(&ws, "R.md", None).unwrap();
    assert!(r.contains("] # T"), "{r}");
    assert!(r.contains("] ## Sec"), "{r}");
    assert!(!r.contains("not a heading"), "{r}");
}

#[test]
fn builtin_search_smart_case_and_globs() {
    let ws = tmp("bs");
    std::fs::create_dir_all(ws.join("src/deep")).unwrap();
    std::fs::write(ws.join("src/deep/a.rs"), "fn Alpha() {}\nfn beta() {}\n").unwrap();
    std::fs::write(ws.join("b.py"), "alpha = 1\n").unwrap();
    let (rs, _) = builtin_search(&ws, "alpha", &[], &["**/*.rs".into()], &SearchOpts::default()).unwrap();
    assert_eq!(rs.len(), 1, "{rs:?}");
    assert_eq!(rs[0].0, "src/deep/a.rs");
    let (both, _) = builtin_search(&ws, "alpha", &[], &["*.{py,rs}".into()], &SearchOpts::default()).unwrap();
    assert_eq!(both.len(), 2);
    assert!(builtin_search(&ws, "fn (", &[], &[], &SearchOpts::default()).is_err());
}

#[test]
fn search_recovers_monorepo_globs_paths_context_literal_and_files() {
    let ws = tmp("search-flex");
    std::fs::create_dir_all(ws.join("frontend/src/components")).unwrap();
    std::fs::create_dir_all(ws.join("backend/src")).unwrap();
    std::fs::write(
        ws.join("frontend/src/components/BranchBar.tsx"),
        "const title = 'hi';\nconst badge = render(a.b[0]);\nconst tail = 1;\n",
    )
    .unwrap();
    std::fs::write(ws.join("backend/src/main.rs"), "fn main() { /* badge */ }\n").unwrap();

    // Exact agent failure #1: `--glob "src/**"` from monorepo root auto-recovers via `**/src/**`.
    let out = search(
        &ws,
        "badge",
        &SearchOpts { globs: vec!["src/**".into()], ..Default::default() },
    )
    .unwrap();
    assert!(out.contains("frontend/src/components/BranchBar.tsx"), "{out}");
    assert!(out.contains("**/src/**"), "should tell agent how it recovered: {out}");

    // Exact agent failure #2: `--glob "src/components/BranchBar.tsx"` resolves to the file!
    let out = search(
        &ws,
        "badge",
        &SearchOpts { globs: vec!["src/components/BranchBar.tsx".into()], ..Default::default() },
    )
    .unwrap();
    assert!(out.contains("frontend/src/components/BranchBar.tsx") && !out.contains("main.rs"), "{out}");

    // Literal search (`-F`) handles regex metacharacters cleanly.
    let lit = search(
        &ws,
        "render(a.b[0])",
        &SearchOpts { literal: true, path: Some("frontend".into()), ..Default::default() },
    )
    .unwrap();
    // Narrow searches include anchored context, grouped under a `# file @rN` header.
    assert!(lit.contains("BranchBar.tsx") && lit.contains("@r0") && lit.contains("2|const badge"), "{lit}");

    // Context (`-C 1`) returns surrounding lines (`N-` context, `N|` hit).
    let ctx = search(
        &ws,
        "badge",
        &SearchOpts { context: 1, path: Some("frontend".into()), ..Default::default() },
    )
    .unwrap();
    assert!(ctx.contains("1-") && ctx.contains("2|") && ctx.contains("3-"), "{ctx}");

    // Files-only (`-l`) returns file hit counts.
    let fl = search(&ws, "badge", &SearchOpts { files_only: true, ..Default::default() }).unwrap();
    assert!(fl.contains("BranchBar.tsx (1 hit)") && fl.contains("main.rs (1 hit)"), "{fl}");
}

#[test]
fn view_errors_smart_resolve_multi_range_and_batch() {
    let ws = tmp("ve");
    std::fs::create_dir_all(ws.join("frontend/src/components")).unwrap();
    std::fs::create_dir_all(ws.join("d")).unwrap();
    std::fs::write(ws.join("a.rs"), "l1\nl2\nl3\nl4\nl5\nl6\n").unwrap();
    std::fs::write(ws.join("frontend/src/components/BranchBar.tsx"), "export const B = 1;\n").unwrap();

    assert!(view(&ws, "a.rs", Some("50..90"), None).unwrap_err().contains("past the end"));
    assert!(view(&ws, "nope.rs", None, None).unwrap_err().contains("not found"));
    assert!(view(&ws, "d", None, None).unwrap_err().contains("directory"));

    // Unique suffix auto-resolution on read-only view.
    let smart = view(&ws, "src/components/BranchBar.tsx", None, None).unwrap();
    assert!(smart.contains("resolved") && smart.contains("export const B = 1;"), "{smart}");

    // Comma-separated multi-range view in one file.
    let multi = view(&ws, "a.rs", Some("1..2,5..6"), None).unwrap();
    assert!(multi.contains("l1") && multi.contains("l2") && !multi.contains("l3") && multi.contains("l5") && multi.contains("l6"), "{multi}");

    // Batch view across files.
    let batch = view_many(&ws, &["a.rs:1..2".into(), "src/components/BranchBar.tsx".into()], None).unwrap();
    assert!(batch.contains("# a.rs") && batch.contains("BranchBar.tsx"), "{batch}");
}

#[test]
fn apply_patch_anchored_multi_hunk_and_atomic_failure() {
    let ws = tmp("apply-anchored");
    std::fs::write(ws.join("a.rs"), "fn one() -> i32 {\n    1\n}\n\nfn two() -> i32 {\n    2\n}\n").unwrap();
    std::fs::write(ws.join("b.rs"), "const X: i32 = 0;\n").unwrap();
    let l2 = format!("2#{}", line_hash("    1"));
    let l6 = format!("6#{}", line_hash("    2"));
    let b1 = format!("1#{}", line_hash("const X: i32 = 0;"));
    let bad_patch = format!(
        "*** Begin Patch\n*** Update File: a.rs\n@@ {l2}\n+    10\n*** Update File: b.rs\n@@ 1#ff\n+const X: i32 = 9;\n*** End Patch\n"
    );
    let err = apply_patch(&ws, &bad_patch, None, false).unwrap_err();
    assert!(err.contains("nothing was written"), "{err}");
    assert!(std::fs::read_to_string(ws.join("a.rs")).unwrap().contains("    1\n"));

    let good_patch = format!(
        "*** Begin Patch\n\
         *** Update File: a.rs\n\
         @@ {l2}\n\
         +    10\n\
         +    + 1\n\
         @@ after {l6}\n\
         +    // added\n\
         *** Update File: b.rs\n\
         @@ {b1}\n\
         +const X: i32 = 42;\n\
         *** Add File: c.rs\n\
         +pub fn c() {{}}\n\
         *** End Patch\n"
    );
    let dry = apply_patch(&ws, &good_patch, None, true).unwrap();
    assert!(dry.contains("Dry run OK"), "{dry}");
    assert!(!ws.join("c.rs").exists());

    let ok = apply_patch(&ws, &good_patch, None, false).unwrap();
    assert!(ok.contains("Applied patch: 3 file(s)"), "{ok}");
    assert!(ok.contains("M a.rs  2 hunk(s)"), "{ok}");
    let a_after = std::fs::read_to_string(ws.join("a.rs")).unwrap();
    assert!(a_after.contains("    10\n    + 1\n") && a_after.contains("    2\n    // added\n"), "{a_after}");
    assert_eq!(std::fs::read_to_string(ws.join("b.rs")).unwrap(), "const X: i32 = 42;\n");
    assert_eq!(std::fs::read_to_string(ws.join("c.rs")).unwrap(), "pub fn c() {}\n");
}

#[test]
fn apply_patch_tolerates_diff_style_minus_lines_in_anchored_hunks() {
    let ws = tmp("apply-minus");
    std::fs::write(ws.join("a.rs"), "let a = 1;\nlet b = 2;\nlet c = 3;\n").unwrap();
    let b = format!("2#{}", line_hash("let b = 2;"));
    // `-old` echo next to `+new`: the anchor already names the replaced line.
    let ok = format!("*** Update File: a.rs\n@@ {b}\n-let b = 2;\n+let b = 20;\n");
    apply_patch(&ws, &ok, None, false).unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap(), "let a = 1;\nlet b = 20;\nlet c = 3;\n");

    // Only `-` lines would silently delete the range: refused, file untouched.
    let b2 = format!("2#{}", line_hash("let b = 20;"));
    let only_minus = format!("*** Update File: a.rs\n@@ {b2}\n-let b = 20;\n");
    let err = apply_patch(&ws, &only_minus, None, false).unwrap_err();
    assert!(err.contains("no `+` lines") && err.contains("@@ delete"), "{err}");
    assert!(std::fs::read_to_string(ws.join("a.rs")).unwrap().contains("let b = 20;"));

    // Context (space-prefixed) lines are still rejected, with a message that says what to do.
    let ctx = format!("*** Update File: a.rs\n@@ {b2}\n let a = 1;\n+let b = 5;\n");
    let err = apply_patch(&ws, &ctx, None, false).unwrap_err();
    assert!(err.contains("takes only `+` lines") && err.contains("verbatim"), "{err}");
}

#[test]
fn env_hint_names_the_missing_program() {
    let ps = "npx : The term 'npx' is not recognized as the name of a cmdlet, function, script file, or operable program.\n    + CategoryInfo          : ObjectNotFound: (npx:String) [], CommandNotFoundException\n";
    let h = env_hint(ps).unwrap();
    assert!(h.contains("`npx`") && h.contains("PATH"), "{h}");
    let cmd = "'node' is not recognized as an internal or external command,\n";
    assert!(env_hint(cmd).unwrap().contains("`node`"));
    assert!(env_hint("bash: cargo: command not found\n").unwrap().contains("`cargo`"));
    assert!(env_hint("error[E0308]: mismatched types\n").is_none());
}

#[test]
fn apply_patch_forgiving_envelope_and_bad_anchor_snippet() {
    let ws = tmp("apply-forgive");
    std::fs::write(ws.join("a.rs"), "let a = 1;\nlet b = 2;\n").unwrap();
    // Malformed anchored header gives live anchored lines near line 2 instead of context error.
    let bad = "*** Update File: a.rs\n@@ 2#zz\n+let b = 3;\n";
    let err = apply_patch(&ws, bad, None, false).unwrap_err();
    assert!(err.contains("bad anchor") && err.contains("let b = 2;"), "{err}");

    // Forgiving envelope (no `*** Begin Patch` / `*** End Patch`) succeeds when valid.
    let a2 = format!("2#{}", line_hash("let b = 2;"));
    let ok = apply_patch(&ws, &format!("*** Update File: a.rs\n@@ {a2}\n+let b = 3;\n"), None, false).unwrap();
    assert!(ok.contains("Applied patch: 1 file(s)"), "{ok}");
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap(), "let a = 1;\nlet b = 3;\n");
}

#[test]
fn apply_patch_context_reindents_and_preserves_unicode_context() {
    let ws = tmp("apply-ctx");
    std::fs::write(ws.join("a.py"), "def greet():\n    msg = \"hello — world\"\n    return msg\n").unwrap();
    let patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: a.py\n",
        "@@ def greet():\n",
        "   msg = \"hello ? world\"\n",
        "-  return msg\n",
        "+  return msg.upper()\n",
        "*** End Patch\n",
    );
    let out = apply_patch(&ws, patch, None, false).unwrap();
    assert!(out.contains("re-indented") && out.contains("non-ASCII"), "{out}");
    let after = std::fs::read_to_string(ws.join("a.py")).unwrap();
    assert_eq!(after, "def greet():\n    msg = \"hello — world\"\n    return msg.upper()\n");
}

#[test]
fn apply_patch_rejects_overlapping_hunks() {
    let ws = tmp("apply-overlap");
    std::fs::write(ws.join("a.rs"), "a\nb\nc\n").unwrap();
    let l1 = format!("1#{}", line_hash("a"));
    let l2 = format!("2#{}", line_hash("b"));
    let l3 = format!("3#{}", line_hash("c"));
    let patch = format!(
        "*** Begin Patch\n*** Update File: a.rs\n@@ {l1}..{l2}\n+x\n@@ {l2}..{l3}\n+y\n*** End Patch\n"
    );
    let err = apply_patch(&ws, &patch, None, false).unwrap_err();
    assert!(err.contains("touch the same lines"), "{err}");
}

#[test]
fn replace_text_multi_file_crlf_dry_run_and_expected_guard() {
    let ws = tmp("replace");
    std::fs::create_dir_all(ws.join("frontend/src")).unwrap();
    std::fs::write(ws.join("frontend/src/a.ts"), "const x = oldBadge(1);\r\nconst y = oldBadge(2);\r\n").unwrap();
    std::fs::write(ws.join("frontend/src/b.ts"), "export const z = oldBadge(3);\n").unwrap();

    // Unscoped write is rejected without --all-files or path/glob.
    assert!(replace_text(&ws, "oldBadge", "newBadge", &ReplaceOpts::default()).is_err());

    // Dry run previews without writing.
    let dry = replace_text(
        &ws,
        "oldBadge",
        "newBadge",
        &ReplaceOpts { path: Some("frontend/src".into()), dry_run: true, ..Default::default() },
    )
    .unwrap();
    assert!(dry.contains("Would replace 3 occurrence(s) in 2 file(s)"), "{dry}");
    assert!(std::fs::read_to_string(ws.join("frontend/src/a.ts")).unwrap().contains("oldBadge"));

    // Expected count mismatch aborts atomically.
    let exp_err = replace_text(
        &ws,
        "oldBadge",
        "newBadge",
        &ReplaceOpts { path: Some("frontend/src".into()), expected: Some(2), ..Default::default() },
    )
    .unwrap_err();
    assert!(exp_err.contains("expected 2") && exp_err.contains("found 3"), "{exp_err}");

    // Real replace updates both files and preserves CRLF in a.ts.
    let ok = replace_text(
        &ws,
        "oldBadge",
        "newBadge",
        &ReplaceOpts { path: Some("frontend/src".into()), expected: Some(3), ..Default::default() },
    )
    .unwrap();
    assert!(ok.contains("Replaced 3 occurrence(s) in 2 file(s)"), "{ok}");
    assert_eq!(
        std::fs::read_to_string(ws.join("frontend/src/a.ts")).unwrap(),
        "const x = newBadge(1);\r\nconst y = newBadge(2);\r\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("frontend/src/b.ts")).unwrap(),
        "export const z = newBadge(3);\n"
    );
}

#[test]
fn check_preserves_rustc_labels_notes_and_cargo_test_failures() {
    let ws = tmp("check-rich");
    std::fs::write(ws.join("a.rs"), "fn f() -> u32 {\n    \"nope\"\n}\n").unwrap();
    let cargo_json = json!({
        "reason": "compiler-message",
        "message": {
            "level": "error",
            "code": { "code": "E0308" },
            "message": "mismatched types",
            "spans": [
                { "file_name": "a.rs", "line_start": 2, "column_start": 5, "is_primary": true, "label": "expected `u32`, found `&str`" },
                { "file_name": "a.rs", "line_start": 1, "column_start": 11, "is_primary": false, "label": "expected `u32` because of return type" }
            ],
            "children": [
                { "level": "help", "message": "try parsing", "spans": [{ "suggested_replacement": "\"nope\".parse()" }] }
            ]
        }
    });
    let diags = parse_diags(&cargo_json.to_string(), "");
    assert_eq!(diags.len(), 1);
    let rendered = render_diags(&ws, &diags, "cargo check", 0.4, false);
    assert!(rendered.contains("expected `u32`, found `&str`"), "{rendered}");
    assert!(rendered.contains("because of return type"), "{rendered}");
    assert!(rendered.contains("help: try parsing"), "{rendered}");
    assert!(check_failed(&rendered));

    let test_out = "running 3 tests\ntest a ... ok\ntest b ... FAILED\n\nfailures:\n\n---- b stdout ----\nthread 'b' panicked at src/lib.rs:10:5:\nassertion `left == right` failed\n  left: 1\n right: 2\nnote: run with `RUST_BACKTRACE=1`\n\nfailures:\n    b\n\ntest result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured\n";
    assert_eq!(test_summary(test_out).as_deref(), Some("2 passed, 1 failed"));
    let comp = compress_plain(test_out);
    assert!(
        comp.contains("---- b stdout ----") && comp.contains("left: 1") && !comp.contains("test a ... ok"),
        "{comp}"
    );
}

#[test]
fn ast_builtin_search_rewrite_and_ignore() {
    let ws = tmp("ast");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(ws.join("gen")).unwrap();
    std::fs::write(ws.join(".gitignore"), "gen/\n").unwrap();
    std::fs::write(ws.join("src/a.rs"), "fn f() {\n    let v = foo(1, 2);\n    foo(3, bar(4));\n}\n").unwrap();
    std::fs::write(ws.join("gen/b.rs"), "fn g() { foo(9, 9); }\n").unwrap();
    std::fs::write(ws.join("src/c.py"), "def h():\n    return foo(5, 6)\n").unwrap();
    std::fs::write(ws.join("src/d.ts"), "const x = foo(7, 8);\n").unwrap();

    // Metavariables work in languages that need the expando placeholder (Rust, Python) and in
    // ones that do not (TypeScript); .gitignore'd files are skipped.
    let all = edit::ast(&ws, "foo($A, $B)", None, None, None, false, None).unwrap();
    assert!(all.starts_with("4 match(es)"), "{all}");
    assert!(all.contains("src/a.rs:2#") && all.contains("src/a.rs:3#"), "{all}");
    assert!(all.contains("src/c.py:2#") && all.contains("src/d.ts:1#"), "{all}");
    assert!(!all.contains("gen/b.rs"), "{all}");

    let py = edit::ast(&ws, "foo($$$ARGS)", Some("python"), None, None, false, None).unwrap();
    assert!(py.starts_with("1 match(es)") && py.contains("src/c.py"), "{py}");

    let dry = edit::ast(&ws, "foo($A, $B)", Some("rust"), Some("src"), Some("baz($B, $A)"), true, None).unwrap();
    assert!(dry.contains("dry run"), "{dry}");
    assert!(std::fs::read_to_string(ws.join("src/a.rs")).unwrap().contains("foo(1, 2)"));

    let done = edit::ast(&ws, "foo($A, $B)", Some("rs"), None, Some("baz($B, $A)"), false, None).unwrap();
    assert!(done.starts_with("Rewrote 2 match(es) in 1 file(s)"), "{done}");
    assert_eq!(
        std::fs::read_to_string(ws.join("src/a.rs")).unwrap(),
        "fn f() {\n    let v = baz(2, 1);\n    baz(bar(4), 3);\n}\n"
    );
    assert_eq!(std::fs::read_to_string(ws.join("gen/b.rs")).unwrap(), "fn g() { foo(9, 9); }\n");
    let none = edit::ast(&ws, "nothing_here($A)", Some("go"), None, None, false, None).unwrap();
    assert!(none.starts_with("No matches (scanned 0 file(s)"), "{none}");
}

#[test]
fn add_file_accepts_raw_content_but_rejects_mixed() {
    let ws = tmp("add-raw");
    std::fs::write(ws.join("a.rs"), "fn one() {}\n").unwrap();
    let a1 = format!("1#{}", line_hash("fn one() {}"));
    // Raw (no `+`) Add File with inner blank lines, followed by another op: both applied.
    let patch = format!(
        "*** Begin Patch\n*** Add File: sub/n.ts\nimport x from 'y';\n\nexport const a = 1;\n\n*** Update File: a.rs\n@@ {a1}\n+fn uno() {{}}\n*** End Patch\n"
    );
    let out = apply_patch(&ws, &patch, None, false).unwrap();
    assert!(out.contains("new anchors:"), "{out}");
    assert_eq!(
        std::fs::read_to_string(ws.join("sub/n.ts")).unwrap().trim_end(),
        "import x from 'y';\n\nexport const a = 1;"
    );
    assert!(std::fs::read_to_string(ws.join("a.rs")).unwrap().contains("fn uno"));

    // A single `+` among raw lines is ambiguous: reject and write nothing.
    let mixed = "*** Begin Patch\n*** Add File: m.txt\n+one\ntwo\n*** End Patch\n";
    let err = apply_patch(&ws, mixed, None, false).unwrap_err();
    assert!(err.contains("must all start with `+`"), "{err}");
    assert!(!ws.join("m.txt").exists());
}

#[test]
fn compress_collapses_repeated_build_noise_and_keeps_root_cause() {
    let mut raw = String::new();
    for c in ["tree-sitter@0.27.2", "tree-sitter-json@0.24.8", "tree-sitter-python@0.25.0"] {
        raw.push_str("  cargo:warning=Compiler family detection failed due to error: ToolNotFound: failed to find tool \"cl.exe\"\n");
        raw.push_str(&format!("warning: {c}: Compiler family detection failed due to error: ToolNotFound: failed to find tool \"cl.exe\"\n"));
        raw.push_str(&format!("error: failed to run custom build command for `{}`\n", c.split('@').next().unwrap()));
        raw.push_str("  CFLAGS = None\n  CRATE_CC_NO_DEFAULTS = None\n");
    }
    raw.push_str("error: could not compile `vireo` due to previous error\n");
    let c = compress_plain(&raw);
    assert_eq!(c.matches("Compiler family detection").count(), 1, "{c}");
    assert!(c.contains("(×6)"), "{c}");
    assert!(c.contains("could not compile `vireo`"), "{c}");
    assert!(c.lines().count() < 12, "{c}");
}

#[test]
fn check_reports_silent_passes_and_environment_causes() {
    let ws = tmp("check-quiet");
    let opts = check::CheckOpts::default();
    let ok = check::check(&ws, Some("exit 0"), 30, opts.clone()).unwrap();
    assert!(ok.contains("ok (") && ok.contains("exit 0, no output"), "{ok}");
    let chatty = check::check(&ws, Some("echo hello"), 30, opts.clone()).unwrap();
    assert!(chatty.contains("1 output line(s), last: hello"), "{chatty}");
    let env = check::check(&ws, Some("echo \"cl.exe not found\"; exit 1"), 30, opts.clone()).unwrap();
    assert!(env.contains("✖") && env.contains("hint: MSVC build tools"), "{env}");
    assert!(check::check_failed(&env));
}

#[test]
fn familiar_parameter_names_and_range_strings_work_first_try() {
    let ws = tmp("aliases");
    std::fs::write(ws.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    // Claude-Code style names for replace.
    let r = run_op(&ws, "replace", &json!({"file_path": "a.txt", "old_string": "two", "new_string": "TWO"})).unwrap();
    assert!(r.contains("Replaced 1"), "{r}");
    // search with `pattern`, edit with `new_string`.
    let s = run_op(&ws, "search", &json!({"pattern": "three"})).unwrap();
    assert!(s.contains("# a.txt") && s.contains("3|three") && s.contains("4-four"), "{s}");
    // `path:symbol-or-range` and Read-style offset/limit both work over the MCP-style `view`.
    let v = run_op(&ws, "view", &json!({"path": "a.txt:3..4"})).unwrap();
    assert!(v.contains("|three") && v.contains("|four") && !v.contains("|one"), "{v}");
    let v = run_op(&ws, "view", &json!({"file_path": "a.txt", "offset": 2, "limit": 2})).unwrap();
    assert!(v.contains("|TWO") && v.contains("|three") && !v.contains("|four"), "{v}");
    // A whole `N#hh..M#hh` range in `start`, as printed by view/outline.
    let range = format!("2#{}..3#{}", line_hash("TWO"), line_hash("three"));
    let e = run_op(&ws, "edit", &json!({"path": "a.txt", "start": range, "new_string": "mid"})).unwrap();
    assert!(e.contains("Edited a.txt lines 2..3"), "{e}");
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\nmid\nfour\n");
    // Bracketed range, copied straight from `outline`.
    let br = format!("[2#{}..2#{}]", line_hash("mid"), line_hash("mid"));
    run_op(&ws, "edit", &json!({"path": "a.txt", "start": br, "op": "delete"})).unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\nfour\n");
    // A forgotten new_text must not silently delete lines.
    let a1 = format!("1#{}", line_hash("one"));
    let err = run_op(&ws, "edit", &json!({"path": "a.txt", "start": a1})).unwrap_err();
    assert!(err.contains("use op `delete`"), "{err}");
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\nfour\n");
}

#[test]
fn view_never_returns_zero_lines_for_a_huge_line() {
    let ws = tmp("viewlong");
    let huge = "x".repeat(60_000);
    std::fs::write(ws.join("min.js"), format!("{huge}\nsecond\n")).unwrap();
    let v = view(&ws, "min.js", None, None).unwrap();
    assert!(v.contains("1|") && v.contains("chars on this line]"), "first line shown, clipped");
    assert!(v.contains("second"), "{}", &v[v.len().saturating_sub(200)..]);
    assert!(v.len() < 8_000, "{}", v.len());
}

#[test]
fn human_rustc_output_is_parsed_with_label_and_zero_tests_flagged() {
    let raw = "warning: unused variable: `x`\n --> src/a.rs:3:9\n  |\n3 |     let x = 1;\n  |         ^ help: prefix with underscore\n\nerror[E0308]: mismatched types\n  --> src/lib.rs:12:5\n   |\n11 | fn bar() -> usize {\n12 |     \"hello\"\n   |     ^^^^^^^ expected `usize`, found `&str`\n\nerror: could not compile `vireo` due to 1 previous error\n";
    let d = parse_diags(raw, "");
    assert_eq!(d.len(), 2, "one error + one warning, and `could not compile` is not a located diagnostic");
    let ws = tmp("human-rustc");
    let r = render_diags(&ws, &d, "cargo test", 1.0, true);
    assert!(r.starts_with("✖ 1 error(s), 1 warning(s)"), "{r}");
    assert!(r.contains("src/lib.rs:12") && r.contains("E0308") && r.contains("expected `usize`"), "{r}");
    assert_eq!(
        test_summary("test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out").as_deref(),
        Some("0 tests ran ⚠ (check the test name/filter)")
    );
    // Long failing output: root error at the top and the summary at the bottom both survive.
    let mut long = String::from("error[E0599]: no method named `frob`\n  --> src/a.rs:1:1\n");
    for i in 0..120 {
        long.push_str(&format!("note: filler line number {i} with enough text to be kept as distinct\n"));
    }
    long.push_str("error: could not compile `vireo`\n");
    let c = compress_plain(&long);
    assert!(c.contains("no method named `frob`") && c.contains("could not compile"), "{c}");
}

#[test]
fn replace_tolerates_indent_drift_in_one_file_and_hints_on_a_miss() {
    let ws = tmp("replace-fuzzy");
    std::fs::write(ws.join("a.rs"), "fn foo() {\n    let a = 1;\n    bar(a);\n}\n").unwrap();
    // Model forgot the 4-space indent; unique match is applied with the file's indentation.
    let opts = ReplaceOpts { path: Some("a.rs".into()), ..Default::default() };
    let r = replace_text(&ws, "let a = 1;\nbar(a);", "let a = 2;\nbaz(a);", &opts).unwrap();
    assert!(r.contains("matched ignoring indentation"), "{r}");
    assert_eq!(
        std::fs::read_to_string(ws.join("a.rs")).unwrap(),
        "fn foo() {\n    let a = 2;\n    baz(a);\n}\n"
    );
    // A real miss shows the closest anchored lines instead of a bare error.
    let err = replace_text(&ws, "fn foo() {\n    nothing_like_this();", "x", &opts).unwrap_err();
    assert!(err.contains("no matches found") && err.contains("Closest lines"), "{err}");
}

#[test]
fn symbol_can_be_pinned_by_line_and_anchor_range_survives_length_drift() {
    let src = "struct Foo;\n\nimpl Foo {\n    fn a(&self) {}\n}\n\nimpl Foo {\n    fn b(&self) {}\n}\n";
    let syms = symbols(Lang::Rust, src);
    let err = find_symbol(&syms, "impl Foo").unwrap_err();
    assert!(err.contains("ambiguous") && err.contains("Foo:3"), "{err}");
    let second = find_symbol(&syms, "impl Foo:7").unwrap();
    assert_eq!(second.start + 1, 7);

    // End anchor is two lines off after an earlier edit: still resolved.
    let ws = tmp("locate-drift");
    std::fs::write(ws.join("a.txt"), "head\nstart\nx\ny\nz\nend\ntail\n").unwrap();
    let s = format!("2#{}", line_hash("start"));
    let e = format!("7#{}", line_hash("end")); // really line 6
    let out = hashline_edit(&ws, "a.txt", "replace", &s, Some(&e), "S\nE", None).unwrap();
    assert!(out.contains("Edited"), "{out}");
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "head\nS\nE\ntail\n");
}

#[test]
fn glob_braces_work() {
    let m = super::search::GlobMatcher::compile(&["*.{ts,tsx}".to_string()]).unwrap();
    assert!(m.matches("src/a.tsx", "a.tsx") && m.matches("b.ts", "b.ts") && !m.matches("c.rs", "c.rs"));
}

#[test]
fn view_spec_splits_at_first_colon_and_keeps_drive_letters() {
    use super::split_view_spec as s;
    assert_eq!(s("a.rs:Foo:7"), ("a.rs", Some("Foo:7")));
    assert_eq!(s("a.rs:10..20"), ("a.rs", Some("10..20")));
    assert_eq!(s(r"C:\x\a.rs:Foo:7"), (r"C:\x\a.rs", Some("Foo:7")));
    assert_eq!(s("C:/x/a.rs"), ("C:/x/a.rs", None));
    assert_eq!(s("a.rs"), ("a.rs", None));
}

#[test]
fn search_falls_back_to_literal_and_ast_and_add_file_keep_crlf() {
    let ws = tmp("literal-fallback");
    std::fs::write(ws.join("a.txt"), "call foo(bar) now\nx = a.b[0]\n").unwrap();
    // `foo(bar)` as a regex matches "foobar", not the text: falls back to literal.
    let out = search(&ws, "foo(bar)", &SearchOpts::default()).unwrap();
    assert!(out.contains("showing literal matches") && out.contains("foo(bar)"), "{out}");
    // Unclosed group is an invalid regex: also literal.
    let out = search(&ws, "a.b[0", &SearchOpts::default()).unwrap();
    assert!(out.contains("showing literal matches"), "{out}");
    // Real regex hits are untouched.
    let out = search(&ws, r"foo\(bar\)",&SearchOpts::default()).unwrap();
    assert!(!out.contains("literal matches") && out.contains("foo(bar)"), "{out}");

    // `ast -r` keeps CRLF files CRLF.
    let ws = tmp("ast-crlf");
    std::fs::write(ws.join("a.rs"), "fn a() {\r\n    old(1);\r\n}\r\n").unwrap();
    let out = ast(&ws, "old($X)", Some("rust"), None, Some("new($X);\nnew2($X)"), false, None).unwrap();
    assert!(out.contains("a.rs"), "{out}");
    let s = std::fs::read(ws.join("a.rs")).unwrap();
    assert!(!s.windows(2).any(|w| w[1] == b'\n' && w[0] != b'\r'), "{:?}", String::from_utf8_lossy(&s));

    // `*** Add File:` follows the neighbours' line endings.
    let ws = tmp("add-eol");
    std::fs::write(ws.join("old.rs"), "fn a() {}\r\nfn b() {}\r\n").unwrap();
    apply_patch(&ws, "*** Begin Patch\n*** Add File: new.rs\n+fn c() {}\n+fn d() {}\n*** End Patch\n", None, false).unwrap();
    assert_eq!(std::fs::read(ws.join("new.rs")).unwrap(), b"fn c() {}\r\nfn d() {}\r\n");
}

#[test]
fn edit_batch_is_atomic_and_edit_accepts_a_symbol() {
    let ws = tmp("edit-batch");
    std::fs::write(ws.join("a.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    let h = |n: usize, t: &str| format!("{n}#{}", line_hash(t));
    let edits = serde_json::json!([
        { "start": h(1, "one"), "new_text": "ONE" },
        { "start": format!("{}..{}", h(3, "three"), h(4, "four")), "new_text": "34a\n34b" },
        { "op": "insert_after", "start": h(5, "five"), "new_text": "six" },
    ]);
    let out = edit_batch(&ws, "a.txt", edits.as_array().unwrap(), None).unwrap();
    assert!(out.contains("a.txt"), "{out}");
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "ONE\ntwo\n34a\n34b\nfive\nsix\n");

    // One bad entry: nothing is written.
    std::fs::write(ws.join("b.txt"), "x\ny\n").unwrap();
    let bad = serde_json::json!([
        { "start": h(1, "x"), "new_text": "X" },
        { "start": "2#zz", "new_text": "Y" },
    ]);
    assert!(edit_batch(&ws, "b.txt", bad.as_array().unwrap(), None).is_err());
    assert_eq!(std::fs::read_to_string(ws.join("b.txt")).unwrap(), "x\ny\n");

    // `edit` with `symbol` instead of anchors.
    std::fs::write(ws.join("s.rs"), "fn a() -> i32 {\n    1\n}\n\nfn b() {}\n").unwrap();
    let args = serde_json::json!({"path":"s.rs","symbol":"a","new_text":"fn a() -> i32 {\n    2\n}"});
    run_op(&ws, "edit", &args).unwrap();
    assert!(std::fs::read_to_string(ws.join("s.rs")).unwrap().contains("    2\n"));
}

#[test]
fn warning_text_does_not_hide_the_real_failure() {
    let raw = "warning: unused variable `expected`\n  --> src/a.rs:3:9\nwarning: field never read, error type\nerror[E0308]: mismatched types\n  --> src/a.rs:9:5\n";
    let out = compress_plain(raw);
    assert!(out.contains("E0308"), "{out}");
}

// ---------------------------------------------------------------------------------------------
// Languages beyond rs/ts/js/py/go
// ---------------------------------------------------------------------------------------------

/// `(container, name)` pairs of every symbol, e.g. `Foo.bar`, `baz` for top level.
fn names(lang: Lang, src: &str) -> Vec<String> {
    symbols(lang, src).iter().map(|s| qualified(s).replace("::", ".")).collect()
}

fn assert_has(lang: Lang, src: &str, expected: &[&str]) {
    let got = names(lang, src);
    for e in expected {
        assert!(got.iter().any(|g| g == e), "{lang:?}: missing `{e}` in {got:?}");
    }
}

#[test]
fn extensions_map_to_languages() {
    use super::symbols::lang_for;
    for (file, lang) in [
        ("A.cs", Lang::CSharp),
        ("A.java", Lang::Java),
        ("a.c", Lang::C),
        ("a.cpp", Lang::Cpp),
        ("a.h", Lang::Cpp),
        ("a.hpp", Lang::Cpp),
        ("a.rb", Lang::Ruby),
        ("a.php", Lang::Php),
        ("a.kt", Lang::Kotlin),
        ("a.sh", Lang::Bash),
    ] {
        assert_eq!(lang_for(file), Some(lang), "{file}");
    }
}

#[test]
fn csharp_outline_includes_namespaces_members_and_attributes() {
    let src = "namespace App.Core;\n\n/// <summary>Doc</summary>\n[Serializable]\npublic class Foo : Bar\n{\n    public int X { get; set; }\n\n    [Fact]\n    public void M(int a)\n    {\n    }\n\n    public Foo() { }\n\n    enum E { A, B }\n}\n\nnamespace Other\n{\n    public struct S { public void N() { } }\n    public interface I { void Q(); }\n    public record R(int A);\n}\n";
    assert_has(
        Lang::CSharp,
        src,
        &["Foo", "Foo.X", "Foo.M", "Foo.Foo", "Foo.E", "Other", "Other.S", "S.N", "Other.I", "I.Q", "Other.R"],
    );
    let syms = symbols(Lang::CSharp, src);
    let foo = syms.iter().find(|s| s.name == "Foo" && s.container.is_none()).unwrap();
    assert_eq!(foo.start, 2, "doc comment and attribute belong to the class");
    let m = syms.iter().find(|s| s.name == "M").unwrap();
    assert_eq!(m.sig, "public void M(int a)", "attribute line is skipped in the signature");
}

#[test]
fn csharp_symbol_replace_keeps_the_file_valid() {
    let ws = tmp("cs-replace");
    std::fs::write(ws.join("A.cs"), "class A\n{\n    int F() { return 1; }\n}\n").unwrap();
    let r = symbol_op(&ws, "A.cs", "A.F", "replace", "    int F() { return 2; }", None).unwrap();
    assert!(r.contains("Replaced"), "{r}");
    assert!(std::fs::read_to_string(ws.join("A.cs")).unwrap().contains("return 2;"));
    let broken = symbol_op(&ws, "A.cs", "A.F", "replace", "    int F() { return 3;", None).unwrap();
    assert!(broken.to_lowercase().contains("syntax"), "syntax check must run for C#: {broken}");
}

#[test]
fn java_outline() {
    let src = "package a;\n\n/** Doc */\n@Entity\npublic class Foo {\n    @Override\n    public void m(int a) {}\n    Foo() {}\n    enum E { A, B; void x() {} }\n    interface I { void q(); }\n    record R(int a) {}\n}\n";
    assert_has(Lang::Java, src, &["Foo", "Foo.m", "Foo.Foo", "Foo.E", "E.x", "Foo.I", "I.q", "Foo.R"]);
    let syms = symbols(Lang::Java, src);
    assert_eq!(syms.iter().find(|s| s.name == "m").unwrap().sig, "public void m(int a) {}");
}

#[test]
fn c_outline() {
    let src = "#include <x.h>\n#define M(x) x\nstruct Foo { int a; };\nstruct Fwd;\ntypedef struct { int b; } Bar;\nenum E { A };\nstatic int *foo(int a) { return 0; }\nint proto(int);\n#ifdef X\nvoid g(void) {}\n#endif\n";
    let got = names(Lang::C, src);
    for e in ["M", "Foo", "Bar", "E", "foo", "g"] {
        assert!(got.iter().any(|g| g == e), "missing `{e}` in {got:?}");
    }
    assert!(!got.iter().any(|g| g == "Fwd" || g == "proto"), "forward declarations and prototypes are not symbols: {got:?}");
}

#[test]
fn cpp_outline() {
    let src = "namespace n { class Foo : public B { public: void m() {} Foo(); int x; }; template<typename T> class Tpl { void q() {} }; }\nvoid Foo::m() {}\ntemplate<typename T> T add(T a, T b) { return a; }\nextern \"C\" { void cf() {} }\nstruct S { void z() {} };\n";
    assert_has(Lang::Cpp, src, &["n", "n.Foo", "Foo.m", "n.Tpl", "Tpl.q", "add", "cf", "S", "S.z"]);
}

#[test]
fn ruby_outline() {
    let src = "# doc\nmodule M\n  class Foo < Bar\n    def a(x); end\n    def self.b; end\n  end\nend\ndef top; end\n";
    assert_has(Lang::Ruby, src, &["M", "M.Foo", "Foo.a", "Foo.b", "top"]);
}

#[test]
fn php_outline() {
    let src = "<?php\nnamespace A;\n/** doc */\nclass Foo extends B { public function m($a) {} }\ninterface I { function q(); }\ntrait T { function t() {} }\nenum E { case A; }\nfunction top() {}\n";
    assert_has(Lang::Php, src, &["Foo", "Foo.m", "I", "I.q", "T", "T.t", "E", "top"]);
}

#[test]
fn kotlin_outline() {
    let src = "package a\n\n/** doc */\nclass Foo(val x: Int) : Bar() {\n    fun m(a: Int): Int = a\n    val p = 1\n    companion object {\n        fun c() {\n        }\n    }\n}\n\nobject O {\n    fun o() {\n    }\n}\n\nfun top() {\n}\n\nval tv = 1\ntypealias TA = Int\n";
    assert_has(Lang::Kotlin, src, &["Foo", "Foo.m", "Foo.p", "Foo.Companion", "Companion.c", "O", "O.o", "top", "tv", "TA"]);
}

#[test]
fn bash_outline() {
    assert_has(Lang::Bash, "# doc\nfoo() { echo hi; }\nfunction bar { echo; }\n", &["foo", "bar"]);
}

#[test]
fn repo_map_lists_new_languages() {
    let ws = tmp("map-langs");
    std::fs::write(ws.join("Svc.cs"), "class Svc { void Run() { } }\n").unwrap();
    std::fs::write(ws.join("App.java"), "class App { void go() { } }\n").unwrap();
    let m = repo_map(&ws, None, None).unwrap();
    assert!(m.contains("Svc.cs") && m.contains("App.java"), "{m}");
}

#[test]
fn structural_search_works_in_csharp_and_java() {
    let ws = tmp("ast-cs");
    std::fs::write(ws.join("A.cs"), "class A { void F() { Console.WriteLine(1); } }\n").unwrap();
    let r = edit::ast(&ws, "Console.WriteLine($A)", Some("csharp"), None, None, false, None).unwrap();
    assert!(r.contains("A.cs"), "{r}");
}

#[test]
fn writes_auto_resolve_unique_paths_like_view() {
    let ws = tmp("resolve-writes");
    let dir = ws.join("frontend/src/components");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Pane.tsx"), "const a = 1;\nconst b = 2;\n").unwrap();
    let a1 = format!("1#{}", line_hash("const a = 1;"));
    // Monorepo-relative path (as typed from `frontend/src`) resolves for edit, with a note.
    let r = hashline_edit(&ws, "components/Pane.tsx", "replace", &a1, None, "const a = 9;", None).unwrap();
    assert!(r.contains("resolved `components/Pane.tsx` -> `frontend/src/components/Pane.tsx`"), "{r}");
    // ... and for apply, edit batches and symbol reads.
    let p = "*** Begin Patch\n*** Update File: src/components/Pane.tsx\n@@ bottom\n+const c = 3;\n*** End Patch\n";
    let r = apply_patch(&ws, p, None, false).unwrap();
    assert!(r.contains("resolved"), "{r}");
    assert_eq!(std::fs::read_to_string(dir.join("Pane.tsx")).unwrap(), "const a = 9;\nconst b = 2;\nconst c = 3;\n");
    // Ambiguity is an error that lists the candidates, never a guess.
    std::fs::create_dir_all(ws.join("other")).unwrap();
    std::fs::write(ws.join("other/Pane.tsx"), "x\n").unwrap();
    let e = hashline_edit(&ws, "Pane.tsx", "replace", &a1, None, "y", None).unwrap_err();
    assert!(e.contains("Did you mean") && e.contains("other/Pane.tsx"), "{e}");
    // A patch naming one file twice via different spellings is rejected.
    let p2 = "*** Begin Patch\n*** Update File: frontend/src/components/Pane.tsx\n@@ top\n+// x\n*** Update File: src/components/Pane.tsx\n@@ bottom\n+// y\n*** End Patch\n";
    assert!(apply_patch(&ws, p2, None, false).unwrap_err().contains("appears twice"));
}

#[test]
fn new_files_land_next_to_existing_monorepo_folders() {
    let ws = tmp("resolve-new");
    std::fs::create_dir_all(ws.join("frontend/src/components/ui")).unwrap();
    let r = create(&ws, "components/ui/Empty.tsx", "export const E = 1;\n", false, None).unwrap();
    assert!(ws.join("frontend/src/components/ui/Empty.tsx").is_file(), "{r}");
    assert!(!ws.join("components").exists());
    let p = "*** Begin Patch\n*** Add File: src/components/ui/Row.tsx\n+export const R = 1;\n*** End Patch\n";
    apply_patch(&ws, p, None, false).unwrap();
    assert!(ws.join("frontend/src/components/ui/Row.tsx").is_file());
    // A genuinely new folder is still created where it was asked for.
    create(&ws, "newpkg/lib.rs", "fn a() {}\n", false, None).unwrap();
    assert!(ws.join("newpkg/lib.rs").is_file());
}

#[test]
fn edge_hunks_top_bottom_and_imports() {
    let ws = tmp("edges");
    std::fs::write(
        ws.join("a.ts"),
        "'use client';\nimport { a } from './a';\nimport {\n  b,\n} from './b';\n\nexport const x = a + b;\n",
    )
    .unwrap();
    std::fs::write(ws.join("b.rs"), "#!/usr/bin/env rust\n//! crate doc\nfn main() {}\n").unwrap();
    std::fs::write(ws.join("c.py"), "\"\"\"doc\"\"\"\nimport os\nfrom x import y\n\nprint(os)\n").unwrap();
    let p = "*** Begin Patch\n\
*** Update File: a.ts\n@@ after imports\n+import { c } from './c';\n+import { a } from './a';\n\
*** Update File: b.rs\n@@ top\n+use std::fmt;\n@@ bottom\n+fn tail() {}\n\
*** Update File: c.py\n@@ imports\n+import sys\n\
*** End Patch\n";
    let r = apply_patch(&ws, p, None, false).unwrap();
    assert!(r.contains("skipped 1 line(s) already present"), "{r}");
    assert_eq!(
        std::fs::read_to_string(ws.join("a.ts")).unwrap(),
        "'use client';\nimport { a } from './a';\nimport {\n  b,\n} from './b';\nimport { c } from './c';\n\nexport const x = a + b;\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("b.rs")).unwrap(),
        "#!/usr/bin/env rust\n//! crate doc\nuse std::fmt;\nfn main() {}\nfn tail() {}\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("c.py")).unwrap(),
        "\"\"\"doc\"\"\"\nimport os\nfrom x import y\nimport sys\n\nprint(os)\n"
    );
    // Re-adding only existing imports is a no-op; `edit` takes the same keywords.
    let again = "*** Begin Patch\n*** Update File: c.py\n@@ after imports\n+import sys\n*** End Patch\n";
    assert!(apply_patch(&ws, again, None, false).unwrap().contains("already present"));
    let r = run_op(&ws, "edit", &serde_json::json!({ "path": "c.py", "start": "bottom", "new_text": "print(1)" })).unwrap();
    assert!(r.contains("M c.py"), "{r}");
    assert!(std::fs::read_to_string(ws.join("c.py")).unwrap().ends_with("print(os)\nprint(1)\n"));
}

#[test]
fn syntax_warnings_show_the_offending_lines() {
    let ws = tmp("syntax-ctx");
    std::fs::write(ws.join("a.rs"), "fn a() {\n    let x = 1;\n}\n").unwrap();
    let a2 = format!("2#{}", line_hash("    let x = 1;"));
    let r = hashline_edit(&ws, "a.rs", "replace", &a2, None, "    let x = (1;", None).unwrap();
    assert!(r.contains("⚠ new syntax error at"), "{r}");
    assert!(r.lines().any(|l| l.starts_with("> ")), "offending line marked: {r}");
}

#[test]
fn check_runs_custom_commands_in_the_right_folder() {
    let ws = tmp("check-dir");
    std::fs::create_dir_all(ws.join("web")).unwrap();
    std::fs::write(ws.join("web/package.json"), "{}").unwrap();
    std::fs::write(ws.join("web/marker.txt"), "WEBMARK").unwrap();
    let list = if cfg!(windows) { "type marker.txt" } else { "cat marker.txt" };
    // Explicit `dir`, auto-resolved by name.
    let opts = check::CheckOpts { dir: Some("web".into()), ..Default::default() };
    let r = check::check(&ws, Some(list), 30, opts).unwrap();
    assert!(r.contains("WEBMARK") && r.contains("[web]"), "{r}");
    // Inferred: `npm ...` with package.json only in `web/`.
    assert_eq!(check::infer_dir(&ws, "npm test").as_deref(), Some("web/"));
    assert_eq!(check::infer_dir(&ws, "npm --prefix web test"), None);
    assert_eq!(check::infer_dir(&ws, "echo hi"), None);
}

#[test]
fn search_lists_lockfile_hits_last() {
    let ws = tmp("search-noise");
    std::fs::write(ws.join("a.rs"), "// needle\n").unwrap();
    std::fs::write(ws.join("package-lock.json"), "needle\nneedle\nneedle\nneedle\n").unwrap();
    let files_only = super::search::SearchOpts { files_only: true, ..Default::default() };
    let r = super::search::search(&ws, "needle", &files_only).unwrap();
    let (src, lock) = (r.find("a.rs").unwrap(), r.find("package-lock.json").unwrap());
    assert!(src < lock, "source hit must precede the lockfile even with fewer hits: {r}");
    // Naming the lockfile in scope opts out of the demotion.
    let scoped = super::search::SearchOpts { path: Some("package-lock.json".into()), ..Default::default() };
    assert!(super::search::search(&ws, "needle", &scoped).unwrap().contains("package-lock.json"));
}

#[test]
fn view_continuation_hint_is_a_copyable_spec() {
    let ws = tmp("view-hint");
    let body: String = (1..=800).map(|i| format!("line {i}\n")).collect();
    std::fs::write(ws.join("big.txt"), body).unwrap();
    let v = view(&ws, "big.txt", None, None).unwrap();
    assert!(v.contains("continue with big.txt:501..800"), "{v}");
    assert!(!v.contains("vx view"), "hint must work for both CLI and MCP callers: {v}");
    // The hinted spec round-trips through the same entry point.
    let next = view(&ws, "big.txt:501..800", None, None).unwrap();
    assert!(next.contains("501|") && next.contains("800|"), "{next}");
}

#[test]
fn bare_repo_map_has_directory_overview() {
    let ws = tmp("map-overview");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/a.rs"), RS).unwrap();
    std::fs::write(ws.join("b.rs"), "fn other() {}\n").unwrap();
    let m = repo_map(&ws, None, None).unwrap();
    assert!(m.starts_with("# 2 source files (") && m.contains("src 1"), "{m}");
    assert!(!repo_map(&ws, Some("baz"), None).unwrap().starts_with("# "));
}

#[test]
fn anchors_copied_from_any_tool_parse() {
    use super::doc::parse_anchor;
    for s in ["12#a4", "12#a4|let x = 1;", "> 12#a4|", "[12#a4", "12#a4]", "src/a.rs:12#a4"] {
        assert_eq!(parse_anchor(s).unwrap(), (12, "a4".to_string()), "{s}");
    }
    assert_eq!(parse_anchor("110#5E-    code").unwrap(), (110, "5e".to_string()));
    assert!(parse_anchor("12#abc").is_err());
    assert!(parse_anchor("0#a4").is_err());
    assert_eq!(super::doc::text_to_lines("110#5e-    x\n> 12#a4|y"), vec!["    x".to_string(), "y".to_string()]);
}

#[test]
fn edit_accepts_old_string_without_anchor() {
    let ws = tmp("edit-old");
    std::fs::write(ws.join("a.rs"), RS).unwrap();
    let a = json!({"path": "a.rs", "old_string": "x + 1", "new_string": "x + 9"});
    run_op(&ws, "edit", &a).unwrap();
    assert!(std::fs::read_to_string(ws.join("a.rs")).unwrap().contains("x + 9"));
}

#[test]
fn view_splits_inline_range_even_with_target() {
    let ws = tmp("view-inline");
    std::fs::write(ws.join("a.rs"), RS).unwrap();
    let v = view(&ws, "a.rs:5..7", Some("5..7"), None).unwrap();
    assert!(v.contains("lines 5..7"), "{v}");
}

#[test]
fn search_demotes_lockfiles_and_prose_below_source() {
    let ws = tmp("search-tier");
    std::fs::write(ws.join("a.rs"), "fn needle() {}\n").unwrap();
    std::fs::write(ws.join("Cargo.lock"), "needle\nneedle\n").unwrap();
    std::fs::write(ws.join("notes.txt"), "needle\n").unwrap();
    let out = search(&ws, "needle", &SearchOpts { limit: 80, ..Default::default() }).unwrap();
    let a = out.find("a.rs").unwrap();
    let t = out.find("notes.txt").unwrap();
    assert!(a < t, "{out}");
    assert!(out.contains("+2 hits in lockfiles/generated files: Cargo.lock"), "{out}");
    assert!(out.contains("#") && out.contains("fn needle"), "auto-context kept for source hits: {out}");
}

#[test]
fn locate_rejects_shifted_inner_closer_with_same_hash() {
    use super::doc::{locate, Doc};
    // An earlier edit grew the `if` block, so the stale end line (6) is now the inner `    }`.
    let doc = Doc::parse("fn foo() {\n    if a {\n        one();\n        two();\n        three();\n    }\n    bar();\n}\n");
    let s = (1, line_hash("fn foo() {"));
    let e = (6, line_hash("}"));
    assert_eq!(locate(&doc, "a.rs", &s, &e).unwrap(), (0, 7));
    // Unshifted: the exact match is still taken.
    let doc = Doc::parse("fn foo() {\n    if a {\n        one();\n    }\n    bar();\n}\n");
    assert_eq!(locate(&doc, "a.rs", &(1, line_hash("fn foo() {")), &(6, line_hash("}"))).unwrap(), (0, 5));
}

#[test]
fn malformed_prefixed_anchor_still_shows_live_lines() {
    use super::doc::{parse_anchor_in_doc, Doc};
    let doc = Doc::parse("a\nb\nc\n");
    for raw in ["src/a.rs:2#zz", "[2#zz", "> 2#zz", "2#zz"] {
        let err = parse_anchor_in_doc(&doc, "a.rs", raw).unwrap_err();
        assert!(err.contains("Current lines near 2"), "{raw}: {err}");
    }
}

#[test]
fn repo_map_skips_hidden_dirs() {
    let ws = tmp("map-hidden");
    std::fs::create_dir_all(ws.join(".github")).unwrap();
    std::fs::write(ws.join(".github/w.rs"), "fn hidden_one() {}\n").unwrap();
    std::fs::write(ws.join("a.rs"), "fn shown_one() {}\n").unwrap();
    let m = repo_map(&ws, None, None).unwrap();
    assert!(m.contains("shown_one") && !m.contains("hidden_one"), "{m}");
}

#[test]
fn simple_commands_split_without_a_shell() {
    use super::util::split_simple_command as split;
    assert_eq!(
        split(r#"cargo test -p foo --config 'build.rustflags=["-C", "x"]'"#).unwrap(),
        ["cargo", "test", "-p", "foo", "--config", r#"build.rustflags=["-C", "x"]"#]
    );
    assert_eq!(split(r#"npx tsc "src dir""#).unwrap(), ["npx", "tsc", "src dir"]);
    for shelly in ["a && b", "a | b", "echo $env:X", "echo \"$x\"", "a > out", "a; b", "ls *.rs", "a `b"] {
        assert!(split(shelly).is_none(), "{shelly}");
    }
}

#[test]
fn chain_operators_are_rewritten_for_windows_powershell() {
    use super::util::rewrite_chain_operators as rw;
    assert_eq!(rw("cargo fmt --check && cargo clippy"), "cargo fmt --check; if ($?) { cargo clippy }");
    assert_eq!(rw("a || b || c"), "a; if (-not $?) { b }; if (-not $?) { c }");
    assert_eq!(rw("echo 'a && b'"), "echo 'a && b'");
    assert_eq!(rw("a && b || c"), "a && b || c");
    assert_eq!(rw("cargo test"), "cargo test");
}

#[test]
fn long_checks_park_as_jobs_and_resume() {
    let ws = tmp("check-job");
    let slow = if cfg!(windows) { "Start-Sleep -Seconds 3; Write-Output done" } else { "sleep 3; echo done" };
    let opts = check::CheckOpts { wait: Some(1), ..Default::default() };
    let first = check::check(&ws, Some(slow), 60, opts).unwrap();
    assert!(first.contains('⏳') && first.contains("job chk-"), "{first}");
    assert!(!check::check_failed(&first));
    let id = first.split("job ").nth(1).unwrap().split(|c: char| !(c.is_alphanumeric() || c == '-')).next().unwrap().to_string();
    let polled = check::CheckOpts { job: Some(id.clone()), wait: Some(30), ..Default::default() };
    let done = check::check(&ws, None, 60, polled.clone()).unwrap();
    assert!(done.contains("ok ("), "{done}");
    assert!(check::check(&ws, None, 60, polled).is_err(), "a reported job is gone");
}

#[test]
fn capped_whole_file_view_outlines_the_rest() {
    let ws = tmp("view-tail");
    let mut src = String::new();
    for i in 0..800 {
        src.push_str(&format!("fn f{i}() {{}}\n"));
    }
    std::fs::write(ws.join("big.rs"), &src).unwrap();
    let out = view(&ws, "big.rs", None, None).unwrap();
    assert!(out.contains("more lines; continue with big.rs:"), "{out}");
    assert!(out.contains("-- outline of the rest --") && out.contains("fn f500") && out.contains("more symbols"), "{out}");
    assert!(out.len() < 18_000, "{}", out.len());
}

#[test]
fn old_text_edit_returns_fresh_anchors() {
    let ws = tmp("edit-oldtext");
    std::fs::write(ws.join("a.rs"), "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();
    let r = run_op(&ws, "edit", &json!({"path": "a.rs", "old_text": "fn b() {}", "new_text": "fn b2() {}"})).unwrap();
    assert!(r.contains("New anchor: 2#") && r.contains("fn b2() {}"), "{r}");
}

#[test]
fn csharp_top_level_program_and_manifests_show_in_map_and_outline() {
    let ws = tmp("cs-toplevel");
    std::fs::create_dir_all(ws.join("App")).unwrap();
    std::fs::write(
        ws.join("App/Program.cs"),
        "var builder = WebApplication.CreateBuilder(args);\nvar app = builder.Build();\napp.Run();\n\nstatic void Helper() { }\n",
    )
    .unwrap();
    std::fs::write(ws.join("App/Svc.cs"), "namespace Demo;\npublic class Svc { public event System.Action Changed; }\n").unwrap();
    std::fs::write(
        ws.join("App/App.csproj"),
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>\n  <ItemGroup><PackageReference Include=\"Serilog\" Version=\"3\" /><ProjectReference Include=\"../Lib/Lib.csproj\" /></ItemGroup>\n</Project>\n",
    )
    .unwrap();
    std::fs::write(ws.join("App/Main.xaml"), "<Window x:Class=\"Demo.MainWindow\"></Window>\n").unwrap();
    let outline = run_op(&ws, "outline", &json!({"path": "App/Program.cs"})).unwrap();
    assert!(outline.contains("<top-level statements>") && outline.contains("Helper"), "{outline}");
    let out = run_op(&ws, "outline", &json!({"path": "App/Svc.cs"})).unwrap();
    assert!(out.contains("Svc") && out.contains("Changed"), "{out}");
    let map = run_op(&ws, "map", &json!({})).unwrap();
    assert!(map.contains("Program.cs") && map.contains("<top-level>"), "{map}");
    assert!(!map.lines().any(|l| l.trim_end().ends_with(':')), "dangling colon: {map}");
    assert!(map.contains("App.csproj") && map.contains("Serilog") && map.contains("Lib"), "{map}");
    assert!(map.contains("Main.xaml") && map.contains("MainWindow"), "{map}");
}

#[test]
fn empty_map_names_the_scanned_root() {
    let ws = tmp("empty-map");
    let out = run_op(&ws, "map", &json!({})).unwrap();
    assert!(out.contains("No supported source files found in") && out.contains("empty-map"), "{out}");
}

#[test]
fn batched_view_and_outline_cover_every_file() {
    let ws = tmp("view-many");
    let big: String = (0..400).map(|i| format!("fn f{i}() {{ let _ = {i}; }}\n")).collect();
    std::fs::write(ws.join("big.rs"), &big).unwrap();
    std::fs::write(ws.join("b.rs"), "fn b() {}\n").unwrap();
    std::fs::write(ws.join("c.rs"), "fn c() {}\n").unwrap();
    let out = run_op(&ws, "view", &json!({"specs": ["big.rs", "b.rs", "c.rs"]})).unwrap();
    assert!(out.contains("# b.rs") && out.contains("# c.rs") && out.contains("fn c() {}"), "{out}");
    let o = run_op(&ws, "outline", &json!({"specs": ["b.rs", "c.rs"]})).unwrap();
    assert!(o.contains("# b.rs") && o.contains("# c.rs"), "{o}");
}

#[test]
fn crlf_trees_create_search_and_batch_with_a_bad_spec() {
    let ws = tmp("crlf-tree");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/a.ts"), "const a = 1;\r\nconst b = 2;\r\n").unwrap();

    // `create` follows the neighbours' CRLF, also in a fresh sub-folder (parent decides).
    let r = super::edit::create(&ws, "src/b.ts", "export const x = 1;\nexport const y = 2;\n", false, None).unwrap();
    assert!(r.contains("CRLF"), "{r}");
    assert_eq!(std::fs::read_to_string(ws.join("src/b.ts")).unwrap(), "export const x = 1;\r\nexport const y = 2;\r\n");
    super::edit::create(&ws, "src/new/c.ts", "const c = 3;\n", false, None).unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("src/new/c.ts")).unwrap(), "const c = 3;\r\n");
    // LF trees stay LF.
    std::fs::create_dir_all(ws.join("lf")).unwrap();
    std::fs::write(ws.join("lf/a.rs"), "fn a() {}\n").unwrap();
    super::edit::create(&ws, "lf/b.rs", "fn b() {}\n", false, None).unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("lf/b.rs")).unwrap(), "fn b() {}\n");

    // `$` matches at the end of CRLF lines.
    let out = search(&ws, r"= 2;$", &SearchOpts::default()).unwrap();
    assert!(out.contains("src/a.ts") && out.contains("const b = 2;"), "{out}");

    // A bad spec in a batch is reported inline; the good ones still show.
    let out = run_op(&ws, "view", &json!({"specs": ["src/a.ts:1..1", "nope.rs", "src/b.ts:Missing", "lf/a.rs"]})).unwrap();
    assert!(out.contains("const a = 1;") && out.contains("fn a() {}"), "{out}");
    assert!(out.contains("# nope.rs:") && out.contains("# src/b.ts:Missing:"), "{out}");
    let o = run_op(&ws, "outline", &json!({"specs": ["nope.rs", "lf/a.rs"]})).unwrap();
    assert!(o.contains("# nope.rs:") && o.contains("fn a()"), "{o}");
}

#[test]
fn edit_batch_mixes_selectors_across_files() {
    let ws = tmp("edit-batch-mixed");
    std::fs::write(ws.join("a.rs"), "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();
    std::fs::write(ws.join("b.rs"), "fn keep() {}\nfn gone() {}\n").unwrap();
    let r = run_op(
        &ws,
        "edit",
        &json!({"edits": [
            {"path": "a.rs", "old_text": "fn one() {}", "new_text": "fn uno() {}"},
            {"path": "a.rs", "symbol": "three", "new_text": "fn tres() {}"},
            {"path": "b.rs", "symbol": "gone", "op": "delete"},
        ]}),
    )
    .unwrap();
    assert!(!r.starts_with("Error"), "{r}");
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap().replace("\r\n", "\n"), "fn uno() {}\nfn two() {}\nfn tres() {}\n");
    assert_eq!(std::fs::read_to_string(ws.join("b.rs")).unwrap().replace("\r\n", "\n"), "fn keep() {}\n");
    let dup = run_op(&ws, "edit", &json!({"path": "a.rs", "edits": [{"old_text": "fn", "new_text": "x"}]}));
    assert!(dup.unwrap_err().contains("occurs"), "ambiguous old_text must be refused");
}

#[test]
fn apply_symbol_hunks_replace_insert_and_delete_by_name() {
    let ws = tmp("apply-symbol");
    std::fs::write(ws.join("a.rs"), "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();
    let patch = "*** Begin Patch\n*** Update File: a.rs\n@@ symbol a\n+fn a2() {}\n@@ after symbol b\n+fn b_next() {}\n@@ delete symbol c\n*** End Patch\n";
    let r = run_op(&ws, "apply", &json!({"patch": patch})).unwrap();
    assert!(!r.starts_with("Error"), "{r}");
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap().replace("\r\n", "\n"), "fn a2() {}\nfn b() {}\nfn b_next() {}\n");
}

#[test]
fn replace_rules_apply_in_one_pass_and_normalize_backrefs() {
    let ws = tmp("replace-rules");
    std::fs::write(ws.join("a.txt"), "alpha one\nbeta two\n").unwrap();
    std::fs::write(ws.join("b.txt"), "alpha again\n").unwrap();
    let r = run_op(
        &ws,
        "replace",
        &json!({"path": ".", "rules": [
            {"old": "alpha", "new": "ALPHA"},
            {"old": "^([A-Za-z]+) ([A-Za-z]+)$", "new": "\\2_$1_x", "regex": true},
        ]}),
    );
    let r = r.unwrap();
    assert!(r.contains("Replaced"), "{r}");
    let a = std::fs::read_to_string(ws.join("a.txt")).unwrap().replace("\r\n", "\n");
    assert_eq!(a, "one_ALPHA_x\ntwo_beta_x\n");
    let b = std::fs::read_to_string(ws.join("b.txt")).unwrap().replace("\r\n", "\n");
    assert_eq!(b, "again_ALPHA_x\n");
}

fn read(ws: &std::path::Path, f: &str) -> String {
    std::fs::read_to_string(ws.join(f)).unwrap().replace("\r\n", "\n")
}

#[test]
fn edit_accepts_plain_line_numbers_and_inline_ops() {
    let ws = tmp("edit-plain");
    std::fs::write(ws.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    run_op(&ws, "edit", &json!({"path": "a.txt", "at": "2", "new_text": "TWO"})).unwrap();
    assert_eq!(read(&ws, "a.txt"), "one\nTWO\nthree\nfour\n");
    run_op(&ws, "edit", &json!({"path": "a.txt", "at": "after 1", "new_text": "1.5"})).unwrap();
    assert_eq!(read(&ws, "a.txt"), "one\n1.5\nTWO\nthree\nfour\n");
    run_op(&ws, "edit", &json!({"path": "a.txt", "at": "delete 2..3"})).unwrap();
    assert_eq!(read(&ws, "a.txt"), "one\nthree\nfour\n");
    // `N|text` checks the line (and finds it nearby when the number drifted).
    run_op(&ws, "edit", &json!({"path": "a.txt", "at": "3|four", "new_text": "4"})).unwrap();
    run_op(&ws, "edit", &json!({"path": "a.txt", "at": "1|three", "new_text": "3"})).unwrap();
    assert_eq!(read(&ws, "a.txt"), "one\n3\n4\n");
    let err = run_op(&ws, "edit", &json!({"path": "a.txt", "at": "2|nope", "new_text": "x"})).unwrap_err();
    assert!(err.contains("does not contain `nope`"), "{err}");
    assert!(run_op(&ws, "edit", &json!({"path": "a.txt", "at": "9", "new_text": "x"})).unwrap_err().contains("past the end"));
}

#[test]
fn edits_array_takes_at_plain_numbers_and_aliases() {
    let ws = tmp("edits-at");
    std::fs::write(ws.join("a.txt"), "a\nb\nc\nd\ne\n").unwrap();
    run_op(
        &ws,
        "edit",
        &json!({"file_path": "a.txt", "edits": [
            {"at": "delete 1"},
            {"at": "3", "new_string": "C"},
            {"at": "after 5", "new_text": "f"},
        ]}),
    )
    .unwrap();
    assert_eq!(read(&ws, "a.txt"), "b\nC\nd\ne\nf\n");
}

#[test]
fn edits_old_text_may_be_part_of_a_line_and_scoped() {
    let ws = tmp("edits-old");
    let src = "fn a() {\n    let n = x + 1;\n}\n\nfn b() {\n    let n = x + 1;\n    drop(n);\n}\n";
    std::fs::write(ws.join("a.rs"), src).unwrap();
    // Sub-line text, twice in the file: ambiguous unless scoped to one symbol.
    let amb = run_op(&ws, "edit", &json!({"path": "a.rs", "edits": [{"old_text": "x + 1", "new_text": "x + 2"}]})).unwrap_err();
    assert!(amb.contains("occurs 2 times") && amb.contains("2#") && amb.contains("6#"), "{amb}");
    run_op(&ws, "edit", &json!({"path": "a.rs", "edits": [{"symbol": "fn b", "old_text": "x + 1", "new_text": "x + 2"}]})).unwrap();
    assert_eq!(read(&ws, "a.rs"), src.replacen("x + 1", "x + 2", 2).replacen("x + 2", "x + 1", 1));
    // Same through the single-edit form: `symbol` + `old_text` narrows, it does not replace the symbol.
    run_op(&ws, "edit", &json!({"path": "a.rs", "symbol": "fn a", "old_text": "x + 1", "new_text": "x - 1"})).unwrap();
    assert!(read(&ws, "a.rs").starts_with("fn a() {\n    let n = x - 1;\n}\n"));
    // A whole line with its newline and an empty replacement removes the line.
    run_op(&ws, "edit", &json!({"path": "a.rs", "edits": [{"old_text": "    drop(n);\n", "new_text": ""}]})).unwrap();
    assert!(!read(&ws, "a.rs").contains("drop(n)") && read(&ws, "a.rs").ends_with("x + 2;\n}\n"), "{}", read(&ws, "a.rs"));
}

#[test]
fn edits_name_overlapping_and_dependent_entries() {
    let ws = tmp("edits-overlap");
    std::fs::write(ws.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let err = run_op(
        &ws,
        "edit",
        &json!({"path": "a.txt", "edits": [{"old_text": "two", "new_text": "TWO"}, {"old_text": "TWO", "new_text": "2"}]}),
    )
    .unwrap_err();
    assert!(err.contains("edits[2]") && err.contains("edits[1]"), "{err}");
    let err = run_op(&ws, "edit", &json!({"path": "a.txt", "edits": [{"at": "1..2", "new_text": "x"}, {"at": "2..3", "new_text": "y"}]})).unwrap_err();
    assert!(err.contains("edits[1] and edits[2] overlap"), "{err}");
    assert_eq!(read(&ws, "a.txt"), "one\ntwo\nthree\n");
}

#[test]
fn edit_patch_param_is_prefix_free_with_plain_lines() {
    let ws = tmp("edit-patch");
    std::fs::write(ws.join("a.rs"), "fn a() {\n    1\n}\nfn b() {\n    2\n}\nfn c() {}\n").unwrap();
    run_op(&ws, "edit", &json!({"path": "a.rs", "patch": "@@ delete 7\n@@ 4..6\nfn b() {\n    20\n}\n@@ 2\n    10"})).unwrap();
    assert_eq!(read(&ws, "a.rs"), "fn a() {\n    10\n}\nfn b() {\n    20\n}\n");
    // Mixing `+` lines with bare lines is still refused.
    let err = run_op(&ws, "edit", &json!({"path": "a.rs", "patch": "@@ 2\n+x\ny"})).unwrap_err();
    assert!(err.contains("takes only `+` lines"), "{err}");
}

#[test]
fn symbol_replace_keeps_doc_comment_unless_restated() {
    let ws = tmp("sym-doc");
    std::fs::write(ws.join("a.rs"), RS).unwrap();
    let r = run_op(&ws, "edit", &json!({"path": "a.rs", "symbol": "fn foo", "new_text": "fn foo(x: i32) -> i32 {\n    x + 2\n}"})).unwrap();
    assert!(r.contains("Kept 2 leading"), "{r}");
    let t = read(&ws, "a.rs");
    assert!(t.contains("/// Doc for foo\n#[inline]\nfn foo(x: i32) -> i32 {\n    x + 2\n}"), "{t}");
    // Restating a doc comment replaces the old one.
    run_op(&ws, "edit", &json!({"path": "a.rs", "symbol": "fn foo", "new_text": "/// New doc\nfn foo(x: i32) -> i32 {\n    x\n}"})).unwrap();
    let t = read(&ws, "a.rs");
    assert!(t.contains("/// New doc\nfn foo") && !t.contains("Doc for foo") && !t.contains("#[inline]"), "{t}");
}

#[test]
fn indentation_tolerant_match_does_not_double_indent_a_mid_line_copy() {
    let ws = tmp("indent-mid");
    std::fs::write(ws.join("a.rs"), "fn f() {\n    let x = 1;\n    let y = 2;\n}\n").unwrap();
    // `old` starts mid-line (no leading spaces on line 1) but the rest carries the real indentation.
    let patch = "*** Update File: a.rs\n@@\n-let x = 1;\n-    let y = 2;\n+let x = 10;\n+    let y = 20;\n";
    apply_patch(&ws, patch, None, false).unwrap();
    assert_eq!(read(&ws, "a.rs"), "fn f() {\n    let x = 10;\n    let y = 20;\n}\n");
}

#[test]
fn passing_check_shows_program_output_when_asked() {
    assert!(super::check::wants_output_for_test("cargo test -- --nocapture"));
    assert!(!super::check::wants_output_for_test("cargo test"));
}

/// Stale single-line anchors after K real edits: the edit journal against plain hash relocation.
/// Run: cargo test measure_stale_anchor_resolution -- --ignored --nocapture
#[test]
#[ignore]
fn measure_stale_anchor_resolution() {
    use super::doc::{locate, Doc};
    use super::journal::locate_at;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    let mut stack = vec![root];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                files.push(p);
            }
        }
    }
    files.sort();
    let ws = tmp("measure");
    // (method, K, kind) -> [correct, error, wrong]
    let mut stats: std::collections::BTreeMap<(&str, usize, &str), [usize; 3]> = Default::default();
    let mut seed = 12345u64;
    let mut rnd = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    let mut trial = 0;
    let mut shown_wrong = 0;
    for f in files.iter().filter(|f| std::fs::metadata(f).map(|m| m.len() < 60_000).unwrap_or(false)) {
        for k_edits in [1usize, 3, 6, 12] {
            trial += 1;
            let name = format!("t{trial}.rs");
            let text = std::fs::read_to_string(f).unwrap();
            std::fs::write(ws.join(&name), &text).unwrap();
            let doc0 = Doc::parse(&text);
            let n0 = doc0.lines.len();
            if n0 < 30 {
                continue;
            }
            // The agent reads the whole file first (in chunks, as the view cap requires).
            for s in (1..=n0).step_by(250) {
                run_op(&ws, "view", &json!({"path": name, "target": format!("{s}..{}", (s + 249).min(n0))})).unwrap();
            }
            // Original row -> current row (None once an edit replaced or removed it).
            let mut map: Vec<Option<usize>> = (0..n0).map(Some).collect();
            // Every edit's (at, removed, added) and the anchors its output printed (version after it).
            let mut applied: Vec<(usize, usize, usize)> = Vec::new();
            let mut printed: Vec<Vec<(usize, String)>> = Vec::new();
            for k in 0..k_edits {
                let cur = Doc::parse(&std::fs::read_to_string(ws.join(&name)).unwrap());
                let r = rnd() % cur.lines.len();
                // An agent only holds anchors a tool printed: view the row first, as it would.
                let shown = run_op(&ws, "view", &json!({"path": name, "target": format!("{}..{}", r + 1, r + 1)})).unwrap();
                let anchor = lazy_re!(r"(\d+#[0-9a-f]{2})\|").captures(&shown).unwrap()[1].to_string();
                let (op, body, at, removed, added) = match k % 3 {
                    0 => ("insert_after", format!("// ins {trial} {k} a\n// ins {trial} {k} b\n// ins {trial} {k} c"), r + 1, 0, 3),
                    1 => ("delete", String::new(), r, 1, 0),
                    _ => ("replace", format!("// rep {trial} {k} a\n// rep {trial} {k} b"), r, 1, 2),
                };
                // Through `run_op`, as the MCP server does, so printed anchors are noted.
                let Ok(out) = run_op(&ws, "edit", &json!({"path": name, "start": anchor, "op": op, "new_text": body})) else {
                    continue;
                };
                applied.push((at, removed, added));
                printed.push(
                    lazy_re!(r"(?m)^(\d+)#([0-9a-f]{2})\|")
                        .captures_iter(&out)
                        .map(|c| (c[1].parse().unwrap(), c[2].to_string()))
                        .collect(),
                );
                for m in map.iter_mut().flatten() {
                    if *m >= at + removed {
                        *m = *m + added - removed;
                    } else if *m >= at && removed > 0 {
                        *m = usize::MAX;
                    }
                }
                for m in map.iter_mut() {
                    if *m == Some(usize::MAX) {
                        *m = None;
                    }
                }
            }
            let cur = Doc::parse(&std::fs::read_to_string(ws.join(&name)).unwrap());
            let full = ws.join(&name);
            // Anchors printed by edit j's own output, used after the edits that came later.
            for (j, toks) in printed.iter().enumerate() {
                for (n, h) in toks {
                    let mut row = Some(n - 1);
                    for &(at, removed, added) in &applied[j + 1..] {
                        row = row.and_then(|p| {
                            if p < at {
                                Some(p)
                            } else if p < at + removed {
                                None
                            } else {
                                Some(p + added - removed)
                            }
                        });
                    }
                    let Some(want) = row else { continue };
                    let a = (*n, h.clone());
                    for (method, res) in [
                        ("window", locate(&cur, &name, &a, &a)),
                        ("journal", locate_at(&full, &cur, &name, &a, &a, None)),
                    ] {
                        let slot = stats.entry((method, k_edits, "printed")).or_default();
                        match res {
                            Ok((r, _)) if r == want => slot[0] += 1,
                            Ok((r, _)) => {
                                slot[2] += 1;
                                if method == "journal" {
                                    println!(
                                        "WRONG(printed) {name} k={k_edits} printed by edit {j} as {n}#{h}: want row {} {:?} got row {} {:?}",
                                        want + 1,
                                        cur.lines[want],
                                        r + 1,
                                        cur.lines[r]
                                    );
                                }
                            }
                            Err(_) => slot[1] += 1,
                        }
                    }
                }
            }
            for i in 0..n0 {
                let Some(want) = map[i] else { continue };
                if doc0.lines[i].trim().is_empty() {
                    continue;
                }
                let kind = if doc0.lines[i].trim().len() <= 2 { "trivial" } else { "real" };
                let a = (i + 1, line_hash(&doc0.lines[i]));
                for (method, res) in [
                    ("window", locate(&cur, &name, &a, &a)),
                    ("journal", locate_at(&full, &cur, &name, &a, &a, None)),
                    ("journal+text", locate_at(&full, &cur, &name, &a, &a, Some(doc0.lines[i].trim()))),
                ] {
                    let slot = stats.entry((method, k_edits, kind)).or_default();
                    match res {
                        Ok((r, _)) if r == want => slot[0] += 1,
                        Ok((r, _)) => {
                            slot[2] += 1;
                            if method == "journal" && shown_wrong < 8 {
                                shown_wrong += 1;
                                println!(
                                    "WRONG {name} k={k_edits} orig row {} want {} got {r}\n  orig: {:?}\n  want: {:?}\n  got:  {:?}",
                                    i + 1,
                                    want + 1,
                                    doc0.lines[i],
                                    cur.lines[want],
                                    cur.lines[r]
                                );
                            }
                        }
                        Err(_) => slot[1] += 1,
                    }
                }
                // A 3-line range whose rows all survived: the usual shape of a real edit.
                if i + 2 < n0 && map[i + 2] == Some(want + 2) && !doc0.lines[i + 2].trim().is_empty() {
                    let e = (i + 3, line_hash(&doc0.lines[i + 2]));
                    for (method, res) in [
                        ("window", locate(&cur, &name, &a, &e)),
                        ("journal", locate_at(&full, &cur, &name, &a, &e, None)),
                    ] {
                        let slot = stats.entry((method, k_edits, "range3")).or_default();
                        match res {
                            Ok((r, r2)) if r == want && r2 == want + 2 => slot[0] += 1,
                            Ok(_) => slot[2] += 1,
                            Err(_) => slot[1] += 1,
                        }
                    }
                }
            }
        }
    }
    for ((method, k, kind), [ok, err, wrong]) in &stats {
        let t = (ok + err + wrong) as f64;
        println!(
            "{method:8} edits={k:<2} {kind:8} correct {:6.2}%  error {:6.2}%  WRONG {:6.2}%  (n={})",
            *ok as f64 / t * 100.0,
            *err as f64 / t * 100.0,
            *wrong as f64 / t * 100.0,
            t as usize
        );
    }
}

fn row_of(text: &str, needle: &str) -> usize {
    text.lines().position(|l| l.contains(needle)).unwrap() + 1
}

#[test]
fn stale_anchors_follow_earlier_edits_exactly() {
    let ws = tmp("journal");
    // Many identical closers: hash-only relocation cannot tell them apart.
    let mut src = String::new();
    for i in 0..12 {
        src.push_str(&format!("fn f{i}() {{\n    if x {{\n        y({i});\n    }}\n}}\n"));
    }
    std::fs::write(ws.join("a.rs"), &src).unwrap();
    // Anchors printed before any edit: the `}` closing f7's `if`, and f9's call line.
    let v0 = view_with_opts(&ws, "a.rs", None, None, ViewOpts { hashes: true, ..Default::default() }).unwrap();
    let anchor = |needle_row: usize| {
        let l = v0.lines().find(|l| l.starts_with(&format!("{needle_row}#"))).unwrap();
        l.split('|').next().unwrap().to_string()
    };
    let (close7, call9) = (anchor(7 * 5 + 4), anchor(9 * 5 + 3));
    // Two edits above shift both anchors by different amounts.
    run_op(&ws, "edit", &json!({"path": "a.rs", "old_text": "fn f0() {", "new_text": "// a\n// b\n// c\nfn f0() {"})).unwrap();
    run_op(&ws, "edit", &json!({"path": "a.rs", "old_text": "// c\n", "new_text": ""})).unwrap();
    // Stale `}` anchor still lands on f7's closing brace, not on any of the other `    }` lines.
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": close7, "new_text": "    } // end-if-7"})).unwrap();
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": call9, "new_text": "        y(nine);"})).unwrap();
    let t = read(&ws, "a.rs");
    assert_eq!(t.matches("end-if-7").count(), 1);
    assert_eq!(row_of(&t, "end-if-7"), row_of(&t, "fn f7() {") + 3, "{t}");
    assert_eq!(row_of(&t, "y(nine)"), row_of(&t, "fn f9() {") + 2, "{t}");
    assert!(!t.contains("y(9)"));
}

#[test]
fn journal_is_dropped_when_the_file_changes_behind_its_back() {
    let ws = tmp("journal-ext");
    std::fs::write(ws.join("a.txt"), "a\nb\nc\nd\ne\nf\n").unwrap();
    let v0 = view_with_opts(&ws, "a.txt", None, None, ViewOpts { hashes: true, ..Default::default() }).unwrap();
    let e5 = v0.lines().nth(5).unwrap().split('|').next().unwrap().to_string(); // header + a b c d e
    run_op(&ws, "edit", &json!({"path": "a.txt", "old_text": "a\n", "new_text": "a\nA\n"})).unwrap();
    // Someone else rewrites the file: the recorded shifts no longer describe it.
    std::fs::write(ws.join("a.txt"), "x\ny\na\nA\nb\nc\nd\ne\nf\n").unwrap();
    // Plain relocation still finds the (unique) `e` line.
    run_op(&ws, "edit", &json!({"path": "a.txt", "at": e5, "new_text": "E"})).unwrap();
    assert_eq!(read(&ws, "a.txt"), "x\ny\na\nA\nb\nc\nd\nE\nf\n");
}

#[test]
fn diff_splices_track_far_apart_changes() {
    use super::journal::diff_splices;
    let old: Vec<String> = (0..2000).map(|i| format!("line {i}")).collect();
    let mut new = old.clone();
    new.insert(10, "added".into());
    new.drain(1500..1502);
    new[1700] = "changed".into();
    let sp = diff_splices(&old, &new);
    // Rows are those of the old text: 2 rows gone at old 1499..1501, old row 1701 rewritten.
    assert_eq!(sp, vec![(10, 0, 1), (1499, 2, 0), (1701, 1, 1)]);
}

#[test]
fn display_history_picks_between_versions_and_never_guesses() {
    let ws = tmp("journal-display");
    let mut src = String::new();
    for i in 0..6 {
        src.push_str(&format!("fn f{i}() {{\n    g({i});\n}}\n"));
    }
    std::fs::write(ws.join("a.rs"), &src).unwrap();
    let anchor_of = |out: &str, row: usize| -> String {
        out.lines().find(|l| l.starts_with(&format!("{row}#"))).unwrap().split('|').next().unwrap().to_string()
    };
    // f4's closing brace is row 15. Read the file, then add two lines at the top.
    let v0 = run_op(&ws, "view", &json!({"path": "a.rs", "hashes": true})).unwrap();
    let close_f4 = anchor_of(&v0, 15);
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": "top", "new_text": "// one\n// two"})).unwrap();
    // The edit printed only rows near the top, so row 15 was shown at version 0 alone: unambiguous
    // even though the unshifted row 15 (`}` of f4's body after the shift is row 17) also hashes alike.
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": close_f4, "new_text": "} // f4"})).unwrap();
    let t = read(&ws, "a.rs");
    assert_eq!(row_of(&t, "} // f4"), row_of(&t, "g(4);") + 1, "{t}");

    // Show the whole file again after another shift: the same token now has two displayed meanings.
    let v1 = run_op(&ws, "view", &json!({"path": "a.rs", "hashes": true})).unwrap();
    let stale = anchor_of(&v1, 12);
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": "top", "new_text": "// three"})).unwrap();
    run_op(&ws, "view", &json!({"path": "a.rs", "hashes": true})).unwrap();
    let before = read(&ws, "a.rs");
    match run_op(&ws, "edit", &json!({"path": "a.rs", "at": stale, "new_text": "}"})) {
        // Either the one displayed meaning won, or it refused and listed the candidates: never a silent guess.
        Ok(_) => assert_ne!(read(&ws, "a.rs"), before),
        Err(e) => {
            assert!(e.contains("which one did you mean"), "{e}");
            assert_eq!(read(&ws, "a.rs"), before);
        }
    }
}

#[test]
fn foreign_writes_are_diffed_into_the_journal() {
    let ws = tmp("journal-foreign");
    let mut src = String::new();
    for i in 0..30 {
        src.push_str(&format!("let v{i} = 1;\n}}\n"));
    }
    std::fs::write(ws.join("a.rs"), &src).unwrap();
    let v0 = run_op(&ws, "view", &json!({"path": "a.rs", "hashes": true})).unwrap();
    let a = |row: usize| v0.lines().find(|l| l.starts_with(&format!("{row}#"))).unwrap().split('|').next().unwrap().to_string();
    let target = a(42); // the `}` after `let v20`
    // An editor prepends 3 lines and the journal never sees it.
    std::fs::write(ws.join("a.rs"), format!("// x\n// y\n// z\n{src}")).unwrap();
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": target, "new_text": "} // here"})).unwrap();
    let t = read(&ws, "a.rs");
    assert_eq!(row_of(&t, "} // here"), row_of(&t, "let v20 = 1;") + 1, "{t}");
}

#[test]
fn anchor_snippet_is_read_from_a_copied_view_line() {
    use super::doc::anchor_snippet;
    assert_eq!(anchor_snippet("12#ab|    let x = 1;"), Some("let x = 1;"));
    assert_eq!(anchor_snippet("src/a.rs:12#ab|fn main() {"), Some("fn main() {"));
    assert_eq!(anchor_snippet("12#ab"), None);
    assert_eq!(anchor_snippet("12#ab|   "), None);
    assert_eq!(anchor_snippet("12"), None);
}

/// One `vx` CLI command: a fresh process that loads the journal file, runs, saves, and exits
/// (its in-memory journal for `full` is gone afterwards).
fn cli_run(ws: &Path, jf: &Path, full: &Path, op: &str, a: Value) -> Result<String, String> {
    let r = super::run_op_persistent_at(ws, jf, op, &a);
    super::journal::forget(full);
    r
}

#[test]
fn stale_anchor_maps_through_edits_made_by_earlier_cli_runs() {
    use super::doc::line_hash;
    let ws = tmp("journal-cli");
    let jf = ws.join("journal.json");
    let full = ws.join("a.rs");
    // A decoy with the target's 1-byte hash but different text: after the shift it sits at the
    // target's old row, so a hash-only match there would edit the wrong line.
    let target = "    c_body();";
    let decoy = (0..10_000)
        .map(|i| format!("    b_body_{i}();"))
        .find(|s| line_hash(s) == line_hash(target))
        .unwrap();
    std::fs::write(&full, format!("fn a() {{\n}}\nfn b() {{\n{decoy}\n}}\n{target}\n")).unwrap();
    // Run 1 prints `6#hh|    c_body();`.
    let v = cli_run(&ws, &jf, &full, "view", json!({"path": "a.rs", "hashes": true})).unwrap();
    let anchor = v.lines().find(|l| l.starts_with("6#")).unwrap().to_string();
    assert!(anchor.ends_with(target), "{anchor}");
    // Run 2 adds two lines above it: row 6 now holds the decoy.
    cli_run(&ws, &jf, &full, "edit", json!({"path": "a.rs", "at": "top", "new_text": "// x\n// y"})).unwrap();
    // Run 3 uses the stale anchor as printed. The journal must map it to row 8. (Tests share one
    // in-memory journal and every printed `N#hh` marks rows as shown, so the copied line text is
    // what tells the candidates apart when other tests run in parallel.)
    cli_run(&ws, &jf, &full, "edit", json!({"path": "a.rs", "at": anchor, "new_text": "    c_body(); // edited"})).unwrap();
    assert_eq!(
        read(&ws, "a.rs"),
        format!("// x\n// y\nfn a() {{\n}}\nfn b() {{\n{decoy}\n}}\n    c_body(); // edited\n")
    );
}

#[test]
fn parallel_cli_runs_keep_each_others_journal_entries() {
    let ws = tmp("journal-cli-merge");
    let (x, y) = (ws.join("x.txt"), ws.join("y.txt"));
    std::fs::write(&x, "1\n2\n3\n").unwrap();
    std::fs::write(&y, "a\nb\nc\n").unwrap();
    let (jf, jf_other) = (ws.join("journal.json"), ws.join("other.json"));
    // Run A edits x and saves its journal (to a side file for now).
    cli_run(&ws, &jf_other, &x, "edit", json!({"path": "x.txt", "old_text": "1\n", "new_text": "0\n1\n"})).unwrap();
    // Run B starts before A finished: it loads an empty journal and edits y...
    super::journal::load_persisted(&jf);
    super::run_op(&ws, "edit", &json!({"path": "y.txt", "old_text": "a\n", "new_text": "_\na\n"})).unwrap();
    // ...A's save lands meanwhile, then B saves.
    std::fs::copy(&jf_other, &jf).unwrap();
    super::journal::save_persisted(&jf);
    super::journal::forget(&y);
    let saved: Value = serde_json::from_slice(&std::fs::read(&jf).unwrap()).unwrap();
    let keys: Vec<String> = saved["entries"].as_object().unwrap().keys().cloned().collect();
    let has = |p: &Path| keys.iter().any(|k| k.ends_with(&p.file_name().unwrap().to_string_lossy().to_lowercase()[..]));
    assert!(has(&x) && has(&y), "both runs' entries survive: {keys:?}");
}

#[test]
fn corrupt_or_foreign_journal_file_is_ignored() {
    let ws = tmp("journal-cli-corrupt");
    let jf = ws.join("journal.json");
    let full = ws.join("a.txt");
    std::fs::write(&full, "a\nb\n").unwrap();
    std::fs::write(&jf, b"{ not json").unwrap();
    cli_run(&ws, &jf, &full, "edit", json!({"path": "a.txt", "old_text": "b", "new_text": "B"})).unwrap();
    assert_eq!(read(&ws, "a.txt"), "a\nB\n");
    // The broken file was replaced by a valid one.
    let saved: Value = serde_json::from_slice(&std::fs::read(&jf).unwrap()).unwrap();
    assert_eq!(saved["version"], 1);
}

#[test]
fn implicit_hashlines_and_plain_line_relocation_work_without_hashes() {
    let ws = tmp("implicit-hl");
    let mut src = String::new();
    for i in 0..8 {
        src.push_str(&format!("fn f{i}() {{\n    work({i});\n}}\n"));
    }
    std::fs::write(ws.join("a.rs"), &src).unwrap();
    // Default view prints `@r0` header and `N|code` (no `#hh` token tax).
    let v0 = run_op(&ws, "view", &json!({"path": "a.rs"})).unwrap();
    assert!(v0.starts_with("# a.rs @r0 "), "{v0}");
    assert!(v0.contains("17|    work(5);") && !v0.contains("17#"), "{v0}");

    // Add 3 lines at the top -> shifts everything below by +3.
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": "top", "new_text": "// 1\n// 2\n// 3"})).unwrap();

    // Plain line number `17` from @r0 auto-relocates to line 20 (`work(5)`), verifying hash!
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": "17", "new_text": "    work(55);"})).unwrap();
    let after = read(&ws, "a.rs");
    assert!(after.contains("fn f5() {\n    work(55);\n}"), "{after}");

    // Explicit revision pin `20@r0` (was `work(6)` at line 20 in @r0) relocates to line 23!
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": "20@r0", "new_text": "    work(66);"})).unwrap();
    let after2 = read(&ws, "a.rs");
    assert!(after2.contains("fn f6() {\n    work(66);\n}"), "{after2}");

    // Editing a line already deleted since @r0 is rejected cleanly instead of editing the wrong line.
    run_op(&ws, "edit", &json!({"path": "a.rs", "at": "delete 14@r0"})).unwrap();
    let err = run_op(&ws, "edit", &json!({"path": "a.rs", "at": "14@r0", "new_text": "oops"})).unwrap_err();
    assert!(err.contains("modified or deleted"), "{err}");
}

#[test]
fn prefix_free_hunks_handle_plus_and_minus_operators() {
    let ws = tmp("prefix-free-ops");
    std::fs::write(ws.join("a.js"), "const s = \"a\";\nlet i = 0;\n").unwrap();
    let patch = "*** Update File: a.js\n@@ 1..2\nconst s = \"hello\"\n+ \" world\";\n++i;\n";
    apply_patch(&ws, patch, None, false).unwrap();
    assert_eq!(read(&ws, "a.js"), "const s = \"hello\"\n+ \" world\";\n++i;\n");

    std::fs::write(ws.join("notes.md"), "# Title\nold\n").unwrap();
    let md_patch = "*** Update File: notes.md\n@@ 1..2\n# Title\n+ item a\n- item b\n";
    apply_patch(&ws, md_patch, None, false).unwrap();
    assert_eq!(read(&ws, "notes.md"), "# Title\n+ item a\n- item b\n");
}

#[test]
fn patch_staging_fix_drop_and_partial_apply() {
    let ws = tmp("patch-staging");
    std::fs::write(ws.join("a.rs"), "let a = 1;\nlet b = 2;\n").unwrap();
    std::fs::write(ws.join("b.rs"), "let x = 10;\nlet y = 20;\n").unwrap();
    let bad = "*** Begin Patch\n*** Update File: a.rs\n@@ 1\n+let a = 100;\n*** Update File: b.rs\n@@ 2#ff\n+let y = 200;\n*** End Patch\n";
    let err = run_op(&ws, "apply", &json!({"patch": bad})).unwrap_err();
    assert!(err.contains("nothing was written") && err.contains("patch_id"), "{err}");
    // Nothing written atomically.
    assert_eq!(read(&ws, "a.rs"), "let a = 1;\nlet b = 2;\n");

    // Extract staged patch_id and fix ONLY hunk #2!
    let pid = err.split("patch_id \"").nth(1).unwrap().split('"').next().unwrap().to_string();
    let ok = run_op(&ws, "apply", &json!({"patch_id": pid, "fix": {"2": "@@ 2\n+let y = 200;"}})).unwrap();
    assert!(ok.contains("Applied patch: 2 file(s)"), "{ok}");
    assert_eq!(read(&ws, "a.rs"), "let a = 100;\nlet b = 2;\n");
    assert_eq!(read(&ws, "b.rs"), "let x = 10;\nlet y = 200;\n");

    // Partial mode applies valid hunks immediately and stages the failed hunk.
    let bad2 = "*** Begin Patch\n*** Update File: a.rs\n@@ 2\n+let b = 222;\n*** Update File: b.rs\n@@ 1#00\n+let x = 999;\n*** End Patch\n";
    let part = run_op(&ws, "apply", &json!({"patch": bad2, "partial": true})).unwrap();
    assert!(part.contains("Applied patch: 1 file(s)") && part.contains("staged as patch_id"), "{part}");
    assert_eq!(read(&ws, "a.rs"), "let a = 100;\nlet b = 222;\n");
    assert_eq!(read(&ws, "b.rs"), "let x = 10;\nlet y = 200;\n");

    // edit_batch reports ALL failed entries in a single call (no fail-fast on edits[1]).
    let batch_err = run_op(
        &ws,
        "edit",
        &json!({"path": "a.rs", "edits": [
            {"old_text": "nonexistent_one", "new_text": "x"},
            {"old_text": "nonexistent_two", "new_text": "y"}
        ]}),
    )
    .unwrap_err();
    assert!(batch_err.contains("edits[1]") && batch_err.contains("edits[2]"), "{batch_err}");
}

#[test]
fn view_fold_enclosing_line_and_batch_modifiers() {
    let ws = tmp("view-fold");
    let src = "use std::io;\n\nstruct Cfg {\n    port: u16,\n}\n\nfn long_fn(c: &Cfg) -> u16 {\n    let a = c.port;\n    let b = a + 1;\n    let d = b + 2;\n    let e = d + 3;\n    e\n}\n\nfn small() -> i32 { 1 }\n";
    std::fs::write(ws.join("srv.rs"), src).unwrap();

    // `fold: true` collapses multi-line function body while keeping struct & signature intact.
    let folded = run_op(&ws, "view", &json!({"path": "srv.rs", "fold": true})).unwrap();
    assert!(folded.contains("struct Cfg") && folded.contains("port: u16"), "{folded}");
    assert!(folded.contains("fn long_fn") && folded.contains("… } // lines 7..13 (7 lines)"), "{folded}");
    assert!(!folded.contains("let b = a + 1;"), "{folded}");

    // `@10` expands to enclosing symbol `long_fn` (lines 7..13).
    let enc = run_op(&ws, "view", &json!({"path": "srv.rs", "target": "@10"})).unwrap();
    assert!(enc.contains("long_fn lines 7..13") && enc.contains("let d = b + 2;"), "{enc}");

    // Batch `specs` supports `?outline` and `?fold`.
    let batch = run_op(&ws, "view", &json!({"specs": ["srv.rs?outline", "srv.rs?fold"]})).unwrap();
    assert!(batch.contains("struct Cfg") && batch.contains("lines 7..13 (7 lines)"), "{batch}");
}

#[test]
fn search_multi_query_grouped_flat_and_gitignore() {
    let ws = tmp("search-multi");
    std::fs::write(ws.join(".gitignore"), "ignored_dir/\n").unwrap();
    std::fs::create_dir_all(ws.join("ignored_dir")).unwrap();
    std::fs::write(ws.join("ignored_dir/secret.rs"), "fn alpha_hit() {}\n").unwrap();
    std::fs::write(ws.join("a.rs"), "fn alpha_hit() {}\nfn beta_hit() {}\n").unwrap();

    // Built-in file collector respects `.gitignore`.
    let (hits, _) = builtin_search(&ws, "alpha_hit", &[], &[], &SearchOpts::default()).unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].0, "a.rs");

    // Parallel multi-query search returns both sections in one call.
    let multi = run_op(&ws, "search", &json!({"queries": ["alpha_hit", "beta_hit"]})).unwrap();
    assert!(multi.contains("=== query: alpha_hit ===") && multi.contains("=== query: beta_hit ==="), "{multi}");
    assert!(multi.contains("fn alpha_hit()") && multi.contains("fn beta_hit()"), "{multi}");
}

#[test]
fn transactional_undo_rolls_back_multi_file_ops_and_guards_external_edits() {
    let ws = tmp("undo-tx");
    std::fs::write(ws.join("a.rs"), "let a = 1;\n").unwrap();
    std::fs::write(ws.join("b.rs"), "let b = 2;\n").unwrap();

    // Multi-file apply + create.
    let patch = "*** Begin Patch\n*** Update File: a.rs\n@@ 1\n+let a = 10;\n*** Update File: b.rs\n@@ 1\n+let b = 20;\n*** Add File: c.rs\n+let c = 30;\n*** End Patch\n";
    run_op(&ws, "apply", &json!({"patch": patch})).unwrap();
    assert!(ws.join("c.rs").exists());

    // List undo history.
    let list = run_op(&ws, "undo", &json!({"list": true})).unwrap();
    assert!(list.contains("apply (3 file(s))"), "{list}");

    // External modification blocks undo unless `force: true`.
    std::fs::write(ws.join("a.rs"), "let a = 999;\n").unwrap();
    let blocked = run_op(&ws, "undo", &json!({})).unwrap_err();
    assert!(blocked.contains("modified externally"), "{blocked}");

    // With `force: true`, atomically restores a.rs, b.rs and removes created c.rs!
    let undone = run_op(&ws, "undo", &json!({"force": true})).unwrap();
    assert!(undone.contains("Undid 1 operation(s)"), "{undone}");
    assert_eq!(read(&ws, "a.rs"), "let a = 1;\n");
    assert_eq!(read(&ws, "b.rs"), "let b = 2;\n");
    assert!(!ws.join("c.rs").exists());
}

#[test]
fn ast_combinators_and_staged_dry_run_rewrites() {
    let ws = tmp("ast-combo");
    let src = "fn keep() {\n    foo(1);\n}\nfn target() {\n    foo(2);\n    foo(3);\n}\n";
    std::fs::write(ws.join("a.rs"), src).unwrap();

    // `inside` restricts matches to calls inside `fn target`.
    let inside = run_op(&ws, "ast", &json!({"pattern": "foo($X)", "inside": "fn target() { $$$ }", "lang": "rust"})).unwrap();
    assert!(inside.contains("2 match(es)") && inside.contains("foo(2)") && !inside.contains("foo(1)"), "{inside}");

    // `not` excludes `foo(3)`.
    let filtered = run_op(&ws, "ast", &json!({"pattern": "foo($X)", "inside": "fn target() { $$$ }", "not": "foo(3)", "lang": "rust"})).unwrap();
    assert!(filtered.contains("1 match(es)") && filtered.contains("foo(2)") && !filtered.contains("foo(3)"), "{filtered}");

    // `dry_run: true` with `rewrite` stages a `patch_id` and writes nothing; dropping match #1 commits only match #2!
    let dry = run_op(&ws, "ast", &json!({"pattern": "foo($X)", "inside": "fn target() { $$$ }", "rewrite": "bar($X)", "lang": "rust", "dry_run": true})).unwrap();
    assert!(dry.contains("Staged rewrite as patch_id"), "{dry}");
    assert_eq!(read(&ws, "a.rs"), src);
    let pid = dry.split("patch_id \"").nth(1).unwrap().split('"').next().unwrap().to_string();
    run_op(&ws, "apply", &json!({"patch_id": pid, "drop": [1]})).unwrap();
    let after = read(&ws, "a.rs");
    assert!(after.contains("foo(1)") && after.contains("foo(2)") && after.contains("bar(3)"), "{after}");
}

#[test]
fn xref_def_refs_callers_callees_impact_and_explore() {
    let ws = tmp("xref-test");
    std::fs::write(
        ws.join("lib.rs"),
        "pub fn helper(x: i32) -> i32 {\n    x + 1\n}\n\npub fn caller(v: i32) -> i32 {\n    // comment mentioning helper\n    let s = \"helper\";\n    let _ = s;\n    helper(v)\n}\n\n#[test]\nfn test_caller() {\n    assert_eq!(caller(1), 2);\n}\n",
    )
    .unwrap();

    let def = run_op(&ws, "xref", &json!({"symbol": "helper", "mode": "def"})).unwrap();
    assert!(def.contains("lib.rs") && def.contains("pub fn helper"), "{def}");

    // Comments and string literals are filtered out; only the real AST call remains.
    let refs = run_op(&ws, "xref", &json!({"symbol": "helper", "mode": "refs"})).unwrap();
    assert!(refs.contains("[CALL in fn caller") && !refs.contains("comment mentioning") && !refs.contains("\"helper\""), "{refs}");

    let callees = run_op(&ws, "xref", &json!({"symbol": "caller", "mode": "callees"})).unwrap();
    assert!(callees.contains("helper -> lib.rs:1..3"), "{callees}");

    let impact = run_op(&ws, "xref", &json!({"symbol": "helper", "mode": "impact"})).unwrap();
    assert!(impact.contains("Direct callers: 1 production") && impact.contains("test_caller"), "{impact}");

    // Compound `explore` runs map + xref + view concurrently in 1 call.
    let exp = run_op(
        &ws,
        "explore",
        &json!({"steps": [
            {"op": "map"},
            {"op": "xref", "symbol": "helper", "mode": "callers"},
            {"op": "view", "path": "lib.rs", "target": "helper"}
        ]}),
    )
    .unwrap();
    assert!(exp.contains("=== step 1 (map) ===") && exp.contains("=== step 2 (xref) ===") && exp.contains("=== step 3 (view) ==="), "{exp}");
}

#[test]
fn git_status_anchored_diff_blame_and_log() {
    let ws = tmp("git-intel");
    let git = |args: &[&str]| {
        let mut c = super::util::command("git");
        c.current_dir(&ws).args(args);
        let o = super::util::run_capture(c, std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(o.code, 0, "git {:?} failed: {}", args, o.stderr);
    };
    git(&["init"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    std::fs::write(ws.join("a.rs"), "fn alpha() -> i32 {\n    1\n}\n\nfn beta() -> i32 {\n    2\n}\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init"]);

    // Modify a.rs -> anchored diff shows live line numbers & changed symbol, and allows immediate edit without view!
    std::fs::write(ws.join("a.rs"), "fn alpha() -> i32 {\n    10\n}\n\nfn beta() -> i32 {\n    2\n}\n").unwrap();
    let status = run_op(&ws, "git", &json!({"action": "status"})).unwrap();
    assert!(status.contains("Modified") && status.contains("a.rs"), "{status}");

    let diff = run_op(&ws, "git", &json!({"action": "diff"})).unwrap();
    assert!(diff.contains("M a.rs @r0") && diff.contains("(in alpha)") && diff.contains("2|+    10"), "{diff}");

    let blame = run_op(&ws, "git", &json!({"action": "blame", "path": "a.rs", "target": "beta"})).unwrap();
    assert!(blame.contains("[5..7]") && blame.contains("init"), "{blame}");

    let log = run_op(&ws, "git", &json!({"action": "log", "limit": 5})).unwrap();
    assert!(log.contains("init"), "{log}");
}

#[test]
fn check_enclosing_symbol_context_and_job_list_cancel() {
    let ws = tmp("check-sym");
    std::fs::write(ws.join("a.rs"), "fn broken() {\n    let x: i32 = \"bad\";\n}\n").unwrap();
    let raw = "error[E0308]: mismatched types\n --> a.rs:2:18\n  |\n2 |     let x: i32 = \"bad\";\n  |                  ^^^^^ expected `i32`, found `&str`\n";
    let diags = parse_diags(raw, "");
    let rendered = render_diags(&ws, &diags, "cargo check", 0.5, false);
    assert!(rendered.contains("(in broken lines 1..3)"), "{rendered}");

    // Job list works when idle.
    let list = run_op(&ws, "check", &json!({"action": "list"})).unwrap();
    assert!(list.contains("No active background check jobs") || list.contains("Active background"), "{list}");
}

// ---------------------------------------------------------------------------------------------
// Workstream 1: fair (water-filling) output budgets
// ---------------------------------------------------------------------------------------------

fn bulk_ws(name: &str) -> PathBuf {
    let ws = tmp(name);
    // Two big source files full of `needle` hits, a tiny one, and enough small files for a large map.
    for f in ["big_a.rs", "big_b.rs"] {
        let mut s = String::new();
        for i in 0..600 {
            s.push_str(&format!("// needle line {i} {}\n", "x".repeat(70)));
        }
        std::fs::write(ws.join(f), s).unwrap();
    }
    std::fs::write(ws.join("tiny.rs"), "fn tiny_marker() {}\n").unwrap();
    // Enough hits that a `needle` search is larger than the whole budget on its own.
    for f in 0..10 {
        let s: String = (0..60).map(|i| format!("// needle {f}-{i} {}\n", "q".repeat(70))).collect();
        std::fs::write(ws.join(format!("hits_{f}.rs")), s).unwrap();
    }
    for i in 0..60 {
        std::fs::write(ws.join(format!("mod_{i}.rs")), format!("pub fn helper_{i}() {{}}\npub struct Thing{i};\n")).unwrap();
    }
    ws
}

#[test]
fn water_fill_is_max_min_fair_and_order_independent() {
    use super::util::water_fill_budgets as wf;
    assert_eq!(wf(&[10, 100_000, 100_000], 1000, 600), vec![10, 495, 495]);
    assert_eq!(wf(&[100_000, 10, 100_000], 1000, 600), vec![495, 10, 495]);
    assert_eq!(wf(&[100_000, 100_000, 10], 1000, 600), vec![495, 495, 10]);
    assert!(wf(&[100_000; 4], 1000, 600).iter().all(|&b| b == 250), "equal shares when all are big");
    assert_eq!(wf(&[5, 5], 1000, 600), vec![5, 5]);
    assert!(wf(&[], 10, 5).is_empty());
    let mixed = wf(&[900, 50, 3000, 700], 2000, 600);
    assert!(mixed.iter().sum::<usize>() <= 2000 && mixed[1] == 50, "{mixed:?}");
    // Nobody is starved below the fair floor, however large an earlier item is.
    assert!(wf(&[1_000_000, 1_000_000, 800], 3000, 600).iter().all(|&b| b >= 800.min(1000)), "floor");
}

#[test]
fn explore_shares_budget_fairly_names_cut_steps_and_never_drops_any() {
    let ws = bulk_ws("explore-fair");
    let total = super::util::output_budget();
    let steps = json!([
        {"op": "map"},
        {"op": "search", "query": "needle", "limit": 400},
        {"op": "view", "path": "big_b.rs"},
        {"op": "view", "path": "tiny.rs"}
    ]);
    let out = run_op(&ws, "explore", &json!({ "steps": steps })).unwrap();
    for n in ["=== step 1 (map) ===", "=== step 2 (search) ===", "=== step 3 (view) ===", "=== step 4 (view) ==="] {
        assert!(out.contains(n), "{n} missing:\n{out}");
    }
    assert!(out.contains("fn tiny_marker() {}"), "the small step keeps all of its output");
    assert!(out.len() < total + 1000, "assembled output stays within the budget: {} vs {total}", out.len());
    let banner = out.lines().find(|l| l.starts_with("⚠ explore budget cut:")).expect("truncation summary");
    assert!(banner.contains("step 2 (search)") && banner.contains("step 3 (view)"), "{banner}");
    assert!(!banner.contains("step 4"), "the small step was not cut: {banner}");
    assert!(out.contains("truncated: showed") || out.contains("…[+"), "per-step notice with counts:\n{out}");

    // A big `map` ahead of a search must not starve it (map output stays bounded, search keeps the rest).
    let two = run_op(&ws, "explore", &json!({"steps": [{"op": "map"}, {"op": "search", "query": "needle", "limit": 400}]})).unwrap();
    let at = two.find("=== step 2 (search) ===").unwrap();
    assert!(two.len() - at > total / 2, "search got {} of {total}", two.len() - at);
    // Order never matters: the tiny step is complete whether it comes first or last.
    for steps in [
        json!([{"op": "view", "path": "tiny.rs"}, {"op": "search", "query": "needle", "limit": 400}]),
        json!([{"op": "search", "query": "needle", "limit": 400}, {"op": "view", "path": "tiny.rs"}]),
    ] {
        let o = run_op(&ws, "explore", &json!({ "steps": steps })).unwrap();
        assert!(o.contains("fn tiny_marker() {}") && o.contains("explore budget cut: step"), "{o}");
    }
}

#[test]
fn explore_runs_map_as_a_real_step_and_refuses_mutating_git() {
    let ws = tmp("explore-git");
    std::fs::write(ws.join("a.rs"), "fn alpha() {}\n").unwrap();
    let out = run_op(&ws, "explore", &json!({"steps": [{"op": "map", "query": "alpha"}, {"op": "git", "action": "stash", "subcommand": "push"}]})).unwrap();
    assert!(out.contains("a.rs"), "{out}");
    assert!(out.contains("explore only allows read-only git ops"), "{out}");
}

#[test]
fn search_many_donates_an_empty_querys_slice_to_the_heavy_one() {
    let ws = tmp("sm-fair");
    for f in 0..30 {
        let mut s = String::new();
        for i in 0..40 {
            s.push_str(&format!("// needle {f}-{i} {}\n", "y".repeat(80)));
        }
        std::fs::write(ws.join(format!("f{f}.rs")), s).unwrap();
    }
    let total = super::util::output_budget();
    let heavy = SearchOpts { limit: 500, ..Default::default() };
    for queries in [
        vec![("zzz_no_such_token".to_string(), SearchOpts::default()), ("needle".to_string(), heavy.clone())],
        vec![("needle".to_string(), heavy.clone()), ("zzz_no_such_token".to_string(), SearchOpts::default())],
    ] {
        let out = search_many(&ws, &queries).unwrap();
        assert!(out.contains("=== query: zzz_no_such_token ===") && out.contains("No matches found."), "{out}");
        assert!(out.len() > total * 3 / 4, "the heavy query got {} of {total}", out.len());
        assert!(out.contains("⚠ search budget cut: query"), "{}", &out[out.len().saturating_sub(300)..]);
    }
}

#[test]
fn view_many_water_fills_a_tiny_file_next_to_a_big_one() {
    let ws = tmp("vm-fair");
    let big: String = (0..700).map(|i| format!("let value_{i} = compute({i}); // {}\n", "z".repeat(40))).collect();
    std::fs::write(ws.join("big.rs"), &big).unwrap();
    std::fs::write(ws.join("tiny.rs"), "fn tiny_marker() {}\n").unwrap();
    let total = super::util::output_budget();
    for specs in [vec!["big.rs".to_string(), "tiny.rs".to_string()], vec!["tiny.rs".to_string(), "big.rs".to_string()]] {
        let out = view_many(&ws, &specs, None).unwrap();
        assert!(out.contains("fn tiny_marker() {}"), "{out}");
        // Before water-filling the big file was cut at total/2; now it gets everything the tiny one leaves.
        assert!(out.len() > total * 3 / 4 && out.len() <= total + 400, "{} of {total}", out.len());
        assert!(out.contains("continue with big.rs:"), "exact continuation hint");
    }
}

// ---------------------------------------------------------------------------------------------
// Workstream 2: read-only access outside the workspace
// ---------------------------------------------------------------------------------------------

fn s_of(p: &std::path::Path) -> String {
    p.to_string_lossy().to_string()
}

#[test]
fn external_read_only_view_and_search_with_allow_outside() {
    let ws = tmp("ext-ws");
    let ext = tmp("ext-dir");
    std::fs::create_dir_all(ext.join("sub")).unwrap();
    std::fs::write(ext.join("sub/notes.txt"), "alpha\nneedle here\nomega\n").unwrap();
    std::fs::write(ext.join("lib.rs"), "pub fn ext_fn() -> i32 {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    a + b + c\n}\n").unwrap();
    std::fs::write(ws.join("a.rs"), "fn a() {}\n").unwrap();
    let file = s_of(&ext.join("sub/notes.txt"));
    let lib = s_of(&ext.join("lib.rs"));

    // Denied by default, with an actionable message (not the old misleading "path not found").
    for e in [
        run_op(&ws, "view", &json!({ "path": file })).unwrap_err(),
        run_op(&ws, "search", &json!({ "query": "needle", "path": s_of(&ext) })).unwrap_err(),
    ] {
        assert!(e.contains("is outside the workspace") && e.contains("allow_outside: true") && e.contains("VX_READ_DIRS"), "{e}");
        assert!(!e.contains("not found"), "{e}");
    }

    // view: whole file, range, symbol, fold and outline specs; no `@rN` binding for foreign files.
    let v = run_op(&ws, "view", &json!({ "path": file, "allow_outside": true })).unwrap();
    assert!(v.starts_with("(external read-only:") && v.contains("needle here"), "{v}");
    assert!(!v.contains("@r"), "{v}");
    let v = run_op(&ws, "view", &json!({ "path": file, "target": "2..2", "external": true })).unwrap();
    assert!(v.contains("needle here") && !v.contains("alpha"), "{v}");
    let v = run_op(&ws, "view", &json!({ "path": lib, "target": "ext_fn", "allow_outside": true })).unwrap();
    assert!(v.contains("a + b + c"), "{v}");
    let v = run_op(&ws, "view", &json!({ "path": lib, "fold": true, "allow_outside": true })).unwrap();
    assert!(v.contains("pub fn ext_fn() -> i32 {") && !v.contains("let b = 2"), "{v}");
    let v = run_op(&ws, "view", &json!({ "specs": [format!("{lib}?outline"), format!("{file}:1..1")], "allow_outside": true })).unwrap();
    assert!(v.contains("ext_fn") && v.contains("alpha"), "{v}");
    let o = run_op(&ws, "outline", &json!({ "path": lib, "allow_outside": true })).unwrap();
    assert!(o.contains("ext_fn"), "{o}");

    // search: a directory (hits relative to it, context read from that root) and a single file.
    let s = run_op(&ws, "search", &json!({ "query": "needle", "path": s_of(&ext), "allow_outside": true })).unwrap();
    assert!(s.contains("(external read-only:") && s.contains("# sub/notes.txt") && s.contains("needle here"), "{s}");
    assert!(s.contains("omega"), "context lines are read from the external root: {s}");
    assert!(!s.contains("@r"), "{s}");
    let s = run_op(&ws, "search", &json!({ "query": "needle", "path": file, "allow_outside": true })).unwrap();
    assert!(s.contains("needle here"), "{s}");
    let s = run_op(&ws, "search", &json!({ "query": "needle", "path": s_of(&ext), "allow_outside": true, "files_only": true })).unwrap();
    assert!(s.contains("sub/notes.txt (1 hit)"), "{s}");
    let (hits, searched) = builtin_search(&ext, "needle", &[], &[], &SearchOpts::default()).unwrap();
    assert_eq!((hits.len(), searched), (1, 2));
    assert_eq!(hits[0].0, "sub/notes.txt");

    // Batched forms honor it too.
    let e = run_op(&ws, "explore", &json!({"steps": [{"op": "view", "path": file, "allow_outside": true}, {"op": "search", "query": "needle", "path": s_of(&ext), "external": true}]})).unwrap();
    assert!(e.contains("needle here") && e.matches("(external read-only:").count() == 2, "{e}");
    let q = run_op(&ws, "search", &json!({"queries": [{"query": "needle", "path": s_of(&ext), "allow_outside": true}, "fn a"]})).unwrap();
    assert!(q.contains("needle here") && q.contains("a.rs"), "{q}");

    // `..` stays forbidden everywhere, with or without the flag.
    for op in ["view", "search"] {
        let args = if op == "view" { json!({"path": "../nope.txt", "allow_outside": true}) } else { json!({"query": "x", "path": "../nope", "allow_outside": true}) };
        let e = run_op(&ws, op, &args).unwrap_err();
        assert!(e.contains("traversal"), "{op}: {e}");
    }
    // A path that does not exist is still just "not found".
    let e = run_op(&ws, "view", &json!({"path": s_of(&ext.join("missing.txt")), "allow_outside": true})).unwrap_err();
    assert!(e.contains("not found"), "{e}");
}

#[test]
fn external_paths_never_enable_writes() {
    let ws = tmp("ext-w-ws");
    let ext = tmp("ext-w-dir");
    let target = ext.join("keep.rs");
    let body = "pub fn keep() -> i32 {\n    1\n}\n";
    std::fs::write(&target, body).unwrap();
    let t = s_of(&target);
    let outcomes = [
        run_op(&ws, "edit", &json!({"path": t, "start": "2", "new_text": "    2", "allow_outside": true})),
        run_op(&ws, "replace", &json!({"old": "1", "new": "2", "path": t, "allow_outside": true})),
        run_op(&ws, "symbol", &json!({"path": t, "symbol": "keep", "mode": "delete", "allow_outside": true})),
        run_op(&ws, "ast", &json!({"pattern": "keep()", "rewrite": "gone()", "path": t, "allow_outside": true})),
        run_op(&ws, "apply", &json!({"patch": format!("*** Begin Patch\n*** Update File: {t}\n@@ 2\n+    9\n*** End Patch\n"), "allow_outside": true})),
        run_op(&ws, "create", &json!({"path": s_of(&ext.join("new.rs")), "content": "x", "allow_outside": true})),
    ];
    for (i, o) in outcomes.iter().enumerate() {
        assert!(o.is_err(), "write op #{i} must be refused outside the workspace: {o:?}");
    }
    assert_eq!(std::fs::read_to_string(&target).unwrap(), body);
    assert!(!ext.join("new.rs").exists());
}

#[test]
fn vx_read_dirs_and_path_expansion() {
    let ws = tmp("rd-ws");
    let ext = tmp("rd-ext");
    std::fs::write(ext.join("x.txt"), "needle env\n").unwrap();
    let file = s_of(&ext.join("x.txt"));
    std::env::set_var("VX_TEST_EXT_DIR", &ext);
    // Configured read dir: no per-call flag needed; anything else is still denied.
    std::env::set_var("VX_READ_DIRS", std::env::join_paths([&ext]).unwrap());
    let v = run_op(&ws, "view", &json!({ "path": file })).unwrap();
    assert!(v.contains("needle env") && v.contains("(external read-only:"), "{v}");
    let s = run_op(&ws, "search", &json!({ "query": "needle", "path": s_of(&ext) })).unwrap();
    assert!(s.contains("needle env"), "{s}");
    let other = tmp("rd-other");
    std::fs::write(other.join("y.txt"), "nope\n").unwrap();
    assert!(run_op(&ws, "view", &json!({ "path": s_of(&other.join("y.txt")) })).is_err());
    // Environment variables expand in `path`.
    let mut forms = vec!["$VX_TEST_EXT_DIR/x.txt".to_string(), "${VX_TEST_EXT_DIR}/x.txt".to_string()];
    if cfg!(windows) {
        forms.push("%VX_TEST_EXT_DIR%/x.txt".to_string());
    }
    for p in forms {
        let v = run_op(&ws, "view", &json!({ "path": p })).unwrap();
        assert!(v.contains("needle env"), "{p}: {v}");
    }
    std::env::remove_var("VX_READ_DIRS");
    assert!(run_op(&ws, "view", &json!({ "path": file })).is_err(), "denied again once the read dir is gone");
    assert!(run_op(&ws, "view", &json!({ "path": "${VX_TEST_EXT_DIR}/x.txt", "allow_outside": true })).is_ok());
    // `--allow-dir` registers the same kind of root.
    let dir2 = tmp("rd-cli");
    std::fs::write(dir2.join("z.txt"), "needle cli\n").unwrap();
    super::util::add_read_dir(&s_of(&dir2)).unwrap();
    assert!(run_op(&ws, "view", &json!({ "path": s_of(&dir2.join("z.txt")) })).unwrap().contains("needle cli"));
    // `~` expands to the home directory.
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let e = super::util::expand_user_path("~/sub/f.txt");
        assert!(e.starts_with(&*home.to_string_lossy()) && e.ends_with("/sub/f.txt"), "{e}");
    }
    assert_eq!(super::util::expand_user_path("$VX_NO_SUCH_VAR_9/x"), "$VX_NO_SUCH_VAR_9/x");
}

// ---------------------------------------------------------------------------------------------
// Workstream 4: check
// ---------------------------------------------------------------------------------------------

#[test]
fn check_hints_for_cargo_test_filters_and_unlocated_fatal_errors() {
    use super::check::cmd_hint;
    let raw = "error: unexpected argument 'b' found\n\nUsage: cargo test [OPTIONS] [TESTNAME] [-- [ARGS]...]\n\nFor more information, try '--help'.\n";
    let h = cmd_hint("cargo test a b", raw).unwrap();
    assert!(h.contains("only one positional filter") && h.contains("cargo test -- filter1 filter2"), "{h}");
    assert!(cmd_hint("cargo build a b", raw).is_none() && cmd_hint("cargo test a", "all good").is_none());
    // The fatal unlocated error survives parsing; cargo's wrapper lines do not.
    let d = parse_diags(&format!("{raw}error: could not compile `x` due to 1 previous error\n"), "");
    assert_eq!(d.len(), 1, "{}", d.len());
    let linker = "error: linking with `link.exe` failed: exit code: 1181\n  |\n  = note: LINK : fatal error LNK1181\n\nerror: could not compile `app` (bin \"app\") due to 1 previous error\n";
    assert_eq!(parse_diags(linker, "").len(), 1);
    // ...next to located diagnostics.
    let both = format!("error[E0308]: mismatched types\n --> a.rs:2:18\n  |\n2 |     let x: i32 = \"bad\";\n  |                  ^^^^^ expected `i32`\n\n{linker}");
    assert_eq!(parse_diags(&both, "").len(), 2);

    // End to end: the report keeps the real cause and says how to fix the command.
    let ws = tmp("check-hint");
    std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"hintpkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    let r = check(&ws, Some("cargo test one two"), 120, CheckOpts::default()).unwrap();
    assert!(r.contains("unexpected argument") && r.contains("accepts only one positional filter"), "{r}");
}

#[test]
fn test_summary_understands_node_vitest_and_jest() {
    assert_eq!(test_summary("# tests 5\n# pass 4\n# fail 1\n# skipped 0\n# todo 0\n").as_deref(), Some("4 passed, 1 failed"));
    assert_eq!(test_summary("ℹ tests 4\nℹ pass 3\nℹ fail 0\nℹ cancelled 0\nℹ skipped 1\n").as_deref(), Some("3 passed, 0 failed, 1 ignored"));
    assert_eq!(test_summary("# pass 0\n# fail 0\n").as_deref(), Some("0 tests ran ⚠ (check the test name/filter)"));
    assert_eq!(test_summary(" Test Files  1 passed (1)\n      Tests  1 failed | 4 passed (5)\n").as_deref(), Some("4 passed, 1 failed"));
    assert_eq!(test_summary("      Tests  3 passed (3)\n").as_deref(), Some("3 passed, 0 failed"));
    assert_eq!(test_summary("Test Suites: 1 failed, 1 total\nTests:       1 failed, 4 passed, 5 total\n").as_deref(), Some("4 passed, 1 failed"));
    assert_eq!(test_summary("test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured\n").as_deref(), Some("3 passed, 0 failed, 1 ignored"));
    assert!(test_summary("nothing to see").is_none());
}

#[test]
fn test_paths_include_singular_test_directories() {
    assert!(super::symbols::is_test_path("pkg/test/helper.js") && super::symbols::is_test_path("pkg/tests/helper.js"));
    assert!(!super::symbols::is_test_path("pkg/latest/helper.js"));
}

// ---------------------------------------------------------------------------------------------
// Workstream 5: git
// ---------------------------------------------------------------------------------------------

fn git_repo(name: &str) -> PathBuf {
    let ws = tmp(name);
    git_in(&ws, &["init", "-q"]);
    git_in(&ws, &["config", "user.name", "Test"]);
    git_in(&ws, &["config", "user.email", "test@example.com"]);
    git_in(&ws, &["config", "core.autocrlf", "false"]);
    git_in(&ws, &["config", "commit.gpgsign", "false"]);
    ws
}

fn git_in(ws: &std::path::Path, args: &[&str]) -> String {
    let mut c = super::util::command("git");
    c.current_dir(ws).args(args);
    let o = super::util::run_capture(c, std::time::Duration::from_secs(20)).unwrap();
    assert_eq!(o.code, 0, "git {args:?} failed: {}", o.stderr);
    o.stdout
}

const ALPHA: &str = "fn alpha() -> i32 {\n    1\n}\n\nfn beta() -> i32 {\n    2\n}\n";

#[test]
fn git_diff_stat_show_ranges_deleted_files_binary_and_mode_changes() {
    let ws = git_repo("git-more");
    std::fs::write(ws.join("a.rs"), ALPHA).unwrap();
    std::fs::write(ws.join("gone.rs"), "fn gone() {}\n").unwrap();
    std::fs::write(ws.join("img.bin"), [0u8, 1, 2, 3, 0, 255]).unwrap();
    std::fs::write(ws.join("run.sh"), "echo hi\n").unwrap();
    git_in(&ws, &["add", "."]);
    git_in(&ws, &["commit", "-qm", "init files"]);
    std::fs::write(ws.join("a.rs"), ALPHA.replace("    1\n", "    10\n")).unwrap();
    git_in(&ws, &["commit", "-qam", "tweak alpha"]);
    git_in(&ws, &["rm", "-q", "gone.rs"]);
    git_in(&ws, &["commit", "-qm", "remove gone"]);

    // diff --stat: compact, no anchored lines.
    std::fs::write(ws.join("a.rs"), ALPHA.replace("    1\n", "    11\n")).unwrap();
    let stat = run_op(&ws, "git", &json!({"action": "diff", "stat": true})).unwrap();
    assert!(stat.contains("a.rs") && stat.contains("1 file changed") && !stat.contains("@r") && !stat.contains("|+"), "{stat}");
    git_in(&ws, &["checkout", "--", "a.rs"]);

    // show: header + patch, stat, path filter, explicit ref (and the `ref`/`rev` aliases).
    let show = run_op(&ws, "git", &json!({"action": "show"})).unwrap();
    assert!(show.contains("remove gone") && show.contains("D gone.rs"), "{show}");
    let show = run_op(&ws, "git", &json!({"action": "show", "ref": "HEAD~1", "stat": true})).unwrap();
    assert!(show.contains("tweak alpha") && show.contains("a.rs |"), "{show}");
    let show = run_op(&ws, "git", &json!({"action": "show", "rev": "HEAD~1", "path": "a.rs"})).unwrap();
    assert!(show.contains("+    10") || show.contains(":+    10"), "{show}");
    assert!(run_op(&ws, "git", &json!({"action": "show", "base": "--output=x"})).is_err(), "refs never read as options");

    // A commit range is historical: no working-tree anchors.
    let range = run_op(&ws, "git", &json!({"action": "diff", "base": "HEAD~2..HEAD~1"})).unwrap();
    assert!(range.contains("historical") && !range.contains("@r") && range.contains("a.rs"), "{range}");

    // Deleted files still have history.
    let log = run_op(&ws, "git", &json!({"action": "log", "path": "gone.rs"})).unwrap();
    assert!(log.contains("remove gone") && log.contains("init files"), "{log}");
    let d = run_op(&ws, "git", &json!({"action": "diff", "base": "HEAD~1", "path": "gone.rs"})).unwrap();
    assert!(d.contains("D gone.rs"), "{d}");
    assert!(run_op(&ws, "git", &json!({"action": "log", "path": "never_existed.rs"})).is_err());

    // Binary and mode-only changes are labelled, not shown as empty diffs.
    std::fs::write(ws.join("img.bin"), [9u8, 0, 9, 0]).unwrap();
    git_in(&ws, &["update-index", "--chmod=+x", "run.sh"]);
    let d = run_op(&ws, "git", &json!({"action": "diff"})).unwrap();
    assert!(d.contains("img.bin (binary)"), "{d}");
    let staged = run_op(&ws, "git", &json!({"action": "diff", "staged": true})).unwrap();
    assert!(staged.contains("run.sh (mode change)"), "{staged}");

    // Aliases: count/n -> limit, op -> subcommand.
    let one = run_op(&ws, "git", &json!({"action": "log", "count": 1})).unwrap();
    assert_eq!(one.lines().count(), 1, "{one}");
    assert!(run_op(&ws, "git", &json!({"action": "stash", "op": "list"})).unwrap().contains("No stashes"));
}

#[test]
fn git_stash_list_show_push_pop_drop_and_conflicts() {
    let ws = git_repo("git-stash");
    std::fs::write(ws.join("a.rs"), ALPHA).unwrap();
    git_in(&ws, &["add", "."]);
    git_in(&ws, &["commit", "-qm", "init"]);
    let git = |args: Value| run_op(&ws, "git", &args);
    assert!(git(json!({"action": "stash"})).unwrap().contains("No stashes"));

    std::fs::write(ws.join("a.rs"), ALPHA.replace("    1\n", "    10\n")).unwrap();
    std::fs::write(ws.join("new.txt"), "untracked\n").unwrap();
    let push = git(json!({"action": "stash", "subcommand": "push", "message": "wip alpha", "include_untracked": true})).unwrap();
    assert!(push.contains("Saved") && push.contains("stashed 2 file(s)") && push.contains("a.rs"), "{push}");
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap(), ALPHA, "working tree restored by the stash");
    assert!(!ws.join("new.txt").exists());
    let none = git(json!({"action": "stash", "subcommand": "push"})).unwrap();
    assert!(none.contains("No local changes"), "{none}");
    let list = git(json!({"action": "stash", "subcommand": "list"})).unwrap();
    assert!(list.contains("stash@{0}") && list.contains("wip alpha"), "{list}");
    let show = git(json!({"action": "stash", "subcommand": "show", "target": "0"})).unwrap();
    assert!(show.contains("stash@{0}") && show.contains("a.rs"), "{show}");
    assert!(git(json!({"action": "stash", "subcommand": "show", "target": "0; rm -rf"})).is_err());

    let pop = git(json!({"action": "stash", "subcommand": "pop"})).unwrap();
    assert!(pop.contains("restored") && pop.contains("a.rs") && pop.contains("Dropped"), "{pop}");
    assert!(std::fs::read_to_string(ws.join("a.rs")).unwrap().contains("10"));
    assert!(git(json!({"action": "stash"})).unwrap().contains("No stashes"));

    // apply keeps the stash; drop removes it; a conflicting pop is reported as an error.
    git_in(&ws, &["stash", "push", "-q", "-m", "second"]);
    let apply = git(json!({"action": "stash", "subcommand": "apply", "target": "stash@{0}"})).unwrap();
    assert!(apply.contains("apply stash@{0}") && !apply.contains("Dropped"), "{apply}");
    git_in(&ws, &["checkout", "--", "a.rs"]);
    std::fs::write(ws.join("a.rs"), ALPHA.replace("    1\n", "    99\n")).unwrap();
    git_in(&ws, &["commit", "-qam", "conflicting edit"]);
    let e = git(json!({"action": "stash", "subcommand": "pop"})).unwrap_err();
    assert!(e.contains("conflicts") && e.contains("CONFLICT"), "{e}");
    git_in(&ws, &["checkout", "-q", "HEAD", "--", "a.rs"]);
    let drop = git(json!({"action": "stash", "subcommand": "drop", "target": "0"})).unwrap();
    assert!(drop.contains("Dropped"), "{drop}");
    assert!(git(json!({"action": "stash", "subcommand": "wat"})).is_err());
}

#[test]
fn git_read_only_gating_and_explore_refusal() {
    use super::git::is_read_only_git as ro;
    for (a, s) in [("status", None), ("diff", None), ("blame", None), ("log", None), ("show", None), ("stash", None), ("stash", Some("list")), ("stash", Some("show")), ("stash", Some(" LIST "))] {
        assert!(ro(a, s), "{a} {s:?}");
    }
    for s in ["push", "pop", "apply", "drop", "save", "clear"] {
        assert!(!ro("stash", Some(s)), "stash {s}");
    }
    let ws = git_repo("git-gate");
    std::fs::write(ws.join("a.rs"), ALPHA).unwrap();
    git_in(&ws, &["add", "."]);
    git_in(&ws, &["commit", "-qm", "init"]);
    std::fs::write(ws.join("a.rs"), ALPHA.replace("    1\n", "    7\n")).unwrap();
    let out = run_op(&ws, "explore", &json!({"steps": [{"op": "git", "action": "stash", "subcommand": "push"}, {"op": "git", "action": "stash"}, {"op": "git", "action": "diff", "stat": true}]})).unwrap();
    assert!(out.contains("explore only allows read-only git ops"), "{out}");
    assert!(out.contains("No stashes") && out.contains("a.rs"), "read-only git steps still run:\n{out}");
    assert!(git_in(&ws, &["stash", "list"]).trim().is_empty() && git_in(&ws, &["status", "--porcelain"]).contains("a.rs"), "nothing was stashed");
}

#[test]
fn git_blame_reports_one_budget_notice_and_a_continuation_hint() {
    let ws = git_repo("git-blame");
    let body: String = (0..300).map(|i| format!("let line_{i} = {i}; // padding padding padding\n")).collect();
    std::fs::write(ws.join("long.rs"), &body).unwrap();
    git_in(&ws, &["add", "."]);
    git_in(&ws, &["commit", "-qm", "long file"]);
    let full = run_op(&ws, "git", &json!({"action": "blame", "path": "long.rs"})).unwrap();
    assert!(full.contains("showing lines 1..200 of 300") && full.contains("target \"201..300\""), "{full}");
    let opts = GitOpts { path: Some("long.rs".into()), ..Default::default() };
    let cut = super::git::git_op_budget(&ws, "blame", &opts, None, 700).unwrap();
    assert_eq!(cut.matches("budget reached").count(), 1, "{cut}");
    assert!(cut.contains("continue with target"), "{cut}");
    let ranged = run_op(&ws, "git", &json!({"action": "blame", "path": "long.rs", "target": "5..8"})).unwrap();
    assert!(!ranged.contains("showing lines") && !ranged.contains("budget reached"), "{ranged}");
}

// ---------------------------------------------------------------------------------------------
// Workstream 6: search / view / ast / xref / map polish
// ---------------------------------------------------------------------------------------------

#[test]
fn search_marks_clipped_lines_and_accepts_count_aliases() {
    let ws = tmp("search-clip");
    let long = format!("let needle = \"{}\";\n", "w".repeat(300));
    std::fs::write(ws.join("one.rs"), format!("{long}let short_needle = 1;\n")).unwrap();
    let narrow = run_op(&ws, "search", &json!({"query": "needle"})).unwrap();
    assert!(narrow.lines().any(|l| l.contains("needle") && l.ends_with('…')), "{narrow}");
    assert!(narrow.contains("let short_needle = 1;") && !narrow.lines().any(|l| l.contains("short_needle") && l.ends_with('…')), "{narrow}");
    let many: String = (0..20).map(|_| long.clone()).collect();
    std::fs::write(ws.join("many.rs"), many).unwrap();
    let flat = run_op(&ws, "search", &json!({"query": "needle", "path": "many.rs", "count": 15})).unwrap();
    assert!(flat.lines().filter(|l| l.contains("needle")).all(|l| l.ends_with('…')), "{flat}");
    let capped = run_op(&ws, "search", &json!({"query": "needle", "path": "many.rs", "max": 3})).unwrap();
    assert_eq!(capped.lines().filter(|l| l.contains("needle")).count(), 3, "{capped}");
}

#[test]
fn view_fold_continuation_keeps_fold_and_long_signatures_still_close() {
    let ws = tmp("view-fold-cont");
    let args: String = (1..=10).map(|i| format!("    a{i}: i32,\n")).collect();
    let src = format!("fn wide_sig(\n{args}) -> i32 {{ // note\n    let x = 1;\n    let y = 2;\n    let z = 3;\n    x + y + z\n}}\n");
    std::fs::write(ws.join("w.rs"), &src).unwrap();
    let folded = view_with_opts(&ws, "w.rs", None, None, ViewOpts { fold: true, ..Default::default() }).unwrap();
    assert!(folded.contains(") -> i32 { … }") && !folded.contains("let y = 2"), "signature spans 12 lines, comment stripped:\n{folded}");
    let plain: String = (0..40).map(|i| format!("fn f{i}() {{}}\n")).collect();
    std::fs::write(ws.join("p.rs"), plain).unwrap();
    let cut = super::view::view_budget(&ws, "p.rs", None, None, 10, 100_000, ViewOpts { fold: true, ..Default::default() }).unwrap();
    assert!(cut.contains("continue with p.rs:11..40?fold]"), "{cut}");
    let cut = super::view::view_budget(&ws, "p.rs", None, None, 10, 100_000, ViewOpts::default()).unwrap();
    assert!(cut.contains("continue with p.rs:11..40]"), "{cut}");
}

#[test]
fn ast_zero_matches_report_scan_size_and_flag_incomplete_patterns() {
    let ws = tmp("ast-warn");
    std::fs::write(ws.join("a.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
    let bad = edit::ast(&ws, "pub fn $NAME($$$)", Some("rust"), None, None, false, None).unwrap();
    assert!(bad.starts_with("No matches (scanned 1 file(s) in rust)."), "{bad}");
    assert!(bad.contains("Warning: pattern `pub fn $NAME($$$)` parsed with incomplete syntax in rust") && bad.contains("`{ $$$ }`") && bad.contains("`kind`"), "{bad}");
    let fine = edit::ast(&ws, "nothing_here($A)", Some("rust"), None, None, false, None).unwrap();
    assert!(fine.starts_with("No matches (scanned 1 file(s) in rust).") && !fine.contains("Warning"), "{fine}");
    let ok = edit::ast(&ws, "fn $NAME() { $$$ }", Some("rust"), None, None, false, None).unwrap();
    assert!(ok.starts_with("1 match(es)"), "{ok}");
    assert!(edit::ast(&ws, "x", Some("go"), None, None, false, None).unwrap().contains("scanned 0 file(s)"));
}

#[test]
fn xref_receivers_and_path_prefixes_are_not_calls() {
    let ws = tmp("xref-recv");
    std::fs::write(
        ws.join("lib.rs"),
        "pub struct Obj;\nimpl Obj {\n    pub fn new() -> Obj {\n        Obj\n    }\n    pub fn method(&self) {}\n}\npub fn run(obj: Obj) {\n    obj.method();\n}\npub fn chain(a: Obj) {\n    a.b.c();\n}\npub fn make() {\n    let _o = Obj::new();\n}\n",
    )
    .unwrap();
    let line = |out: &str, n: usize| out.lines().find(|l| l.starts_with(&format!("{n}|"))).map(str::to_string).unwrap_or_default();
    let refs = |sym: &str| run_op(&ws, "xref", &json!({"symbol": sym, "mode": "refs"})).unwrap();
    let obj = refs("obj");
    assert!(!line(&obj, 9).is_empty() && !line(&obj, 9).contains("[CALL"), "receiver is not a call: {obj}");
    assert!(run_op(&ws, "xref", &json!({"symbol": "obj", "mode": "callers"})).unwrap().starts_with("No callers"));
    assert!(line(&refs("method"), 9).contains("[CALL"), "{}", refs("method"));
    // `a.b.c()`: only `c` is the call.
    assert!(line(&refs("a"), 12).is_empty() || !line(&refs("a"), 12).contains("[CALL"));
    assert!(line(&refs("c"), 12).contains("[CALL"));
    // `Obj::new()`: `new` is the call, the type prefix is not.
    assert!(line(&refs("new"), 15).contains("[CALL"), "{}", refs("new"));
    assert!(!line(&refs("Obj"), 15).contains("[CALL"), "{}", refs("Obj"));
}

#[test]
fn xref_resolves_module_qualified_names_and_reports_truncation_counts() {
    let ws = tmp("xref-qual");
    std::fs::create_dir_all(ws.join("src/code_intel")).unwrap();
    std::fs::write(ws.join("src/code_intel/git.rs"), "pub fn git_op() {}\n").unwrap();
    std::fs::write(ws.join("src/code_intel/mod.rs"), "mod git;\npub fn hub() {}\n").unwrap();
    std::fs::write(ws.join("src/other.rs"), "pub fn git_op() {}\n").unwrap();
    let def = |q: &str| run_op(&ws, "xref", &json!({"symbol": q, "mode": "def"})).unwrap();
    for q in ["git::git_op", "code_intel::git::git_op", "crate::code_intel::git::git_op"] {
        let d = def(q);
        assert!(d.contains("code_intel/git.rs") && !d.contains("other.rs"), "{q}: {d}");
    }
    assert!(def("code_intel::hub").contains("code_intel/mod.rs"));
    assert!(def("git_op").contains("other.rs"), "the bare name still finds both");
    assert!(def("nope::git_op").starts_with("No definitions"));

    for i in 0..5 {
        std::fs::write(ws.join(format!("d{i}.rs")), "pub fn dup() {}\n").unwrap();
    }
    let d = run_op(&ws, "xref", &json!({"symbol": "dup", "mode": "def", "limit": 2})).unwrap();
    assert!(d.contains("…[+3 more definition(s) omitted"), "{d}");
    let mut callers = String::from("pub fn target_fn() {}\n");
    for i in 0..25 {
        callers.push_str(&format!("pub fn caller_{i}() {{\n    target_fn();\n}}\n"));
    }
    std::fs::write(ws.join("callers.rs"), callers).unwrap();
    let imp = run_op(&ws, "xref", &json!({"symbol": "target_fn", "mode": "impact"})).unwrap();
    assert!(imp.contains("Direct callers: 25 production") && imp.contains("…[+5 more caller(s)"), "{imp}");
}

#[test]
fn repo_map_lifts_module_hubs_above_their_helpers() {
    let ws = tmp("map-hub");
    std::fs::create_dir_all(ws.join("pkg")).unwrap();
    std::fs::write(ws.join("pkg/alpha.rs"), "pub fn alpha_fn() {}\n").unwrap();
    std::fs::write(ws.join("pkg/beta.rs"), "pub fn beta_fn() {}\n").unwrap();
    std::fs::write(ws.join("pkg/mod.rs"), "mod alpha;\nmod beta;\npub fn hub_entry() {}\n").unwrap();
    let m = run_op(&ws, "map", &json!({})).unwrap();
    let at = |name: &str| m.find(name).unwrap_or_else(|| panic!("{name} missing:\n{m}"));
    assert!(at("pkg/mod.rs") < at("pkg/alpha.rs") && at("pkg/mod.rs") < at("pkg/beta.rs"), "{m}");
    // The budgeted variant is what `explore` calls.
    let small = super::symbols::repo_map_budget(&ws, None, None, 300).unwrap();
    assert!(small.len() <= 600 && small.contains("pkg/mod.rs"), "{small}");
}

#[test]
fn aliases_cover_release_git_and_search_spellings() {
    let r = with_aliases(
        "release",
        &json!({"command": "verify", "hint": "patch", "notes": "n.md", "files": ["a"], "noTests": true, "skipTests": true, "dryRun": true, "noPush": true}),
    );
    assert_eq!(r["action"], "verify");
    assert_eq!(r["version"], "patch");
    assert_eq!(r["notes_file"], "n.md");
    assert_eq!(r["only"], json!(["a"]));
    assert_eq!(r["skip_tests"], true);
    assert_eq!(r["dry_run"], true);
    assert_eq!(r["no_push"], true);
    // `subcommand` is the stash sub-operation, never an alias of `action`.
    let g = with_aliases("git", &json!({"action": "stash", "subcommand": "push", "n": 3, "commit": "abc", "op": "pop"}));
    assert_eq!((g["action"].as_str(), g["subcommand"].as_str(), g["limit"].as_u64(), g["base"].as_str()), (Some("stash"), Some("push"), Some(3), Some("abc")));
    let g = with_aliases("git", &json!({"command": "log", "max_count": 2, "branch": "main", "op": "list"}));
    assert_eq!((g["action"].as_str(), g["limit"].as_u64(), g["base"].as_str(), g["subcommand"].as_str()), (Some("log"), Some(2), Some("main"), Some("list")));
    assert_eq!(with_aliases("search", &json!({"q": "x", "count": 4}))["limit"], 4);
    assert_eq!(with_aliases("view", &json!({"path": "a", "external": true}))["allow_outside"], true);
}
