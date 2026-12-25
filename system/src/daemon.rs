//! What runs when: the interfaces always, sound by itself, and the
//! domains of the system bus for as long as there is one.

use std::path::PathBuf;
use std::time::Duration;

use futures_util::future::join4;
use zbus::Connection;

use crate::bluetooth::Times;
use crate::service::{Doors, ServeError, connect, run as work, serve};
use crate::task::{next_pause, or, within};
use crate::{audio, bluetooth, brightness, network, power};

/// The longest pause between two tries to reach the system bus.
const LONGEST_PAUSE: Duration = Duration::from_secs(300);
/// How long the system bus may take to let us in.
const CONNECT: Duration = Duration::from_secs(10);
/// The state of a domain is told at most this often. The first change is told at
/// once; those that come right after it, together.
pub const PACE: Duration = Duration::from_millis(100);

/// What the tests have otherwise.
#[derive(Debug, Clone)]
pub struct Options {
    pub times: Times,
    /// Whose commands are carried out.
    pub owner: u32,
    /// Where the screens' lights are.
    pub backlights: PathBuf,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            times: Times::default(),
            owner: rustix::process::geteuid().as_raw(),
            backlights: PathBuf::from("/sys/class/backlight"),
        }
    }
}

/// Run until the session bus is gone.
pub async fn run(options: Options) -> Result<(), ServeError> {
    let (session, doors) = serve(options.owner).await?;
    or(
        work(&session),
        or(
            async {
                closed(&session).await;
                Ok(())
            },
            async {
                futures_util::future::join(
                    Box::pin(audio::run(&doors.audio)),
                    Box::pin(system(&doors, &options)),
                )
                .await;
                Ok(())
            },
        ),
    )
    .await
}

/// Wait until a connection has ended.
async fn closed(conn: &Connection) {
    use futures_util::StreamExt as _;
    let mut messages = zbus::MessageStream::from(conn);
    while let Some(Ok(_)) = messages.next().await {}
}

async fn system(doors: &Doors, options: &Options) {
    let mut pause = Duration::ZERO;
    // Whoever asks for something without a system bus is told so.
    let closed_doors = || async {
        join4(
            doors.network.closed(),
            doors.bluetooth.closed(),
            doors.power.closed(),
            doors.brightness.closed(),
        )
        .await;
    };
    loop {
        let connected = within(CONNECT, async {
            connect(zbus::Address::system()).await?.build().await
        });
        let conn = or(connected, async {
            closed_doors().await;
            None
        });
        let conn = conn
            .await
            .unwrap_or_else(|| Err(zbus::Error::Failure("it does not answer".to_owned())));
        match conn {
            Ok(conn) => {
                pause = Duration::ZERO;
                or(
                    work(&conn),
                    or(closed(&conn), async {
                        // Boxed, as they are large.
                        join4(
                            Box::pin(network::run(&conn, &doors.network)),
                            Box::pin(bluetooth::run(&conn, &doors.bluetooth, options.times)),
                            Box::pin(power::run(&conn, &doors.power)),
                            Box::pin(brightness::run(
                                &conn,
                                &doors.brightness,
                                &options.backlights,
                            )),
                        )
                        .await;
                    }),
                )
                .await;
                tracing::warn!("the system bus is gone");
            }
            Err(err) if pause.is_zero() => tracing::warn!(%err, "there is no system bus"),
            Err(_) => {}
        }
        pause = next_pause(pause, LONGEST_PAUSE);
        or(
            async {
                async_io::Timer::after(pause).await;
            },
            closed_doors(),
        )
        .await;
    }
}
