//! `icedtea-system`: see the library.

use icedtea_contract::system::SYSTEM_BUS_NAME;
use icedtea_system::daemon::{self, Options};
use icedtea_system::service::ServeError;
use tracing::Level;
use tracing_subscriber::filter::{FilterExt as _, filter_fn};
use tracing_subscriber::layer::{Layer as _, SubscriberExt as _};
use tracing_subscriber::util::SubscriberInitExt as _;

fn main() {
    let wanted = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // zbus can log whole messages, and there are passphrases in some; and it has its
    // sockets and its runtime from others, which log too. A directive would give way
    // to a more exact one in `RUST_LOG`; this doesn't.
    let quiet = filter_fn(|of| of.target().starts_with("icedtea") || *of.level() <= Level::WARN);
    let log = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(wanted.and(quiet));
    tracing_subscriber::registry().with(log).init();

    match async_io::block_on(Box::pin(daemon::run(Options::default()))) {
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
