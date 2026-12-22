fn main() -> std::process::ExitCode {
    icedtea_icons::helper::enter();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    match icedtea_compositor::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        // Logged already.
        Err(_) => std::process::ExitCode::FAILURE,
    }
}
