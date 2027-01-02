//! M6.1 Spec 2 end to end: an IME `commit_string` reaches a toolkit `Entry`
//! through the real compositor relay, and typing re-syncs surrounding text.
//!
//! The app runs on its own thread against the harness compositor (the
//! `app_frame_hook` shape); the test thread focuses the entry with a Tab,
//! drives composition through `InputMethodClient`, and asserts on the app's
//! model text plus the IME-side surrounding relay.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_harness::{
    Compositor, InputMethodClient, TestClient, TypingInputMethod, VirtualKeyboardClient,
    VirtualPointerClient,
};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::layout::Align;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::text_input::{ContentHint, ContentPurpose, Snapshot};
use icedtea_ui::view::builders::{ScrolledWindowExt as _, box_, entry, scrolled_window};
use icedtea_ui::view::{App, Cmd, View};
use icedtea_ui::wayland::BTN_LEFT;
use icedtea_ui::widgets::types::{Orientation, Policy};
use icedtea_ui::window::{Role, SurfaceSpec, Window};

/// Linux input-event keycodes (`KEY_A` for the typing half).
const KEY_A: u32 = 30;

#[derive(Clone, Debug, PartialEq)]
enum Msg {
    Changed(String),
}

#[derive(Debug, Clone)]
struct Model {
    text: String,
    seen: Arc<Mutex<Vec<String>>>,
}

fn update(model: &mut Model, msg: Msg) -> Cmd<Msg> {
    match msg {
        Msg::Changed(text) => {
            model.text = text.clone();
            model.seen.lock().expect("seen").push(text);
            Cmd::None
        }
    }
}

/// As wide as fields are, whatever is in it: one that grows is somewhere else with each text.
fn view(model: &Model) -> View<Msg> {
    let field = entry::<Msg>(&model.text)
        .id("ime_entry")
        .on_change(|text: &str| Msg::Changed(text.to_owned()));
    let field = scrolled_window(field).hscrollbar_policy(Policy::Never);
    // As high as the field is, or it has no height.
    let field = field.vscrollbar_policy(Policy::Never);
    let field = field.max_content_width(220).width_request(220);
    let field = field.halign(Align::Start);
    box_(Orientation::Vertical, [field])
}

fn poll_until(deadline: Instant, mut pred: impl FnMut() -> bool) -> bool {
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    pred()
}

fn open_window(socket_path: &std::path::Path, title: &str) -> Window {
    let spec = SurfaceSpec {
        role: Role::Toplevel,
        size: (240, 60),
        title: title.to_string(),
        app_id: "org.icedtea.ImeE2e".to_string(),
    };
    let sheet = CompiledSheet::compile(
        "window { background-color: #ffffff; } \
         entry { min-width: 200px; min-height: 28px; }",
    );
    Window::open_at_path(socket_path, spec, sheet, FontDatabase::new())
        .expect("the toolkit window opens against the harness compositor")
}

/// The `Window`-level half: `ime_enable`/`ime_sync`/`ime_disable` drive the
/// relay with no app and no focus dance in the loop. Bisects an
/// app-level failure (Tab/focus/routing) from a plumbing one.
#[test]
fn window_ime_calls_drive_the_relay() {
    let comp = Compositor::spawn();
    let mut window = open_window(&comp.socket_path(), "ime-plumbing");
    assert!(
        window.ime_ready(),
        "the toolkit window holds no text-input: the manager/seat pair never completed"
    );
    // An unmapped surface never takes keyboard focus, and without focus the
    // relay never enters: paint the first frame so the surface maps, then
    // pump until the `enter` lands, before which an enable does nothing.
    window.render().expect("the first frame paints");
    window.ime_enable(ContentHint::NONE.wire(), ContentPurpose::Normal.wire());
    let deadline = Instant::now() + Duration::from_secs(20);
    while !window.text_input_entered() {
        assert!(Instant::now() < deadline, "the text input never entered");
        let _ = window.pump(Some(Duration::from_millis(50)));
    }
    let socket = comp.socket.clone();
    let mut im = InputMethodClient::spawn(&socket);

    window.ime_enable(ContentHint::NONE.wire(), ContentPurpose::Normal.wire());
    window.ime_sync(Snapshot::new(
        "hello",
        5,
        Some(5),
        ContentHint::NONE,
        ContentPurpose::Normal,
        (10, 20, 2, 16),
    ));
    let _ = window.pump(Some(Duration::from_millis(500)));

    assert!(
        im.wait_until(|client| client
            .surroundings()
            .last()
            .is_some_and(|(text, cursor, anchor)| text == "hello" && (*cursor, *anchor) == (5, 5))),
        "the relay never got surrounding text, saw {:?}",
        im.surroundings()
    );
    assert!(
        im.content_types().last() == Some(&(0, 0)),
        "the relay never got the content type, saw {:?}",
        im.content_types()
    );
    assert!(comp.input_method_active(), "oracle: IME must be active");
    assert_eq!(
        im.dones(),
        1,
        "the session and its text are not one message"
    );

    // Of a long text the part around the caret, and the connection goes on: a message that is
    // longer than 4096 bytes ends it.
    // Mutation checks: send all of the text; of the title; of the app's name.
    for (unit, length) in [("a", 4095), ("a", 4096), ("ö", 4096), ("a€🍵", 60_000)] {
        let text = unit.repeat(length / unit.len());
        let middle = text.len() / unit.len() / 2 * unit.len();
        let (hint, purpose) = (ContentHint::NONE, ContentPurpose::Normal);
        let place = (10, 20, 2, 16);
        let from = Some(middle - 10 * unit.len());
        let snapshot = Snapshot::new(&text, middle, from, hint, purpose, place);
        window.ime_sync(snapshot);
        assert!(window.pump(Some(Duration::from_millis(500))).is_ok());
        let is_around = |(part, cursor, anchor): &(String, u32, u32)| {
            let (cursor, anchor) = (*cursor as usize, *anchor as usize);
            (3990..=4000).contains(&part.len())
                && text[..middle].ends_with(&part[..cursor])
                && text[middle..].starts_with(&part[cursor..])
                && part[anchor..cursor] == unit.repeat(10)
        };
        assert!(
            im.wait_until(|client| client.surroundings().last().is_some_and(is_around)),
            "{unit} {length}: {:?}",
            im.surroundings().last()
        );
    }
    for length in [4095, 4096, 60_000] {
        let title = format!("{length}{}", "€".repeat(length / 3));
        window.set_title(&title);
        let deadline = Instant::now() + Duration::from_secs(20);
        assert!(
            poll_until(deadline, || {
                assert!(window.pump(Some(Duration::from_millis(50))).is_ok());
                let windows = comp.snapshot().windows;
                windows.iter().any(|window| {
                    window.title.len() > 3990 && title.starts_with(window.title.as_str())
                })
            }),
            "{length}: the title never came"
        );
    }
    let name = "long.".repeat(12_000);
    let spec = SurfaceSpec {
        role: Role::Toplevel,
        size: (240, 60),
        title: name.clone(),
        app_id: name.clone(),
    };
    let sheet = CompiledSheet::compile("window { background-color: #ffffff; }");
    let other = Window::open_at_path(comp.socket_path(), spec, sheet, FontDatabase::new());
    drop(other.expect("a window with a long name opens"));

    window.ime_disable();
    let _ = window.pump(Some(Duration::from_millis(500)));
    assert!(
        im.wait_until(|client| client.deactivates() > 0),
        "the relay never deactivated"
    );
    assert!(!comp.input_method_active(), "oracle: IME must be idle");
}

// Mutation check: tell of a text before it is laid out.
#[test]
fn an_ime_commit_reaches_a_toolkit_entry_through_the_relay() {
    let compositor = Compositor::spawn();
    let socket_path = compositor.socket_path().to_path_buf();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_in = seen.clone();
    let frames: Arc<std::sync::atomic::AtomicUsize> =
        Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let frames_in = frames.clone();
    // The relay applies the entry's `enable` only to an entered text-input.
    // Publishing the enter lets the click wait for it instead of racing it.
    let text_input_entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let text_input_entered_in = text_input_entered.clone();
    // The live window's probe points, republished every frame: the click
    // below needs the entry's window-local centre.
    let points: Arc<Mutex<Vec<(String, i32, i32)>>> = Arc::new(Mutex::new(Vec::new()));
    let points_in = points.clone();

    std::thread::spawn(move || {
        let spec = SurfaceSpec {
            role: Role::Toplevel,
            size: (240, 60),
            title: "ime-e2e".to_string(),
            app_id: "org.icedtea.ImeE2e".to_string(),
        };
        let sheet = CompiledSheet::compile(
            "window { background-color: #ffffff; } \
             entry { min-width: 200px; min-height: 28px; }",
        );
        let Ok(window) = Window::open_at_path(&socket_path, spec, sheet, FontDatabase::new())
        else {
            return;
        };
        let _ = App::new(
            Model {
                text: String::new(),
                seen: seen_in,
            },
            update,
            view,
        )
        .on_frame(move |window| {
            frames_in.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            text_input_entered_in.store(
                window.text_input_entered(),
                std::sync::atomic::Ordering::SeqCst,
            );
            let mut published = points_in.lock().expect("points");
            published.clear();
            published.extend(
                window
                    .probe_points()
                    .into_iter()
                    .map(|point| (point.label, point.x, point.y)),
            );
        })
        .run(window);
    });

    // The app thread maps and frames before any click can mean anything.
    assert!(
        poll_until(Instant::now() + Duration::from_secs(20), || {
            frames.load(std::sync::atomic::Ordering::SeqCst) > 0
        }),
        "the app never framed: its thread died before mapping"
    );

    // The surface position, from the compositor's own model: probe points
    // are window-local, the pointer speaks output-global.
    let (output_w, output_h) = compositor.output_size();
    let deadline = Instant::now() + Duration::from_secs(20);
    let surface = loop {
        let hit = compositor
            .snapshot()
            .windows
            .into_iter()
            .find(|window| window.title == "ime-e2e");
        if let Some(surface) = hit {
            break surface;
        }
        assert!(Instant::now() < deadline, "the app surface never mapped");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(surface.focused, "the app surface never took keyboard focus");

    let deadline = Instant::now() + Duration::from_secs(20);
    let entry = loop {
        let hit = points
            .lock()
            .expect("points")
            .iter()
            .find(|(label, _, _)| label == "ime_entry")
            .cloned();
        if let Some(entry) = hit {
            break entry;
        }
        assert!(Instant::now() < deadline, "the entry never laid out");
        std::thread::sleep(Duration::from_millis(50));
    };

    // Focus the entry with a click, the pointer user's path into a field.
    // Probe points are client-surface-local; the compositor's snapshot
    // geometry starts at the server-side title bar, so the click adds its
    // height (the `window_events` gate's own `TITLE_BAR_HEIGHT`).
    const TITLE_BAR_HEIGHT: i32 = 28;
    // The seat advertises the Keyboard capability only once a device exists on
    // it, so no keyboard focus (and therefore no text-input `enter`) reaches
    // the app until a keyboard is spawned. Attach the keyboard and an input
    // method first, then wait for the text-input enter: an `enable` sent
    // before the text-input has entered is dropped by the relay, and the entry
    // only enables on the focus this click causes.
    let mut vk = VirtualKeyboardClient::spawn(&compositor.socket);
    let socket = compositor.socket.clone();
    let mut im = InputMethodClient::spawn(&socket);
    assert!(
        poll_until(Instant::now() + Duration::from_secs(20), || {
            text_input_entered.load(std::sync::atomic::Ordering::SeqCst)
        }),
        "the app's text-input never entered after the keyboard attached"
    );
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
    let click = (
        (surface.geometry.x + entry.1) as f64,
        (surface.geometry.y + TITLE_BAR_HEIGHT + entry.2) as f64,
    );
    // Click until the entry takes focus and enables IME. A single click can
    // race the app's focus assignment (the panel carries the same retry for
    // its buttons): the pointer press is what calls `set_focus`, and if it
    // lands before the app has settled, no `FocusIn` follows, so the enable
    // never fires. Re-clicking is safe — while the entry is unfocused each
    // press is a fresh focus attempt, and once it is focused `ime_active`
    // flips and the loop stops.
    let click_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        pointer.motion_absolute(click.0, click.1, output_w as u32, output_h as u32);
        pointer.frame();
        pointer.pump();
        pointer.button(BTN_LEFT, true);
        pointer.frame();
        pointer.pump();
        pointer.button(BTN_LEFT, false);
        pointer.frame();
        pointer.pump();
        let settle = Instant::now() + Duration::from_millis(300);
        if poll_until(settle, || compositor.input_method_active()) {
            break;
        }
        assert!(
            Instant::now() < click_deadline,
            "the entry never enabled IME after 20s of clicks"
        );
    }

    // The click focuses the entry, which enables IME: the IME-side
    // surrounding text is the oracle.
    assert!(
        im.wait_until(|client| !client.surroundings().is_empty()),
        "the IME never saw surrounding text after the entry was clicked"
    );

    // The empty entry syncs empty surrounding with the cursor at zero.
    assert_eq!(
        im.surroundings().last(),
        Some(&("".to_string(), 0, 0)),
        "initial surrounding must echo the empty buffer, saw {:?}",
        im.surroundings()
    );

    // A preedit alone is display-only: no commit reaches the app.
    im.send_commit(Some("に"), None, None);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        seen.lock().expect("seen").is_empty(),
        "a preedit must not change the model, saw {:?}",
        seen.lock().expect("seen")
    );

    // The commit lands in the buffer and fires Change.
    im.send_commit(None, Some("にち"), None);
    let deadline = Instant::now() + Duration::from_secs(20);
    assert!(
        poll_until(deadline, || seen.lock().expect("seen").last().is_some()),
        "the IME commit never reached the entry"
    );
    assert_eq!(
        seen.lock().expect("seen").last(),
        Some(&"にち".to_string()),
        "the entry must hold exactly the committed string"
    );

    // Typing re-syncs surrounding text back through the relay.
    vk.key_press(KEY_A);
    let deadline = Instant::now() + Duration::from_secs(20);
    assert!(
        poll_until(deadline, || seen
            .lock()
            .expect("seen")
            .last()
            .is_some_and(|text| text == "にちa")),
        "typing `a` never changed the entry, saw {:?}",
        seen.lock().expect("seen")
    );
    assert!(
        im.wait_until(|client| client
            .surroundings()
            .last()
            .is_some_and(|(text, _, _)| text == "にちa")),
        "the relay never re-forwarded the typed surrounding, saw {:?}",
        im.surroundings()
    );

    // The text gets longer than what is sent of it; what the IME takes away is at the caret.
    let dones = im.dones();
    let long = "にち".repeat(600);
    for times in 1..=2 {
        im.send_commit(None, Some(&long), None);
        let whole = format!("にちa{}", long.repeat(times));
        let is_there = || seen.lock().expect("seen").last() == Some(&whole);
        assert!(
            poll_until(Instant::now() + Duration::from_secs(20), is_there),
            "{times}: a long text is not in the entry: {:?}",
            seen.lock()
                .expect("seen")
                .iter()
                .map(String::len)
                .collect::<Vec<_>>()
        );
        // It says something about what it has only when it has it.
        assert!(
            im.wait_until(|client| client.surroundings().last().is_some_and(
                |(text, cursor, _)| {
                    text.len() > 3990.min(whole.len() - 1)
                        && *cursor as usize == text.len()
                        && whole.ends_with(text.as_str())
                }
            )),
            "{times}: the IME does not have the end of it"
        );
        // It takes its time, and does not look whether there is more: with a second word on the
        // same change what it writes next would be lost, as wlroots drops what is not an answer to
        // the last one.
        std::thread::sleep(Duration::from_millis(500));
    }
    im.send_commit(None, Some("x"), Some((6, 0)));
    let whole = format!("にちa{}x", "にち".repeat(1199));
    assert!(
        poll_until(Instant::now() + Duration::from_secs(20), || {
            seen.lock().expect("seen").last() == Some(&whole)
        }),
        "what the IME took away was not at the caret: {:?}",
        seen.lock()
            .expect("seen")
            .iter()
            .map(String::len)
            .collect::<Vec<_>>()
    );
    // It hears of each change once.
    assert!(
        im.wait_until(|client| client
            .surroundings()
            .last()
            .is_some_and(|(text, _, _)| text.ends_with('x'))),
        "the IME never heard of its last text"
    );
    std::thread::sleep(Duration::from_millis(500));
    im.pump();
    assert_eq!(im.dones() - dones, 3, "more than one word on a change");

    // Another window has the keyboard for a while. Composition goes on when it
    // comes back, to the entry that had the focus all along.
    let other = TestClient::map_toplevel(&socket, "other.app", "other");
    assert!(
        poll_until(Instant::now() + Duration::from_secs(20), || {
            !compositor.input_method_active()
        }),
        "the entry kept its session without the keyboard"
    );
    drop(other);
    assert!(
        poll_until(Instant::now() + Duration::from_secs(20), || {
            compositor.input_method_active()
        }),
        "the entry has the keyboard again, but no session"
    );
}

/// What is typed into the fields of [`secrets_view`].
#[derive(Clone, Debug, Default)]
struct Secrets {
    plain: String,
    password: String,
    /// Hidden from an `x` in it on, until there is a `z`.
    turns: String,
    typed: Arc<Mutex<[String; 3]>>,
}

fn secrets_view(model: &Secrets) -> View<(usize, String)> {
    use icedtea_ui::view::builders::password_entry;
    use icedtea_ui::widgets::entry::EntryExt as _;
    use icedtea_ui::widgets::password_entry::PasswordEntryExt as _;
    let is_hidden = model.turns.contains('x') && !model.turns.contains('z');
    let fields = [
        entry(&model.plain),
        password_entry(&model.password).show_peek_icon(true),
        entry(&model.turns).visibility(!is_hidden),
    ];
    let fields = fields.into_iter().enumerate().map(|(index, field)| {
        field
            .id(&format!("field_{index}"))
            .on_change(move |text: &str| (index, text.to_owned()))
    });
    box_(Orientation::Vertical, fields)
}

/// An input method that is there all the time gets nothing of a password, whether it is hidden or
/// shown, nor of what an entry hides, and what it had before is void.
// Mutation checks: tell of the text; let the session go on as the text is hidden; do not say that
// it is hidden before the next key.
#[test]
fn an_input_method_gets_no_password() {
    const TAB: u32 = 15;
    const B: u32 = 48;
    const C: u32 = 46;
    const X: u32 = 45;
    const Y: u32 = 21;
    const Z: u32 = 44;
    let compositor = Compositor::spawn();
    let socket_path = compositor.socket_path().to_path_buf();
    let typed: Arc<Mutex<[String; 3]>> = Arc::default();
    let model = Secrets {
        typed: typed.clone(),
        ..Secrets::default()
    };
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let is_entered = entered.clone();
    std::thread::spawn(move || {
        let window = open_window(&socket_path, "ime-secrets");
        let update = |model: &mut Secrets, (index, text): (usize, String)| {
            let fields = [&mut model.plain, &mut model.password, &mut model.turns];
            fields
                .into_iter()
                .nth(index)
                .expect("a field")
                .clone_from(&text);
            model.typed.lock().expect("typed")[index] = text;
            Cmd::None
        };
        let _ = App::new(model, update, secrets_view)
            .on_frame(move |window| {
                let now = window.text_input_entered();
                is_entered.store(now, std::sync::atomic::Ordering::SeqCst);
            })
            .run(window);
    });
    let mut vk = VirtualKeyboardClient::spawn(&compositor.socket);
    let mut im = InputMethodClient::spawn(&compositor.socket);
    let soon = || Instant::now() + Duration::from_secs(20);
    assert!(
        poll_until(soon(), || entered.load(std::sync::atomic::Ordering::SeqCst)),
        "the text input never entered"
    );
    let has = |index: usize, text: &str| {
        let is_there = || typed.lock().expect("typed")[index] == text;
        assert!(poll_until(soon(), is_there), "{index} {text}: {typed:?}");
    };
    // The session begins with what the field is for.
    let begins = |im: &mut InputMethodClient, sessions: u32, content: (u32, u32)| {
        let is_new = |im: &InputMethodClient| {
            im.activates() >= sessions && im.content_types().last() == Some(&content)
        };
        assert!(
            im.wait_until(is_new),
            "{sessions} {content:?}: {} {:?}",
            im.activates(),
            im.content_types()
        );
    };
    let texts = |im: &InputMethodClient| -> Vec<String> {
        im.surroundings()
            .iter()
            .map(|(text, ..)| text.clone())
            .collect()
    };

    // A plain text it gets.
    vk.key_press(TAB);
    begins(&mut im, 1, (0, 0));
    vk.key_press(KEY_A);
    has(0, "a");
    assert!(im.wait_until(|im| im.surroundings().last().is_some_and(|it| it.0 == "a")));

    // Of a password nothing, by whatever way it comes in.
    let before = (texts(&im), im.activates());
    vk.key_press(TAB);
    begins(&mut im, before.1 + 1, (0xc0, 8));
    vk.key_press(B);
    has(1, "b");
    im.pump();
    im.send_commit(None, Some("geheim"), None);
    has(1, "bgeheim");
    vk.key_press(C);
    has(1, "bgeheimc");
    std::thread::sleep(Duration::from_millis(200));
    im.pump();
    assert_eq!(texts(&im), before.0, "of the password");

    // Then of an entry: all until it hides it, and nothing from there on, in another session.
    let sessions = im.activates();
    vk.key_press(TAB);
    begins(&mut im, sessions + 1, (0, 0));
    let sessions = im.activates();
    vk.key_press(KEY_A);
    has(2, "a");
    vk.key_press(X);
    has(2, "ax");
    begins(&mut im, sessions + 1, (0xc0, 8));
    let before = texts(&im);
    vk.key_press(Y);
    has(2, "axy");
    im.pump();
    im.send_commit(None, Some("geheim"), None);
    has(2, "axygeheim");
    std::thread::sleep(Duration::from_millis(200));
    im.pump();
    assert_eq!(texts(&im), before, "of what is hidden");
    assert!(!before.iter().any(|text| text.contains('y')));
    // Shown, it is a text as any other.
    vk.key_press(Z);
    has(2, "axygeheimz");
    assert!(im.wait_until(|im| {
        im.surroundings()
            .last()
            .is_some_and(|it| it.0 == "axygeheimz")
    }));
}

/// What is typed gets into a field by way of an input method that has no use for it, once each,
/// and into a password field as well.
#[test]
fn what_an_input_method_does_not_use_is_typed() {
    const TAB: u32 = 15;
    const SHIFT: u32 = 42;
    const HELLO: [u32; 5] = [35, 18, 38, 38, 24];
    let compositor = Compositor::spawn();
    let socket_path = compositor.socket_path().to_path_buf();
    let typed: Arc<Mutex<[String; 3]>> = Arc::default();
    let model = Secrets {
        typed: typed.clone(),
        ..Secrets::default()
    };
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let is_entered = entered.clone();
    std::thread::spawn(move || {
        let window = open_window(&socket_path, "ime-hello");
        let update = |model: &mut Secrets, (index, text): (usize, String)| {
            let fields = [&mut model.plain, &mut model.password, &mut model.turns];
            fields
                .into_iter()
                .nth(index)
                .expect("a field")
                .clone_from(&text);
            model.typed.lock().expect("typed")[index] = text;
            Cmd::None
        };
        let _ = App::new(model, update, secrets_view)
            .on_frame(move |window| {
                let now = window.text_input_entered();
                is_entered.store(now, std::sync::atomic::Ordering::SeqCst);
            })
            .run(window);
    });
    let mut vk = VirtualKeyboardClient::spawn(&compositor.socket);
    let im = TypingInputMethod::spawn(&compositor.socket);
    let soon = || Instant::now() + Duration::from_secs(20);
    assert!(
        poll_until(soon(), || entered.load(std::sync::atomic::Ordering::SeqCst)),
        "the text input never entered"
    );
    for index in 0..2 {
        let before = im.grabs();
        vk.key_press(TAB);
        assert!(
            poll_until(soon(), || im.grabs() > before),
            "{index}: it was told no keymap"
        );
        vk.key_down(SHIFT);
        vk.key_press(HELLO[0]);
        vk.key_up(SHIFT);
        for key in HELLO {
            vk.key_press(key);
        }
        let is_there = || typed.lock().expect("typed")[index] == "Hhello";
        assert!(poll_until(soon(), is_there), "{index}: {typed:?}");
    }
    // Nothing comes after that, and nothing was lost.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(*typed.lock().expect("typed"), ["Hhello", "Hhello", ""]);
    // The second Tab too.
    assert_eq!((im.keys(), im.lost()), (15, 0));
}

/// The input method is told where the caret is seen: in a field that has the focus as it comes, and
/// again when that moves, with what is typed and as something above it grows.
// Mutation checks: tell of it only with the keys and the focus; tell of a key before the layout.
#[test]
fn an_input_method_knows_where_the_caret_is() {
    const B: u32 = 48;
    let compositor = Compositor::spawn();
    let socket_path = compositor.socket_path().to_path_buf();
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let is_entered = entered.clone();
    // The middle of each field.
    let fields: Arc<Mutex<Vec<(String, i32, i32)>>> = Arc::default();
    let seen_fields = fields.clone();
    std::thread::spawn(move || {
        let spec = SurfaceSpec {
            role: Role::Toplevel,
            size: (240, 300),
            title: "ime-caret".to_string(),
            app_id: "org.icedtea.ImeE2e".to_string(),
        };
        let sheet = CompiledSheet::compile("entry { min-width: 200px; min-height: 28px; }");
        let window =
            Window::open_at_path(&socket_path, spec, sheet, FontDatabase::new()).expect("a window");
        let update = |texts: &mut [String; 2], (index, text): (usize, String)| {
            texts[index] = text;
            match index {
                0 => Cmd::FocusId("second".to_owned()),
                _ => Cmd::None,
            }
        };
        let view = |texts: &[String; 2]| {
            let field = |index: usize, id: &str| {
                entry(&texts[index])
                    .id(id)
                    .on_change(move |text: &str| (index, text.to_owned()))
            };
            // The second comes with the first letter, and what is above it grows with the next.
            let above = box_(Orientation::Vertical, []);
            let above = above.height_request(if texts[1].is_empty() { 50 } else { 120 });
            let mut all = vec![field(0, "first")];
            if !texts[0].is_empty() {
                all.extend([above, field(1, "second")]);
            }
            box_(Orientation::Vertical, all)
        };
        let _ = App::new([String::new(), String::new()], update, view)
            .with_autofocus_id("first")
            .on_frame(move |window| {
                let now = window.text_input_entered();
                is_entered.store(now, std::sync::atomic::Ordering::SeqCst);
                let points = window.probe_points().into_iter();
                let points = points.map(|point| (point.label, point.x, point.y));
                *seen_fields.lock().expect("fields") = points.collect();
            })
            .run(window);
    });
    // Before the keyboard, with which the field begins its session: wlr does not tell an input method
    // that comes later of a field that is in use, before that is left and entered again.
    let mut im = InputMethodClient::spawn(&compositor.socket);
    im.create_popup();
    let mut vk = VirtualKeyboardClient::spawn(&compositor.socket);
    let soon = Instant::now() + Duration::from_secs(20);
    assert!(
        poll_until(soon, || entered.load(std::sync::atomic::Ordering::SeqCst)),
        "the text input never entered"
    );
    let middle = |id: &str| {
        let fields = fields.lock().expect("fields");
        let field = fields.iter().find(|(label, ..)| label == id);
        field.map(|&(_, x, y)| (x, y))
    };
    let mut place_in = |id: &str, after: i32| {
        let is_there = |im: &InputMethodClient| {
            let (Some(at), Some((x, y))) = (im.popup_text_input_rectangle(), middle(id)) else {
                return false;
            };
            // At its left end but for what is typed.
            let is_in = (y - at.1 - at.3 / 2).abs() <= 3 && (after..x).contains(&at.0);
            is_in && at.3 > 10
        };
        assert!(
            im.wait_until(is_there),
            "{id}: {:?} {:?}",
            im.popup_text_input_rectangle(),
            fields.lock().expect("fields")
        );
        im.popup_text_input_rectangle().expect("a place")
    };
    place_in("first", 1);
    vk.key_press(KEY_A);
    let second = place_in("second", 1);
    vk.key_press(B);
    let moved = place_in("second", second.0 + 1);
    assert_ne!(moved.1, second.1, "it has not moved");
}

/// What gets the focus is told of once, with its text and the caret where it is, and what an input
/// method writes in answer to that is not lost. It has the same surface for its words all the time.
// Mutation checks: say that the session begins on its own, or only after the layout; leave it to
// the next frame to send it; tell of a word once it is painted; do not lay it out for that; let the
// surface for the words hear of the caret only as it moves.
#[test]
fn a_session_begins_with_the_text_and_the_caret() {
    use icedtea_ui::widgets::drawing_area::{DrawingAreaExt as _, drawing_area};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    const TAB: u32 = 15;
    let compositor = Compositor::spawn();
    let socket_path = compositor.socket_path().to_path_buf();
    // The next paint of the area waits, once it is to.
    let is_to_wait = Arc::new(AtomicBool::new(false));
    let waits = is_to_wait.clone();
    let (is_painting, painting) = mpsc::channel();
    let (go_on, goes_on) = mpsc::channel::<()>();
    let goes_on = Arc::new(Mutex::new(goes_on));
    let texts = Arc::new(Mutex::new(["one".to_owned(), "two".to_owned()]));
    let seen = texts.clone();
    // The middle of each field.
    let fields: Arc<Mutex<Vec<(String, i32, i32)>>> = Arc::default();
    let seen_fields = fields.clone();
    std::thread::spawn(move || {
        let spec = SurfaceSpec {
            role: Role::Toplevel,
            size: (240, 200),
            title: "ime-begin".to_string(),
            app_id: "org.icedtea.ImeE2e".to_string(),
        };
        // The area is painted anew as the second field gets the focus.
        let sheet = CompiledSheet::compile(
            "entry { min-width: 200px; min-height: 28px; } \
             #field_1:focus + * { background-color: #ff0000; }",
        );
        let window =
            Window::open_at_path(&socket_path, spec, sheet, FontDatabase::new()).expect("a window");
        let update = move |texts: &mut [String; 2], (index, text): (usize, String)| {
            texts[index] = text;
            seen.lock().expect("texts").clone_from(texts);
            Cmd::None
        };
        let view = move |texts: &[String; 2]| {
            let (waits, is_painting, goes_on) =
                (waits.clone(), is_painting.clone(), goes_on.clone());
            let area = drawing_area(move |_, _, _| {
                if waits.swap(false, Ordering::SeqCst) {
                    let _ = is_painting.send(());
                    let limit = Duration::from_secs(30);
                    let _ = goes_on.lock().expect("one").recv_timeout(limit);
                }
            });
            let fields = [0, 1].map(|index: usize| {
                entry(&texts[index])
                    .id(&format!("field_{index}"))
                    .on_change(move |text: &str| (index, text.to_owned()))
            });
            let area = area.content_width(40 + texts[1].len() as i32);
            let area = area.content_height(20);
            box_(Orientation::Vertical, fields.into_iter().chain([area]))
        };
        let _ = App::new(["one".to_owned(), "two".to_owned()], update, view)
            .with_autofocus_id("field_0")
            .on_frame(move |window| {
                let points = window.probe_points().into_iter();
                let points = points.map(|point| (point.label, point.x, point.y));
                *seen_fields.lock().expect("fields") = points.collect();
            })
            .run(window);
    });
    let mut im = InputMethodClient::spawn(&compositor.socket);
    im.create_popup();
    let mut vk = VirtualKeyboardClient::spawn(&compositor.socket);
    let is_written = |index: usize, letter: char| {
        poll_until(Instant::now() + Duration::from_secs(5), || {
            texts.lock().expect("texts")[index].contains(letter)
        })
    };

    // In a new window. It does not look whether there is more before it writes.
    assert!(im.wait_until(|im| im.activates() == 1), "no session");
    std::thread::sleep(Duration::from_millis(500));
    im.send_commit(None, Some("x"), None);
    assert!(is_written(0, 'x'), "what was written at once is lost");
    std::thread::sleep(Duration::from_millis(500));
    im.pump();
    assert!(im.dones() <= 3, "with the letter {}", im.dones());

    // In a field that has been there. The end of the last session is a message, too.
    // It hears of it before it is painted, or the next keys would go past it.
    let dones = im.dones();
    is_to_wait.store(true, Ordering::SeqCst);
    vk.key_press(TAB);
    let limit = Duration::from_secs(20);
    painting.recv_timeout(limit).expect("the area is painted");
    let has_begun = poll_until(Instant::now() + Duration::from_secs(3), || {
        im.pump();
        im.activates() == 2
    });
    assert!(has_begun, "no session before the paint");
    go_on.send(()).expect("it waits");
    std::thread::sleep(Duration::from_millis(500));
    im.pump();
    assert_eq!(im.dones() - dones, 2, "more than one message");
    assert_eq!(im.surroundings().last().expect("a text").0, "two");
    let (x, y, _, height) = im.popup_text_input_rectangle().expect("a place");
    let fields = fields.lock().expect("fields").clone();
    let field = fields.iter().find(|(label, ..)| label == "field_1");
    let (_, _, middle) = field.expect("the second field");
    assert!(
        (y + height / 2 - middle).abs() <= 3,
        "{y} {height} {middle}"
    );
    assert!(x > 0 && height > 10, "{x} {height}");

    // It hears what has come of a word before that is painted, too, as it is at work on the next
    // one by then, and where the caret is now.
    let dones = im.dones();
    is_to_wait.store(true, Ordering::SeqCst);
    im.send_commit(None, Some("more"), None);
    painting.recv_timeout(limit).expect("the area is painted");
    let is_told = poll_until(Instant::now() + Duration::from_secs(3), || {
        im.pump();
        im.surroundings().last().is_some_and(|it| it.0 == "twomore")
    });
    assert!(is_told, "not told before the paint");
    let now = im.popup_text_input_rectangle().expect("a place");
    assert!(now.0 > x + 10, "the caret is where it was: {now:?}");
    go_on.send(()).expect("it waits");
    std::thread::sleep(Duration::from_millis(500));
    im.pump();
    assert_eq!(im.dones() - dones, 1, "more than one message for a word");
    assert_eq!(im.popup_text_input_rectangle(), Some(now));

    vk.key_press(TAB);
    assert!(im.wait_until(|im| im.activates() == 3), "no session");
    std::thread::sleep(Duration::from_millis(500));
    im.send_commit(None, Some("z"), None);
    assert!(is_written(0, 'z'), "what was written at once is lost");
}

/// Words that are composed as fast as it goes, in an entry and in a text view with more text than
/// there is room for on a line, at its end and in the middle. Each is there, and each is one message to the input
/// method: as the line goes on with what is being composed it hears nothing, as what it writes
/// before it has read that is lost. Where the field itself moves with each word it hears so when it
/// is done, and not in between.
// Mutation checks: say where the caret is with the line as it is moved for what is being composed,
// of either; tell at once of a field that has moved.
#[test]
fn composing_in_a_full_field_loses_nothing() {
    use icedtea_ui::text::WrapMode;
    use icedtea_ui::widgets::text_view::{TextViewExt as _, text_view};
    const LEFT: u32 = 105;
    const WORDS: usize = 12;
    let compositor = Compositor::spawn();
    let text = Arc::new(Mutex::new(String::new()));
    // A window for each, which has the keyboard as it comes.
    let show = |index: usize| {
        let socket_path = compositor.socket_path().to_path_buf();
        let seen = text.clone();
        seen.lock().expect("text").clear();
        std::thread::spawn(move || {
            let window = open_window(&socket_path, "ime-full");
            let update = move |text: &mut String, new: String| {
                text.clone_from(&new);
                *seen.lock().expect("text") = new;
                Cmd::None
            };
            let view = move |text: &String| {
                let field = match index {
                    1 => text_view(text).wrap_mode(WrapMode::Word),
                    _ => entry(text),
                };
                let above = box_(Orientation::Vertical, []);
                let above = above.height_request(if index == 2 { text.len() as i32 } else { 1 });
                let field = field.id("field").on_change(str::to_owned);
                // The compositor makes the window as wide as it likes.
                let field = scrolled_window(field).hscrollbar_policy(Policy::Never);
                let field = field.vscrollbar_policy(Policy::Never);
                let field = field.width_request(120).halign(Align::Start);
                box_(Orientation::Vertical, [above, field])
            };
            let _ = App::new(String::new(), update, view)
                .with_autofocus_id("field")
                .run(window);
        });
    };
    let mut im = InputMethodClient::spawn(&compositor.socket);
    im.create_popup();
    let mut vk = VirtualKeyboardClient::spawn(&compositor.socket);
    let settle = |im: &mut InputMethodClient| {
        std::thread::sleep(Duration::from_millis(400));
        im.pump();
    };
    for index in 0..3 {
        show(index);
        let sessions = index as u32 + 1;
        assert!(im.wait_until(|im| im.activates() == sessions), "no session");
        settle(&mut im);
        let mut expected = String::new();
        let mut at = 0;
        for is_within in [false, true] {
            if is_within {
                for _ in 0..3 {
                    vk.key_press(LEFT);
                }
                at -= 3;
                settle(&mut im);
            }
            let dones = im.dones();
            for word in 0..WORDS {
                // Of several lengths, so that some are too long for the line that they begin on.
                let letter = char::from(b'a' + word as u8);
                let word = format!("中国{}{letter}rd ", "m".repeat(word % 4));
                im.send_word(&word, Duration::from_millis(20));
                expected.insert_str(at, &word);
                at += word.len();
                let is_there = || *text.lock().expect("text") == expected;
                assert!(
                    poll_until(Instant::now() + Duration::from_secs(5), is_there),
                    "{index} {is_within}: {word:?} is lost: {:?}",
                    text.lock().expect("text")
                );
                // It has read what came of this word before the next one.
                let told = |im: &InputMethodClient| {
                    im.surroundings().last().is_some_and(|it| it.0 == expected)
                };
                assert!(im.wait_until(told), "it is not told of {word:?}");
            }
            settle(&mut im);
            let told = (im.dones() - dones) as usize;
            // And one of where it is in the end, or two if this machine was slow.
            let more = if index == 2 { 1..=2 } else { 0..=0 };
            assert!(
                told >= WORDS && more.contains(&(told - WORDS)),
                "{index} {is_within}: {told} messages for {WORDS} words"
            );
        }
    }
}

/// An input method knows at all times what it is in the middle of: of a caret that moves without a
/// letter, by a key or a click, of what is selected, and of a text that the app has put in. Each is
/// one message, and what it deletes then is what it means. That it was not its own doing it is told,
/// too. A word that is being composed is where the caret is, and is written there.
// Mutation checks: tell of a place only; do not say that it was somebody else.
#[test]
fn an_input_method_knows_where_it_is_in_the_text() {
    use icedtea_ui::view::builders::search_entry;
    use icedtea_ui::widgets::text_view::text_view;
    const ABC: [u32; 3] = [30, 48, 46];
    const Z: u32 = 44;
    const CTRL: u32 = 29;
    const SHIFT: u32 = 42;
    const LEFT: u32 = 105;
    const HOME: u32 = 102;
    const ITS_OWN: Option<u32> = Some(0);
    const OTHER: Option<u32> = Some(1);
    const TITLE_BAR_HEIGHT: i32 = 28;
    let compositor = Compositor::spawn();
    let mut im = InputMethodClient::spawn(&compositor.socket);
    let mut vk = VirtualKeyboardClient::spawn(&compositor.socket);
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
    let (width, height) = compositor.output_size();
    for index in 0..3 {
        let title = format!("ime-within-{index}");
        let socket_path = compositor.socket_path().to_path_buf();
        let field: Arc<Mutex<Option<(i32, i32)>>> = Arc::default();
        let (seen, its_title) = (field.clone(), title.clone());
        std::thread::spawn(move || {
            let window = open_window(&socket_path, &its_title);
            // It takes all of it away at a `z`.
            let update = |text: &mut String, new: String| {
                *text = if new.contains('z') {
                    String::new()
                } else {
                    new
                };
                Cmd::None
            };
            let view = move |text: &String| {
                let field = match index {
                    0 => entry(text),
                    1 => search_entry(text),
                    _ => text_view(text),
                };
                let field = field.id("field").on_change(str::to_owned);
                let field = scrolled_window(field).hscrollbar_policy(Policy::Never);
                let field = field.vscrollbar_policy(Policy::Never);
                let field = field.max_content_width(220).width_request(220);
                box_(Orientation::Vertical, [field.halign(Align::Start)])
            };
            let _ = App::new(String::new(), update, view)
                .with_autofocus_id("field")
                .on_frame(move |window| {
                    let points = window.probe_points().into_iter();
                    let mut points = points.filter(|point| point.label == "field");
                    *seen.lock().expect("field") = points.next().map(|point| (point.x, point.y));
                })
                .run(window);
        });
        let sessions = index + 1;
        assert!(im.wait_until(|im| im.activates() == sessions), "no session");
        std::thread::sleep(Duration::from_millis(400));
        im.pump();
        let mut dones = im.dones();
        let mut is_told = |im: &mut InputMethodClient, what: &str, expected: (&str, u32, u32)| {
            let is_it = |im: &InputMethodClient| {
                let last = im.surroundings().last();
                last.is_some_and(|it| (it.0.as_str(), it.1, it.2) == expected)
            };
            assert!(
                im.wait_until(is_it),
                "{index} {what}: {:?}",
                im.surroundings().last()
            );
            std::thread::sleep(Duration::from_millis(250));
            im.pump();
            assert_eq!(im.dones() - dones, 1, "{index} {what}: messages");
            dones = im.dones();
            im.text_change_causes().last().copied()
        };
        for (key, text) in ABC.into_iter().zip(["a", "ab", "abc"]) {
            vk.key_press(key);
            let end = text.len() as u32;
            is_told(&mut im, "a letter", (text, end, end));
        }
        vk.key_press(LEFT);
        assert_eq!(is_told(&mut im, "left", ("abc", 2, 2)), OTHER);
        vk.key_down(SHIFT);
        vk.key_press(LEFT);
        vk.key_up(SHIFT);
        assert_eq!(is_told(&mut im, "selected", ("abc", 1, 2)), OTHER);
        vk.key_press(HOME);
        is_told(&mut im, "home", ("abc", 0, 0));
        vk.key_down(CTRL);
        vk.key_press(ABC[0]);
        vk.key_up(CTRL);
        is_told(&mut im, "all", ("abc", 3, 0));
        vk.key_press(HOME);
        is_told(&mut im, "home", ("abc", 0, 0));

        // While it is composing: the word goes to where the caret is now.
        im.send_commit(Some("ni"), None, None);
        std::thread::sleep(Duration::from_millis(200));
        let windows = compositor.snapshot().windows;
        let window = windows.iter().find(|window| window.title == title);
        let at = window.expect("the window").geometry;
        let (x, y) = field.lock().expect("field").expect("a place");
        // Past the end of the text.
        let (x, y) = (at.x + x + 60, at.y + TITLE_BAR_HEIGHT + y);
        pointer.motion_absolute(x.into(), y.into(), width as u32, height as u32);
        pointer.frame();
        for is_down in [true, false] {
            pointer.button(BTN_LEFT, is_down);
            pointer.frame();
        }
        pointer.pump();
        assert_eq!(is_told(&mut im, "a click", ("abc", 3, 3)), OTHER);
        im.send_commit(None, Some("你"), None);
        let own = is_told(&mut im, "a word", ("abc你", 6, 6));
        assert_eq!(own, ITS_OWN);
        im.send_commit(Some("ni"), None, None);
        vk.key_press(LEFT);
        is_told(&mut im, "left while composing", ("abc你", 3, 3));
        im.send_commit(None, Some("x"), None);
        is_told(&mut im, "a word", ("abcx你", 4, 4));
        vk.key_press(LEFT);
        is_told(&mut im, "left", ("abcx你", 3, 3));
        im.send_commit(None, None, Some((1, 1)));
        is_told(&mut im, "what it deletes", ("ab你", 2, 2));

        // With all of it selected the word takes its place, and it hears of that once.
        vk.key_down(CTRL);
        vk.key_press(ABC[0]);
        vk.key_up(CTRL);
        is_told(&mut im, "all", ("ab你", 5, 0));
        im.send_commit(Some("ni"), None, None);
        std::thread::sleep(Duration::from_millis(300));
        im.send_commit(None, Some("好"), None);
        is_told(&mut im, "a word for all", ("好", 3, 3));

        vk.key_press(Z);
        assert_eq!(is_told(&mut im, "by the app", ("", 0, 0)), OTHER);
    }
}
