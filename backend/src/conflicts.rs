//! Merge-conflict resolution for merges, rebases, cherry-picks, reverts and stash pops.
//!
//! Lists unmerged paths, says what "current" and "incoming" mean for the operation in progress
//! (the sides swap during a rebase, a common source of mistakes), serves the three index stages
//! of a file, and applies resolutions: an edited result, one whole side, deletion, or
//! re-creating the conflict (optionally with the base version, diff3 style).

use crate::git::{detect_git_state, is_binary_bytes, resolve_git_dirs, run_git, run_git_bytes, CommandRes};
use crate::state::{resolve_safe_path, AppState};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Files above this size are resolved whole-file only (no inline merge editor).
const MAX_INLINE_BYTES: usize = 4 * 1024 * 1024;

type ApiErr = (StatusCode, String);

#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct ConflictSide {
    /// Short name: a branch, ref or abbreviated commit.
    pub label: String,
    /// The commit subject on that side, when known.
    pub detail: String,
    /// What this side is for the current operation, in plain words.
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ConflictContext {
    pub state: Option<String>,
    /// Index stage 2 (`--ours`).
    pub current: ConflictSide,
    /// Index stage 3 (`--theirs`).
    pub incoming: ConflictSide,
    /// Rebase progress: (current step, total steps).
    pub step: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConflictFile {
    pub path: String,
    /// both_modified | both_added | deleted_by_us | deleted_by_them | added_by_us |
    /// added_by_them | both_deleted
    pub kind: String,
    /// Conflict blocks (`<<<<<<<` lines) still in the working file.
    pub markers: usize,
    pub binary: bool,
}

#[derive(Serialize)]
pub struct ConflictsRes {
    pub context: ConflictContext,
    pub files: Vec<ConflictFile>,
}

#[derive(Serialize)]
pub struct ConflictDetail {
    pub path: String,
    /// As in [`ConflictFile::kind`], or "none" when the path is no longer unmerged.
    pub kind: String,
    /// Binary or too large for the inline editor: only whole-file choices apply.
    pub binary: bool,
    pub working: Option<String>,
    pub base: Option<String>,
    pub current: Option<String>,
    pub incoming: Option<String>,
    pub context: ConflictContext,
}

#[derive(Deserialize)]
pub struct ConflictQuery {
    pub path: String,
}

#[derive(Deserialize)]
pub struct ResolveReq {
    pub path: String,
    /// save | mark | current | incoming | delete | restart
    pub action: String,
    pub content: Option<String>,
    /// For `restart`: merge | diff3 | zdiff3
    pub style: Option<String>,
    /// For `mark`: stage even though conflict markers remain.
    pub force: Option<bool>,
}

/// Maps the set of index stages present for a path to git's conflict kind.
fn kind_for(stages: &[bool; 3]) -> &'static str {
    match stages {
        [true, true, true] => "both_modified",
        [false, true, true] => "both_added",
        [true, true, false] => "deleted_by_them",
        [true, false, true] => "deleted_by_us",
        [false, true, false] => "added_by_us",
        [false, false, true] => "added_by_them",
        [true, false, false] => "both_deleted",
        [false, false, false] => "none",
    }
}

/// Counts conflict blocks: lines starting with 7+ `<` followed by a space or end of line.
pub fn count_markers(text: &str) -> usize {
    text.lines()
        .filter(|l| {
            let n = l.bytes().take_while(|&b| b == b'<').count();
            n >= 7 && matches!(l.as_bytes().get(n), None | Some(b' ') | Some(b'\r'))
        })
        .count()
}

/// Parses `git ls-files -u -z`: `<mode> <sha> <stage>\t<path>\0` per entry.
fn parse_unmerged(raw: &[u8]) -> BTreeMap<String, [bool; 3]> {
    let mut out: BTreeMap<String, [bool; 3]> = BTreeMap::new();
    for rec in raw.split(|&b| b == 0) {
        let rec = String::from_utf8_lossy(rec);
        let Some((meta, path)) = rec.split_once('\t') else { continue };
        let Some(stage) = meta.split(' ').nth(2).and_then(|s| s.parse::<usize>().ok()) else { continue };
        if (1..=3).contains(&stage) {
            out.entry(path.replace('\\', "/")).or_default()[stage - 1] = true;
        }
    }
    out
}

/// The quoted name in the first line of MERGE_MSG ("Merge branch 'feature' into main").
fn merge_msg_name(msg: &str) -> Option<String> {
    let line = msg.lines().next()?;
    if !line.starts_with("Merge ") {
        return None;
    }
    let start = line.find('\'')? + 1;
    let len = line[start..].find('\'')?;
    let name = &line[start..start + len];
    (!name.is_empty()).then(|| name.to_string())
}

fn read_trim(path: &Path) -> Option<String> {
    let s = std::fs::read_to_string(path).ok()?;
    let s = s.lines().next().unwrap_or("").trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// `(short hash, subject)` of a revision.
async fn commit_line(ws: &Path, rev: &str) -> Option<(String, String)> {
    let (ok, out, _) = run_git(ws, &["log", "-1", "--format=%h%x1f%s", rev, "--"]).await.ok()?;
    if !ok {
        return None;
    }
    let (h, s) = out.trim_end().split_once('\x1f')?;
    Some((h.to_string(), s.to_string()))
}

/// A branch, remote branch or tag pointing at `sha`, if any.
async fn ref_name_at(ws: &Path, sha: &str) -> Option<String> {
    let (ok, out, _) = run_git(
        ws,
        &["for-each-ref", "--points-at", sha, "--format=%(refname:short)", "refs/heads", "refs/remotes", "refs/tags"],
    )
    .await
    .ok()?;
    if !ok {
        return None;
    }
    out.lines().map(str::trim).find(|l| !l.is_empty() && !l.ends_with("/HEAD")).map(str::to_string)
}

async fn head_side(ws: &Path, role: &str) -> ConflictSide {
    let branch = run_git(ws, &["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .ok()
        .filter(|(ok, _, _)| *ok)
        .map(|(_, o, _)| o.trim().to_string())
        .filter(|s| !s.is_empty());
    let line = commit_line(ws, "HEAD").await;
    ConflictSide {
        label: branch.or_else(|| line.as_ref().map(|l| l.0.clone())).unwrap_or_else(|| "HEAD".into()),
        detail: line.map(|l| l.1).unwrap_or_default(),
        role: role.to_string(),
    }
}

async fn commit_side(ws: &Path, sha: &str, label: Option<String>, role: &str) -> ConflictSide {
    let line = commit_line(ws, sha).await;
    let short = line.as_ref().map(|l| l.0.clone()).unwrap_or_else(|| sha.chars().take(7).collect());
    ConflictSide {
        label: label.unwrap_or(short),
        detail: line.map(|l| l.1).unwrap_or_default(),
        role: role.to_string(),
    }
}

pub async fn conflict_context(ws: &Path) -> ConflictContext {
    let Some(dirs) = resolve_git_dirs(ws) else { return ConflictContext::default() };
    let gd = dirs.git_dir.clone();
    let state = detect_git_state(&dirs);
    let mut ctx = ConflictContext { state: state.clone(), ..Default::default() };
    match state.as_deref() {
        Some("merge") => {
            ctx.current = head_side(ws, "Your branch (HEAD), the one you are merging into").await;
            if let Some(sha) = read_trim(&gd.join("MERGE_HEAD")) {
                let name = match std::fs::read_to_string(gd.join("MERGE_MSG")).ok().and_then(|m| merge_msg_name(&m)) {
                    Some(n) => Some(n),
                    None => ref_name_at(ws, &sha).await,
                };
                ctx.incoming = commit_side(ws, &sha, name, "The branch being merged in").await;
            }
        }
        Some("rebase") => {
            let rb = if gd.join("rebase-merge").is_dir() { gd.join("rebase-merge") } else { gd.join("rebase-apply") };
            let branch = read_trim(&rb.join("head-name")).map(|h| h.trim_start_matches("refs/heads/").to_string());
            if let Some(onto) = read_trim(&rb.join("onto")) {
                let name = ref_name_at(ws, &onto).await;
                let mut side = commit_side(
                    ws,
                    &onto,
                    name,
                    "The branch you are rebasing onto, plus your commits replayed so far",
                )
                .await;
                if let Some((_, subject)) = commit_line(ws, "HEAD").await {
                    side.detail = subject;
                }
                ctx.current = side;
            } else {
                ctx.current = head_side(ws, "The branch you are rebasing onto").await;
            }
            let replayed = read_trim(&gd.join("REBASE_HEAD")).or_else(|| read_trim(&rb.join("stopped-sha")));
            if let Some(sha) = replayed {
                let mut side = commit_side(ws, &sha, None, "Your commit being replayed").await;
                if let Some(b) = branch {
                    side.label = format!("{} ({b})", side.label);
                }
                ctx.incoming = side;
            }
            let num = |names: [&str; 2]| names.iter().find_map(|n| read_trim(&rb.join(n))?.parse::<u32>().ok());
            if let (Some(cur), Some(total)) = (num(["msgnum", "next"]), num(["end", "last"])) {
                ctx.step = Some((cur, total));
            }
        }
        Some("cherry-pick") => {
            ctx.current = head_side(ws, "Your branch (HEAD)").await;
            if let Some(sha) = read_trim(&gd.join("CHERRY_PICK_HEAD")) {
                ctx.incoming = commit_side(ws, &sha, None, "The commit being cherry-picked").await;
            }
        }
        Some("revert") => {
            ctx.current = head_side(ws, "Your branch (HEAD)").await;
            if let Some(sha) = read_trim(&gd.join("REVERT_HEAD")) {
                let mut side = commit_side(ws, &sha, None, "The changes that undo the reverted commit").await;
                side.label = format!("revert of {}", side.label);
                ctx.incoming = side;
            }
        }
        _ => {
            ctx.current = head_side(ws, "Your working tree (HEAD)").await;
            ctx.incoming = ConflictSide {
                label: "Incoming".into(),
                detail: String::new(),
                role: "The changes being applied (for example a stash)".into(),
            };
        }
    }
    ctx
}

async fn unmerged(ws: &Path) -> Result<BTreeMap<String, [bool; 3]>, ApiErr> {
    let (ok, raw, err) =
        run_git_bytes(ws, &["ls-files", "-u", "-z"]).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if !ok {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, err));
    }
    Ok(parse_unmerged(&raw))
}

pub async fn list_conflicts(State(state): State<AppState>) -> Result<Json<ConflictsRes>, ApiErr> {
    let ws = state.workspace_path().await;
    let (map, context) = tokio::join!(unmerged(&ws), conflict_context(&ws));
    let mut files = Vec::new();
    for (path, stages) in map? {
        let full = resolve_safe_path(&ws, &path).ok();
        // Too big to show inline is treated as binary, as in `get_conflict`: no need to read it.
        let too_big = match &full {
            Some(f) => tokio::fs::metadata(f).await.is_ok_and(|m| m.len() > MAX_INLINE_BYTES as u64),
            None => false,
        };
        let bytes = match full {
            Some(full) if !too_big => tokio::fs::read(full).await.ok(),
            _ => None,
        };
        let binary = too_big || bytes.as_deref().map(is_binary_bytes).unwrap_or(false);
        let markers = match &bytes {
            Some(b) if !binary => count_markers(&String::from_utf8_lossy(b)),
            _ => 0,
        };
        files.push(ConflictFile { path, kind: kind_for(&stages).to_string(), markers, binary });
    }
    Ok(Json(ConflictsRes { context, files }))
}

/// Stage `n` of `rel`. `./` makes the path relative to the workspace, not the repository root.
async fn stage_blob(ws: &Path, n: u8, rel: &str) -> Option<Vec<u8>> {
    let spec = format!(":{n}:./{rel}");
    match run_git_bytes(ws, &["show", &spec]).await {
        Ok((true, bytes, _)) => Some(bytes),
        _ => None,
    }
}

fn clean_rel(path: &str) -> Result<String, ApiErr> {
    let rel = path.trim().replace('\\', "/");
    if rel.is_empty() || rel.starts_with('-') {
        return Err((StatusCode::BAD_REQUEST, "Invalid path".to_string()));
    }
    Ok(rel)
}

pub async fn get_conflict(
    State(state): State<AppState>,
    Query(q): Query<ConflictQuery>,
) -> Result<Json<ConflictDetail>, ApiErr> {
    let ws = state.workspace_path().await;
    let rel = clean_rel(&q.path)?;
    let full = resolve_safe_path(&ws, &rel).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let (base, cur, inc, working, context) = tokio::join!(
        stage_blob(&ws, 1, &rel),
        stage_blob(&ws, 2, &rel),
        stage_blob(&ws, 3, &rel),
        async { tokio::fs::read(&full).await.ok() },
        conflict_context(&ws),
    );
    let kind = kind_for(&[base.is_some(), cur.is_some(), inc.is_some()]).to_string();
    let binary = [&base, &cur, &inc, &working]
        .iter()
        .any(|b| b.as_deref().map(|b| b.len() > MAX_INLINE_BYTES || is_binary_bytes(b)).unwrap_or(false));
    let text = |b: Option<Vec<u8>>| if binary { None } else { b.map(|b| String::from_utf8_lossy(&b).into_owned()) };
    Ok(Json(ConflictDetail {
        path: rel,
        kind,
        binary,
        working: text(working),
        base: text(base),
        current: text(cur),
        incoming: text(inc),
        context,
    }))
}

fn res(ok: bool, stdout: impl Into<String>, stderr: impl Into<String>) -> Json<CommandRes> {
    Json(CommandRes { ok, stdout: stdout.into(), stderr: stderr.into() })
}

async fn git(ws: &Path, args: &[&str]) -> Result<(bool, String, String), ApiErr> {
    run_git(ws, args).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))
}

pub async fn resolve_conflict(
    State(state): State<AppState>,
    Json(req): Json<ResolveReq>,
) -> Result<Json<CommandRes>, ApiErr> {
    let ws = state.workspace_path().await;
    let rel = clean_rel(&req.path)?;
    let full = resolve_safe_path(&ws, &rel).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    if let Some(content) = &req.content {
        if !matches!(req.action.as_str(), "save" | "mark") {
            return Err((StatusCode::BAD_REQUEST, "content is only accepted with save or mark".into()));
        }
        tokio::fs::write(&full, content).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }

    let out = match req.action.as_str() {
        "save" => {
            if req.content.is_none() {
                return Err((StatusCode::BAD_REQUEST, "save needs content".into()));
            }
            res(true, "Saved", "")
        }
        "mark" => {
            let markers = match tokio::fs::read(&full).await {
                Ok(b) if !is_binary_bytes(&b) => count_markers(&String::from_utf8_lossy(&b)),
                _ => 0,
            };
            if markers > 0 && !req.force.unwrap_or(false) {
                return Ok(res(
                    false,
                    "",
                    format!("{rel} still contains {markers} conflict marker block(s); resolve them or force it"),
                ));
            }
            // `add -A` also records a resolution that deleted the file.
            let (ok, o, e) = git(&ws, &["add", "-A", "--", &rel]).await?;
            res(ok, o, e)
        }
        side @ ("current" | "incoming") => {
            let (stage, flag) = if side == "current" { (2, "--ours") } else { (3, "--theirs") };
            if stage_blob(&ws, stage, &rel).await.is_some() {
                let (ok, o, e) = git(&ws, &["checkout", flag, "--", &rel]).await?;
                if !ok {
                    return Ok(res(ok, o, e));
                }
                let (ok, o, e) = git(&ws, &["add", "--", &rel]).await?;
                res(ok, o, e)
            } else {
                // That side deleted the file: taking it means deleting.
                let (ok, o, e) = git(&ws, &["rm", "-q", "-f", "--ignore-unmatch", "--", &rel]).await?;
                res(ok, o, e)
            }
        }
        "delete" => {
            let (ok, o, e) = git(&ws, &["rm", "-q", "-f", "--ignore-unmatch", "--", &rel]).await?;
            res(ok, o, e)
        }
        "restart" => {
            let style = req.style.as_deref().unwrap_or("merge");
            if !matches!(style, "merge" | "diff3" | "zdiff3") {
                return Err((StatusCode::BAD_REQUEST, "style must be merge, diff3 or zdiff3".into()));
            }
            let opt = format!("--conflict={style}");
            let (ok, o, e) = git(&ws, &["checkout", &opt, "--", &rel]).await?;
            res(ok, o, e)
        }
        _ => return Err((StatusCode::BAD_REQUEST, "Invalid conflict action".into())),
    };
    state.notify_fs_changed(vec![rel, "git:resolve".to_string()]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unmerged_stages_into_kinds() {
        let raw = b"100644 aaa 1\tsrc/a.rs\x00100644 bbb 2\tsrc/a.rs\x00100644 ccc 3\tsrc/a.rs\0\
100644 ddd 1\tgone.txt\x00100644 eee 2\tgone.txt\x00100644 fff 2\tnew.txt\x00100644 ggg 3\tnew.txt\0";
        let m = parse_unmerged(raw);
        assert_eq!(kind_for(&m["src/a.rs"]), "both_modified");
        assert_eq!(kind_for(&m["gone.txt"]), "deleted_by_them");
        assert_eq!(kind_for(&m["new.txt"]), "both_added");
    }

    #[test]
    fn counts_only_real_conflict_markers() {
        let text = "a\n<<<<<<< HEAD\nx\n=======\ny\n>>>>>>> b\n<<<<<<<\n<<<<<<<<< long\n<<<<<<<x\n<<<< short\n";
        assert_eq!(count_markers(text), 3);
        assert_eq!(count_markers("<<<<<<< ours\r\n"), 1);
    }

    #[test]
    fn reads_branch_name_from_merge_msg() {
        assert_eq!(merge_msg_name("Merge branch 'feature/x' into main\n"), Some("feature/x".into()));
        assert_eq!(
            merge_msg_name("Merge remote-tracking branch 'origin/main'\n\n# Conflicts:"),
            Some("origin/main".into())
        );
        assert_eq!(merge_msg_name("Some message"), None);
    }

    #[tokio::test]
    async fn resolves_a_real_merge_conflict() {
        let dir = std::env::temp_dir().join(format!("vireo-conflict-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.as_path();
        let sh = |args: &[&str]| {
            let st = std::process::Command::new("git").args(args).current_dir(ws).output().unwrap();
            assert!(st.status.success() || args[0] == "merge", "{args:?}: {}", String::from_utf8_lossy(&st.stderr));
        };
        sh(&["init", "-q", "-b", "main"]);
        sh(&["config", "user.email", "t@example.com"]);
        sh(&["config", "user.name", "t"]);
        sh(&["config", "commit.gpgsign", "false"]);
        sh(&["config", "core.hooksPath", "/dev/null"]);
        std::fs::write(dir.join("f.txt"), "one\ntwo\nthree\n").unwrap();
        sh(&["add", "."]);
        sh(&["commit", "-qm", "base"]);
        sh(&["checkout", "-qb", "feature"]);
        std::fs::write(dir.join("f.txt"), "one\nTWO-feature\nthree\n").unwrap();
        sh(&["commit", "-qam", "feature change"]);
        sh(&["checkout", "-q", "main"]);
        std::fs::write(dir.join("f.txt"), "one\nTWO-main\nthree\n").unwrap();
        sh(&["commit", "-qam", "main change"]);
        sh(&["merge", "-q", "feature"]);

        let map = unmerged(ws).await.unwrap();
        assert_eq!(kind_for(&map["f.txt"]), "both_modified");
        let ctx = conflict_context(ws).await;
        assert_eq!(ctx.state.as_deref(), Some("merge"));
        assert_eq!(ctx.current.label, "main");
        assert_eq!(ctx.incoming.label, "feature");
        assert_eq!(ctx.incoming.detail, "feature change");
        assert_eq!(stage_blob(ws, 1, "f.txt").await.as_deref(), Some(&b"one\ntwo\nthree\n"[..]));

        let (ok, _, _) = run_git(ws, &["checkout", "--conflict=diff3", "--", "f.txt"]).await.unwrap();
        assert!(ok);
        let text = std::fs::read_to_string(dir.join("f.txt")).unwrap();
        assert!(text.contains("||||||| "), "{text}");
        assert_eq!(count_markers(&text), 1);

        let (ok, _, _) = run_git(ws, &["checkout", "--theirs", "--", "f.txt"]).await.unwrap();
        assert!(ok);
        run_git(ws, &["add", "--", "f.txt"]).await.unwrap();
        assert!(unmerged(ws).await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
