// SPDX-License-Identifier: GPL-3.0-only
#[macro_use]
extern crate tracing;

mod a11y;
mod comp;
mod notifications;
mod service;
#[cfg(feature = "systemd")]
mod systemd;

use color_eyre::Result;
use color_eyre::eyre::WrapErr;
use launch_pad::ProcessManager;
use launch_pad::process::Process;
use service::SessionRequest;
use std::borrow::Cow;
use std::env;
use std::os::fd::AsRawFd;
use std::sync::Arc;
#[cfg(any(feature = "autostart", feature = "systemd"))]
use std::{path::Path, sync::OnceLock};
#[cfg(feature = "systemd")]
use systemd::{get_systemd_env, spawn_scope};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::{Mutex, oneshot};
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::metadata::LevelFilter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};
#[cfg(feature = "autostart")]
use {
	std::collections::HashSet,
	std::path::PathBuf,
	std::process::{Command, Stdio},
};

use crate::notifications::{
	DAEMON_NOTIFICATIONS_FD, PANEL_NOTIFICATIONS_FD, notifications_process,
};
#[cfg(feature = "autostart")]
const AUTOSTART_DIR: &str = "autostart";
#[cfg(feature = "autostart")]
const ENVIRONMENT_NAME: &str = "WMDE";

// WMDE: the notification daemon and the panel are started as a pair, and each restarts the
// other; their names are spans and executables at once.
const NOTIFICATIONS: &str = "wmde-notifications";
const PANEL: &str = "wmde-panel";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
	if let Some(arg) = env::args().nth(1)
		&& (arg == "--version" || arg == "-V")
	{
		println!("wmde-session {}", env!("CARGO_PKG_VERSION"));
		return Ok(());
	}

	color_eyre::install().wrap_err("failed to install color_eyre error handler")?;

	let trace = tracing_subscriber::registry();
	let env_filter = EnvFilter::builder()
		.with_default_directive(LevelFilter::INFO.into())
		.from_env_lossy();

	#[cfg(feature = "systemd")]
	if let Ok(journald) = tracing_journald::layer() {
		trace
			.with(journald)
			.with(env_filter)
			.try_init()
			.wrap_err("failed to initialize logger")?;
	} else {
		trace
			.with(fmt::layer())
			.with(env_filter)
			.try_init()
			.wrap_err("failed to initialize logger")?;
		warn!("failed to connect to journald")
	}

	#[cfg(not(feature = "systemd"))]
	trace
		.with(fmt::layer())
		.with(env_filter)
		.try_init()
		.wrap_err("failed to initialize logger")?;

	log_panics::init();

	let (session_tx, mut session_rx) = tokio::sync::mpsc::channel(10);
	let session_tx_clone = session_tx.clone();
	let _conn = zbus::connection::Builder::session()
		.name("fun.wmde.Session")
		.serve_at("/fun/wmde/Session", service::SessionService { session_tx })
		.build()
		.await?;

	loop {
		match start(session_tx_clone.clone(), &mut session_rx).await {
			Ok(Status::Exited) => {
				info!("Exited cleanly");
				break;
			}
			Ok(Status::Restarted) => {
				info!("Restarting");
			}
			// WMDE: what fails here is session setup (the compositor, the settings or
			// notifications daemon, signal handlers), and a retry fails the same way at
			// once, in a loop with no end. Ending the session hands the screen back to
			// the login manager instead.
			Err(error) => {
				error!("Exiting after error: {:?}", error);
				return Err(error);
			}
		};
		// Drain the session channel.
		while session_rx.try_recv().is_ok() {}
	}
	Ok(())
}

#[derive(Debug)]
pub enum Status {
	Restarted,
	Exited,
}

async fn start(
	session_tx: Sender<SessionRequest>,
	session_rx: &mut Receiver<SessionRequest>,
) -> Result<Status> {
	info!("Starting wmde-session");

	let mut args = env::args().skip(1);
	let (executable, args) = (
		args.next().unwrap_or_else(|| String::from("wmde-comp")),
		args.collect::<Vec<_>>(),
	);

	let process_manager = ProcessManager::new().await;
	_ = process_manager.set_max_restarts(usize::MAX).await;
	_ = process_manager
		.set_restart_mode(launch_pad::RestartMode::ExponentialBackoff(
			Duration::from_millis(10),
		))
		.await;
	let token = CancellationToken::new();
	let (env_tx, env_rx) = oneshot::channel();

	#[cfg(feature = "systemd")]
	let systemd_env = if *is_systemd_used() {
		get_systemd_env().await
	} else {
		Vec::new()
	};
	#[cfg(not(feature = "systemd"))]
	let systemd_env = Vec::new();
	let compositor_handle = comp::run_compositor(
		&process_manager,
		executable.clone(),
		args,
		systemd_env.clone(),
		token.child_token(),
		env_tx,
		session_tx,
	)
	.wrap_err("failed to start compositor")?;

	let mut env_vars = env_rx
		.await
		.wrap_err("failed to receive environmental variables from wmde-comp")?
		.into_iter()
		.collect::<Vec<_>>();
	info!("got environmental variables from wmde-comp: {:?}", env_vars);

	// now that wmde-comp is ready, set XDG_SESSION_TYPE=wayland for new processes
	env_vars.extend(
		systemd_env
			.into_iter()
			.chain([("XDG_SESSION_TYPE".to_string(), "wayland".to_string())]),
	);
	#[cfg(feature = "systemd")]
	systemd::set_systemd_environment("XDG_SESSION_TYPE", "wayland").await;

	// expose the session version
	env_vars.push((
		"COSMIC_VERSION".to_string(),
		env!("CARGO_PKG_VERSION").to_string(),
	));
	#[cfg(feature = "systemd")]
	systemd::set_systemd_environment("COSMIC_VERSION", env!("CARGO_PKG_VERSION")).await;

	#[cfg(feature = "logind")]
	let _inhibit_fd = match zbus::Connection::system().await {
		Ok(connection) => match cosmic_login1_zbus::manager::ManagerProxy::new(&connection).await {
			Ok(proxy) => match proxy
				.inhibit(
					cosmic_login1_zbus::manager::InhibitType::HandlePowerKey,
					"WMDE Session",
					"Show confirmation dialog.",
					"block",
				)
				.await
			{
				Ok(fd) => Some(fd),
				Err(err) => {
					error!("Failed to inhibit power key {err:?}");
					None
				}
			},
			Err(err) => {
				error!("Failed to connect to logind manager {err:?}");
				None
			}
		},
		Err(err) => {
			error!("Failed to connect to system dbus {err:?}");
			None
		}
	};

	let stdout_span = info_span!(parent: None, "wmde-settings-daemon");
	let stderr_span = stdout_span.clone();
	let (settings_exit_tx, settings_exit_rx) = oneshot::channel();
	let settings_exit_tx = Arc::new(std::sync::Mutex::new(Some(settings_exit_tx)));
	let settings_daemon = process_manager
		.start(
			Process::new()
				.with_executable("wmde-settings-daemon")
				.with_env(env_vars.iter().cloned())
				.with_on_stdout(move |_, _, line| {
					let stdout_span = stdout_span.clone();
					async move {
						info!("{}", line);
					}
					.instrument(stdout_span)
				})
				.with_on_stderr(move |_, _, line| {
					let stderr_span = stderr_span.clone();
					async move {
						warn!("{}", line);
					}
					.instrument(stderr_span)
				})
				.with_on_exit(move |_, _, _, will_restart| {
					if !will_restart
						&& let Some(tx) = settings_exit_tx
							.lock()
							.unwrap_or_else(|e| e.into_inner())
							.take()
					{
						_ = tx.send(());
					}
					async {}
				}),
		)
		.await
		.wrap_err("failed to start settings daemon")?;

	// notifying the user service manager that we've reached the
	// graphical-session.target, which should only happen after:
	// - wmde-comp is ready
	// - we've set any related variables
	// - wmde-settings-daemon is ready
	#[cfg(feature = "systemd")]
	systemd::start_systemd_target().await;
	// Always stop the target when the process exits or panics.
	#[cfg(feature = "systemd")]
	scopeguard::defer! {
		systemd::stop_systemd_target();
	}

	// start a11y if configured
	tokio::spawn(a11y::start_a11y(env_vars.clone(), process_manager.clone()));

	let (panel_notifications_fd, daemon_notifications_fd) =
		notifications::create_socket().wrap_err("failed to create notification socket")?;

	let mut daemon_env_vars = env_vars.clone();
	daemon_env_vars.push((
		DAEMON_NOTIFICATIONS_FD.to_string(),
		daemon_notifications_fd.as_raw_fd().to_string(),
	));
	let mut panel_env_vars = env_vars.clone();
	panel_env_vars.push((
		PANEL_NOTIFICATIONS_FD.to_string(),
		panel_notifications_fd.as_raw_fd().to_string(),
	));

	let panel_key = Arc::new(Mutex::new(None));
	let notif_key = Arc::new(Mutex::new(None));

	let notifications_span = info_span!(parent: None, NOTIFICATIONS);
	let panel_span = info_span!(parent: None, PANEL);

	let mut guard = notif_key.lock().await;
	*guard = Some(
		process_manager
			.start(notifications_process(
				notifications_span.clone(),
				NOTIFICATIONS,
				notif_key.clone(),
				daemon_env_vars.clone(),
				daemon_notifications_fd,
				panel_span.clone(),
				PANEL,
				panel_key.clone(),
				panel_env_vars.clone(),
			))
			.await
			.wrap_err("failed to start notifications daemon")?,
	);
	drop(guard);

	let mut guard = panel_key.lock().await;
	*guard = Some(
		process_manager
			.start(notifications_process(
				panel_span,
				PANEL,
				panel_key.clone(),
				panel_env_vars,
				panel_notifications_fd,
				notifications_span,
				NOTIFICATIONS,
				notif_key,
				daemon_env_vars,
			))
			.await
			.wrap_err("failed to start panel")?,
	);
	drop(guard);

	let span = info_span!(parent: None, "wmde-osd");
	start_component("wmde-osd", span, &process_manager, &env_vars).await;

	let span = info_span!(parent: None, "wmde-bg");
	start_component("wmde-bg", span, &process_manager, &env_vars).await;

	// The SCREEN LOCKER, not the greeter: the same wmde-greeter binary picks its role by
	// comparing the current user against the greeter's system account, so started from here
	// it comes up as the ext-session-lock client and waits for logind's Lock signal (which is
	// what `loginctl lock-session` in system_actions.ron sends). It has to be a child of this
	// process - wmde-greeter's logind handler looks up the session by its PARENT pid, so a
	// systemd unit would find no session.
	let span = info_span!(parent: None, "wmde-greeter");
	start_component("wmde-greeter", span, &process_manager, &env_vars).await;

	// WMDE: ensure the standard XDG user dirs (Desktop, Documents, ...) exist before the
	// files applet starts. It renders the desktop layer on ~/Desktop but does not create
	// the folder, and the /etc/xdg/autostart xdg-user-dirs entry only runs in the autostart
	// pass further below - so on a fresh account the applet would come up with no ~/Desktop
	// and thus no desktop layer. Run xdg-user-dirs-update first; it writes
	// ~/.config/user-dirs.dirs and creates the matching folders (the same file the applet
	// reads via dirs::desktop_dir()), and is a no-op once they exist.
	match tokio::process::Command::new("xdg-user-dirs-update")
		.envs(env_vars.iter().cloned())
		.status()
		.await
	{
		Ok(status) if status.success() => {}
		Ok(status) => warn!("xdg-user-dirs-update exited with {}", status),
		Err(err) => warn!(
			"failed to run xdg-user-dirs-update (is xdg-user-dirs installed?): {}",
			err
		),
	}

	let span = info_span!(parent: None, "wmde-files-applet");
	start_component("wmde-files-applet", span, &process_manager, &env_vars).await;

	// Started from here, not as a unit: its `loginctl lock-session` finds the session through
	// the XDG_SESSION_ID that children of this process inherit.
	let span = info_span!(parent: None, "wmde-idle");
	start_component("wmde-idle", span, &process_manager, &env_vars).await;

	#[cfg(feature = "autostart")]
	if !*is_systemd_used() {
		info!("looking for autostart folders");
		let mut directories_to_scan = Vec::new();

		// we start by taking user specific directories, so that we can
		// deduplicate and ensure user overrides are respected

		// user specific directories
		if let Some(user_config_dir) = dirs::config_dir() {
			directories_to_scan.push(user_config_dir.join(AUTOSTART_DIR));
		}

		// system-wide directories
		if let Some(xdg_config_dirs) = env::var_os("XDG_CONFIG_DIRS") {
			// Lossy conversion so a non-UTF8 XDG_CONFIG_DIRS degrades instead of
			// aborting session startup.
			let xdg_config_dirs = xdg_config_dirs.to_string_lossy().into_owned();
			let dir_list = xdg_config_dirs.split(":");

			for dir in dir_list {
				directories_to_scan.push(PathBuf::from(dir).join(AUTOSTART_DIR));
			}
		} else {
			directories_to_scan.push(PathBuf::from("/etc/xdg/").join(AUTOSTART_DIR));
		}

		info!("found autostart folders: {:?}", directories_to_scan);

		let mut dedupe = HashSet::new();

		let iter = freedesktop_desktop_entry::Iter::new(directories_to_scan.into_iter());
		let autostart_env = env_vars.clone();
		for entry in iter.entries::<&str>(None) {
			// we've already tried to execute this!
			if dedupe.contains(&entry.appid) {
				continue;
			}

			// skip if we have an OnlyShowIn entry that doesn't include WMDE
			if let Some(only_show_in) = entry.only_show_in()
				&& !only_show_in.contains(&ENVIRONMENT_NAME)
			{
				continue;
			}

			// ... OR we have a NotShowIn entry that includes WMDE
			if let Some(not_show_in) = entry.not_show_in()
				&& not_show_in.contains(&ENVIRONMENT_NAME)
			{
				continue;
			}

			info!(
				"trying to start appid {} ({})",
				entry.appid,
				entry.path.display()
			);

			if let Some(exec_raw) = entry.exec() {
				let mut exec_words = exec_raw.split(" ");

				if let Some(program_name) = exec_words.next() {
					// filter out any placeholder args, since we might not be
					// able to deal with them
					let filtered_args = exec_words
						.filter(|s| !s.starts_with("%"))
						.collect::<Vec<_>>();

					// escape them
					let escaped_args = shell_words::split(&filtered_args.join(" "));
					if let Ok(args) = escaped_args {
						info!("trying to start {} {}", program_name, args.join(" "));

						let mut command = Command::new(program_name);
						command.args(args);

						// add relevant envs
						for (k, v) in &autostart_env {
							command.env(k, v);
						}

						// detach stdin/out/err (should we?)
						let child = command
							.stdin(Stdio::null())
							.stdout(Stdio::null())
							.stderr(Stdio::null())
							.spawn();

						if let Ok(child) = child {
							info!(
								"successfully started program {} {}",
								entry.appid,
								child.id()
							);
							dedupe.insert(entry.appid);
						} else {
							info!("could not start program {}", entry.appid);
						}
					} else {
						let why = escaped_args.unwrap_err();
						error!(?why, "could not parse arguments");
					}
				}
			}
		}
		info!("started {} programs", dedupe.len());
	}

	let mut sigterm = signal(SignalKind::terminate()).wrap_err("failed to bind SIGTERM handler")?;
	let mut sigint = signal(SignalKind::interrupt()).wrap_err("failed to bind SIGINT handler")?;
	let mut status = Status::Exited;
	let session_dbus_rx_next = session_rx.recv();
	tokio::select! {
		res = session_dbus_rx_next => {
			match res {
				Some(service::SessionRequest::Exit) => {
					info!("EXITING: session exited by request");
				}
				Some(service::SessionRequest::Restart) => {
					info!("RESTARTING: session restarted by request");
					status = Status::Restarted;
				}
				None => {
					warn!("exit channel dropped session");
				}
			}
		},
		_ = sigterm.recv() => {
			info!("EXITING: received SIGTERM request to terminate");
		},
		_ = sigint.recv() => {
			info!("EXITING: received SIGINT request to terminate");
		}
	}

	compositor_handle.abort();
	token.cancel();
	if let Err(err) = process_manager.stop_process(settings_daemon).await {
		tracing::error!(?err, "Failed to gracefully stop settings daemon.");
	} else {
		match tokio::time::timeout(Duration::from_secs(1), settings_exit_rx).await {
			Ok(Ok(_)) => {}
			_ => {
				tracing::error!("Settings daemon process did not respond to the request to stop.");
			}
		};
	};

	tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	Ok(status)
}

async fn start_component(
	cmd: impl Into<Cow<'static, str>>,
	span: tracing::Span,
	process_manager: &ProcessManager,
	env_vars: &[(String, String)],
) {
	let stdout_span = span.clone();
	let stderr_span = span.clone();
	let stderr_span_clone = stderr_span.clone();
	let cmd = cmd.into();
	let cmd_clone = cmd.clone();

	if let Err(err) = process_manager
		.start(
			Process::new()
				.with_executable(cmd.clone())
				.with_env(env_vars.iter().cloned())
				.with_on_stdout(move |_, _, line| {
					let stdout_span = stdout_span.clone();
					async move {
						info!("{}", line);
					}
					.instrument(stdout_span)
				})
				.with_on_stderr(move |_, _, line| {
					let stderr_span = stderr_span.clone();
					async move {
						warn!("{}", line);
					}
					.instrument(stderr_span)
				})
				.with_on_start(move |pman, pkey, _will_restart| async move {
					#[cfg(feature = "systemd")]
					if *is_systemd_used()
						&& let Ok((innr_cmd, Some(pid))) = pman.get_exe_and_pid(pkey).await
						&& let Err(err) = spawn_scope(innr_cmd.clone(), vec![pid]).await
					{
						warn!(
							"Failed to spawn scope for {}. Creating transient unit failed with {}",
							innr_cmd, err
						);
					};
				})
				.with_on_exit(move |mut _pman, _key, err_code, _will_restart| {
					if let Some(err) = err_code {
						error!("{cmd_clone} exited with error {}", err.to_string());
					}
					async {}
				}),
		)
		.await
	{
		let _enter = stderr_span_clone.enter();
		error!("failed to start {}: {}", cmd, err);
	}
}

/// Determine if systemd is used as the init system. This should work on all
/// linux distributions.
#[cfg(any(feature = "autostart", feature = "systemd"))]
fn is_systemd_used() -> &'static bool {
	static IS_SYSTEMD_USED: OnceLock<bool> = OnceLock::new();
	IS_SYSTEMD_USED.get_or_init(|| Path::new("/run/systemd/system").exists())
}
