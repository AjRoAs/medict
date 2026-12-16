//! The worker process: the only place the speech engine (transcribe-rs) runs. Owns
//! the model, session and stream, and serves [`Request`]s until the parent
//! closes its stdin.
//!
//! A dedicated thread reads stdin so the parent's writes never block, and
//! the worker exits the moment the parent goes away, even if hung.

use super::protocol::{read_message, write_message, LoadedInfo, Request, Response};
use super::rs_engine::{self, Engine, Stream};
use super::{CPU_ONLY_FLAG, LOG_LEVEL_ENV};
use log::{error, warn, LevelFilter, Log, Metadata, Record};
use std::fs::File;
use std::io::{self, BufReader, Write};
use std::sync::mpsc;
use std::thread;
use transcribe_cpp_types::Backend;
use transcribe_models::lora_train::TrainSample;

/// Prefix on worker log lines so the parent can tell them apart from raw
/// native output (e.g. a `GGML_ASSERT` message right before an abort).
pub(super) const LOG_LINE_PREFIX: &str = "\u{1}";

/// A request as handed from the stdin reader to the main loop.
struct Incoming {
    request: Request,
    pcm: Vec<f32>,
}

pub fn run() -> i32 {
    // The worker owns the per-run engine scratch, so it needs the same glibc
    // tuning as the app (#1792). Before anything allocates.
    crate::memory::init_allocator();
    #[cfg(unix)]
    ignore_app_signals();
    #[cfg(target_os = "linux")]
    set_process_name();
    // Take the real stdout for the protocol before the engine runs, and point
    // stdout at stderr: any stray byte there would corrupt the protocol stream.
    let protocol_out = match take_stdout_for_protocol() {
        Ok(file) => file,
        Err(e) => {
            eprintln!("transcribe worker: failed to claim stdout: {e}");
            return 2;
        }
    };
    init_logger();

    let (requests_tx, requests) = mpsc::channel();
    if let Err(e) = thread::Builder::new()
        .name("transcribe-worker-in".into())
        .spawn(move || read_requests(requests_tx))
    {
        error!("Failed to start the request reader: {}", e);
        return 2;
    }

    let cpu_only = std::env::args_os().any(|arg| arg == CPU_ONLY_FLAG);
    // Enumerating GPU adapters runs driver code: a broken driver crashes or
    // hangs there, before the hello is answered.
    inject_fault("init", !cpu_only);

    let mut output = protocol_out;
    let mut session: Option<(Engine, LoadedInfo)> = None;
    let mut samples: Vec<TrainSample> = Vec::new();

    while let Ok(Incoming { request, pcm }) = requests.recv() {
        let finished_run = matches!(request, Request::Run { .. });
        let response = match request {
            Request::Hello { list_devices } => Response::Hello {
                devices: list_devices.then(|| {
                    inject_fault("list", !cpu_only);
                    rs_engine::devices(cpu_only)
                }),
            },
            Request::Load {
                path,
                backend,
                device,
                lora,
            } => {
                // Free any previous model first to avoid holding two at once.
                session = None;
                inject_fault("load", backend != Backend::Cpu && !cpu_only);
                match rs_engine::load(&path, backend, &device, lora.as_deref(), cpu_only) {
                    Ok(loaded) => {
                        let info = loaded.1.clone();
                        session = Some(loaded);
                        Response::Loaded(info)
                    }
                    Err(e) => Response::Error(e),
                }
            }
            Request::Run { options } => match session.as_mut() {
                Some((engine, info)) => {
                    if inject_fault("run", info.on_gpu) {
                        injected_backend_error()
                    } else {
                        match engine.run(&pcm, &options) {
                            Ok(transcript) => Response::Transcript(transcript),
                            Err(e) => Response::Error(e),
                        }
                    }
                }
                None => not_loaded(),
            },
            Request::StreamBegin { run, stream: _ } => match session.as_mut() {
                Some((engine, info)) => {
                    let on_gpu = info.on_gpu;
                    match engine.stream(&run) {
                        Ok(stream) => {
                            if write_message(&mut output, &Response::Ok, None).is_err() {
                                return 1;
                            }
                            if let Err(e) = serve_stream(stream, &requests, &mut output, on_gpu) {
                                error!("Protocol write failed during stream: {}", e);
                                return 1;
                            }
                            crate::memory::trim_freed_memory();
                            continue;
                        }
                        Err(e) => Response::Error(e),
                    }
                }
                None => not_loaded(),
            },
            Request::Feed | Request::Finalize { .. } | Request::StreamReset => {
                Response::Error("no active stream".to_string())
            }
            Request::LowerPriority => {
                lower_priority();
                Response::Ok
            }
            Request::TrainSample { text, language } => {
                samples.push(TrainSample {
                    audio: pcm,
                    text,
                    language,
                });
                if let Err(e) = write_message(&mut output, &Response::Ok, None) {
                    error!("Protocol write failed: {}", e);
                    return 1;
                }
                continue;
            }
            Request::Train {
                model,
                epochs,
                output: adapter,
            } => {
                session = None;
                inject_fault("train", false);
                let trained = rs_engine::train(
                    &model,
                    &std::mem::take(&mut samples),
                    epochs,
                    &adapter,
                    |done, total| {
                        // A parent that is gone ends this process through the
                        // stdin reader.
                        let _ =
                            write_message(&mut output, &Response::TrainStep { done, total }, None);
                    },
                );
                match trained {
                    Ok(()) => Response::Ok,
                    Err(e) => Response::Error(e),
                }
            }
        };
        if let Err(e) = write_message(&mut output, &response, None) {
            error!("Protocol write failed: {}", e);
            return 1;
        }
        // After the reply, so it never delays the transcript.
        if finished_run {
            drop(pcm);
            crate::memory::trim_freed_memory();
        }
    }
    // Unreachable in practice: the reader exits the process on EOF.
    0
}

/// The stdin reader. Forwards requests to the main loop, and ends the
/// process when the parent closes stdin (unload, quit, or the parent died).
/// Cancels never reach the worker: the parent kills it instead. `_exit`
/// skips C++ static destructors, so a model still alive at that point can't
/// trip ggml-metal's teardown asserts, and the OS reclaims its CPU and GPU
/// memory.
fn read_requests(requests: mpsc::Sender<Incoming>) -> ! {
    let mut input = BufReader::new(io::stdin().lock());
    loop {
        match read_message::<Request>(&mut input) {
            Ok(Some((request, pcm))) => {
                if requests.send(Incoming { request, pcm }).is_err() {
                    exit_now(1);
                }
            }
            Ok(None) => exit_now(0),
            Err(e) => {
                error!("Protocol read failed: {}", e);
                exit_now(1);
            }
        }
    }
}

fn exit_now(code: i32) -> ! {
    let _ = io::stderr().flush();
    // SAFETY: `_exit` only ends the process; nothing runs afterwards.
    unsafe { libc::_exit(code) }
}

/// Serve requests against an active stream until it is finalized or reset.
fn serve_stream(
    mut stream: Stream<'_>,
    requests: &mpsc::Receiver<Incoming>,
    output: &mut impl Write,
    on_gpu: bool,
) -> io::Result<()> {
    while let Ok(Incoming { request, pcm }) = requests.recv() {
        let (response, done) = match request {
            Request::Feed => {
                if inject_fault("feed", on_gpu) {
                    write_message(output, &injected_backend_error(), None)?;
                    continue;
                }
                match stream.feed(&pcm) {
                    Ok((update, text)) => (Response::Fed { update, text }, false),
                    Err(e) => (Response::Error(e), false),
                }
            }
            // The streaming families report no language.
            Request::Finalize { want_language: _ } => {
                if inject_fault("finalize", on_gpu) {
                    write_message(output, &injected_backend_error(), None)?;
                    break;
                }
                match stream.finalize() {
                    Ok((update, text)) => (
                        Response::Finalized {
                            update,
                            text,
                            language: None,
                        },
                        true,
                    ),
                    // Finalize ends the stream even when it fails.
                    Err(e) => (Response::Error(e), true),
                }
            }
            Request::StreamReset => {
                stream.reset();
                (Response::Ok, true)
            }
            _ => (
                Response::Error("a stream is active; finalize or reset it first".to_string()),
                false,
            ),
        };
        write_message(output, &response, None)?;
        if done {
            break;
        }
    }
    Ok(())
}

/// Training takes all cores for minutes or hours: dictation and the user's
/// other applications go first.
fn lower_priority() {
    #[cfg(windows)]
    // SAFETY: the pseudo handle of the current process is always valid.
    let result = unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS,
        };
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS)
    };
    #[cfg(unix)]
    // SAFETY: `nice` only changes this process's scheduling priority.
    let result = match unsafe { libc::nice(10) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    };
    if let Err(e) = result {
        warn!("Could not lower the worker's priority: {}", e);
    }
}

fn not_loaded() -> Response {
    Response::Error("no model loaded".to_string())
}

fn injected_backend_error() -> Response {
    Response::BackendError("injected backend error".to_string())
}

/// Debug-build fault injection for exercising crash/hang recovery:
/// `MEDICT_WORKER_FAULT=<abort|segv|hang|backend>@<init|list|load|run|feed|finalize|train>`
/// (`abort` is what `GGML_ASSERT` ends in, `segv` a real invalid memory write,
/// `backend` a backend error such as a lost device, which returns true so the
/// caller answers with it; only at `run`, `feed` and `finalize`)
/// (`init` is backend registration, before the hello). With `MEDICT_WORKER_FAULT_ONCE=<marker
/// path>` it fires only in the first worker to reach that stage (the marker
/// file records that it fired). With `MEDICT_WORKER_FAULT_GPU_ONLY=1` it fires
/// only on a GPU (backend init and device listing count as GPU work unless
/// the worker is CPU-only), so recovery on CPU can succeed.
#[cfg(debug_assertions)]
fn inject_fault(stage: &str, on_gpu: bool) -> bool {
    let Ok(spec) = std::env::var("MEDICT_WORKER_FAULT") else {
        return false;
    };
    let Some((kind, at)) = spec.split_once('@') else {
        return false;
    };
    if at != stage {
        return false;
    }
    if !on_gpu && std::env::var_os("MEDICT_WORKER_FAULT_GPU_ONLY").is_some() {
        return false;
    }
    if let Some(marker) = std::env::var_os("MEDICT_WORKER_FAULT_ONCE") {
        if std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
            .is_err()
        {
            return false;
        }
    }
    eprintln!("injected fault: {kind} at {stage}");
    match kind {
        "abort" => std::process::abort(),
        // SAFETY: deliberately crash the worker with a real invalid memory
        // write, as a faulting driver does: SIGSEGV on Unix, an access
        // violation on Windows (where raising SIGSEGV only exits with code
        // 3). On Unix, restore the default disposition first so Rust's
        // stack-overflow handler doesn't get involved.
        "segv" => unsafe {
            #[cfg(unix)]
            libc::signal(libc::SIGSEGV, libc::SIG_DFL);
            std::ptr::write_volatile(std::ptr::null_mut::<u32>(), 1);
            false
        },
        "hang" => loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        },
        "backend" => true,
        _ => false,
    }
}

#[cfg(not(debug_assertions))]
fn inject_fault(_stage: &str, _on_gpu: bool) -> bool {
    false
}

/// Logs go to stderr as `\x01LEVEL\ttarget\tmessage` lines; the parent
/// re-logs them at the same level.
struct StderrLogger;

impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        let mut stderr = io::stderr().lock();
        for line in message.lines() {
            let _ = writeln!(
                stderr,
                "{LOG_LINE_PREFIX}{}\t{}\t{}",
                record.level(),
                record.target(),
                line
            );
        }
    }

    fn flush(&self) {
        let _ = io::stderr().flush();
    }
}

fn init_logger() {
    static LOGGER: StderrLogger = StderrLogger;
    let level = std::env::var(LOG_LEVEL_ENV)
        .ok()
        .and_then(|v| v.parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::Info);
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(level);
    }
}

/// SIGUSR2 toggles transcription in the app (and WebKitGTK uses SIGUSR1).
/// Aimed at Medict by name, e.g. the README's `pkill -USR2 -n medict`, one
/// can reach this worker instead, and its default action would kill it.
#[cfg(unix)]
fn ignore_app_signals() {
    // SAFETY: setting a signal's disposition to SIG_IGN has no preconditions.
    unsafe {
        libc::signal(libc::SIGUSR1, libc::SIG_IGN);
        libc::signal(libc::SIGUSR2, libc::SIG_IGN);
    }
}

/// Started from /proc/self/exe, the kernel names this process "exe". Name it
/// as Medict's, but not `medict`: `pkill`/`killall` match names case-sensitively,
/// so `pkill -USR2 -n medict` keeps reaching the app, never this newer process.
#[cfg(target_os = "linux")]
fn set_process_name() {
    // SAFETY: PR_SET_NAME copies a NUL-terminated name of up to 16 bytes.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"Medict-worker".as_ptr());
    }
}

#[cfg(unix)]
fn take_stdout_for_protocol() -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain fd duplication; the new fd is owned by the returned File.
    unsafe {
        let fd = libc::dup(libc::STDOUT_FILENO);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(fd))
    }
}

#[cfg(windows)]
fn take_stdout_for_protocol() -> io::Result<File> {
    use std::os::windows::io::FromRawHandle;
    // Native code writes through the CRT's fd 1, so redirect that one. The
    // protocol uses the OS handle behind a CRT duplicate of the original.
    // SAFETY: CRT fd duplication; the duplicate's handle is owned by the File
    // for the rest of the process.
    unsafe {
        let fd = libc::dup(1);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::dup2(2, 1) < 0 {
            return Err(io::Error::last_os_error());
        }
        let handle = libc::get_osfhandle(fd);
        if handle == -1 {
            return Err(io::Error::last_os_error());
        }
        // Rust's own `print!` writes to the OS standard handle, not the CRT
        // fd: point that at stderr as well, or a stray print in the engine
        // would land in the protocol stream.
        use windows::Win32::System::Console::{
            GetStdHandle, SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        };
        let stderr = GetStdHandle(STD_ERROR_HANDLE).map_err(io::Error::other)?;
        SetStdHandle(STD_OUTPUT_HANDLE, stderr).map_err(io::Error::other)?;
        Ok(File::from_raw_handle(handle as _))
    }
}
