fn main() -> std::process::ExitCode {
    icedtea_icons::helper::enter();
    let gives_back = icedtea_icons::heap::give_large_back();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    if !gives_back {
        tracing::warn!("the C library keeps large pieces of memory that are freed");
    }
    match icedtea_compositor::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        // Logged already.
        Err(_) => std::process::ExitCode::FAILURE,
    }
}
