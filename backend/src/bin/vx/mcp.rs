//! Zero-dependency JSON-RPC 2.0 stdio MCP server exposing Vireo's `vx` tools.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::sync::RwLock;
use std::path::{Path, PathBuf};

use super::{code_intel, script};

/// Sent in the MCP `initialize` reply and shown in every session, so it stays a short pointer;
/// argument shapes and edge cases live in each tool's schema, which hosts load only on use.
const MCP_INSTRUCTIONS: &str = "vx: repo map/search/view/xref/git/explore, anchored edits, undo, and build checks. Schemas may be deferred: load map, search, view, xref, git, explore, edit, apply, check together before first use. Lines `N|code` are implicitly hash-bound to `@rN` in the session journal, so plain line numbers auto-relocate across edits without re-reading; `N#hh` and `N@rV` also work. `search`/`view` accept `allow_outside: true` for read-only access to an absolute path outside the workspace (writes never do). `run` takes ONE JavaScript program that calls these ops as functions (`vx.search(...)`, `vx.json.xref(...)`, `vx.all([...])`) and returns only what it returns: use it to chain several steps without round-trips. Wrong or missing workspace (results from an IDE install folder, `path is outside the workspace`)? Pass `workspace: \"<absolute repo dir>\"` on any call (not allowed when the server is pinned), or run the `vx` CLI from a shell inside the repo; don't fall back to raw grep/cat.";

/// TypeScript view of the `vx` object a `run` script sees. Compact on purpose: this is the whole
/// per-session cost of code mode, and it is the only documentation the model gets.
const RUN_DECLS_COMMON: &str = "\
declare const vx: {
  /** Structured results (native objects, no text parsing). `rev` is the file revision `@rN`. */
  json: {
    search(a: {query: string, path?: string, glob?: string, literal?: boolean, ignore_case?: boolean, files_only?: boolean, limit?: number}): {hits: {file: string, rev: number, line: number, text: string}[], truncated: boolean} | {files: {file: string, count: number}[], truncated: boolean};
    xref(a: {symbol: string, mode?: 'def'|'refs'|'callers'|'callees'|'impact', path?: string, limit?: number}): {defs: {file: string, line: number, end: number, kind: string, name: string, sig: string}[]} | {hits: {file: string, rev: number, line: number, role: string, fn: string|null, text: string}[], truncated: boolean} | {calls: string[], types: string[], text: string} | {callers: {file: string, line: number, fn: string|null}[], tests: string[], suggested_cmd: string|null, text: string};
    outline(a: {path: string}): {path: string, rev: number, symbols: {name: string, qualified: string, kind: string, container: string|null, start: number, end: number, depth: number, sig: string}[]};
    view(a: {path: string, target?: string, offset?: number, limit?: number}): {path: string, rev: number, total_lines: number, start_line: number, end_line: number, truncated: boolean, lines: {line: number, text: string}[]};
    map(a?: {query?: string, dir?: string, limit?: number}): {files: {file: string, symbols: string[]}[], truncated: boolean};
    git(a?: {action?: 'status'|'log'|'diff'|'show'|'blame', path?: string, stat?: boolean, limit?: number}): {branch: string|null, entries: {status: string, path: string}[]} | {commits: {hash: string, subject: string}[]} | {files: {file: string, changes: string}[]} | {text: string};
  };
  /** Run calls concurrently when all are read-only (in order otherwise). `ops` are [name, args] or {op, ...args}; name may be 'json.search' etc. Max 32. */
  all(calls: ([string, object?] | {op: string})[]): any[];
  allSettled(calls: ([string, object?] | {op: string})[]): ({ok: true, value: any} | {ok: false, error: string})[];
  /** Parse text `# file @rN` + `N|code` output of search/xref/view into hits. */
  hits(text: string): {file: string, rev: number, line: number, text: string, role?: string, fn?: string|null}[];
";

const RUN_DECLS_RW: &str = "\
  /** Same args and exact text as the tool of that name; throws on error. A bare string is the main param: vx.search('foo'). */
  map(a?: object): string; outline(a: object): string; view(a: object): string; search(a: object): string; xref(a: object): string; git(a?: object): string; explore(a: object): string;
  edit(a: object): string; apply(a: object): string; replace(a: object): string; symbol(a: object): string; create(a: object): string; check(a?: object): string; ast(a: object): string; undo(a?: object): string;
};";

const RUN_DECLS_RO: &str = "\
  /** Same args and exact text as the tool of that name; throws on error. Read-only: edit/apply/replace/symbol/create/undo/check/ast rewrite/git stash push|pop|apply|drop are disabled. */
  map(a?: object): string; outline(a: object): string; view(a: object): string; search(a: object): string; xref(a: object): string; git(a?: object): string; explore(a: object): string; ast(a: object): string;
};";

const RUN_NOTES: &str = "\
Run ONE async JavaScript function body (`return` the result; `await` is optional) that chains vx ops locally; only what you return comes back, so filter and summarize in code. Each vx call may return up to 256 KB to your script; only the final output is capped (~9 KB over MCP). Plain line numbers from vx results are valid edit anchors. No fs/network/require. Max 200 vx calls; `timeout` (default 15, max 120) counts JavaScript time only.\nExample: const r = vx.json.search({query: 'TODO', files_only: true}); const v = vx.json.view({path: r.files[0].file, target: '1..40'}); return {files: r.files.length, first: v.lines[0].text};";

/// The single `run` tool (code mode). `read_only` servers get the read-only declarations.
fn run_tool(read_only: bool) -> Value {
    let decls = if read_only { RUN_DECLS_RO } else { RUN_DECLS_RW };
    let mut props = json!({
        "script": { "type": "string", "description": "JavaScript async function body; `return` the result" },
        "timeout": { "type": "number", "description": "Seconds of JavaScript execution allowed (default 15, max 120); time inside vx calls does not count" },
        "read_only": { "type": "boolean", "description": "Disable every vx op that writes (edit, apply, replace, symbol, create, undo, check, git stash push|pop|apply|drop, ast rewrite)" }
    });
    if !read_only {
        props["rollback_on_error"] = json!({ "type": "boolean", "description": "If the script throws after writing, undo those writes automatically" });
    }
    json!({
        "name": "run",
        "description": format!("{RUN_NOTES}\n```ts\n{RUN_DECLS_COMMON}{decls}\n```"),
        "inputSchema": { "type": "object", "properties": props, "required": ["script"] },
        "annotations": { "readOnlyHint": read_only }
    })
}

/// `code_mode`: expose only `run` (a single small tool definition; every other op is a `vx.*` call).
pub fn mcp_tools(read_only: bool, code_mode: bool) -> Value {
    if code_mode {
        return Value::Array(vec![run_tool(read_only)]);
    }
    let mut tools = vec![
        json!({
            "name": "map",
            "description": "Ranked repo file/symbol map (cached incremental index). Narrow by query or dir (auto-resolves unique subdir names).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional file or symbol filter" },
                    "dir": { "type": "string", "description": "Optional subdirectory" }
                }
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "view",
            "description": "Read files as N|code (with header `@rN` revision; plain line numbers auto-relocate across edits). Target may be range A..B, comma-separated ranges, Symbol, or `@line` (expands to enclosing symbol). `fold: true` collapses multi-line function bodies. Batch via `specs` (supports `a.ts:10..30`, `b.ts:foo`, `c.ts?outline`, `d.ts?fold`). `outline: true` lists symbols with ranges.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path (omit if using `specs`)" },
                    "target": { "type": "string", "description": "Optional line range (40..90), comma-separated ranges, symbol name, or `@line` (enclosing symbol)" },
                    "specs": { "type": "array", "items": { "type": "string" }, "description": "Optional batch list of `file[:range_or_symbol][?outline|?fold]` specs" },
                    "outline": { "type": "boolean", "description": "If true, return symbol/heading outline with line ranges" },
                    "fold": { "type": "boolean", "description": "If true, collapse multi-line function/method bodies to single signature lines" },
                    "hashes": { "type": "boolean", "description": "If true, print explicit N#hh| hashes on every line" },
                    "allow_outside": { "type": "boolean", "description": "Read-only: allow an absolute `path`/`specs` outside the workspace (env vars and ~ expand; also `VX_READ_DIRS`). Never enables writes. Alias `external`" }
                }
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "search",
            "description": "File-grouped regex/literal search across the workspace (`# file @rN` + `N|code`). Accepts `query` or parallel batch `queries: [...]`, path scope, globs (auto-recovers omitted monorepo prefixes like `src/**`), context lines, and files-only mode.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Regex (or literal if literal=true) pattern" },
                    "queries": { "type": "array", "description": "Run multiple queries in parallel under a shared output budget (strings or {query, path?, glob?, literal?, ...} objects)", "items": {} },
                    "path": { "type": "string", "description": "Optional directory or file path scope" },
                    "glob": { "type": "string", "description": "Optional file glob, e.g. *.tsx or frontend/src/**" },
                    "globs": { "type": "array", "items": { "type": "string" }, "description": "Optional list of file globs (supports !exclude)" },
                    "literal": { "type": "boolean", "description": "Treat query as a fixed literal string (no regex escaping)" },
                    "ignore_case": { "type": "boolean", "description": "Case-insensitive search" },
                    "context": { "type": "integer", "description": "Lines of context around each match (0..10)" },
                    "files_only": { "type": "boolean", "description": "List matching files with hit counts instead of lines" },
                    "limit": { "type": "integer", "description": "Max hits/files to return (default 80, max 500)" },
                    "hashes": { "type": "boolean", "description": "If true, print explicit N#hh| hashes on every line" },
                    "allow_outside": { "type": "boolean", "description": "Read-only: allow an absolute `path` outside the workspace (env vars and ~ expand; also `VX_READ_DIRS`). Hits are relative to that path. Alias `external`" }
                },
                "required": []
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "xref",
            "description": "Instant zero-LSP cross-reference, call graph, and test-impact engine powered by tree-sitter + rg. Comments/strings are filtered out and every hit shows its AST role ([CALL]/[TYPE]/[IMPORT]/[FIELD]/[TEST]) and enclosing function.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "Symbol name or Container::name" },
                    "mode": { "type": "string", "enum": ["def", "refs", "callers", "callees", "impact"], "description": "Default `refs`" },
                    "path": { "type": "string", "description": "Optional file or directory scope" },
                    "limit": { "type": "integer", "description": "Max hits to return (default 80)" }
                },
                "required": ["symbol"]
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "git",
            "description": "Anchored Git intelligence: `status`, `diff` (live line numbers, `@rN`, changed symbols; `stat: true` for --stat), `show` (commit header + stat/patch), coalesced `blame`, compact `log`, and `stash` (`subcommand` list|show are read-only; push|pop|apply|drop change the repo and are refused in read-only mode and in explore).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["status", "diff", "blame", "log", "show", "stash"], "description": "Default `status`" },
                    "path": { "type": "string", "description": "Optional file or directory path (may be a file deleted from disk for diff/log/show)" },
                    "target": { "type": "string", "description": "For `blame`: optional line range A..B, Symbol, or @line. For `show`: the commit; for `stash`: the ref (`stash@{0}` or `0`)" },
                    "base": { "type": "string", "description": "For `diff`/`log`/`show`: base ref, commit, range `a..b`, or `staged`" },
                    "staged": { "type": "boolean", "description": "For `diff`: show staged changes (--cached)" },
                    "stat": { "type": "boolean", "description": "For `diff`/`log`/`show`/`stash show`: diffstat only" },
                    "limit": { "type": "integer", "description": "For `log`/`stash list`: max entries (default 15)" },
                    "subcommand": { "type": "string", "enum": ["list", "show", "push", "pop", "apply", "drop"], "description": "For `stash` (default `list`)" },
                    "message": { "type": "string", "description": "For `stash push`: message (-m)" },
                    "include_untracked": { "type": "boolean", "description": "For `stash push`: include untracked files (-u)" }
                }
            },
            // Not read-only as a whole: `stash push|pop|apply|drop` mutate (gated in `handle_mcp_request`).
            "annotations": { "readOnlyHint": false }
        }),
        json!({
            "name": "explore",
            "description": "Run multiple read-only queries (`map`, `outline`, `view`, `search`, `xref`, `git`, read-only `ast`) concurrently in ONE tool call; the output budget is shared max-min fairly (small results keep everything, nothing is dropped) and cut steps are named in a trailing `⚠ explore budget cut` line. Mutating git (stash push/pop/apply/drop) is refused.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "description": "Up to 12 read-only step objects, each with `op` (map|outline|view|search|xref|git|ast) plus that op's parameters",
                        "items": { "type": "object" }
                    }
                },
                "required": ["steps"]
            },
            "annotations": { "readOnlyHint": true }
        }),
    ];
    if !read_only {
        tools.extend([
            json!({
                "name": "apply",
                "description": "Apply a multi-file V4A patch atomically (`*** Update File:` / `*** Add File:` / `*** Delete File:`). Hunks: anchored `@@ 12..15` / `@@ 12#ab..15#cd` / `@@ 12@r2..15@r2`, `@@ after 12`, `@@ before 12`, `@@ delete 12..15`; by symbol `@@ symbol Foo::bar`; anchor-free `@@ top`, `@@ bottom`, `@@ after imports`; or classic `@@` context hunks. On partial failure, valid hunks stage under `patch_id` — retry ONLY failed hunks via `{patch_id, fix: {\"7\": \"...\"}, drop: [9]}` instead of resending the whole patch. Set `partial: true` to apply valid hunks immediately and stage only failed ones.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "patch": { "type": "string", "description": "V4A patch text (omit when using `patch_id`)" },
                        "patch_id": { "type": "string", "description": "Staged patch id (e.g. `p1`) from an earlier failed apply or ast dry_run" },
                        "fix": { "type": "object", "description": "Map of 1-based failed hunk id string -> replacement hunk text (e.g. {\"7\": \"@@ 142..145\\n+new\"})" },
                        "drop": { "type": "array", "items": { "type": "integer" }, "description": "1-based hunk ids to drop from the staged patch" },
                        "dry_run": { "type": "boolean" },
                        "partial": { "type": "boolean", "description": "If true, apply valid hunks immediately and stage only failed hunks" }
                    },
                    "required": []
                },
                "annotations": { "readOnlyHint": false }
            }),
            json!({
                "name": "replace",
                "description": "Atomic find-and-replace across a file, directory or glob: literal by default, regex=true for patterns (replacement groups $1 / ${1}; \\1 also works; ^/$ match per line). `rules: [{old, new, regex?}]` batches several. Preserves CRLF, checks syntax, supports dry_run and expected count.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "rules": { "type": "array", "description": "Several replacements in ONE atomic pass (applied in order to each file): [{old, new, regex?}]. Use instead of `old`/`new`", "items": { "type": "object" } },
                        "old": { "type": "string", "description": "Exact text (or regex if regex=true) to replace" },
                        "new": { "type": "string", "description": "Replacement text" },
                        "path": { "type": "string", "description": "Target file or directory" },
                        "glob": { "type": "string", "description": "Optional file glob" },
                        "globs": { "type": "array", "items": { "type": "string" } },
                        "regex": { "type": "boolean", "description": "Interpret `old` as regex" },
                        "dry_run": { "type": "boolean", "description": "Preview matches without writing" },
                        "expected": { "type": "integer", "description": "Abort if total occurrences != expected" },
                        "all_files": { "type": "boolean", "description": "Allow replacing across entire workspace with no path/glob" }
                    },
                    "required": []
                },
                "annotations": { "readOnlyHint": false }
            }),
            json!({
                "name": "edit",
                "description": "Edit by anchor (`start`), exact text (`old_text`) or symbol name (`symbol`); batch many in `edits` (any mix, any files). `at: \"N#hh\"` REPLACES line N (insert with `after N` / `before N`); a plain line number works where an anchor does, and anchors elsewhere in the file auto-relocate after earlier edits shift lines. A symbol replace keeps the doc comment/attributes above it unless new_text starts with its own. Returns fresh anchors and any new syntax errors with the offending lines. Paths auto-resolve unique suffixes.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "at": { "type": "string", "description": "Where to edit (alias of `start`): anchor `12#ab`, range `12#ab..15#cd` or plain lines `12..15`, `12|text` (checks the line holds `text`), with an optional leading word: `delete 12`, `after 12#ab`, `before 12`; `symbol Foo::bar` / `after symbol Foo` / `delete symbol Foo`; or `top` / `bottom` / `imports`" },
                        "start": { "type": "string", "description": "Same as `at`: anchor `12#ab`, a whole range `12#ab..15#cd` (as printed by view/outline), or `top` / `bottom` / `imports` to insert new_text there without viewing first (`imports` skips lines already present)" },
                        "patch": { "type": "string", "description": "Hunks only (no `*** Update File:` needed): `@@ 12..15` / `@@ delete 12` / `@@ after 12#ab` / `@@ symbol Foo` followed by the new code; `+` prefixes are optional when no line has one" },
                        "end": { "type": "string", "description": "Optional end anchor when `start` is a single anchor" },
                        "op": { "type": "string", "enum": ["replace", "insert_after", "insert_before", "delete"], "description": "Default replace (needs new_text); use delete to remove lines" },
                        "new_text": { "type": "string", "description": "Replacement / inserted text" },
                        "old_text": { "type": "string", "description": "No anchors yet (e.g. you read the file another way)? Pass the exact text to replace instead of `at`; it must occur once (any part of a line is fine). With `at` (a range) or `symbol` it is searched only there. Returns fresh N#hash anchors for follow-up edits" },
                        "edits": { "type": "array", "description": "Several edits in ONE atomic call; every entry refers to the files as they are now. Each entry: {at | old_text | symbol, new_text?} (plus optional path, op, end); a per-edit `path` makes one call span files (the top-level `path` is the default)", "items": { "type": "object", "properties": {
                            "path": { "type": "string", "description": "File for this entry (default: the top-level path)" },
                            "at": { "type": "string", "description": "Anchor `12#ab`, range `12#ab..15#cd` or `12..15`, optionally with a leading `delete` / `after` / `before`; `symbol Foo`; or `top` / `bottom` / `imports`" },
                            "old_text": { "type": "string", "description": "Exact text to replace instead of `at` (may be part of a line; must occur once, or scope it with `at` / `symbol`)" },
                            "symbol": { "type": "string", "description": "Edit this whole symbol (or, with old_text, only search inside it)" },
                            "new_text": { "type": "string", "description": "Replacement / inserted text; omit with a delete" },
                            "op": { "type": "string", "enum": ["replace", "insert_after", "insert_before", "delete"] },
                            "end": { "type": "string" }
                        } } },
                        "symbol": { "type": "string", "description": "Instead of anchors: edit a whole symbol by name (op replace / insert_after / delete)" },
                        "partial": { "type": "boolean", "description": "For `edits` or `patch`: apply valid entries immediately and stage failed ones under a patch_id" }
                    },
                    "required": []
                },
                "annotations": { "readOnlyHint": false }
            }),
            json!({
                "name": "undo",
                "description": "Atomically roll back the last `vx` mutating operation(s) (edit/apply/replace/ast/create) without touching unrelated uncommitted user changes.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "steps": { "type": "integer", "description": "Number of recent operations to undo (default 1)" },
                        "path": { "type": "string", "description": "Optional file path to undo only that file's latest edit" },
                        "list": { "type": "boolean", "description": "If true, list available undo operations" },
                        "dry_run": { "type": "boolean", "description": "Preview what would be restored without writing" },
                        "force": { "type": "boolean", "description": "Undo even if a file was modified externally since the operation" }
                    }
                },
                "annotations": { "readOnlyHint": false }
            }),
            json!({
                "name": "symbol",
                "description": "Read, replace, insert_after, or delete a whole symbol (function, struct, class, method) by name.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "symbol": { "type": "string" },
                        "mode": { "type": "string", "enum": ["read", "replace", "insert_after", "delete"] },
                        "new_code": { "type": "string" }
                    },
                    "required": ["path", "symbol"]
                },
                "annotations": { "readOnlyHint": false }
            }),
            json!({
                "name": "check",
                "description": "Run build/typecheck/tests (auto-detected, custom `cmd`, or targeted `test_for`) and return deduplicated anchored errors with enclosing symbol context, rustc labels/notes, and failing test output. Supports `focus: \"changed\"` (dirty files first) and job control (`action: \"list\" | \"cancel\"`, `job`).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "cmd": { "type": "string", "description": "Optional command, e.g. `cargo test -p vireo`" },
                        "dir": { "type": "string", "description": "Folder to run in; unique names like `frontend` auto-resolve" },
                        "test_for": { "type": "string", "description": "File path or symbol name: auto-select and run only covering tests" },
                        "focus": { "type": "string", "enum": ["changed"], "description": "Prioritize diagnostics in files edited in this session or git-dirty" },
                        "action": { "type": "string", "enum": ["list", "cancel"], "description": "List or cancel background check jobs" },
                        "raw": { "type": "boolean" },
                        "warnings": { "type": "boolean" },
                        "timeout": { "type": "integer", "description": "Hard kill after this many seconds in total (default 900)" },
                        "wait": { "type": "integer", "description": "Seconds to wait before returning a background job id (default 60)" },
                        "job": { "type": "string", "description": "Job id from an earlier `⏳ still running` reply (or `all` with action=`cancel`)" }
                    }
                },
                "annotations": { "readOnlyHint": false }
            }),
            json!({
                "name": "release",
                "description": "Release engine (Rust/Node/Tauri/.NET/Python/Java/Go). `status` (default; pass `version` to preview a target) shows stacks, version drift, commits since the last tag, existing draft notes and the exact next command. Others: preflight, notes (write:true saves an editable draft), bump, draft (stage a private GitHub draft release from the notes; no tag or push), publish, verify (reports `pending` while CI/the release is unfinished), activity, body (`tag`: release notes). In CI mode a tag push publishes publicly, so run draft first. Always publish {dry_run:true} first and show the plan; every action shows live on the user's Releases page.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["status", "preflight", "notes", "bump", "draft", "publish", "verify", "activity", "body"] },
                        "tag": { "type": "string", "description": "body: the release tag whose notes to show" },
                        "version": { "type": "string", "description": "patch | minor | major | prerelease | X.Y.Z[-pre]. Omit to use the suggested version" },
                        "dry_run": { "type": "boolean", "description": "bump/publish: report what would happen, change nothing" },
                        "skip_tests": { "type": "boolean", "description": "preflight/publish: skip the build & test gate" },
                        "write": { "type": "boolean", "description": "notes: save the draft to .github/release-notes/<tag>.md (or .vireo/release-notes/) so it can be edited before publish" },
                        "changelog": { "type": "boolean", "description": "notes: also prepend the section to CHANGELOG.md" },
                        "notes_file": { "type": "string", "description": "notes/publish: notes markdown file to write / use as the release body" },
                        "publish": { "type": "boolean", "description": "publish (gh mode): promote the draft release to public" },
                        "no_push": { "type": "boolean", "description": "publish: commit and tag locally only" },
                        "assets": { "type": "array", "items": { "type": "string" }, "description": "publish (gh mode): globs of files to attach (a SHA256SUMS.txt is added)" },
                        "only": { "type": "array", "items": { "type": "string" }, "description": "bump/publish: limit to these version files (default all)" }
                    }
                },
                "annotations": { "readOnlyHint": false }
            }),
            json!({
                "name": "create",
                "description": "Create a new file (refuses to overwrite unless force=true). Parent folders are created.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" },
                        "force": { "type": "boolean", "description": "Overwrite if the file exists" }
                    },
                    "required": ["path", "content"]
                },
                "annotations": { "readOnlyHint": false }
            }),
            json!({
                "name": "ast",
                "description": "Structural (ast-grep) search & rewrite with optional `inside`, `has`, `not`, and `kind` constraints. Setting `dry_run: true` with `rewrite` stages matches under a `patch_id` so you can selectively apply or drop indices.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "ast-grep pattern, e.g. `$X.unwrap()` (optional if `kind` is set)" },
                        "rewrite": { "type": "string", "description": "Optional rewrite template" },
                        "inside": { "type": "string", "description": "Optional enclosing ancestor pattern constraint" },
                        "has": { "type": "string", "description": "Optional descendant pattern constraint" },
                        "not": { "type": "string", "description": "Optional negative pattern constraint" },
                        "kind": { "type": "string", "description": "Optional tree-sitter node kind filter (e.g. `call_expression`)" },
                        "lang": { "type": "string" },
                        "path": { "type": "string" },
                        "dry_run": { "type": "boolean" }
                    },
                    "required": []
                },
                "annotations": { "readOnlyHint": false }
            }),
        ]);
    } else {
        // Read-only servers still answer release questions; every state-changing action is refused.
        tools.push(json!({
            "name": "release",
            "description": "Read-only release inspection: `status` (default; pass `version` to preview a target), `verify` (reports `pending` while CI/the release is unfinished), `activity`, and `body` (`tag`: release notes). Publishing actions are disabled.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["status", "verify", "activity", "body"] },
                    "version": { "type": "string", "description": "patch | minor | major | prerelease | X.Y.Z[-pre]" },
                    "tag": { "type": "string", "description": "body: the release tag whose notes to show" }
                }
            },
            "annotations": { "readOnlyHint": true }
        }));
    }
    tools.push(run_tool(read_only));
    Value::Array(tools)
}

pub fn handle_mcp_request(ws: &Path, read_only: bool, code_mode: bool, req: &Value) -> Option<Value> {
    let method = req["method"].as_str().unwrap_or("");
    let id = req.get("id").cloned();
    // JSON-RPC notifications have no `id` and expect no reply.
    let id = id?;
    let ok = |result: Value| Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    let err = |code: i64, message: &str| {
        Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }))
    };

    match method {
        "initialize" => {
            let ver = req["params"]["protocolVersion"].as_str().unwrap_or("2025-03-26");
            ok(json!({
                "protocolVersion": ver,
                "capabilities": { "tools": { "listChanged": false } },
                "instructions": MCP_INSTRUCTIONS,
                "serverInfo": { "name": "vx", "version": env!("CARGO_PKG_VERSION") }
            }))
        }
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({ "tools": mcp_tools(read_only, code_mode) })),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("");
            let mut args = req["params"].get("arguments").cloned().unwrap_or_else(|| json!({}));
            if name == "check" {
                // Background long builds before the host's own tool timeout fires, and let the build
                // itself run far longer than one MCP call.
                if let Some(o) = args.as_object_mut() {
                    o.entry("wait").or_insert(json!(60));
                    if o.get("job").is_none() {
                        o.entry("timeout").or_insert(json!(900));
                    }
                }
            }
            if name == "release" {
                // Credited to the agent in the Releases page activity feed.
                if let Some(o) = args.as_object_mut() {
                    o.insert("source".into(), json!("agent"));
                }
            }
            if name == "run" && read_only {
                // A read-only server only ever runs read-only scripts.
                if let Some(o) = args.as_object_mut() {
                    o.insert("read_only".into(), json!(true));
                }
            }
            let is_ro_ast = name == "ast" && args.get("rewrite").and_then(|v| v.as_str()).is_none_or(|r| r.is_empty());
            let allowed_ro = matches!(name, "map" | "view" | "search" | "xref" | "explore" | "run")
                || is_ro_ast
                || (name == "git" && is_ro_git(&args))
                || (name == "release" && matches!(release_action(&args), "status" | "verify" | "activity" | "body"));
            if read_only && !allowed_ro {
                let what = match name {
                    "git" => format!("git {} {}", str_arg(&args, &["action", "command"]).unwrap_or("stash"), str_arg(&args, &["subcommand", "op"]).unwrap_or("")).trim().to_string(),
                    "release" => format!("release {}", release_action(&args)),
                    other => other.to_string(),
                };
                return ok(json!({
                    "content": [{ "type": "text", "text": format!("Error: `{what}` is disabled in read-only mode") }],
                    "isError": true
                }));
            }
            let (op, payload) = match name {
                "view" if args["outline"].as_bool() == Some(true) => ("outline", args),
                "map" | "view" | "search" | "xref" | "git" | "explore" | "run" | "undo" | "apply" | "replace" | "edit" | "symbol" | "check" | "create" | "ast" | "release" => (name, args),
                other => {
                    return ok(json!({
                        "content": [{ "type": "text", "text": format!("Error: unknown tool `{other}`") }],
                        "isError": true
                    }));
                }
            };
            let res = if op == "run" { script::run(ws, &payload) } else { code_intel::run_op(ws, op, &payload) };
            match res {
                Ok(text) => {
                    // Only runs whose verdict is a pass/fail report: `notes`/`body`/`status` echo commit text.
                    let verdict = op == "check"
                        || (op == "release" && matches!(release_action(&payload), "preflight" | "publish" | "bump" | "draft" | "verify"));
                    let is_err = verdict && code_intel::check_failed(&text);
                    ok(json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": is_err
                    }))
                }
                Err(e) => ok(json!({
                    "content": [{ "type": "text", "text": format!("Error: {e}") }],
                    "isError": true
                })),
            }
        }
        other => err(-32601, &format!("method not found: {other}")),
    }
}

fn str_arg<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| args.get(*k).and_then(Value::as_str)).map(str::trim).filter(|s| !s.is_empty())
}

/// The `release` action, resolving the `command` / `subcommand` aliases; `status` by default.
fn release_action(args: &Value) -> &str {
    str_arg(args, &["action", "command", "subcommand"]).unwrap_or("status")
}

/// True for `git` calls that cannot change the repo: everything except `stash push|pop|apply|drop`.
fn is_ro_git(args: &Value) -> bool {
    code_intel::is_read_only_git(
        str_arg(args, &["action", "command"]).unwrap_or("status"),
        str_arg(args, &["subcommand", "op"]),
    )
}

/// Tools that never write source files. They run on worker threads so a slow `check` (or a big
/// `search`) can't block the requests queued behind it on the single stdio pipe. A mutating
/// `git stash` stays on the serialized main loop.
fn runs_concurrently(req: &Value, read_only: bool) -> bool {
    let p = &req["params"];
    let name = p["name"].as_str();
    let args = &p["arguments"];
    let ro_ast = name == Some("ast")
        && (args.get("rewrite").and_then(|v| v.as_str()).is_none_or(|r| r.is_empty())
            || args["dry_run"].as_bool() == Some(true));
    req["method"] == "tools/call"
        && (matches!(name, Some("map" | "view" | "search" | "check" | "xref" | "explore"))
            // A read-only script cannot write, so it may overlap other calls; a read-write one stays serialized.
            || (name == Some("run") && (read_only || args["read_only"].as_bool() == Some(true)))
            || (name == Some("git") && is_ro_git(args))
            || ro_ast
            // Read-only release stages (preflight can run a long build) must not block the pipe.
            || (name == Some("release") && matches!(release_action(args), "status" | "preflight" | "verify" | "activity" | "body")))
}

fn send(line: &Value) -> bool {
    let Ok(mut s) = serde_json::to_string(line) else { return true };
    s.push('\n');
    let stdout = std::io::stdout();
    let mut out = stdout.lock(); // one lock per message: replies from worker threads never interleave
    out.write_all(s.as_bytes()).is_ok() && out.flush().is_ok()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `file:///c%3A/Users/me/repo` -> `c:/Users/me/repo`; `file:///home/me/repo` -> `/home/me/repo`.
fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let dec = percent_decode(rest);
    let b = dec.as_bytes();
    // `/c:/x` (Windows drive) -> `c:/x`.
    let p = if b.len() >= 3 && b[0] == b'/' && b[2] == b':' && b[1].is_ascii_alphabetic() { &dec[1..] } else { &dec[..] };
    (!p.is_empty()).then(|| PathBuf::from(p))
}

/// The folder a client says it is working in: `workspaceFolders[0]`, `rootUri`, or `rootPath`.
fn init_workspace(params: &Value) -> Option<PathBuf> {
    let from_uri = params["workspaceFolders"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|f| f["uri"].as_str())
        .or_else(|| params["rootUri"].as_str())
        .and_then(uri_to_path);
    from_uri
        .or_else(|| params["rootPath"].as_str().map(PathBuf::from))
        .filter(|p| p.is_absolute() && p.is_dir())
}

/// Nearest enclosing git root of `p` (a file or folder), else the folder itself.
fn repo_root_of(p: &Path) -> Option<PathBuf> {
    let dir = if p.is_dir() { p } else { p.parent()? };
    if !dir.is_dir() {
        return None;
    }
    Some(dir.ancestors().find(|d| d.join(".git").exists()).unwrap_or(dir).to_path_buf())
}

/// Markers that make a folder look like a project root rather than an IDE install folder.
fn looks_like_project(dir: &Path) -> bool {
    [
        ".git", ".hg", "Cargo.toml", "package.json", "pyproject.toml", "setup.py", "requirements.txt", "go.mod", "pom.xml",
        "build.gradle", "build.gradle.kts", "CMakeLists.txt", "Makefile", "deno.json", "composer.json", "Gemfile", "tsconfig.json",
    ]
    .iter()
    .any(|m| dir.join(m).exists())
}

fn clean_path(s: &str) -> PathBuf {
    PathBuf::from(s.trim().trim_matches('"'))
}

/// The first absolute `path`/`dir`/`cwd`/`specs[0]` of a tool call, looking inside batched
/// `steps` (explore), `queries` (search) and `edits` too.
fn absolute_target(args: &Value) -> Option<PathBuf> {
    // A read-only `allow_outside` call names a path on purpose: it must never rebind the workspace.
    if args["allow_outside"].as_bool() == Some(true) || args["external"].as_bool() == Some(true) {
        return None;
    }
    let spec0 = args["specs"].as_array().and_then(|a| a.first()).and_then(|s| s.as_str()).map(|s| code_intel::split_view_spec(s).0.to_string());
    ["path", "dir", "cwd"]
        .iter()
        .filter_map(|k| args[*k].as_str().map(str::to_string))
        .chain(spec0)
        .map(|s| clean_path(&s))
        .find(|p| p.is_absolute())
        .or_else(|| ["steps", "queries", "edits"].iter().filter_map(|k| args[*k].as_array()).flatten().find_map(absolute_target))
}

/// Where the server believes the project is. `confirmed`: the folder came from somewhere
/// trustworthy (`--workspace`/`VIREO_WORKSPACE`, the client's root, an explicit `workspace`
/// argument, a path the agent named, or a launch folder that looks like a project). `locked`:
/// pinned by `--workspace`/`VIREO_WORKSPACE`; nothing moves it.
struct Root {
    path: PathBuf,
    confirmed: bool,
    locked: bool,
}

/// Follow the client's root on `initialize`, an explicit `workspace` argument, and, while the
/// launch folder is unconfirmed (an IDE's install folder), the repo of the first absolute path a
/// tool call names. An unconfirmed folder with no path to go on is an error, never a silent
/// search of the wrong tree.
fn adopt_workspace(root: &RwLock<Root>, req: &Value) -> Result<(), String> {
    let Ok(mut r) = root.write() else { return Ok(()) };
    match req["method"].as_str() {
        Some("initialize") => {
            if !r.locked {
                if let Some(t) = init_workspace(&req["params"]) {
                    r.path = t;
                    r.confirmed = true;
                }
            }
        }
        Some("tools/call") => {
            let args = &req["params"]["arguments"];
            if let Some(w) = args["workspace"].as_str().map(clean_path).filter(|p| p.is_absolute() && p.is_dir()) {
                if !r.locked {
                    r.path = w;
                    r.confirmed = true;
                    return Ok(());
                }
                if code_intel::resolve(&r.path, &w.to_string_lossy()).is_err() {
                    return Err(format!("this vx server is pinned to `{}` and cannot switch to `{}`", r.path.display(), w.display()));
                }
            }
            if r.locked {
                return Ok(());
            }
            match absolute_target(args) {
                Some(p) => {
                    if !r.confirmed && code_intel::resolve(&r.path, &p.to_string_lossy()).is_err() {
                        if let Some(t) = repo_root_of(&p) {
                            r.path = t;
                            r.confirmed = true;
                        }
                    }
                }
                None if !r.confirmed => {
                    return Err(format!(
                        "no workspace: this vx server started in `{}`, which is not a project folder, and the client sent no root. \
                         Retry with `workspace: \"<absolute repo dir>\"` (or any absolute `path`/`dir` inside the repo), \
                         or run the `vx` CLI from a shell inside the repo.",
                        r.path.display()
                    ));
                }
                None => {}
            }
        }
        _ => {}
    }
    Ok(())
}

const ROOTS_REQ_ID: &str = "vx-roots-1";

/// Adopt the first root of a client's `roots/list` reply.
fn adopt_roots(root: &RwLock<Root>, result: &Value) {
    let t = result["roots"]
        .as_array()
        .and_then(|a| a.iter().find_map(|r| r["uri"].as_str().and_then(uri_to_path)))
        .filter(|p| p.is_absolute() && p.is_dir());
    if let (Some(t), Ok(mut r)) = (t, root.write()) {
        if !r.locked {
            r.path = t;
            r.confirmed = true;
        }
    }
}

fn tool_error(id: &Value, text: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": format!("Error: {text}") }], "isError": true } })
}

/// `locked`: the workspace came from `--workspace`/`VIREO_WORKSPACE`, so the client's roots and
/// absolute paths never move it. Otherwise it follows the client's root (`initialize` params, or
/// `roots/list` when the client offers it), an explicit `workspace` argument, and, for a launch
/// folder that isn't a project (an IDE's install folder), the repo of the first absolute path in a
/// tool call.
pub fn run_mcp(ws: &Path, read_only: bool, code_mode: bool, locked: bool) {
    code_intel::set_mcp_mode(true);
    let stdin = std::io::stdin();
    let root = RwLock::new(Root { path: ws.to_path_buf(), confirmed: locked || looks_like_project(ws), locked });
    let mut wants_roots = false;
    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    for line in BufReader::new(stdin.lock()).lines() {
        let Ok(line) = line else { break };
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let parsed = serde_json::from_str::<Value>(t);
        if let Ok(req) = &parsed {
            if req.get("method").is_none() {
                // A response (to our `roots/list`, or stray): never answer a response.
                if req["id"] == ROOTS_REQ_ID {
                    adopt_roots(&root, &req["result"]);
                }
                continue;
            }
            match req["method"].as_str() {
                Some("initialize") => wants_roots = !locked && req["params"]["capabilities"]["roots"].is_object(),
                Some("notifications/initialized" | "notifications/roots/list_changed") if wants_roots => {
                    if !send(&json!({ "jsonrpc": "2.0", "id": ROOTS_REQ_ID, "method": "roots/list" })) {
                        break;
                    }
                }
                _ => {}
            }
            if let Err(msg) = adopt_workspace(&root, req) {
                if let Some(id) = req.get("id") {
                    if !send(&tool_error(id, &msg)) {
                        break;
                    }
                }
                continue;
            }
        }
        let cur: PathBuf = root.read().map(|r| r.path.clone()).unwrap_or_default();
        match parsed {
            Ok(req) if runs_concurrently(&req, read_only) => {
                workers.retain(|h| !h.is_finished());
                workers.push(std::thread::spawn(move || {
                    if let Some(r) = handle_mcp_request(&cur, read_only, code_mode, &req) {
                        send(&r);
                    }
                }));
            }
            Ok(req) => {
                if let Some(r) = handle_mcp_request(&cur, read_only, code_mode, &req) {
                    if !send(&r) {
                        break;
                    }
                }
            }
            Err(e) => {
                let r = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                if !send(&r) {
                    break;
                }
            }
        }
    }
    // stdin closed: let in-flight replies finish (piped/scripted use) before the process exits.
    for w in workers {
        let _ = w.join();
    }
}

#[cfg(test)]
mod root_tests {
    use super::*;

    fn norm(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/").to_lowercase()
    }

    fn root(p: &Path, confirmed: bool, locked: bool) -> RwLock<Root> {
        RwLock::new(Root { path: p.to_path_buf(), confirmed, locked })
    }

    fn call(args: Value) -> Value {
        json!({"method": "tools/call", "params": {"name": "view", "arguments": args}})
    }

    /// (base, repo with .git, launch folder like an IDE install dir)
    fn fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("vx-mcp-root-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let launch = base.join("ide-install");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::create_dir_all(&launch).unwrap();
        (base, repo, launch)
    }

    fn uri_of(p: &Path) -> String {
        format!("file:///{}", p.to_string_lossy().replace('\\', "/").trim_start_matches('/'))
    }

    #[test]
    fn allow_outside_calls_never_rebind_the_workspace() {
        let (base, repo, launch) = fixture("ext");
        let file = repo.join("src/a.rs").to_string_lossy().to_string();
        for key in ["allow_outside", "external"] {
            // Unconfirmed launch folder: a plain absolute path adopts its repo ...
            let r = root(&launch, false, false);
            adopt_workspace(&r, &call(json!({"path": file}))).unwrap();
            assert_eq!(norm(&r.read().unwrap().path), norm(&repo));
            // ... but a read-only external path never does (and the missing workspace is reported).
            let r = root(&launch, false, false);
            let e = adopt_workspace(&r, &call(json!({"path": file, key: true}))).unwrap_err();
            assert!(e.contains("no workspace"), "{e}");
            assert_eq!(r.read().unwrap().path, launch);
            // Batched steps carry the flag too.
            let r = root(&launch, false, false);
            assert!(adopt_workspace(&r, &call(json!({"steps": [{"op": "view", "path": file, key: true}]}))).is_err());
            assert_eq!(r.read().unwrap().path, launch);
            // A confirmed workspace stays put either way.
            let r = root(&launch, true, false);
            adopt_workspace(&r, &call(json!({"path": file, key: true}))).unwrap();
            assert_eq!(r.read().unwrap().path, launch);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn only_non_mutating_calls_run_concurrently_and_aliases_are_resolved() {
        let req = |name: &str, args: Value| json!({"method": "tools/call", "params": {"name": name, "arguments": args}});
        for (name, args, expect) in [
            ("git", json!({"action": "status"}), true),
            ("git", json!({"action": "show"}), true),
            ("git", json!({"action": "stash"}), true),
            ("git", json!({"action": "stash", "subcommand": "list"}), true),
            ("git", json!({"action": "stash", "subcommand": "push"}), false),
            ("git", json!({"command": "stash", "op": "pop"}), false),
            ("git", json!({"action": "stash", "subcommand": "drop"}), false),
            ("release", json!({"action": "verify"}), true),
            ("release", json!({"action": "body"}), true),
            ("release", json!({"command": "verify"}), true),
            ("release", json!({"subcommand": "activity"}), true),
            ("release", json!({"command": "publish"}), false),
            ("release", json!({"subcommand": "draft"}), false),
            ("release", json!({}), true),
            ("edit", json!({}), false),
            ("search", json!({"query": "x"}), true),
        ] {
            assert_eq!(runs_concurrently(&req(name, args.clone()), false), expect, "{name} {args}");
        }
        assert_eq!(release_action(&json!({"subcommand": "verify"})), "verify");
        assert_eq!(release_action(&json!({"action": "notes", "command": "x"})), "notes");
    }

    #[test]
    fn run_overlaps_other_calls_only_when_it_cannot_write() {
        let req = |args: Value| json!({"method": "tools/call", "params": {"name": "run", "arguments": args}});
        assert!(!runs_concurrently(&req(json!({"script": "1"})), false));
        assert!(!runs_concurrently(&req(json!({"script": "1", "read_only": false})), false));
        assert!(runs_concurrently(&req(json!({"script": "1", "read_only": true})), false));
        assert!(runs_concurrently(&req(json!({"script": "1"})), true));
    }

    #[test]
    fn code_mode_lists_only_run_and_read_only_run_declares_only_reads() {
        let names = |v: &Value| -> Vec<String> { v.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect() };
        let list = |ro: bool, cm: bool| {
            let r = handle_mcp_request(Path::new("."), ro, cm, &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).unwrap();
            r["result"]["tools"].clone()
        };
        // Code mode: one tool, small enough to be the whole per-session schema cost.
        for ro in [false, true] {
            let tools = list(ro, true);
            assert_eq!(names(&tools), ["run"]);
            let d = tools[0]["description"].as_str().unwrap();
            assert!(d.len() < 4_800, "run description is {} bytes", d.len());
            assert!(d.contains("declare const vx") && d.contains("json: {") && d.contains("allSettled") && d.contains("hits(text"), "{d}");
            assert_eq!(tools[0]["annotations"]["readOnlyHint"], ro);
        }
        // Normal and read-only servers both carry `run`; the read-only one is marked and declares no writes.
        let rw = list(false, false);
        assert!(names(&rw).contains(&"run".to_string()) && names(&rw).contains(&"edit".to_string()));
        let rw_desc = rw.as_array().unwrap().iter().find(|t| t["name"] == "run").unwrap()["description"].as_str().unwrap().to_string();
        assert!(rw_desc.contains("edit(a: object)") && rw_desc.contains("undo(a?: object)"));
        let ro = list(true, false);
        let ro_run = ro.as_array().unwrap().iter().find(|t| t["name"] == "run").unwrap();
        assert_eq!(ro_run["annotations"]["readOnlyHint"], true);
        let ro_desc = ro_run["description"].as_str().unwrap();
        assert!(!ro_desc.contains("edit(a: object)") && !ro_desc.contains("apply(a: object)") && ro_desc.contains("search(a: object)"));
        assert!(ro_run["inputSchema"]["properties"].get("rollback_on_error").is_none());
        assert!(!names(&ro).contains(&"edit".to_string()));
    }

    #[test]
    fn notes_and_status_text_never_set_is_error_even_when_a_commit_starts_with_a_cross() {
        let ws = std::env::temp_dir().join(format!("vx-mcp-iserr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let sh = |args: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(&ws).args(args).output().unwrap();
            assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        sh(&["init", "-q", "-b", "main"]);
        sh(&["config", "user.email", "t@example.com"]);
        sh(&["config", "user.name", "T"]);
        sh(&["config", "commit.gpgsign", "false"]);
        std::fs::write(ws.join("a.txt"), "1").unwrap();
        sh(&["add", "."]);
        sh(&["commit", "-qm", "chore: init"]);
        sh(&["tag", "-a", "v0.1.0", "-m", "v0.1.0"]);
        std::fs::write(ws.join("a.txt"), "2").unwrap();
        sh(&["commit", "-qam", "✖ fix: a subject that starts with a cross"]);
        let call = |action: &str| {
            let r = handle_mcp_request(&ws, false, false, &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"release","arguments":{"action": action, "version": "0.1.1"}}})).unwrap();
            (r["result"]["isError"].as_bool().unwrap(), r["result"]["content"][0]["text"].as_str().unwrap().to_string())
        };
        let (err, t) = call("notes");
        assert!(t.contains("✖ fix: a subject") || t.contains("a subject that starts with a cross"), "{t}");
        assert!(!err, "notes output is not a verdict: {t}");
        let (err, _) = call("status");
        assert!(!err);
        // A genuine verdict still sets it (the tag for 0.1.1 does not exist).
        let (err, t) = call("verify");
        assert!(err && t.contains("✖"), "{t}");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn file_uris_decode_to_paths() {
        assert_eq!(uri_to_path("file:///c%3A/Users/me/my%20repo"), Some(PathBuf::from("c:/Users/me/my repo")));
        assert_eq!(uri_to_path("file:///C:/x"), Some(PathBuf::from("C:/x")));
        assert_eq!(uri_to_path("file:///home/me/repo"), Some(PathBuf::from("/home/me/repo")));
        assert_eq!(uri_to_path("https://example.com"), None);
    }

    #[test]
    fn client_root_and_roots_list_move_an_unlocked_server_only() {
        let (base, repo, launch) = fixture("roots");
        let r = root(&launch, false, false);
        adopt_workspace(&r, &json!({"method": "initialize", "params": {"rootUri": uri_of(&repo)}})).unwrap();
        assert_eq!(norm(&r.read().unwrap().path), norm(&repo));
        assert!(r.read().unwrap().confirmed);

        let r = root(&launch, false, false);
        adopt_roots(&r, &json!({"roots": [{"uri": uri_of(&repo), "name": "repo"}]}));
        assert_eq!(norm(&r.read().unwrap().path), norm(&repo));

        let r = root(&launch, true, true);
        adopt_workspace(&r, &json!({"method": "initialize", "params": {"rootUri": uri_of(&repo)}})).unwrap();
        adopt_roots(&r, &json!({"roots": [{"uri": uri_of(&repo)}]}));
        assert_eq!(r.read().unwrap().path, launch);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn first_absolute_path_binds_an_unconfirmed_launch_folder() {
        let (base, repo, launch) = fixture("abs");
        let file = repo.join("src/a.rs").to_string_lossy().to_string();
        let repo_s = repo.to_string_lossy().to_string();
        for args in [
            json!({"path": file}),
            json!({"dir": repo_s}),
            json!({"specs": [format!("{file}:1..2")]}),
            // Batched tools: the path lives inside `steps` / `queries`.
            json!({"steps": [{"op": "search", "query": "a"}, {"op": "map", "dir": repo_s}]}),
            json!({"queries": [{"query": "a", "path": repo_s}]}),
        ] {
            let r = root(&launch, false, false);
            adopt_workspace(&r, &call(args.clone())).unwrap_or_else(|e| panic!("{args}: {e}"));
            assert_eq!(norm(&r.read().unwrap().path), norm(&repo), "{args}");
            assert!(r.read().unwrap().confirmed);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn confirmed_and_locked_workspaces_never_move_on_a_path() {
        let (base, repo, launch) = fixture("stay");
        for (confirmed, locked) in [(true, false), (true, true)] {
            let r = root(&repo, confirmed, locked);
            adopt_workspace(&r, &call(json!({"dir": launch.to_string_lossy()}))).unwrap();
            assert_eq!(r.read().unwrap().path, repo);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unconfirmed_folder_without_a_path_is_an_error_not_a_silent_search() {
        let (base, repo, launch) = fixture("guard");
        let r = root(&launch, false, false);
        let e = adopt_workspace(&r, &call(json!({"query": "x"}))).unwrap_err();
        assert!(e.contains("no workspace") && e.contains("workspace:"), "{e}");
        // A launch folder that is a project is trusted.
        assert!(looks_like_project(&repo));
        let r = root(&repo, looks_like_project(&repo), false);
        adopt_workspace(&r, &call(json!({"query": "x"}))).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn explicit_workspace_argument_switches_unless_pinned() {
        let (base, repo, launch) = fixture("explicit");
        let r = root(&launch, true, false);
        adopt_workspace(&r, &call(json!({"workspace": repo.to_string_lossy(), "query": "a"}))).unwrap();
        assert_eq!(r.read().unwrap().path, repo);

        let r = root(&launch, true, true);
        let e = adopt_workspace(&r, &call(json!({"workspace": repo.to_string_lossy()}))).unwrap_err();
        assert!(e.contains("pinned"), "{e}");
        assert_eq!(r.read().unwrap().path, launch);
        let _ = std::fs::remove_dir_all(&base);
    }
}
