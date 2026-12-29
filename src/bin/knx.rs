use std::process::ExitCode;

fn main() -> ExitCode {
    konex::cli::run(std::env::args_os())
}
