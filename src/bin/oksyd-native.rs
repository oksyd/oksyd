use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version" || arg == "-V")
    {
        println!("oksyd-native {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    match oksyd::passkeys::native::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            oksyd::diagnostics::error("native host", &format!("{error:#}"));
            ExitCode::FAILURE
        }
    }
}
