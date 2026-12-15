//! Zero-LSP cross-reference, call graph, and test-impact engine powered by tree-sitter + rg.
//!
//! Modes:
//! - `def`:     find definitions across the cached workspace symbol index
//! - `refs`:    all structural references (comments & strings filtered out), classified as
//!              `[CALL]`, `[IMPORT]`, `[TYPE]`, `[FIELD]`, `[TEST]`, `[REF]` with enclosing symbol
//! - `callers`: direct call sites (including tests) with enclosing symbol
//! - `callees`: outgoing calls & workspace types referenced inside the target symbol's body
//! - `impact`:  direct callers + covering tests + suggested targeted test command

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tree_sitter::Node;

use super::doc::Doc;
use super::journal;
use super::symbols::{
    enclosing_symbol, hash_ident, is_test_path, lang_for, parse_tree, qualified,
    scan_workspace_index, symbols, IndexedFile, Lang, Sym,
};
use super::util::{command, output_budget, rel_of, resolve_existing, run_capture};
use super::view::{show_line_fmt, use_explicit_hashes};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RefKind {
    Call,
    Import,
    Type,
    Field,
    Test,
    Ref,
}

impl RefKind {
    fn tag(self) -> &'static str {
        match self {
            RefKind::Call => "CALL",
            RefKind::Import => "IMPORT",
            RefKind::Type => "TYPE",
            RefKind::Field => "FIELD",
            RefKind::Test => "TEST",
            RefKind::Ref => "REF",
        }
    }
}

struct Hit {
    line: usize, // 1-based
    kind: RefKind,
    enclosing: Option<String>,
    /// Qualified name of the enclosing symbol (structured output, `vx run` only).
    #[allow(dead_code)]
    enc_name: Option<String>,
    text: String,
}

/// Split `Foo::bar` or `Foo.bar` into `(optional container, leaf identifier)`.
fn split_sym_query(q: &str) -> (Option<&str>, &str) {
    let q = q.trim().trim_end_matches("()");
    if let Some((c, n)) = q.rsplit_once("::") {
        (Some(c.trim()), n.trim())
    } else if let Some((c, n)) = q.rsplit_once('.') {
        (Some(c.trim()), n.trim())
    } else {
        (None, q)
    }
}

/// Does the module path `a::b::c` (or `a.b.c`) in a qualified query name this file? Its last
/// segment must be the file stem (or, for `mod.rs` / `lib.rs` / `main.rs` / `index.*`, the folder),
/// and the earlier ones the folders above it, in order (`crate` / `self` / `super` are skipped).
fn path_matches_module(rel: &str, module: &str) -> bool {
    let segs: Vec<&str> = module
        .split([':', '.'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && !matches!(*s, "crate" | "self" | "super"))
        .collect();
    let Some((last, earlier)) = segs.split_last() else { return false };
    let mut parts: Vec<&str> = rel.split('/').collect();
    let file = parts.pop().unwrap_or("");
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    let hub = matches!(stem, "mod" | "lib" | "main" | "index" | "__init__");
    if hub {
        // `a::b` names the folder `a/b/` that holds mod.rs.
        match parts.pop() {
            Some(dir) if dir.eq_ignore_ascii_case(last) => {}
            _ => return false,
        }
    } else if !stem.eq_ignore_ascii_case(last) {
        return false;
    }
    // The remaining leading segments must be folders above, in order (gaps allowed).
    let mut idx = parts.len();
    for seg in earlier.iter().rev() {
        match parts[..idx].iter().rposition(|p| p.eq_ignore_ascii_case(seg)) {
            Some(i) => idx = i,
            None => return false,
        }
    }
    true
}

/// Find definitions matching `query` across the workspace index.
fn find_defs<'a>(entries: &'a [IndexedFile], query: &str, scope_rel: Option<&str>) -> Vec<(&'a str, &'a Sym)> {
    let (want_cont, leaf) = split_sym_query(query);
    let mut exact: Vec<(&str, &Sym)> = Vec::new();
    let mut ci: Vec<(&str, &Sym)> = Vec::new();
    let leaf_low = leaf.to_lowercase();
    for e in entries {
        if e.manifest {
            continue;
        }
        if let Some(sc) = scope_rel {
            if e.rel != sc && !e.rel.starts_with(&format!("{sc}/")) {
                continue;
            }
        }
        for s in &e.syms {
            let cont_ok = want_cont.map_or(true, |c| {
                s.container.as_deref().is_some_and(|sc| sc.eq_ignore_ascii_case(c)) || path_matches_module(&e.rel, c)
            });
            if !cont_ok {
                continue;
            }
            if s.name == leaf {
                exact.push((e.rel.as_str(), s));
            } else if s.name.to_lowercase() == leaf_low {
                ci.push((e.rel.as_str(), s));
            }
        }
    }
    if !exact.is_empty() { exact } else { ci }
}

/// Candidate workspace-relative files that contain word `leaf` (fast `rg -F -w -l`, else cached index).
fn candidate_files(ws: &Path, leaf: &str, scope: Option<&Path>) -> Vec<String> {
    let mut cmd = command("rg");
    cmd.args([
        "-F",
        "-w",
        "-l",
        "--glob",
        "!.git",
        "--glob",
        "!node_modules",
        "--glob",
        "!target",
        "--glob",
        "!dist",
        "--max-filesize",
        "2M",
        "--",
        leaf,
    ]);
    if let Some(sc) = scope {
        let rel = rel_of(ws, sc);
        if rel != "." {
            cmd.arg(rel);
        }
    }
    cmd.current_dir(ws);
    if let Ok(out) = run_capture(cmd, Duration::from_secs(15)) {
        if out.code == 0 || out.code == 1 {
            let mut files: Vec<String> = out
                .stdout
                .lines()
                .map(|l| l.trim().replace('\\', "/").trim_start_matches("./").to_string())
                .filter(|f| !f.is_empty() && lang_for(f).is_some_and(|l| l != Lang::Json))
                .collect();
            files.sort();
            files.dedup();
            return files;
        }
    }
    // Fallback: use the cached in-memory workspace identifier index.
    let root = scope.unwrap_or(ws);
    let h = hash_ident(leaf);
    scan_workspace_index(ws, root)
        .into_iter()
        .filter(|e| !e.manifest && e.idents.contains(&h))
        .map(|e| e.rel)
        .collect()
}

fn is_comment_or_string(kind: &str) -> bool {
    kind.contains("comment")
        || kind.contains("string")
        || matches!(kind, "char_literal" | "raw_string_literal" | "heredoc_body" | "regex")
}

fn is_ident_node(kind: &str) -> bool {
    matches!(
        kind,
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "simple_identifier"
            | "constant"
            | "name"
    )
}

fn is_def_node(node: Node) -> bool {
    let Some(parent) = node.parent() else { return false };
    let pk = parent.kind();
    let is_decl = matches!(
        pk,
        "function_item"
            | "function_signature_item"
            | "function_declaration"
            | "generator_function_declaration"
            | "function_definition"
            | "method_definition"
            | "method_declaration"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "type_item"
            | "const_item"
            | "static_item"
            | "mod_item"
            | "macro_definition"
            | "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration"
            | "class_definition"
            | "type_spec"
            | "type_alias"
            | "class_specifier"
            | "struct_specifier"
            | "method"
            | "singleton_method"
            | "constructor_declaration"
    );
    if !is_decl {
        return false;
    }
    parent
        .child_by_field_name("name")
        .is_some_and(|n| n.id() == node.id())
        || parent
            .child_by_field_name("declarator")
            .is_some_and(|n| n.id() == node.id())
}

/// The identifier a callee expression actually names: `obj.method` -> `method`, `a::b::c` -> `c`.
/// Returns the callee itself when it is not a member / path expression.
fn callee_leaf(c: Node) -> Node {
    let mut cur = c;
    loop {
        let next = match cur.kind() {
            "field_expression" | "selector_expression" => cur.child_by_field_name("field"),
            "member_expression" => cur.child_by_field_name("property"),
            "attribute" => cur.child_by_field_name("attribute"),
            "scoped_identifier" | "qualified_identifier" | "scoped_type_identifier" | "member_access_expression" => {
                cur.child_by_field_name("name")
            }
            "generic_function" => cur.child_by_field_name("function"),
            _ => None,
        };
        match next {
            Some(n) => cur = n,
            None => return cur,
        }
    }
}

/// A node inside a call's callee that is not the called name (the receiver `obj` of `obj.m()`, the
/// path prefix `Foo` of `Foo::new()`): a type when it looks like one, else a plain reference.
fn callee_prefix_kind(node: Node, src: &[u8]) -> RefKind {
    let upper = node.utf8_text(src).ok().and_then(|t| t.chars().next()).is_some_and(char::is_uppercase);
    if node.kind() == "type_identifier" || upper { RefKind::Type } else { RefKind::Ref }
}

fn classify_ref(node: Node, is_test_ctx: bool, src: &[u8]) -> RefKind {
    // Walk up a few ancestors to see how this identifier is used.
    let mut cur = node;
    for depth in 0..4 {
        let Some(p) = cur.parent() else { break };
        let pk = p.kind();
        if matches!(
            pk,
            "use_declaration"
                | "use_list"
                | "scoped_use_list"
                | "use_as_clause"
                | "import_statement"
                | "import_specifier"
                | "import_clause"
                | "named_imports"
                | "import_declaration"
                | "import_from_statement"
                | "using_directive"
                | "namespace_use_declaration"
                | "preproc_include"
                | "import_header"
        ) {
            return RefKind::Import;
        }
        if matches!(
            pk,
            "call_expression"
                | "method_invocation"
                | "invocation_expression"
                | "macro_invocation"
                | "call"
                | "new_expression"
                | "object_creation_expression"
                | "function_call_expression"
                | "member_call_expression"
                | "scoped_call_expression"
        ) {
            // Check whether our node is in the callee position (not an argument).
            let callee = p
                .child_by_field_name("function")
                .or_else(|| p.child_by_field_name("method"))
                .or_else(|| p.child_by_field_name("name"))
                .or_else(|| p.child_by_field_name("constructor"))
                .or_else(|| p.child_by_field_name("macro"))
                .or_else(|| p.named_child(0))
                .filter(|c| node.start_byte() >= c.start_byte() && node.end_byte() <= c.end_byte());
            if let Some(c) = callee {
                // Only the name being called is the call: not `Foo` in `Foo::new()` nor `T` in
                // `f::<T>()`. When the callee has an unfamiliar shape, keep calling it a call.
                let leaf = callee_leaf(c);
                let known_shape = leaf.id() != c.id() || is_ident_node(c.kind());
                if !known_shape || leaf.id() == node.id() {
                    return if is_test_ctx { RefKind::Test } else { RefKind::Call };
                }
                return callee_prefix_kind(node, src);
            }
        }
        if depth == 0
            && matches!(
                pk,
                "field_expression" | "member_expression" | "selector_expression" | "attribute"
            )
        {
            // Check if this field/member expression is itself the callee of a call!
            if let Some(gp) = p.parent() {
                if matches!(
                    gp.kind(),
                    "call_expression" | "call" | "invocation_expression" | "method_invocation"
                ) && gp
                    .named_child(0)
                    .is_some_and(|c| p.start_byte() >= c.start_byte() && p.end_byte() <= c.end_byte())
                {
                    // `obj.method()`: the accessed name is the call; the receiver `obj` is not.
                    let accessed = callee_leaf(p);
                    return if accessed.id() != node.id() && accessed.id() != p.id() {
                        callee_prefix_kind(node, src)
                    } else if is_test_ctx {
                        RefKind::Test
                    } else {
                        RefKind::Call
                    };
                }
            }
            return RefKind::Field;
        }
        if matches!(
            pk,
            "type_identifier"
                | "generic_type"
                | "scoped_type_identifier"
                | "type_annotation"
                | "type_reference"
                | "base_clause"
                | "impl_item"
                | "type_arguments"
                | "struct_expression"
        ) {
            return RefKind::Type;
        }
        cur = p;
    }
    if node.kind() == "type_identifier" {
        return RefKind::Type;
    }
    if is_test_ctx {
        RefKind::Test
    } else {
        RefKind::Ref
    }
}

fn is_test_symbol(rel: &str, sym: Option<&Sym>, doc: &Doc) -> bool {
    if is_test_path(rel) {
        return true;
    }
    let Some(s) = sym else { return false };
    let low = s.name.to_lowercase();
    if low.starts_with("test_") || low.ends_with("_test") {
        return true;
    }
    doc.lines
        .get(s.start..=s.end.min(s.start + 4))
        .is_some_and(|ls| {
            ls.iter().any(|l| {
                let t = l.trim_start();
                t.starts_with("#[test")
                    || t.starts_with("#[tokio::test")
                    || t.starts_with("@Test")
                    || t.starts_with("[Fact")
                    || t.starts_with("[Test")
            })
        })
}

fn scan_file_refs(rel: &str, full: &Path, leaf: &str, want_cont: Option<&str>, callers_only: bool) -> Option<(Doc, Vec<Hit>)> {
    let lang = lang_for(rel).filter(|l| *l != Lang::Json)?;
    let text = std::fs::read_to_string(full).ok()?;
    let tree = parse_tree(lang, &text)?;
    let doc = Doc::parse(&text);
    let syms = symbols(lang, &text);
    let src = text.as_bytes();
    let mut hits: Vec<Hit> = Vec::new();
    let mut seen_lines: HashSet<usize> = HashSet::new();

    // Iterative DFS over tree-sitter AST (avoids stack overflow on deeply nested files).
    let mut stack: Vec<Node> = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if is_comment_or_string(kind) {
            continue;
        }
        if is_ident_node(kind) {
            if let Ok(tok) = node.utf8_text(src) {
                if tok == leaf && !is_def_node(node) {
                    // Optional container check (`Foo::bar` -> check parent text mentions `Foo`).
                    if let Some(c) = want_cont {
                        // `a::b::leaf` / `a.leaf`: the nearest qualifier is what the call site spells.
                        let near = c.rsplit([':', '.']).find(|s| !s.is_empty()).unwrap_or(c);
                        let parent_ok = node
                            .parent()
                            .and_then(|p| p.utf8_text(src).ok())
                            .is_some_and(|pt| pt.contains(near));
                        if !parent_ok {
                            continue;
                        }
                    }
                    let row0 = node.start_position().row;
                    let enc = enclosing_symbol(&syms, row0);
                    let in_test = is_test_symbol(rel, enc, &doc);
                    let rkind = classify_ref(node, in_test, src);
                    if callers_only && !matches!(rkind, RefKind::Call | RefKind::Test) {
                        continue;
                    }
                    if seen_lines.insert(row0) {
                        let enc_label = enc.map(|s| {
                            format!(
                                "{} {} ({}..{})",
                                short_kind(&s.kind),
                                qualified(s),
                                s.start + 1,
                                s.end + 1
                            )
                        });
                        let raw_line = doc.lines.get(row0).map(String::as_str).unwrap_or("");
                        hits.push(Hit {
                            line: row0 + 1,
                            kind: rkind,
                            enclosing: enc_label,
                            enc_name: enc.map(qualified),
                            text: raw_line.trim().chars().take(140).collect(),
                        });
                    }
                }
            }
            continue;
        }
        // Push children in reverse order so DFS visits top-to-bottom.
        let count = node.child_count();
        for i in (0..count).rev() {
            if let Some(ch) = node.child(i as u32) {
                stack.push(ch);
            }
        }
    }
    if hits.is_empty() {
        return None;
    }
    hits.sort_by_key(|h| h.line);
    Some((doc, hits))
}

fn short_kind(k: &str) -> &str {
    match k {
        "function_item" | "function_declaration" | "function_definition" | "generator_function_declaration" => "fn",
        "method_definition" | "method_declaration" | "method" | "singleton_method" => "method",
        "struct_item" | "struct_specifier" => "struct",
        "class_declaration" | "abstract_class_declaration" | "class_definition" | "class_specifier" => "class",
        "impl_item" => "impl",
        "trait_item" | "interface_declaration" => "trait",
        "enum_item" | "enum_declaration" => "enum",
        "mod_item" => "mod",
        _ => k,
    }
}

fn collect_refs_parallel(
    ws: &Path,
    leaf: &str,
    want_cont: Option<&str>,
    scope: Option<&Path>,
    callers_only: bool,
) -> Vec<(String, PathBuf, Doc, Vec<Hit>)> {
    let files = candidate_files(ws, leaf, scope);
    if files.is_empty() {
        return Vec::new();
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8)
        .min(files.len());
    let out: std::sync::Mutex<Vec<(String, PathBuf, Doc, Vec<Hit>)>> = std::sync::Mutex::new(Vec::new());
    let chunk = files.len().div_ceil(workers).max(1);
    std::thread::scope(|s| {
        for part in files.chunks(chunk) {
            let out = &out;
            s.spawn(move || {
                let mut local = Vec::new();
                for rel in part {
                    let full = ws.join(rel);
                    if let Some((doc, hits)) = scan_file_refs(rel, &full, leaf, want_cont, callers_only) {
                        local.push((rel.clone(), full, doc, hits));
                    }
                }
                if !local.is_empty() {
                    if let Ok(mut g) = out.lock() {
                        g.extend(local);
                    }
                }
            });
        }
    });
    let mut res = out.into_inner().unwrap_or_default();
    // Production source first, tests second, alphabetical within each group.
    res.sort_by(|a, b| is_test_path(&a.0).cmp(&is_test_path(&b.0)).then_with(|| a.0.cmp(&b.0)));
    res
}

/// Extract outgoing call targets and referenced type identifiers from a symbol's AST subtree.
fn extract_callees(lang: Lang, text: &str, start_row: usize, end_row: usize, self_name: &str) -> (Vec<String>, Vec<String>) {
    let Some(tree) = parse_tree(lang, text) else { return (Vec::new(), Vec::new()) };
    let src = text.as_bytes();
    let mut calls: Vec<String> = Vec::new();
    let mut types: Vec<String> = Vec::new();
    let mut seen_calls: HashSet<String> = HashSet::new();
    let mut seen_types: HashSet<String> = HashSet::new();

    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let srow = node.start_position().row;
        let erow = node.end_position().row;
        if erow < start_row || srow > end_row {
            continue;
        }
        let kind = node.kind();
        if is_comment_or_string(kind) {
            continue;
        }
        if matches!(
            kind,
            "call_expression"
                | "method_invocation"
                | "invocation_expression"
                | "macro_invocation"
                | "call"
                | "new_expression"
                | "function_call_expression"
                | "member_call_expression"
        ) {
            let callee_node = node
                .child_by_field_name("function")
                .or_else(|| node.child_by_field_name("method"))
                .or_else(|| node.child_by_field_name("name"))
                .or_else(|| node.child_by_field_name("constructor"))
                .or_else(|| node.child_by_field_name("macro"))
                .or_else(|| node.named_child(0));
            if let Some(cn) = callee_node {
                if let Ok(raw) = cn.utf8_text(src) {
                    let leaf = raw
                        .trim()
                        .rsplit(['.', ':', '>'])
                        .next()
                        .unwrap_or("")
                        .trim_end_matches('!')
                        .trim();
                    if leaf.len() >= 2
                        && leaf != self_name
                        && leaf.chars().all(|c| c.is_alphanumeric() || c == '_')
                        && seen_calls.insert(leaf.to_string())
                    {
                        calls.push(leaf.to_string());
                    }
                }
            }
        } else if kind == "type_identifier" {
            if let Ok(tok) = node.utf8_text(src) {
                if tok.len() >= 2 && tok != self_name && seen_types.insert(tok.to_string()) {
                    types.push(tok.to_string());
                }
            }
        }
        let count = node.child_count();
        for i in (0..count).rev() {
            if let Some(ch) = node.child(i as u32) {
                stack.push(ch);
            }
        }
    }
    (calls, types)
}

/// Find covering test files & test function names for a file or symbol (reused by `check { test_for }`).
pub(crate) fn find_tests_for(ws: &Path, target: &str, cwd: Option<&Path>) -> (Vec<String>, Vec<String>) {
    let mut test_files: Vec<String> = Vec::new();
    let mut test_names: Vec<String> = Vec::new();
    let mut seen_f: HashSet<String> = HashSet::new();
    let mut seen_n: HashSet<String> = HashSet::new();

    // Check if `target` is an existing file path first.
    let mut symbols_to_trace: Vec<String> = Vec::new();
    if let Ok((full, _)) = resolve_existing(ws, cwd, target, true, false) {
        let rel = rel_of(ws, &full);
        if is_test_path(&rel) && seen_f.insert(rel.clone()) {
            test_files.push(rel.clone());
        }
        if let Some(stem) = full.file_stem().and_then(|s| s.to_str()) {
            symbols_to_trace.push(stem.to_string());
            // Find any test file whose name mentions the file stem.
            let idx = scan_workspace_index(ws, ws);
            for e in &idx {
                if is_test_path(&e.rel) && e.rel.to_lowercase().contains(&stem.to_lowercase()) && seen_f.insert(e.rel.clone()) {
                    test_files.push(e.rel.clone());
                }
            }
        }
        if let (Some(lang), Ok(text)) = (lang_for(&rel).filter(|l| *l != Lang::Json), std::fs::read_to_string(&full)) {
            let doc = Doc::parse(&text);
            let syms = symbols(lang, &text);
            for s in &syms {
                if is_test_symbol(&rel, Some(s), &doc) && seen_n.insert(s.name.clone()) {
                    test_names.push(s.name.clone());
                    if seen_f.insert(rel.clone()) {
                        test_files.push(rel.clone());
                    }
                }
            }
            // Pick up to 4 notable top-level symbols from this file to find callers in tests.
            for s in syms.iter().filter(|s| s.depth == 0 && s.name.len() >= 4).take(4) {
                if !symbols_to_trace.contains(&s.name) {
                    symbols_to_trace.push(s.name.clone());
                }
            }
        }
    } else {
        let (_, leaf) = split_sym_query(target);
        symbols_to_trace.push(leaf.to_string());
    }

    for sym in symbols_to_trace.iter().take(4) {
        let refs = collect_refs_parallel(ws, sym, None, None, false);
        for (rel, _, _, hits) in refs {
            for h in hits {
                if h.kind == RefKind::Test || is_test_path(&rel) {
                    if seen_f.insert(rel.clone()) {
                        test_files.push(rel.clone());
                    }
                    if let Some(enc) = h.enclosing {
                        // Extract function name from `"fn foo_test (10..20)"`
                        if let Some(name) = enc.split_whitespace().nth(1) {
                            let clean = name.rsplit("::").next().unwrap_or(name);
                            if seen_n.insert(clean.to_string()) {
                                test_names.push(clean.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    (test_files, test_names)
}

/// `(file, line, enclosing)` of a call site.
type Site = (String, usize, String);

/// Direct callers of `leaf` split into production and test sites, plus `(file, enclosing)` of tests
/// that reach it through one of its production callers (only searched when direct tests are few).
fn impact_data(ws: &Path, leaf: &str, want_cont: Option<&str>, scope: Option<&Path>) -> (Vec<Site>, Vec<Site>, Vec<(String, String)>) {
    let grouped = collect_refs_parallel(ws, leaf, want_cont, scope, true);
    let mut prod_callers: Vec<Site> = Vec::new();
    let mut test_callers: Vec<Site> = Vec::new();
    let mut caller_names: Vec<String> = Vec::new();
    for (rel, _, _, hits) in &grouped {
        for h in hits {
            let who = h.enclosing.clone().unwrap_or_else(|| format!("line {}", h.line));
            if h.kind == RefKind::Test || is_test_path(rel) {
                test_callers.push((rel.clone(), h.line, who));
            } else {
                if let Some(enc) = &h.enclosing {
                    if let Some(nm) = enc.split_whitespace().nth(1) {
                        let clean = nm.rsplit("::").next().unwrap_or(nm).to_string();
                        if !caller_names.contains(&clean) {
                            caller_names.push(clean);
                        }
                    }
                }
                prod_callers.push((rel.clone(), h.line, who));
            }
        }
    }
    // 1-hop test discovery via direct callers if no direct test callers found.
    let mut indirect_tests: Vec<(String, String)> = Vec::new();
    if test_callers.len() < 5 {
        for cn in caller_names.iter().take(5) {
            let sub = collect_refs_parallel(ws, cn, None, None, false);
            for (rel, _, _, hits) in sub {
                for h in hits {
                    if h.kind == RefKind::Test || is_test_path(&rel) {
                        let label = h.enclosing.unwrap_or_else(|| format!("line {}", h.line));
                        let pair = (rel.clone(), label);
                        if !indirect_tests.contains(&pair) {
                            indirect_tests.push(pair);
                        }
                    }
                }
            }
        }
    }
    (prod_callers, test_callers, indirect_tests)
}

/// Structured `xref` for scripts (`vx.json.xref`): the same engine as [`xref_budget`], returned as
/// data. `def` -> `{defs}`, `refs`/`callers` -> `{hits, truncated}`, `callees` -> `{calls, types, text}`,
/// `impact` -> `{callers, tests, suggested_cmd, text}`.
#[allow(dead_code)] // `vx run` only
pub(crate) fn xref_json(
    ws: &Path,
    symbol: &str,
    mode: &str,
    path: Option<&str>,
    cwd: Option<&Path>,
    limit: usize,
) -> Result<Value, String> {
    let symbol = symbol.trim();
    if symbol.is_empty() {
        return Err("empty `symbol`".into());
    }
    let mode = mode.trim().to_ascii_lowercase();
    let scope_full = match path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => Some(resolve_existing(ws, cwd, p, true, true)?.0),
        None => None,
    };
    let scope_rel = scope_full.as_deref().map(|p| rel_of(ws, p));
    let (want_cont, leaf) = split_sym_query(symbol);
    let limit = limit.clamp(1, 300);
    match mode.as_str() {
        "def" | "definition" | "defs" => {
            let entries = scan_workspace_index(ws, scope_full.as_deref().unwrap_or(ws));
            let found = find_defs(&entries, symbol, scope_rel.as_deref());
            let mut by_file: BTreeMap<&str, Vec<&Sym>> = BTreeMap::new();
            for (rel, sym) in &found {
                by_file.entry(rel).or_default().push(sym);
            }
            for (rel, syms) in &by_file {
                let full = ws.join(rel);
                if let Some(doc) = std::fs::read_to_string(&full).ok().map(|t| Doc::parse(&t)) {
                    let rows: Vec<usize> = syms.iter().map(|s| s.start).collect();
                    journal::note_shown(&full, &doc, &rows);
                }
            }
            let defs: Vec<Value> = found
                .iter()
                .take(limit)
                .map(|(rel, s)| {
                    json!({ "file": rel, "line": s.start + 1, "end": s.end + 1, "kind": short_kind(&s.kind), "name": qualified(s), "sig": s.sig })
                })
                .collect();
            Ok(json!({ "defs": defs }))
        }
        "" | "refs" | "references" | "callers" => {
            let grouped = collect_refs_parallel(ws, leaf, want_cont, scope_full.as_deref(), mode == "callers");
            let total: usize = grouped.iter().map(|g| g.3.len()).sum();
            let mut out: Vec<Value> = Vec::new();
            for (rel, full, doc, hits) in &grouped {
                let room = limit.saturating_sub(out.len());
                if room == 0 {
                    break;
                }
                let take: Vec<&Hit> = hits.iter().take(room).collect();
                let rows: Vec<usize> = take.iter().map(|h| h.line - 1).collect();
                let rev = journal::note_shown(full, doc, &rows).unwrap_or(0);
                out.extend(take.iter().map(|h| {
                    json!({ "file": rel, "rev": rev, "line": h.line, "role": h.kind.tag(), "fn": h.enc_name, "text": h.text })
                }));
            }
            Ok(json!({ "hits": out, "truncated": total > limit }))
        }
        "callees" => {
            let entries = scan_workspace_index(ws, ws);
            let defs = find_defs(&entries, symbol, scope_rel.as_deref());
            let Some((def_rel, def_sym)) = defs.first().copied() else {
                return Err(format!("symbol `{symbol}` not found in workspace (pass `path` to narrow)"));
            };
            let lang = lang_for(def_rel).ok_or_else(|| format!("unsupported language for {def_rel}"))?;
            let text = std::fs::read_to_string(ws.join(def_rel)).map_err(|e| format!("cannot read {def_rel}: {e}"))?;
            let (calls, types) = extract_callees(lang, &text, def_sym.start, def_sym.end, &def_sym.name);
            let rendered = xref_budget(ws, symbol, "callees", path, cwd, limit, output_budget())?;
            Ok(json!({ "calls": calls, "types": types, "text": rendered }))
        }
        "impact" => {
            let (prod, tests, indirect) = impact_data(ws, leaf, want_cont, scope_full.as_deref());
            let callers: Vec<Value> = prod
                .iter()
                .take(limit)
                .map(|(file, line, who)| json!({ "file": file, "line": line, "fn": who.split_whitespace().nth(1) }))
                .collect();
            let mut names: Vec<String> = tests.iter().map(|(f, l, who)| format!("{f}:{l} ({who})")).collect();
            names.extend(indirect.iter().map(|(f, who)| format!("{f} ({who})")));
            let cmd = (!names.is_empty()).then(|| format!("check {{\"test_for\": \"{symbol}\"}}"));
            let rendered = xref_budget(ws, symbol, "impact", path, cwd, limit, output_budget())?;
            Ok(json!({ "callers": callers, "tests": names, "suggested_cmd": cmd, "text": rendered }))
        }
        other => Err(format!("unknown xref mode `{other}` (def|refs|callers|callees|impact)")),
    }
}

/// Zero-LSP cross-reference query (`def` | `refs` | `callers` | `callees` | `impact`).
pub fn xref(
    ws: &Path,
    symbol: &str,
    mode: &str,
    path: Option<&str>,
    cwd: Option<&Path>,
    limit: usize,
) -> Result<String, String> {
    xref_budget(ws, symbol, mode, path, cwd, limit, output_budget())
}

pub(crate) fn xref_budget(
    ws: &Path,
    symbol: &str,
    mode: &str,
    path: Option<&str>,
    cwd: Option<&Path>,
    limit: usize,
    budget: usize,
) -> Result<String, String> {
    let symbol = symbol.trim();
    if symbol.is_empty() {
        return Err("empty `symbol`".into());
    }
    let mode = mode.trim().to_ascii_lowercase();
    let mode = if mode.is_empty() { "refs" } else { mode.as_str() };
    let scope_full = match path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => Some(resolve_existing(ws, cwd, p, true, true)?.0),
        None => None,
    };
    let scope_rel = scope_full.as_deref().map(|p| rel_of(ws, p));
    let (want_cont, leaf) = split_sym_query(symbol);
    let limit = limit.clamp(1, 300);

    match mode {
        "def" | "definition" | "defs" => {
            let entries = scan_workspace_index(ws, scope_full.as_deref().unwrap_or(ws));
            let defs = find_defs(&entries, symbol, scope_rel.as_deref());
            if defs.is_empty() {
                return Ok(format!("No definitions found for `{symbol}`."));
            }
            let explicit_hashes = use_explicit_hashes(false);
            let total_defs = defs.len();
            let mut out = format!("# Definitions of `{symbol}` ({} found)\n", defs.len());
            let mut by_file: BTreeMap<&str, Vec<&Sym>> = BTreeMap::new();
            for (rel, sym) in defs {
                by_file.entry(rel).or_default().push(sym);
            }
            let mut shown = 0usize;
            for (rel, syms) in by_file {
                let full = ws.join(rel);
                let doc_opt = std::fs::read_to_string(&full).ok().map(|t| Doc::parse(&t));
                let rows: Vec<usize> = syms.iter().map(|s| s.start).collect();
                let rev_tag = doc_opt
                    .as_ref()
                    .and_then(|d| journal::note_shown(&full, d, &rows))
                    .map(|r| format!(" @r{r}"))
                    .unwrap_or_default();
                let header = format!("# {rel}{rev_tag}\n");
                if out.len() + header.len() + 100 > budget {
                    out.push_str(&format!("…[+{} more definition(s) omitted; narrow with `path`]\n", total_defs - shown));
                    break;
                }
                out.push_str(&header);
                for s in syms {
                    if shown >= limit || out.len() + 160 > budget {
                        out.push_str(&format!("…[+{} more definition(s) omitted; narrow with `path` or raise `limit`]\n", total_defs - shown));
                        return Ok(out);
                    }
                    let line = if let Some(ref d) = doc_opt {
                        format!(
                            "  [{}..{}] {}\n",
                            if explicit_hashes { d.anchor(s.start) } else { (s.start + 1).to_string() },
                            if explicit_hashes { d.anchor(s.end) } else { (s.end + 1).to_string() },
                            s.sig
                        )
                    } else {
                        format!("  [{}..{}] {}\n", s.start + 1, s.end + 1, s.sig)
                    };
                    out.push_str(&line);
                    shown += 1;
                }
            }
            Ok(out)
        }
        "refs" | "references" | "callers" => {
            let callers_only = mode == "callers";
            let grouped = collect_refs_parallel(ws, leaf, want_cont, scope_full.as_deref(), callers_only);
            let total_hits: usize = grouped.iter().map(|(_, _, _, h)| h.len()).sum();
            if total_hits == 0 {
                return Ok(format!(
                    "No {} found for `{symbol}`.",
                    if callers_only { "callers" } else { "references" }
                ));
            }
            let explicit_hashes = use_explicit_hashes(false);
            let mut out = format!(
                "# {} of `{symbol}` ({total_hits} hit(s) in {} file(s))\n",
                if callers_only { "Callers" } else { "References" },
                grouped.len()
            );
            let mut shown = 0usize;
            for (rel, full, doc, hits) in &grouped {
                let mut rows = Vec::new();
                let mut body = String::new();
                let mut capped = false;
                for h in hits {
                    if shown >= limit || out.len() + body.len() + 180 > budget {
                        capped = true;
                        break;
                    }
                    let enc = h
                        .enclosing
                        .as_deref()
                        .map(|e| format!(" in {e}"))
                        .unwrap_or_default();
                    let prefix = if explicit_hashes {
                        show_line_fmt(doc, h.line - 1, true)
                            .split('|')
                            .next()
                            .unwrap_or("")
                            .to_string()
                    } else {
                        h.line.to_string()
                    };
                    body.push_str(&format!("{prefix}| [{}{enc}] {}\n", h.kind.tag(), h.text));
                    rows.push(h.line - 1);
                    shown += 1;
                }
                if !body.is_empty() {
                    let rev_tag = journal::note_shown(full, doc, &rows)
                        .map(|r| format!(" @r{r}"))
                        .unwrap_or_default();
                    out.push_str(&format!("# {rel}{rev_tag}\n{body}"));
                }
                if capped {
                    out.push_str(&format!("…[+{} more hit(s) omitted; narrow with `path` or raise `limit`]\n", total_hits - shown));
                    break;
                }
            }
            Ok(out)
        }
        "callees" => {
            let entries = scan_workspace_index(ws, ws);
            let defs = find_defs(&entries, symbol, scope_rel.as_deref());
            let Some((def_rel, def_sym)) = defs.first().copied() else {
                return Err(format!("symbol `{symbol}` not found in workspace (pass `path` to narrow)"));
            };
            let full = ws.join(def_rel);
            let lang = lang_for(def_rel).ok_or_else(|| format!("unsupported language for {def_rel}"))?;
            let text = std::fs::read_to_string(&full).map_err(|e| format!("cannot read {def_rel}: {e}"))?;
            let (calls, types) = extract_callees(lang, &text, def_sym.start, def_sym.end, &def_sym.name);

            // Index workspace symbol definitions by leaf name for fast resolution.
            let mut def_map: HashMap<&str, Vec<(&str, &Sym)>> = HashMap::new();
            for e in &entries {
                if e.manifest {
                    continue;
                }
                for s in &e.syms {
                    def_map.entry(s.name.as_str()).or_default().push((e.rel.as_str(), s));
                }
            }

            let mut out = format!(
                "# Callees of `{}` ({def_rel}:{}..{})\n",
                qualified(def_sym),
                def_sym.start + 1,
                def_sym.end + 1
            );
            let mut resolved_lines: Vec<String> = Vec::new();
            let mut external: Vec<String> = Vec::new();
            for name in calls.iter().chain(types.iter()) {
                if let Some(targets) = def_map.get(name.as_str()) {
                    for (r, s) in targets.iter().take(2) {
                        resolved_lines.push(format!(
                            "  {name} -> {r}:{}..{}  {}\n",
                            s.start + 1,
                            s.end + 1,
                            s.sig
                        ));
                    }
                } else if !external.contains(name) {
                    external.push(name.clone());
                }
            }
            if resolved_lines.is_empty() {
                out.push_str("(no workspace-defined callees found)\n");
            } else {
                out.push_str("Workspace definitions referenced:\n");
                for l in resolved_lines.iter().take(limit) {
                    if out.len() + l.len() + 120 > budget {
                        out.push_str("…[budget reached]\n");
                        break;
                    }
                    out.push_str(l);
                }
            }
            if !external.is_empty() {
                let shown: Vec<&str> = external.iter().take(20).map(String::as_str).collect();
                let more = if external.len() > 20 { format!(" +{}", external.len() - 20) } else { String::new() };
                out.push_str(&format!("External/stdlib calls: {}{more}\n", shown.join(", ")));
            }
            Ok(out)
        }
        "impact" => {
            let entries = scan_workspace_index(ws, ws);
            let defs = find_defs(&entries, symbol, scope_rel.as_deref());
            let (prod_callers, test_callers, indirect_tests) = impact_data(ws, leaf, want_cont, scope_full.as_deref());

            let mut out = format!("# Impact analysis for `{symbol}`\n");
            if !defs.is_empty() {
                let dlist: Vec<String> = defs.iter().take(4).map(|(r, s)| format!("{r}:{}..{}", s.start + 1, s.end + 1)).collect();
                out.push_str(&format!("Defined at: {}\n", dlist.join(", ")));
            }
            out.push_str(&format!(
                "Direct callers: {} production, {} test\n",
                prod_callers.len(),
                test_callers.len()
            ));
            let mut shown_callers = 0usize;
            for (rel, ln, who) in prod_callers.iter().take(20) {
                let line = format!("  [CALL] {rel}:{ln} ({who})\n");
                if out.len() + line.len() + 300 > budget {
                    break;
                }
                out.push_str(&line);
                shown_callers += 1;
            }
            if prod_callers.len() > shown_callers {
                out.push_str(&format!("  …[+{} more caller(s); use `callers` with `path`/`limit`]\n", prod_callers.len() - shown_callers));
            }
            if !test_callers.is_empty() || !indirect_tests.is_empty() {
                out.push_str("Covering tests:\n");
                for (rel, ln, who) in test_callers.iter().take(12) {
                    out.push_str(&format!("  [TEST] {rel}:{ln} ({who})\n"));
                }
                if test_callers.len() > 12 {
                    out.push_str(&format!("  …[+{} more test caller(s)]\n", test_callers.len() - 12));
                }
                for (rel, who) in indirect_tests.iter().take(8) {
                    out.push_str(&format!("  [TEST 1-hop] {rel} ({who})\n"));
                }
                if indirect_tests.len() > 8 {
                    out.push_str(&format!("  …[+{} more 1-hop test(s)]\n", indirect_tests.len() - 8));
                }
            } else {
                out.push_str("Covering tests: none directly referencing this symbol.\n");
            }
            out.push_str(&format!("Tip: run targeted tests with `check {{\"test_for\": \"{symbol}\"}}`\n"));
            Ok(out)
        }
        other => Err(format!("unknown xref mode `{other}` (def|refs|callers|callees|impact)")),
    }
}
