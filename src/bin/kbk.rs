use std::process::ExitCode;

fn main() -> ExitCode {
    kubelik::cli::run(std::env::args_os())
}
