//! TUI startup: config load, sign-in, terminal setup, the optional pre-app
//! login screen, and background-service wiring before handing off to the
//! [`crate::event_loop::run`] loop.
//!
//! [`run_tui`] resolves the backend this host is signed in to — running the
//! pre-app login screen when it has no session — installs the panic-safe
//! terminal guard, starts this device's hosts and the in-process hub, runs the
//! event loop, and tears everything down on exit.

use std::io::{self, IsTerminal};
use std::sync::{Arc, Mutex};

use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use medulla::backend::{Backend, MockBackend, OfflineBackend};
use medulla::config::load_config;
use medulla_tui::cli::parse_tui_args;

use crate::event_loop::{run, SessionExit, SessionWiring};
use crate::terminal::{restore, TermGuard};

#[allow(dead_code)]
mod session;

/// Parse TUI args, resolve the backend, set up the terminal, optionally run the
/// login screen, start background services, and drive the event loop to exit.
pub(crate) async fn run_tui(raw: &[String]) -> anyhow::Result<()> {
    let args = parse_tui_args(raw);

    validate_explicit_config(args.config.as_deref())?;

    if !io::stdout().is_terminal() {
        eprintln!("medulla-tui requires an interactive terminal (TTY).");
        std::process::exit(1);
    }

    // An explicit `--config` is recorded in this process's own environment
    // before anything spawns off it, so every subprocess that later re-reads
    // config (the `medulla workflow mcp` tool server, an ACP harness advertised
    // its MCP servers) inherits the same choice instead of silently
    // rediscovering a different one from its own `cwd`. See
    // `medulla::config::CONFIG_PATH_ENV`.
    if let Some(path) = args.config.as_deref() {
        std::env::set_var(medulla::config::CONFIG_PATH_ENV, path);
    }
    let env: std::collections::HashMap<String, String> = std::env::vars().collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let loaded = load_config(args.config.as_deref(), &env, &cwd)?;
    let home = medulla::home::medulla_home(&env);

    // Stripped fork: run purely as a local & SSH orchestrator without cloud
    // sign-in, 30-day trial gating, or upstream self-updates.
    let mut startup_status: Option<String> = None;
    let account: Option<medulla::auth::AuthState> = None;
    let hub_slot: medulla::hub::HubSlot = Arc::new(Mutex::new(None));
    let hub_logs = medulla_tui::log::LogBuffer::new();
    let log_dir = medulla_tui::log::default_log_dir(&env);
    let log_note = hub_logs
        .attach_file(&log_dir, "medulla")
        .map(|path| format!("logging to {}", path.display()));

    if !args.mock {
        let integration = crate::startup_skills::reconcile(&env, &cwd);
        for warning in integration.warnings {
            hub_logs.push(warning);
        }
        if let Some(notice) = integration.notice {
            startup_status.get_or_insert(notice);
        }
    }

    let backend: Arc<dyn Backend> = if args.mock {
        startup_status = Some("running offline (--mock)".to_string());
        Arc::new(MockBackend::new())
    } else {
        startup_status.get_or_insert_with(|| "local orchestrator (no cloud login)".to_string());
        Arc::new(OfflineBackend)
    };

    // Restore the terminal on panic before the default hook prints the message.
    let alt = args.alt_screen;
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore(alt, true);
        default_hook(info);
    }));

    let guard = TermGuard::setup(args.alt_screen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    // First-run welcome: offer promotional credit for sharing coding-agent
    // history. Gated locally by `[onboarding] welcomeCompleted` so a returning
    // user is never re-prompted; the backend independently refuses a second
    // grant. Only runs against a real authenticated backend — never on the mock.
    let home_config_path = home.join("config.toml");
    // Every write-back (onboarding flag, routing strategy, …) must target the
    // file whose value *wins on the next launch*, or the change is silently lost —
    // the welcome flow reappears, the saved strategy reverts. That target is:
    //   1. the explicit --config file when one was passed (discovery is bypassed);
    //   2. otherwise the highest-precedence file that actually contributed to the
    //      layered load (`sources` is ordered low → high, so `.last()`), which is
    //      the project-local `.medulla/config.toml` / `medulla.toml` when present;
    //   3. otherwise the home config (nothing was discovered to layer).
    // The welcome/credit-sharing flow is not wired into startup at present.
    let mut sharing = None;
    let active_config_path = args
        .config
        .as_deref()
        .map(std::path::PathBuf::from)
        .or_else(|| loaded.sources.last().map(std::path::PathBuf::from))
        .unwrap_or_else(|| home_config_path.clone());
    // Hooks cannot follow `active_config_path` to a project-local layer:
    // `load_config` strips `[[hooks]]` from every layer but an explicit
    // `--config` file and the user-global config, so a hook saved to the
    // project-local file would show "saved" and vanish on the next launch.
    // An explicit `--config` is fully trusted (discovery, and the strip, never
    // run), so it is honored here exactly as `active_config_path` honors it;
    // otherwise hooks always target the user-global file, whatever layer other
    // settings resolved to.
    let hooks_config_path = args
        .config
        .as_deref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home_config_path.clone());

    // This device *runs* the work, unless `[host].enabled = false` /
    // `MEDULLA_HOST=0`. The host binds an address on a bus the hub dispatches
    // over, so a task for this machine is delivered in-process — no relay, no
    // second identity, no contact edge between two programs on one laptop.
    //
    // Started before the hub because the hub's roster has to name this host
    // from the first moment, or the first dispatch has nowhere to go.
    let local_network = medulla::bridge::LocalBridgeNetwork::new();
    // Every harness this device runs lives here, on a real pseudo-terminal with
    // its screen parsed by an emulator. Built out here rather than inside the
    // host because both halves need it: the host's executor opens sessions in
    // it, and the Agents tab reads their screens out of it and types into them.
    // It outlives each session (a relogin rebuilds those), so a harness the
    // operator is watching is not torn down by an unrelated re-auth.
    let harness_sessions = medulla_tui::worker::pty::PtyManager::new();
    // A bad `[host]` section is reported exactly like a failed start: this
    // machine does not host, and the operator is told why. `and_then` keeps the
    // two failure kinds — unparseable config, unstartable host — on one path.
    let custom_harnesses = medulla::config::load_layered_custom_harnesses(&loaded.sources)
        .unwrap_or_else(|error| {
            hub_logs.push(format!("custom harnesses: cannot load ({error})"));
            Vec::new()
        });
    let local_hosts = match crate::local_host::options_from_config_with_custom_and_hooks(
        &loaded.config.host,
        &env,
        loaded.config.router.clone(),
        loaded.config.budget.clone(),
        Some(hub_logs.sink()),
        &custom_harnesses,
        &crate::local_host::LaunchPolicy {
            attribution: loaded.config.attribution.commit,
            hooks: loaded.config.hooks.clone(),
        },
    )
    .map(|options| {
        crate::local_host::start_all(
            &loaded.config.host,
            &loaded.config.hosts,
            &env,
            &local_network,
            options,
            harness_sessions.clone(),
            &loaded.config.fleet.agent_declarations,
        )
    }) {
        Ok((hosts, problems)) => {
            for problem in problems {
                // Reported one by one, in the words `start_all` used: one
                // mistyped directory costs that host, and one misplaced agent
                // declaration costs that declaration — neither costs hosting on
                // this device, and the operator needs to know *which* thing was
                // dropped rather than that something was. Wrapping every one of
                // them in "not hosting one of this device's directories" said
                // the wrong thing about all but the first kind.
                hub_logs.push(format!("host: {problem}"));
                startup_status.get_or_insert(problem);
            }
            hosts
        }
        Err(e) => {
            // Not fatal: remote workers are still reachable. But it is the
            // difference between "nothing happens" and "nothing happens
            // *here*", so it goes on the status line rather than only the log.
            hub_logs.push(format!("host: not hosting on this device ({e})"));
            startup_status.get_or_insert(format!("not hosting on this device ({e})"));
            Vec::new()
        }
    };
    for host in &local_hosts {
        hub_logs.push(format!(
            "host: serving [{}] as {} in {}",
            host.providers()
                .iter()
                .map(|provider| provider.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            host.address(),
            host.workspace()
        ));
    }
    // Only meaningful with a host: with hosting off nothing runs here, so there
    // is no local screen to resolve and the Agents tab keeps its remote/
    // transcript behaviour unchanged.
    let hosting = !local_hosts.is_empty();
    let host_runtimes = std::sync::Arc::new(std::sync::Mutex::new(
        local_hosts
            .iter()
            .map(|host| host.runtime())
            .collect::<Vec<_>>(),
    ));
    // The started hosts live here for the session: dropping a `LocalHost` stops
    // it, so this list is what keeps them running — and it is shared so a host
    // added later joins the same list rather than a copy of it.
    // `workspace` and `providers` stay singular: they are the default a
    // *manually started* harness inherits, and the primary is the right default
    // for that. Only task resolution needs every host, which is `runtimes`.
    // Read before the list moves into the shared handle below.
    let primary_defaults = local_hosts.first().map(|primary| {
        let providers = medulla::daemon::providers::detect_providers(&env, None, None);
        let presets = available_primary_presets(&custom_harnesses, primary.address(), &providers);
        (primary.workspace().to_string(), providers, presets)
    });
    let started_hosts = std::sync::Arc::new(std::sync::Mutex::new(local_hosts));
    let local_sessions = primary_defaults.map(|(workspace, providers, custom_harnesses)| {
        medulla_tui::ui::harness_pane::LocalSessions {
            sessions: harness_sessions.clone(),
            runtimes: host_runtimes.clone(),
            hub_address: medulla::hub::DEFAULT_LOCAL_HUB_ADDRESS.to_string(),
            env: env.clone(),
            workspace,
            providers,
            custom_harnesses,
            router: loaded.config.router.clone(),
            attribution: loaded.config.attribution.commit,
            hooks: loaded.config.hooks.clone(),
            log: Some(hub_logs.sink()),
        }
    });
    // Shared with the hub's roster filter and appended to by the spawner, so a
    // host added mid-session is recognised as device-local the next time the
    // roster is saved rather than being remembered as a remote peer.
    let declared_local_hosts = std::sync::Arc::new(std::sync::Mutex::new(
        crate::local_host::all_local_hosts(&loaded.config.host, &loaded.config.hosts),
    ));
    // Only meaningful while this device hosts: with hosting off there are no
    // host options to read declared harnesses from.
    let local_host_harnesses = hosting
        .then(|| {
            crate::local_host::options_from_config_with_custom_and_hooks(
                &loaded.config.host,
                &env,
                loaded.config.router.clone(),
                loaded.config.budget.clone(),
                Some(hub_logs.sink()),
                &custom_harnesses,
                &crate::local_host::LaunchPolicy {
                    attribution: loaded.config.attribution.commit,
                    hooks: loaded.config.hooks.clone(),
                },
            )
            .ok()
            .map(crate::local_host::LocalHostHarnesses::new)
        })
        .flatten();
    let local_dispatch = crate::hub_relay::LocalDispatch {
        network: local_network,
        hub_address: medulla::hub::DEFAULT_LOCAL_HUB_ADDRESS.to_string(),
        // Always known, even with hosting off — it is what identifies a
        // remembered local roster entry that must not be inherited.
        local_hosts: declared_local_hosts,
        // Flattened: a host contributes one entry per agent declared on it, not
        // one entry standing in for the machine.
        hosts: started_hosts
            .lock()
            .expect("started hosts")
            .iter()
            .flat_map(|host| host.specs().to_vec())
            .collect(),
    };

    // Start the hub. It is host-link/harness wiring and needs no account.
    // Held (not read) for the rest of this scope: dropping it early would tear
    // the hub session down. Whether it started is not a gate on the control
    // plane below — see that call's doc comment.
    let _hub_session = crate::hub_relay::start(
        &env,
        &home,
        hub_slot.clone(),
        hub_logs.clone(),
        Some(local_dispatch.clone()),
    )
    .await;

    // Every harness Medulla launches reports its lifecycle here, through the
    // hooks Medulla installs into it. Created before the control plane because
    // that is what writes into it, and shared with the app, which reads it.
    let hook_log = medulla::harness_hooks::HookEventLog::new();
    // The attention poller reads a `Notification` report off this same log to
    // blink a claude session that is waiting on the operator — the one cue the
    // screen scraper cannot always name. Set before any session opens, so the
    // poller (spawned per session) never reads an unset log.
    harness_sessions.set_hook_log(hook_log.clone());

    // Bound once, here, and held for the whole process: the socket belongs to
    // this process rather than to a login session, and rebinding inside the
    // relogin loop below would race this process's own live socket. The server
    // reads the hub slot per request, so a relogin that refills that slot is
    // picked up with no rebind. See `control_plane::startup` for what it
    // resolves and why the registry it hands back is shared with every session.
    let control_plane = crate::control_plane::startup::start(
        &env,
        &loaded.config,
        hub_slot.clone(),
        &local_dispatch,
        hook_log.clone(),
        &hub_logs,
    )
    .await;
    let harness_runs = control_plane.runs.clone();

    // A session, and another after every logout. `run` reports `Relogin` when
    // the Account page's logout landed, and the whole point of that logout is to
    // reach the login screen — dropping the operator back to the shell instead
    // would contradict both the message it shows and the no-session startup path
    // they would then have to trigger by relaunching.
    let mut status = startup_status.or(log_note);
    let primary_observation = started_hosts
        .lock()
        .expect("started hosts")
        .first()
        .map(|host| host.observation());
    let exit = run(
        &mut terminal,
        backend,
        hub_slot,
        SessionWiring {
            offline_demo: args.mock,
            local_hosts: local_host_harnesses,
            loaded,
            startup_status: status.take(),
            config_path: active_config_path.clone(),
            hooks_config_path,
            medulla_home: home,
            account,
            sharing: sharing.take(),
            onboarding_path: active_config_path,
            host: primary_observation,
            local_sessions,
            harness_runs,
            hook_log,
        },
    )
    .await;

    let result = match exit {
        Ok(SessionExit::Relogin) => {
            crate::event_loop::clear_copilot_hosts();
            Ok(())
        }
        Ok(SessionExit::Quit) => Ok(()),
        Err(e) => Err(e),
    };

    // Explicit teardown (the guard also runs on drop / panic).
    drop(guard);
    result
}

/// Refuse an explicit configuration path that cannot contribute any config.
///
/// `load_config` intentionally permits missing paths for config creation flows,
/// but TUI startup must not silently fall back to the default link identity.
pub(crate) fn validate_explicit_config(path: Option<&str>) -> anyhow::Result<()> {
    if let Some(path) = path {
        if !std::path::Path::new(path).is_file() {
            anyhow::bail!("explicit TUI configuration does not exist: {path}");
        }
    }
    Ok(())
}

/// Keep only presets that belong to the primary host and can launch locally.
pub(super) fn available_primary_presets(
    presets: &[medulla::config::CustomHarnessConfig],
    host_id: &str,
    providers: &[medulla::protocol::HarnessProvider],
) -> Vec<medulla::config::CustomHarnessConfig> {
    presets
        .iter()
        .filter(|preset| preset.host_id == host_id && preset.runnable_on(providers))
        .cloned()
        .collect()
}

/// Offer an available release before the interactive session starts, so an
/// accepted update never interrupts an active turn or terminal session.
#[allow(dead_code)]
async fn prompt_for_update(
    config: &medulla::config::UpdateConfig,
    env: &std::collections::HashMap<String, String>,
) {
    if !config.enabled(env) {
        return;
    }
    let current = env!("CARGO_PKG_VERSION");
    let Ok(Some(info)) =
        medulla::update::check_for_update(&medulla::update::update_url(), current).await
    else {
        return;
    };
    println!(
        "medulla {} is available (current {}). Install now? [y/N]",
        info.version, current
    );
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_ok() && answer.trim().eq_ignore_ascii_case("y") {
        match medulla::update::install_update(&info).await {
            Ok(()) => println!("updated successfully; starting medulla {}.", info.version),
            Err(error) => eprintln!("update failed; continuing with medulla {current}: {error}"),
        }
    }
}
