//! Starts and stops the host process. The network app owns the host's
//! lifecycle; the messenger only ever asks for this app.
//!
//! A macOS bundle carries the host as a helper app that launchd or
//! LaunchServices starts, never this process, so the system attributes the
//! host's Bluetooth and microphone use to the helper.
//!
//! On Android the network service runs the host, and on iOS the packet
//! tunnel, so the process launching and supervision here go unused there.
#![cfg_attr(
    any(target_os = "android", target_os = "ios"),
    allow(dead_code, unused_imports)
)]

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ratspeak_ipc_client::api::Secret;
use ratspeak_shell::{Blocked, HostState, Shell, ShellError};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager, State};

use ratspeak_shell::autostart::Autostart;

use crate::login_item;

/// Where a phone runs the host: Android's network service, iOS's packet tunnel.
#[cfg(target_os = "android")]
use ratspeak_shell::android_host as service;
#[cfg(target_os = "ios")]
use ratspeak_shell::ios_host as service;

#[cfg(windows)]
const BINARY: &str = "ratspeakd.exe";
#[cfg(not(windows))]
const BINARY: &str = "ratspeakd";

/// The helper under `Contents/Helpers` (tauri.macos.conf.json).
pub const HELPER_APP: &str = "Ratspeak Core Host.app";

/// `ratspeakd`'s exits that a restart cannot change: bad arguments, a profile
/// another host serves, a database from a newer version, 1.x data, a failed
/// adoption, an agreement not yet accepted.
const USAGE_EXIT: i32 = 2;
const PROFILE_BUSY_EXIT: i32 = 3;
const NEWER_DATABASE_EXIT: i32 = 4;
const LEGACY_PROFILE_EXIT: i32 = 5;
const ADOPTION_FAILED_EXIT: i32 = 6;
const SETUP_NEEDED_EXIT: i32 = 7;
/// The person turned Ratspeak Core off (`.ratspeak-host.off`); only Turn on clears it.
const TURNED_OFF_EXIT: i32 = 8;
/// An encrypted profile this device has no key for; `host_recover` opens it.
const KEY_LOST_EXIT: i32 = 10;
/// Its passcode was not typed since the computer started; `host_unlock` takes it.
const PASSCODE_NEEDED_EXIT: i32 = 11;

/// Ratspeak Core's hosts adopt a Ratspeak 1.x profile; nothing else starts one
/// that may.
pub(crate) const ADOPT_ARG: &str = "--adopt";
/// Ratspeak Core's hosts serve only once its window's agreement is accepted,
/// a launch agent's included.
pub(crate) const CORE_AGREEMENT_ARG: &str = "--core-agreement";

/// Ratspeak Core's own first-run agreement, as its window saved it. Before it,
/// no host runs on the network or adopts a profile.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn agreed(app: &AppHandle) -> bool {
    app.path()
        .app_data_dir()
        .is_ok_and(|dir| ratspeak_common::agreement::accepted_in(&dir))
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn setup_needed() -> ShellError {
    ShellError::new(
        "setup_needed",
        "Agree to Ratspeak Core’s terms in its window first",
    )
}

/// How often a host blocked by a running Ratspeak 1.x looks again.
const RESUME_CHECK: Duration = Duration::from_secs(2);

/// A host this app spawned comes back after a crash, as launchd's agent does
/// on macOS, at most this often within the window.
const RESTART_LIMIT: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(300);

/// Bumped by every stop this app asks for, so a host it stopped stays stopped.
static STOP_REQUESTS: AtomicU64 = AtomicU64::new(0);

/// How long a fresh host waits for a stopping one to release the profile.
pub(crate) const HANDOVER_SECS: &str = "15";
const START_GRACE: Duration = Duration::from_millis(1200);
const STOP_WAIT: Duration = Duration::from_secs(10);
/// launchd's host answers within its wait for the profile plus a start.
const HANDOVER_WAIT: Duration = Duration::from_secs(20);
/// launchd answers a kickstart at once, but never one for a job waiting out a failed spawn.
const KICKSTART_WAIT: Duration = Duration::from_secs(5);
/// How often a start through launchd asks it about the job while the host comes up.
const AGENT_CHECK: Duration = Duration::from_millis(500);
/// launchd's own exit code (EX_CONFIG) for a job it could not spawn: a refused
/// signature or a missing copy. `ratspeakd` never exits with it.
const SPAWN_FAILED_EXIT: i32 = 78;

#[derive(Debug, PartialEq, Eq)]
enum Launch {
    /// launchd's agent (start at login), which serves the default profile.
    /// Its helper is the fallback when launchd has no such job.
    Agent(PathBuf),
    /// LaunchServices opens the helper app.
    Helper(PathBuf),
    /// `RATSPEAK_HOST_BIN`, or the `ratspeakd` beside an unbundled app.
    Binary(PathBuf),
}

fn plan(
    override_bin: Option<PathBuf>,
    helper: Option<PathBuf>,
    agent: bool,
    sibling: Option<PathBuf>,
) -> Result<Launch, ShellError> {
    if let Some(binary) = override_bin {
        return Ok(Launch::Binary(binary));
    }
    if let Some(helper) = helper {
        return Ok(if agent {
            Launch::Agent(helper)
        } else {
            Launch::Helper(helper)
        });
    }
    sibling.map(Launch::Binary).ok_or_else(|| {
        ShellError::new(
            "host_missing",
            "The Ratspeak Core host is not installed beside the app",
        )
    })
}

async fn launch_plan() -> Result<Launch, ShellError> {
    let override_bin = std::env::var_os("RATSPEAK_HOST_BIN")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let helper = bundled_helper();
    let agent = helper.is_some() && login_item::state().await == Autostart::On;
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(BINARY)))
        .filter(|path| path.is_file());
    plan(override_bin, helper, agent, sibling)
}

/// The helper app inside this bundle, when this process runs from one.
pub fn bundled_helper() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let helper = exe.parent()?.parent()?.join("Helpers").join(HELPER_APP);
    helper.is_dir().then_some(helper)
}

/// Launch a bare host binary detached, so it outlives this window and any
/// terminal, and supervise it while this app runs.
fn spawn(binary: &Path, data_root: &Path, app: AppHandle) -> Result<(), ShellError> {
    let stops = STOP_REQUESTS.load(Ordering::SeqCst);
    let child = start_binary(binary, data_root)?;
    let (binary, data_root) = (binary.to_owned(), data_root.to_owned());
    std::thread::spawn(move || supervise(child, &binary, &data_root, &app, stops));
    Ok(())
}

fn start_binary(binary: &Path, data_root: &Path) -> Result<Child, ShellError> {
    let mut command = Command::new(binary);
    command
        .arg("--data-dir")
        .arg(data_root)
        .arg("--wait")
        .arg(HANDOVER_SECS)
        .arg(ADOPT_ARG)
        .arg(CORE_AGREEMENT_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // A console of its own with no window (DETACHED_PROCESS would void
        // this flag), so a console program it starts opens none either.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn().map_err(start_failed)
}

/// Reaps the host whenever it exits, so none is left a zombie, and starts it
/// again after a failure unless this app stopped it since `stops`.
fn supervise(mut child: Child, binary: &Path, data_root: &Path, app: &AppHandle, stops: u64) {
    let mut restarts = Restarts::default();
    loop {
        let Ok(status) = child.wait() else { return };
        // A signal (Unix) leaves no code, which counts as a crash.
        let code = status.code();
        if code == Some(NEWER_DATABASE_EXIT) {
            if let Some(shell) = app.try_state::<Shell>() {
                shell.set_blocked(Some(Blocked::NewerDatabase));
            }
        }
        let stopped = || STOP_REQUESTS.load(Ordering::SeqCst) != stops;
        if !restarts_after(code) || stopped() {
            return;
        }
        let Some(delay) = restarts.next(Instant::now()) else {
            tracing::warn!(?code, "the host keeps failing; not restarting it");
            return;
        };
        tracing::warn!(?code, "the host exited; restarting it");
        std::thread::sleep(delay);
        if stopped() {
            return;
        }
        child = match start_binary(binary, data_root) {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(code = error.code, "could not restart the host");
                return;
            }
        };
        if let Some(shell) = app.try_state::<Shell>() {
            shell.link.reconnect_now();
        }
    }
}

fn restarts_after(code: Option<i32>) -> bool {
    !matches!(
        code,
        Some(
            0 | USAGE_EXIT
                | PROFILE_BUSY_EXIT
                | NEWER_DATABASE_EXIT
                | LEGACY_PROFILE_EXIT
                | ADOPTION_FAILED_EXIT
                | SETUP_NEEDED_EXIT
                | TURNED_OFF_EXIT
                | KEY_LOST_EXIT
                | PASSCODE_NEEDED_EXIT
        )
    )
}

/// Recent restarts, for the limit and the backoff (1 s, doubling).
#[derive(Default)]
struct Restarts(VecDeque<Instant>);

impl Restarts {
    /// The wait before the next restart, or `None` once the limit is spent.
    fn next(&mut self, now: Instant) -> Option<Duration> {
        while self
            .0
            .front()
            .is_some_and(|at| now.duration_since(*at) >= RESTART_WINDOW)
        {
            self.0.pop_front();
        }
        if self.0.len() >= RESTART_LIMIT {
            return None;
        }
        let delay = Duration::from_secs(1 << self.0.len());
        self.0.push_back(now);
        Some(delay)
    }
}

/// Every stop this app asks for: the host it spawned stays stopped.
pub async fn stop(shell: &Shell, reason: &str) -> Result<(), ShellError> {
    STOP_REQUESTS.fetch_add(1, Ordering::SeqCst);
    shell.link.shutdown_host(reason).await.map_err(Into::into)
}

/// `open` arguments for the helper. `-n` starts a new host even while a
/// stopping one still runs; the new one waits for the profile.
fn open_args(helper: &Path, data_root: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-n", "-g", "-j", "-a"].map(OsString::from).into();
    args.push(helper.into());
    for arg in ["--args", "--data-dir"] {
        args.push(arg.into());
    }
    args.push(data_root.into());
    args.push("--wait".into());
    args.push(HANDOVER_SECS.into());
    args.push(ADOPT_ARG.into());
    args.push(CORE_AGREEMENT_ARG.into());
    args
}

async fn open_helper(helper: &Path, data_root: &Path) -> Result<(), ShellError> {
    run(tokio::process::Command::new("/usr/bin/open").args(open_args(helper, data_root))).await
}

/// With `restart`, launchd first stops the running host (SIGTERM, then the
/// agent's ExitTimeOut) and waits for it to exit.
async fn kickstart(restart: bool) -> Result<(), ShellError> {
    let mut command = tokio::process::Command::new("/bin/launchctl");
    command.arg("kickstart").kill_on_drop(true);
    let limit = if restart {
        command.arg("-k");
        HANDOVER_WAIT
    } else {
        KICKSTART_WAIT
    };
    tokio::time::timeout(limit, run(command.arg(login_item::agent_target())))
        .await
        .unwrap_or_else(|_| Err(start_failed("launchd did not answer")))
}

/// The agent's job as `launchctl print` describes it.
#[derive(Debug, PartialEq, Eq)]
enum AgentJob {
    Running,
    /// launchd could not spawn the host and is waiting to try again.
    SpawnFailing,
    /// launchd will start it again after a crash.
    Pending,
    /// The host ran and exited on its own.
    Exited,
    Unknown,
}

fn agent_job(print: &str) -> AgentJob {
    let (mut state, mut exit) = (None, None);
    // Top-level keys only: nested blocks (endpoints, sockets) carry their own `state`.
    for line in print.lines().filter_map(|line| line.strip_prefix('\t')) {
        if let Some(value) = line.strip_prefix("state = ") {
            state = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("last exit code = ") {
            exit = value
                .split(':')
                .next()
                .and_then(|code| code.trim().parse::<i32>().ok());
        }
    }
    match (state, exit) {
        // `xpcproxy`: mid-spawn.
        (Some("running" | "xpcproxy"), _) => AgentJob::Running,
        (Some(_), Some(SPAWN_FAILED_EXIT)) => AgentJob::SpawnFailing,
        (Some("spawn scheduled"), _) => AgentJob::Pending,
        (Some("not running"), _) => AgentJob::Exited,
        _ => AgentJob::Unknown,
    }
}

async fn agent_state() -> AgentJob {
    let print = tokio::process::Command::new("/bin/launchctl")
        .arg("print")
        .arg(login_item::agent_target())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(KICKSTART_WAIT, print).await {
        Ok(Ok(output)) if output.status.success() => {
            agent_job(&String::from_utf8_lossy(&output.stdout))
        }
        _ => AgentJob::Unknown,
    }
}

fn spawn_failing() -> ShellError {
    start_failed("launchd cannot run the host from this copy")
}

/// Waits for launchd's host to answer. Only launchd failing to spawn it is an
/// error: a host that exits on its own or is still starting is no reason for a
/// second one.
async fn agent_comes_up(shell: &Shell) -> Result<(), ShellError> {
    let deadline = Instant::now() + HANDOVER_WAIT;
    while !settles(shell, AGENT_CHECK, ready).await {
        match agent_state().await {
            AgentJob::SpawnFailing => return Err(spawn_failing()),
            AgentJob::Exited => break,
            AgentJob::Running | AgentJob::Pending | AgentJob::Unknown => {}
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    Ok(())
}

/// launchd accepts a kickstart before it spawns, so a host it cannot spawn
/// (exit 78) reads as started, and a later kickstart never returns: ask
/// launchd how the job fares instead.
async fn start_agent(shell: &Shell, restart: bool) -> Result<(), ShellError> {
    match agent_state().await {
        AgentJob::SpawnFailing => return Err(spawn_failing()),
        // No host runs and launchd starts one itself.
        AgentJob::Pending => {}
        _ => kickstart(restart).await?,
    }
    shell.link.reconnect_now();
    agent_comes_up(shell).await
}

async fn run(command: &mut tokio::process::Command) -> Result<(), ShellError> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(start_failed)?;
    if output.status.success() {
        return Ok(());
    }
    Err(start_failed(String::from_utf8_lossy(&output.stderr).trim()))
}

fn start_failed(error: impl std::fmt::Display) -> ShellError {
    ShellError::new(
        "host_start_failed",
        format!("Could not start the host: {error}"),
    )
}

/// `restart` replaces a host launchd runs that never answered.
async fn launch(plan: Launch, shell: &Shell, restart: bool) -> Result<(), ShellError> {
    let data_root = shell.data_root().to_path_buf();
    shell.set_blocked(None);
    match plan {
        Launch::Agent(helper) => match start_agent(shell, restart).await {
            Ok(()) => Ok(()),
            Err(error) => {
                tracing::warn!(
                    code = error.code,
                    "launchd did not start the host; opening the helper"
                );
                open_helper(&helper, &data_root).await
            }
        },
        Launch::Helper(helper) => open_helper(&helper, &data_root).await,
        Launch::Binary(binary) => spawn(&binary, &data_root, shell.app_handle()),
    }
}

fn ok() -> Value {
    json!({ "ok": true })
}

/// Turn on: start a host for this profile unless a full one is already
/// serving it. It clears a Turn off, and an offline host yields to it.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn start(shell: &Shell) -> Result<(), ShellError> {
    if !ready(&shell.link.state()) {
        if !agreed(&shell.app_handle()) {
            return Err(setup_needed());
        }
        turn_on(shell.data_root())?;
        launch(launch_plan().await?, shell, false).await?;
        shell.link.reconnect_now();
    }
    Ok(())
}

/// Only Turn on clears the person's Turn off.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn turn_on(data_root: &Path) -> Result<(), ShellError> {
    ratspeak_shell::core_host::clear_core_turned_off(data_root).map_err(start_failed)
}

/// A start nobody asked for here (a launch, a login, Ratspeak's quiet start)
/// leaves a Turn off as it is.
fn left_off(shell: &Shell) -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return ratspeak_shell::core_host::core_turned_off(shell.data_root());
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = shell;
        false
    }
}

/// iOS: the tunnel's own rule decides (`RatspeakTunnelControl.resume`).
fn resume_tunnel() {
    #[cfg(target_os = "ios")]
    if !service::resume() {
        tracing::warn!(reason = "no_tunnel_control", "the tunnel was not resumed");
    }
}

/// iOS: every time the window comes on screen, not only at launch, the tunnel comes back unless the
/// person turned it off. Core's process often outlives a tunnel iOS ended (memory, a crash, a kill),
/// so opening Core is a return to the foreground, not a launch.
#[cfg(target_os = "ios")]
pub fn resume_on_open(app: &AppHandle) {
    static SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    ratspeak_shell::on_visibility(app, |_, seen| {
        if opened(&SEEN, seen) {
            resume_tunnel();
        }
    });
}

/// True when the window comes on screen after being off it; UIKit reports a return twice
/// (will enter foreground, did become active) and a dismissed prompt once more.
#[cfg(any(target_os = "ios", test))]
fn opened(was_seen: &std::sync::atomic::AtomicBool, seen: bool) -> bool {
    !was_seen.swap(seen, Ordering::SeqCst) && seen
}

/// A user's Start: the network service (the tunnel) clears a Stop and runs a host.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub async fn start(shell: &Shell) -> Result<(), ShellError> {
    if !ready(&shell.link.state()) {
        if !service::start() {
            return Err(ShellError::new(
                "host_unavailable",
                "Ratspeak Core could not start",
            ));
        }
        // On its way: the page stops offering Turn on until the service says otherwise.
        shell.set_blocked(None);
        shell.link.reconnect_now();
    }
    Ok(())
}

/// A full host serves; the offline host, which Ratspeak runs while Core is
/// off, does not count.
fn ready(state: &HostState) -> bool {
    state.is_attached() && !offline(state)
}

/// The offline host serves Ratspeak while Ratspeak Core is off.
pub fn offline(state: &HostState) -> bool {
    matches!(state, HostState::Ready { offline: true, .. })
}

/// Ratspeak Core is off: no host, or only the offline one.
pub fn is_off(state: &HostState) -> bool {
    matches!(state, HostState::Absent) || offline(state)
}

/// True once the link's state passes `test`, within `limit`.
async fn settles(shell: &Shell, limit: Duration, test: impl FnMut(&HostState) -> bool) -> bool {
    let mut state = shell.link.subscribe_state();
    let settled = matches!(
        tokio::time::timeout(limit, state.wait_for(test)).await,
        Ok(Ok(_))
    );
    settled
}

/// Give a running host a moment to answer; true once one has.
pub async fn running(shell: &Shell) -> bool {
    settles(shell, START_GRACE, ready).await
}

/// At launch: start a host unless one answers. On Android the window's
/// activity already asked the network service, which keeps a user's Stop. On
/// iOS the tunnel comes back unless the person turned it off; only a user's
/// Start first adds it (and with it the system's VPN prompt).
pub async fn ensure_running(shell: &Shell) {
    if cfg!(target_os = "android") || left_off(shell) {
        return;
    }
    if cfg!(target_os = "ios") {
        resume_tunnel();
        return;
    }
    if running(shell).await {
        return;
    }
    if let Err(error) = start(shell).await {
        tracing::warn!(code = error.code, "host autostart failed");
    }
}

/// Start at login just came on. launchd has started the agent's host, which
/// waits for this one to release the profile; this returns once it answers,
/// so a switch back off finds it. One that gave up waiting (a supervised host
/// that finds the profile served ends its run) is started again, and one
/// launchd cannot spawn gives way to the helper.
pub async fn hand_over_to_agent(shell: &Shell) {
    if ready(&shell.link.state()) {
        if let Err(error) = stop(shell, "start at login").await {
            tracing::warn!(code = error.code, "could not hand the host over to launchd");
        }
        settles(shell, STOP_WAIT, |state| !ready(state)).await;
    }
    // Turned off, launchd's host leaves the profile alone until Turn on.
    if left_off(shell) {
        return;
    }
    shell.link.reconnect_now();
    if matches!(agent_comes_up(shell).await, Ok(())) && ready(&shell.link.state()) {
        return;
    }
    let Some(helper) = bundled_helper() else {
        return;
    };
    if let Err(error) = launch(Launch::Agent(helper), shell, false).await {
        tracing::warn!(code = error.code, "the host did not start");
        return;
    }
    shell.link.reconnect_now();
    settles(shell, HANDOVER_WAIT, ready).await;
}

/// Start at login just went off and launchd is stopping its host: the helper
/// takes over once that host releases the profile.
pub async fn take_over_from_agent(shell: &Shell) -> Result<(), ShellError> {
    if left_off(shell) {
        return Ok(());
    }
    if let Some(helper) = bundled_helper() {
        open_helper(&helper, shell.data_root()).await?;
        shell.link.reconnect_now();
    }
    Ok(())
}

/// While Ratspeak 1.x holds the profile no host can start (it exits 3, and
/// nothing restarts it); the moment 1.x quits, start one, unless this app was
/// asked to stop it since.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn resume_after_old_app(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut waiting: Option<u64> = None;
        loop {
            let Some(shell) = app.try_state::<Shell>() else {
                tokio::time::sleep(RESUME_CHECK).await;
                continue;
            };
            // Served and not waiting on 1.x: nothing to do until the link changes.
            let mut states = shell.link.subscribe_state();
            if waiting.is_none() && states.borrow_and_update().is_attached() {
                let _ = states.changed().await;
            } else {
                tokio::time::sleep(RESUME_CHECK).await;
            }
            let blocked = shell.blocked();
            let stops = STOP_REQUESTS.load(Ordering::SeqCst);
            match (blocked, waiting) {
                (Some(Blocked::ProfileInUse), None) => waiting = Some(stops),
                (Some(Blocked::ProfileInUse), Some(_)) => {}
                (None, Some(since)) if !ready(&shell.link.state()) => {
                    waiting = None;
                    if since == stops && !left_off(&shell) {
                        if let Err(error) = start(&shell).await {
                            tracing::warn!(
                                code = error.code,
                                "could not start the host after 1.x quit"
                            );
                        }
                    }
                }
                _ => waiting = None,
            }
        }
    });
}

#[tauri::command]
pub async fn host_start(shell: State<'_, Shell>) -> Result<Value, ShellError> {
    // The first Start after this app's agreement: Start at login's default, held until now.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if agreed(&shell.app_handle()) {
        if let Some(marker) = shell
            .app_handle()
            .path()
            .app_data_dir()
            .ok()
            .map(|dir| dir.join(ratspeak_shell::autostart::DEFAULT_MARKER))
            .filter(|marker| !marker.exists())
        {
            crate::login_item::apply_default(&shell, &marker).await;
        }
    }
    start(&shell).await?;
    Ok(ok())
}

/// Stops messaging for every app until the host is started again. A clean
/// exit also keeps launchd from restarting the agent's host.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tauri::command]
pub async fn host_stop(shell: State<'_, Shell>) -> Result<Value, ShellError> {
    stop(&shell, "network app").await?;
    Ok(ok())
}

/// The network service (the tunnel) runs the host on a phone, and only its
/// Stop holds across window and boot starts.
#[cfg(any(target_os = "android", target_os = "ios"))]
#[tauri::command]
pub async fn host_stop(shell: State<'_, Shell>) -> Result<Value, ShellError> {
    service_stop(&shell).await?;
    Ok(ok())
}

#[cfg(any(target_os = "android", target_os = "ios"))]
async fn service_stop(shell: &Shell) -> Result<(), ShellError> {
    STOP_REQUESTS.fetch_add(1, Ordering::SeqCst);
    if !service::stop() {
        return Err(ShellError::new(
            "host_unavailable",
            "Ratspeak Core could not be stopped",
        ));
    }
    settles(shell, STOP_WAIT, |state| !ready(state)).await;
    Ok(())
}

/// Open the encrypted profile this device has no key for with a recovery
/// phrase or an exported identity, then start its host.
#[tauri::command]
pub async fn host_recover(
    shell: State<'_, Shell>,
    secret: Secret,
    pin: Option<Secret>,
) -> Result<Value, ShellError> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    ratspeak_shell::recovery::recover(shell.data_root(), secret, pin).await?;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    ratspeak_shell::recovery::recover(&host_binary().await?, shell.data_root(), secret, pin)
        .await?;
    serve_opened(shell).await
}

/// Open the profile with its passcode, the first time since the device
/// started, then start its host.
#[tauri::command]
pub async fn host_unlock(shell: State<'_, Shell>, passcode: Secret) -> Result<Value, ShellError> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    ratspeak_shell::recovery::unlock(shell.data_root(), passcode).await?;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    ratspeak_shell::recovery::unlock(&host_binary().await?, shell.data_root(), passcode).await?;
    serve_opened(shell).await
}

/// Delete the encrypted profile nothing here opens, then start a host, which
/// begins a new one.
#[tauri::command]
pub async fn host_start_over(shell: State<'_, Shell>) -> Result<Value, ShellError> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    ratspeak_shell::recovery::start_over(shell.data_root()).await?;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    ratspeak_shell::recovery::start_over(&host_binary().await?, shell.data_root()).await?;
    serve_opened(shell).await
}

/// The page stops saying the data is locked at once, not at the next look.
async fn serve_opened(shell: State<'_, Shell>) -> Result<Value, ShellError> {
    let done = host_restart(shell.clone()).await;
    shell.set_blocked(None);
    done
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn host_binary() -> Result<PathBuf, ShellError> {
    Ok(match launch_plan().await? {
        Launch::Agent(helper) | Launch::Helper(helper) => {
            helper.join("Contents/MacOS").join(BINARY)
        }
        Launch::Binary(binary) => binary,
    })
}

/// Whichever host serves stops first, even one launchd did not start, and the
/// new host waits (`--wait`) for it to release the profile.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tauri::command]
pub async fn host_restart(shell: State<'_, Shell>) -> Result<Value, ShellError> {
    if !agreed(&shell.app_handle()) {
        return Err(setup_needed());
    }
    turn_on(shell.data_root())?;
    let plan = launch_plan().await?;
    let attached = ready(&shell.link.state());
    if attached {
        stop(&shell, "restart").await?;
        settles(&shell, STOP_WAIT, |state| !ready(state)).await;
    }
    // A host that stopped cleanly stays down under launchd; one that never
    // answered may be stuck, and `-k` replaces it.
    launch(plan, &shell, !attached).await?;
    shell.link.reconnect_now();
    Ok(ok())
}

/// The network service (the tunnel) stops its host and starts a new one in
/// one run.
#[cfg(any(target_os = "android", target_os = "ios"))]
#[tauri::command]
pub async fn host_restart(shell: State<'_, Shell>) -> Result<Value, ShellError> {
    STOP_REQUESTS.fetch_add(1, Ordering::SeqCst);
    if !service::restart() {
        return Err(ShellError::new(
            "host_unavailable",
            "Ratspeak Core could not restart",
        ));
    }
    shell.link.reconnect_now();
    Ok(ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::{config, macos_config, packaged, platform_config};

    fn path(value: &str) -> Option<PathBuf> {
        Some(PathBuf::from(value))
    }

    #[test]
    fn the_tunnel_resumes_each_time_the_window_comes_on_screen() {
        let seen = std::sync::atomic::AtomicBool::new(false);
        assert!(opened(&seen, true), "the first time on screen");
        assert!(!opened(&seen, true), "the second report of the same return");
        assert!(!opened(&seen, false));
        assert!(opened(&seen, true), "a return from the background");
        assert!(!opened(&seen, true));
    }

    #[test]
    fn a_refused_newer_database_is_ratspeakds_exit() {
        let ratspeakd =
            std::fs::read_to_string(packaged("../crates/ratspeak-host/src/bin/ratspeakd.rs"))
                .unwrap();
        assert!(ratspeakd.contains(&format!(
            "const EXIT_SCHEMA_NEWER: u8 = {NEWER_DATABASE_EXIT};"
        )));
        assert!(ratspeakd.contains(&format!(
            "const EXIT_LEGACY_PROFILE: u8 = {LEGACY_PROFILE_EXIT};"
        )));
        assert!(ratspeakd.contains(&format!(
            "const EXIT_ADOPTION_FAILED: u8 = {ADOPTION_FAILED_EXIT};"
        )));
        assert!(ratspeakd.contains(&format!(
            "const EXIT_SETUP_NEEDED: u8 = {SETUP_NEEDED_EXIT};"
        )));
        assert!(ratspeakd.contains(&format!("const EXIT_TURNED_OFF: u8 = {TURNED_OFF_EXIT};")));
        assert!(ratspeakd.contains(&format!("const EXIT_KEY_LOST: u8 = {KEY_LOST_EXIT};")));
        assert!(ratspeakd.contains(&format!(
            "const EXIT_PASSCODE_NEEDED: u8 = {PASSCODE_NEEDED_EXIT};"
        )));
        assert!(ratspeakd.contains(&format!("\"{ADOPT_ARG}\" => adopt = true")));
        assert!(ratspeakd.contains(&format!(
            "\"{CORE_AGREEMENT_ARG}\" => core_agreement = true"
        )));
    }

    #[test]
    fn a_crashed_host_comes_back_but_not_one_a_restart_cannot_help() {
        for code in [None, Some(1), Some(101), Some(-1_073_741_819)] {
            assert!(restarts_after(code), "{code:?}");
        }
        for code in [
            Some(0),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
            Some(7),
            Some(8),
        ] {
            assert!(!restarts_after(code), "{code:?}");
        }
    }

    fn ready_state(offline: bool) -> HostState {
        HostState::Ready {
            host_version: "1".into(),
            identity: ratspeak_ipc_client::IdentityState {
                locked: false,
                active: None,
            },
            offline,
        }
    }

    /// The offline host serves Ratspeak while Core is off: Core reads it as
    /// off, and Turn on starts a full host, which displaces it.
    #[test]
    fn the_offline_host_is_ratspeak_core_off() {
        assert!(ready(&ready_state(false)));
        assert!(!ready(&ready_state(true)));
        assert!(is_off(&ready_state(true)));
        assert!(is_off(&HostState::Absent));
        assert!(!is_off(&ready_state(false)));
        assert!(!is_off(&HostState::Connecting));
    }

    #[test]
    fn turn_on_clears_a_turn_off() {
        let root = std::env::temp_dir().join(format!("ratspeak-turn-on-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".ratspeak-host.off"), b"").unwrap();
        turn_on(&root).unwrap();
        assert!(!ratspeak_shell::core_host::core_turned_off(&root));
        turn_on(&root).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A launch, a login, Start at login's switch, 1.x quitting and Ratspeak's
    /// quiet start leave a Turn off; only Turn on and Restart clear it, first.
    #[test]
    fn only_turn_on_starts_a_computer_that_was_turned_off() {
        let source = include_str!("host_control.rs");
        let body = |name: &str| {
            let start = source.find(name).unwrap();
            let end = source[start + 1..]
                .find("\n}\n")
                .map_or(source.len(), |end| start + 1 + end);
            &source[start..end]
        };
        for name in [
            "pub async fn ensure_running(",
            "pub async fn take_over_from_agent(",
            "pub fn resume_after_old_app(",
        ] {
            assert!(body(name).contains("left_off("), "{name}");
        }
        let handover = body("pub async fn hand_over_to_agent(");
        assert!(handover.find("left_off(").unwrap() < handover.find("HANDOVER_WAIT").unwrap());
        for name in [
            "/// Turn on: start a host",
            "pub async fn host_restart(shell: State<'_, Shell>) -> Result<Value, ShellError> {\n    if !agreed",
        ] {
            let body = body(name);
            assert!(
                body.find("turn_on(").unwrap() < body.find("launch(").unwrap(),
                "{name}"
            );
        }
    }

    #[test]
    fn restarts_back_off_and_stop_after_five_in_five_minutes() {
        let mut restarts = Restarts::default();
        let start = Instant::now();
        let delays: Vec<u64> = (0..5)
            .map(|second| {
                restarts
                    .next(start + Duration::from_secs(second))
                    .unwrap()
                    .as_secs()
            })
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 16]);
        assert_eq!(restarts.next(start + Duration::from_secs(60)), None);
        // The oldest leaves the window, which allows one more.
        assert_eq!(
            restarts.next(start + RESTART_WINDOW),
            Some(Duration::from_secs(16))
        );
    }

    /// A stop this app asks for keeps the host it spawned stopped.
    #[test]
    fn every_stop_this_app_asks_for_goes_through_stop() {
        let call = concat!(".shutdown", "_host(");
        for (name, source, expected) in [
            ("host_control.rs", include_str!("host_control.rs"), 1),
            ("tray.rs", include_str!("tray.rs"), 0),
            ("login_item.rs", include_str!("login_item.rs"), 0),
            ("lib.rs", include_str!("lib.rs"), 0),
        ] {
            assert_eq!(source.matches(call).count(), expected, "{name}");
        }
        let source = include_str!("host_control.rs");
        let stop = &source[source.find("pub async fn stop(").unwrap()..];
        assert!(stop
            .find("STOP_REQUESTS.fetch_add(1, Ordering::SeqCst);")
            .is_some_and(|bump| bump < stop.find(call).unwrap()));
    }

    #[test]
    fn an_explicit_host_binary_wins() {
        assert_eq!(
            plan(path("/dev/ratspeakd"), path("/H.app"), true, path("/s")).unwrap(),
            Launch::Binary(PathBuf::from("/dev/ratspeakd"))
        );
    }

    #[test]
    fn a_bundle_starts_its_helper_through_launchd_only_while_start_at_login_is_on() {
        assert_eq!(
            plan(None, path("/H.app"), true, path("/s")).unwrap(),
            Launch::Agent(PathBuf::from("/H.app"))
        );
        assert_eq!(
            plan(None, path("/H.app"), false, path("/s")).unwrap(),
            Launch::Helper(PathBuf::from("/H.app"))
        );
    }

    #[test]
    fn an_unbundled_app_spawns_the_binary_beside_it_or_reports_it_missing() {
        assert_eq!(
            plan(None, None, false, path("/target/debug/ratspeakd")).unwrap(),
            Launch::Binary(PathBuf::from("/target/debug/ratspeakd"))
        );
        assert_eq!(
            plan(None, None, false, None).unwrap_err().code,
            "host_missing"
        );
    }

    fn dictionary(path: PathBuf) -> plist::Dictionary {
        plist::Value::from_file(path)
            .unwrap()
            .into_dictionary()
            .unwrap()
    }

    /// Restart stops whichever host serves, even one launchd did not start,
    /// and a handover starts launchd's host again if it gave up waiting.
    #[test]
    fn restart_and_handover_never_leave_launchd_waiting_behind_another_host() {
        let source = include_str!("host_control.rs");
        let restart = &source[source.find("pub async fn host_restart").unwrap()
            ..source.find("\n#[cfg(test)]").unwrap()];
        let stop = restart.find("stop(&shell, \"restart\")").unwrap();
        assert!(stop < restart.find("launch(plan, &shell, !attached)").unwrap());
        let handover = &source[source.find("pub async fn hand_over_to_agent").unwrap()
            ..source.find("pub async fn take_over_from_agent").unwrap()];
        let answered = handover.find("agent_comes_up(shell)").unwrap();
        assert!(
            answered
                < handover
                    .find("launch(Launch::Agent(helper), shell, false)")
                    .unwrap()
        );
    }

    /// `launchctl print gui/<uid>/<label>` as launchd answers it, trimmed.
    fn printed(state: &str, exit: &str) -> String {
        format!(
            "gui/501/org.ratspeak.core.host = {{\n\tactive count = 0\n\ttype = LaunchAgent\n\
             \tstate = {state}\n\n\tprogram = ratspeakd\n\truns = 1\n\
             \tlast exit code = {exit}\n\n\tendpoints = {{\n\t\t\"x\" = {{\n\
             \t\t\tstate = active\n\t\t}}\n\t}}\n}}\n"
        )
    }

    #[test]
    fn launchd_tells_a_host_it_cannot_spawn_from_one_that_ran() {
        assert_eq!(
            agent_job(&printed("running", "(never exited)")),
            AgentJob::Running
        );
        assert_eq!(
            agent_job(&printed("xpcproxy", "78: EX_CONFIG")),
            AgentJob::Running
        );
        // Running again after a refused spawn: the old code is history.
        assert_eq!(
            agent_job(&printed("running", "78: EX_CONFIG")),
            AgentJob::Running
        );
        assert_eq!(
            agent_job(&printed("spawn scheduled", "78: EX_CONFIG")),
            AgentJob::SpawnFailing
        );
        assert_eq!(
            agent_job(&printed("not running", "78: EX_CONFIG")),
            AgentJob::SpawnFailing
        );
        assert_eq!(
            agent_job(&printed("spawn scheduled", "101")),
            AgentJob::Pending
        );
        assert_eq!(agent_job(&printed("not running", "0")), AgentJob::Exited);
        assert_eq!(agent_job(&printed("not running", "3")), AgentJob::Exited);
        assert_eq!(agent_job(""), AgentJob::Unknown);
        assert_eq!(agent_job(&printed("waiting", "0")), AgentJob::Unknown);
        // Only the job's own state counts, never an endpoint's.
        assert_eq!(
            agent_job("\t\tstate = running\n\tlast exit code = 78: EX_CONFIG\n"),
            AgentJob::Unknown
        );
    }

    /// A kickstart either hangs or returns at once; neither proves a host ran.
    #[test]
    fn every_start_through_launchd_is_bounded_and_checked() {
        let source = include_str!("host_control.rs");
        let kick = &source[source.find("async fn kickstart(").unwrap()..];
        let kick = &kick[..kick.find("\n}\n").unwrap()];
        assert!(kick.contains("tokio::time::timeout(") && kick.contains("kill_on_drop(true)"));
        let code = &source[..source.find("\n#[cfg(test)]\nmod tests").unwrap()];
        assert_eq!(
            code.matches("kickstart(").count(),
            2,
            "only start_agent kicks"
        );
        let start = &source[source.find("async fn start_agent(").unwrap()..];
        let start = &start[..start.find("\n}\n").unwrap()];
        assert!(start.find("agent_state()").unwrap() < start.find("kickstart(").unwrap());
        assert!(start.contains("agent_comes_up(shell)"));
    }

    /// Tauri installs each sidecar beside the app with its triple dropped
    /// (NSIS `$INSTDIR`, `/usr/bin`), which is where `launch_plan` looks.
    #[test]
    fn windows_and_linux_install_the_host_beside_the_app() {
        for platform in ["windows", "linux"] {
            let merged = platform_config(platform);
            let sidecars: Vec<&str> = merged["bundle"]["externalBin"]
                .as_array()
                .unwrap()
                .iter()
                .map(|bin| bin.as_str().unwrap())
                .collect();
            assert_eq!(
                sidecars,
                ["binaries/ratspeakd", "binaries/ratspeakctl"],
                "{platform}"
            );
            assert_eq!(
                Path::new(sidecars[0]).file_name(),
                Path::new(BINARY).file_stem()
            );
            let hook = merged["build"]["beforeBuildCommand"].as_str().unwrap();
            let script =
                std::fs::read_to_string(packaged(hook.strip_prefix("bash src-tauri/").unwrap()))
                    .unwrap();
            assert!(
                script.contains("for name in ratspeakd ratspeakctl; do"),
                "{platform}"
            );
            assert!(
                script.contains("\"$tauri_dir/binaries/$name-$triple$suffix\""),
                "{platform}"
            );
        }
    }

    /// Tauri's running-app check covers only the main executable, so the
    /// installer stops the host first, and the app before a forced end.
    #[test]
    fn the_windows_installer_stops_the_host_and_cleans_up_after_itself() {
        let windows = platform_config("windows");
        assert_eq!(windows["bundle"]["targets"], serde_json::json!(["nsis"]));
        let nsis = &windows["bundle"]["windows"]["nsis"];
        assert_eq!(nsis["installMode"], "currentUser");
        let hooks =
            std::fs::read_to_string(packaged(nsis["installerHooks"].as_str().unwrap())).unwrap();
        let stop = &hooks[hooks.find("!macro RATSPEAK_STOP_HOST").unwrap()..];
        let stop = &stop[..stop.find("!macroend").unwrap()];
        // Ratspeak would start the app again mid-install; kills reach only this user's processes.
        let kill = &hooks[hooks.find("!macro RATSPEAK_KILL").unwrap()..];
        assert!(
            kill[..kill.find("!macroend").unwrap()].contains("/FI \"USERNAME eq $RatspeakUser\"")
        );
        let messenger = stop.find("RATSPEAK_KILL \"ratspeak.exe\"").unwrap();
        let clean = stop.find("ratspeakctl.exe\" stop").unwrap();
        let app = stop
            .find("RATSPEAK_KILL \"${MAINBINARYNAME}.exe\"")
            .unwrap();
        let host = stop.find("RATSPEAK_KILL \"ratspeakd.exe\"").unwrap();
        let ctl = stop.find("RATSPEAK_KILL \"ratspeakctl.exe\"").unwrap();
        assert!(messenger < clean && clean < app && app < host && host < ctl);
        for hook in ["NSIS_HOOK_PREINSTALL", "NSIS_HOOK_PREUNINSTALL"] {
            let body = &hooks[hooks.find(&format!("!macro {hook}")).unwrap()..];
            assert!(
                body[..body.find("!macroend").unwrap()].contains("!insertmacro RATSPEAK_STOP_HOST"),
                "{hook}"
            );
        }
        let app_paths = r"App Paths\${MAINBINARYNAME}.exe";
        assert!(hooks.contains(&format!(
            "WriteRegStr SHCTX \"Software\\Microsoft\\Windows\\CurrentVersion\\{app_paths}\" \"\""
        )));
        assert!(hooks.contains(&format!(
            "DeleteRegKey SHCTX \"Software\\Microsoft\\Windows\\CurrentVersion\\{app_paths}\""
        )));
        // Start at login writes its Run value under the product name.
        assert_eq!(windows["productName"], crate::PRODUCT_NAME);
        assert!(hooks.contains(
            r#"DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "${PRODUCTNAME}""#
        ));
    }

    #[test]
    fn the_bundle_carries_the_helper_its_build_script_stages() {
        let macos = macos_config();
        let files = macos["bundle"]["macOS"]["files"].as_object().unwrap();
        let helpers: Vec<&String> = files
            .keys()
            .filter(|path| path.starts_with("Helpers/"))
            .collect();
        assert_eq!(helpers, [&format!("Helpers/{HELPER_APP}")]);
        assert_eq!(
            files[&format!("Helpers/{HELPER_APP}")],
            format!("target/host-helper/{HELPER_APP}")
        );
        // The hook runs from the repository root; the files map resolves here.
        let hook = macos["build"]["beforeBundleCommand"].as_str().unwrap();
        let script =
            std::fs::read_to_string(packaged(hook.strip_prefix("bash src-tauri/").unwrap()))
                .unwrap();
        assert!(script.contains(&format!(
            "out=\"$tauri_dir/target/host-helper/{HELPER_APP}\"\n"
        )));
    }

    #[test]
    fn the_helper_is_an_agent_app_that_asks_for_what_the_host_uses() {
        let info = dictionary(packaged("macos/host-helper/Info.plist"));
        let identifier = config("tauri.conf.json")["identifier"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            info["CFBundleIdentifier"].as_string(),
            Some(format!("{identifier}.host").as_str())
        );
        // The Mac helper's executable, whatever platform reads its plist.
        assert_eq!(info["CFBundleExecutable"].as_string(), Some("ratspeakd"));
        assert_eq!(info["LSUIElement"].as_boolean(), Some(true));
        // SMAppService needs macOS 13; the helper and the app share the floor.
        let floor = &config("tauri.conf.json")["bundle"]["macOS"]["minimumSystemVersion"];
        assert_eq!(floor, "13.0");
        assert_eq!(info["LSMinimumSystemVersion"].as_string(), floor.as_str());
        for key in [
            "NSBluetoothAlwaysUsageDescription",
            "NSLocalNetworkUsageDescription",
            "NSMicrophoneUsageDescription",
        ] {
            let text = info.get(key).and_then(plist::Value::as_string);
            assert!(text.is_some_and(|text| !text.is_empty()), "{key}");
        }
        let entitlements = dictionary(packaged("macos/host-helper/Entitlements.plist"));
        assert_eq!(
            entitlements["com.apple.security.device.audio-input"].as_boolean(),
            Some(true)
        );
    }

    /// The helper as `assemble-host-helper.sh` builds it.
    #[cfg(target_os = "macos")]
    fn assemble() -> (PathBuf, PathBuf) {
        // Tests run in parallel; each assembly gets its own folder.
        static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let run = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let out =
            std::env::temp_dir().join(format!("ratspeak-helper-{}-{run}", std::process::id()));
        let app = out.join(HELPER_APP);
        let assembled = Command::new("bash")
            .arg(packaged("macos/assemble-host-helper.sh"))
            .arg(std::env::current_exe().unwrap())
            .arg(&app)
            .arg("-")
            .output()
            .unwrap();
        assert!(
            assembled.status.success(),
            "{}",
            String::from_utf8_lossy(&assembled.stderr)
        );
        (out, app)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_assembled_helper_is_signed_with_a_hardened_runtime_and_its_entitlements() {
        let (out, app) = assemble();

        let info = dictionary(app.join("Contents/Info.plist"));
        assert_eq!(
            info["CFBundleShortVersionString"].as_string(),
            config("tauri.conf.json")["version"].as_str()
        );
        assert_eq!(
            info["LSMinimumSystemVersion"].as_string(),
            config("tauri.conf.json")["bundle"]["macOS"]["minimumSystemVersion"].as_str()
        );
        assert!(app.join("Contents/Resources/icon.icns").is_file());
        let details = Command::new("codesign")
            .args(["-d", "--verbose=2"])
            .arg(&app)
            .output()
            .unwrap();
        let details = String::from_utf8_lossy(&details.stderr);
        assert!(
            details.contains("Identifier=org.ratspeak.core.host"),
            "{details}"
        );
        assert!(
            details
                .lines()
                .any(|line| line.starts_with("CodeDirectory") && line.contains("runtime")),
            "{details}"
        );
        let entitlements = Command::new("codesign")
            .args(["-d", "--entitlements", "-", "--xml"])
            .arg(&app)
            .output()
            .unwrap();
        let entitlements = plist::Value::from_reader_xml(entitlements.stdout.as_slice()).unwrap();
        assert_eq!(
            entitlements.as_dictionary().unwrap()["com.apple.security.device.audio-input"]
                .as_boolean(),
            Some(true)
        );
        std::fs::remove_dir_all(out).unwrap();
    }

    #[test]
    fn the_helper_opens_as_a_new_instance_with_the_profile_and_a_handover_wait() {
        let args = open_args(
            Path::new("/A.app/Contents/Helpers/H.app"),
            Path::new("/data"),
        );
        let args: Vec<&str> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "-n",
                "-g",
                "-j",
                "-a",
                "/A.app/Contents/Helpers/H.app",
                "--args",
                "--data-dir",
                "/data",
                "--wait",
                "15",
                "--adopt",
                "--core-agreement"
            ]
        );
    }
}
