//! The filesystem worker: `stat(2)` and `redb` reads, off the loop thread.
//!
//! `update` never blocks (spec D8), and two of its arms did: `Msg::
//! WallpaperEdited` ran `std::fs::metadata` on *every keystroke* — a
//! network mount or a spun-down disk stalls the whole window inside the
//! fold — and `Msg::Revert` read the registry from inside `update`
//! itself. Both now leave through `Cmd::Task` and come back as a `Msg` on
//! the inbox, the same shape the reload and portal workers already have.
//!
//! The registry may hang, and has no limit. So each read of it has a thread of its own,
//! which holds up neither the checks of a path nor the end of the program.

use std::panic::{AssertUnwindSafe, catch_unwind};

use icedtea_registry::Registry;
use icedtea_registry_schema::loading::until_it_works;
use icedtea_ui::view::InboxSender;

use crate::app::Msg;
use crate::themes::{Answer, Listed, Pictures, Wanted};

/// What the loop asks the filesystem worker for.
pub enum FsRequest {
    /// Does this typed-or-portal-supplied path name an image this app can
    /// use? Answered with [`Msg::WallpaperValidated`].
    ValidateWallpaper { text: String },
    /// Make the small pictures of these wallpapers, one after the other. Each is answered with
    /// [`Msg::WallpaperPreviewed`].
    PreviewWallpapers { paths: Vec<String> },
    /// Look for the themes that are installed, and at those that are wanted. Answered with
    /// [`Msg::ThemesListed`], unless that fails, and then in any case with [`Msg::ThemesFound`].
    FindThemes { wanted: Wanted },
    /// Read the registry back. Answered with [`Msg::ConfigLoaded`], which has the same number,
    /// and only once it works if this `insists`.
    LoadConfig {
        registry: Registry,
        number: u64,
        insists: bool,
    },
    /// Stop once everything already queued is served.
    Shutdown,
}

/// One worker thread serving `rx` until every sender is dropped.
///
/// Degrades rather than panics under thread exhaustion, exactly as the reload
/// and portal workers do (P2-D20): with no worker the window still runs, and
/// [`crate::ipc::WorkerHandles::fs_available`] is what the model shows the
/// user instead of a control that silently does nothing.
pub fn spawn(
    rx: crossbeam_channel::Receiver<FsRequest>,
    tx: InboxSender<Msg>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("settings-fs".to_string())
        .spawn(move || {
            while let Ok(request) = rx.recv() {
                let msg = match request {
                    FsRequest::Shutdown => return,
                    FsRequest::ValidateWallpaper { text } => Msg::WallpaperValidated {
                        text: text.clone(),
                        result: crate::model::validate_wallpaper(&text)
                            .map(|path| path.display().to_string()),
                    },
                    FsRequest::PreviewWallpapers { paths } => {
                        preview(paths, tx.clone());
                        continue;
                    }
                    FsRequest::FindThemes { wanted } => {
                        find_themes(wanted, tx.clone(), crate::themes::list, crate::themes::look);
                        continue;
                    }
                    FsRequest::LoadConfig {
                        registry,
                        number,
                        insists,
                    } => {
                        load(registry, number, insists, tx.clone());
                        continue;
                    }
                };
                if tx.send(msg).is_err() {
                    // Every Inbox is gone: the app exited.
                    return;
                }
            }
        })
        .map_err(|err| tracing::warn!(%err, "no settings filesystem worker thread"))
        .ok()
}

/// On a thread of its own as well: a large picture takes a while, and one on a disk that does not
/// answer for good.
fn preview(paths: Vec<String>, tx: InboxSender<Msg>) {
    let failed = (paths.clone(), tx.clone());
    let work = move || {
        for path in paths {
            let start = std::time::Instant::now();
            let result = crate::wallpaper::preview(std::path::Path::new(&path));
            tracing::debug!(path = %path, took = ?start.elapsed(), "small picture made");
            let _ = tx.send(Msg::WallpaperPreviewed { path, result });
        }
    };
    let thread = std::thread::Builder::new().name("settings-preview".to_string());
    if let Err(err) = thread.spawn(work) {
        let (paths, tx) = failed;
        for path in paths {
            let result = Err(err.to_string());
            let _ = tx.send(Msg::WallpaperPreviewed { path, result });
        }
    }
}

/// On a thread of its own too, as they may be on such a disk. What there is to choose from comes
/// first: a picture may take longer. If either fails the answer has nothing of it.
fn find_themes(
    wanted: Wanted,
    tx: InboxSender<Msg>,
    list: impl FnOnce() -> Listed + Send + 'static,
    look: impl FnOnce(&Wanted) -> Pictures + Send + 'static,
) {
    let thread = std::thread::Builder::new().name("settings-themes".to_string());
    find_themes_on(thread, wanted, tx, list, look);
}

fn find_themes_on(
    thread: std::thread::Builder,
    wanted: Wanted,
    tx: InboxSender<Msg>,
    list: impl FnOnce() -> Listed + Send + 'static,
    look: impl FnOnce(&Wanted) -> Pictures + Send + 'static,
) {
    let answer = |wanted, pictures: Pictures| {
        let pictures = pictures.into();
        Msg::ThemesFound(Answer { wanted, pictures })
    };
    let failed = (wanted.clone(), tx.clone());
    let work = move || {
        // Nothing of ours is left half done by a panic, which is reported as any other.
        if let Ok(listed) = catch_unwind(AssertUnwindSafe(list)) {
            let _ = tx.send(Msg::ThemesListed(listed.into()));
        }
        let pictures = catch_unwind(AssertUnwindSafe(|| look(&wanted)));
        let _ = tx.send(answer(wanted, pictures.unwrap_or_default()));
    };
    if let Err(err) = thread.spawn(work) {
        tracing::warn!(%err, "nobody looks for the themes that are installed");
        let (wanted, tx) = failed;
        let _ = tx.send(answer(wanted, Pictures::default()));
    }
}

fn load(registry: Registry, number: u64, insists: bool, tx: InboxSender<Msg>) {
    let failed = tx.clone();
    let work = move || {
        let read = || crate::model::load(&registry);
        let result = match insists {
            true => Ok(until_it_works(read)),
            false => read(),
        };
        let _ = tx.send(Msg::ConfigLoaded { number, result });
    };
    let thread = std::thread::Builder::new().name("settings-load".to_string());
    if let Err(err) = thread.spawn(work) {
        let result = Err(err.to_string());
        let _ = failed.send(Msg::ConfigLoaded { number, result });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use icedtea_ui::view::Inbox;

    use super::*;

    /// There is an answer whatever happens, and the lists do not wait for the pictures.
    // Mutation checks: say nothing if there is no thread; look first and send both then; let a
    // panic end the thread; have empty lists for those that failed.
    #[test]
    fn themes_are_answered_for_whatever_happens() {
        let wanted = || Wanted {
            themes: icedtea_registry_schema::Themes::default(),
            scheme: icedtea_registry_schema::ColorScheme::Light,
            visit: 3,
        };
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let next = || {
            let start = Instant::now();
            // A panic has its backtrace written first, which takes long on a busy machine.
            while start.elapsed() < Duration::from_secs(60) {
                if let Some(msg) = inbox.try_recv() {
                    return msg;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("nothing came");
        };
        let is_end = |msg: Msg| matches!(msg, Msg::ThemesFound(it) if it.wanted == wanted());

        let (go_on, may_go_on) = mpsc::channel::<()>();
        find_themes(wanted(), tx.clone(), Listed::default, move |_| {
            let _ = may_go_on.recv();
            Pictures::default()
        });
        assert!(matches!(next(), Msg::ThemesListed(_)));
        assert!(inbox.try_recv().is_none(), "the pictures are not there");
        drop(go_on);
        assert!(is_end(next()));

        find_themes(wanted(), tx.clone(), Listed::default, |_| panic!("a test"));
        assert!(matches!(next(), Msg::ThemesListed(_)));
        assert!(is_end(next()));
        find_themes(
            wanted(),
            tx.clone(),
            || panic!("a test"),
            |_| Pictures::default(),
        );
        assert!(is_end(next()));

        // There is no room for such a stack.
        let thread = std::thread::Builder::new().stack_size(1 << 60);
        find_themes_on(thread, wanted(), tx, Listed::default, |_| {
            Pictures::default()
        });
        assert!(is_end(next()));
    }

    /// Nobody asks again for a read that insists.
    // Mutation check: fail as the others do.
    #[test]
    fn a_read_that_insists_is_tried_until_it_works() {
        for insists in [true, false] {
            let schema = icedtea_registry_schema::schema();
            let store = icedtea_registry::Store::in_memory(schema).expect("a store");
            let calls = std::sync::atomic::AtomicU32::new(0);
            let registry = Registry::direct_failing(Arc::new(Mutex::new(store)), move |_, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
            });
            let (inbox, tx) = Inbox::new().expect("an inbox");
            load(registry, 7, insists, tx);
            let start = Instant::now();
            let answer = loop {
                if let Some(answer) = inbox.try_recv() {
                    break answer;
                }
                assert!(start.elapsed() < Duration::from_secs(20), "nothing came");
                std::thread::sleep(Duration::from_millis(5));
            };
            let Msg::ConfigLoaded { number: 7, result } = answer else {
                panic!("{answer:?}");
            };
            assert_eq!(result.is_ok(), insists);
        }
    }

    /// A registry that hangs does not keep the path that is typed meanwhile from being
    /// checked, nor the program from ending. What it says at last is told.
    // Mutation check: load in the worker's own loop.
    #[test]
    fn a_registry_that_hangs_holds_up_nothing_else() {
        let schema = icedtea_registry_schema::schema();
        let store = icedtea_registry::Store::in_memory(schema).expect("a store");
        let (go_on, may_go_on) = mpsc::channel::<()>();
        let may_go_on = Mutex::new(may_go_on);
        let registry = Registry::direct_failing(Arc::new(Mutex::new(store)), move |_, _| {
            // Until the sender is gone.
            let _ = may_go_on.lock().unwrap().recv();
            false
        });
        let (inbox, tx) = Inbox::new().expect("an inbox");
        let next = || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(20) {
                if let Some(msg) = inbox.try_recv() {
                    return msg;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("nothing came");
        };
        let (requests, asked) = crossbeam_channel::unbounded();
        let worker = spawn(asked, tx).expect("a worker");
        for request in [
            FsRequest::LoadConfig {
                registry,
                number: 7,
                insists: false,
            },
            FsRequest::ValidateWallpaper {
                text: "/nonexistent".to_string(),
            },
            FsRequest::Shutdown,
        ] {
            requests.send(request).expect("the worker is there");
        }
        assert!(matches!(next(), Msg::WallpaperValidated { .. }));
        worker.join().expect("it ended");
        drop(go_on);
        let loaded = next();
        assert!(
            matches!(
                loaded,
                Msg::ConfigLoaded {
                    number: 7,
                    result: Ok(_)
                }
            ),
            "{loaded:?}"
        );
    }
}
