//! V4A + hashline-anchored patch parser.

use super::check::clip;
use super::doc::parse_anchor_rev;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum AnchorKind {
    Replace,
    Delete,
    After,
    Before,
}

/// File positions that need no anchor: `@@ top`, `@@ bottom`, `@@ after imports`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Edge {
    /// Line 1 (after a `#!` shebang).
    Top,
    /// After the last line.
    Bottom,
    /// After the last top-level import/use/include (falls back to `Top`); lines already present
    /// in the file are skipped, so re-adding an import is a no-op.
    Imports,
}

pub(crate) fn parse_edge(h: &str) -> Option<Edge> {
    match h.trim().to_ascii_lowercase().as_str() {
        "top" | "bof" | "top of file" => Some(Edge::Top),
        "bottom" | "eof" | "end of file" => Some(Edge::Bottom),
        "imports" | "after imports" => Some(Edge::Imports),
        _ => None,
    }
}

/// Parsed anchor endpoint: `(1-based line, hex hash or "", optional @rN revision)`.
pub(crate) type ParsedAnchor = (usize, String, Option<usize>);

#[derive(Clone, Debug)]
pub(crate) enum Hunk {
    Anchored {
        kind: AnchorKind,
        start: ParsedAnchor,
        end: ParsedAnchor,
        new: Vec<String>,
        header: String,
    },
    /// Header looked like an anchored hunk (`@@ 42#z9` or `@@ after 42`) but had bad anchor syntax.
    /// Deferred to `plan_update` so we can print real lines from the file near that line number.
    BadAnchor {
        raw: String,
        header: String,
    },
    /// Malformed hunk body or edit entry; deferred to `plan_update` so every other hunk/file is
    /// still validated and staged in one pass.
    Invalid {
        header: String,
        reason: String,
    },
    /// `@@ top` / `@@ bottom` / `@@ after imports`: insert the `+` lines there.
    Edge {
        at: Edge,
        new: Vec<String>,
        header: String,
    },
    /// `@@ symbol Foo::bar` / `@@ after|before|delete symbol Foo`: a whole declaration, found by
    /// name in the pre-patch file, replaced (`+` lines), deleted, or used as an insertion point.
    Symbol {
        kind: AnchorKind,
        name: String,
        new: Vec<String>,
        header: String,
    },
    Context {
        ctx: Option<String>,
        body: Vec<(u8, String)>,
        eof: bool,
        header: String,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum FileOp {
    Add { path: String, lines: Vec<String> },
    Delete { path: String },
    Update { path: String, move_to: Option<String>, hunks: Vec<Hunk> },
}

fn strip_hashline_prefix(l: &str) -> &str {
    let re = lazy_re!(r"^(?:>\s*)?\d+#[0-9a-fA-F]{2}[|\-]");
    match re.find(l) {
        Some(m) => &l[m.end()..],
        None => l,
    }
}

fn patch_header<'a>(l: &'a str, tag: &str) -> Option<&'a str> {
    l.trim_start().strip_prefix(tag).map(str::trim).filter(|s| !s.is_empty())
}

fn is_file_header(l: &str) -> bool {
    let t = l.trim_start();
    t == "*** End Patch"
        || t.starts_with("*** Add File:")
        || t.starts_with("*** Delete File:")
        || t.starts_with("*** Update File:")
}

/// (kind, start anchor, end anchor) of an `@@ N#hh..M#hh` or `@@ N@rV..M@rV` header.
type AnchoredHeader = (AnchorKind, ParsedAnchor, ParsedAnchor);

fn parse_anchored_header(h: &str) -> Option<AnchoredHeader> {
    let re = lazy_re!(
        r"^(?i:(after|before|replace|delete)\s+)?\[?(\d+(?:#[0-9A-Fa-f]{2}|@r\d+)?)(?:\s*(?:\.\.|-)\s*(\d+(?:#[0-9A-Fa-f]{2}|@r\d+)?))?\]?$"
    );
    let c = re.captures(h.trim())?;
    let kind = match c.get(1).map(|m| m.as_str().to_ascii_lowercase()).as_deref() {
        Some("after") => AnchorKind::After,
        Some("before") => AnchorKind::Before,
        Some("delete") => AnchorKind::Delete,
        _ => AnchorKind::Replace,
    };
    let s = parse_anchor_rev(&c[2]).ok()?;
    let e = match c.get(3) {
        Some(m) => parse_anchor_rev(m.as_str()).ok()?,
        None => s.clone(),
    };
    Some((kind, s, e))
}

/// `symbol Foo::bar`, `after symbol Foo`, `before symbol Foo`, `delete symbol Foo`.
fn parse_symbol_header(h: &str) -> Option<(AnchorKind, String)> {
    let re = lazy_re!(r"^(?i:(after|before|replace|delete)\s+)?(?i:symbol)\s+(\S.*)$");
    let c = re.captures(h.trim())?;
    let kind = match c.get(1).map(|m| m.as_str().to_ascii_lowercase()).as_deref() {
        Some("after") => AnchorKind::After,
        Some("before") => AnchorKind::Before,
        Some("delete") => AnchorKind::Delete,
        _ => AnchorKind::Replace,
    };
    Some((kind, c[2].trim().to_string()))
}

fn looks_like_anchored_header(h: &str) -> bool {
    let t = h.trim();
    let re = lazy_re!(r"^(?i:(after|before|replace|delete)\s+)?\d+(?:[#@]\S*|\s*\.\.\s*\d+\S*)?$");
    if !re.is_match(t) {
        return false;
    }
    let low = t.to_ascii_lowercase();
    t.contains('#')
        || t.contains('@')
        || t.contains("..")
        || t.bytes().all(|b| b.is_ascii_digit())
        || low.starts_with("after ")
        || low.starts_with("before ")
        || low.starts_with("replace ")
        || low.starts_with("delete ")
}

/// Decide once whether a collected anchored/symbol/edge hunk body is diff-prefixed (`+`/`-`),
/// genuine prefix-free code (which may legitimately include `++i`, `+= 1`, `+ "str"`, or `- item`),
/// or an accidental mix of unified-diff lines (which would corrupt the file if taken verbatim).
fn finalize_body(
    header: &str,
    is_anchored: bool,
    is_delete: bool,
    raw_lines: &[(usize, String)],
) -> Result<Vec<String>, String> {
    let non_blank: Vec<&(usize, String)> = raw_lines.iter().filter(|(_, l)| !l.trim().is_empty()).collect();
    if non_blank.is_empty() {
        return Ok(Vec::new());
    }
    if is_delete {
        if non_blank.iter().all(|(_, l)| l.starts_with('-')) {
            return Ok(Vec::new());
        }
        let (line_no, bad) = non_blank.iter().find(|(_, l)| !l.starts_with('-')).unwrap();
        return Err(format!(
            "patch line {line_no}: anchored hunk `{header}` takes no body lines; got `{}`",
            clip(bad, 60)
        ));
    }

    let all_plus_or_minus = non_blank.iter().all(|(_, l)| l.starts_with('+') || (is_anchored && l.starts_with('-')));
    let any_plus = non_blank.iter().any(|(_, l)| l.starts_with('+'));

    if all_plus_or_minus {
        if any_plus {
            // Diff-prefixed hunk: take `+` lines (preserving internal blanks between them), skip `-`.
            let mut out = Vec::new();
            let mut pending_blanks = 0usize;
            for (_, l) in raw_lines {
                if let Some(rest) = l.strip_prefix('+') {
                    if !out.is_empty() {
                        out.extend(std::iter::repeat_n(String::new(), pending_blanks));
                    }
                    pending_blanks = 0;
                    out.push(strip_hashline_prefix(rest).to_string());
                } else if l.trim().is_empty() {
                    pending_blanks += 1;
                }
                // `-` lines in anchored/symbol hunks are harmless echoes of replaced lines.
            }
            return Ok(out);
        }
        // Only `-` lines and zero `+` lines: refuse so a forgotten `+` never silently deletes lines.
        let (line_no, _) = non_blank[0];
        return Err(format!(
            "patch line {line_no}: anchored hunk `{header}` has `-` lines but no `+` lines. Prefix every line to write with `+`; to remove the lines use `@@ delete A#h..B#h`"
        ));
    }

    // Some non-blank lines do not start with `+`/`-`.
    let verbatim = || {
        let mut lines: Vec<String> = raw_lines.iter().map(|(_, t)| strip_hashline_prefix(t).to_string()).collect();
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        while lines.first().is_some_and(|l| l.trim().is_empty()) {
            lines.remove(0);
        }
        lines
    };

    if !any_plus {
        return Ok(verbatim());
    }

    // Mixed `+` and bare lines: allow genuine prefix-free code where `+` lines are code operators
    // (`++i`, `+= 1`, `+ "suffix"`) or markdown bullets (`+ item`) rather than unified diff lines.
    let first = &non_blank[0].1;
    let first_looks_diff = first.starts_with('+')
        || first.starts_with('-')
        || (first.starts_with(' ') && !first.starts_with("  "));
    let all_plus_are_code_ops = non_blank
        .iter()
        .filter(|(_, l)| l.starts_with('+'))
        .all(|(_, l)| l.starts_with("++") || l.starts_with("+=") || l.starts_with("+ "));
    let any_diff_minus = non_blank
        .iter()
        .any(|(_, l)| l.starts_with('-') && !l.starts_with("--") && !l.starts_with("-=") && !l.starts_with("- ") && !l[1..].starts_with(|c: char| c.is_ascii_digit()));

    if !first_looks_diff && all_plus_are_code_ops && !any_diff_minus {
        return Ok(verbatim());
    }

    let (line_no, t) = non_blank
        .iter()
        .find(|(_, t)| !t.starts_with('+') && !(is_anchored && t.starts_with('-')))
        .unwrap_or(&non_blank[0]);
    let what = if is_anchored {
        "takes only `+` lines (every line to write must start with `+`, or none of them: then the body is taken verbatim; the anchors already say which lines change)"
    } else {
        "takes only `+` lines (the lines to insert), or none at all for verbatim text"
    };
    Err(format!("patch line {line_no}: hunk `{header}` {what}; got `{}`", clip(t, 60)))
}

/// Parse hunk lines inside a single `*** Update File:` section (or a `fix` hunk replacement).
pub(crate) fn parse_update_hunks(lines: &[&str], line_offset: usize) -> Vec<Hunk> {
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut raw_bodies: Vec<Vec<(usize, String)>> = Vec::new();
    let mut invalid_ctx = false;

    for (rel_idx, &b) in lines.iter().enumerate() {
        let line_no = line_offset + rel_idx + 1;
        if let Some(h) = b.strip_prefix("@@") {
            invalid_ctx = false;
            let h = h.trim().trim_end_matches("@@").trim();
            if let Some(at) = parse_edge(h) {
                hunks.push(Hunk::Edge { at, new: Vec::new(), header: format!("@@ {h}") });
            } else if let Some((kind, name)) = parse_symbol_header(h) {
                hunks.push(Hunk::Symbol { kind, name, new: Vec::new(), header: format!("@@ {h}") });
            } else if let Some((kind, start, end)) = parse_anchored_header(h) {
                hunks.push(Hunk::Anchored {
                    kind,
                    start,
                    end,
                    new: Vec::new(),
                    header: format!("@@ {h}"),
                });
            } else if looks_like_anchored_header(h) {
                hunks.push(Hunk::BadAnchor {
                    raw: h.to_string(),
                    header: format!("@@ {h}"),
                });
            } else {
                let ctx = if h.is_empty() { None } else { Some(h.to_string()) };
                hunks.push(Hunk::Context {
                    ctx,
                    body: Vec::new(),
                    eof: false,
                    header: format!("@@ {h}").trim_end().to_string(),
                });
            }
            raw_bodies.push(Vec::new());
            continue;
        }
        if b.trim_end() == "*** End of File" {
            if let Some(Hunk::Context { eof, .. }) = hunks.last_mut() {
                *eof = true;
            }
            continue;
        }
        if hunks.is_empty() {
            hunks.push(Hunk::Context {
                ctx: None,
                body: Vec::new(),
                eof: false,
                header: "@@".into(),
            });
            raw_bodies.push(Vec::new());
        }
        let cur_idx = hunks.len() - 1;
        match hunks.last_mut().unwrap() {
            Hunk::BadAnchor { .. } | Hunk::Invalid { .. } => {}
            Hunk::Edge { .. } | Hunk::Anchored { .. } | Hunk::Symbol { .. } => {
                raw_bodies[cur_idx].push((line_no, b.to_string()));
            }
            Hunk::Context { body, header, .. } => {
                if invalid_ctx {
                    continue;
                }
                if let Some(rest) = b.strip_prefix('+') {
                    body.push((b'+', strip_hashline_prefix(rest).to_string()));
                } else if let Some(rest) = b.strip_prefix('-') {
                    body.push((b'-', strip_hashline_prefix(rest).to_string()));
                } else if let Some(rest) = b.strip_prefix(' ') {
                    body.push((b' ', strip_hashline_prefix(rest).to_string()));
                } else if b.trim().is_empty() {
                    body.push((b' ', String::new()));
                } else {
                    let hdr = header.clone();
                    *hunks.last_mut().unwrap() = Hunk::Invalid {
                        header: hdr,
                        reason: format!(
                            "patch line {line_no}: hunk lines must start with ' ' (context), '-' or '+'; got `{}`",
                            clip(b, 60)
                        ),
                    };
                    invalid_ctx = true;
                }
            }
        }
    }

    for (idx, body) in raw_bodies.iter().enumerate() {
        let h = &mut hunks[idx];
        let (is_anchored, is_delete, header) = match h {
            Hunk::Anchored { kind, header, .. } | Hunk::Symbol { kind, header, .. } => {
                (true, *kind == AnchorKind::Delete, header.clone())
            }
            Hunk::Edge { header, .. } => (false, false, header.clone()),
            _ => continue,
        };
        match finalize_body(&header, is_anchored, is_delete, body) {
            Ok(parsed_lines) => match h {
                Hunk::Anchored { new, .. } | Hunk::Symbol { new, .. } | Hunk::Edge { new, .. } => {
                    *new = parsed_lines;
                }
                _ => {}
            },
            Err(reason) => {
                *h = Hunk::Invalid { header, reason };
            }
        }
    }
    hunks
}

/// Parse one or more replacement hunks from a `fix` payload in `apply { patch_id, fix }`.
pub(crate) fn parse_fix_hunks(text: &str) -> Result<Vec<Hunk>, String> {
    let t = text.replace("\r\n", "\n");
    let lines: Vec<&str> = t.split('\n').collect();
    let hunks = parse_update_hunks(&lines, 0);
    if hunks.is_empty() {
        return Err("fix contains no hunks (expected e.g. `@@ 12..15\\n+new code`)".into());
    }
    Ok(hunks)
}

pub(crate) fn parse_patch(text: &str) -> Result<Vec<FileOp>, String> {
    let t = text.replace("\r\n", "\n");
    let lines: Vec<&str> = t.split('\n').collect();
    let (mut i, had_begin) = if let Some(begin) = lines.iter().position(|l| l.trim() == "*** Begin Patch") {
        (begin + 1, true)
    } else if let Some(first_op) = lines.iter().position(|l| {
        let tr = l.trim_start();
        tr.starts_with("*** Update File:")
            || tr.starts_with("*** Add File:")
            || tr.starts_with("*** Delete File:")
    }) {
        (first_op, false)
    } else {
        return Err("not a patch: expected `*** Begin Patch` or `*** Update File:` (see `vx help apply`)".into());
    };

    let mut ops = Vec::new();
    let mut ended = false;
    while i < lines.len() {
        let l = lines[i];
        if l.trim() == "*** End Patch" {
            ended = true;
            break;
        }
        if let Some(p) = patch_header(l, "*** Add File:") {
            i += 1;
            let mut body: Vec<String> = Vec::new();
            let mut blanks = 0usize;
            // Forgiving form: when no line carries a `+`, the section is raw file content (the
            // easy mistake). Mixed sections stay an error so a stray line is never silently kept.
            let end = (i..lines.len()).find(|&k| is_file_header(lines[k])).unwrap_or(lines.len());
            let section = &lines[i..end];
            let literal = !section.iter().any(|b| b.starts_with('+')) && section.iter().any(|b| !b.trim().is_empty());
            while i < lines.len() && !is_file_header(lines[i]) {
                let b = lines[i];
                if literal && !b.trim().is_empty() {
                    body.extend(std::iter::repeat_n(String::new(), blanks));
                    blanks = 0;
                    body.push(b.to_string());
                } else if let Some(rest) = b.strip_prefix('+') {
                    body.extend(std::iter::repeat_n(String::new(), blanks));
                    blanks = 0;
                    body.push(strip_hashline_prefix(rest).to_string());
                } else if b.trim().is_empty() {
                    blanks += 1;
                } else {
                    return Err(format!(
                        "patch line {}: lines of `*** Add File: {p}` must all start with `+` (or none do, for raw content); got `{}`",
                        i + 1,
                        clip(b, 60)
                    ));
                }
                i += 1;
            }
            ops.push(FileOp::Add { path: p.to_string(), lines: body });
            continue;
        }
        if let Some(p) = patch_header(l, "*** Delete File:") {
            ops.push(FileOp::Delete { path: p.to_string() });
            i += 1;
            continue;
        }
        if let Some(p) = patch_header(l, "*** Update File:") {
            i += 1;
            let mut move_to = None;
            if i < lines.len() {
                if let Some(m) = patch_header(lines[i], "*** Move to:") {
                    move_to = Some(m.to_string());
                    i += 1;
                }
            }
            let section_start = i;
            let section_end = (i..lines.len()).find(|&k| is_file_header(lines[k])).unwrap_or(lines.len());
            let hunks = parse_update_hunks(&lines[section_start..section_end], section_start);
            i = section_end;
            if hunks.is_empty() && move_to.is_none() {
                return Err(format!("`*** Update File: {p}` has no hunks"));
            }
            ops.push(FileOp::Update { path: p.to_string(), move_to, hunks });
            continue;
        }
        if l.trim().is_empty() {
            i += 1;
            continue;
        }
        return Err(format!(
            "patch line {}: expected `*** Add File:`, `*** Update File:`, `*** Delete File:` or `*** End Patch`; got `{}`",
            i + 1,
            clip(l, 60)
        ));
    }
    if had_begin && !ended {
        return Err("patch has no `*** End Patch` line (was it cut off?). Nothing was changed.".into());
    }
    if ops.is_empty() {
        return Err("patch contains no file operations".into());
    }
    Ok(ops)
}
