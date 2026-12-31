// No console window in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! `medict`: the desktop app. Starts the core and the dictation-device
//! monitor, wires them to the tray, and runs the Slint event loop.

mod device_usage;
mod format_ui;
mod glass;
mod jobs;
mod markdown;
mod notepad;
mod overlay;
mod overlay_native;
mod permissions;
mod prompts_ui;
mod settings_bridge;
mod settings_ui;
mod single_instance;
mod spelling;
mod tray;
mod update_ui;
mod wiring;
mod wizard;
mod wizard_ui;

slint::include_modules!();

use anyhow::{Context, Result};
use clap::Parser;
use log::{error, info, warn};
use medict_core::{
    engine, Core, CoreConfig, DictationInput, InputSource, MainThread, Notice, NoticeCode, Paths,
};
use medict_devices::{load_profiles, DeviceMonitor};
use single_instance::{CliCommand, Instance};
use slint::ComponentHandle;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// Name of the single-instance local socket.
const INSTANCE_NAME: &str = "com.ajroas.medict";

#[derive(Parser, Debug, Clone, Default)]
#[command(name = "medict", about = "medict - dictation to text", version)]
struct Cli {
    /// Toggle dictation on/off (sent to the running instance, or starts
    /// recording once medict has launched)
    #[arg(long)]
    toggle_transcription: bool,

    /// Cancel the current dictation (sent to the running instance; does
    /// nothing if medict isn't running yet)
    #[arg(long)]
    cancel: bool,

    /// Start without showing the settings window
    #[arg(long)]
    start_hidden: bool,

    /// Verbose (trace) logging
    #[arg(long)]
    debug: bool,

    /// Wait 3 seconds for you to click into a text field, then print what
    /// medict can do with it (anchoring, focus hop, notepad) and exit.
    /// Runs on its own, even while medict is running
    #[arg(long)]
    inspect_target: bool,
}

impl Cli {
    /// What a second launch forwards to the running instance.
    fn command(&self) -> CliCommand {
        if self.toggle_transcription {
            CliCommand::Toggle
        } else if self.cancel {
            CliCommand::Cancel
        } else {
            CliCommand::ShowSettings
        }
    }
}

fn main() {
    // The transcription worker is this same executable: answer it before
    // anything else (no logging, CLI or single instance).
    if engine::is_worker_invocation() {
        std::process::exit(engine::run_worker());
    }

    // Avoid overlay/capture Vulkan layer crashes (Handy #2049). The worker
    // inherits this from the app's environment.
    #[cfg(windows)]
    if std::env::var_os("VK_LOADER_LAYERS_DISABLE").is_none()
        && std::env::var_os("MEDICT_KEEP_VULKAN_IMPLICIT_LAYERS").is_none()
    {
        std::env::set_var("VK_LOADER_LAYERS_DISABLE", "~implicit~");
    }

    let cli = Cli::parse();
    // A one-off diagnostic: never forwarded to the running instance.
    if cli.inspect_target {
        std::process::exit(inspect_target(cli.debug));
    }

    // A debug run with its own data dir must not talk to the real instance.
    let instance_name = if cfg!(debug_assertions) && std::env::var_os("MEDICT_DATA_DIR").is_some() {
        format!("{INSTANCE_NAME}.dev")
    } else {
        INSTANCE_NAME.to_string()
    };
    let commands = match single_instance::acquire(&instance_name) {
        Ok(Instance::Primary(rx)) => Some(rx),
        Ok(Instance::Secondary(other)) => {
            let code = match other.send(cli.command()) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("medict: could not reach the running instance: {e}");
                    1
                }
            };
            std::process::exit(code);
        }
        Err(e) => {
            eprintln!("medict: single-instance socket unavailable ({e}); running without it");
            None
        }
    };
    // No other instance took the command: medict isn't running, so there is
    // nothing to cancel, and `--cancel` must not start it.
    if matches!(cli.command(), CliCommand::Cancel) {
        std::process::exit(0);
    }

    let paths = match Paths::for_app() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("medict: {e:#}");
            std::process::exit(1);
        }
    };
    let _logger = init_logging(&paths.logs_dir, cli.debug);
    // Windows was shut down without quitting medict: the update waits since.
    if install_update(&paths, true) {
        std::process::exit(0);
    }
    info!(
        "medict {} starting (resources: {})",
        env!("CARGO_PKG_VERSION"),
        paths.resources_dir.display()
    );

    if let Err(e) = run(cli, paths.clone(), commands) {
        error!("medict failed: {e:#}");
        std::process::exit(1);
    }
    // Last, because the installer replaces medict; and not when Windows is
    // shutting down, which would cut it short.
    if QUIT.load(Ordering::SeqCst) {
        install_update(&paths, update_ui::RESTART.load(Ordering::SeqCst));
    }
    // Threads that never end on their own (HID readers, the socket
    // listener) must not keep the process alive.
    std::process::exit(0);
}

/// The user asked to quit.
static QUIT: AtomicBool = AtomicBool::new(false);

/// Runs the installer that was waiting, if any.
fn install_update(paths: &Paths, restart: bool) -> bool {
    medict_core::update::install(paths, restart).unwrap_or_else(|e| {
        warn!("Update not installed: {e:#}");
        false
    })
}

/// File log in `logs_dir` (rotated at 5 MB, 5 files kept), plus stderr in
/// debug builds. `RUST_LOG` overrides the level.
fn init_logging(logs_dir: &Path, debug: bool) -> Option<flexi_logger::LoggerHandle> {
    use flexi_logger::{Cleanup, Criterion, Duplicate, FileSpec, Logger, Naming};
    let ours = if debug {
        "trace"
    } else if cfg!(debug_assertions) {
        "debug"
    } else {
        "info"
    };
    let spec = format!("warn, medict={ours}, medict_core={ours}, medict_devices={ours}");
    let logger = Logger::try_with_env_or_str(spec)
        .ok()?
        .log_to_file(FileSpec::default().directory(logs_dir).basename("medict"))
        .format_for_files(flexi_logger::detailed_format)
        .format_for_stderr(flexi_logger::detailed_format)
        .rotate(
            Criterion::Size(5 * 1024 * 1024),
            Naming::Numbers,
            Cleanup::KeepLogFiles(5),
        )
        .append()
        .duplicate_to_stderr(if cfg!(debug_assertions) {
            Duplicate::All
        } else {
            Duplicate::None
        });
    match logger.start() {
        Ok(handle) => Some(handle),
        Err(e) => {
            eprintln!("medict: logging unavailable: {e}");
            None
        }
    }
}

/// `--inspect-target`: waits for the user to focus a field, prints the
/// diagnosis to stdout and the log. Returns the exit code.
fn inspect_target(debug: bool) -> i32 {
    #[cfg(windows)]
    // SAFETY: attaching to the parent's console (a release build has none
    // of its own) has no preconditions; failure just means no console.
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(
            windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
        );
    }
    let _logger = Paths::for_app()
        .ok()
        .and_then(|p| init_logging(&p.logs_dir, debug));
    for left in (1..=3).rev() {
        println!("Click into the text field to inspect... {left}");
        std::thread::sleep(Duration::from_secs(1));
    }
    match medict_core::target::focus::FocusReader::new().diagnose() {
        Ok(d) => {
            println!("{d}");
            info!("Target diagnosis:\n{d}");
            0
        }
        Err(e) => {
            println!("Could not inspect the focused field: {e}");
            warn!("Target diagnosis failed: {e}");
            1
        }
    }
}

static MAIN_THREAD: OnceLock<ThreadId> = OnceLock::new();

/// The core's main-thread executor: the Slint event loop.
struct SlintMainThread;

impl MainThread for SlintMainThread {
    fn run(&self, f: Box<dyn FnOnce() + Send>) {
        if let Err(e) = slint::invoke_from_event_loop(f) {
            warn!("Main-thread call dropped: {e}");
        }
    }

    fn is_current(&self) -> bool {
        MAIN_THREAD.get() == Some(&std::thread::current().id())
    }
}

/// The UI language: the OS locale when it is English, Spanish otherwise.
fn ui_language() -> &'static str {
    let locale = sys_locale::get_locale().unwrap_or_default();
    // Debug builds only: see the other translation without changing the OS.
    #[cfg(debug_assertions)]
    let locale = std::env::var("MEDICT_LANG").unwrap_or(locale);
    let base = locale
        .split(['-', '_', '@'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if base == "en" {
        "en"
    } else {
        "es"
    }
}

fn run(
    cli: Cli,
    paths: Paths,
    commands: Option<std::sync::mpsc::Receiver<CliCommand>>,
) -> Result<()> {
    let _ = MAIN_THREAD.set(std::thread::current().id());

    // Creating the first component initialises the Slint backend, which
    // `invoke_from_event_loop` (used by the core) needs.
    // The overlay needs its window created unfocused (see `overlay_native`),
    // and the software renderer: with the OpenGL one its transparent window
    // comes out opaque black wherever the pill isn't drawn (Windows).
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(overlay_native::window_attributes)
        .select()
        .context("selecting the winit backend")?;
    let tray = Tray::new().context("creating the tray")?;
    let language = ui_language();
    if let Err(e) = slint::select_bundled_translation(language) {
        warn!("UI language {language:?} unavailable: {e:?}");
    }
    let settings_window = SettingsWindow::new().context("creating the settings window")?;
    let wizard_window = WizardWindow::new().context("creating the wizard window")?;
    let notepad_window = NotepadWindow::new().context("creating the notepad window")?;
    let prompts_window = PromptsWindow::new().context("creating the vocabulary window")?;
    let format_window = FormatWindow::new().context("creating the text format window")?;
    glass::install(&settings_window);
    glass::install(&wizard_window);
    glass::install(&notepad_window);
    glass::install(&prompts_window);
    glass::install(&format_window);
    let update_window = overlay_native::creating_unfocused(UpdateWindow::new)
        .context("creating the update window")?;
    glass::install(&update_window);
    let overlay =
        overlay_native::creating_overlay(Overlay::new).context("creating the overlay window")?;
    let input = overlay_native::creating_overlay(OverlayInput::new)
        .context("creating the microphone controls")?;

    let (core, core_events) = Core::start(CoreConfig {
        paths: paths.clone(),
        main_thread: Arc::new(SlintMainThread),
        gpu_allowed: true,
    })?;
    let core = Arc::new(core);
    glass::set_dark(core.settings().dark_mode);
    let overlay = overlay::install(overlay, input, tray.as_weak(), Arc::downgrade(&core));

    let devices_dir = paths.data_dir.join("devices");
    let (profiles, bad_profiles) = load_profiles(&devices_dir);
    for (path, err) in bad_profiles {
        warn!("Ignoring device profile {}: {err}", path.display());
        core.notice(
            Notice::new(NoticeCode::InvalidConfig)
                .with_detail(format!("{}: {err}", path.display())),
        );
    }
    info!(
        "Device monitor started ({} profiles; user profiles from {})",
        profiles.len(),
        devices_dir.display()
    );
    let diagnostic = Arc::new(AtomicBool::new(false));
    let (monitor, device_events) = DeviceMonitor::start(profiles, Arc::clone(&diagnostic));
    let monitor = Arc::new(monitor);
    let wizard = wizard_ui::install(&wizard_window, Arc::downgrade(&core));
    let notepad = notepad_window.as_weak();
    notepad::install(notepad_window, Arc::downgrade(&core), &paths.data_dir);
    core.on_notepad_shortcut(notepad::toggle);
    prompts_ui::install(prompts_window, Arc::downgrade(&core));
    format_ui::install(format_window, Arc::downgrade(&core));
    update_ui::install(
        update_window,
        Arc::downgrade(&core),
        tray.as_weak(),
        language,
    );
    let settings = settings_ui::install(
        &settings_window,
        Arc::downgrade(&core),
        Arc::downgrade(&monitor),
        diagnostic,
    );

    // Tray: initial contents, then the menu's callbacks.
    tray::apply(&tray, &tray::TrayModel::default());
    tray::apply_profiles(&tray, &core.profiles(), &core.active_profile());
    {
        let core = Arc::downgrade(&core);
        tray.on_toggle_dictation(move || {
            if let Some(core) = core.upgrade() {
                core.input(DictationInput::Toggle(InputSource::Tray));
            }
        });
    }
    {
        let core = Arc::downgrade(&core);
        tray.on_select_profile(move |id| {
            if let Some(core) = core.upgrade() {
                if let Err(e) = core.set_active_profile(&id) {
                    warn!("Selecting profile {id}: {e:#}");
                }
            }
        });
    }
    {
        let core = Arc::downgrade(&core);
        tray.on_select_mode(move |mode| {
            if let Some(core) = core.upgrade() {
                if let Err(e) = core.set_mode(&mode) {
                    warn!("Changing the mode: {e:#}");
                }
            }
        });
    }
    {
        let window = settings_window.as_weak();
        let settings = Arc::clone(&settings);
        tray.on_open_settings(move || show_settings(&window, &settings));
    }
    if let Some(notepad) = notepad.upgrade() {
        let tray = tray.as_weak();
        notepad.on_open_settings(move || {
            if let Some(tray) = tray.upgrade() {
                tray.invoke_open_settings();
            }
        });
    }
    tray.on_open_notepad(notepad::toggle);
    {
        let core = Arc::downgrade(&core);
        tray.on_anchor_field(move || {
            let core = core.clone();
            // The menu has the focus now: give the user time to click the field.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                if let Some(core) = core.upgrade() {
                    core.anchor_focused();
                }
            });
        });
    }
    {
        let core = Arc::downgrade(&core);
        tray.on_release_anchor(move || {
            if let Some(core) = core.upgrade() {
                core.input(DictationInput::ReleaseAnchor(InputSource::Tray));
            }
        });
    }
    {
        let core = Arc::downgrade(&core);
        tray.on_toggle_active(move || {
            if let Some(core) = core.upgrade() {
                core.set_enabled(!core.enabled());
            }
        });
    }
    let core_slot = Arc::new(Mutex::new(Some(Arc::clone(&core))));
    {
        let slot = Arc::clone(&core_slot);
        let monitor = Arc::downgrade(&monitor);
        tray.on_quit(move || {
            info!("Quit requested");
            QUIT.store(true, Ordering::SeqCst);
            let core = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            let monitor = monitor.clone();
            std::thread::spawn(move || {
                // First, so the light goes out at once and stays out.
                if let Some(monitor) = monitor.upgrade() {
                    monitor.stop();
                }
                if let Some(core) = core {
                    shutdown_core(core);
                }
                let _ = slint::quit_event_loop();
            });
        });
    }

    // Show standby even when no dictation event has arrived yet.
    overlay.event(&medict_core::CoreEvent::EnabledChanged(core.enabled()));
    wiring::run(
        Arc::downgrade(&core),
        core_events,
        Arc::downgrade(&monitor),
        device_events,
        tray.as_weak(),
        overlay,
        (Arc::clone(&settings), Arc::clone(&wizard)),
    );

    if let Some(commands) = commands {
        let core = Arc::downgrade(&core);
        let window = settings_window.as_weak();
        let settings = Arc::clone(&settings);
        std::thread::Builder::new()
            .name("cli-commands".into())
            .spawn(move || {
                for cmd in commands {
                    info!("Command from another launch: {cmd:?}");
                    let Some(core) = core.upgrade() else { break };
                    match cmd {
                        CliCommand::Toggle => core.input(DictationInput::Toggle(InputSource::Cli)),
                        CliCommand::Cancel => core.input(DictationInput::Cancel(InputSource::Cli)),
                        CliCommand::ShowSettings => {
                            let (window, settings) = (window.clone(), Arc::clone(&settings));
                            let _ = slint::invoke_from_event_loop(move || {
                                show_settings(&window, &settings)
                            });
                        }
                    }
                }
            })
            .context("starting the command thread")?;
    }

    if cli.toggle_transcription {
        core.input(DictationInput::Toggle(InputSource::Cli));
    }
    if wizard_ui::needed(&core) {
        // First run (or no model yet): the wizard instead of the settings.
        // Closing it early leaves the app in the tray; it opens again at the
        // next launch while no model is selected.
        info!("No model selected: showing the first-run wizard");
        wizard_ui::show(&wizard);
    } else if !(cli.start_hidden || core.settings().start_hidden) {
        show_settings(&settings_window.as_weak(), &settings);
    }
    tray.show()?;
    info!("Tray created; entering the event loop");
    drop(core);

    // A tray app: keep running with no window open until Quit.
    slint::run_event_loop_until_quit()?;

    // The loop can end without the Quit item (e.g. the OS ending the
    // session): shut the core down here then.
    monitor.stop();
    let leftover = core_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(core) = leftover {
        shutdown_core(core);
    }
    info!("medict stopped");
    Ok(())
}

fn show_settings(window: &slint::Weak<SettingsWindow>, settings: &settings_ui::Handle) {
    if let Some(w) = window.upgrade() {
        settings_ui::on_show(settings);
        if let Err(e) = w.show() {
            warn!("Showing the settings window: {e}");
        }
    }
}

/// `Core::shutdown` needs the only reference; the wiring threads hold weak
/// ones that they upgrade only briefly.
fn shutdown_core(mut core: Arc<Core>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match Arc::try_unwrap(core) {
            Ok(core) => {
                core.shutdown();
                return;
            }
            Err(shared) if Instant::now() < deadline => {
                core = shared;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(shared) => {
                warn!("Core still in use at exit; skipping its shutdown");
                // The process ends without Core::shutdown: stop any dictation
                // and give the system audio back now, or a mute applied for
                // the recording would outlive the app.
                shared.input(DictationInput::Cancel(InputSource::Cli));
                shared.release_audio();
                return;
            }
        }
    }
}
