//! Atomic literal (default) or regex find-and-replace across one file, a directory, or a glob.
//! Preserves CRLF, runs tree-sitter syntax validation, supports `--dry-run` and `--expected N`.

use regex::Regex;
use std::path::{Path, PathBuf};

use super::check::clip;
use super::doc::{line_hash, Doc};
use super::patch::{apply_shift, closest_hint, consistent_shift, seek_lines, MatchLevel};
use super::search::{collect_files, GlobMatcher};
use super::symbols::{lang_for, syntax_errors};
use super::util::{missing_path_err, rel_of, resolve_with_cwd, top_level_dirs};

#[derive(Clone, Debug, Default)]
pub struct ReplaceOpts {
    pub path: Option<String>,
    pub globs: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub regex: bool,
    pub dry_run: bool,
    pub expected: Option<usize>,
    pub all_files: bool,
}

struct PlannedReplace {
    full: PathBuf,
    rel: String,
    original: Vec<u8>,
    new_text: String,
    count: usize,
    anchors: Vec<String>,
    preview_lines: Vec<String>,
    syntax_note: Option<String>,
    /// Matched after ignoring indentation / trailing whitespace (reported to the caller).
    loose: bool,
}

/// Atomic literal (default) or regex find-and-replace across a file, directory, or glob.
/// Eliminates the need for `sed -i` or ad-hoc Python scripts while keeping CRLF, syntax checks,
/// dry-run previews, and rollback guarantees.
pub fn replace_text(ws: &Path, old: &str, new: &str, opts: &ReplaceOpts) -> Result<String, String> {
    replace_rules(ws, &[(old.to_string(), new.to_string(), opts.regex)], opts)
}

/// A literal or regex `old` -> `new` pair.
struct Rule {
    re: Option<Regex>,
    old_lf: String,
    new_lf: String,
}

/// Regex replacement strings written the Python/sed/JS way work: `\1` and `$1_x` mean group 1
/// (the `regex` crate would read `$1_x` as a group named `1_x` and insert nothing).
fn normalize_repl(s: &str) -> String {
    let cs: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 4);
    let mut i = 0;
    while i < cs.len() {
        match cs[i] {
            '\\' if cs.get(i + 1).is_some_and(|c| c.is_ascii_digit()) => {
                out.push_str(&format!("${{{}}}", cs[i + 1]));
                i += 2;
            }
            '$' if cs.get(i + 1) == Some(&'$') => {
                out.push_str("$$");
                i += 2;
            }
            '$' if cs.get(i + 1).is_some_and(|c| c.is_ascii_digit()) => {
                let mut j = i + 1;
                while j < cs.len() && cs[j].is_ascii_digit() {
                    j += 1;
                }
                out.push_str(&format!("${{{}}}", cs[i + 1..j].iter().collect::<String>()));
                i = j;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Same verdict as `Doc::parse(text).eol == "\r\n"` without splitting the file into lines.
fn detect_crlf(text: &str) -> bool {
    let bytes = text.as_bytes();
    if !bytes.contains(&b'\r') {
        return false; // LF-only (the common case): one cheap scan, no counting
    }
    let lf_total = bytes.iter().filter(|&&b| b == b'\n').count();
    let crlf = bytes.windows(2).filter(|w| w == b"\r\n").count();
    crlf > lf_total - crlf
}

/// Apply one rule to `text`: (occurrences, new text). Fills `preview` with the first hits.
/// The text is `None` when nothing matched (no copy of an untouched file).
fn apply_rule(rule: &Rule, text: &str, use_crlf: bool, rel: &str, preview: &mut Vec<String>) -> (usize, Option<String>) {
    let mut note = |pos: usize| {
        if preview.len() < 8 {
            let ln = text[..pos].bytes().filter(|&b| b == b'\n').count() + 1;
            let line_str = text.lines().nth(ln - 1).unwrap_or("");
            preview.push(format!("  {rel}:{ln}#{}| {}", line_hash(line_str), line_str.trim()));
        }
    };
    let eol = |s: &str| if use_crlf { s.replace('\n', "\r\n") } else { s.to_string() };
    if let Some(rx) = &rule.re {
        let mut count = 0usize;
        for m in rx.find_iter(text) {
            count += 1;
            note(m.start());
        }
        if count == 0 {
            return (0, None);
        }
        (count, Some(rx.replace_all(text, eol(&rule.new_lf).as_str()).into_owned()))
    } else {
        let needle = eol(&rule.old_lf);
        let mut count = 0usize;
        for (pos, _) in text.match_indices(&needle) {
            count += 1;
            note(pos);
        }
        if count == 0 {
            return (0, None);
        }
        (count, Some(text.replace(&needle, &eol(&rule.new_lf))))
    }
}

/// Atomic multi-rule replace: every `(old, new, regex)` rule is applied in order to each file in
/// memory, then all files are written together (rolled back on any write failure).
pub fn replace_rules(ws: &Path, rules: &[(String, String, bool)], opts: &ReplaceOpts) -> Result<String, String> {
    if rules.is_empty() {
        return Err("`rules` is empty".into());
    }
    if let Some(i) = rules.iter().position(|r| r.0.is_empty()) {
        return Err(if rules.len() == 1 { "`old` pattern cannot be empty".into() } else { format!("rules[{}]: `old` pattern cannot be empty", i + 1) });
    }
    if rules.iter().all(|(o, n, rx)| o == n && !rx) {
        return Ok("No change: `old` and `new` are identical.".into());
    }
    let has_path = opts.path.as_deref().map(|p| !p.trim().is_empty()).unwrap_or(false);
    let has_globs = opts.globs.iter().any(|g| !g.trim().is_empty());
    if !has_path && !has_globs && !opts.all_files && !opts.dry_run {
        return Err(
            "refusing to replace across the entire workspace without a path or --glob (pass a path/glob, --dry-run, or --all-files)"
                .into(),
        );
    }

    let files: Vec<(PathBuf, String)> = if let Some(p) = opts.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        let full = resolve_with_cwd(ws, opts.cwd.as_deref(), p)?;
        if !full.exists() {
            let rel_attempt = rel_of(ws, &full);
            return Err(missing_path_err(ws, &rel_attempt, true, true));
        }
        let rel = rel_of(ws, &full);
        if full.is_file() {
            if has_globs {
                let matcher = GlobMatcher::compile(&opts.globs)?;
                let fname = full.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if !matcher.matches(&rel, &fname) {
                    return Err(format!("{rel} does not match glob `{}`", opts.globs.join(", ")));
                }
            }
            vec![(full, rel)]
        } else {
            collect_files(ws, &[rel], &opts.globs)?
        }
    } else {
        collect_files(ws, &[], &opts.globs)?
    };

    if files.is_empty() {
        let tops = top_level_dirs(ws);
        let tip = if tops.is_empty() {
            String::new()
        } else {
            format!(" (workspace root dirs: {})", tops.join(", "))
        };
        return Err(format!("no files matched the target scope{tip}"));
    }

    let mut compiled: Vec<Rule> = Vec::new();
    for (old, new, rx) in rules {
        if old == new && !rx {
            continue;
        }
        // `(?m)`: `^`/`$` match at every line, which is what a multi-line file edit means.
        let re = if *rx { Some(Regex::new(&format!("(?m){old}")).map_err(|e| format!("invalid regex `{old}`: {e}"))?) } else { None };
        let new_lf = new.replace("\r\n", "\n");
        compiled.push(Rule { re, old_lf: old.replace("\r\n", "\n"), new_lf: if *rx { normalize_repl(&new_lf) } else { new_lf } });
    }
    let single_explicit = files.len() == 1 && has_path && files[0].0.is_file();

    let mut plans: Vec<PlannedReplace> = Vec::new();
    let mut total_count = 0usize;
    let mut miss_hint = String::new();

    for (full, rel) in files {
        if !single_explicit && full.metadata().map(|m| m.len() > 2_000_000).unwrap_or(true) {
            continue;
        }
        let bytes = match std::fs::read(&full) {
            Ok(b) => b,
            Err(e) if single_explicit => return Err(format!("cannot read {rel}: {e}")),
            Err(_) => continue,
        };
        let text: &str = match std::str::from_utf8(&bytes) {
            Ok(t) => t,
            Err(_) if single_explicit => return Err(format!("{rel} is not UTF-8 text")),
            Err(_) => continue,
        };
        // Line splitting is deferred until something matched (most files never do).
        let use_crlf = detect_crlf(text);
        let mut loose = false;

        let mut cur: std::borrow::Cow<str> = std::borrow::Cow::Borrowed(text);
        let mut count = 0usize;
        let mut preview: Vec<String> = Vec::new();
        for rule in &compiled {
            let (c, next) = apply_rule(rule, &cur, use_crlf, &rel, &mut preview);
            count += c;
            if let Some(n) = next {
                cur = std::borrow::Cow::Owned(n);
            }
        }
        if count == 0 {
            // One named file, one literal rule: tolerate indentation / trailing-whitespace drift
            // (unique match only), else show the nearest real lines so the retry needs no extra read.
            let single_rule = compiled.len() == 1 && compiled[0].re.is_none();
            if !(single_explicit && single_rule) {
                continue;
            }
            let doc = Doc::parse(text);
            let (old_lf, new_lf) = (&compiled[0].old_lf, &compiled[0].new_lf);
            let old_lines: Vec<String> = old_lf.trim_end_matches('\n').split('\n').map(String::from).collect();
            let new_lines: Vec<String> = new_lf.trim_end_matches('\n').split('\n').map(String::from).collect();
            match seek_lines(&doc.lines, &old_lines, 0, false) {
                Ok(Some((at, MatchLevel::Rstrip | MatchLevel::Trim, _))) => {
                    let shift = consistent_shift(&old_lines, &doc.lines[at..at + old_lines.len()]);
                    let shifted: Vec<String> = match &shift {
                        Some(s) => {
                            let mut first_done = false;
                            new_lines.iter().map(|l| apply_shift(l, s, &mut first_done)).collect()
                        }
                        None => new_lines,
                    };
                    let mut d = Doc::parse(text);
                    d.lines.splice(at..at + old_lines.len(), shifted);
                    let line_str = doc.lines[at].as_str();
                    preview.push(format!("  {rel}:{}#{}| {}", at + 1, line_hash(line_str), line_str.trim()));
                    loose = true;
                    count = 1;
                    cur = std::borrow::Cow::Owned(d.to_text());
                }
                _ => {
                    miss_hint = closest_hint(&doc, &old_lines);
                    continue;
                }
            }
        }
        let replaced = cur.into_owned();
        let preview_lines = preview;

        if replaced == text {
            continue;
        }
        let doc = Doc::parse(text);
        let new_doc = Doc::parse(&replaced);
        let mut anchors = Vec::new();
        for (i, line) in new_doc.lines.iter().enumerate() {
            if doc.lines.get(i).map(String::as_str) != Some(line.as_str()) {
                anchors.push(new_doc.anchor(i));
                if anchors.len() >= 6 {
                    break;
                }
            }
        }
        let lang = lang_for(&rel);
        let before_errs = syntax_errors(lang, text);
        let mut syntax_note = None;
        if let (Some(before), Some(after)) = (before_errs, syntax_errors(lang, &replaced)) {
            if after.len() > before.len() {
                if let Some((row, m)) = after
                    .iter()
                    .find(|(r, _)| !before.iter().any(|(b, _)| b == r))
                    .or_else(|| after.first())
                {
                    let row = (*row).min(new_doc.lines.len().saturating_sub(1));
                    syntax_note = Some(super::doc::syntax_note(&new_doc, row, m, &format!("{rel}: new syntax error")));
                }
            }
        }
        total_count += count;
        plans.push(PlannedReplace {
            full,
            rel,
            original: bytes,
            new_text: replaced,
            count,
            anchors,
            preview_lines,
            syntax_note,
            loose,
        });
    }

    if let Some(exp) = opts.expected {
        if total_count != exp {
            return Err(format!(
                "expected {exp} occurrence(s), found {total_count} across {} file(s). Nothing was written.",
                plans.len()
            ));
        }
    }
    if plans.is_empty() {
        let what = if compiled.len() == 1 { format!("`{}`", clip(&rules[0].0, 60)) } else { format!("any of the {} rules", compiled.len()) };
        return Err(format!("no matches found for {what}{miss_hint}"));
    }

    if opts.dry_run {
        let mut out = format!(
            "Would replace {total_count} occurrence(s) in {} file(s) (dry run, nothing written):\n",
            plans.len()
        );
        for p in plans.iter().take(40) {
            out.push_str(&format!("M {}  ({} hit{})\n", p.rel, p.count, if p.count == 1 { "" } else { "s" }));
            for l in &p.preview_lines {
                out.push_str(l);
                out.push('\n');
            }
        }
        if plans.len() > 40 {
            out.push_str(&format!("…[{} more files]\n", plans.len() - 40));
        }
        return Ok(out);
    }

    let mut done: Vec<&PlannedReplace> = Vec::new();
    for p in &plans {
        if let Err(e) = std::fs::write(&p.full, p.new_text.as_bytes()) {
            for prev in done.iter().rev() {
                let _ = std::fs::write(&prev.full, &prev.original);
            }
            return Err(format!("failed writing {} ({e}); rolled back all changes", p.rel));
        }
        done.push(p);
    }
    for p in &plans {
        super::journal::record(&p.full, &String::from_utf8_lossy(&p.original), &p.new_text, None);
    }
    super::journal::record_undo(
        ws,
        format!("replace ({} file(s))", plans.len()),
        plans
            .iter()
            .map(|p| super::journal::UndoEntry {
                full: p.full.clone(),
                rel: p.rel.clone(),
                before: Some(p.original.clone()),
                after: Some(p.new_text.as_bytes().to_vec()),
            })
            .collect(),
    );

    let mut out = format!("Replaced {total_count} occurrence(s) in {} file(s):\n", plans.len());
    for p in plans.iter().take(40) {
        let now = if p.anchors.is_empty() {
            String::new()
        } else {
            format!("  new anchors: {}", p.anchors.join(", "))
        };
        out.push_str(&format!(
            "M {}  ({} replacement{}{}){now}\n",
            p.rel,
            p.count,
            if p.count == 1 { "" } else { "s" },
            if p.loose { ", matched ignoring indentation/whitespace" } else { "" }
        ));
    }
    if plans.len() > 40 {
        out.push_str(&format!("…[{} more files]\n", plans.len() - 40));
    }
    for p in &plans {
        if let Some(ref note) = p.syntax_note {
            out.push_str(note);
            out.push('\n');
        }
    }
    Ok(out)
}
