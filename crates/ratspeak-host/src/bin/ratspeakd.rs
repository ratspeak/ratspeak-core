//! Ratspeak Core host process. Serves one profile (default: the app's data
//! directory) until signalled or stopped by the network app.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use ratspeak_api::Secret;
use ratspeak_common::agreement;
use ratspeak_host::HostLimits;
use ratspeak_host::host::{
    Host, HostOptions, KeyFailure, adoption_failure, is_endpoint_too_long, is_legacy_profile,
    is_newer_schema, is_profile_busy, is_schema_mismatch, key_failure,
};
use ratspeak_host::main_thread::run_beside_main_loop;
use ratspeak_host::recovery::RecoverError;
use ratspeak_host::vault;
use ratspeak_host::vault::profile_key::passcode::PasscodeError;
use zeroize::Zeroizing;

/// Distinct status so a launcher can tell "already running" from a failure.
/// Under `--supervised` the run ends with success instead: a supervisor
/// restarts a host that failed, and a profile another host serves is not a
/// failure, so it would restart this one for as long as the other runs.
const EXIT_PROFILE_BUSY: u8 = 3;
/// A database a newer build wrote. Restarting cannot help either, so a
/// supervised run also ends with success.
const EXIT_SCHEMA_NEWER: u8 = 4;
/// Ratspeak 1.x data, which only `--adopt` (Ratspeak Core, or a terminal app
/// after the person agreed) may update. Nothing was written.
const EXIT_LEGACY_PROFILE: u8 = 5;
/// The one-time update did not finish (no space, or a failed check); the 1.x
/// data is as it was. Restarting does not help until the person acts.
const EXIT_ADOPTION_FAILED: u8 = 6;
/// Started by Ratspeak Core (`--core-agreement`) before its own first-run
/// agreement: no host runs on the network and nothing in the profile is
/// touched until it is accepted. A supervised run ends with success.
const EXIT_SETUP_NEEDED: u8 = 7;
/// Ratspeak Core's launchers while the person has it turned off
/// (`.ratspeak-host.off`): only Turn on clears it. A supervised run ends with
/// success.
const EXIT_TURNED_OFF: u8 = 8;
/// `--offline` on a profile it may not serve: no identity, a PIN or key, a
/// schema not exactly this build's, or Ratspeak Core's agreement not
/// accepted. Nothing was written.
const EXIT_OFFLINE_REFUSED: u8 = 9;
/// An encrypted profile this device has no key for, as after a restored
/// backup: only `--recover` opens it.
const EXIT_KEY_LOST: u8 = 10;
/// Its passcode was not typed since the device started: `--recover` takes it.
const EXIT_PASSCODE_NEEDED: u8 = 11;

/// How long the offline host waits for a messenger before it exits.
const OFFLINE_IDLE: Duration = Duration::from_secs(30);
/// How long a full host waits for an offline one it asked to yield.
const YIELD_WAIT: Duration = Duration::from_secs(5);

/// How this run serves the profile.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Full,
    /// Storage alone while Ratspeak Core is off.
    Offline,
    /// Whether an offline host could serve, printed as JSON; writes nothing.
    Probe,
}

/// Freed memory keeps no secret, whatever code held it.
#[global_allocator]
static ALLOCATOR: ratspeak_common::alloc::ZeroizingAllocator =
    ratspeak_common::alloc::ZeroizingAllocator(std::alloc::System);

fn main() -> ExitCode {
    let mut data_root = None;
    let mut wait = Duration::ZERO;
    let mut supervised = false;
    let mut adopt = false;
    let mut core_agreement = false;
    let mut offline = false;
    let mut probe = false;
    let mut recover = false;
    let mut limits = HostLimits::desktop();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => match args.next() {
                Some(path) => data_root = Some(PathBuf::from(path)),
                None => return print_cli(Cli::Usage),
            },
            "--wait" => match args.next().and_then(|secs| secs.parse().ok()) {
                Some(secs) => wait = Duration::from_secs(secs),
                None => return print_cli(Cli::Usage),
            },
            "--supervised" => supervised = true,
            "--adopt" => adopt = true,
            "--core-agreement" => core_agreement = true,
            "--offline" => offline = true,
            "--probe" => probe = true,
            "--recover" => recover = true,
            // Unlisted: runs a desktop host within the iOS tunnel's limits, to measure it.
            "--limits" => match args.next().as_deref() {
                Some("phone") => limits = HostLimits::phone_extension(),
                Some("desktop") => limits = HostLimits::desktop(),
                _ => return print_cli(Cli::Usage),
            },
            "--version" => return print_cli(Cli::Version),
            _ => return print_cli(Cli::Usage),
        }
    }
    let mode = match (offline, probe) {
        (false, false) => Mode::Full,
        (true, false) => Mode::Offline,
        (true, true) => Mode::Probe,
        (false, true) => return print_cli(Cli::Usage),
    };
    // No adoption and no agreement argument: Ratspeak launches it, not Core.
    if (mode != Mode::Full || recover) && (adopt || core_agreement || supervised)
        || (recover && mode != Mode::Full)
    {
        return print_cli(Cli::Usage);
    }
    ratspeak_host::process::harden();
    #[cfg(windows)]
    ratspeak_host::process::console::install();
    let mut tracing = ratspeak_diagnostics::init("host");
    let data_root = match data_root.map_or_else(ratspeak_ipc::default_data_root, Ok) {
        Ok(root) => root,
        Err(error) => {
            tracing::error!(
                reason = "no_profile_directory",
                kind = ?error.kind(),
                "no profile directory"
            );
            tracing.shutdown();
            return ExitCode::FAILURE;
        }
    };
    if recover {
        tracing.shutdown();
        return print_cli(Cli::Recovered(recover_profile(&data_root)));
    }
    if mode == Mode::Probe {
        tracing.shutdown();
        return print_cli(Cli::Probe(ratspeak_host::offline::probe(
            &data_root,
            core_agreed(),
        )));
    }
    let verdict = (mode == Mode::Offline)
        .then(|| ratspeak_host::offline::probe(&data_root, core_agreed()))
        .filter(|verdict| !verdict.ok);
    if let Some(verdict) = verdict {
        tracing::info!(
            reason = verdict.reason,
            "the offline host cannot serve this profile"
        );
        tracing.shutdown();
        return if verdict.reason == "busy" {
            ExitCode::from(EXIT_PROFILE_BUSY)
        } else {
            ExitCode::from(EXIT_OFFLINE_REFUSED)
        };
    }
    if mode == Mode::Offline {
        limits = HostLimits::offline();
    }
    // Ratspeak Core's launchers: its window's agreement first (a launch agent from before it included).
    if core_agreement
        && !ratspeak_ipc::core_app_dir().is_some_and(|dir| agreement::accepted_in(&dir))
    {
        tracing::warn!(
            reason = "setup_needed",
            "Ratspeak Core's agreement is not accepted; no host runs until it is"
        );
        tracing.shutdown();
        return if supervised {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(EXIT_SETUP_NEEDED)
        };
    }
    // ...and the person's Turn off, which only Turn on clears.
    if core_agreement && ratspeak_ipc::owner::turned_off(&data_root) {
        tracing::info!(
            reason = "turned_off",
            "Ratspeak Core is turned off; no host runs until it is turned on"
        );
        tracing.shutdown();
        return if supervised {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(EXIT_TURNED_OFF)
        };
    }
    // Bluetooth on macOS needs the main thread free to run its callbacks.
    let status = run_beside_main_loop(move || match limits.runtime() {
        Ok(runtime) => runtime.block_on(run(data_root, wait, supervised, adopt, mode, limits)),
        Err(error) => {
            tracing::error!(
                reason = "runtime_not_started",
                kind = ?error.kind(),
                "could not start the async runtime"
            );
            ExitCode::FAILURE
        }
    })
    .unwrap_or_else(|error| {
        tracing::error!(
            reason = "host_thread_not_started",
            kind = ?error.kind(),
            "could not start the host thread"
        );
        ExitCode::FAILURE
    });
    tracing.shutdown();
    #[cfg(windows)]
    ratspeak_host::process::console::stopped();
    status
}

enum Cli {
    Version,
    Usage,
    Probe(ratspeak_host::offline::Probe),
    Recovered(Result<(), Refused>),
    /// No app could reach a host on this profile; logs are often off.
    NoEndpoint,
}

/// The only console output: answers to `--version` and bad arguments, written
/// before any subscriber exists, and a profile no app could reach. Everything
/// else goes through tracing.
fn print_cli(answer: Cli) -> ExitCode {
    match answer {
        Cli::Version => {
            println!("ratspeakd {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Cli::Usage => {
            eprintln!(
                "usage: ratspeakd [--data-dir PATH] [--wait SECS] [--supervised] [--adopt] [--core-agreement] [--version]\n       ratspeakd --offline [--probe] [--data-dir PATH]\n       ratspeakd --recover [--data-dir PATH] < {{\"secret\": ..., \"pin\": ...}} | {{\"passcode\": ...}} | {{\"start_over\": true}}"
            );
            ExitCode::from(2)
        }
        Cli::Probe(probe) => {
            println!("{}", serde_json::to_string(&probe).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Cli::Recovered(result) => {
            let answer = match result {
                Ok(()) => serde_json::json!({ "ok": true }),
                Err(Refused::Recover(error)) => {
                    serde_json::json!({ "ok": false, "reason": error.reason() })
                }
                Err(Refused::Passcode(error)) => serde_json::json!({
                    "ok": false, "reason": error.reason(), "message": error.words(),
                }),
            };
            println!("{answer}");
            ExitCode::SUCCESS
        }
        Cli::NoEndpoint => {
            eprintln!(
                "ratspeakd: the profile folder is too deep for a local socket; use a shorter --data-dir"
            );
            ExitCode::FAILURE
        }
    }
}

/// Why `--recover` did not open the profile.
enum Refused {
    Recover(RecoverError),
    Passcode(PasscodeError),
}

impl From<RecoverError> for Refused {
    fn from(error: RecoverError) -> Self {
        Self::Recover(error)
    }
}

impl From<PasscodeError> for Refused {
    fn from(error: PasscodeError) -> Self {
        Self::Passcode(error)
    }
}

/// Open the profile with what a launcher writes to standard input, never an
/// argument, which other programs could read; or, with no secret there, delete
/// one nothing opens. This program does it, so the keystore item it makes is
/// its own.
fn recover_profile(data_root: &Path) -> Result<(), Refused> {
    #[derive(serde::Deserialize)]
    struct Request {
        #[serde(default)]
        secret: Option<Secret>,
        #[serde(default)]
        pin: Option<Secret>,
        #[serde(default)]
        passcode: Option<Secret>,
        #[serde(default)]
        start_over: bool,
    }
    const MAX_REQUEST_BYTES: usize = 2 * vault::MAX_IDENTITY_IMPORT_BYTES;
    // Sized up front: a grown buffer would leave a copy behind.
    let mut input = Zeroizing::new(Vec::with_capacity(MAX_REQUEST_BYTES + 1));
    std::io::stdin()
        .lock()
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut input)
        .map_err(|_| RecoverError::Failed)?;
    let request: Request = serde_json::from_slice(&input).map_err(|_| RecoverError::NotAKey)?;
    if let Some(passcode) = request.passcode {
        ratspeak_host::recovery::unlock(data_root, passcode.expose())?;
        let _ = ratspeak_ipc::owner::remove_failure(data_root);
        return Ok(());
    }
    match request.secret {
        None if request.start_over => ratspeak_host::recovery::start_over(data_root)?,
        None => return Err(RecoverError::NotAKey.into()),
        Some(secret) => ratspeak_host::recovery::recover(
            data_root,
            secret.expose(),
            request.pin.as_ref().map(Secret::expose),
            ratspeak_host::KeystoreChoice::for_apps(),
        )?,
    }
    let _ = ratspeak_ipc::owner::remove_failure(data_root);
    Ok(())
}

/// `wait` lets a restart hand over: a stopping host still owns the profile
/// for a few seconds, and a busy profile is refused before storage is touched.
async fn run(
    data_root: PathBuf,
    wait: Duration,
    supervised: bool,
    adopt: bool,
    mode: Mode,
    limits: HostLimits,
) -> ExitCode {
    let mut deadline = tokio::time::Instant::now() + wait;
    let mut asked_to_yield: Option<tokio::time::Instant> = None;
    let refused = |code: u8| {
        if supervised {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(code)
        }
    };
    let host = loop {
        let options = HostOptions {
            adopt_legacy: adopt,
            exact_schema: mode == Mode::Offline,
            keystore: ratspeak_host::KeystoreChoice::for_apps(),
            profile: if mode == Mode::Offline {
                ratspeak_host::profile::Profile::Offline
            } else {
                ratspeak_host::profile::Profile::PLATFORM
            },
            ..HostOptions::at(ratspeak_ipc::Endpoint::for_data_root(&data_root))
        };
        match Host::start_with_options(
            data_root.clone(),
            env!("CARGO_PKG_VERSION"),
            limits,
            options,
        )
        .await
        {
            Ok(host) => break host,
            // A full host displaces an offline one: it asks it to yield, again each
            // second while it still holds, and waits for the lock.
            Err(error)
                if is_profile_busy(&error)
                    && mode == Mode::Full
                    && asked_to_yield.is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
                    && offline_host_holds(&data_root) =>
            {
                if asked_to_yield.is_none() {
                    deadline = deadline.max(tokio::time::Instant::now() + YIELD_WAIT);
                }
                asked_to_yield = Some(tokio::time::Instant::now());
                ask_offline_host_to_yield(&data_root).await;
            }
            Err(error) if is_profile_busy(&error) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(error) if is_profile_busy(&error) => {
                tracing::info!("another host already owns this profile");
                return if supervised {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(EXIT_PROFILE_BUSY)
                };
            }
            Err(error) if is_newer_schema(&error) => {
                tracing::error!(
                    reason = "schema_newer",
                    "the profile's database is from a newer Ratspeak Core"
                );
                return refused(EXIT_SCHEMA_NEWER);
            }
            Err(error) if is_legacy_profile(&error) => {
                tracing::error!(
                    reason = "legacy_profile",
                    "Ratspeak 1.x data; start with --adopt to update it"
                );
                return refused(EXIT_LEGACY_PROFILE);
            }
            Err(error) if adoption_failure(&error).is_some() => {
                tracing::error!(
                    reason = "adoption_failed",
                    "the one-time update did not finish; the data is unchanged"
                );
                return refused(EXIT_ADOPTION_FAILED);
            }
            Err(error) if key_failure(&error) == Some(KeyFailure::Lost) => {
                tracing::error!(
                    reason = "key_lost",
                    "this device has no key for the profile; --recover opens it"
                );
                return refused(EXIT_KEY_LOST);
            }
            Err(error) if key_failure(&error) == Some(KeyFailure::PasscodeNeeded) => {
                tracing::info!(
                    reason = "passcode_needed",
                    "the profile waits for its passcode; --recover takes it"
                );
                return refused(EXIT_PASSCODE_NEEDED);
            }
            Err(error) if is_schema_mismatch(&error) => {
                tracing::info!(
                    reason = "schema",
                    "the offline host serves only this build's schema"
                );
                return ExitCode::from(EXIT_OFFLINE_REFUSED);
            }
            Err(error) if is_endpoint_too_long(&error) => {
                tracing::error!(reason = "endpoint_too_long", "host failed to start");
                return print_cli(Cli::NoEndpoint);
            }
            Err(_) => {
                tracing::error!(reason = "start_failed", "host failed to start");
                return ExitCode::FAILURE;
            }
        }
    };
    tracing::info!("host ready");
    tokio::select! {
        _ = interrupted() => {}
        _ = terminated() => {}
        _ = host.server.shutdown_requested() => {}
        _ = messenger_gone(&host), if mode == Mode::Offline => {}
    }
    tracing::info!("host stopping");
    let reason = host.server.shutdown_reason();
    host.stop().await;
    // Turn off and Shut down hold on a computer, as on the phones.
    if reason
        .as_deref()
        .is_some_and(ratspeak_ipc::owner::stop_turns_off)
        && let Err(error) = ratspeak_ipc::owner::mark_turned_off(&data_root)
    {
        tracing::warn!(kind = ?error.kind(), "could not record that Ratspeak Core is off");
    }
    ExitCode::SUCCESS
}

fn core_agreed() -> bool {
    ratspeak_ipc::core_app_dir().is_some_and(|dir| agreement::accepted_in(&dir))
}

/// The profile's holder is a live offline host.
fn offline_host_holds(data_root: &Path) -> bool {
    matches!(
        ratspeak_ipc::owner::holder(data_root),
        Ok(ratspeak_ipc::owner::Holder::Host(record))
            if record.phase == ratspeak_ipc::owner::Phase::Offline
    )
}

/// Ask the offline host to give the profile back, as the CLI (same-user trust).
async fn ask_offline_host_to_yield(data_root: &Path) {
    use ratspeak_ipc_client::HostClient;
    let endpoint = ratspeak_ipc::Endpoint::for_data_root(data_root);
    let asked = tokio::time::timeout(Duration::from_secs(2), async {
        let (client, _incoming) = HostClient::connect(
            &endpoint,
            ratspeak_ipc::ClientKind::Cli,
            env!("CARGO_PKG_VERSION"),
        )
        .await
        .ok()?;
        client
            .shutdown_host(ratspeak_ipc::owner::YIELD_REASON)
            .await
            .ok()
    })
    .await;
    match asked {
        Ok(Some(())) => tracing::info!("asked the offline host to yield"),
        _ => tracing::warn!(
            reason = "yield_unanswered",
            "the offline host did not answer"
        ),
    }
}

/// Resolves once no messenger has been attached for [`OFFLINE_IDLE`], from
/// the start too, so a Ratspeak that crashed keeps nothing alive.
async fn messenger_gone(host: &Host) {
    let mut idle_since = tokio::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if host.server.messengers_attached() > 0 {
            idle_since = tokio::time::Instant::now();
        } else if idle_since.elapsed() >= OFFLINE_IDLE {
            tracing::info!(reason = "no_messenger", "no messenger is attached");
            return;
        }
    }
}

#[cfg(not(windows))]
async fn interrupted() {
    let _ = tokio::signal::ctrl_c().await;
}

/// Ctrl+C, Ctrl+Break, a closed console window or a shutdown.
#[cfg(windows)]
async fn interrupted() {
    ratspeak_host::process::console::stop_requested().await
}

#[cfg(unix)]
async fn terminated() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut signal) => {
            signal.recv().await;
        }
        Err(_) => std::future::pending().await,
    }
}

#[cfg(not(unix))]
async fn terminated() {
    std::future::pending().await
}
