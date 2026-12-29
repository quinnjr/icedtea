//! The daemon end-to-end against a real headless compositor: a client copies
//! text, the data-control manager captures it into history, and a re-paste
//! (`Activate`) makes the daemon own the selection with the stored bytes —
//! without duplicating the head (the self-capture guard).

use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_clipboard::history::History;
use icedtea_clipboard::manager::{self, Command};
use icedtea_harness::{Compositor, DataControlClient, TestClient, VirtualKeyboardClient};

/// Connect a fresh Wayland client to a running harness compositor by socket.
fn daemon_connection(socket: &str) -> wayland_client::Connection {
    let dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    let path = std::path::Path::new(&dir).join(socket);
    let stream =
        UnixStream::connect(&path).unwrap_or_else(|e| panic!("connect {}: {e}", path.display()));
    wayland_client::Connection::from_socket(stream).expect("wayland connection")
}

#[test]
fn daemon_captures_a_copy_and_repastes_it() {
    let comp = Compositor::spawn();
    // Keep a keyboard on the seat so the copying client gets a set_selection serial.
    let mut _vk = VirtualKeyboardClient::spawn(&comp.socket);

    // Run the data-control manager against the compositor on its own thread.
    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<Command>();
    let (chg_tx, _chg_rx) = crossbeam_channel::unbounded();
    let (wake_read, wake_write) = UnixStream::pair().expect("wake pipe");
    let snapshot = Arc::new(Mutex::new(Vec::new()));
    let dconn = daemon_connection(&comp.socket);
    let snap = snapshot.clone();
    let daemon = std::thread::spawn(move || {
        manager::run(dconn, History::new(50), cmd_rx, chg_tx, wake_read, snap)
    });

    // A client copies two distinct payloads in turn. `app` must keep
    // dispatching so its data source answers the daemon's `receive` (the
    // compositor forwards the daemon's request to `app`'s source, on this
    // thread), so the wait loop pumps it.
    let mut app = TestClient::map_toplevel(&comp.socket, "app.copy", "copier");
    assert!(
        app.wait_until(|c| c.has_input_serial()),
        "no keyboard serial"
    );

    let copy_and_wait = |app: &mut TestClient, text: &[u8]| {
        app.set_selection_text("text/plain;charset=utf-8", text);
        let preview = String::from_utf8_lossy(text).to_string();
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            app.pump();
            if snapshot
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.preview == preview)
            {
                return;
            }
            assert!(
                Instant::now() < end,
                "daemon never captured {preview:?}: {:?}",
                snapshot.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    copy_and_wait(&mut app, b"first");
    copy_and_wait(&mut app, b"second");

    // History is now [second, first]; the older entry is the re-paste target,
    // so a broken self-capture guard would insert a *new* head (or self-
    // deadlock) rather than leave the two-entry set intact.
    let (first_id, len_before) = {
        let s = snapshot.lock().unwrap();
        assert_eq!(s.len(), 2, "expected two distinct entries, got {s:?}");
        (s.iter().find(|e| e.preview == "first").unwrap().id, s.len())
    };

    // Re-paste the OLDER entry: the daemon owns the selection with a source it serves.
    cmd_tx.send(Command::Activate(first_id)).unwrap();
    {
        use std::io::Write as _;
        let mut w = &wake_write;
        w.write_all(&[1]).unwrap();
    }

    // Both of `app`'s sources are replaced by then: "first" by "second", and
    // "second" by the daemon. A reader any earlier could be offered "second",
    // which `app` is no longer dispatching to serve.
    assert!(
        app.wait_until(|c| c.source_cancels() == 2),
        "the daemon never took the selection"
    );

    // A data-control reader now sees the re-pasted bytes (served by the daemon).
    let mut reader = DataControlClient::spawn(&comp.socket);
    assert!(
        reader.wait_until(|c| c.has_offer()),
        "reader saw no data-control offer"
    );
    assert_eq!(
        reader.read_offer_blocking("text/plain;charset=utf-8"),
        b"first",
        "re-paste did not serve the older entry's bytes"
    );

    // The self-capture guard held: re-pasting neither duplicated an entry nor
    // grew the history. Give it a moment in case a stray capture were queued.
    std::thread::sleep(Duration::from_millis(200));
    {
        let s = snapshot.lock().unwrap();
        assert_eq!(
            s.len(),
            len_before,
            "re-paste changed the history (self-capture guard failed): {s:?}"
        );
        assert_eq!(
            s.iter().filter(|e| e.preview == "first").count(),
            1,
            "re-paste duplicated the older entry: {s:?}"
        );
    }

    // A second pick pastes as well: that it cancels the source of the first one says
    // nothing about its own.
    let second_id = {
        let s = snapshot.lock().unwrap();
        s.iter().find(|e| e.preview == "second").unwrap().id
    };
    let picked = Instant::now();
    cmd_tx.send(Command::Activate(second_id)).unwrap();
    {
        use std::io::Write as _;
        let mut w = &wake_write;
        w.write_all(&[1]).unwrap();
    }
    loop {
        let mut reader = DataControlClient::spawn(&comp.socket);
        assert!(reader.wait_until(|c| c.has_offer()));
        let pasted = reader.read_offer_blocking("text/plain;charset=utf-8");
        if pasted == b"second" {
            break;
        }
        assert!(
            pasted == b"first" && picked.elapsed() < Duration::from_secs(5),
            "the second pick pasted {:?}",
            String::from_utf8_lossy(&pasted)
        );
    }

    // A daemon that took its own offer for the copy of another client asks itself for
    // it, and serves nobody until it gives up after two seconds.
    assert!(
        picked.elapsed() < Duration::from_secs(2),
        "the second pick was served only after {:?}",
        picked.elapsed()
    );

    // And a copy that replaces it is captured again. Not one of `app`, whose serial is
    // older than the pick.
    reader.set_clipboard("text/plain;charset=utf-8", b"third");
    let end = Instant::now() + Duration::from_secs(5);
    while snapshot.lock().unwrap()[0].preview != "third" {
        reader.pump();
        assert!(
            Instant::now() < end,
            "the copy after a pick was not captured"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Tear the daemon down cleanly (disconnecting it before the compositor).
    drop(reader);
    cmd_tx.send(Command::Quit).unwrap();
    {
        use std::io::Write as _;
        let mut w = &wake_write;
        let _ = w.write_all(&[1]);
    }
    daemon
        .join()
        .expect("the daemon does not panic")
        .expect("it was told to quit, which is no failure");
}

/// What a password manager copies is not asked for, and so in no history. What comes after it is.
/// Of that, the history has the type of the text, and not the others there are.
// Mutation checks: leave out the look at the hint; ask before it.
#[test]
fn a_password_is_not_captured() {
    const TEXT: &str = "text/plain;charset=utf-8";
    let comp = Compositor::spawn();
    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<Command>();
    let (chg_tx, chg_rx) = crossbeam_channel::unbounded();
    let (wake_read, wake_write) = UnixStream::pair().expect("wake pipe");
    let snapshot = Arc::new(Mutex::new(Vec::new()));
    let dconn = daemon_connection(&comp.socket);
    let snap = snapshot.clone();
    let daemon = std::thread::spawn(move || {
        manager::run(dconn, History::new(50), cmd_rx, chg_tx, wake_read, snap)
    });
    let mut owner = DataControlClient::spawn(&comp.socket);
    let wait_for = |owner: &mut DataControlClient, preview: &str| {
        let end = Instant::now() + Duration::from_secs(10);
        while !snapshot
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.preview == preview)
        {
            owner.pump();
            assert!(Instant::now() < end, "{preview} was not captured");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    owner.set_clipboard(TEXT, b"before");
    wait_for(&mut owner, "before");
    let asked = owner.source_sends();
    owner.set_clipboard_beside(TEXT, b"hunter2", &["x-kde-passwordManagerHint"]);
    // As long as it takes to be asked, if it were.
    let end = Instant::now() + Duration::from_millis(500);
    while Instant::now() < end {
        owner.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(owner.source_sends(), asked, "the password was asked for");
    owner.set_clipboard_beside(TEXT, b"after", &["application/x-icedtea-own-1"]);
    wait_for(&mut owner, "after");
    let all: Vec<_> = snapshot
        .lock()
        .unwrap()
        .iter()
        .map(|e| (e.preview.clone(), e.mime.clone()))
        .collect();
    let expected = ["after", "before"].map(|text| (text.to_string(), TEXT.to_string()));
    assert_eq!(all, expected);
    assert_eq!(chg_rx.try_iter().count(), 2);

    drop(owner);
    cmd_tx.send(Command::Quit).unwrap();
    std::io::Write::write_all(&mut &wake_write, &[1]).unwrap();
    daemon
        .join()
        .expect("no panic")
        .expect("it was told to quit");
}

/// The daemon, with what it has captured.
struct Daemon {
    commands: crossbeam_channel::Sender<Command>,
    wake: UnixStream,
    snapshot: Arc<Mutex<Vec<icedtea_contract::ClipEntry>>>,
    thread: std::thread::JoinHandle<Result<(), wayland_client::DispatchError>>,
}

impl Daemon {
    fn start(comp: &Compositor) -> Self {
        let (commands, cmd_rx) = crossbeam_channel::unbounded();
        let (chg_tx, _) = crossbeam_channel::unbounded();
        let (wake_read, wake) = UnixStream::pair().expect("wake pipe");
        let snapshot = Arc::new(Mutex::new(Vec::new()));
        let (conn, snap) = (daemon_connection(&comp.socket), snapshot.clone());
        let thread = std::thread::spawn(move || {
            manager::run(conn, History::new(50), cmd_rx, chg_tx, wake_read, snap)
        });
        Daemon {
            commands,
            wake,
            snapshot,
            thread,
        }
    }

    fn tell(&self, command: Command) {
        self.commands.send(command).expect("it is there");
        std::io::Write::write_all(&mut &self.wake, &[1]).expect("wake");
    }

    /// Until its last capture begins with this. Gives the number of that.
    fn wait_for(&self, owner: &mut DataControlClient, preview: &str) -> u64 {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            owner.pump();
            if let Some(first) = self.snapshot.lock().unwrap().first()
                && first.preview.starts_with(preview)
            {
                return first.id;
            }
            assert!(Instant::now() < end, "{preview} was not captured");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn end(self) {
        self.tell(Command::Quit);
        let ended = self.thread.join().expect("no panic");
        ended.expect("it was told to quit");
    }
}

/// A copy without an end is given up on once it is too long, and is not in the history.
// Mutation checks: read all that comes; keep what came until then.
#[test]
fn a_copy_without_an_end_is_left() {
    const TEXT: &str = "text/plain;charset=utf-8";
    let comp = Compositor::spawn();
    let daemon = Daemon::start(&comp);
    let mut owner = DataControlClient::spawn(&comp.socket);
    let begun = Instant::now();
    let is_over = owner.set_endless_clipboard(TEXT);
    while !is_over.load(std::sync::atomic::Ordering::SeqCst) {
        owner.pump();
        assert!(begun.elapsed() < Duration::from_secs(10), "it reads on");
        std::thread::sleep(Duration::from_millis(5));
    }
    // It is the length that ended it. The time for a copy is two seconds.
    assert!(begun.elapsed() < Duration::from_millis(1900));
    owner.set_clipboard(TEXT, b"after");
    daemon.wait_for(&mut owner, "after");
    assert_eq!(daemon.snapshot.lock().unwrap().len(), 1);
    daemon.end();
}

/// A program that asks for what was picked and does not read it holds up nobody else, and not what
/// is copied next.
// Mutation check: write it in the loop.
#[test]
fn who_does_not_read_is_not_waited_for() {
    const TEXT: &str = "text/plain;charset=utf-8";
    let comp = Compositor::spawn();
    let daemon = Daemon::start(&comp);
    // More than a pipe takes.
    let long = "x".repeat(1024 * 1024);
    let mut owner = DataControlClient::spawn(&comp.socket);
    owner.set_clipboard(TEXT, long.as_bytes());
    let id = daemon.wait_for(&mut owner, "xxx");
    // Whatever is on offer after that is the daemon's.
    drop(owner);
    let mut asks = DataControlClient::spawn(&comp.socket);
    assert!(asks.wait_until(|it| !it.has_offer()), "it is still there");
    daemon.tell(Command::Activate(id));
    assert!(asks.wait_until(DataControlClient::has_offer), "no offer");
    let begun = Instant::now();
    let unread = asks.ask_for_offer(TEXT);
    asks.pump();
    let mut reads = DataControlClient::spawn(&comp.socket);
    assert!(reads.wait_until(DataControlClient::has_offer), "no offer");
    assert!(reads.read_offer_blocking(TEXT) == long.as_bytes());
    reads.set_clipboard(TEXT, b"after");
    daemon.wait_for(&mut reads, "after");
    // Before the first one is given up.
    assert!(begun.elapsed() < Duration::from_secs(4));
    drop(unread);
    drop(reads);
    daemon.end();
}

/// The socket of a compositor that is gone reports itself ready forever. The
/// daemon gives up on it, so that its unit can start another, rather than ask
/// again and again.
#[test]
fn the_daemon_fails_when_its_compositor_goes_away() {
    let comp = Compositor::spawn();
    let (_cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<Command>();
    let (chg_tx, _chg_rx) = crossbeam_channel::unbounded();
    let (wake_read, _wake_write) = UnixStream::pair().expect("wake pipe");
    let dconn = daemon_connection(&comp.socket);
    let (ended_tx, ended_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let ended = manager::run(
            dconn,
            History::new(50),
            cmd_rx,
            chg_tx,
            wake_read,
            Arc::default(),
        );
        let _ = ended_tx.send(ended);
    });
    assert!(
        ended_rx.recv_timeout(Duration::from_millis(500)).is_err(),
        "the daemon ended with its compositor still there"
    );
    drop(comp);
    let ended = ended_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the daemon is still polling a dead connection");
    assert!(ended.is_err(), "a lost connection is a failure");
}
