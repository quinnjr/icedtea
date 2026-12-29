//! `icedtea-shell` internals as a library, so integration tests can build the
//! panel, drive the pure models and swap the command surface for a mock.

pub mod activation;
pub mod app_icon;
pub mod apps;
pub mod bus_link;
pub mod clip_client;
pub mod clipboard;
pub mod compositor_client;
pub mod launcher;
pub mod launcher_view;
pub mod notif_client;
pub mod notif_icons;
pub mod notif_view;
pub mod panel;
pub mod style;
pub mod switcher;
pub mod system_client;
pub mod taskbar;
mod terminals;
pub mod tray;
pub mod tray_items;
pub mod tray_keys;
pub mod tray_popup;
pub mod tray_store;
pub mod tray_view;
mod watch;

/// Say why `what`, a surface with a loop of its own, is no more. After a logout the
/// compositor is gone, which is no error.
pub(crate) fn note_end(what: &str, err: &icedtea_ui::view::app::AppError) {
    if err.is_disconnect() {
        tracing::info!(%err, "the compositor is gone; {what} ends");
    } else {
        tracing::error!(%err, "{what} failed");
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind::{BrokenPipe, OutOfMemory};
    use std::sync::{Arc, Mutex};

    use icedtea_ui::window::SurfaceError;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // Mutation check: log one as the other.
    #[test]
    fn a_surface_that_ends_with_the_compositor_is_no_error() {
        for (kind, level) in [(BrokenPipe, "INFO"), (OutOfMemory, "ERROR")] {
            let log = Log::default();
            let sink = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || sink.clone())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                super::note_end("the launcher", &SurfaceError::Socket(kind.into()).into());
            });
            let said = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            assert!(
                said.contains(level) && said.contains("the launcher"),
                "{said}"
            );
        }
    }
}
