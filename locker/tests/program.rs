//! The locker as a program, with a compositor and PAM.
//!
//! No option or variable of the locker names another directory of PAM. So this program is itself
//! the locker that it tests, with a [`Setup`] that does, and the compositor as well: what it is
//! started as is in [`ROLE`].

use std::io::{BufRead as _, BufReader, Read as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use icedtea_bus::Connection;
use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH, LockScreenState};
use icedtea_harness::{
    CapturedFrame, OutputChange, OutputManagerClient, ScreencopyClient, VirtualKeyboardClient,
    VirtualPointerClient,
};
use icedtea_locker::{LOCKED, Setup};
use icedtea_registry::Value;
use icedtea_registry_schema::power::{CANNOT_UNLOCK, NO_ANSWER};
use libtest_mimic::{Arguments, Trial};
use rustix::process::{Resource, Rlimit, setrlimit};
use rustix::thread::{
    CapabilitiesSecureBits, CapabilitySet, CapabilitySets, capabilities, set_capabilities,
    set_capabilities_secure_bits,
};

const ROLE: &str = "LOCKER_TEST_ROLE";
/// The locker with the look of the desktop.
const FULL: &str = "full locker";
/// The directory of the test, with what is below.
const DIRECTORY: &str = "LOCKER_TEST_DIRECTORY";
/// PAM's services, of which there is one.
const SERVICES: &str = "pam.d";
/// The passwords that PAM was given, one a line.
const GIVEN: &str = "given";
/// What `--ask` does instead of asking PAM, if this is there: one of [`be_faulty`].
const FAULT: &str = "fault";

const KEPT: &[&str] = &[ROLE, DIRECTORY, "LD_LIBRARY_PATH"];

const ESC: u32 = 1;
const BACKSPACE: u32 = 14;
const ENTER: u32 = 28;
const SHIFT: u32 = 42;

/// The colours of the field's border, as `paint.rs` has them.
const READY: [u8; 3] = [0x4c, 0x9b, 0xe8];
const BUSY: [u8; 3] = [0x80; 3];
const ASKED: [u8; 3] = [0xa9, 0x7b, 0xe8];
const WRONG: [u8; 3] = [0xe5, 0x53, 0x53];
const NOT_CHECKED: [u8; 3] = [0xe8, 0x9b, 0x3c];
const IDLE: [u8; 3] = [0x44; 3];
const BEHIND: [u8; 3] = [0x1a; 3];
/// The field, on an output of 1280 by 720.
const FIELD: (usize, usize) = (320, 48);

fn main() -> ExitCode {
    let directory = std::env::var_os(DIRECTORY).map(PathBuf::from);
    if let Some(directory) = directory {
        // Nothing that a test has started outlives it, whatever becomes of either.
        // SAFETY: neither has conditions.
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        }
        let setup = Setup {
            pam_directory: Some(directory.join(SERVICES)),
            kept: KEPT,
            // The colours of its field are what most of these tests look at.
            is_plain: !matches!(std::env::var(ROLE).as_deref(), Ok(FULL | "deaf locker")),
        };
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        if arguments.first().is_some_and(|first| first == "--ask") {
            // As if a library of the locker had left a file open for it.
            // SAFETY: the path is a string of C's.
            unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        }
        if let [ask, socket, locker] = &arguments[..]
            && ask == "--ask"
            && let Ok(fault) = std::fs::read_to_string(directory.join(FAULT))
            && let Ok(socket) = socket.parse()
        {
            // One that was killed before this has begun does not end it.
            if std::os::unix::process::parent_id().to_string() == *locker {
                be_faulty(&fault, socket, &directory);
            }
            return ExitCode::SUCCESS;
        }
        return match std::env::var(ROLE).as_deref() {
            Ok("compositor") => ExitCode::from(u8::from(icedtea_compositor::run().is_err())),
            Ok("registry") => be_the_registry(),
            Ok("deaf locker") => {
                // As whoever starts it may have left it.
                // SAFETY: there is one thread.
                unsafe {
                    libc::signal(libc::SIGALRM, libc::SIG_IGN);
                    let mut all = std::mem::zeroed();
                    libc::sigfillset(&raw mut all);
                    libc::sigprocmask(libc::SIG_BLOCK, &raw const all, std::ptr::null_mut());
                }
                icedtea_locker::run(&setup).into()
            }
            _ => icedtea_locker::run(&setup).into(),
        };
    }
    let test = |name: &str, run: fn()| {
        Trial::test(name, move || {
            run();
            Ok(())
        })
    };
    let tests = vec![
        test(
            "the_right_password_unlocks_and_no_other",
            the_right_password_unlocks_and_no_other,
        ),
        test(
            "whatever_is_typed_arrives_as_it_is",
            whatever_is_typed_arrives_as_it_is,
        ),
        test(
            "nobody_locks_what_nobody_can_unlock",
            nobody_locks_what_nobody_can_unlock,
        ),
        test(
            "a_locked_session_stays_so_without_pams_file",
            a_locked_session_stays_so_without_pams_file,
        ),
        test(
            "a_locked_account_does_not_make_a_password_wrong",
            a_locked_account_does_not_make_a_password_wrong,
        ),
        test("no_fault_of_a_try_unlocks", no_fault_of_a_try_unlocks),
        test("a_further_question_is_asked", a_further_question_is_asked),
        test(
            "a_try_that_never_starts_ends_the_locker",
            a_try_that_never_starts_ends_the_locker,
        ),
        test(
            "a_locker_that_is_killed_leaves_it_locked",
            a_locker_that_is_killed_leaves_it_locked,
        ),
        test(
            "the_third_start_does_without_what_may_hang",
            the_third_start_does_without_what_may_hang,
        ),
        test(
            "a_start_that_is_refused_counts",
            a_start_that_is_refused_counts,
        ),
        test(
            "nothing_of_a_password_is_left_or_said",
            nothing_of_a_password_is_left_or_said,
        ),
        test(
            "other_programs_do_not_read_its_memory",
            other_programs_do_not_read_its_memory,
        ),
        test(
            "the_account_is_asked_after_the_unlock",
            the_account_is_asked_after_the_unlock,
        ),
        test(
            "a_password_that_may_be_swapped_is_still_not_dumped",
            a_password_that_may_be_swapped_is_still_not_dumped,
        ),
        test(
            "an_answer_comes_without_a_journal",
            an_answer_comes_without_a_journal,
        ),
        test(
            "a_program_that_is_replaced_still_unlocks",
            a_program_that_is_replaced_still_unlocks,
        ),
        test("each_output_has_the_field", each_output_has_the_field),
        test(
            "it_looks_like_the_desktop_and_follows_it",
            it_looks_like_the_desktop_and_follows_it,
        ),
        test(
            "a_click_wakes_it_and_one_on_the_button_unlocks",
            a_click_wakes_it_and_one_on_the_button_unlocks,
        ),
        test(
            "a_look_that_fails_does_not_keep_anyone_out",
            a_look_that_fails_does_not_keep_anyone_out,
        ),
        test(
            "a_picture_that_never_comes_keeps_nothing_else_away",
            a_picture_that_never_comes_keeps_nothing_else_away,
        ),
        test(
            "a_try_has_little_of_what_the_locker_has",
            a_try_has_little_of_what_the_locker_has,
        ),
    ];
    libtest_mimic::run(&Arguments::from_args(), tests).exit_code()
}

/// Be an `--ask` that does something else than ask PAM.
fn be_faulty(fault: &str, socket: i32, directory: &Path) {
    // SAFETY: the locker has left it open for this process.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    let say = |packet: &[u8]| {
        // SAFETY: it reads from `packet` alone.
        unsafe { libc::send(socket.as_raw_fd(), packet.as_ptr().cast(), packet.len(), 0) };
    };
    let answer = || {
        let mut packet = [0u8; 600];
        // SAFETY: it writes to `packet` alone.
        let read = unsafe { libc::recv(socket.as_raw_fd(), packet.as_mut_ptr().cast(), 600, 0) };
        packet[..usize::try_from(read).unwrap_or(0)].to_vec()
    };
    let (ready, ask, info, yes, no) = (&[1][..], b"\x02Password: ", b"\x04yes", &[6][..], &[7][..]);
    let hang = || {
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    };
    match fault.trim() {
        "never starts" => {}
        "ends" => say(ready),
        "crashes" => {
            say(ready);
            std::process::abort();
        }
        "crashes after the answer" => {
            say(ready);
            say(ask);
            answer();
            std::process::abort();
        }
        "hangs" => {
            say(ready);
            hang();
        }
        "yes too early" => {
            say(yes);
            hang();
        }
        "yes while it asks" => {
            say(ready);
            say(ask);
            say(b"\x03And? ");
            say(yes);
            hang();
        }
        "rubbish" => {
            say(ready);
            say(&[0xff; 64]);
            say(yes);
            hang();
        }
        "long" => {
            say(ready);
            say(&[6; 2000]);
            say(yes);
            hang();
        }
        "a yes with more to it" => {
            say(ready);
            say(b"\x06yes");
            say(yes);
            hang();
        }
        "yes after no" => {
            say(ready);
            say(ask);
            answer();
            say(info);
            say(no);
            say(yes);
            hang();
        }
        "asks more" => {
            say(ready);
            say(ask);
            let first = answer();
            say(b"\x02Code: ");
            let second = answer();
            let given = [&first[1..], b"\n", &second[1..], b"\n"].concat();
            std::fs::write(directory.join(GIVEN), given).expect("write");
            say(if second == b"\x0942" { yes } else { no });
        }
        fault => panic!("{fault}"),
    }
}

/// Keep the settings, until whoever has started this ends it.
fn be_the_registry() -> ExitCode {
    let (changes, changed) = crossbeam_channel::unbounded();
    let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema());
    let store = std::sync::Arc::new(std::sync::Mutex::new(store.expect("a store")));
    let _service = icedtea_registry::service::spawn(store, changed, changes).expect("the registry");
    loop {
        std::thread::park();
    }
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// How long anything may take.
const PATIENCE: Duration = Duration::from_secs(20);

fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A login: what outlives a compositor and a locker.
struct Session {
    directory: tempfile::TempDir,
    _bus: Killed,
    address: String,
    connection: Connection,
}

/// Run it to its end.
fn status_of(command: &mut Command) -> ExitStatus {
    let mut child = Killed(command.spawn().expect("spawn"));
    wait_for("its end", || child.0.try_wait().expect("wait"))
}

/// Says yes to `right` alone, and notes what it was given.
fn password_is(directory: &Path, right: &str) -> String {
    let script = directory.join("check");
    let given = directory.join(GIVEN);
    let text = format!(
        "#!/bin/sh\np=$(/usr/bin/tr -d '\\000')\nprintf '%s\\n' \"$p\" >> {}\n[ \"$p\" = '{right}' ]\n",
        given.display()
    );
    std::fs::write(&script, text).expect("write");
    format!(
        "auth [success=done default=ignore] pam_exec.so quiet expose_authtok /bin/sh {}\nauth required pam_deny.so\naccount required pam_permit.so\n",
        script.display()
    )
}

impl Session {
    /// One whose password is `ab1`.
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut bus = Killed(bus.expect("dbus-daemon"));
        let mut address = String::new();
        BufReader::new(bus.0.stdout.take().expect("piped"))
            .read_line(&mut address)
            .expect("the bus address");
        let address = address.trim().to_string();
        let builder = zbus::connection::Builder::address(address.as_str());
        let session = Self {
            connection: icedtea_bus::connect(builder).expect("connect to the bus"),
            directory,
            _bus: bus,
            address,
        };
        std::fs::create_dir(session.path(SERVICES)).expect("a directory");
        std::fs::create_dir(session.path("unit")).expect("a directory");
        session.set_service(&password_is(session.directory.path(), "ab1"));
        std::fs::create_dir_all(session.path("data/icedtea")).expect("a directory");
        let pictures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../session/assets/wallpapers");
        let installed = session.path("data/icedtea/wallpapers");
        std::os::unix::fs::symlink(pictures, installed).expect("a link");
        session
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn service(&self) -> PathBuf {
        self.path(SERVICES).join("icedtea-locker")
    }

    fn set_service(&self, text: &str) {
        std::fs::write(self.service(), text).expect("write");
    }

    fn set_fault(&self, fault: &str) {
        std::fs::write(self.path(FAULT), fault).expect("write");
    }

    fn command(&self, role: &str) -> Command {
        self.command_of(&std::env::current_exe().expect("this program"), role)
    }

    fn command_of(&self, program: &Path, role: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env(ROLE, role)
            .env(DIRECTORY, self.directory.path())
            .env("XDG_RUNTIME_DIR", self.directory.path())
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &self.address)
            .env("XDG_DATA_HOME", self.path("data"))
            .env("LANG", "en_US.UTF-8")
            .env_remove("LC_ALL")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY");
        command
    }

    /// A compositor, with where it is found.
    fn compositor(&self, outputs: u32) -> (Killed, String) {
        let mut command = self.command("compositor");
        command
            .env("ICEDTEA_REGISTRY_DB", self.path("registry.redb"))
            .env("RUNTIME_DIRECTORY", self.path("unit"))
            .env("WLR_BACKENDS", "headless")
            .env("WLR_HEADLESS_OUTPUTS", outputs.to_string())
            .env("WLR_RENDERER", "pixman")
            .env("LIBSEAT_BACKEND", "noop");
        let compositor = Killed(command.spawn().expect("spawn the compositor"));
        let socket = wait_for("the compositor", || self.call::<String>("WaylandDisplay"));
        let socket = self.path(&socket).to_string_lossy().into_owned();
        (compositor, socket)
    }

    fn registry(&self) -> Killed {
        let registry = Killed(
            self.command("registry")
                .spawn()
                .expect("spawn the registry"),
        );
        wait_for("the registry", || {
            self.set("corner_radius", &Value::Uint(3))
        });
        registry
    }

    /// Set something of the desktop's appearance.
    fn set(&self, key: &str, value: &Value) -> Option<()> {
        let mut bytes = Vec::new();
        value.encode(&mut bytes);
        let path = format!("/org/icedtea/appearance/{key}");
        let name = Some(icedtea_registry::REGISTRY_BUS_NAME);
        let at = icedtea_registry::REGISTRY_PATH;
        let interface = Some(icedtea_registry::REGISTRY_IFACE);
        let what = (path, value.tag().as_u8(), bytes);
        let reply = self
            .connection
            .call_method(name, at, interface, "Set", &what);
        reply.ok().map(|_| ())
    }

    fn call<T: serde::de::DeserializeOwned + zbus::Type>(&self, member: &str) -> Option<T> {
        let (name, path) = (Some(COMPOSITOR_BUS_NAME), COMPOSITOR_PATH);
        let interface = Some(COMPOSITOR_IFACE);
        let reply = self
            .connection
            .call_method(name, path, interface, member, &());
        reply.ok()?.body().deserialize().ok()
    }

    /// The locker, as the session daemon starts it.
    fn locker(&self, role: &str, is_locked: bool) -> Locker {
        self.locker_with(role, is_locked, |_| {})
    }

    fn locker_with(&self, role: &str, is_locked: bool, set: impl FnOnce(&mut Command)) -> Locker {
        let mut command = self.command(role);
        command.env("WAYLAND_DISPLAY", self.locker_display());
        if is_locked {
            command.env(LOCKED, "1");
        }
        set(&mut command);
        self.start(command)
    }

    fn locker_display(&self) -> PathBuf {
        let socket: String = self.call("LockerDisplay").expect("a socket for lockers");
        self.path(&socket)
    }

    fn start(&self, mut command: Command) -> Locker {
        let mut locker = Killed(
            command
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn the locker"),
        );
        let mut stderr = locker.0.stderr.take().expect("piped");
        let (tell, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut said = Vec::new();
            let _ = stderr.read_to_end(&mut said);
            let _ = tell.send(String::from_utf8_lossy(&said).into_owned());
        });
        Locker {
            process: locker,
            said,
        }
    }

    fn is_locked(&self) -> bool {
        let (is_locked, _): (bool, u8) = self.call("LockScreen").expect("the lock's state");
        is_locked
    }

    /// And until keys count, which is once each output has shown it.
    fn wait_until_shown(&self) {
        wait_for("the lock screen", || {
            let shown = (true, LockScreenState::Shown as u8);
            let is_shown = self.call("LockScreen") == Some(shown);
            (is_shown && self.call("IsLocked") == Some(true)).then_some(())
        });
    }

    fn wait_until_unlocked(&self) {
        wait_for("the unlock", || (!self.is_locked()).then_some(()));
    }

    fn given(&self) -> Vec<String> {
        let given = std::fs::read_to_string(self.path(GIVEN)).unwrap_or_default();
        given.lines().map(str::to_string).collect()
    }
}

struct Locker {
    process: Killed,
    said: std::sync::mpsc::Receiver<String>,
}

impl Locker {
    fn wait(&mut self) -> ExitStatus {
        wait_for("the locker's end", || {
            self.process.0.try_wait().expect("wait")
        })
    }

    /// Wait for its end, and return that and what it and its children have said.
    fn end(mut self) -> (ExitStatus, String) {
        let status = self.wait();
        // It ends when all that it has started has ended as well.
        let said = self.said.recv_timeout(PATIENCE);
        (status, said.expect("a child of the locker is left"))
    }

    fn kill(mut self) -> String {
        self.process.0.kill().expect("kill");
        self.end().1
    }

    fn id(&self) -> u32 {
        self.process.0.id()
    }
}

/// Someone at the keyboard, who sees the screen. The keyboard is the seat's only one: a locker that
/// was there before it does not hear the first keys.
struct User {
    keyboard: VirtualKeyboardClient,
    camera: ScreencopyClient,
}

impl User {
    fn new(socket: &str) -> Self {
        // No other program's keyboard is to count while it is locked.
        let (directory, name) = socket.rsplit_once('/').expect("a path");
        let lockers = format!("{directory}/icedtea-locker-{name}");
        wait_for("the socket for lockers", || {
            std::os::unix::net::UnixStream::connect(&lockers).ok()
        });
        Self {
            keyboard: VirtualKeyboardClient::spawn(&lockers),
            camera: ScreencopyClient::spawn(socket),
        }
    }

    fn types(&mut self, text: &str) {
        for typed in text.chars() {
            let is_shifted = typed.is_ascii_uppercase();
            let key = match typed.to_ascii_lowercase() {
                '\n' => ENTER,
                '\u{1b}' => ESC,
                '\u{8}' => BACKSPACE,
                '0' => 11,
                digit @ '1'..='9' => u32::from(digit) - u32::from('1') + 2,
                letter => {
                    let rows = [(16, "qwertyuiop"), (30, "asdfghjkl"), (44, "zxcvbnm")];
                    let find = |(first, row): (u32, &str)| {
                        Some(first + u32::try_from(row.find(letter)?).ok()?)
                    };
                    rows.into_iter().find_map(find).expect("a key for it")
                }
            };
            if is_shifted {
                self.keyboard.key_down(SHIFT);
            }
            self.keyboard.key_press(key);
            if is_shifted {
                self.keyboard.key_up(SHIFT);
            }
            self.keyboard.pump();
        }
    }

    /// Wait until the field has this colour.
    fn sees(&mut self, what: &str, tone: [u8; 3]) {
        wait_for(what, || {
            (tone_of(&self.camera.capture()) == Some(tone)).then_some(())
        });
    }

    /// Unlock with the right password, and be sure that it was that.
    fn gets_in(&mut self, session: &Session, locker: Locker) -> String {
        assert!(session.is_locked());
        self.types("ab1\n");
        session.wait_until_unlocked();
        let (status, said) = locker.end();
        assert!(status.success(), "{status}: {said}");
        said
    }
}

/// The colour of the field's border, if the lock screen is there.
fn tone_of(frame: &CapturedFrame) -> Option<[u8; 3]> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    if frame.rgb(1, 1) != BEHIND || frame.rgb(width - 2, height - 2) != BEHIND {
        return None;
    }
    Some(frame.rgb(width / 2, (height - FIELD.1) / 2))
}

fn the_right_password_unlocks_and_no_other() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let locker = session.locker("locker", false);
    session.wait_until_shown();
    user.sees("the lock screen", IDLE);
    user.types("ab");
    user.sees("that it is awake", READY);
    user.types("\u{8}\u{8}");
    let first = Instant::now();
    user.types("ab2\n");
    user.sees("that it was wrong", WRONG);
    assert!(session.is_locked());
    // The longest password there is, and one that begins with the right one.
    user.types("ab1x\n");
    wait_for("the second", || (session.given().len() == 2).then_some(()));
    assert!(first.elapsed() >= Duration::from_secs(2), "it did not wait");
    user.sees("that it was wrong", WRONG);
    assert!(session.is_locked());
    user.gets_in(&session, locker);
    assert_eq!(session.given(), ["ab2", "ab1x", "ab1"]);
    assert!(!session.path("icedtea-locker").exists(), "it has worked");
    assert_eq!(tone_of(&user.camera.capture()), None);
}

fn whatever_is_typed_arrives_as_it_is() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let locker = session.locker("locker", false);
    session.wait_until_shown();
    let long = "Qz7".repeat(170);
    user.types("aBc");
    user.types("\u{1b}");
    // Nobody types as fast as a program, whose keys would fill the locker's socket.
    for part in long.as_bytes().chunks(30) {
        user.types(str::from_utf8(part).expect("letters"));
        std::thread::sleep(Duration::from_millis(100));
    }
    user.types("\n");
    wait_for("the password", || {
        (session.given() == [long.clone()]).then_some(())
    });
    // Typed ahead, while PAM takes its time.
    user.types("ab1\n");
    session.wait_until_unlocked();
    assert!(locker.end().0.success());
}

// Mutation checks: do not look for the file, or do not start PAM.
fn nobody_locks_what_nobody_can_unlock() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let check = |set: fn(&mut Command)| {
        let mut command = session.command("locker");
        set(command.arg("--check").stderr(Stdio::null()));
        status_of(&mut command).code()
    };
    assert_eq!(check(|_| {}), Some(0), "control");
    std::fs::remove_file(session.service()).expect("remove");
    for text in [
        None,
        Some("auth include nowhere\n"),
        Some("auth nonsense\n"),
    ] {
        if let Some(text) = text {
            session.set_service(text);
        }
        // The daemon goes by it.
        let cannot = Some(i32::from(CANNOT_UNLOCK));
        assert_eq!(check(|_| {}), cannot, "{text:?}");
        let (status, said) = session.locker("locker", false).end();
        assert_eq!(status.code(), cannot, "{said}");
        assert!(said.contains("not locked"), "{said}");
        assert!(!session.is_locked());
    }
    // One that does not answer.
    std::fs::remove_file(session.service()).expect("remove");
    assert!(status_of(Command::new("mkfifo").arg(session.service())).success());
    assert_eq!(check(|_| {}), Some(i32::from(NO_ANSWER)));
    let mut user = User::new(&socket);
    let locker = session.locker("locker", false);
    session.wait_until_shown();
    std::fs::remove_file(session.service()).expect("remove");
    session.set_service(&password_is(session.directory.path(), "ab1"));
    user.gets_in(&session, locker);
}

/// `pam_faillock`, in a stack like Arch's, says no to the right one as well.
// Mutation check: go by its status alone.
fn a_locked_account_does_not_make_a_password_wrong() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let counts = session.path("counts");
    std::fs::create_dir(&counts).expect("a directory");
    let faillock = |action: &str| {
        let counts = counts.display();
        format!(
            "pam_faillock.so {action} dir={counts} deny=1 unlock_time=600 even_deny_root root_unlock_time=600\n"
        )
    };
    let password = password_is(session.directory.path(), "ab1");
    let check = password.lines().next().expect("a line");
    let check = check.replace(
        "[success=done default=ignore]",
        "[success=2 default=ignore]",
    );
    session.set_service(&format!(
        "auth required {}{check}\nauth optional {}auth requisite pam_deny.so\nauth required {}account required pam_permit.so\n",
        faillock("preauth"),
        faillock("authfail"),
        faillock("authsucc"),
    ));
    let mut user = User::new(&socket);
    let _locker = session.locker("locker", false);
    session.wait_until_shown();
    user.types("ab2\n");
    user.sees("that it was wrong", WRONG);
    user.types("ab1\n");
    wait_for("the second", || (session.given().len() == 2).then_some(()));
    user.sees("that it was not checked", NOT_CHECKED);
    assert!(session.is_locked());
}

/// Whoever can take the file away has no way in, and is let in by the password once it is back.
fn a_locked_session_stays_so_without_pams_file() {
    let session = Session::new();
    let (compositor, _) = session.compositor(1);
    let locker = session.locker("locker", false);
    session.wait_until_shown();
    let service = std::fs::read_to_string(session.service()).expect("read");
    std::fs::remove_file(session.service()).expect("remove");
    drop(compositor);
    let (status, said) = locker.end();
    assert_eq!(status.code(), Some(1), "{said}");
    wait_for("the bus to notice", || {
        session.call::<bool>("IsLocked").is_none().then_some(())
    });
    let (_compositor, socket) = session.compositor(1);
    assert!(session.is_locked());
    let mut user = User::new(&socket);
    let locker = session.locker("locker", true);
    session.wait_until_shown();
    // Without its file, PAM cannot start, or goes by one that says no to everyone.
    let other = session.path(SERVICES).join("other");
    for text in [None, Some("auth required pam_deny.so\n")] {
        if let Some(text) = text {
            std::fs::write(&other, text).expect("write");
        }
        user.types("ab1\n");
        user.sees("that it was not checked", NOT_CHECKED);
        assert!(session.is_locked() && session.given().is_empty());
        user.types("\u{1b}");
        user.sees("the clock", IDLE);
    }
    session.set_service(&service);
    let said = user.gets_in(&session, locker);
    let file = session.service();
    assert!(said.contains(&*file.to_string_lossy()), "{said}");
}

/// The journal may be gone, and whoever writes to it is ended by that.
// Mutation check: say it without a look at the signal.
fn an_answer_comes_without_a_journal() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    let mut command = session.command("locker");
    command.env("WAYLAND_DISPLAY", session.locker_display());
    let mut locker = Killed(command.stderr(writer).spawn().expect("spawn the locker"));
    session.wait_until_shown();
    user.types("ab2\n");
    user.sees("that it was wrong", WRONG);
    user.types("ab1\n");
    session.wait_until_unlocked();
    let status = wait_for("its end", || locker.0.try_wait().expect("wait"));
    assert!(status.success());
}

/// An upgrade takes the program away, or puts another in its place, while it is locked.
// Mutation check: start `--ask` by the path of the program.
fn a_program_that_is_replaced_still_unlocks() {
    for is_replaced in [false, true] {
        let session = Session::new();
        let (_compositor, socket) = session.compositor(1);
        let mut user = User::new(&socket);
        let program = session.path("locker");
        let this = std::env::current_exe().expect("this program");
        std::fs::copy(this, &program).expect("copy");
        let mut command = session.command_of(&program, "locker");
        command.env("WAYLAND_DISPLAY", session.locker_display());
        let locker = session.start(command);
        session.wait_until_shown();
        std::fs::remove_file(&program).expect("remove");
        if is_replaced {
            std::fs::copy("/bin/false", &program).expect("copy");
        }
        user.gets_in(&session, locker);
    }
}

fn no_fault_of_a_try_unlocks() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let mut locker = session.locker("locker", false);
    session.wait_until_shown();
    for (fault, tone) in [
        ("ends", NOT_CHECKED),
        ("crashes", NOT_CHECKED),
        ("crashes after the answer", NOT_CHECKED),
        ("hangs", BUSY),
        ("yes too early", NOT_CHECKED),
        ("yes while it asks", NOT_CHECKED),
        ("rubbish", NOT_CHECKED),
        ("long", NOT_CHECKED),
        ("a yes with more to it", NOT_CHECKED),
        ("yes after no", WRONG),
    ] {
        session.set_fault(fault);
        // First what came of the one before is gone, or it would pass for what comes of this one.
        user.types("\u{1b}x");
        user.sees("that it is ready again", READY);
        user.types("\n");
        user.sees(fault, tone);
        assert!(session.is_locked(), "{fault}");
        if tone == BUSY {
            // It has no answer yet.
            user.types("\u{1b}");
            user.sees("that it was given up", READY);
        }
        assert!(locker.process.0.try_wait().expect("wait").is_none());
    }
    std::fs::remove_file(session.path(FAULT)).expect("remove");
    user.gets_in(&session, locker);
    assert_eq!(session.given(), ["ab1"]);
}

fn a_further_question_is_asked() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let locker = session.locker("locker", false);
    session.wait_until_shown();
    session.set_fault("asks more");
    user.types("ab1\n");
    user.sees("the question", ASKED);
    user.types("41\n");
    user.sees("that it was wrong", WRONG);
    assert!(session.is_locked());
    user.types("ab1\n");
    user.sees("the question", ASKED);
    user.types("42\n");
    session.wait_until_unlocked();
    assert!(locker.end().0.success());
    assert_eq!(session.given(), ["ab1", "42"]);
}

/// As after an upgrade that took a library away: the one that is installed now is to be started.
fn a_try_that_never_starts_ends_the_locker() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let locker = session.locker("locker", true);
    session.wait_until_shown();
    session.set_fault("never starts");
    user.types("ab1\n");
    user.sees("that it was not checked", NOT_CHECKED);
    user.types("ab1\n");
    let (status, said) = locker.end();
    assert_eq!(status.code(), Some(1), "{said}");
    assert!(session.is_locked());
}

fn a_locker_that_is_killed_leaves_it_locked() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let mut is_locked = false;
    // While it starts, wherever that is.
    for after in [0, 2, 5, 10, 20, 40, 80] {
        let locker = session.locker("locker", is_locked);
        std::thread::sleep(Duration::from_millis(after));
        locker.kill();
        assert!(session.is_locked() || !is_locked, "after {after} ms");
        is_locked = session.is_locked();
    }
    // PAM itself hangs, in the real `--ask`, which is not to outlive the locker.
    session.set_service("auth required pam_exec.so quiet /bin/sleep 60\n");
    let locker = session.locker("locker", is_locked);
    session.wait_until_shown();
    user.types("ab1\n");
    user.sees("that it checks", BUSY);
    wait_for("the try", || (others_of(&session) == 1).then_some(()));
    drop(locker);
    wait_for("the end of the try", || {
        (others_of(&session) == 0).then_some(())
    });
    assert!(session.is_locked());
    is_locked = true;
    session.set_service(&password_is(session.directory.path(), "ab1"));
    let states: [fn(&mut User); 3] = [
        |_| {},
        |user| {
            user.types("ab");
            user.sees("the field", READY);
        },
        |user| {
            user.types("ab1\n");
            user.sees("that it checks", BUSY);
        },
    ];
    session.set_fault("hangs");
    for state in states {
        let locker = session.locker("locker", is_locked);
        session.wait_until_shown();
        state(&mut user);
        locker.kill();
        is_locked = true;
        assert!(session.is_locked());
        wait_for("the end of its lock screen", || {
            let (locked, screen): (bool, u8) = session.call("LockScreen")?;
            assert!(locked);
            (screen != LockScreenState::Shown as u8).then_some(())
        });
        let seen = user.camera.capture();
        let black = [0, 0, 0];
        assert!(
            [black, BEHIND].contains(&seen.rgb(1, 1)),
            "the desktop shows"
        );
    }
    std::fs::remove_file(session.path(FAULT)).expect("remove");
    let locker = session.locker("locker", true);
    session.wait_until_shown();
    user.gets_in(&session, locker);
}

/// The user's own compose table is on a mount that does not answer. So each start hangs, once the
/// session is locked, even if whoever starts it ignores and blocks every signal.
// Mutation checks: leave out the alarm, or what is done about its signal, or the plain version.
fn the_third_start_does_without_what_may_hang() {
    let session = Session::new();
    let (compositor, _) = session.compositor(1);
    let table = session.path("compose");
    assert!(status_of(Command::new("mkfifo").arg(&table)).success());
    // It is looked for in each of these, one after the other.
    for name in [".XCompose", "XCompose"] {
        assert!(status_of(Command::new("mkfifo").arg(session.path(name))).success());
    }
    let start = |is_locked| {
        session.locker_with("deaf locker", is_locked, |command| {
            command
                .env("XCOMPOSEFILE", &table)
                .env("XDG_CONFIG_HOME", session.directory.path())
                .env("HOME", session.directory.path());
        })
    };
    let hung = start(false);
    let (status, said) = hung.end();
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    assert_eq!(signal, Some(libc::SIGALRM), "{said}");
    assert!(session.is_locked());
    // A connection that is lost does not count as an end that is not its own.
    let second = session.locker("locker", true);
    session.wait_until_shown();
    drop(compositor);
    assert_eq!(second.end().0.code(), Some(1));
    wait_for("the bus to notice", || {
        session.call::<bool>("IsLocked").is_none().then_some(())
    });
    let (_compositor, socket) = session.compositor(1);
    // Nor does the check.
    assert!(status_of(session.command("locker").arg("--check")).success());
    let mut user = User::new(&socket);
    let third = start(true);
    session.wait_until_shown();
    user.sees("the plain version", IDLE);
    let said = user.gets_in(&session, third);
    assert!(said.contains("plain"), "{said}");
    let next = session.locker("locker", false);
    session.wait_until_shown();
    assert!(!next.kill().contains("plain"), "it starts anew");
}

/// Whoever has the lock keeps it from another, who has not unlocked anything.
fn a_start_that_is_refused_counts() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let first = session.locker("locker", false);
    session.wait_until_shown();
    let refused = session.locker_with("locker", true, |command| {
        command.env("WAYLAND_DISPLAY", &socket);
    });
    assert_eq!(refused.end().0.code(), Some(1));
    let count = std::fs::read_to_string(session.path("icedtea-locker"));
    assert_eq!(count.expect("the count"), "2");
    user.gets_in(&session, first);
}

/// With the fonts, the clock and `--look`, and without.
fn nothing_of_a_password_is_left_or_said() {
    for role in ["locker", FULL] {
        leaves_nothing_of_a_password(role);
    }
}

fn leaves_nothing_of_a_password(role: &str) {
    let is_full = role == FULL;
    let session = Session::new();
    let _registry = is_full.then(|| session.registry());
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let locker = session.locker_with(role, false, |command| {
        command
            .env("WAYLAND_DEBUG", "1")
            .env("RUST_LOG", "trace")
            .env("RUST_BACKTRACE", "1");
    });
    session.wait_until_shown();
    let marker = "Xylophon7Quagga";
    let Some(before) = memory_has(locker.id(), "icedtea-locker") else {
        skip_without_rights();
        return;
    };
    assert!(before, "control: its memory can be searched");
    assert_eq!(memory_has(locker.id(), marker), Some(false));
    let sees = |user: &mut User, what: &str, tone| {
        if !is_full {
            user.sees(what, tone);
        }
    };
    if is_full {
        user.finds("the picture", &[(CORNER, |color| color != BEHIND)]);
    }
    let tries = || {
        let looks = looks_of(&locker);
        let mut tries = tries_of(&locker);
        tries.retain(|it| !looks.contains(it));
        tries
    };
    // It has no part in it, at any time.
    let look_knows_nothing = || {
        let looks = looks_of(&locker);
        assert_eq!(looks.len(), usize::from(is_full), "--look");
        for look in looks {
            assert_eq!(memory_has(look, "--look"), Some(true), "control");
            assert_eq!(memory_has(look, marker), Some(false), "--look");
        }
    };
    let typed = |user: &mut User| {
        user.types(marker);
        sees(user, "the field", READY);
        wait_for("the control: it is there", || {
            memory_has(locker.id(), marker).filter(|has| *has)
        });
        look_knows_nothing();
    };
    let is_gone = |how: &str| {
        wait_for(how, || memory_has(locker.id(), marker).filter(|has| !has));
    };
    user.types("a");
    typed(&mut user);
    user.types("\u{1b}");
    is_gone("Esc");
    typed(&mut user);
    user.types("\n");
    sees(&mut user, "that it was wrong", WRONG);
    is_gone("a wrong try");
    wait_for("the end of what asked PAM", || {
        tries().is_empty().then_some(())
    });
    session.set_fault("hangs");
    std::thread::sleep(Duration::from_secs(2));
    typed(&mut user);
    user.types("\n");
    sees(&mut user, "that it checks", BUSY);
    wait_for("a try", || tries().pop());
    assert_eq!(
        memory_has(locker.id(), marker),
        Some(true),
        "it waits for PAM"
    );
    user.types("\u{1b}");
    sees(&mut user, "that it was given up", READY);
    is_gone("a try that was given up");
    look_knows_nothing();
    std::fs::remove_file(session.path(FAULT)).expect("remove");
    assert_eq!(core_limits(locker.id()), ["0", "0"]);
    let said = user.gets_in(&session, locker);
    for word in [marker, "wl_keyboard", "Xylo"] {
        assert!(!said.contains(word), "{said}");
    }
}

/// Only who may read everything may read the memory of a locker.
fn skip_without_rights() {
    let own = capabilities(None).expect("its own rights");
    let may_read = own.effective.contains(CapabilitySet::SYS_PTRACE);
    assert!(!may_read, "it should have been read");
    eprintln!("LEXSKIP: this user may not read the locker's memory");
}

/// The limit of what a user may lock may be used up.
// Mutation check: go no further once that fails.
fn a_password_that_may_be_swapped_is_still_not_dumped() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let locker = session.locker_with("locker", false, |command| {
        let set = || {
            let none = Rlimit {
                current: Some(0),
                maximum: Some(0),
            };
            setrlimit(Resource::Memlock, none)?;
            drop_privileges()
        };
        // SAFETY: these are three system calls, which allocate nothing.
        unsafe { command.pre_exec(set) };
    });
    session.wait_until_shown();
    let Ok(maps) = std::fs::read_to_string(format!("/proc/{}/smaps", locker.id())) else {
        skip_without_rights();
        return;
    };
    // Two that are next to each other are one to the kernel.
    let (mut kept, mut size) = (0, 0);
    for line in maps.lines() {
        if let Some(line) = line.strip_prefix("Size:") {
            let number = line.split_whitespace().next().expect("a size");
            size = number.parse::<usize>().expect("a number") * 1024;
        } else if let Some(flags) = line.strip_prefix("VmFlags:") {
            let has = |flag| flags.split_whitespace().any(|it| it == flag);
            assert!(!has("lo"), "control: nothing can be locked");
            if has("wf") {
                assert!(has("dd"), "{flags}");
                kept += size;
            }
        }
    }
    // What is typed, and what is given to PAM.
    assert_eq!(kept, 2 * rustix::param::page_size());
    let said = user.gets_in(&session, locker);
    assert_eq!(said.matches("out of the swap").count(), 2, "{said}");
}

/// The softer and the harder limit of what a dump of it may take.
fn core_limits(process: u32) -> [String; 2] {
    let limits = std::fs::read_to_string(format!("/proc/{process}/limits"));
    let limits = limits.expect("its limits");
    let core = limits
        .lines()
        .find_map(|line| line.strip_prefix("Max core file size"));
    let mut core = core
        .expect("a limit")
        .split_whitespace()
        .map(str::to_string);
    std::array::from_fn(|_| core.next().expect("a number"))
}

/// Each `--ask` that this locker has started and that is there still.
fn tries_of(locker: &Locker) -> Vec<u32> {
    let parent = locker.id().to_string();
    let processes = std::fs::read_dir("/proc").expect("/proc").flatten();
    let number = |process: std::fs::DirEntry| {
        let stat = std::fs::read_to_string(process.path().join("stat")).ok()?;
        // What is before that is the name, which may have anything in it.
        let (_, rest) = stat.rsplit_once(')')?;
        let mut rest = rest.split_whitespace();
        // What has ended, and waits to be asked how, has no memory any more.
        let is_one = rest.next()? != "Z" && rest.next()? == parent;
        is_one.then(|| process.file_name().to_str()?.parse().ok())?
    };
    processes.filter_map(number).collect()
}

/// Tests may run as the root of a namespace of their own, who may read everything. Here nobody has
/// any privilege, as in a session.
fn other_programs_do_not_read_its_memory() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    // It has the password, and says nothing for a while.
    session.set_service("auth required pam_exec.so quiet expose_authtok /bin/sleep 30\n");
    let locker = session.locker_with("locker", false, drop_privileges_in);
    session.wait_until_shown();
    user.types("ab1\n");
    user.sees("that it checks", BUSY);
    let ask = wait_for("--ask", || tries_of(&locker).first().copied());
    let mut open = Command::new("sleep");
    open.arg("60");
    drop_privileges_in(&mut open);
    let open = Killed(open.spawn().expect("spawn sleep"));
    let is_read = |process: u32| {
        let reader = std::thread::spawn(move || {
            drop_privileges().expect("drop them");
            std::fs::read(format!("/proc/{process}/environ")).is_ok()
        });
        reader.join().expect("the reader")
    };
    wait_for("the control", || is_read(open.0.id()).then_some(()));
    assert!(!is_read(locker.id()));
    // It is as open as any other until its first line has run.
    wait_for("--ask to be private", || (!is_read(ask)).then_some(()));
    assert_eq!(core_limits(ask), ["0", "0"]);
}

fn drop_privileges_in(command: &mut Command) {
    // SAFETY: these are two system calls, which allocate nothing.
    unsafe { command.pre_exec(drop_privileges) };
}

/// Of this thread, for good, whatever it starts.
fn drop_privileges() -> std::io::Result<()> {
    // Who may not set this is not root, and gets none back.
    let _ = set_capabilities_secure_bits(CapabilitiesSecureBits::NO_ROOT);
    let none = CapabilitySets {
        effective: CapabilitySet::empty(),
        permitted: CapabilitySet::empty(),
        inheritable: CapabilitySet::empty(),
    };
    Ok(set_capabilities(None, none)?)
}

/// Whether `text` is anywhere in the memory of that process, or `None` if that cannot be read.
fn memory_has(process: u32, text: &str) -> Option<bool> {
    let maps = std::fs::read_to_string(format!("/proc/{process}/maps")).ok()?;
    let memory = std::fs::File::open(format!("/proc/{process}/mem")).ok()?;
    let mut has = false;
    for line in maps.lines() {
        let mut fields = line.split_whitespace();
        let (range, rights) = (fields.next()?, fields.next()?);
        if !rights.starts_with("rw") {
            continue;
        }
        let (start, end) = range.split_once('-')?;
        let start = u64::from_str_radix(start, 16).ok()?;
        let end = u64::from_str_radix(end, 16).ok()?;
        let mut bytes = vec![0; usize::try_from(end - start).ok()?];
        if memory.read_exact_at(&mut bytes, start).is_ok() {
            has |= bytes
                .windows(text.len())
                .any(|part| part == text.as_bytes());
        }
    }
    Some(has)
}

/// Some modules count wrong tries until they are asked about the account. Whatever they say, the
/// session is open.
fn the_account_is_asked_after_the_unlock() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let auth = password_is(session.directory.path(), "ab1");
    let auth = auth.replace("account required pam_permit.so\n", "");
    let asked = session.path("asked");
    for (ending, is_asked) in [("sleep 1; touch", true), ("exec sleep 30 #", false)] {
        let script = session.path("account");
        let text = format!("#!/bin/sh\n{ending} {}\nexit 1\n", asked.display());
        std::fs::write(&script, text).expect("write");
        session.set_service(&format!(
            "{auth}account required pam_exec.so quiet /bin/sh {}\n",
            script.display()
        ));
        let mut locker = session.locker("locker", false);
        session.wait_until_shown();
        user.types("ab1\n");
        session.wait_until_unlocked();
        assert!(locker.wait().success());
        assert!(!asked.exists(), "it was waited for");
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(asked.exists(), is_asked);
        let _ = std::fs::remove_file(&asked);
        assert_eq!(others_of(&session), 0, "one is left");
    }
}

/// How many processes there are that are lockers of this test.
fn others_of(session: &Session) -> usize {
    let needle = format!("{DIRECTORY}={}", session.directory.path().display());
    let processes = std::fs::read_dir("/proc").expect("/proc").flatten();
    let is_one = |process: &std::fs::DirEntry| {
        let read = |what: &str| std::fs::read(process.path().join(what)).unwrap_or_default();
        let is_ask = read("cmdline").windows(5).any(|part| part == b"--ask");
        let variables = read("environ");
        let mut variables = variables.split(|byte| *byte == 0);
        is_ask && variables.any(|variable| variable == needle.as_bytes())
    };
    processes.filter(is_one).count()
}

fn each_output_has_the_field() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(2);
    let mut user = User::new(&socket);
    let locker = session.locker("locker", false);
    session.wait_until_shown();
    let shows = |user: &mut User, what: &str, count: usize, tone| {
        wait_for(what, || {
            let frames = user.camera.capture_all();
            let is_so = frames.iter().all(|frame| tone_of(frame) == Some(tone));
            (frames.len() == count && is_so).then_some(())
        });
    };
    shows(&mut user, "both", 2, IDLE);
    user.types("ab");
    shows(&mut user, "both, awake", 2, READY);
    let names: Vec<_> = OutputManagerClient::outputs(&socket)
        .into_iter()
        .map(|output| output.name)
        .collect();
    OutputManagerClient::apply(&socket, &names[0], OutputChange::Disable);
    user.camera = ScreencopyClient::spawn(&socket);
    shows(&mut user, "the one that is left", 1, READY);
    OutputManagerClient::apply(&socket, &names[0], OutputChange::Enable);
    user.camera = ScreencopyClient::spawn(&socket);
    shows(&mut user, "both again", 2, READY);
    OutputManagerClient::apply(&socket, &names[1], OutputChange::Resize(800, 600));
    shows(&mut user, "one of another size", 2, READY);
    user.types("1\n");
    session.wait_until_unlocked();
    assert!(locker.end().0.success());
    assert_eq!(session.given(), ["ab1"]);
}

fn a_try_has_little_of_what_the_locker_has() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let seen = session.path("seen");
    let script = session.path("look");
    let text = format!(
        "#!/bin/sh\ntr '\\000' '\\n' < /proc/$PPID/environ > {seen}\nls -l /proc/$PPID/fd > {seen}.fds\ngrep -E '^Sig(Blk|Ign)' /proc/$PPID/status > {seen}.signals\n",
        seen = seen.display()
    );
    std::fs::write(&script, text).expect("write");
    let look = format!(
        "auth optional pam_exec.so quiet /bin/sh {}\n",
        script.display()
    );
    session.set_service(&(look + &password_is(session.directory.path(), "ab1")));
    let locker = session.locker_with("deaf locker", false, |command| {
        command.env("SECRET_OF_MINE", "1").env("LD_PRELOAD", "");
    });
    session.wait_until_shown();
    user.gets_in(&session, locker);
    let variables = std::fs::read_to_string(&seen).expect("its environment");
    let mut names: Vec<_> = variables
        .lines()
        .filter_map(|line| Some(line.split_once('=')?.0))
        .filter(|name| !KEPT.contains(name) && !name.starts_with("LC_"))
        .collect();
    names.sort_unstable();
    let known = ["HOME", "LANG", "PATH", "USER", "XDG_RUNTIME_DIR"];
    assert!(names.contains(&"PATH"), "control: {variables}");
    assert!(names.iter().all(|name| known.contains(name)), "{names:?}");
    // The standard three, one to the locker, and one of `pam_exec`'s own, for the password.
    let descriptors = std::fs::read_to_string(session.path("seen.fds")).expect("its files");
    let count = descriptors.matches(" -> ").count();
    assert_eq!(count, 5, "{descriptors}");
    let signals = std::fs::read_to_string(session.path("seen.signals")).expect("its signals");
    for line in signals.lines() {
        let mask = line.split_whitespace().nth(1).expect("a mask");
        assert_eq!(u64::from_str_radix(mask, 16), Ok(0), "{signals}");
    }
}

/// On an output of 1280 by 720: a place in the empty field, one on its button, and the first dot.
const EMPTY: (usize, usize) = (700, 388);
const BUTTON: (usize, usize) = (782, 386);
const DOT: (usize, usize) = (476, 400);

type Place = ((usize, usize), fn([u8; 3]) -> bool);

impl User {
    /// Wait until each of these places has a colour that fits.
    fn finds(&mut self, what: &str, places: &[Place]) {
        let mut last = Vec::new();
        let deadline = Instant::now() + PATIENCE;
        loop {
            let frame = self.camera.capture();
            let has = places.iter().map(|((x, y), _)| frame.rgb(*x, *y));
            last.clear();
            last.extend(has);
            if last
                .iter()
                .zip(places)
                .all(|(color, (_, fits))| fits(*color))
            {
                return;
            }
            assert!(Instant::now() < deadline, "timed out: {what}: {last:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn is_white(color: [u8; 3]) -> bool {
    color == [255; 3]
}

fn is_bright(color: [u8; 3]) -> bool {
    color.iter().all(|part| *part > 180)
}

fn is_dim(color: [u8; 3]) -> bool {
    color.iter().all(|part| (60..120).contains(part))
}

fn is_dark(color: [u8; 3]) -> bool {
    color.iter().all(|part| *part < 50)
}

fn is_red([r, g, b]: [u8; 3]) -> bool {
    r > 80 && g < 40 && b < 40
}

const CORNER: (usize, usize) = (1, 1);

fn it_looks_like_the_desktop_and_follows_it() {
    let session = Session::new();
    let _registry = session.registry();
    let set = |key, value: &str| session.set(key, &Value::Str(value.into())).expect("set");
    set("color_scheme", "light");
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let locker = session.locker(FULL, false);
    session.wait_until_shown();
    user.finds("the light picture", &[(CORNER, is_bright)]);
    user.types("a");
    user.finds(
        "a field with a dot on the dimmed picture",
        &[(CORNER, is_dim), (EMPTY, is_white), (DOT, is_dark)],
    );
    set("color_scheme", "dark");
    user.finds(
        "the dark one",
        &[(CORNER, is_dark), (EMPTY, is_dark), (DOT, is_bright)],
    );
    // One of the user's own, and one that is none.
    let own = session.path("own.png");
    let red = image::RgbImage::from_pixel(300, 200, image::Rgb([255, 0, 0]));
    red.save(&own).expect("save");
    set("wallpaper", own.to_str().expect("a path"));
    user.finds("the user's own", &[(CORNER, is_red)]);
    let damaged = session.path("damaged.png");
    std::fs::write(&damaged, b"\x89PNG\r\n\x1a\nno picture").expect("write");
    set("wallpaper", damaged.to_str().expect("a path"));
    set("color_scheme", "light");
    user.finds(
        "the last one, and the new colours",
        &[(CORNER, is_red), (EMPTY, is_white)],
    );
    // An output of another size has the picture as well, and the old one has not lost it.
    set("wallpaper", own.to_str().expect("a path"));
    OutputManagerClient::apply(&socket, "HEADLESS-1", OutputChange::Scale(2.0));
    // It is made smaller, to fit on what has 640 by 360 now, and is at its top.
    let field = (733, 335);
    user.finds(
        "it at another scale",
        &[(CORNER, is_red), (field, is_white)],
    );
    user.types("\u{8}");
    user.gets_in(&session, locker);
}

// Mutation checks: take any click for one on the button; take none for one.
fn a_click_wakes_it_and_one_on_the_button_unlocks() {
    let session = Session::new();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let mut pointer = VirtualPointerClient::spawn(session.locker_display().to_str().expect("text"));
    let mut click = |(x, y): (usize, usize)| {
        pointer.motion_absolute(x as f64, y as f64, 1280, 720);
        pointer.frame();
        for is_down in [true, false] {
            pointer.button(0x110, is_down);
            pointer.frame();
        }
    };
    let locker = session.locker(FULL, false);
    session.wait_until_shown();
    click((200, 200));
    let field = |color| color == [0x1a; 3];
    user.finds("the field", &[(EMPTY, field)]);
    user.types("ab1");
    user.finds("the dots", &[(DOT, is_bright)]);
    click(EMPTY);
    std::thread::sleep(Duration::from_millis(500));
    assert!(session.given().is_empty() && session.is_locked());
    click(BUTTON);
    session.wait_until_unlocked();
    assert!(locker.end().0.success());
    assert_eq!(session.given(), ["ab1"]);
}

/// The children of a locker that look for what it looks like.
fn looks_of(locker: &Locker) -> Vec<u32> {
    let children = format!("/proc/{0}/task/{0}/children", locker.id());
    let children = std::fs::read_to_string(children).expect("its children");
    let is_one = |child: &u32| {
        let line = std::fs::read(format!("/proc/{child}/cmdline")).unwrap_or_default();
        line.split(|byte| *byte == 0).any(|part| part == b"--look")
    };
    let children = children.split_whitespace();
    children
        .filter_map(|it| it.parse().ok())
        .filter(is_one)
        .collect()
}

fn signal(process: u32, signal: rustix::process::Signal) {
    let process = i32::try_from(process)
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    rustix::process::kill_process(process.expect("a process"), signal).expect("a signal");
}

fn a_look_that_fails_does_not_keep_anyone_out() {
    let session = Session::new();
    let _registry = session.registry();
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let locker = session.locker(FULL, false);
    session.wait_until_shown();
    user.finds("the picture", &[(CORNER, |color| color != BEHIND)]);
    let one = |but: Option<u32>| {
        wait_for("--look", || {
            let looks = looks_of(&locker);
            looks.into_iter().find(|look| Some(*look) != but)
        })
    };
    // One that ends is followed by the next, which sees what has changed.
    let first = one(None);
    signal(first, rustix::process::Signal::KILL);
    let second = one(Some(first));
    session
        .set("color_scheme", &Value::Str("light".into()))
        .expect("set");
    user.types("x");
    user.finds("the light field", &[(EMPTY, is_white)]);
    user.types("\u{8}");
    // And one that hangs is ended with the locker.
    let last = wait_for("--look", || looks_of(&locker).last().copied());
    let _ = second;
    signal(last, rustix::process::Signal::STOP);
    user.gets_in(&session, locker);
}

/// As on a mount that does not answer. The first `--look` hangs, and the second goes without it and
/// stays.
// Mutation check: ask the second one for the picture.
fn a_picture_that_never_comes_keeps_nothing_else_away() {
    let session = Session::new();
    let _registry = session.registry();
    let set = |key, value: &str| session.set(key, &Value::Str(value.into())).expect("set");
    let picture = session.path("picture.png");
    assert!(status_of(Command::new("mkfifo").arg(&picture)).success());
    set("wallpaper", picture.to_str().expect("a path"));
    let (_compositor, socket) = session.compositor(1);
    let mut user = User::new(&socket);
    let locker = session.locker(FULL, false);
    session.wait_until_shown();
    let first = wait_for("--look", || looks_of(&locker).pop());
    user.types("x");
    user.finds("the dark field", &[(EMPTY, is_dark)]);
    set("color_scheme", "light");
    // It is given up after 10 s, and the next is started 10 s later.
    let deadline = Instant::now() + Duration::from_secs(40);
    let second = loop {
        match looks_of(&locker).pop().filter(|look| *look != first) {
            Some(second) => break second,
            None => assert!(Instant::now() < deadline, "there is no other"),
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    user.finds("the light field", &[(EMPTY, is_white)]);
    std::thread::sleep(Duration::from_secs(12));
    assert_eq!(looks_of(&locker), [second]);
    user.types("\u{8}");
    user.gets_in(&session, locker);
}
