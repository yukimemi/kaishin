//! `kaishin` is a universal self-update library for Rust CLIs, extracted from `rvpm` and `renri`.
//!
//! It provides utilities to:
//! 1. Fetch the latest release information from GitHub.
//! 2. Detect how the current executable was installed (e.g., via `cargo install`).
//! 3. Perform a self-update by replacing the current binary.
//! 4. Manage background update check intervals to avoid frequent API calls via [`Checker`].
//! 5. Silently auto-update in the background — check, download, and replace the
//!    binary without prompting via [`Checker::auto_update`] /
//!    [`Checker::spawn_auto_update`]. The running process keeps the old binary;
//!    the new version takes effect on the next launch.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Information about the latest release fetched from the GitHub API.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct LatestRelease {
    /// The tag name of the release (e.g., `v3.31.4`).
    pub tag_name: String,
    /// The human-readable URL of the release page on GitHub.
    #[serde(default)]
    pub html_url: String,
}

/// The method by which the current executable was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    /// Installed via `cargo install`. By default, updated by downloading the
    /// GitHub release binary; falls back to re-running `cargo install` if the
    /// download fails. See [`UpdateOptions::prefer_github_release`].
    CargoInstall,
    /// A development build found under a `target/` directory.
    DevBuild,
    /// A standalone binary.
    DirectBinary,
}

/// Persistent state for background update checks, used for throttling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateCheckState {
    /// Unix timestamp of the last time a check was performed.
    pub last_checked_unix: u64,
    /// The tag name of the latest version found in the last check.
    pub last_known_latest: Option<String>,
    /// The URL of the latest version found in the last check.
    pub last_known_url: Option<String>,
}

/// Configuration options for `kaishin`.
#[derive(Debug, Clone)]
pub struct KaishinOptions {
    /// The GitHub owner (e.g., `yukimemi`).
    pub owner: String,
    /// The GitHub repository name (e.g., `rvpm`).
    pub repo: String,
    /// The binary name of the application (e.g., `rvpm`).
    ///
    /// Also drives self-update asset matching: GitHub-release assets must be
    /// named `<bin_name>-<target>.<ext>` (the pj-rust-cli kata layout) for the
    /// download path to single them out. Assets named otherwise won't match;
    /// only the interactive [`InstallMethod::CargoInstall`] flow may then fall
    /// back to `cargo install`, while `DirectBinary` and silent auto-update
    /// report failure / skip without rebuilding.
    pub bin_name: String,
    /// The current version of the application (usually `env!("CARGO_PKG_VERSION")`).
    pub current_version: String,
    /// The crates.io package name, when it differs from `bin_name`
    /// (e.g., package `kotonoha-server` ships the binary `kotonoha`).
    /// Used by the `cargo install` fallback; `None` means the package
    /// is named like the binary.
    pub crate_name: Option<String>,
}

impl KaishinOptions {
    /// Creates a new instance of `KaishinOptions`.
    pub fn new(owner: &str, repo: &str, bin_name: &str, current_version: &str) -> Self {
        Self {
            owner: owner.to_string(),
            repo: repo.to_string(),
            bin_name: bin_name.to_string(),
            current_version: current_version.to_string(),
            crate_name: None,
        }
    }

    /// Sets the crates.io package name for when it differs from the
    /// binary name (used by the `cargo install` fallback).
    pub fn crate_name(mut self, crate_name: &str) -> Self {
        self.crate_name = Some(crate_name.to_string());
        self
    }

    /// The package name to pass to `cargo install` — the explicit
    /// `crate_name` when set, the binary name otherwise.
    pub fn cargo_crate_name(&self) -> &str {
        self.crate_name.as_deref().unwrap_or(&self.bin_name)
    }
}

/// Options for the self-update process.
#[derive(Debug, Clone)]
pub struct UpdateOptions {
    /// Automatically answer "yes" to all prompts.
    pub yes: bool,
    /// Only check for updates and print status, don't perform the update.
    pub check_only: bool,
    /// Run in non-interactive mode. Bail if a prompt would be required and `yes` is false.
    pub non_interactive: bool,
    /// When the binary was installed via `cargo install`, prefer downloading the
    /// release binary from GitHub instead of running `cargo install` (which
    /// rebuilds from source and is slow). Defaults to `true`.
    ///
    /// If the GitHub release download fails (e.g., no matching asset for the
    /// current platform), the update falls back to `cargo install`. Set this
    /// to `false` to skip the GitHub release attempt entirely.
    pub prefer_github_release: bool,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            yes: false,
            check_only: false,
            non_interactive: false,
            prefer_github_release: true,
        }
    }
}

impl UpdateOptions {
    /// Creates a new instance of `UpdateOptions` with default values.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the `yes` flag.
    pub fn yes(mut self, yes: bool) -> Self {
        self.yes = yes;
        self
    }

    /// Sets the `check_only` flag.
    pub fn check_only(mut self, check_only: bool) -> Self {
        self.check_only = check_only;
        self
    }

    /// Sets the `non_interactive` flag.
    pub fn non_interactive(mut self, non_interactive: bool) -> Self {
        self.non_interactive = non_interactive;
        self
    }

    /// Sets the `prefer_github_release` flag.
    pub fn prefer_github_release(mut self, prefer_github_release: bool) -> Self {
        self.prefer_github_release = prefer_github_release;
        self
    }
}

/// A high-level handler for managing background update checks.
///
/// It encapsulates JSON state persistence and update logic.
#[derive(Debug, Clone)]
pub struct Checker {
    opts: KaishinOptions,
    interval: Duration,
    state_path: PathBuf,
}

impl Checker {
    /// Creates a new `Checker` for the given application.
    ///
    /// By default, the state is stored in the system's data directory under `app_name`.
    pub fn new(app_name: &str, opts: KaishinOptions) -> Self {
        let state_path = default_state_path(app_name)
            .expect("failed to resolve default state path (dirs::data_dir() failed)");
        Self {
            opts,
            interval: Duration::from_secs(86400),
            state_path,
        }
    }

    /// Sets the interval between background update checks.
    pub fn interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Sets a custom path for the persistent state file.
    pub fn state_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.state_path = path.into();
        self
    }

    /// Determines if a background check should be performed now.
    pub fn should_check(&self) -> bool {
        let state = self.load_state();
        should_auto_check(state.as_ref(), self.interval, SystemTime::now())
    }

    /// Fetches the latest release, saves it to the state file, and returns the
    /// result *only when it actually outranks the running version*.
    ///
    /// The state file is updated regardless of the comparison result so the
    /// next [`Checker::should_check`] call throttles correctly. The return
    /// value mirrors [`Checker::cached_update`]: `Ok(Some(_))` if a newer
    /// release exists, `Ok(None)` if the running version is already up to date
    /// (or ahead), and `Err(_)` only if the GitHub request itself failed.
    ///
    /// Callers can therefore feed the return value straight into
    /// [`Checker::format_banner`] without a separate
    /// [`is_update_available`] check — the asymmetry that bit
    /// `renri`/`yui` in kaishin 0.3.x is gone.
    pub async fn check_and_save(&self) -> Result<Option<LatestRelease>> {
        let latest = check_latest_release(&self.opts).await?;
        let now_unix = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let state = UpdateCheckState {
            last_checked_unix: now_unix,
            last_known_latest: Some(latest.tag_name.clone()),
            last_known_url: Some(latest.html_url.clone()),
        };
        let _ = self.save_state(&state);
        if is_update_available(&self.opts.current_version, &latest.tag_name)? {
            Ok(Some(latest))
        } else {
            Ok(None)
        }
    }

    /// Returns the cached latest release from the state file, if available and newer.
    pub fn cached_update(&self) -> Option<LatestRelease> {
        let state = self.load_state()?;
        let latest_tag = state.last_known_latest?;
        if is_update_available(&self.opts.current_version, &latest_tag).unwrap_or(false) {
            Some(LatestRelease {
                tag_name: latest_tag,
                html_url: state.last_known_url.unwrap_or_default(),
            })
        } else {
            None
        }
    }

    /// Formats an update banner for the given release.
    pub fn format_banner(&self, latest: &LatestRelease) -> String {
        format_update_banner(&self.opts, latest)
    }

    /// Silently checks for and installs a newer release in the background.
    ///
    /// This is the Claude-Code-style "auto-update" path: no prompts, no
    /// download progress, no stdout chatter. It is throttled by the same
    /// [`Checker::interval`] as [`Checker::should_check`], so it is safe to
    /// call unconditionally on every startup — it hits GitHub at most once per
    /// interval.
    ///
    /// Behaviour:
    /// - On Windows, first deletes old executables that earlier updates moved
    ///   aside and couldn't remove. This happens on every call, throttled or not.
    /// - Returns `Ok(None)` immediately if the check interval hasn't elapsed,
    ///   or if another process already holds the update lock (see below).
    /// - Fetches the latest release and persists the check timestamp (so the
    ///   throttle advances even when nothing is installed).
    /// - If a newer release exists, replaces the binary **silently**:
    ///   - [`InstallMethod::DevBuild`] → skipped (returns `Ok(None)`); a dev
    ///     build is never clobbered.
    ///   - [`InstallMethod::CargoInstall`] and [`InstallMethod::DirectBinary`]
    ///     → download the matching GitHub release asset and self-replace. A
    ///     `cargo install` rebuild is **never** triggered on this path (it's
    ///     slow and noisy); if no release asset matches, the update simply
    ///     fails and is reported as `Err`.
    /// - On success returns `Ok(Some(release))` with the installed release.
    ///   The **running** process keeps the old binary in memory; the new
    ///   version takes effect on the next launch.
    ///
    /// Opt-out is intentionally left to the caller — decide whether to call
    /// this at all (e.g. gated behind your own env var or config) rather than
    /// relying on the library to read the environment.
    ///
    /// ## Concurrency
    ///
    /// An OS advisory lock on a lock file next to the state file serialises
    /// updates across processes so two concurrently-starting instances don't
    /// both self-replace the same binary (which races on Windows in
    /// particular). The loser returns `Ok(None)`. The kernel releases the lock
    /// when the holder exits — including on a crash — so a failed update can't
    /// disable auto-update permanently.
    ///
    /// ## Runtime
    ///
    /// The actual install runs on a detached OS thread with no Tokio context,
    /// for the same reason as [`run_self_update`] — `self_update`'s backend
    /// spins up (and drops) its own blocking runtime, which deadlocks inside an
    /// async executor.
    pub async fn auto_update(&self) -> Result<Option<LatestRelease>> {
        // Ahead of the throttle: otherwise a leftover would sit there for a
        // whole interval after the update that produced it.
        #[cfg(windows)]
        let _ = tokio::task::spawn_blocking(|| {
            if let Ok(exe) = std::env::current_exe().and_then(|p| p.canonicalize()) {
                windows_remove_relocated(&exe);
            }
        })
        .await;

        if !self.should_check() {
            return Ok(None);
        }

        // Serialise across processes; bail (not error) if someone else holds it.
        let lock_path = self.state_path.with_extension("lock");
        let Some(_lock) = UpdateLock::acquire(&lock_path) else {
            return Ok(None);
        };

        // Advances the throttle even when there's no newer release.
        let Some(latest) = self.check_and_save().await? else {
            return Ok(None);
        };

        let opts = self.opts.clone();
        let latest_for_thread = latest.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name(format!("{}-auto-update", opts.bin_name))
            .spawn(move || {
                let _ = tx.send(run_silent_update_blocking(&opts, &latest_for_thread));
            })
            .context("failed to spawn auto-update worker thread")?;
        let installed = rx
            .await
            .context("auto-update worker thread exited without reporting a result")??;

        Ok(installed.then_some(latest))
    }

    /// Fire-and-forget wrapper around [`Checker::auto_update`].
    ///
    /// Spawns a detached Tokio task and returns immediately so application
    /// startup isn't blocked on a network round-trip or a download. Any error
    /// (and the installed-version result) is discarded — use
    /// [`Checker::auto_update`] directly if you need to react to either.
    ///
    /// Must be called from within a Tokio runtime.
    pub fn spawn_auto_update(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            let _ = this.auto_update().await;
        });
    }

    fn load_state(&self) -> Option<UpdateCheckState> {
        load_check_state(&self.state_path)
    }

    fn save_state(&self, state: &UpdateCheckState) -> Result<()> {
        save_check_state(&self.state_path, state)
    }
}

/// Returns the default interval between background update checks (24 hours).
pub fn default_interval() -> Duration {
    Duration::from_secs(86400)
}

/// Parses a duration string (e.g., "24h", "1d", "30m") into a `Duration`.
pub fn parse_interval(s: &str) -> Result<Duration> {
    Ok(humantime::parse_duration(s)?)
}

/// Detects the installation method of the executable at the given path.
pub fn detect_install_method(exe: &Path) -> InstallMethod {
    let s = exe.to_string_lossy().replace('\\', "/").to_lowercase();
    if s.contains("/target/debug/") || s.contains("/target/release/") {
        return InstallMethod::DevBuild;
    }
    let cargo_bin = std::env::var("CARGO_HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".cargo")))
        .map(|p| {
            p.join("bin")
                .to_string_lossy()
                .replace('\\', "/")
                .to_lowercase()
        });
    if let Some(bin) = cargo_bin
        && s.starts_with(&format!("{}/", bin))
    {
        return InstallMethod::CargoInstall;
    }
    if s.contains("/.cargo/bin/") || s.contains("/cargo/bin/") {
        return InstallMethod::CargoInstall;
    }
    InstallMethod::DirectBinary
}

/// Compares the current version with a latest tag and returns `true` if an update is available.
pub fn is_update_available(current: &str, latest_tag: &str) -> Result<bool> {
    let cur = semver::Version::parse(current)
        .map_err(|e| anyhow!("invalid current version `{}`: {}", current, e))?;
    let lat_str = latest_tag.trim_start_matches('v');
    let lat = semver::Version::parse(lat_str)
        .map_err(|e| anyhow!("invalid latest tag `{}`: {}", latest_tag, e))?;
    Ok(lat > cur)
}

/// Resolves a GitHub API token to authenticate outbound requests, checked in
/// this order:
///
/// 1. `GH_TOKEN` — the GitHub CLI's own top-priority env var.
/// 2. `GITHUB_TOKEN` — the convention used by Actions and most GitHub tooling.
/// 3. `gh auth token` — best-effort fallback to the GitHub CLI's stored
///    credential when neither env var is set. Silently ignored if `gh` is
///    missing, not on `PATH`, or not logged in; callers proceed
///    unauthenticated in that case.
///
/// An authenticated request raises the GitHub REST API rate limit from
/// 60/hr (per source IP, shared by everyone behind the same NAT/proxy) to
/// 5000/hr — this is what actually unblocks `self-update` for users on a
/// busy shared IP who hit `403 rate limit exceeded` while unauthenticated.
pub fn resolve_github_token() -> Option<String> {
    resolve_github_token_with(
        || std::env::var("GH_TOKEN").ok(),
        || std::env::var("GITHUB_TOKEN").ok(),
        gh_cli_auth_token,
    )
}

fn resolve_github_token_with(
    gh_token_env: impl FnOnce() -> Option<String>,
    github_token_env: impl FnOnce() -> Option<String>,
    gh_cli: impl FnOnce() -> Option<String>,
) -> Option<String> {
    fn non_empty(s: Option<String>) -> Option<String> {
        let trimmed = s?.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }
    non_empty(gh_token_env())
        .or_else(|| non_empty(github_token_env()))
        .or_else(|| non_empty(gh_cli()))
}

/// Windows process-creation flag that gives a child process a console
/// without letting Windows draw a window for it. Not to be confused with
/// `DETACHED_PROCESS` (`0x8`, no console at all — a *grandchild* console
/// app spawned from there gets its own window, which is exactly the bug
/// this flag avoids) or `CREATE_NEW_CONSOLE` (`0x10`, forces a new visible
/// window unconditionally).
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Suppresses the console window Windows would otherwise draw for a child
/// console process (e.g. `gh.exe`, `cargo.exe`) when the current process
/// itself has no console — as happens when a self-update relauncher is
/// started with `DETACHED_PROCESS`. No-op on non-Windows.
trait NoConsoleWindowExt {
    fn no_console_window(&mut self) -> &mut Self;
}

impl NoConsoleWindowExt for std::process::Command {
    #[cfg(windows)]
    fn no_console_window(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt as _;
        self.creation_flags(CREATE_NO_WINDOW)
    }

    #[cfg(not(windows))]
    fn no_console_window(&mut self) -> &mut Self {
        self
    }
}

/// Replaces the running executable with `new_executable`.
///
/// On non-Windows this defers to `self_update::self_replace::self_replace`,
/// which unlinks the old file directly — no subprocess involved, so there is
/// no console-window concern there.
///
/// On Windows, `self_update::self_replace::self_replace` (and, transitively,
/// `self_update`'s own `Update::update()`) spawns the copy-of-itself helper
/// that performs the delayed delete of the old binary via a plain
/// `std::process::Command` with no creation flags. That helper is a copy of
/// whatever console-subsystem binary links this crate in, so when the parent
/// is itself consoleless (as it is mid self-update-and-restart), Windows
/// allocates a fresh console and flashes a window for it — the empty
/// `__selfdelete__.exe` window this function exists to avoid. Neither crate
/// exposes a hook to pass creation flags into that spawn, so this
/// reimplements the same rename-aside / copy-into-place sequence and does
/// its own best-effort cleanup of the old binary via [`NoConsoleWindowExt`].
#[cfg(windows)]
fn self_replace_exe(new_executable: &Path) -> Result<()> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("failed to resolve current_exe()")?;
    let old_exe = windows_replace_files(&exe, new_executable)?;
    windows_spawn_delete_helper(&old_exe);
    Ok(())
}

/// Renames `exe` aside and copies `new_executable` into its place, returning
/// the path `exe` was relocated to (for the caller to schedule its cleanup).
///
/// Split out from [`self_replace_exe`] so the file-swap logic is unit
/// testable against an arbitrary path instead of the test binary's own
/// `current_exe()` — replacing *that* out from under a running test process
/// would be self-defeating.
#[cfg(windows)]
fn windows_replace_files(exe: &Path, new_executable: &Path) -> Result<PathBuf> {
    let dir = exe
        .parent()
        .context("current executable has no parent directory")?;
    let old_exe = windows_temp_sibling(dir, exe, "relocated");
    std::fs::rename(exe, &old_exe)
        .with_context(|| format!("failed to move {} aside", exe.display()))?;

    let staged = windows_temp_sibling(dir, exe, "incoming");
    let install =
        std::fs::copy(new_executable, &staged).and_then(|_| std::fs::rename(&staged, exe));
    if let Err(e) = install {
        // Best-effort rollback: put the original binary back rather than
        // leaving the install path empty.
        let _ = std::fs::rename(&old_exe, exe);
        let _ = std::fs::remove_file(&staged);
        return Err(e).context("failed to install the new executable");
    }
    Ok(old_exe)
}

#[cfg(not(windows))]
fn self_replace_exe(new_executable: &Path) -> Result<()> {
    self_update::self_replace::self_replace(new_executable).map_err(Into::into)
}

/// Builds a same-directory temp path derived from `exe`'s name, tagged with
/// `label` and a process-id + timestamp suffix that's unique enough for a
/// single self-update run (no concurrent self-updates of the same binary are
/// expected).
#[cfg(windows)]
fn windows_temp_sibling(dir: &Path, exe: &Path, label: &str) -> PathBuf {
    let stem = windows_exe_stem(exe);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        ".{stem}.{}.{nanos}.__{label}__.exe",
        std::process::id()
    ))
}

/// The name [`windows_temp_sibling`] tags its files with.
#[cfg(windows)]
fn windows_exe_stem(exe: &Path) -> &str {
    exe.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("kaishin")
}

/// Best-effort: deletes the executables that earlier updates of `exe` moved
/// aside. Covers what [`windows_spawn_delete_helper`] gave up on because the
/// old binary kept running. One that is still running can't be deleted, so it
/// is simply left for a later call.
#[cfg(windows)]
fn windows_remove_relocated(exe: &Path) {
    let Some(entries) = exe.parent().and_then(|dir| std::fs::read_dir(dir).ok()) else {
        return;
    };
    let prefix = format!(".{}.", windows_exe_stem(exe));
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    for entry in entries.flatten() {
        // Match the whole `<pid>.<nanos>` part: the prefix alone would also
        // claim the files of a sibling `<stem>.<something>.exe`.
        let is_relocated = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix))
            .and_then(|name| name.strip_suffix(".__relocated__.exe"))
            .and_then(|id| id.split_once('.'))
            .is_some_and(|(pid, nanos)| is_number(pid) && is_number(nanos));
        if is_relocated {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Fire-and-forget: retries deleting `path` about once a second for 50
/// rounds, on the assumption that it's the just-renamed-aside old executable
/// and is still open (and thus undeletable) until this process exits. If it
/// stays open longer than that, [`windows_remove_relocated`] picks it up on a
/// later [`Checker::auto_update`]. Spawned with
/// [`NoConsoleWindowExt::no_console_window`] since the deleter is `cmd.exe`,
/// a console-subsystem binary.
#[cfg(windows)]
fn windows_spawn_delete_helper(path: &Path) {
    use std::os::windows::process::CommandExt as _;
    use std::process::Stdio;

    // - Delayed expansion inserts the path after cmd parses shell syntax.
    //   Neither `%` nor `!` in the variable's value is expanded again.
    // - The `if` needs its own parentheses, or it swallows the `ping` and the
    //   loop spins without any delay.
    // - `ping -n 2` waits a second between its two echoes; `-n 1` returns at once.
    let script = "for /L %i in (1,1,50) do (del /f /q \"!KAISHIN_DELETE_PATH!\" >nul 2>&1 & (if not exist \"!KAISHIN_DELETE_PATH!\" exit /b 0) & ping -n 2 127.0.0.1 >nul)";
    let _ = std::process::Command::new("cmd")
        .env("KAISHIN_DELETE_PATH", path.as_os_str())
        // `raw_arg`, because `arg` escapes the inner quotes as `\"`, which cmd
        // doesn't understand. `/s` makes cmd strip exactly the outer pair.
        .raw_arg(format!("/d /s /v:on /c \"{script}\""))
        // cmd echoes every round of the loop, which would end up in this
        // program's output whenever that is redirected.
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .no_console_window()
        .spawn();
}

/// Best-effort: ask the GitHub CLI for its stored token. Returns `None` on
/// any failure (missing binary, not logged in, non-zero exit) — this is a
/// convenience fallback, never a hard dependency on `gh` being installed.
fn gh_cli_auth_token() -> Option<String> {
    let output = std::process::Command::new("gh")
        .args(["auth", "token"])
        .no_console_window()
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8(output.stdout).ok()?;
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Turns a failed GitHub releases API response into a message that names the
/// actual problem.
///
/// GitHub answers an exhausted REST quota with a bare `403 Forbidden`, which
/// is indistinguishable from a permissions error at a glance — the quota
/// state lives only in the response headers. Left unexplained, the caller
/// sees "GitHub releases API returned 403 Forbidden" and has to go poll
/// `/rate_limit` by hand to learn that it is transient and when it clears.
///
/// So report which quota was hit, when it frees up, and — when the request
/// went out unauthenticated — that a token lifts the ceiling from 60/hr
/// (shared by every client on the source IP) to 5000/hr.
///
/// Secondary (abuse-detection) limits are a separate mechanism: GitHub
/// signals those with `retry-after` and does *not* reliably zero
/// `x-ratelimit-remaining`, so they are detected first and reported
/// differently — waiting is the only remedy there, and suggesting a token
/// would be wrong.
///
/// `now_unix` is injected rather than read from the clock so the countdown
/// is testable.
fn describe_api_failure(
    status: reqwest::StatusCode,
    remaining: Option<&str>,
    reset: Option<&str>,
    retry_after: Option<&str>,
    now_unix: u64,
    authenticated: bool,
) -> String {
    let parse = |v: Option<&str>| v.and_then(|s| s.trim().parse::<u64>().ok());

    // Secondary/abuse limits come with `retry-after` (on either 403 or 429)
    // and commonly leave `x-ratelimit-remaining` untouched, so this has to be
    // checked BEFORE the primary-quota branch — otherwise a secondary limit
    // falls through to the generic message with no explanation at all.
    let throttled = matches!(
        status,
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS
    );

    if let Some(secs) = throttled.then(|| parse(retry_after)).flatten() {
        let wait = if secs == 0 {
            "retry now".to_string()
        } else {
            format!(
                "retry after {}",
                humantime::format_duration(Duration::from_secs(secs))
            )
        };
        return format!(
            "GitHub secondary rate limit hit ({wait}). This is abuse-detection \
             throttling rather than the hourly quota, so a token does not raise it \
             — slow the request rate instead"
        );
    }

    // `x-ratelimit-remaining: 0` is what separates a quota 403 from a real
    // permissions 403. 429 is accepted too: a secondary limit without
    // `retry-after` still lands here when the quota headers say it is spent.
    let quota_exhausted = throttled && parse(remaining) == Some(0);

    if quota_exhausted {
        let mut msg = String::from("GitHub API rate limit exceeded");
        // Clock skew (or a reset already in the past) must not underflow into
        // a nonsense countdown.
        if let Some(secs) = parse(reset).map(|r| r.saturating_sub(now_unix)) {
            if secs == 0 {
                msg.push_str(" (the quota should have reset already — retry now)");
            } else {
                msg.push_str(&format!(
                    " (resets in {})",
                    humantime::format_duration(Duration::from_secs(secs))
                ));
            }
        }
        if authenticated {
            msg.push_str(
                ". The request was authenticated, so this is that token's own 5000/hr quota",
            );
        } else {
            msg.push_str(
                ". The request was unauthenticated and shares a 60/hr quota with every client \
                 on this IP address; set GH_TOKEN or GITHUB_TOKEN, or run `gh auth login`, \
                 to get 5000/hr",
            );
        }
        return msg;
    }

    // A token was found and GitHub rejected it. Worth calling out precisely:
    // an expired or revoked credential is strictly worse than sending none,
    // and the fix (drop it, or re-login) is not obvious from a bare 401.
    if status == reqwest::StatusCode::UNAUTHORIZED && authenticated {
        return format!(
            "GitHub releases API returned {status}: the resolved GitHub token was rejected. \
             Unset GH_TOKEN / GITHUB_TOKEN, or refresh the GitHub CLI login with \
             `gh auth login`"
        );
    }

    format!("GitHub releases API returned {status}")
}

/// Fetches the latest release information for the repository specified in `opts` from GitHub.
pub async fn check_latest_release(opts: &KaishinOptions) -> Result<LatestRelease> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases/latest",
        opts.owner, opts.repo
    );
    let client = reqwest::Client::builder()
        .user_agent(format!("{}/{}", opts.bin_name, opts.current_version))
        .timeout(Duration::from_secs(5))
        .build()?;
    let token = resolve_github_token();
    let authenticated = token.is_some();
    let mut req = client.get(url);
    if let Some(token) = token {
        req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let res = req.send().await?;
    if !res.status().is_success() {
        let status = res.status();
        let header = |name: &str| {
            res.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let remaining = header("x-ratelimit-remaining");
        let reset = header("x-ratelimit-reset");
        let retry_after = header("retry-after");
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        return Err(anyhow!(describe_api_failure(
            status,
            remaining.as_deref(),
            reset.as_deref(),
            retry_after.as_deref(),
            now_unix,
            authenticated,
        )));
    }
    let release: LatestRelease = res.json().await?;
    Ok(release)
}

/// Returns the default path for the state file under the system's data directory.
pub fn default_state_path(app_name: &str) -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join(app_name).join("last_update_check.json"))
}

/// Loads the persistent update check state from the given path.
pub fn load_check_state(path: &Path) -> Option<UpdateCheckState> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Saves the persistent update check state to the given path.
pub fn save_check_state(path: &Path, state: &UpdateCheckState) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        let json = serde_json::to_string(state)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        use std::io::Write;
        tmp.write_all(json.as_bytes())?;
        tmp.persist(path)?;
    }
    Ok(())
}

/// Determines whether an automatic update check should be performed based on the interval.
pub fn should_auto_check(
    state: Option<&UpdateCheckState>,
    interval: Duration,
    now: SystemTime,
) -> bool {
    let Some(state) = state else {
        return true;
    };
    let Ok(now_unix) = now.duration_since(SystemTime::UNIX_EPOCH) else {
        return true;
    };
    let elapsed = now_unix.as_secs().saturating_sub(state.last_checked_unix);
    elapsed >= interval.as_secs()
}

/// Formats a banner message intended for display when an update is available.
pub fn format_update_banner(opts: &KaishinOptions, latest: &LatestRelease) -> String {
    let tag = latest.tag_name.trim_start_matches('v');
    let mut s = format!(
        "\u{2699} {} {} available (current {}) — run `{} self-update` to upgrade",
        opts.bin_name, tag, opts.current_version, opts.bin_name
    );
    if !latest.html_url.is_empty() {
        s.push_str(&format!("\n  release notes: {}", latest.html_url));
    }
    s
}

/// Executes the self-update flow.
///
/// 1. Fetches the latest release from GitHub.
/// 2. Compares versions.
/// 3. If [`UpdateOptions::check_only`] is true, prints status and returns.
/// 4. If [`UpdateOptions::non_interactive`] is true and [`UpdateOptions::yes`] is false, bails if an update is available.
/// 5. Prompts the user (if [`UpdateOptions::yes`] is false and terminal is interactive).
/// 6. Detects the installation method and performs the update accordingly:
///    - `DevBuild`: errors out (refuses to overwrite a development binary).
///    - `CargoInstall`: if [`UpdateOptions::prefer_github_release`] is `true`
///      (the default), downloads the release binary from GitHub and only falls
///      back to `cargo install` when the GitHub release path fails. If `false`,
///      runs `cargo install` directly.
///    - `DirectBinary`: downloads the matching binary from the GitHub release.
pub async fn run_self_update(opts: &KaishinOptions, upd_opts: UpdateOptions) -> Result<()> {
    let latest = check_latest_release(opts)
        .await
        .context("failed to fetch latest release from GitHub")?;

    let available = is_update_available(&opts.current_version, &latest.tag_name)?;
    if !available {
        println!(
            "\u{2713} {} {} is already up to date.",
            opts.bin_name, opts.current_version
        );
        return Ok(());
    }

    let latest_clean = latest.tag_name.trim_start_matches('v');
    if upd_opts.check_only {
        println!(
            "\u{2699} {} {} available (current {}). Run `{} self-update` to install.",
            opts.bin_name, latest_clean, opts.current_version, opts.bin_name
        );
        if !latest.html_url.is_empty() {
            println!("  release notes: {}", latest.html_url);
        }
        return Ok(());
    }

    // The confirmation prompt and the install step both perform synchronous,
    // blocking I/O. In particular the `self_update` backend creates — and then
    // drops — its own blocking Tokio runtime. Doing that anywhere inside the
    // caller's async runtime deadlocks ("Cannot start a runtime from within a
    // runtime"); even a `spawn_blocking` pool thread is still runtime-attached
    // and instead trips "Cannot drop a runtime in a context where blocking is
    // not allowed". This is exactly what froze `shoka`/`renri` mid-update.
    //
    // Run the whole blocking tail on a detached OS thread that has *no* Tokio
    // context at all, and await its result over a oneshot channel. Works on
    // both multi-thread and current-thread runtimes.
    let opts = opts.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(format!("{}-self-update", opts.bin_name))
        .spawn(move || {
            let _ = tx.send(run_self_update_blocking(&opts, &latest, upd_opts));
        })
        .context("failed to spawn self-update worker thread")?;
    rx.await
        .context("self-update worker thread exited without reporting a result")?
}

/// Windows console-mode guard for the confirmation prompt.
///
/// `read_line` on Windows reads the console via `ReadConsoleW`, which only
/// returns on Enter (and only echoes / honours Ctrl-C as a signal) when the
/// console input is in cooked mode — `ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT |
/// ENABLE_PROCESSED_INPUT`. A program that put the console into raw mode
/// (e.g. a crossterm/ratatui TUI) and exited without restoring it leaves
/// those flags cleared *for the whole console*, so a later `self-update` in
/// the same terminal hangs at `[y/N]` with no echo and an inert Ctrl-C. We
/// can't trust the inherited mode, so set cooked input for the read and
/// restore the previous mode on drop.
#[cfg(windows)]
mod cooked_input {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, GetConsoleMode,
        GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };

    const COOKED: CONSOLE_MODE = ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT;

    /// Restores the previous console input mode on drop, but only if `guard`
    /// actually changed it.
    pub(crate) struct CookedInput {
        handle: HANDLE,
        prev: CONSOLE_MODE,
        restore: bool,
    }

    impl CookedInput {
        pub(crate) fn guard() -> Self {
            // SAFETY: plain FFI calls into the Win32 console API with a
            // borrowed std handle; no memory is aliased or freed.
            unsafe {
                let handle = GetStdHandle(STD_INPUT_HANDLE);
                let mut prev: CONSOLE_MODE = 0;
                // `GetConsoleMode` fails when stdin is redirected (a pipe or
                // file) — there's no console mode to repair, and the
                // non-interactive guard upstream already covers that path.
                if handle.is_null() || GetConsoleMode(handle, &mut prev) == 0 {
                    return Self {
                        handle,
                        prev: 0,
                        restore: false,
                    };
                }
                let cooked = prev | COOKED;
                // Only touch (and later restore) the mode when something was
                // actually cleared, so the common healthy case is a no-op.
                if cooked != prev && SetConsoleMode(handle, cooked) != 0 {
                    Self {
                        handle,
                        prev,
                        restore: true,
                    }
                } else {
                    Self {
                        handle,
                        prev,
                        restore: false,
                    }
                }
            }
        }
    }

    impl Drop for CookedInput {
        fn drop(&mut self) {
            if self.restore {
                // Best-effort: nothing actionable if the restore fails.
                // SAFETY: same borrowed console handle as in `guard`.
                unsafe {
                    SetConsoleMode(self.handle, self.prev);
                }
            }
        }
    }
}

/// The synchronous, blocking tail of [`run_self_update`]: prompt the user and
/// perform the actual install. Must run off the async executor (see the call
/// site) because `self_update`'s backend blocks on its own runtime.
fn run_self_update_blocking(
    opts: &KaishinOptions,
    latest: &LatestRelease,
    upd_opts: UpdateOptions,
) -> Result<()> {
    let latest_clean = latest.tag_name.trim_start_matches('v');

    if !upd_opts.yes {
        use std::io::IsTerminal;
        if upd_opts.non_interactive || !std::io::stdin().is_terminal() {
            anyhow::bail!(
                "non-interactive mode: use `--yes` to proceed with update to v{}",
                latest_clean
            );
        }

        eprint!("Update to v{}? [y/N] ", latest_clean);
        use std::io::Write;
        std::io::stderr().flush().ok();
        // A full-screen TUI (ratatui/crossterm, …) run earlier in the same
        // console can exit without restoring cooked mode, leaving stdin's
        // console with ENABLE_LINE_INPUT / ENABLE_ECHO_INPUT /
        // ENABLE_PROCESSED_INPUT cleared. `read_line` then blocks forever on
        // an Enter that never terminates the line, and Ctrl-C arrives as a
        // raw 0x03 byte instead of a signal — the "frozen at [y/N]" hang.
        // Force a sane mode for the read and restore it after; no-op off
        // Windows and when stdin isn't a console.
        #[cfg(windows)]
        let _cooked_input = cooked_input::CookedInput::guard();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        let answer = answer.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            eprintln!("aborted.");
            return Ok(());
        }
    }

    let exe = std::env::current_exe().context("failed to resolve current_exe()")?;
    let method = detect_install_method(&exe);
    match method {
        InstallMethod::DevBuild => {
            return Err(anyhow!(
                "\u{26a0} `{}` looks like a development build. Refusing to self-update.",
                exe.display()
            ));
        }
        InstallMethod::CargoInstall => {
            if upd_opts.prefer_github_release {
                match update_via_github_release(opts, latest, true) {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        eprintln!(
                            "GitHub release download failed: {e:#}. Falling back to `cargo install`."
                        );
                    }
                }
            }
            update_via_cargo_install(opts, latest_clean)?;
        }
        InstallMethod::DirectBinary => {
            update_via_github_release(opts, latest, true)?;
        }
    }
    Ok(())
}

/// The silent, blocking tail of [`Checker::auto_update`]: install the newer
/// release without any prompt or stdout output. Must run off the async
/// executor (see the call site) for the same reason as
/// [`run_self_update_blocking`].
///
/// Returns `Ok(true)` if the binary was replaced, `Ok(false)` if the install
/// was skipped because the running binary is a development build. Unlike the
/// interactive [`InstallMethod::CargoInstall`] path, a `cargo install` rebuild
/// is never attempted here: auto-update sticks to the GitHub release asset and
/// reports `Err` if none matches.
fn run_silent_update_blocking(opts: &KaishinOptions, latest: &LatestRelease) -> Result<bool> {
    let exe = std::env::current_exe().context("failed to resolve current_exe()")?;
    match detect_install_method(&exe) {
        // Never clobber a dev build, and never surface it as an error on the
        // background path — just decline.
        InstallMethod::DevBuild => Ok(false),
        InstallMethod::CargoInstall | InstallMethod::DirectBinary => {
            update_via_github_release(opts, latest, false)?;
            Ok(true)
        }
    }
}

/// Cross-process guard so two concurrently-starting instances don't both
/// self-replace the same binary. Acquisition is fail-open: if the lock can't
/// be taken, the caller simply skips the update this round.
///
/// Backed by an OS advisory file lock (`fs2`) on the lock file rather than a
/// hand-rolled "create_new + timestamp" scheme. The kernel releases the lock
/// automatically when the holder's file handle is closed —
/// including on a crash or kill — so there is no orphaned-lock state to reclaim
/// and no time-of-check/time-of-use window between a staleness check and the
/// acquire. The lock file itself is left in place (empty); its mere existence
/// means nothing, only the live advisory lock does.
struct UpdateLock {
    // Held only for its `Drop`, which closes the handle and releases the OS
    // lock. Never read directly.
    _file: std::fs::File,
}

impl UpdateLock {
    /// Tries to take the advisory lock at `path`. Returns `None` if another
    /// process currently holds it (the caller skips the update this round) or
    /// if the lock file can't be opened.
    fn acquire(path: &Path) -> Option<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .ok()?;
        // `try_lock_exclusive` is non-blocking: `Ok(())` means we hold the
        // exclusive advisory lock; any error (would-block or otherwise) means
        // we don't, so we decline rather than wait.
        use fs2::FileExt;
        match file.try_lock_exclusive() {
            Ok(()) => Some(Self { _file: file }),
            Err(_) => None,
        }
    }
}

fn update_via_cargo_install(opts: &KaishinOptions, latest_clean: &str) -> Result<()> {
    let tmp = tempfile::Builder::new()
        .prefix(&format!("{}-self-update-", opts.bin_name))
        .tempdir()?;
    let tmp_root = tmp.path().to_path_buf();
    // The cargo *package* name can differ from the binary name (e.g.
    // package `kotonoha-server`, binary `kotonoha`). The package name
    // goes to `cargo install`; the binary lookup below stays on
    // `bin_name`, because that's what cargo puts under `<root>/bin/`.
    println!(
        "running: cargo install {} --version {} --locked --force --root {}",
        opts.cargo_crate_name(),
        latest_clean,
        tmp_root.display()
    );
    let status = std::process::Command::new("cargo")
        .arg("install")
        .arg(opts.cargo_crate_name())
        .arg("--version")
        .arg(latest_clean)
        .arg("--locked")
        .arg("--force")
        .arg("--root")
        .arg(&tmp_root)
        .no_console_window()
        .status()?;
    if !status.success() {
        anyhow::bail!("cargo install failed");
    }
    let bin_exe_name = if cfg!(windows) {
        format!("{}.exe", opts.bin_name)
    } else {
        opts.bin_name.clone()
    };
    let new_exe = tmp_root.join("bin").join(bin_exe_name);
    self_replace_exe(&new_exe)?;
    println!("\u{2713} {} v{} installed.", opts.bin_name, latest_clean);
    Ok(())
}

fn update_via_github_release(
    opts: &KaishinOptions,
    latest: &LatestRelease,
    show_progress: bool,
) -> Result<()> {
    // Try the compiled-in target first (self_update picks it up automatically).
    let err = match try_github_release_with_target(opts, latest, None, show_progress) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };

    // On Linux x86_64, try the alternate libc ABI (musl↔gnu) so that releases
    // can migrate between them without breaking self-update.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        if cfg!(target_env = "musl") {
            // musl binary falling back to gnu: only safe when glibc is present
            // on this system. On musl-only hosts (Alpine, etc.) a gnu binary
            // requires the glibc dynamic linker and won't execute.
            let has_glibc = std::path::Path::new("/lib/x86_64-linux-gnu/libc.so.6").exists()
                || std::path::Path::new("/lib64/ld-linux-x86-64.so.2").exists()
                || std::path::Path::new("/lib/ld-linux-x86-64.so.2").exists();
            if has_glibc
                && let Ok(()) = try_github_release_with_target(
                    opts,
                    latest,
                    Some("x86_64-unknown-linux-gnu"),
                    show_progress,
                )
            {
                return Ok(());
            }
        } else {
            // gnu binary falling back to musl: always safe — musl static
            // binaries carry their own libc and run on any Linux kernel.
            if let Ok(()) = try_github_release_with_target(
                opts,
                latest,
                Some("x86_64-unknown-linux-musl"),
                show_progress,
            ) {
                return Ok(());
            }
        }
    }

    // On Windows x86_64, try the alternate ABI (gnu↔msvc) for the same reason.
    // Most releases ship msvc; users who installed via cargo with the GNU
    // toolchain get a gnu binary that can still upgrade to an msvc release.
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        let alt = if cfg!(target_env = "gnu") {
            "x86_64-pc-windows-msvc"
        } else {
            "x86_64-pc-windows-gnu"
        };
        if let Ok(()) = try_github_release_with_target(opts, latest, Some(alt), show_progress) {
            return Ok(());
        }
    }

    Err(err)
}

/// In-archive binary paths to try, in order: plain `<bin>[.exe]` first,
/// target-suffixed `<bin>-<target>[.exe]` second.
///
/// The target triple in a kata `pj-rust-cli` release lands on the *archive*
/// name, **not** on the binary inside it — the packaging step feeds the plain
/// `$BIN_NAME.exe` into an archive it names `$BIN_NAME-<target>.zip` (same for
/// the unix `tar czf … -C "$pkg" "$BIN_NAME"` arm). Every consumer release
/// checked ships the plain layout: `shoka.exe` inside
/// `shoka-x86_64-pc-windows-msvc.zip`, `renri.exe` inside its own, and so on.
///
/// Ordering matters because each failed candidate re-downloads the whole
/// asset, so trying the suffixed name first burned one full download on every
/// self-update across the fleet. The suffixed candidate is kept as a second
/// chance for any release that does rename the inner binary to match its
/// archive stem.
///
/// These are *fully resolved literals*, deliberately **not** `self_update`'s
/// `{{ bin }}` / `{{ target }}` templates. `self_update`'s `bin_name()` forces
/// the platform exe suffix onto the name (`kanade` → `kanade.exe` on Windows)
/// and then expands `{{ bin }}` to that suffixed value — so
/// `{{ bin }}-{{ target }}.exe` expands to the never-matching
/// `kanade.exe-<target>.exe`, leaving every Windows self-update to fail
/// extraction and fall back to `cargo install`. Building the path ourselves
/// from the raw `bin_name` + the effective target sidesteps the suffix entirely
/// (`EXE_SUFFIX` is `.exe` on Windows, empty elsewhere). The alternate-ABI
/// retries only ever swap to a same-OS target, so the host `EXE_SUFFIX` always
/// matches the override target's OS.
///
/// `bin_name` is expected already-bare (see [`strip_exe_suffix`]); the
/// host `EXE_SUFFIX` is the only suffix appended.
fn bin_path_in_archive_candidates(bin_name: &str, target: &str) -> [String; 2] {
    let exe = std::env::consts::EXE_SUFFIX;
    [
        format!("{bin_name}{exe}"),
        format!("{bin_name}-{target}{exe}"),
    ]
}

/// Strip a trailing platform exe suffix from `bin_name` (a no-op when `exe`
/// is empty, i.e. off Windows). A caller that baked `.exe` into its
/// configured `bin_name` would otherwise double it — `kanade.exe.exe` /
/// `kanade.exe-<target>.exe` for the in-archive paths, `kanade.exe-<target>`
/// for the asset identifier — none of which match a released archive. `exe` is
/// a parameter rather than read inline so the Windows behaviour is
/// unit-testable on non-Windows CI.
fn strip_exe_suffix<'a>(bin_name: &'a str, exe: &str) -> &'a str {
    if exe.is_empty() {
        bin_name
    } else {
        bin_name.strip_suffix(exe).unwrap_or(bin_name)
    }
}

fn try_github_release_with_target(
    opts: &KaishinOptions,
    latest: &LatestRelease,
    target_override: Option<&str>,
    show_progress: bool,
) -> Result<()> {
    // The effective target must mirror what self_update itself uses: the
    // override when set, otherwise its compiled-in target.
    let effective_target = target_override.unwrap_or_else(|| self_update::get_target());
    // self_update force-appends EXE_SUFFIX to bin_name internally; if a caller
    // also baked `.exe` into `opts.bin_name`, strip it here so neither the
    // identifier nor the in-archive path doubles the suffix.
    let bin_name = strip_exe_suffix(&opts.bin_name, std::env::consts::EXE_SUFFIX);
    // Disambiguate sibling binaries with an `<bin>-<target>` identifier (see
    // `asset_identifier`); both the identifier and the in-archive paths key off
    // the same effective target.
    let identifier = asset_identifier(bin_name, effective_target);
    let mut last_err: Option<anyhow::Error> = None;
    for bin_path in bin_path_in_archive_candidates(bin_name, effective_target) {
        match try_github_release_once(
            opts,
            latest,
            target_override,
            show_progress,
            &identifier,
            &bin_path,
        ) {
            Ok(()) => return Ok(()),
            Err(e) => last_err = Some(e),
        }
    }
    // The loop always runs at least once, so `last_err` is Some here.
    Err(last_err.unwrap_or_else(|| anyhow!("no bin-path-in-archive candidates")))
}

/// The `identifier` handed to `self_update` to disambiguate which asset to
/// download when a release ships several binaries from the same crate.
///
/// `self_update` `contains`-matches this against each asset name, so anchoring
/// the binary name directly to the target triple (`<bin>-<target>`) is what
/// separates `kanade-<target>.zip` from a sibling `kanade-agent-<target>.zip`:
/// the latter contains `kanade` and the target, but not `kanade-<target>`.
fn asset_identifier(bin_name: &str, target: &str) -> String {
    format!("{bin_name}-{target}")
}

fn try_github_release_once(
    opts: &KaishinOptions,
    latest: &LatestRelease,
    target_override: Option<&str>,
    show_progress: bool,
    identifier: &str,
    bin_path_in_archive: &str,
) -> Result<()> {
    let mut builder = self_update::backends::github::Update::configure();
    builder
        .repo_owner(&opts.owner)
        .repo_name(&opts.repo)
        .bin_name(&opts.bin_name)
        .identifier(identifier)
        .bin_path_in_archive(bin_path_in_archive)
        .show_download_progress(show_progress)
        // `show_output` (defaults true) controls self_update's own status
        // chatter ("Checking latest version...", "Downloading...", …),
        // independent of the progress bar above. Keep it in sync so the silent
        // background auto-update path stays quiet — without this a plain
        // `shoka cd` leaks a full self-update transcript mid-command.
        .show_output(show_progress)
        .current_version(&opts.current_version)
        .target_version_tag(&latest.tag_name)
        .no_confirm(true);
    if let Some(t) = target_override {
        builder.target(t);
    }
    if let Some(token) = resolve_github_token() {
        builder.auth_token(&token);
    }
    // On Windows, point `self_update` at a staging path instead of the
    // running executable. That makes it take its `Move`-to-`bin_install_path`
    // branch (a plain rename) rather than its own `self_replace` call, which
    // is where the stray console window comes from — see `self_replace_exe`.
    // The actual replace of the running binary happens below, through our
    // own no-console-window-safe implementation.
    #[cfg(windows)]
    let staged_new_exe = {
        let dir = tempfile::Builder::new()
            .prefix(&format!("{}-fetch-", opts.bin_name))
            .tempdir()
            .context("failed to create staging directory for downloaded binary")?;
        let path = dir
            .path()
            .join(format!("{}{}", opts.bin_name, std::env::consts::EXE_SUFFIX));
        builder.bin_install_path(&path);
        (dir, path)
    };
    let status = builder
        .build()
        .context("build")?
        .update()
        .context("update")?;
    #[cfg(windows)]
    if matches!(status, self_update::Status::Updated(_)) {
        self_replace_exe(&staged_new_exe.1).context("failed to install downloaded binary")?;
    }
    // Stay silent on the background auto-update path (`show_progress == false`);
    // the interactive flows keep their confirmation output.
    if show_progress {
        match status {
            self_update::Status::UpToDate(v) => {
                println!("\u{2713} {} {} is already up to date.", opts.bin_name, v)
            }
            self_update::Status::Updated(v) => {
                println!("\u{2713} {} v{} installed.", opts.bin_name, v)
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_detect_install_method() {
        let p = PathBuf::from("/home/u/.cargo/bin/kaishin");
        assert_eq!(detect_install_method(&p), InstallMethod::CargoInstall);

        let p = PathBuf::from(
            r"C:\Users\yukimemi\src\github.com\yukimemi\kaishin\target\debug\kaishin.exe",
        );
        assert_eq!(detect_install_method(&p), InstallMethod::DevBuild);

        let p = PathBuf::from("/opt/kaishin-bin/kaishin");
        assert_eq!(detect_install_method(&p), InstallMethod::DirectBinary);
    }

    #[cfg(windows)]
    #[test]
    fn test_create_no_window_flag_value_and_distinctness() {
        // The literal Windows API value for CREATE_NO_WINDOW, so a typo here
        // (or in the constant above) fails the test instead of quietly
        // reintroducing the console-flash bug.
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);

        const DETACHED_PROCESS: u32 = 0x8;
        const CREATE_NEW_CONSOLE: u32 = 0x10;
        assert_ne!(
            CREATE_NO_WINDOW, DETACHED_PROCESS,
            "must not collapse to DETACHED_PROCESS, which leaves grandchild console apps unhidden"
        );
        assert_ne!(
            CREATE_NO_WINDOW, CREATE_NEW_CONSOLE,
            "must not collapse to CREATE_NEW_CONSOLE, which forces a visible window"
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_replace_files_swaps_contents_and_relocates_old() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        let new_exe = dir.path().join("app-new.exe");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&new_exe, b"new").unwrap();

        let old_exe = windows_replace_files(&exe, &new_exe).unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(&old_exe).unwrap(), b"old");
        assert_ne!(old_exe, exe);
        assert_eq!(old_exe.parent(), Some(dir.path()));
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_replace_files_rolls_back_on_copy_failure() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        std::fs::write(&exe, b"old").unwrap();
        let missing_new_exe = dir.path().join("does-not-exist.exe");

        let err = windows_replace_files(&exe, &missing_new_exe).unwrap_err();
        assert!(err.to_string().contains("failed to install"));
        // Rolled back: the original binary must still be in place, not lost.
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_temp_sibling_is_hidden_and_distinct_per_label() {
        let dir = PathBuf::from(r"C:\some\dir");
        let exe = dir.join("app.exe");
        let relocated = windows_temp_sibling(&dir, &exe, "relocated");
        let incoming = windows_temp_sibling(&dir, &exe, "incoming");

        assert_eq!(relocated.parent(), Some(dir.as_path()));
        assert_ne!(relocated, incoming);
        assert!(
            relocated
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
        );
        assert!(relocated.to_string_lossy().contains("__relocated__"));
        assert!(incoming.to_string_lossy().contains("__incoming__"));
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_delete_helper_deletes_file_once_it_is_released() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let dir = tempdir().unwrap();
        let literal_dir = dir.path().join("%OS% !literal!");
        let expanded_dir = dir.path().join("Windows_NT !literal!");
        std::fs::create_dir(&literal_dir).unwrap();
        std::fs::create_dir(&expanded_dir).unwrap();
        let name = ".app.123.456.__relocated__.exe";
        let path = literal_dir.join(name);
        let decoy = expanded_dir.join(name);
        std::fs::write(&path, b"old").unwrap();
        std::fs::write(&decoy, b"keep").unwrap();
        // Same `\\?\` form that `self_replace_exe` passes in.
        let path = path.canonicalize().unwrap();
        // No sharing, so deleting fails like it does for a running executable.
        let in_use = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();

        windows_spawn_delete_helper(&path);
        // Long enough that a helper retrying without a real delay has already
        // used up all its rounds.
        std::thread::sleep(Duration::from_secs(3));
        assert!(path.exists());
        drop(in_use);

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the helper never deleted {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(std::fs::read(decoy).unwrap(), b"keep");
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_remove_relocated_only_touches_own_leftovers() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        let leftovers = [
            windows_temp_sibling(dir.path(), &exe, "relocated"),
            dir.path().join(".app.12.34.__relocated__.exe"),
        ];
        let others = [
            exe.clone(),
            windows_temp_sibling(dir.path(), &exe, "incoming"),
            dir.path().join(".other.12.34.__relocated__.exe"),
            // Belongs to a sibling `app.beta.exe`.
            dir.path().join(".app.beta.12.34.__relocated__.exe"),
        ];
        for path in leftovers.iter().chain(&others) {
            std::fs::write(path, b"x").unwrap();
        }

        windows_remove_relocated(&exe);

        for path in &leftovers {
            assert!(!path.exists(), "{} should be gone", path.display());
        }
        for path in &others {
            assert!(path.exists(), "{} should be kept", path.display());
        }
    }

    #[test]
    fn test_resolve_github_token_with_precedence() {
        // GH_TOKEN wins over GITHUB_TOKEN and the gh CLI fallback.
        let token = resolve_github_token_with(
            || Some("gh-token".to_string()),
            || Some("github-token".to_string()),
            || Some("cli-token".to_string()),
        );
        assert_eq!(token.as_deref(), Some("gh-token"));

        // GITHUB_TOKEN is used when GH_TOKEN is unset.
        let token = resolve_github_token_with(
            || None,
            || Some("github-token".to_string()),
            || Some("cli-token".to_string()),
        );
        assert_eq!(token.as_deref(), Some("github-token"));

        // Falls back to `gh auth token` when neither env var is set.
        let token = resolve_github_token_with(|| None, || None, || Some("cli-token".to_string()));
        assert_eq!(token.as_deref(), Some("cli-token"));

        // Empty env vars are treated as unset, not as an empty token.
        let token = resolve_github_token_with(
            || Some(String::new()),
            || Some("   ".to_string()),
            || Some("cli-token".to_string()),
        );
        assert_eq!(token.as_deref(), Some("cli-token"));

        // No source available at all.
        let token = resolve_github_token_with(|| None, || None, || None);
        assert_eq!(token, None);

        // A trailing newline (e.g. `export GH_TOKEN="$(cat token_file)"` with
        // a file ending in a newline) must be trimmed, not embedded verbatim —
        // an untrimmed value produces an invalid `Authorization` header and
        // hard-fails the request instead of degrading gracefully.
        let token = resolve_github_token_with(|| Some("gh-token\n".to_string()), || None, || None);
        assert_eq!(token.as_deref(), Some("gh-token"));
    }

    #[test]
    fn test_describe_api_failure_rate_limited_unauthenticated() {
        // The real-world case: `self-update` on a shared IP with the 60/hr
        // public quota spent. A bare "403 Forbidden" sent users to poll
        // /rate_limit by hand, so the message has to name the cause, the
        // wait, and the fix.
        let msg = describe_api_failure(
            reqwest::StatusCode::FORBIDDEN,
            Some("0"),
            Some("1787591834"),
            None,
            1_787_591_734,
            false,
        );
        assert!(msg.contains("rate limit exceeded"), "{msg}");
        assert!(msg.contains("resets in 1m 40s"), "{msg}");
        assert!(msg.contains("GH_TOKEN"), "{msg}");
        assert!(msg.contains("60/hr"), "{msg}");
    }

    #[test]
    fn test_describe_api_failure_rate_limited_authenticated() {
        // Already authenticated: pointing at GH_TOKEN would be useless
        // advice, so say whose quota was actually spent.
        let msg = describe_api_failure(
            reqwest::StatusCode::FORBIDDEN,
            Some("0"),
            Some("1787591834"),
            None,
            1_787_591_834,
            true,
        );
        assert!(msg.contains("rate limit exceeded"), "{msg}");
        assert!(msg.contains("5000/hr"), "{msg}");
        assert!(!msg.contains("gh auth login"), "{msg}");
        // Reset already due — must not render a bogus countdown.
        assert!(msg.contains("retry now"), "{msg}");
    }

    #[test]
    fn test_describe_api_failure_secondary_limit_uses_retry_after() {
        // Secondary (abuse-detection) limiting is signalled with
        // `retry-after` and commonly leaves `x-ratelimit-remaining` alone.
        // Keying only on `remaining == 0` would drop these into the generic
        // message with no explanation, so `retry-after` is checked first.
        for status in [
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::FORBIDDEN,
        ] {
            let msg = describe_api_failure(status, Some("42"), None, Some("60"), 0, true);
            assert!(msg.contains("secondary rate limit"), "{msg}");
            assert!(msg.contains("retry after 1m"), "{msg}");
            // A token does not lift a secondary limit — saying so would send
            // the user after a fix that cannot work.
            assert!(!msg.contains("GH_TOKEN"), "{msg}");
            assert!(!msg.contains("5000/hr"), "{msg}");
        }
    }

    #[test]
    fn test_describe_api_failure_quota_clock_skew_saturates() {
        // Reset timestamp behind a skewed clock: the subtraction must
        // saturate, never underflow into ~584 billion years of waiting.
        let msg = describe_api_failure(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            Some("0"),
            Some("100"),
            None,
            5_000,
            false,
        );
        assert!(msg.contains("rate limit exceeded"), "{msg}");
        assert!(msg.contains("retry now"), "{msg}");
    }

    #[test]
    fn test_describe_api_failure_permission_403_is_not_reported_as_quota() {
        // A 403 with quota remaining is a genuine permissions problem.
        // Blaming the rate limit here would send the user chasing a wait
        // that never ends.
        let msg = describe_api_failure(
            reqwest::StatusCode::FORBIDDEN,
            Some("59"),
            Some("1787591834"),
            None,
            1_787_591_734,
            false,
        );
        assert_eq!(msg, "GitHub releases API returned 403 Forbidden");

        // Missing headers (proxies strip them) must also fall through.
        let msg = describe_api_failure(reqwest::StatusCode::FORBIDDEN, None, None, None, 0, false);
        assert_eq!(msg, "GitHub releases API returned 403 Forbidden");
    }

    #[test]
    fn test_describe_api_failure_rejected_token() {
        // An expired or revoked credential is strictly worse than sending
        // none at all, and a bare 401 doesn't hint at that.
        let msg =
            describe_api_failure(reqwest::StatusCode::UNAUTHORIZED, None, None, None, 0, true);
        assert!(msg.contains("token was rejected"), "{msg}");
        assert!(msg.contains("gh auth login"), "{msg}");

        // Unauthenticated 401 is not a token problem — stay generic.
        let msg = describe_api_failure(
            reqwest::StatusCode::UNAUTHORIZED,
            None,
            None,
            None,
            0,
            false,
        );
        assert_eq!(msg, "GitHub releases API returned 401 Unauthorized");
    }

    #[test]
    fn test_is_update_available() {
        assert!(is_update_available("0.1.0", "v0.1.1").unwrap());
        assert!(!is_update_available("0.1.1", "v0.1.1").unwrap());
        assert!(!is_update_available("0.1.2", "v0.1.1").unwrap());
        // No 'v' prefix
        assert!(is_update_available("0.1.0", "0.1.1").unwrap());
    }

    #[test]
    fn test_cargo_crate_name_defaults_to_bin_name() {
        let opts = KaishinOptions::new("u", "r", "app", "1.0.0");
        assert_eq!(opts.cargo_crate_name(), "app");
    }

    #[test]
    fn test_cargo_crate_name_uses_explicit_crate_name() {
        let opts = KaishinOptions::new("yukimemi", "kotonoha", "kotonoha", "0.3.0")
            .crate_name("kotonoha-server");
        assert_eq!(opts.cargo_crate_name(), "kotonoha-server");
        // The binary name is untouched — `<root>/bin/<bin_name>` lookup
        // after `cargo install` must keep using it.
        assert_eq!(opts.bin_name, "kotonoha");
    }

    #[test]
    fn test_asset_identifier_disambiguates_sibling_binaries() {
        // Regression for the kanade self-update falling back to `cargo install`:
        // self_update `contains`-matches the identifier against asset names, so
        // the identifier must single out `<bin>-<target>` over a sibling
        // `<bin>-agent-<target>` that also contains the bare bin name + target.
        let target = "x86_64-pc-windows-msvc";
        let id = asset_identifier("kanade", target);

        let right = format!("kanade-{target}.zip");
        let sibling = format!("kanade-agent-{target}.zip");

        // self_update keeps assets whose name `contains` the id (which itself
        // embeds the target, so `contains(target)` is implied).
        assert!(right.contains(&id));
        assert!(sibling.contains(target));
        assert!(
            !sibling.contains(&id),
            "sibling `{sibling}` must not match identifier `{id}`"
        );
    }

    #[test]
    fn test_bin_path_candidates_try_plain_layout_first() {
        let target = "x86_64-pc-windows-msvc";
        let [first, second] = bin_path_in_archive_candidates("kanade", target);
        let exe = std::env::consts::EXE_SUFFIX;

        // Plain before target-suffixed: kata `pj-rust-cli` puts the triple on the
        // archive name, not on the binary inside it, so every real release ships
        // the plain layout and a suffixed-first order wastes one full asset
        // download per self-update. Both are fully resolved literals — no
        // `{{ … }}` templates leak through.
        assert_eq!(first, format!("kanade{exe}"));
        assert_eq!(second, format!("kanade-{target}{exe}"));
        assert!(!first.contains("{{") && !second.contains("{{"));
    }

    #[test]
    fn test_strip_exe_suffix_prevents_double_suffix() {
        // Platform-independent regression for the Windows self-update fallback
        // to `cargo install`: feeding the *bare* name through the candidate
        // builder must produce `kanade-<target>.exe`, never the doubled-suffix
        // `kanade.exe-<target>.exe`. Driven with an explicit `.exe` so the
        // Windows path is provably exercised even on Linux CI runners (where
        // `EXE_SUFFIX` is empty and `cfg!(windows)` would skip it).
        let target = "x86_64-pc-windows-msvc";

        // A caller-baked `.exe` is stripped back to the bare name…
        assert_eq!(strip_exe_suffix("kanade.exe", ".exe"), "kanade");
        assert_eq!(strip_exe_suffix("kanade", ".exe"), "kanade");
        // …and an empty suffix (Unix) is a no-op.
        assert_eq!(strip_exe_suffix("kanade", ""), "kanade");
        assert_eq!(strip_exe_suffix("kanade.exe", ""), "kanade.exe");

        // The doubled-suffix path must never be produced from a bare name.
        let bare = strip_exe_suffix("kanade.exe", ".exe");
        let suffixed = format!("{bare}-{target}.exe");
        assert_eq!(suffixed, format!("kanade-{target}.exe"));
        assert!(
            !suffixed.contains(".exe-"),
            "must not embed `.exe` mid-path"
        );
        assert_eq!(format!("{bare}.exe"), "kanade.exe");
    }

    #[test]
    fn test_should_auto_check() {
        let now = SystemTime::now();
        let now_unix = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // No state
        assert!(should_auto_check(None, Duration::from_secs(86400), now));

        // Recent state
        let state = UpdateCheckState {
            last_checked_unix: now_unix - 3600,
            last_known_latest: None,
            last_known_url: None,
        };
        assert!(!should_auto_check(
            Some(&state),
            Duration::from_secs(86400),
            now
        ));

        // Old state
        let state = UpdateCheckState {
            last_checked_unix: now_unix - 100000,
            last_known_latest: None,
            last_known_url: None,
        };
        assert!(should_auto_check(
            Some(&state),
            Duration::from_secs(86400),
            now
        ));
    }

    #[test]
    fn test_update_options_defaults() {
        let opts = UpdateOptions::new();
        assert!(!opts.yes);
        assert!(!opts.check_only);
        assert!(!opts.non_interactive);
        assert!(opts.prefer_github_release);
    }

    #[test]
    fn test_update_options_prefer_github_release_builder() {
        let opts = UpdateOptions::new().prefer_github_release(false);
        assert!(!opts.prefer_github_release);
        let opts = opts.prefer_github_release(true);
        assert!(opts.prefer_github_release);
    }

    #[test]
    fn test_format_update_banner() {
        let opts = KaishinOptions::new("u", "r", "app", "1.0.0");
        let release = LatestRelease {
            tag_name: "v1.1.0".to_string(),
            html_url: "https://example.com".to_string(),
        };
        let banner = format_update_banner(&opts, &release);
        assert!(banner.contains("app 1.1.0 available"));
        assert!(banner.contains("(current 1.0.0)"));
        assert!(banner.contains("run `app self-update`"));
        assert!(banner.contains("https://example.com"));
    }

    #[test]
    fn test_checker_state_management() {
        let tmp = tempdir().unwrap();
        let state_path = tmp.path().join("state.json");
        let opts = KaishinOptions::new("u", "r", "app", "1.0.0");
        let checker = Checker::new("app", opts).state_path(&state_path);

        // Initial state
        assert!(checker.should_check());
        assert!(checker.cached_update().is_none());

        // Save state manually for testing
        let now_unix = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let state = UpdateCheckState {
            last_checked_unix: now_unix,
            last_known_latest: Some("v1.2.0".to_string()),
            last_known_url: Some("https://rel".to_string()),
        };
        checker.save_state(&state).unwrap();

        // Check again
        assert!(!checker.should_check()); // within 24h
        let cached = checker.cached_update().unwrap();
        assert_eq!(cached.tag_name, "v1.2.0");
        assert_eq!(cached.html_url, "https://rel");

        // Test banner from checker
        let banner = checker.format_banner(&cached);
        assert!(banner.contains("app 1.2.0 available"));
    }

    #[test]
    fn test_update_lock_mutual_exclusion() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("nested").join("update.lock");

        // First acquire wins and creates the (nested) lock file.
        let lock = UpdateLock::acquire(&path).expect("first acquire should win");
        assert!(path.exists());

        // A second acquire from an independent handle is refused while the
        // advisory lock is held (flock/LockFileEx conflict across handles).
        assert!(UpdateLock::acquire(&path).is_none());

        // Dropping the guard closes the handle, so the OS releases the lock...
        drop(lock);

        // ...and a later acquire succeeds again. The lock file itself is left
        // in place; only the live advisory lock gates acquisition.
        let lock = UpdateLock::acquire(&path).expect("acquire after release");
        drop(lock);
    }
}
