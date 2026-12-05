//! Gated release flow: preflight checks, publish (bump → commit → tag → push / draft release),
//! and post-release verification.

use super::ci::{self, NotesWiring};
use super::manifest::{self, FileChange};
use super::notes::{self, git, git_ok, git_t};
use super::semver::Ver;
use super::Ctx;
use crate::code_intel::util::{command, run_capture};
use crate::code_intel::{check, check_failed, CheckOpts};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Serialize, Clone)]
pub struct Check {
    pub id: &'static str,
    /// `ok` | `warn` | `fail` | `skip`
    pub status: &'static str,
    pub label: String,
    pub detail: String,
}

fn ck(id: &'static str, status: &'static str, label: &str, detail: impl Into<String>) -> Check {
    Check { id, status, label: label.to_string(), detail: detail.into() }
}

fn mark(status: &str) -> &'static str {
    match status {
        "ok" => "✔",
        "warn" => "⚠",
        "fail" => "✖",
        _ => "·",
    }
}

fn render_checks(checks: &[Check]) -> String {
    checks
        .iter()
        .map(|c| format!("{} {}{}\n", mark(c.status), c.label, if c.detail.is_empty() { String::new() } else { format!(" — {}", c.detail) }))
        .collect()
}

#[derive(Serialize)]
pub struct Report {
    pub version: String,
    pub tag: String,
    pub ok: bool,
    pub checks: Vec<Check>,
    /// `verify` only: nothing is wrong yet, but CI or the GitHub release has not finished.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// Where to follow a pending release (the CI run, or the repo's Actions page).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_url: Option<String>,
    /// What to do next while pending.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
    #[serde(skip)]
    verifying: bool,
}

impl Report {
    fn new(version: &Ver, tag: String, checks: Vec<Check>) -> Report {
        Report {
            version: version.to_string(),
            tag,
            ok: !checks.iter().any(|c| c.status == "fail"),
            checks,
            pending: false,
            ci_url: None,
            next_step: None,
            verifying: false,
        }
    }

    pub fn render(&self) -> String {
        let head = format!("release {} ({})\n", self.version, self.tag);
        let tail = if !self.verifying {
            if self.ok { "ready to release\n".to_string() } else { "✖ not ready: fix the failed checks above\n".to_string() }
        } else if !self.ok {
            "✖ release has problems (see above)\n".to_string()
        } else if self.pending {
            let mut t = String::from("⏳ release pending: CI or the GitHub release has not finished yet\n");
            if let Some(u) = &self.ci_url {
                t.push_str(&format!("  ci: {u}\n"));
            }
            if let Some(n) = &self.next_step {
                t.push_str(&format!("  next: {n}\n"));
            }
            t
        } else {
            "✔ release looks healthy\n".to_string()
        };
        format!("{head}{}{tail}", render_checks(&self.checks))
    }
}

fn gh_cmd(ws: &Path, args: &[&str], secs: u64) -> Result<(bool, String, String), String> {
    let mut c = command("gh");
    c.current_dir(ws).args(args);
    let r = run_capture(c, Duration::from_secs(secs)).map_err(|e| format!("gh unavailable: {e}"))?;
    if r.timed_out {
        return Err(format!("`gh {}` timed out after {secs}s", args.first().unwrap_or(&"")));
    }
    Ok((r.code == 0, r.stdout.trim().to_string(), r.stderr.trim().to_string()))
}

/// Notes for an existing release tag, as GitHub shows them: the release body from `gh` when
/// available, else the saved notes file. Returns `(source, markdown)`.
pub fn release_body(ctx: &Ctx, tag: &str) -> (&'static str, String) {
    if ctx.mode() != "local" {
        if let Ok((true, body, _)) = gh_cmd(&ctx.ws, &["release", "view", tag, "--json", "body", "--jq", ".body"], 20) {
            if !body.trim().is_empty() {
                return ("github", body);
            }
        }
    }
    let rel = ctx.notes_path(tag);
    match std::fs::read_to_string(ctx.ws.join(&rel)) {
        Ok(t) if !t.trim().is_empty() => ("file", t),
        _ => ("none", String::new()),
    }
}

fn has_origin(ws: &Path) -> bool {
    git(ws, &["remote", "get-url", "origin"]).is_ok_and(|g| g.ok)
}

fn first_lines(s: &str, n: usize) -> String {
    s.lines().filter(|l| !l.trim().is_empty()).take(n).collect::<Vec<_>>().join("; ")
}

pub fn preflight(ctx: &Ctx, target: &Ver, tests: bool) -> Report {
    let ws = &ctx.ws;
    let tag = ctx.tag_for(target);
    let mut v: Vec<Check> = Vec::new();
    let mode = ctx.mode();

    if !git(ws, &["rev-parse", "--is-inside-work-tree"]).is_ok_and(|g| g.ok && g.out == "true") {
        v.push(ck("git", "fail", "Git repository", "this folder is not a git repository"));
        return Report::new(target, tag, v);
    }

    // Working tree.
    let dirty = git_ok(ws, &["diff", "--name-only", "HEAD"]).unwrap_or_default();
    let files: Vec<&str> = dirty.lines().collect();
    v.push(if files.is_empty() {
        ck("clean", "ok", "Working tree clean", "")
    } else {
        let more = if files.len() > 4 { format!(" +{} more", files.len() - 4) } else { String::new() };
        ck("clean", "fail", "Working tree clean", format!("{} uncommitted: {}{more}", files.len(), files[..files.len().min(4)].join(", ")))
    });

    // Branch.
    let branch = git_ok(ws, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
    let default = git_ok(ws, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .ok()
        .map(|b| b.trim_start_matches("origin/").to_string());
    v.push(if branch == "HEAD" || branch.is_empty() {
        ck("branch", "fail", "On a branch", "HEAD is detached")
    } else if default.as_deref().map_or(!matches!(branch.as_str(), "main" | "master"), |d| d != branch) {
        ck("branch", "warn", "Release branch", format!("on `{branch}`, default is `{}`", default.as_deref().unwrap_or("main")))
    } else {
        ck("branch", "ok", "Release branch", format!("`{branch}`"))
    });

    // Remote sync.
    let origin = has_origin(ws);
    if origin {
        let _ = git_t(ws, &["fetch", "--quiet", "origin"], 30);
        match git_ok(ws, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]) {
            Ok(up) => {
                let counts = git_ok(ws, &["rev-list", "--left-right", "--count", &format!("{up}...HEAD")]).unwrap_or_default();
                let mut it = counts.split_whitespace().filter_map(|n| n.parse::<u32>().ok());
                let (behind, ahead) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
                v.push(if behind > 0 {
                    ck("sync", "fail", "Up to date with remote", format!("{behind} commit(s) behind {up}: pull first"))
                } else if ahead > 0 {
                    ck("sync", "warn", "Up to date with remote", format!("{ahead} unpushed commit(s) will be pushed with the release"))
                } else {
                    ck("sync", "ok", "Up to date with remote", format!("in sync with {up}"))
                });
            }
            Err(_) => v.push(ck("sync", "warn", "Up to date with remote", "branch has no upstream; publish pushes it to origin")),
        }
    } else {
        v.push(ck("sync", "warn", "Remote", "no `origin` remote: the tag will stay local"));
    }

    // Tag availability.
    let local = git(ws, &["rev-parse", "-q", "--verify", &format!("refs/tags/{tag}")]).is_ok_and(|g| g.ok);
    let remote = if origin { git_t(ws, &["ls-remote", "--tags", "origin", &format!("refs/tags/{tag}")], 30) } else { Ok(notes::GitOut { ok: true, out: String::new(), err: String::new() }) };
    v.push(if local {
        ck("tag", "fail", "Tag available", format!("`{tag}` already exists locally"))
    } else {
        match remote {
            Ok(g) if g.ok && !g.out.is_empty() => ck("tag", "fail", "Tag available", format!("`{tag}` already exists on origin")),
            Ok(g) if g.ok => ck("tag", "ok", "Tag available", format!("`{tag}`")),
            _ => ck("tag", "warn", "Tag available", format!("`{tag}` is free locally; could not reach origin to check")),
        }
    });

    // Version ordering.
    // Re-read the tags: the fetch above may have brought in releases cut elsewhere.
    let tags = if origin { notes::tags(ws) } else { ctx.tags.clone() };
    v.push(match tags.first() {
        Some(t) if t.ver >= *target => ck("version", "fail", "Version increases", format!("{target} is not newer than {}", t.name)),
        Some(t) => ck("version", "ok", "Version increases", format!("{} → {target}", t.name)),
        None => ck("version", "ok", "Version increases", format!("first release {target}")),
    });

    // Manifests.
    let mut seen: Vec<&str> = Vec::new();
    for m in ctx.manifests.iter().filter(|m| m.kind != manifest::Kind::Nbgv) {
        if let Some(x) = m.version.as_deref() {
            if !seen.contains(&x) {
                seen.push(x);
            }
        }
    }
    v.push(if ctx.manifests.is_empty() {
        ck("manifests", "warn", "Version files", "none found: only the tag is created (add `.vireo/release.json` for custom files)")
    } else if seen.len() > 1 {
        ck("manifests", "warn", "Version files", format!("{} files disagree ({}); the bump aligns them", ctx.manifests.len(), seen.join(", ")))
    } else {
        ck("manifests", "ok", "Version files", format!("{} file(s) at {}", ctx.manifests.len(), seen.first().copied().unwrap_or("?")))
    });

    // Forge auth.
    if notes::github_repo(ws).is_some() {
        let need = mode == "gh";
        v.push(match gh_cmd(ws, &["auth", "status"], 20) {
            Ok((true, out, err)) => {
                let who = lazy_re!(r"account (\S+)").captures(&format!("{out}\n{err}")).map(|c| format!("as {}", &c[1])).unwrap_or_default();
                ck("gh", "ok", "GitHub CLI authenticated", who)
            }
            Ok((false, ..)) => ck("gh", if need { "fail" } else { "warn" }, "GitHub CLI authenticated", "run `gh auth login`"),
            Err(e) => ck("gh", if need { "fail" } else { "warn" }, "GitHub CLI authenticated", e),
        });
    }

    // Release mode & CI workflow wiring.
    let wfs = ctx.ci_workflow_details();
    let wf_names: Vec<String> = wfs.iter().map(|w| w.file.clone()).collect();
    v.push(match mode.as_str() {
        "ci" => {
            if !wfs.is_empty() && !wfs.iter().any(|w| ci::tag_matches_patterns(&tag, &w.tag_patterns)) {
                ck(
                    "mode",
                    "warn",
                    "Release mode",
                    format!("`{tag}` does not match `push.tags` filters in {}; CI may not trigger", wf_names.join(", ")),
                )
            } else {
                ck(
                    "mode",
                    "ok",
                    "Release mode",
                    format!("pushing `{tag}` triggers {}", if wf_names.is_empty() { "CI".to_string() } else { wf_names.join(", ") }),
                )
            }
        }
        "gh" => ck("mode", "ok", "Release mode", "draft GitHub release created with `gh`"),
        _ => ck("mode", "ok", "Release mode", "local: commit and tag only"),
    });
    if mode == "ci" && !wfs.is_empty() {
        let notes_rel = ctx.notes_path(&tag);
        v.push(match ci::evaluate_notes_wiring(&wfs, &notes_rel) {
            NotesWiring::Aligned { workflow, source } => {
                ck("ci-notes", "ok", "CI release notes", format!("`{workflow}` reads `{source}`"))
            }
            NotesWiring::Mismatch { workflow, expected, actual } => {
                ck("ci-notes", "warn", "CI release notes", format!("`{workflow}` reads `{expected}`, not `{actual}`"))
            }
            NotesWiring::Changelog { workflow } => {
                if ctx.changelog_has(&tag, target) {
                    ck("ci-notes", "ok", "CI release notes", format!("`{workflow}` reads `CHANGELOG.md` (has `{tag}`)"))
                } else {
                    ck("ci-notes", "warn", "CI release notes", format!("`{workflow}` reads `CHANGELOG.md`, which has no entry for `{tag}` yet"))
                }
            }
            NotesWiring::Missing { workflows, auto_notes } => ck(
                "ci-notes",
                "warn",
                "CI release notes",
                format!(
                    "{} does not read `{notes_rel}` or `CHANGELOG.md`{}; written notes won't reach GitHub",
                    workflows.join(", "),
                    if auto_notes { " (uses GitHub auto-generated notes)" } else { "" }
                ),
            ),
            NotesWiring::NoCi => unreachable!(),
        });
    }

    // Build / test gate.
    v.push(if !tests {
        ck("build", "skip", "Build & tests", "skipped")
    } else {
        let cmds: Vec<Option<&str>> = if ctx.cfg.checks.is_empty() { vec![None] } else { ctx.cfg.checks.iter().map(|c| Some(c.as_str())).collect() };
        let mut failure: Option<String> = None;
        let mut summary = String::new();
        for cmd in cmds {
            let opts = CheckOpts { cwd: Some(ws.clone()), ..Default::default() };
            match check(ws, cmd, 900, opts) {
                Ok(r) if check_failed(&r) => {
                    // Environment hints (e.g. "MSVC build tools are not on PATH") name the real cause;
                    // show them first so the failure isn't a bare exit code.
                    let mut lines: Vec<&str> = r.lines().filter(|l| l.starts_with("hint:")).collect();
                    lines.extend(r.lines().filter(|l| l.starts_with('✖')));
                    failure = Some(first_lines(&lines.join("\n"), 4));
                    break;
                }
                Ok(r) => summary = first_lines(&r, 1),
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        match failure {
            Some(f) => ck("build", "fail", "Build & tests", f),
            None => ck("build", "ok", "Build & tests", summary),
        }
    });
    Report::new(target, tag, v)
}

pub struct PublishOpts {
    pub version: Option<String>,
    pub dry_run: bool,
    pub skip_tests: bool,
    pub no_push: bool,
    /// `gh` mode: promote the draft to a public release right away.
    pub publish: bool,
    pub notes_file: Option<String>,
    pub assets: Vec<String>,
    pub only: Vec<String>,
}

#[derive(Serialize)]
pub struct Outcome {
    pub ok: bool,
    pub dry_run: bool,
    pub version: String,
    pub tag: String,
    pub mode: String,
    pub preflight: Vec<Check>,
    pub steps: Vec<Check>,
    pub files: Vec<FileChange>,
    pub notes_path: Option<String>,
    pub url: Option<String>,
}

impl Outcome {
    pub fn render(&self) -> String {
        let mut o = format!("release {} ({}) · mode {}{}\n", self.version, self.tag, self.mode, if self.dry_run { " · DRY RUN" } else { "" });
        // Passing checks are noise here: show only what needs attention.
        let notable: Vec<Check> = self.preflight.iter().filter(|c| matches!(c.status, "warn" | "fail")).cloned().collect();
        o.push_str(&render_checks(&notable));
        if !self.ok && self.steps.is_empty() {
            o.push_str("✖ not ready: fix the failed checks above (nothing was changed)\n");
        }
        o.push_str(&render_checks(&self.steps));
        if let Some(u) = &self.url {
            o.push_str(&format!("→ {u}\n"));
        }
        o
    }
}

fn expand_assets(ws: &Path, patterns: &[String]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for p in patterns {
        let direct = ws.join(p);
        if direct.is_file() {
            found.push(direct);
            continue;
        }
        let mut ov = ignore::overrides::OverrideBuilder::new(ws);
        if ov.add(p).is_err() {
            continue;
        }
        let Ok(ov) = ov.build() else { continue };
        let walk = ignore::WalkBuilder::new(ws)
            .max_depth(Some(8))
            .standard_filters(false)
            .overrides(ov)
            .filter_entry(|e| !matches!(e.file_name().to_str(), Some(".git" | "node_modules")))
            .build();
        found.extend(walk.flatten().filter(|e| e.file_type().is_some_and(|t| t.is_file())).map(|e| e.into_path()));
    }
    found.sort();
    found.dedup();
    found
}

fn sha256(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub fn publish(ctx: &Ctx, o: &PublishOpts) -> Result<Outcome, String> {
    let ws = &ctx.ws;
    let target = ctx.target(o.version.as_deref())?;
    let tag = ctx.tag_for(&target);
    let mode = ctx.mode();
    let report = preflight(ctx, &target, !o.skip_tests && !o.dry_run);
    let mut out = Outcome {
        ok: report.ok,
        dry_run: o.dry_run,
        version: target.to_string(),
        tag: tag.clone(),
        mode: mode.clone(),
        preflight: report.checks,
        steps: Vec::new(),
        files: Vec::new(),
        notes_path: None,
        url: None,
    };
    // A dry run only reports what a real run would hit; it never fails on preflight.
    if !out.ok && !o.dry_run {
        return Ok(out);
    }
    let step = |out: &mut Outcome, id: &'static str, status: &'static str, label: &str, detail: String| out.steps.push(ck(id, status, label, detail));

    // Plan: version files.
    let changes = manifest::plan(&ctx.manifests, &o.only, &target);
    let paths: Vec<String> = changes.iter().map(|c| c.path.clone()).collect();
    step(&mut out, "bump", if changes.is_empty() { "warn" } else { "ok" }, "Bump version files", if changes.is_empty() { "nothing to change".into() } else { format!("{} file(s) → {target}: {}", changes.len(), paths.join(", ")) });

    // Plan: notes. Hand-written / agent-polished notes win over generated ones.
    let default_notes = ctx.notes_path(&tag);
    let notes_rel = o.notes_file.clone().unwrap_or_else(|| default_notes.clone());
    let have_notes = ws.join(&notes_rel).is_file();
    if o.notes_file.is_some() && !have_notes {
        return Err(format!("notes file `{notes_rel}` does not exist"));
    }
    let cs = ctx.commits_since(Some(&target));
    let generated = notes::build_notes(ws, &tag, ctx.prev_tag(Some(&target)), &cs).markdown;
    let stage_notes = ctx.should_stage_notes(&notes_rel);
    let base_notes = if have_notes {
        format!("using {notes_rel}")
    } else {
        format!("generated from {} commit(s) → {notes_rel}", cs.len())
    };
    if mode == "ci" {
        let wfs = ctx.ci_workflow_details();
        match ci::evaluate_notes_wiring(&wfs, &notes_rel) {
            NotesWiring::Aligned { workflow, .. } => step(
                &mut out,
                "notes",
                "ok",
                "Release notes",
                format!(
                    "{base_notes} ({}read by `{workflow}`)",
                    if stage_notes { "committed with release; " } else { "" }
                ),
            ),
            NotesWiring::Mismatch { workflow, expected, .. } => step(
                &mut out,
                "notes",
                "warn",
                "Release notes",
                format!("{base_notes} — `{workflow}` reads `{expected}`, so these notes won't reach GitHub"),
            ),
            NotesWiring::Changelog { workflow } => step(
                &mut out,
                "notes",
                if ctx.changelog_has(&tag, &target) { "ok" } else { "warn" },
                "Release notes",
                format!("{base_notes} (`{workflow}` reads `CHANGELOG.md`)"),
            ),
            NotesWiring::Missing { workflows, .. } => step(
                &mut out,
                "notes",
                "warn",
                "Release notes",
                format!(
                    "{base_notes} — not read by {}{}",
                    workflows.join(", "),
                    if stage_notes { "" } else { " and not committed; won't reach GitHub" }
                ),
            ),
            NotesWiring::NoCi => step(&mut out, "notes", "ok", "Release notes", base_notes),
        }
    } else {
        step(&mut out, "notes", "ok", "Release notes", base_notes);
    }
    out.notes_path = Some(notes_rel.clone());

    let assets = expand_assets(ws, &[o.assets.clone(), ctx.cfg.assets.clone()].concat());
    if mode == "gh" && !assets.is_empty() {
        step(&mut out, "assets", "ok", "Assets", format!("{} file(s) + SHA256SUMS.txt", assets.len()));
    }
    let branch = git_ok(ws, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|_| "HEAD".into());
    step(&mut out, "commit", "ok", "Commit & tag", format!("`chore(release): {tag}` + annotated tag `{tag}`"));
    let can_push = !o.no_push && has_origin(ws);
    step(&mut out, "push", if can_push { "ok" } else { "skip" }, "Push", if can_push { format!("atomic push of `{branch}` + `{tag}` to origin") } else if o.no_push { "--no-push: stays local".into() } else { "no origin remote: stays local".into() });
    match (mode.as_str(), can_push) {
        ("ci", true) => step(&mut out, "release", "ok", "Release", format!("CI builds and PUBLISHES publicly after the tag push ({}); to stage a private draft first, run `release draft {}`", ctx.ci_workflows().join(", "), target)),
        ("gh", true) => step(&mut out, "release", "ok", "GitHub release", if o.publish { "created as draft, then published".into() } else { format!("created as DRAFT: review, then promote on GitHub or run `gh release edit {tag} --draft=false`") }),
        _ => {}
    }
    out.files = changes;
    if o.dry_run {
        return Ok(out);
    }

    // ---- Execute ----
    out.steps.clear();
    if let Err(e) = manifest::write_all(ws, &out.files) {
        out.ok = false;
        step(&mut out, "bump", "fail", "Bump version files", e);
        return Ok(out);
    }
    let n = out.files.len();
    step(&mut out, "bump", "ok", "Bump version files", format!("{n} file(s) → {target}"));

    let full_notes = ws.join(&notes_rel);
    if !have_notes {
        if let Some(d) = full_notes.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Err(e) = std::fs::write(&full_notes, &generated) {
            manifest::restore(ws, &out.files);
            return Err(format!("{notes_rel}: {e}. Version files were restored."));
        }
    }
    let rollback = |out: &mut Outcome, why: String| {
        manifest::restore(ws, &out.files);
        if !have_notes {
            let _ = std::fs::remove_file(&full_notes);
        }
        let _ = git(ws, &["reset", "-q"]);
        out.ok = false;
        out.steps.push(ck("commit", "fail", "Commit", format!("{why}. Version files were restored.")));
    };
    let mut add: Vec<String> = paths;
    if stage_notes {
        add.push(notes_rel.clone());
    }
    let mut committed = false;
    if !add.is_empty() {
        let mut args = vec!["add", "--"];
        args.extend(add.iter().map(String::as_str));
        if let Err(e) = git_ok(ws, &args) {
            rollback(&mut out, e);
            return Ok(out);
        }
        // Only commit when staging actually introduced changes (e.g. an as-is release whose
        // notes file was already committed in an earlier commit has nothing to commit).
        let has_staged = !git(ws, &["diff", "--cached", "--quiet"]).is_ok_and(|g| g.ok);
        if has_staged {
            if let Err(e) = git_ok(ws, &["commit", "-q", "-m", &format!("chore(release): {tag}")]) {
                rollback(&mut out, e);
                return Ok(out);
            }
            committed = true;
        }
    }
    if let Err(e) = git_ok(ws, &["tag", "-a", &tag, "-m", &tag]) {
        out.ok = false;
        let extra = if committed { " The release commit exists locally;" } else { "" };
        step(&mut out, "tag", "fail", "Tag", format!("{e}.{extra} fix and run `git tag -a {tag} -m {tag}`"));
        return Ok(out);
    }
    let commit_detail = if committed {
        format!("`chore(release): {tag}` + `{tag}`")
    } else {
        format!("tagged HEAD as `{tag}` (no version/notes diff to commit)")
    };
    step(&mut out, "commit", "ok", "Commit & tag", commit_detail);

    if !can_push {
        step(&mut out, "push", "skip", "Push", format!("stayed local. Push with `git push --atomic origin {branch} {tag}`"));
        return Ok(out);
    }
    match git_t(ws, &["push", "--atomic", "origin", &branch, &format!("refs/tags/{tag}")], 180) {
        Ok(g) if g.ok => step(&mut out, "push", "ok", "Push", format!("`{branch}` + `{tag}` → origin")),
        Ok(g) => {
            out.ok = false;
            step(&mut out, "push", "fail", "Push", format!("{}. Commit and tag exist locally; retry `git push --atomic origin {branch} {tag}`", first_lines(&g.err, 2)));
            return Ok(out);
        }
        Err(e) => {
            out.ok = false;
            step(&mut out, "push", "fail", "Push", e);
            return Ok(out);
        }
    }
    if mode == "ci" {
        step(&mut out, "release", "ok", "Release", format!("CI is building `{tag}`: `vx release verify {target}` to follow it"));
        return Ok(out);
    }
    if mode != "gh" {
        return Ok(out);
    }

    // gh mode: draft release with notes and checksummed assets.
    let mut files: Vec<String> = assets.iter().map(|p| p.to_string_lossy().to_string()).collect();
    if !assets.is_empty() {
        let sums: Result<String, String> = assets
            .iter()
            .map(|p| Ok(format!("{}  {}\n", sha256(p)?, p.file_name().and_then(|n| n.to_str()).unwrap_or("asset"))))
            .collect();
        let sums_path = ws.join(".vireo/release-assets").join(&tag).join("SHA256SUMS.txt");
        match sums.and_then(|s| {
            std::fs::create_dir_all(sums_path.parent().unwrap()).map_err(|e| e.to_string())?;
            std::fs::write(&sums_path, s).map_err(|e| e.to_string())
        }) {
            Ok(()) => files.push(sums_path.to_string_lossy().to_string()),
            Err(e) => step(&mut out, "assets", "warn", "Checksums", e),
        }
    }
    let notes_arg = full_notes.to_string_lossy().to_string();
    let mut args: Vec<&str> = vec!["release", "create", &tag, "--draft", "--verify-tag", "--title", &tag, "--notes-file", &notes_arg];
    if target.is_pre() {
        args.push("--prerelease");
    }
    args.extend(files.iter().map(String::as_str));
    match gh_cmd(ws, &args, 600) {
        Ok((true, url, _)) => {
            out.url = url.lines().last().map(str::to_string);
            step(&mut out, "release", "ok", "GitHub release", "draft created".into());
            if o.publish {
                match gh_cmd(ws, &["release", "edit", &tag, "--draft=false"], 60) {
                    Ok((true, ..)) => step(&mut out, "publish", "ok", "Published", format!("`{tag}` is public")),
                    Ok((false, _, e)) | Err(e) => {
                        out.ok = false;
                        step(&mut out, "publish", "fail", "Published", first_lines(&e, 2));
                    }
                }
            }
        }
        Ok((false, _, e)) | Err(e) => {
            out.ok = false;
            step(&mut out, "release", "fail", "GitHub release", format!("{}. Tag is pushed; retry `gh release create {tag} --draft --verify-tag`", first_lines(&e, 2)));
        }
    }
    Ok(out)
}

/// Stage a GitHub DRAFT release for the target version from its notes file, without bumping,
/// committing, tagging or pushing. In CI mode the draft is what the later tag push fills in (the
/// workflow attaches the build to an existing release and keeps these notes), so nothing is public
/// until the draft is promoted. Re-running updates the draft's notes in place.
pub fn draft(ctx: &Ctx, version: Option<&str>, notes_file: Option<&str>, dry_run: bool) -> Result<String, String> {
    let ws = &ctx.ws;
    let target = ctx.target(version)?;
    let tag = ctx.tag_for(&target);
    let (owner, repo) = notes::github_repo(ws).ok_or("no GitHub `origin` remote: a draft release needs one")?;
    let notes_rel = notes_file.map(str::to_string).unwrap_or_else(|| ctx.notes_path(&tag));
    if !ws.join(&notes_rel).is_file() {
        return Err(format!("notes file `{notes_rel}` does not exist; run `release notes {target} --write` first"));
    }
    match gh_cmd(ws, &["auth", "status"], 20) {
        Ok((true, ..)) => {}
        Ok((false, ..)) | Err(_) => return Err("GitHub CLI is not authenticated: run `gh auth login`".into()),
    }
    let branch = git_ok(ws, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|_| "HEAD".into());
    let existing = gh_cmd(ws, &["release", "view", &tag, "--json", "isDraft", "--jq", ".isDraft"], 30).ok().filter(|r| r.0).map(|r| r.1 == "true");
    if existing == Some(false) {
        return Err(format!("`{tag}` is already a published release; nothing to draft"));
    }
    let mut title = repo.clone();
    if let Some(c) = title.get(..1) {
        title = format!("{}{}", c.to_uppercase(), &title[1..]);
    }
    let title = format!("{title} {tag}");
    let verb = if existing.is_some() { "update the notes of the existing draft" } else { "create a draft" };
    let next = match ctx.mode().as_str() {
        "ci" => format!("next: `release publish {target}` bumps, tags and pushes; CI then builds and fills this draft. Publish it with `gh release edit {tag} --draft=false`."),
        _ => format!("next: `release publish {target}` to bump and tag; promote the draft with `gh release edit {tag} --draft=false`."),
    };
    if dry_run {
        return Ok(format!("draft {tag} (dry run): would {verb} on {owner}/{repo} from `{notes_rel}` (target `{branch}`); nothing changed\n{next}"));
    }
    let (ok, out, err) = if existing.is_some() {
        gh_cmd(ws, &["release", "edit", &tag, "--title", &title, "--notes-file", &notes_rel], 60)?
    } else {
        let mut args = vec!["release", "create", &tag, "--draft", "--target", &branch, "--title", &title, "--notes-file", &notes_rel];
        if target.is_pre() {
            args.push("--prerelease");
        }
        gh_cmd(ws, &args, 60)?
    };
    if !ok {
        return Err(format!("gh failed: {}", first_lines(&err, 3)));
    }
    let url = out.lines().last().unwrap_or("");
    Ok(format!("draft {tag}: {} from `{notes_rel}` \u{2192} {url}\nstill a draft: nothing is public, no tag pushed\n{next}", if existing.is_some() { "notes updated" } else { "created" }))
}
const RUN_FIELDS: &str = "databaseId,name,workflowName,status,conclusion,url,headSha,event";
/// Workflow-run states that mean "not finished yet".
const LIVE_RUN: [&str; 5] = ["queued", "in_progress", "waiting", "requested", "pending"];

fn run_is_live(r: &Value) -> bool {
    r["status"].as_str().is_some_and(|s| LIVE_RUN.contains(&s))
}

fn parse_runs(out: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(out).ok().and_then(|j| j.as_array().cloned()).unwrap_or_default()
}

/// Runs for `tag`: those GitHub already indexes under the tag's branch ref, else (CI mode) recent
/// `push` runs whose head commit is the tag's commit, which show up before the branch index does.
fn runs_for_tag(ws: &Path, tag: &str, ci_mode: bool) -> Vec<Value> {
    let by_branch = gh_cmd(ws, &["run", "list", "--branch", tag, "--limit", "5", "--json", RUN_FIELDS], 30)
        .ok()
        .filter(|r| r.0)
        .map(|r| parse_runs(&r.1))
        .unwrap_or_default();
    if !by_branch.is_empty() || !ci_mode {
        return by_branch;
    }
    let Ok(sha) = git_ok(ws, &["rev-list", "-n1", tag]) else { return by_branch };
    gh_cmd(ws, &["run", "list", "--event", "push", "--limit", "10", "--json", RUN_FIELDS], 30)
        .ok()
        .filter(|r| r.0)
        .map(|r| parse_runs(&r.1))
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r["headSha"].as_str().is_some_and(|h| h == sha.trim()))
        .collect()
}

/// What `gh` says about the GitHub release of a tag.
#[derive(Clone, Debug)]
pub(crate) enum ReleaseFact {
    Found { state: &'static str, assets: usize, checksums: bool, url: String },
    Missing,
    Error(String),
}

/// Everything `verify` learns from git and `gh`, separated from the verdict so the verdict is a
/// pure function (unit-tested without a network or a real `gh`).
#[derive(Clone, Debug, Default)]
pub(crate) struct VerifyFacts {
    pub local_tag: bool,
    /// `None`: no `origin`. `Some(None)`: origin unreachable. `Some(Some(pushed))`.
    pub remote_tag: Option<Option<bool>>,
    /// `(owner, repo)` of a GitHub `origin`.
    pub repo: Option<(String, String)>,
    pub release: Option<ReleaseFact>,
    /// Workflow runs for the tag, newest first.
    pub runs: Vec<Value>,
}

fn gather_facts(ctx: &Ctx, tag: &str, ci_mode: bool) -> VerifyFacts {
    let ws = &ctx.ws;
    let mut f = VerifyFacts {
        local_tag: git(ws, &["rev-parse", "-q", "--verify", &format!("refs/tags/{tag}")]).is_ok_and(|g| g.ok),
        ..Default::default()
    };
    if has_origin(ws) {
        f.remote_tag = Some(match git_t(ws, &["ls-remote", "--tags", "origin", &format!("refs/tags/{tag}")], 30) {
            Ok(g) if g.ok => Some(!g.out.is_empty()),
            _ => None,
        });
    }
    f.repo = notes::github_repo(ws);
    if f.repo.is_some() {
        f.release = Some(match gh_cmd(ws, &["release", "view", tag, "--json", "isDraft,isPrerelease,url,assets"], 30) {
            Ok((true, out, _)) => {
                let j: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
                let assets = j["assets"].as_array();
                ReleaseFact::Found {
                    state: if j["isDraft"].as_bool() == Some(true) {
                        "draft"
                    } else if j["isPrerelease"].as_bool() == Some(true) {
                        "prerelease"
                    } else {
                        "published"
                    },
                    assets: assets.map_or(0, Vec::len),
                    checksums: assets.is_some_and(|a| a.iter().any(|x| x["name"].as_str().is_some_and(|s| s.to_ascii_lowercase().contains("sha256")))),
                    url: j["url"].as_str().unwrap_or("").to_string(),
                }
            }
            Ok((false, ..)) => ReleaseFact::Missing,
            Err(e) => ReleaseFact::Error(e),
        });
        f.runs = runs_for_tag(ws, tag, ci_mode);
    }
    f
}

pub fn verify(ctx: &Ctx, target: &Ver) -> Report {
    let tag = ctx.tag_for(target);
    let mode = ctx.mode();
    // A tag push is expected to start CI only in `ci` mode with a workflow whose filters match the tag.
    let ci_expected = mode == "ci" && ctx.ci_workflow_details().iter().any(|w| ci::tag_matches_patterns(&tag, &w.tag_patterns));
    let facts = gather_facts(ctx, &tag, mode == "ci");
    judge(&mode, ci_expected, target, tag, facts)
}

/// The verdict: checks for what exists, and `pending` (never "healthy") while CI or the GitHub
/// release is still unfinished. A real failure always wins over pending.
pub(crate) fn judge(mode: &str, ci_expected: bool, target: &Ver, tag: String, facts: VerifyFacts) -> Report {
    let ver = target.to_string();
    let mut v: Vec<Check> = Vec::new();
    let (mut pending, mut ci_url, mut next_step): (bool, Option<String>, Option<String>) = (false, None, None);
    v.push(if facts.local_tag {
        ck("tag-local", "ok", "Local tag", format!("`{tag}`"))
    } else {
        ck("tag-local", "fail", "Local tag", format!("`{tag}` not found"))
    });
    let pushed = facts.remote_tag == Some(Some(true));
    match facts.remote_tag {
        Some(Some(true)) => v.push(ck("tag-remote", "ok", "Remote tag", "present on origin")),
        Some(Some(false)) => v.push(ck("tag-remote", "fail", "Remote tag", "not pushed to origin")),
        Some(None) => v.push(ck("tag-remote", "warn", "Remote tag", "could not reach origin")),
        None => {}
    }
    if let Some((owner, repo)) = &facts.repo {
        let actions_url = format!("https://github.com/{owner}/{repo}/actions");
        let waiting_on_ci = ci_expected && pushed;
        let release = facts.release.clone().unwrap_or(ReleaseFact::Missing);
        v.push(match release {
            ReleaseFact::Found { state, assets, checksums, url } => {
                if state == "draft" && (waiting_on_ci || mode == "gh") {
                    pending = true;
                    ci_url = (!url.is_empty()).then(|| url.clone());
                    next_step = Some(format!("the release is still a draft: review it, then publish with `gh release edit {tag} --draft=false`, and re-run `vx release verify {ver}`"));
                }
                ck("release", if state == "draft" { "warn" } else { "ok" }, "GitHub release", format!("{state}, {assets} asset(s){}, {url}", if checksums { " incl. checksums" } else { "" }))
            }
            // In `gh` mode `publish` creates the release itself: a missing one is a failure, not a wait.
            ReleaseFact::Missing if mode == "gh" => {
                ck("release", "fail", "GitHub release", format!("not found: run `vx release publish {ver}` or `gh release create {tag}`"))
            }
            ReleaseFact::Missing => {
                if waiting_on_ci {
                    pending = true;
                    ci_url = Some(actions_url.clone());
                    next_step = Some(format!("re-run `vx release verify {ver}` in a moment or check {actions_url}"));
                }
                ck("release", "warn", "GitHub release", "not found (yet)")
            }
            ReleaseFact::Error(e) => ck("release", "warn", "GitHub release", e),
        });
        v.push(if let Some(r) = facts.runs.first() {
            let (st, con) = (r["status"].as_str().unwrap_or(""), r["conclusion"].as_str().unwrap_or(""));
            let status = match (st, con) {
                ("completed", "success") => "ok",
                ("completed", _) => "fail",
                _ => "warn",
            };
            if let Some(live) = facts.runs.iter().find(|r| run_is_live(r)) {
                pending = true;
                ci_url = live["url"].as_str().map(str::to_string).or(ci_url.take());
                next_step = Some(match live["databaseId"].as_u64() {
                    Some(id) => format!("`gh run watch {id}` or re-run `vx release verify {ver}`"),
                    None => format!("re-run `vx release verify {ver}` in a moment"),
                });
            }
            let name = r["workflowName"].as_str().filter(|n| !n.is_empty()).or(r["name"].as_str()).unwrap_or("workflow");
            ck("ci", status, "CI run", format!("{name} {st}{} {}", if con.is_empty() { String::new() } else { format!("/{con}") }, r["url"].as_str().unwrap_or("")))
        } else if waiting_on_ci {
            pending = true;
            ci_url.get_or_insert_with(|| actions_url.clone());
            next_step.get_or_insert_with(|| format!("re-run `vx release verify {ver}` in a moment or check {actions_url}"));
            ck("ci", "warn", "CI run", "no workflow run for this tag yet (CI may still be starting)")
        } else {
            ck("ci", "skip", "CI run", "no workflow run for this tag")
        });
    }
    let mut report = Report { verifying: true, ..Report::new(target, tag, v) };
    report.pending = pending && report.ok;
    if report.pending {
        report.ci_url = ci_url;
        report.next_step = next_step;
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ver() -> Ver {
        Ver::parse("1.2.3").unwrap()
    }

    fn facts(release: ReleaseFact, runs: Vec<Value>) -> VerifyFacts {
        VerifyFacts {
            local_tag: true,
            remote_tag: Some(Some(true)),
            repo: Some(("acme".into(), "app".into())),
            release: Some(release),
            runs,
        }
    }

    #[test]
    fn live_run_makes_the_release_pending_with_link_and_next_step() {
        let run = json!({"databaseId": 42, "workflowName": "release", "status": "in_progress", "conclusion": "", "url": "https://github.com/acme/app/actions/runs/42"});
        let r = judge("ci", true, &ver(), "v1.2.3".into(), facts(ReleaseFact::Missing, vec![run]));
        assert!(r.ok && r.pending, "{}", r.render());
        assert_eq!(r.ci_url.as_deref(), Some("https://github.com/acme/app/actions/runs/42"));
        assert!(r.next_step.as_deref().unwrap().contains("gh run watch 42"));
        let t = r.render();
        assert!(t.contains("⏳ release pending") && !t.contains("release looks healthy") && t.contains("actions/runs/42"), "{t}");
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["pending"], true);
        assert!(j["ci_url"].is_string() && j["next_step"].is_string());
    }

    #[test]
    fn ci_mode_without_a_run_or_release_yet_is_pending_with_the_actions_page() {
        let r = judge("ci", true, &ver(), "v1.2.3".into(), facts(ReleaseFact::Missing, vec![]));
        assert!(r.pending && r.ok, "{}", r.render());
        assert_eq!(r.ci_url.as_deref(), Some("https://github.com/acme/app/actions"));
        assert!(r.next_step.as_deref().unwrap().contains("vx release verify 1.2.3"));
        // A draft release in ci mode also waits for someone to publish it.
        let draft = ReleaseFact::Found { state: "draft", assets: 3, checksums: true, url: "https://github.com/acme/app/releases/tag/v1.2.3".into() };
        let ok_run = json!({"status": "completed", "conclusion": "success", "workflowName": "release", "url": "u"});
        let r = judge("ci", true, &ver(), "v1.2.3".into(), facts(draft, vec![ok_run]));
        assert!(r.pending && r.next_step.as_deref().unwrap().contains("draft=false"), "{}", r.render());
    }

    #[test]
    fn healthy_only_when_published_and_ci_succeeded() {
        let done = ReleaseFact::Found { state: "published", assets: 2, checksums: true, url: "u".into() };
        let ok_run = json!({"status": "completed", "conclusion": "success", "workflowName": "release", "url": "u"});
        let r = judge("ci", true, &ver(), "v1.2.3".into(), facts(done, vec![ok_run]));
        assert!(r.ok && !r.pending && r.ci_url.is_none() && r.next_step.is_none());
        assert!(r.render().contains("release looks healthy"), "{}", r.render());
        let j = serde_json::to_value(&r).unwrap();
        assert!(j.get("pending").is_none() && j.get("ci_url").is_none(), "{j}");
    }

    #[test]
    fn gh_mode_missing_release_fails_and_draft_is_pending() {
        let r = judge("gh", false, &ver(), "v1.2.3".into(), facts(ReleaseFact::Missing, vec![]));
        assert!(!r.ok && !r.pending, "{}", r.render());
        let line = r.checks.iter().find(|c| c.id == "release").unwrap();
        assert_eq!(line.status, "fail");
        assert!(line.detail.contains("vx release publish 1.2.3") && line.detail.contains("gh release create v1.2.3"), "{}", line.detail);
        assert!(r.render().contains("release has problems"));
        let draft = ReleaseFact::Found { state: "draft", assets: 0, checksums: false, url: "u".into() };
        let r = judge("gh", false, &ver(), "v1.2.3".into(), facts(draft, vec![]));
        assert!(r.ok && r.pending && r.next_step.as_deref().unwrap().contains("gh release edit v1.2.3 --draft=false"), "{}", r.render());
    }

    #[test]
    fn a_failed_run_beats_pending() {
        let bad = json!({"status": "completed", "conclusion": "failure", "workflowName": "release", "url": "u"});
        let r = judge("ci", true, &ver(), "v1.2.3".into(), facts(ReleaseFact::Missing, vec![bad]));
        assert!(!r.ok && !r.pending, "{}", r.render());
    }

    #[test]
    fn run_states_that_count_as_live() {
        for s in ["queued", "in_progress", "waiting", "requested", "pending"] {
            assert!(run_is_live(&json!({ "status": s })), "{s}");
        }
        assert!(!run_is_live(&json!({"status": "completed"})));
        assert_eq!(parse_runs("[{\"status\":\"queued\"}]").len(), 1);
        assert!(parse_runs("not json").is_empty());
    }
}
