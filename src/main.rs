use std::process::ExitCode;
use std::time::Duration;

/// Time for background work to end after a command is done, such as reading a file from a drive that
/// does not answer. Whoever waits for a hook must not have to wait for that as well.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(2);

/// Windows only gives 1 MiB to the main thread, which commands that wait for several others exceed.
/// Other systems have 8 MiB. Only what is used takes up memory.
const STACK_SIZE: usize = 8 * 1024 * 1024;

fn main() -> ExitCode {
    let thread = std::thread::Builder::new().name("main".to_string());
    match thread.stack_size(STACK_SIZE).spawn(run) {
        // Like a program whose main thread panics.
        Ok(thread) => thread.join().unwrap_or(ExitCode::from(101)),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> ExitCode {
    callwake::update::remove_old_binaries();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(STACK_SIZE)
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(callwake::cli::run()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {}", err.user_message());
            ExitCode::FAILURE
        }
    };
    runtime.shutdown_timeout(SHUTDOWN_LIMIT);
    code
}
