use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};

// Type checking recursively walks nested expressions and types. Debug
// builds keep large frames for those walkers, while Windows gives the
// process main thread a much smaller stack than macOS and Linux. Run the
// CLI on an explicit compiler stack so supported source shapes have the
// same headroom on every platform.
const COMPILER_STACK_SIZE: usize = 16 * 1024 * 1024;

fn main() {
    let worker = match std::thread::Builder::new()
        .name("sai-compiler".to_owned())
        .stack_size(COMPILER_STACK_SIZE)
        .spawn(run)
    {
        Ok(worker) => worker,
        Err(error) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "sai: cannot start compiler worker: {error}");
            std::process::exit(4);
        }
    };
    let exit_code = worker.join().unwrap_or(101);
    std::process::exit(exit_code);
}

fn run() -> i32 {
    let arguments = std::env::args_os().skip(1).collect::<Vec<OsString>>();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let interrupt_handler = match sai_driver::InterruptHandler::install() {
        Ok(handler) => handler,
        Err(error) => {
            let _ = writeln!(stderr, "sai: cannot install interrupt handler: {error}");
            return 4;
        }
    };
    let cancellation = interrupt_handler.cancellation_token();
    sai_cli::cli::run_with_cancellation_and_terminal(
        &arguments,
        &cancellation,
        stdout.is_terminal(),
        &mut stdout,
        &mut stderr,
    )
}
