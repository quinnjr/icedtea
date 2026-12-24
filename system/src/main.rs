//! `icedtea-system`: see the library.

use icedtea_contract::system::SYSTEM_BUS_NAME;
use icedtea_system::bluetooth::Times;
use icedtea_system::daemon;
use icedtea_system::service::ServeError;

fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // It can log whole messages, and there are passphrases in some.
    let quiet = "zbus=warn".parse().expect("a valid directive");
    tracing_subscriber::fmt()
        .with_env_filter(filter.add_directive(quiet))
        .with_writer(std::io::stderr)
        .init();

    match async_io::block_on(Box::pin(daemon::run(Times::default()))) {
        Ok(()) => {
            eprintln!("icedtea-system: the bus connection ended");
        }
        // Not a failure, so the unit does not try again.
        Err(ServeError::NameTaken) => {
            eprintln!("icedtea-system: another one already owns {SYSTEM_BUS_NAME}; exiting");
            return;
        }
        Err(ServeError::Bus(err)) => {
            eprintln!("icedtea-system: fatal D-Bus error: {err}");
        }
    }
    std::process::exit(1);
}
