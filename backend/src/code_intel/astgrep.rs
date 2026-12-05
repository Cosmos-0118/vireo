//! In-process structural search / rewrite (ast-grep patterns) over the tree-sitter grammars that
//! are already linked for outlines and symbol edits. This replaces shelling out to a separate
//! ~55 MB `ast-grep.exe`; the external CLI is only used for languages not built in.

use ast_grep_core::matcher::{KindMatcher, MatcherExt, PatternBuilder};
use ast_grep_core::replacer::TemplateFix;
use ast_grep_core::tree_sitter::{LanguageExt, StrDoc, TSLanguage};
use ast_grep_core::{Language, Pattern, PatternError};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::doc::{line_hash, Doc};
use super::journal::{self, UndoEntry};
use super::patch_parse::{AnchorKind, FileOp, Hunk};
use super::symbols::{lang_for, ts_language, Lang};
use super::util::{ignored_dir, rel_of};

/// Files larger than this are skipped (minified bundles, generated code).
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// One file's result: (relative path, matches as (line, text), edits written, optional staged FileOp).
type FileHits = (String, Vec<(usize, String)>, usize, Option<FileOp>);

#[derive(Clone, Default, Debug)]
pub(crate) struct AstFilters<'a> {
    pub inside: Option<&'a str>,
    pub has: Option<&'a str>,
    pub not: Option<&'a str>,
    pub kind: Option<&'a str>,
}

#[derive(Clone, Copy)]
struct SgLang(Lang);

impl SgLang {
    /// Languages where `$` is not a valid identifier character get metavariables rewritten to
    /// this placeholder before parsing (same choice as ast-grep's own language definitions).
    fn expando(self) -> char {
        match self.0 {
            Lang::Rust | Lang::Py | Lang::Go | Lang::CSharp | Lang::Java | Lang::C | Lang::Cpp | Lang::Ruby | Lang::Php | Lang::Kotlin => 'µ',
            Lang::Ts | Lang::Tsx | Lang::Js | Lang::Json | Lang::Bash => '$',
        }
    }
}

impl Language for SgLang {
    fn kind_to_id(&self, kind: &str) -> u16 {
        self.get_ts_language().id_for_node_kind(kind, true)
    }
    fn field_to_id(&self, field: &str) -> Option<u16> {
        self.get_ts_language()
            .field_id_for_name(field)
            .map(|f| f.get())
    }
    fn expando_char(&self) -> char {
        self.expando()
    }
    fn pre_process_pattern<'q>(&self, query: &'q str) -> Cow<'q, str> {
        let expando = self.expando();
        if expando == '$' {
            return Cow::Borrowed(query);
        }
        // `$A`, `$$A`, `$$$A` and the anonymous `$$$` become expando-prefixed identifiers.
        let mut out = String::with_capacity(query.len());
        let mut dollars = 0usize;
        for c in query.chars() {
            if c == '$' {
                dollars += 1;
                continue;
            }
            let sigil = if matches!(c, 'A'..='Z' | '_') || dollars == 3 {
                expando
            } else {
                '$'
            };
            out.extend(std::iter::repeat_n(sigil, dollars));
            dollars = 0;
            out.push(c);
        }
        let sigil = if dollars == 3 { expando } else { '$' };
        out.extend(std::iter::repeat_n(sigil, dollars));
        Cow::Owned(out)
    }
    fn build_pattern(&self, builder: &PatternBuilder) -> Result<Pattern, PatternError> {
        builder.build(|src| StrDoc::try_new(src, *self))
    }
}

impl LanguageExt for SgLang {
    fn get_ts_language(&self) -> TSLanguage {
        ts_language(self.0)
    }
}

const ALL: [Lang; Lang::ALL.len()] = Lang::ALL;

/// Map an ast-grep `-l` name to built-in languages. `None` = not built in (use the external CLI).
pub(crate) fn builtin_langs(name: Option<&str>) -> Option<Vec<Lang>> {
    let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) else {
        return Some(ALL.to_vec());
    };
    Some(match name.to_ascii_lowercase().as_str() {
        "rust" | "rs" => vec![Lang::Rust],
        "typescript" | "ts" => vec![Lang::Ts],
        "tsx" => vec![Lang::Tsx],
        "javascript" | "js" | "jsx" => vec![Lang::Js],
        "python" | "py" => vec![Lang::Py],
        "go" | "golang" => vec![Lang::Go],
        "json" => vec![Lang::Json],
        "csharp" | "c#" | "cs" => vec![Lang::CSharp],
        "java" => vec![Lang::Java],
        "c" => vec![Lang::C],
        "cpp" | "c++" | "cc" | "cxx" => vec![Lang::Cpp],
        "ruby" | "rb" => vec![Lang::Ruby],
        "php" => vec![Lang::Php],
        "kotlin" | "kt" => vec![Lang::Kotlin],
        "bash" | "sh" | "shell" => vec![Lang::Bash],
        _ => return None,
    })
}

/// One match: workspace-relative file, 1-based line, and the full source line it starts on.
pub(crate) type Match = (String, usize, String);

pub(crate) struct Outcome {
    pub matches: Vec<Match>,
    /// Files rewritten, with the number of replacements in each (empty unless rewriting).
    pub rewritten: Vec<(String, usize)>,
    /// Staged FileOps when `stage_only` is true (e.g. `ast { rewrite, dry_run: true }`).
    pub staged_ops: Vec<FileOp>,
    /// Candidate files that were parsed and matched against the pattern.
    pub files_scanned: usize,
    /// Languages of the scanned files (the requested languages when nothing was scanned).
    pub langs_tried: Vec<&'static str>,
    /// Why a zero-match result may be the pattern's fault: it parsed with errors / missing nodes
    /// in a scanned language.
    pub pattern_syntax_warnings: Vec<String>,
}

pub(crate) fn lang_name(l: Lang) -> &'static str {
    match l {
        Lang::Rust => "rust",
        Lang::Ts => "typescript",
        Lang::Tsx => "tsx",
        Lang::Js => "javascript",
        Lang::Py => "python",
        Lang::Go => "go",
        Lang::Json => "json",
        Lang::CSharp => "csharp",
        Lang::Java => "java",
        Lang::C => "c",
        Lang::Cpp => "cpp",
        Lang::Ruby => "ruby",
        Lang::Php => "php",
        Lang::Kotlin => "kotlin",
        Lang::Bash => "bash",
    }
}

/// Does `pat` (metavariables already rewritten for `lang`) parse as a complete construct? A pattern
/// like `pub fn $NAME($$$)` is only a signature (no body), so it matches nothing in real code.
fn pattern_is_incomplete(lang: Lang, pat: &str) -> bool {
    let Some(tree) = super::symbols::parse_tree(lang, pat) else { return false };
    let mut errs = Vec::new();
    if let Some(found) = super::symbols::syntax_errors(Some(lang), pat) {
        errs = found;
    }
    // A bare expression has no trailing `;` at the top level: that alone is not a problem.
    if errs.iter().any(|(_, m)| m != "missing `;`") {
        return true;
    }
    let root = tree.root_node();
    matches!(root.named_child(0).map(|n| n.kind()), Some("function_signature_item"))
}

struct CompiledLang {
    lang: Lang,
    pat: Option<Pattern>,
    kind_matcher: Option<KindMatcher>,
    kind_filter: Option<String>,
    inside: Option<Pattern>,
    has: Option<Pattern>,
    not: Option<Pattern>,
    fix: Option<TemplateFix>,
}

/// Search (and optionally rewrite or stage rewrites) `target` (a file or directory inside `ws`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    ws: &Path,
    target: &Path,
    langs: &[Lang],
    pattern: &str,
    rewrite: Option<&str>,
    filters: &AstFilters<'_>,
    stage_only: bool,
) -> Result<Outcome, String> {
    let pat_str = pattern.trim();
    let kind_str = filters.kind.map(str::trim).filter(|k| !k.is_empty());
    if pat_str.is_empty() && kind_str.is_none() {
        return Err("empty pattern (provide `pattern` or `kind`)".into());
    }
    let compile_opt = |opt: Option<&str>, l: Lang, label: &str| -> Result<Option<Pattern>, String> {
        let Some(s) = opt.map(str::trim).filter(|s| !s.is_empty()) else { return Ok(None) };
        Pattern::try_new(s, SgLang(l))
            .map(Some)
            .map_err(|e| format!("invalid `{label}` pattern: {e}"))
    };

    // Compile the pattern once per language; a pattern that parses in no requested language is
    // a user error worth reporting.
    let mut compiled: Vec<CompiledLang> = Vec::new();
    let mut first_err = None;
    for &l in langs {
        let pat = if !pat_str.is_empty() {
            match Pattern::try_new(pat_str, SgLang(l)) {
                Ok(p) => Some(p),
                Err(e) => {
                    first_err.get_or_insert(e.to_string());
                    continue;
                }
            }
        } else {
            None
        };
        let kind_matcher = if pat.is_none() {
            kind_str.map(|k| KindMatcher::new(k, SgLang(l)))
        } else {
            None
        };
        let inside = match compile_opt(filters.inside, l, "inside") {
            Ok(p) => p,
            Err(e) => {
                first_err.get_or_insert(e);
                continue;
            }
        };
        let has = match compile_opt(filters.has, l, "has") {
            Ok(p) => p,
            Err(e) => {
                first_err.get_or_insert(e);
                continue;
            }
        };
        let not = match compile_opt(filters.not, l, "not") {
            Ok(p) => p,
            Err(e) => {
                first_err.get_or_insert(e);
                continue;
            }
        };
        let fix = match rewrite {
            Some(r) => Some(
                TemplateFix::try_new(r, &SgLang(l))
                    .map_err(|e| format!("invalid rewrite: {e}"))?,
            ),
            None => None,
        };
        compiled.push(CompiledLang {
            lang: l,
            pat,
            kind_matcher,
            kind_filter: kind_str.map(str::to_string),
            inside,
            has,
            not,
            fix,
        });
    }
    if compiled.is_empty() {
        return Err(format!(
            "pattern does not parse: {}",
            first_err.unwrap_or_default()
        ));
    }

    let files = collect_files(target, &compiled.iter().map(|c| c.lang).collect::<Vec<_>>());
    let mut langs_tried: Vec<Lang> = Vec::new();
    for (_, l) in &files {
        if !langs_tried.contains(l) {
            langs_tried.push(*l);
        }
    }
    if langs_tried.is_empty() {
        langs_tried = compiled.iter().map(|c| c.lang).collect();
    }
    let mut pattern_syntax_warnings: Vec<String> = Vec::new();
    if !pat_str.is_empty() {
        for &l in &langs_tried {
            let processed = SgLang(l).pre_process_pattern(pat_str);
            if pattern_is_incomplete(l, &processed) {
                pattern_syntax_warnings.push(format!(
                    "Warning: pattern `{pat_str}` parsed with incomplete syntax in {} (try including a body `{{ $$$ }}` or using `kind` filter).",
                    lang_name(l)
                ));
            }
        }
    }
    let files_scanned = files.len();
    let results: Mutex<Vec<FileHits>> = Mutex::new(Vec::new());
    let write_err: Mutex<Option<String>> = Mutex::new(None);
    // (path, rel, original text, new text) of every file rewritten, for rollback + journal + undo.
    let written: Mutex<Vec<(PathBuf, String, String, String)>> = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);
    let chunk = files.len().div_ceil(workers).max(1);
    std::thread::scope(|s| {
        for part in files.chunks(chunk) {
            let (compiled, results, write_err, written) = (&compiled, &results, &write_err, &written);
            s.spawn(move || {
                for (path, lang) in part {
                    let Some(spec) = compiled.iter().find(|c| c.lang == *lang) else {
                        continue;
                    };
                    let Ok(src) = std::fs::read_to_string(path) else {
                        continue;
                    };
                    let rel = rel_of(ws, path);
                    match scan_file(&rel, &src, spec, stage_only) {
                        Some((found, Some(new_src), edits, staged)) => {
                            if stage_only {
                                results.lock().unwrap().push((rel, found, 0, staged));
                                continue;
                            }
                            if write_err.lock().unwrap().is_some() {
                                continue; // a write already failed: stop touching files
                            }
                            if let Err(e) = std::fs::write(path, new_src.as_bytes()) {
                                write_err
                                    .lock()
                                    .unwrap()
                                    .get_or_insert(format!("cannot write {rel}: {e}"));
                                continue;
                            }
                            written.lock().unwrap().push((path.clone(), rel.clone(), src.clone(), new_src));
                            results.lock().unwrap().push((rel, found, edits, None));
                        }
                        Some((found, None, _, staged)) => {
                            results.lock().unwrap().push((rel, found, 0, staged));
                        }
                        None => {}
                    }
                }
            });
        }
    });
    if let Some(e) = write_err.into_inner().unwrap() {
        let undone = written.into_inner().unwrap();
        let n = undone.len();
        for (p, _, original, _) in undone {
            let _ = std::fs::write(p, original.as_bytes());
        }
        return Err(if n > 0 { format!("{e}; rolled back {n} file(s) already rewritten") } else { e });
    }
    let written = written.into_inner().unwrap();
    if !written.is_empty() {
        let mut undo_files: Vec<UndoEntry> = Vec::with_capacity(written.len());
        for (p, rel, old_s, new_s) in written {
            journal::record(&p, &old_s, &new_s, None);
            undo_files.push(UndoEntry {
                full: p,
                rel,
                before: Some(old_s.into_bytes()),
                after: Some(new_s.into_bytes()),
            });
        }
        journal::record_undo(ws, format!("ast rewrite ({} file(s))", undo_files.len()), undo_files);
    }
    let mut results = results.into_inner().unwrap();
    results.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Outcome {
        matches: Vec::new(),
        rewritten: Vec::new(),
        staged_ops: Vec::new(),
        files_scanned,
        langs_tried: langs_tried.iter().map(|l| lang_name(*l)).collect(),
        pattern_syntax_warnings,
    };
    for (rel, found, edits, staged) in results {
        if edits > 0 {
            out.rewritten.push((rel.clone(), edits));
        }
        if let Some(op) = staged {
            out.staged_ops.push(op);
        }
        out.matches
            .extend(found.into_iter().map(|(l, t)| (rel.clone(), l, t)));
    }
    Ok(out)
}

fn passes_filters<D: ast_grep_core::Doc>(m: &ast_grep_core::NodeMatch<'_, D>, spec: &CompiledLang) -> bool {
    if let Some(ref k) = spec.kind_filter {
        if m.kind().as_ref() != k.as_str() {
            return false;
        }
    }
    if let Some(ref inside) = spec.inside {
        if !m.ancestors().any(|anc| inside.match_node(anc).is_some()) {
            return false;
        }
    }
    if let Some(ref has) = spec.has {
        if m.find(has).is_none() {
            return false;
        }
    }
    if let Some(ref not) = spec.not {
        if not.match_node(m.get_node().clone()).is_some() {
            return false;
        }
    }
    true
}

/// Convert sorted non-overlapping byte edits into anchored line-level `Hunk`s for `patch_id` staging.
fn edits_to_staged_op(rel: &str, src: &str, edits: &[ast_grep_core::source::Edit<String>]) -> Option<FileOp> {
    if edits.is_empty() {
        return None;
    }
    let doc = Doc::parse(src);
    if doc.lines.is_empty() {
        return None;
    }
    // Build byte start offset of each line in `src`.
    let mut starts: Vec<usize> = Vec::with_capacity(doc.lines.len() + 1);
    let mut off = 0usize;
    for (l, e) in doc.lines.iter().zip(&doc.ends) {
        starts.push(off);
        off += l.len() + e.len();
    }
    starts.push(off);
    let row_of = |pos: usize| -> usize {
        starts.partition_point(|&s| s <= pos).saturating_sub(1).min(doc.lines.len() - 1)
    };

    // Group edits whose line ranges touch or overlap so each group becomes one anchored hunk.
    let mut groups: Vec<(usize, usize, Vec<&ast_grep_core::source::Edit<String>>)> = Vec::new();
    for e in edits {
        let r0 = row_of(e.position);
        let end_pos = (e.position + e.deleted_length.max(1)).saturating_sub(1).min(src.len().saturating_sub(1));
        let r1 = row_of(end_pos).max(r0);
        if let Some(last) = groups.last_mut() {
            if r0 <= last.1 {
                last.1 = last.1.max(r1);
                last.2.push(e);
                continue;
            }
        }
        groups.push((r0, r1, vec![e]));
    }

    let src_bytes = src.as_bytes();
    let mut hunks: Vec<Hunk> = Vec::with_capacity(groups.len());
    for (r0, r1, grp) in groups {
        let span_start = starts[r0];
        let span_end = starts[r1] + doc.lines[r1].len();
        let mut buf: Vec<u8> = Vec::new();
        let mut cur = span_start;
        for e in grp {
            if e.position < cur || e.position + e.deleted_length > span_end {
                continue;
            }
            buf.extend_from_slice(&src_bytes[cur..e.position]);
            buf.extend_from_slice(&e.inserted_text);
            cur = e.position + e.deleted_length;
        }
        buf.extend_from_slice(&src_bytes[cur..span_end]);
        let Ok(replaced) = String::from_utf8(buf) else { continue };
        let new_lines: Vec<String> = replaced.replace("\r\n", "\n").split('\n').map(str::to_string).collect();
        let s_anc = (r0 + 1, line_hash(&doc.lines[r0]), None);
        let e_anc = (r1 + 1, line_hash(&doc.lines[r1]), None);
        let header = if r0 == r1 {
            format!("@@ {}", doc.anchor(r0))
        } else {
            format!("@@ {}..{}", doc.anchor(r0), doc.anchor(r1))
        };
        hunks.push(Hunk::Anchored {
            kind: AnchorKind::Replace,
            start: s_anc,
            end: e_anc,
            new: new_lines,
            header,
        });
    }
    (!hunks.is_empty()).then(|| FileOp::Update { path: rel.to_string(), move_to: None, hunks })
}

/// Matches in one file as `(line, source line)`, plus the rewritten text, edit count, and optional
/// staged `FileOp` when `stage_only` is true. `None` when nothing matched.
#[allow(clippy::type_complexity)]
fn scan_file(
    rel: &str,
    src: &str,
    spec: &CompiledLang,
    stage_only: bool,
) -> Option<(Vec<(usize, String)>, Option<String>, usize, Option<FileOp>)> {
    let root = ast_grep_core::AstGrep::new(src, SgLang(spec.lang));
    let node = root.root();
    let lines: Vec<&str> = src.lines().collect();

    let mut found: Vec<(usize, String)> = Vec::new();
    let mut edits: Vec<ast_grep_core::source::Edit<String>> = Vec::new();

    if let Some(ref pat) = spec.pat {
        for m in node.find_all(pat) {
            if !passes_filters(&m, spec) {
                continue;
            }
            let row = m.start_pos().line();
            found.push((row + 1, lines.get(row).copied().unwrap_or("").to_string()));
            if let Some(ref fix) = spec.fix {
                edits.push(m.replace_by(fix));
            }
        }
    } else if let Some(ref km) = spec.kind_matcher {
        for m in node.find_all(km) {
            if !passes_filters(&m, spec) {
                continue;
            }
            let row = m.start_pos().line();
            found.push((row + 1, lines.get(row).copied().unwrap_or("").to_string()));
            if let Some(ref fix) = spec.fix {
                edits.push(m.replace_by(fix));
            }
        }
    }

    if found.is_empty() {
        return None;
    }
    if spec.fix.is_none() || edits.is_empty() {
        return Some((found, None, 0, None));
    }
    edits.sort_by_key(|e| e.position);
    // Filter out overlapping edits cleanly (nested matches when a pattern matches inside itself).
    let mut non_overlapping: Vec<ast_grep_core::source::Edit<String>> = Vec::with_capacity(edits.len());
    let mut last = 0usize;
    for e in edits {
        if e.position < last || e.position + e.deleted_length > src.len() {
            continue;
        }
        last = e.position + e.deleted_length;
        non_overlapping.push(e);
    }
    if stage_only {
        let staged = edits_to_staged_op(rel, src, &non_overlapping);
        return Some((found, None, 0, staged));
    }
    // Single forward pass over the sorted, non-overlapping edits: O(S + E), not a memmove of the
    // file tail per edit.
    let src_bytes = src.as_bytes();
    let n = non_overlapping.len();
    let mut bytes = Vec::with_capacity(src_bytes.len() + src_bytes.len() / 8);
    let mut cur = 0usize;
    for e in non_overlapping {
        bytes.extend_from_slice(&src_bytes[cur..e.position]);
        bytes.extend_from_slice(&e.inserted_text);
        cur = e.position + e.deleted_length;
    }
    bytes.extend_from_slice(&src_bytes[cur..]);
    let mut new_src = String::from_utf8(bytes).ok()?;
    if src.contains("\r\n") {
        // Keep CRLF files CRLF: rewrites are templated with bare `\n`.
        new_src = new_src.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    Some((found, (new_src != src).then_some(new_src), n, None))
}

/// Source files under `target` in the requested languages, honoring .gitignore / .ignore and
/// skipping hidden, vendored and build directories.
fn collect_files(target: &Path, langs: &[Lang]) -> Vec<(PathBuf, Lang)> {
    let pick = |p: &Path| {
        let lang = lang_for(&p.to_string_lossy())?;
        langs.contains(&lang).then_some(lang)
    };
    if target.is_file() {
        // An explicitly named file is searched even if ignored, like ast-grep does.
        return pick(target)
            .map(|l| vec![(target.to_path_buf(), l)])
            .unwrap_or_default();
    }
    let mut out = Vec::new();
    let walk = ignore::WalkBuilder::new(target)
        .hidden(true)
        .git_ignore(true)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(|e| {
            !(e.file_type().is_some_and(|t| t.is_dir())
                && ignored_dir(&e.file_name().to_string_lossy()))
        })
        .build();
    for e in walk.flatten() {
        if !e.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if e.metadata()
            .map(|m| m.len() > MAX_FILE_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        if let Some(l) = pick(e.path()) {
            out.push((e.into_path(), l));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}
