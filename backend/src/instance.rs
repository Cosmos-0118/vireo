//! Multiple windows: every Vireo window is its own process, and closing one must never affect
//! another.
//!
//! Each process sits in its own kill-on-close job ([`crate::jobobject`]). WebView2 gives all
//! processes that use the same user-data folder one shared browser process, started by whichever
//! window opened first and therefore living in *that* window's job. Closing the first window
//! killed the browser process every other window was drawing with, and they all went blank.
//! [`claim_webview_data_dir`] gives each running process a user-data folder of its own, so its
//! browser process belongs to it alone.
//!
//! [`spawn_window`] starts another window ("New Window"): a separate process that leaves this
//! one's job, so it outlives this window.

use std::path::{Path, PathBuf};

/// Profile slots tried before falling back to a one-off folder; far more than anyone opens.
#[cfg(windows)]
const MAX_SLOTS: u32 = 64;

/// The WebView2 user-data folder for this process, or `None` for Tauri's default
/// (`app_local_data`). The first running window takes slot 0, the default folder, so a single
/// window keeps the storage and cache it always had; concurrent windows take `instances/<n>`,
/// reused by later launches so the folders do not pile up. A slot is held by an exclusive lock
/// on `instances/<n>.lock`, kept open for the life of the process, so the OS releases it
/// however the process ends (close, crash or "End task").
#[cfg(windows)]
pub fn claim_webview_data_dir(app_local_data: &Path) -> Option<PathBuf> {
    use std::sync::OnceLock;
    static LOCK: OnceLock<std::fs::File> = OnceLock::new();

    let root = app_local_data.join("instances");
    if std::fs::create_dir_all(&root).is_ok() {
        for n in 0..MAX_SLOTS {
            let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(root.join(format!("{n}.lock")))
            else {
                continue;
            };
            if file.try_lock().is_ok() {
                let _ = LOCK.set(file);
                return (n > 0).then(|| root.join(n.to_string()));
            }
        }
    }
    // No slot could be claimed: a folder of our own still beats sharing one.
    Some(root.join(format!("pid-{}", std::process::id())))
}

/// WebKit (macOS / Linux) gives each process its own web processes; nothing is shared.
#[cfg(not(windows))]
pub fn claim_webview_data_dir(_app_local_data: &Path) -> Option<PathBuf> {
    None
}

/// Starts another Vireo window: a new process that opens `folder`, or no folder at all.
pub fn spawn_window(folder: Option<&Path>) -> std::io::Result<()> {
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(&exe);
    match folder {
        Some(dir) => cmd.arg("--dir").arg(dir),
        None => cmd.arg("--new-window"),
    };
    // A fixed port would collide with this process's server; the new one picks its own.
    cmd.env_remove("VIREO_PORT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Not the workspace: a process whose cwd is a folder keeps Windows from deleting it.
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // The new window must leave this window's kill-on-close job, or closing this window
        // would end it too. An outer job that forbids breakaway refuses the flag; the window
        // then still opens, only tied to this one.
        cmd.creation_flags(crate::jobobject::CREATE_BREAKAWAY_FROM_JOB);
        if cmd.spawn().is_ok() {
            return Ok(());
        }
        cmd.creation_flags(0);
    }
    let mut child = cmd.spawn()?;
    // Reap it when it exits (Unix would otherwise keep a zombie until this process ends).
    std::thread::spawn(move || child.wait());
    Ok(())
}
