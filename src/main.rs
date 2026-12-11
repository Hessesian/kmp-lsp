#![warn(unreachable_pub)]

#[cfg(all(not(target_os = "windows"), not(target_os = "android")))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
mod backend;
mod cli;
mod detail_text;
mod features;
mod gradle_cache;
mod indexer;
mod inlay_hints;
mod jar_extract;
mod language;
mod node_ext;
mod parser;
mod path_util;
mod queries;
mod resolver;
mod rg;
mod semantic_tokens;
mod sidecar;
#[cfg(test)]
#[path = "sidecar_ipc_tests.rs"]
mod sidecar_ipc_tests;
mod stdlib;
mod stdlib_tail;
mod str_ext;
mod task_runner;
mod text_utils;
mod types;
mod util;
mod workspace;
mod workspace_json;

pub(crate) use str_ext::StrExt;
pub(crate) use types::Language;

use std::sync::Arc;

use tokio::sync::mpsc;
use tower_lsp::{LspService, Server};

/// Stack size for every thread that can run analysis.
///
/// Resolution and CST traversal recurse with the shape of the user's code, so
/// stack use scales with nesting rather than staying flat. The platform
/// default is 8 MiB on Linux and 1 MiB on Windows, which is not enough for
/// generated or machine-written files; rust-analyzer settles on the same
/// 16 MiB for the same reason.
///
/// This is a safety net, not a licence to recurse without bound: it raises the
/// depth at which a walker dies, it does not make an unbounded one safe. The
/// depth caps and cycle guards still carry that.
const ANALYSIS_STACK_SIZE: usize = 16 * 1024 * 1024;

fn main() {
    install_panic_hook();

    // A thread's stack size is fixed when it is created, so the OS main
    // thread's cannot be raised — and `block_on` below drives request
    // handlers on whichever thread calls it. Hand the whole server to a
    // thread we do control.
    let server_thread = match std::thread::Builder::new()
        .name("kmp-lsp".to_owned())
        .stack_size(ANALYSIS_STACK_SIZE)
        .spawn(run_server)
    {
        Ok(handle) => handle,
        Err(err) => {
            eprintln!("kmp-lsp: failed to spawn the server thread: {err}");
            std::process::exit(102);
        }
    };
    match server_thread.join() {
        Ok(()) => {}
        // Panicking past `run_server`'s own `catch_unwind` means the runtime
        // itself failed to start; the hook has already reported it.
        Err(_) => std::process::exit(101),
    }
}

fn run_server() {
    // Build custom tokio runtime — scale workers to available cores.
    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_count)
        .max_blocking_threads(512)
        // Covers both the async workers and the `spawn_blocking` pool: tokio
        // launches its core workers through the same blocking-pool path, and
        // that is where indexing and diagnostics actually run.
        .thread_stack_size(ANALYSIS_STACK_SIZE)
        .enable_all()
        .build()
        .unwrap();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(async_main())
    }));

    match result {
        Ok(()) => {
            // Let runtime drop naturally so in-flight tasks (e.g. cache writes) can finish.
            drop(runtime);
        }
        Err(_) => {
            // Panic hook already printed the crash report to stderr.
            // Exit 101 (Rust's default panic exit) signals to editors that
            // the server crashed and should be restarted.
            std::process::exit(101);
        }
    }
}

// Thread-local flag: when true, the panic hook suppresses the crash report
// because the panic will be caught by `panic_safe`.
std::thread_local! {
    pub(crate) static PANIC_CAUGHT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        // If this panic is being caught by panic_safe, just log briefly.
        if PANIC_CAUGHT.with(|c| c.get()) {
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                *s
            } else {
                "panic"
            };
            let location = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_else(|| "unknown".to_owned());
            eprintln!("[kmp-lsp] caught panic in handler: {payload} at {location}");
            return;
        }

        // Fatal panic — full crash report.
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_owned()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic".to_owned()
        };

        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_owned());

        let backtrace = std::backtrace::Backtrace::force_capture();

        eprintln!("\n╔══════════════════════════════════════════╗");
        eprintln!("║  kmp-lsp CRASH REPORT                 ║");
        eprintln!("╠══════════════════════════════════════════╣");
        eprintln!("║ panic: {payload}");
        eprintln!("║ location: {location}");
        eprintln!("╠══════════════════════════════════════════╣");
        eprintln!("║ backtrace:");
        for line in backtrace.to_string().lines().take(30) {
            eprintln!("║   {line}");
        }
        eprintln!("╚══════════════════════════════════════════╝");
        eprintln!("The server will exit. Your editor should restart it automatically.");
    }));
}

fn make_backend(client: tower_lsp::Client) -> backend::Backend {
    let indexer = Arc::new(indexer::Indexer::new());
    let (event_tx, event_rx) = mpsc::channel(64);
    let progress_reporter = Arc::new(backend::LspProgressReporter::new());
    progress_reporter.register_client(client.clone());
    let actor = workspace::Actor::new(
        Arc::clone(&indexer),
        progress_reporter,
        event_rx,
        Some(client.clone()),
    );
    tokio::spawn(actor.run());
    backend::Backend::new(client, indexer, event_tx)
}

/// Session state shared by every connection a singleton holder process
/// serves (its own stdio client plus the shared TCP endpoint): one
/// `Indexer`, one workspace actor, and one progress reporter broadcasting
/// to every registered connection client (each connection's client waits
/// on the indexing token for its own initialize). Per-connection
/// `Backend`s still publish diagnostics/completions through their own
/// client.
struct SharedSessionState {
    indexer: Arc<indexer::Indexer>,
    event_tx: mpsc::Sender<workspace::Event>,
    progress_reporter: Arc<backend::LspProgressReporter>,
}

fn create_shared_session_state(client: tower_lsp::Client) -> Arc<SharedSessionState> {
    let indexer = Arc::new(indexer::Indexer::new());
    let (event_tx, event_rx) = mpsc::channel(64);
    let progress_reporter = Arc::new(backend::LspProgressReporter::new());
    let actor = workspace::Actor::new(
        Arc::clone(&indexer),
        Arc::clone(&progress_reporter),
        event_rx,
        Some(client),
    );
    tokio::spawn(actor.run());
    Arc::new(SharedSessionState {
        indexer,
        event_tx,
        progress_reporter,
    })
}

fn backend_on_shared_session_state(
    shared_state: &SharedSessionState,
    client: tower_lsp::Client,
) -> backend::Backend {
    shared_state
        .progress_reporter
        .register_client(client.clone());
    backend::Backend::new(
        client,
        Arc::clone(&shared_state.indexer),
        shared_state.event_tx.clone(),
    )
}

/// `LspService::new` factory over a lazily-created shared session: the
/// first connection creates the session state, later connections reuse it.
fn shared_backend_factory(
    shared_cell: Arc<std::sync::OnceLock<Arc<SharedSessionState>>>,
) -> impl Fn(tower_lsp::Client) -> backend::Backend {
    move |client| {
        let shared_state = shared_cell.get_or_init(|| create_shared_session_state(client.clone()));
        backend_on_shared_session_state(shared_state, client)
    }
}

/// Serve the holder's shared TCP endpoint: one relayed client at a time
/// (a second simultaneous client is refused and falls back to a
/// standalone stdio session of its own).
fn spawn_shared_endpoint(
    listener: tokio::net::TcpListener,
    shared_cell: Arc<std::sync::OnceLock<Arc<SharedSessionState>>>,
) {
    tokio::spawn(async move {
        let client_busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    log::warn!("instance_lock: shared endpoint accept failed: {error}");
                    break;
                }
            };
            if client_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
                log::warn!("instance_lock: shared endpoint busy — refusing second client {peer}");
                drop(stream);
                continue;
            }
            let busy_flag = Arc::clone(&client_busy);
            let backend_factory = shared_backend_factory(Arc::clone(&shared_cell));
            tokio::spawn(async move {
                let (reader, writer) = tokio::io::split(stream);
                let (service, socket) = LspService::new(backend_factory);
                Server::new(reader, writer, socket).serve(service).await;
                busy_flag.store(false, std::sync::atomic::Ordering::SeqCst);
            });
        }
    });
}

/// Initialise logging.
///
/// If `KMP_LSP_LOG_FILE` is set, or `/tmp/kmp-lsp.log` exists, log at
/// DEBUG level to that file (useful for diagnosing editors that capture stderr).
/// Otherwise log at INFO level to stderr (stdout must stay clean for LSP JSON-RPC).
fn init_logging() {
    use std::io::Write;
    let log_path = std::env::var("KMP_LSP_LOG_FILE").ok().or_else(|| {
        let p = "/tmp/kmp-lsp.log";
        std::path::Path::new(p).exists().then(|| p.to_owned())
    });
    if let Some(path) = log_path {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        if let Some(f) = file {
            let boxed: Box<dyn Write + Send> = Box::new(f);
            env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug"))
                .target(env_logger::Target::Pipe(boxed))
                .init();
            return;
        }
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .init();
}

async fn async_main() {
    init_logging();

    // CLI subcommands: find, refs, hover, index
    match cli::CliArgs::parse() {
        Ok(Some(args)) => {
            cli::run(args).await;
            return;
        }
        Ok(None) => {} // LSP mode
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!(
                "Usage: kmp-lsp [find|refs|hover|index] [--fast|--smart] [--json] [--root <dir>]"
            );
            std::process::exit(1);
        }
    }

    let mut args = std::env::args().skip(1).peekable();

    // --index-only <path>  — build cache and exit
    if args.peek().map(|s| s == "--index-only").unwrap_or(false) {
        args.next();
        let path = args.next().unwrap_or_else(|| {
            eprintln!("Usage: kmp-lsp --index-only <path>");
            std::process::exit(1);
        });
        let pb = std::path::PathBuf::from(path);
        if !pb.is_dir() {
            eprintln!("Path is not a directory: {}", pb.display());
            std::process::exit(1);
        }
        let idx = std::sync::Arc::new(indexer::Indexer::new());
        let root = crate::path_util::strip_unc_prefix(pb.canonicalize().unwrap_or(pb));
        println!("Indexing workspace: {}", root.display());
        std::sync::Arc::clone(&idx)
            .index_workspace_full(&root, std::sync::Arc::new(indexer::NoopReporter))
            .await;
        println!(
            "Indexing complete: {} files, {} symbols",
            idx.files.len(),
            idx.definitions.len()
        );
        std::process::exit(0);
    }

    // --port <N>  — serve a single LSP client over TCP (useful for Android / Sora Editor)
    if args.peek().map(|s| s == "--port").unwrap_or(false) {
        args.next();
        let port: u16 = args
            .next()
            .unwrap_or_else(|| {
                eprintln!("Usage: kmp-lsp --port <port>");
                std::process::exit(1);
            })
            .parse()
            .unwrap_or_else(|_| {
                eprintln!("Invalid port number");
                std::process::exit(1);
            });

        let addr = format!("127.0.0.1:{port}");
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .unwrap_or_else(|e| {
                eprintln!("Failed to bind {addr}: {e}");
                std::process::exit(1);
            });
        eprintln!("kmp-lsp listening on {addr} (TCP, loopback only)");

        // Serve one client at a time; restart the loop for subsequent connections.
        loop {
            let (stream, peer) = listener.accept().await.unwrap_or_else(|e| {
                eprintln!("Accept error: {e}");
                std::process::exit(1);
            });
            eprintln!("Client connected: {peer}");
            let (reader, writer) = tokio::io::split(stream);
            let (service, socket) = LspService::new(make_backend);
            Server::new(reader, writer, socket).serve(service).await;
            eprintln!("Client disconnected, waiting for next connection…");
        }
    }

    // Default: stdio transport — singleton per candidate workspace root.
    // The first process for a root holds the instance lock and serves a
    // shared TCP endpoint backed by the same session state; later
    // processes relay their stdio to it instead of building a second
    // index (and a second sidecar).
    let candidate_root = workspace::instance_lock::candidate_workspace_root();
    let shared_listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => Some(listener),
        Err(error) => {
            log::warn!("instance_lock: cannot bind shared endpoint: {error} — serving standalone");
            None
        }
    };
    let lock_outcome = match &shared_listener {
        Some(listener) => match listener.local_addr() {
            Ok(address) => {
                workspace::instance_lock::InstanceLock::try_acquire(&candidate_root, address.port())
                    .ok()
            }
            Err(_) => None,
        },
        None => None,
    };
    let shared_session_cell = Arc::new(std::sync::OnceLock::new());
    let mut _instance_lock_guard = None;
    match lock_outcome {
        Some(workspace::instance_lock::InstanceLockOutcome::AlreadyRunning { pid, port }) => {
            eprintln!("kmp-lsp: sharing the running server (pid {pid}) on 127.0.0.1:{port}");
            match workspace::instance_lock::share_running_server(port).await {
                Ok(()) => std::process::exit(0),
                Err(relay_error) => {
                    log::warn!(
                        "instance_lock: relay to pid {pid} failed ({relay_error}) — \
                         removing stale lock and serving standalone"
                    );
                    let _ = std::fs::remove_file(workspace::instance_lock::lock_path_for_root(
                        &candidate_root,
                    ));
                }
            }
        }
        Some(workspace::instance_lock::InstanceLockOutcome::Acquired(lock)) => {
            _instance_lock_guard = Some(lock);
            if let Some(listener) = shared_listener {
                spawn_shared_endpoint(listener, Arc::clone(&shared_session_cell));
            }
        }
        None => {}
    }

    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let (service, socket) = LspService::new(shared_backend_factory(shared_session_cell));
    Server::new(stdin, stdout, socket).serve(service).await;
    // The LSP session has ended (client sent `exit` or closed the connection).
    // Exit cleanly instead of waiting for `drop(runtime)` to drain the actor
    // task, which blocks indefinitely because the actor's rx channel never closes.
    // The `shutdown` handler already started a cache write in spawn_blocking;
    // process::exit(0) is correct here — the runtime drain on stdio exit is unreliable.
    // Release the instance lock explicitly: `process::exit` skips `Drop`,
    // and while stale-lock reclamation (dead pid) would recover on the
    // next start, removing the file now lets it acquire without probing.
    // Note the coupling: exiting here also ends any relayed session — a
    // joined editor's server process observes EOF and its editor restarts
    // it standalone (fresh lock). The shared session's lifetime is the
    // holder process's lifetime by design.
    drop(_instance_lock_guard);
    std::process::exit(0);
}
