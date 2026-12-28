//! The launcher, offscreen: rest state per theme plus the
//! open → search → dismiss transitions, with no compositor involved.
//!
//! The live-compositor e2e (open from Start, launch reaching the
//! compositor, deletion-tested spawn path) is Task 6's scope; what this
//! file pins is that the real `view`/`update` lay out and paint something
//! addressable under both Adwaita themes, and that the transition folds
//! drive the offscreen loop to dismissal.

mod support;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use icedtea_registry_schema::ColorScheme;
use icedtea_registry_schema::theme::channels;
use icedtea_shell::compositor_client::CompositorCommands;
use icedtea_shell::launcher::ProviderKind;
use icedtea_shell::launcher_view::{
    self, LAUNCHER_SIZE, LauncherModel, LauncherMsg, RAIL_PX, SURFACE_SIZE,
};
use icedtea_shell::style;
use icedtea_ui::anim::{Clock, ManualClock};
use icedtea_ui::css::node::Node;
use icedtea_ui::gallery::Theme;
use icedtea_ui::icons::IconTheme;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::app::{Frames, Probe};
use icedtea_ui::view::{App, ScriptStep};
use icedtea_ui::window::InputEvent;
use icedtea_ui::window::pointer::{BTN_LEFT, Scroll, ScrollSource};
use support::{TempDir, settled};

/// A recording [`CompositorCommands`]. Single-threaded (`RefCell`, not
/// `Mutex`): the offscreen loop runs on this thread.
///
/// One of four `MockWm`s (the others: `shell/tests/support/mod.rs`,
/// `shell/src/launcher_view.rs`'s unit tests, `shell/src/panel.rs`'s unit
/// tests — threading genuinely differs, so no structural unification).
/// Each must implement every `CompositorCommands` method: `focus_window`,
/// `close_window`, `set_workspace`, `spawn_app`.
struct MockWm {
    spawns: RefCell<Vec<String>>,
    succeed: Cell<bool>,
}

impl CompositorCommands for MockWm {
    fn focus_window(&self, _id: u32) {}
    fn minimize_window(&self, _id: u32) {}
    fn close_window(&self, _id: u32) {}
    fn set_workspace(&self, _id: u32) {}
    fn spawn_app(&self, app_id: &str) -> bool {
        self.spawns.borrow_mut().push(app_id.to_string());
        self.succeed.get()
    }
    fn open_settings(&self, page: &str) -> bool {
        self.spawn_app(&format!("settings:{page}"))
    }
}

/// Three fixture apps on disk: `dirs` + [`LauncherModel::open`] is the
/// hermetic seam — no real XDG dirs are ever scanned here.
fn app_dir() -> TempDir {
    let dir = TempDir::new("launcher");
    for (id, name) in [
        ("firefox", "Firefox"),
        ("firetools", "Fire Tools"),
        ("music", "Music"),
    ] {
        std::fs::write(
            dir.path().join(format!("{id}.desktop")),
            format!("[Desktop Entry]\nName={name}\nExec={id}\n"),
        )
        .expect("fixture app");
    }
    dir
}

fn seeded_model(dir: &TempDir) -> (LauncherModel, Rc<MockWm>) {
    let wm = Rc::new(MockWm {
        spawns: RefCell::new(Vec::new()),
        succeed: Cell::new(true),
    });
    let mut model = LauncherModel::new(wm.clone());
    model.dirs = vec![dir.path().to_path_buf()];
    // Seed through the real config path: one pin, one size-2 tile group.
    model.seed(&icedtea_registry_schema::LauncherConfig {
        pinned: vec!["firefox".to_string()],
        tile_groups: vec![icedtea_registry_schema::TileGroup {
            name: "Web".to_string(),
            ids: vec!["firefox".to_string()],
            size: 2,
        }],
        recency: std::collections::HashMap::new(),
        taskbar_pinned: Vec::new(),
    });
    model.open();
    (model, wm)
}

/// A direct (no-bus) registry over a temp store — what keeps these tests
/// hermetic now that the launcher persists through `org.icedtea.Registry`.
fn direct_registry(dir: &TempDir) -> icedtea_registry::Registry {
    let store = icedtea_registry::Store::open(
        &dir.path().join("registry.redb"),
        icedtea_registry_schema::schema(),
    )
    .expect("open the test store");
    icedtea_registry::Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)))
}

/// Lay the launcher out offscreen under `theme`, exactly as the running
/// `App` would before its first frame.
fn probe(theme: Theme, model: LauncherModel) -> Probe<LauncherMsg> {
    let clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
    App::new(model, launcher_view::update, launcher_view::view)
        .probe(
            SURFACE_SIZE,
            style::sheet_for(theme),
            FontDatabase::new(),
            IconTheme::with_name_and_roots("hicolor", vec![]),
            clock,
        )
        .expect("the launcher lays out offscreen")
}

/// The node `id` names, or a panic listing what the tree does hold — a
/// renamed id reads as a failure, not a mystery.
fn node_by_id(probe: &Probe<LauncherMsg>, id: &str) -> Node {
    probe
        .root()
        .descendants()
        .find(|n| n.id().is_some_and(|got| got.as_str() == id))
        .unwrap_or_else(|| {
            let held: Vec<String> = probe
                .root()
                .descendants()
                .filter_map(|n| n.id().map(|got| got.as_str().to_string()))
                .collect();
            panic!("no node #{id}; the tree holds {held:?}");
        })
}

/// The layout of node `id`, looked up by name, with [`node_by_id`]'s helpful
/// panic when the id is missing and an equal one when it lays out empty — the
/// single idiom for id-based allocation lookups in this file.
fn allocation_of(probe: &Probe<LauncherMsg>, id: &str) -> icedtea_ui::layout::Allocation {
    probe
        .allocation(&node_by_id(probe, id))
        .unwrap_or_else(|| panic!("#{id} has no allocation"))
}

/// The window-frame border box of laid-out node `id` — the geometry a shape
/// assertion needs.
fn border_box_of(probe: &Probe<LauncherMsg>, id: &str) -> icedtea_ui::layout::Rect {
    allocation_of(probe, id).border_box
}

/// Whether the laid-out tree carries node `id` at all — the negative
/// companion to [`node_by_id`], for asserting a mode does *not* render a
/// thing (a panic there would read as a failure of the wrong kind).
fn has_id(probe: &Probe<LauncherMsg>, id: &str) -> bool {
    probe
        .root()
        .descendants()
        .any(|n| n.id().is_some_and(|got| got.as_str() == id))
}

/// Assert `left` is laid out *beside* `right`: overlapping `right`'s vertical
/// band and ending at or before `right` begins horizontally — the Win10
/// body's horizontal-column relation. x-separation alone would pass for two
/// boxes in the same left-to-right order but different vertical bands, so the
/// band overlap is checked first.
fn assert_beside(left: icedtea_ui::layout::Rect, right: icedtea_ui::layout::Rect, what: &str) {
    assert!(
        left.y < right.y + right.height && right.y < left.y + left.height,
        "{what}: the boxes must share a vertical band, not sit one above the other: {left:?} vs {right:?}"
    );
    assert!(
        left.x + left.width <= right.x + 1.0,
        "{what}: the left box must end at or before the right box begins: {left:?} vs {right:?}"
    );
}

/// Ids the launcher must have painted something into at rest.
///
/// Deliberately the leaves a user can see and touch, not every container:
/// `launcher_surface` and `launcher_column` own no paint of their
/// own, and asserting on them would pass for free.
const REST_IDS: &[&str] = &[
    "launcher_search",
    "launcher_pinned_rows",
    "launcher_all",
    "launcher_tiles",
    "launcher_power",
];

/// Layout only, by name: the offscreen `Probe` carries allocations but no
/// pixels (and no known background to sample against), so per-id paint
/// sampling like the panel gate is infeasible here — the pixel oracle lives
/// in `typing_at_open_reaches_the_search_box_without_a_prior_tab` instead.
#[test]
fn launcher_rest_state_lays_out_in_light_and_dark() {
    for theme in [Theme::Light, Theme::Dark] {
        let dir = app_dir();
        let (model, _) = seeded_model(&dir);
        let probe = probe(theme, model);
        for id in REST_IDS {
            let bbox = border_box_of(&probe, id);
            assert!(
                bbox.width > 0.0 && bbox.height > 0.0,
                "{theme:?}: #{id} lays out empty"
            );
        }
    }
}

/// Spec Testing: the new Win10 chrome (rail, user chip, group header, grid)
/// paints in both themes, laid out by the same view at the same size. The
/// `Probe` gives each chrome box and `run_offscreen` gives the pixels, so the
/// probe's boxes index the frame. A chrome element that stopped painting (a
/// dropped rule, a class that no longer matches) leaves nothing but the
/// launcher's own background in its box and fails here.
#[test]
fn the_new_chrome_paints_in_light_and_dark() {
    const CHROME: &[&str] = &[
        "launcher_rail",
        "launcher_user_initial",
        "tile_group_header_Web",
        "launcher_tiles",
    ];
    for theme in [Theme::Light, Theme::Dark] {
        let dir = app_dir();
        let (model, _) = seeded_model(&dir);
        let probe = probe(theme, model);
        let launcher_box = border_box_of(&probe, "launcher");
        let rects: Vec<(String, icedtea_ui::layout::Rect)> = CHROME
            .iter()
            .map(|id| ((*id).to_string(), border_box_of(&probe, id)))
            .collect();

        let dir = app_dir();
        let (model, _) = seeded_model(&dir);
        let clock = Rc::new(ManualClock::new());
        let frames = App::new(model, launcher_view::update, launcher_view::view)
            .with_sheet(style::sheet_for(theme))
            .with_fonts(FontDatabase::new())
            .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
            .run_offscreen(SURFACE_SIZE, clock, vec![ScriptStep::Capture])
            .expect("the rest frame renders offscreen");

        // The launcher's own background: inside its 8px padding, before any
        // child, so a chrome box that painted nothing reads as background.
        let bg_x = (launcher_box.x + 2.0).max(0.0) as u32;
        let bg_y = (launcher_box.y + 2.0).max(0.0) as u32;
        let background = frames
            .pixel(0, bg_x, bg_y)
            .expect("the launcher paints its own background");

        for (id, rect) in &rects {
            assert!(
                rect.width > 0.0 && rect.height > 0.0,
                "{theme:?}: #{id} lays out empty"
            );
            assert!(
                rect_paints(&frames, *rect, background),
                "{theme:?}: #{id} must paint something other than the launcher background"
            );
        }
    }
}

/// The panel's shadow has faded out by the time its room ends. One that has not
/// is cut off there, as a straight dark edge on whatever is behind the menu.
#[test]
fn the_shadow_ends_inside_the_surface() {
    let dir = app_dir();
    let (model, _wm) = seeded_model(&dir);
    // On a dark surface there would be little of it to see.
    let frames = App::new(model, launcher_view::update, launcher_view::view)
        .with_sheet(style::sheet_for(Theme::Light))
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
        .run_offscreen(
            SURFACE_SIZE,
            Rc::new(ManualClock::new()),
            vec![ScriptStep::Capture],
        )
        .expect("the rest frame renders offscreen");
    let (width, height) = SURFACE_SIZE;
    let grey = |x: u32, y: u32| frames.pixel(0, x, y).expect("inside the surface").1;
    // The corner is as far from the panel as the surface goes.
    let backdrop = grey(width - 1, 0);
    let panel = launcher_view::LAUNCHER_SIZE.0;
    assert!(grey(panel + 2, height / 2) + 8 < backdrop, "there is one");
    let right = (0..height).map(|y| grey(width - 1, y)).min();
    let top = (0..width).map(|x| grey(x, 0)).min();
    assert!(
        right >= Some(backdrop - 1) && top >= Some(backdrop - 1),
        "{right:?} and {top:?} at the edges, on {backdrop}"
    );
}

/// With nothing pinned the apps are the tiles: four to a row, in tile size, and
/// not a list one app wide. Searching, or a pin, brings the list back.
#[test]
fn with_nothing_pinned_the_apps_are_a_tile_grid() {
    let dir = app_dir();
    for i in 0..3 {
        std::fs::write(
            dir.path().join(format!("extra{i}.desktop")),
            format!("[Desktop Entry]\nName=Extra {i}\nExec=extra{i}\n"),
        )
        .expect("fixture app");
    }
    let unpinned = || {
        let mut model = LauncherModel::new(Rc::new(MockWm {
            spawns: RefCell::new(Vec::new()),
            succeed: Cell::new(true),
        }));
        model.dirs = vec![dir.path().to_path_buf()];
        // A pin whose app is gone leaves nothing to show either.
        model.seed(&icedtea_registry_schema::LauncherConfig {
            pinned: vec!["uninstalled".to_string()],
            tile_groups: Vec::new(),
            recency: std::collections::HashMap::new(),
            taskbar_pinned: Vec::new(),
        });
        model.open();
        model
    };
    let shown = probe(Theme::Dark, unpinned());
    let tiles: Vec<_> = [
        "extra0",
        "extra1",
        "extra2",
        "firetools",
        "firefox",
        "music",
    ]
    .map(|id| border_box_of(&shown, &format!("app_{id}")))
    .into();
    let row = |i: usize| border_box_of(&shown, &format!("launcher_all_row_{i}"));
    for tile in &tiles {
        assert_eq!((tile.width, tile.height), (126.0, 96.0), "{tile:?}");
    }
    let in_row = |i: usize| {
        let row = row(i);
        let inside = |y: f32| y >= row.y && y < row.y + row.height;
        tiles.iter().filter(|tile| inside(tile.y)).count()
    };
    assert_eq!((in_row(0), in_row(1)), (4, 2), "{tiles:?}");
    assert_eq!(row(1).y - (row(0).y + row(0).height), 8.0);
    // What was used lately comes after them.
    let mut used = unpinned();
    let _ = launcher_view::update(
        &mut used,
        LauncherMsg::ActivateResult {
            kind: ProviderKind::App,
            id: "music".into(),
        },
    );
    used.open();
    let used = probe(Theme::Dark, used);
    let title = border_box_of(&used, "launcher_section_Most used");
    assert!(border_box_of(&used, "launcher_all").bottom() < title.y);

    let (pinned, _wm) = seeded_model(&dir);
    assert!(!has_id(&probe(Theme::Dark, pinned), "launcher_all_row_0"));
    let mut searching = unpinned();
    let _ = launcher_view::update(&mut searching, LauncherMsg::SearchChanged("e".into()));
    let searched = probe(Theme::Dark, searching);
    assert!(has_id(&searched, "app_extra0"));
    assert!(!has_id(&searched, "launcher_all_row_0"));
}

/// The list of all apps has a title of its own, or it reads as more of "Most used".
// Mutation checks: leave the title out; put it below the list; show it over a search too.
#[test]
fn the_list_of_all_apps_has_its_own_title() {
    let dir = app_dir();
    let (mut model, _wm) = seeded_model(&dir);
    let _ = launcher_view::update(
        &mut model,
        LauncherMsg::ActivateResult {
            kind: ProviderKind::App,
            id: "music".into(),
        },
    );
    model.open();
    let title = "launcher_section_All apps";
    let all = probe(Theme::Dark, model);
    let at = border_box_of(&all, title);
    assert!(border_box_of(&all, "section_most_used_music").bottom() <= at.y);
    assert!(at.bottom() <= border_box_of(&all, "launcher_all").y);

    let (mut searching, _wm) = seeded_model(&dir);
    let _ = launcher_view::update(&mut searching, LauncherMsg::SearchChanged("m".into()));
    let searched = probe(Theme::Dark, searching);
    assert!(has_id(&searched, "launcher_all") && !has_id(&searched, title));
}

/// Pinning the first app turns the tiles back into a list, in the open menu. It
/// looks as it does when the menu opens with that app pinned.
#[test]
fn the_first_pin_leaves_the_menu_as_opening_it_pinned_does() {
    let pinned = || {
        let mut model = pinned_model();
        let _ = launcher_view::update(&mut model, LauncherMsg::SetPinned("a0".to_string(), true));
        model
    };
    let run = |model, steps| {
        App::new(model, launcher_view::update, launcher_view::view)
            .with_sheet(style::sheet_for(Theme::Dark))
            .with_fonts(FontDatabase::new())
            .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
            .run_offscreen(SURFACE_SIZE, Rc::new(ManualClock::new()), steps)
            .expect("the menu renders offscreen")
    };
    let fresh = run(pinned(), vec![ScriptStep::Capture]);
    let patched = run(
        pinned_model(),
        vec![
            ScriptStep::Capture,
            ScriptStep::Message(LauncherMsg::SetPinned("a0".to_string(), true)),
            ScriptStep::Capture,
        ],
    );
    let differing = (0..SURFACE_SIZE.1)
        .flat_map(|y| (0..SURFACE_SIZE.0).map(move |x| (x, y)))
        .filter(|&(x, y)| patched.pixel(1, x, y) != fresh.pixel(0, x, y))
        .collect::<Vec<_>>();
    assert!(
        differing.is_empty(),
        "{} pixels differ, first {:?}",
        differing.len(),
        differing.first()
    );
}

/// The flat palette of the mode, sampled from a rendered frame: the rail, the
/// panel and a tile.
// Mutation check: drop `background-image: none` or a tile's background and
// the theme's button shows through.
#[test]
fn the_menu_paints_the_palette_of_the_mode() {
    for (theme, scheme) in [
        (Theme::Light, ColorScheme::Light),
        (Theme::Dark, ColorScheme::Dark),
    ] {
        let model = || {
            let mut model = pinned_model();
            let _ =
                launcher_view::update(&mut model, LauncherMsg::SetPinned("a0".to_string(), true));
            model
        };
        let layout = probe(theme, model());
        let frames = App::new(model(), launcher_view::update, launcher_view::view)
            .with_sheet(style::sheet_for(theme))
            .with_fonts(FontDatabase::new())
            .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
            .run_offscreen(
                SURFACE_SIZE,
                Rc::new(ManualClock::new()),
                vec![ScriptStep::Capture],
            )
            .expect("the rest frame renders offscreen");
        for (id, dx, dy, want) in [
            ("launcher_rail", 4.0, 40.0, "sidebar_bg"),
            ("launcher_column", 6.0, 6.0, "window_bg"),
            // Clear of the tile's border, icon and name.
            ("pinned_a0", 90.0, 40.0, "raised_bg"),
        ] {
            let rect = border_box_of(&layout, id);
            let px = frames
                .pixel(0, (rect.x + dx) as u32, (rect.y + dy) as u32)
                .expect("inside the frame");
            let want = channels(scheme.token(want));
            assert_eq!(
                Some([px.0, px.1, px.2]),
                want,
                "{theme:?}: #{id} at {rect:?}"
            );
        }
    }
}

/// Whether any pixel inside `rect` differs from `background` within the
/// screencopy tolerance — the offscreen `Frames` counterpart of
/// `support::paints_something`.
fn rect_paints(
    frames: &Frames,
    rect: icedtea_ui::layout::Rect,
    background: (u8, u8, u8, u8),
) -> bool {
    let close = |a: u8, b: u8| a.abs_diff(b) <= 12;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a laid-out coordinate is clamped into the surface's u32 pixel grid"
    )]
    let clamp = |v: f32, max: u32| -> u32 { (v.max(0.0) as u32).min(max) };
    let (w, h) = frames.size();
    let x0 = clamp(rect.x, w);
    let y0 = clamp(rect.y, h);
    let x1 = clamp(rect.x + rect.width, w);
    let y1 = clamp(rect.y + rect.height, h);
    (y0..y1).any(|y| {
        (x0..x1).any(|x| {
            frames.pixel(0, x, y).is_some_and(|px| {
                !(close(px.0, background.0)
                    && close(px.1, background.1)
                    && close(px.2, background.2)
                    && close(px.3, background.3))
            })
        })
    })
}

/// B1 Task 5 fix (Important 1): a row/tile renders its icon and name as view
/// children, so `ButtonC` gives it neither `.text-button` nor `.image-button`
/// and the Adwaita content rules stop matching. The launcher's own
/// `.launcher-entry` rule must restore both the 16px text-button inset and
/// the 8px icon/label gap. Asserted from the real offscreen allocation under
/// the compiled sheet, so the rule cannot silently stop matching.
///
/// Unpinned: the pixel result (the probe carries allocations, not pixels), and
/// the inset on a tile at a non-default group size — `app_firefox` is the
/// shared `row_button` path, which is what carries the class for both.
#[test]
fn launcher_rows_restore_the_text_button_inset_and_icon_label_gap() {
    let dir = app_dir();
    let (model, _) = seeded_model(&dir);
    let probe = probe(Theme::Dark, model);
    let row = node_by_id(&probe, "app_firefox");
    let alloc = allocation_of(&probe, "app_firefox");
    assert!(
        alloc.padding[1] >= 10.0 && alloc.padding[3] >= 10.0,
        "the row must keep its 10px inset, got padding {:?}",
        alloc.padding
    );
    assert!(
        alloc.border_box.height >= 38.0,
        "a list row is 40px tall: {:?}",
        alloc.border_box
    );
    // The row's content is the icon, then the name label, 12px apart.
    let content = row.children();
    assert_eq!(content.len(), 1, "a row's content is one box");
    let children = content[0].children();
    assert_eq!(children.len(), 3, "a row is icon, name, filler");
    assert_eq!(children[1].name().as_ref(), "label", "the name is a label");
    let icon = probe
        .allocation(&children[0])
        .expect("the row's icon has an allocation")
        .border_box;
    let name = probe
        .allocation(&children[1])
        .expect("the row's name label has an allocation")
        .border_box;
    assert!(
        name.x - icon.right() >= 12.0,
        "the name must keep a 12px gap from the icon: {icon:?} then {name:?}"
    );
}

/// Spec §3: the rail's buttons sit at its foot, Power last. Child order in
/// the view is not enough to prove this — the toolkit's `Box` centres its
/// children as a group — so this asserts the real offscreen allocation: the
/// actions end where Power starts, Power reaches the rail's lower edge (less
/// its 4px foot), and the rail is its 48px column.
#[test]
fn power_is_pinned_to_the_bottom_of_the_left_rail() {
    let dir = app_dir();
    let (model, _) = seeded_model(&dir);
    let probe = probe(Theme::Dark, model);
    let rail = border_box_of(&probe, "launcher_rail");
    let actions = border_box_of(&probe, "launcher_rail_actions");
    let power = border_box_of(&probe, "launcher_power");
    assert!(
        (rail.width - RAIL_PX as f32).abs() < 1.0,
        "the rail is {RAIL_PX}px wide: {rail:?}"
    );
    assert!(
        (power.y - actions.bottom()).abs() < 1.0,
        "Power sits right under the other buttons: actions {actions:?}, power {power:?}"
    );
    assert!(
        actions.y > rail.y + rail.height / 2.0,
        "the buttons are at the rail's foot, not its top: {actions:?} in {rail:?}"
    );
    assert!(
        (rail.bottom() - power.bottom() - 4.0).abs() < 1.0,
        "Power's lower edge must reach the rail's foot: rail {rail:?}, power {power:?}"
    );
}

/// All there can be in the rail fits, one below the other, and leaves what was there where it was.
/// There is room to spare for a screen that cuts off the top of the menu: the first to go is the
/// avatar, then Documents.
// Mutation check: put the folders below Files, or make a button 60 px high.
#[test]
fn the_folders_of_the_user_fit_in_the_rail() {
    use icedtea_shell::launcher::user_dirs::{Folder, UserDir};
    let dir = app_dir();
    let boxes = |dirs: &[UserDir]| {
        let (mut model, _) = seeded_model(&dir);
        let folder = |dir: &UserDir| Folder {
            dir: *dir,
            name: dir.id().to_string(),
            path: format!("/{}", dir.id()),
        };
        model.folders = dirs.iter().map(folder).collect();
        let probe = probe(Theme::Dark, model);
        let rail = border_box_of(&probe, "launcher_rail");
        let old = [
            "launcher_rail_files",
            "launcher_rail_settings",
            "launcher_power",
        ];
        let mut ids = vec!["launcher_user".to_string()];
        ids.extend(dirs.iter().map(|dir| format!("launcher_rail_{}", dir.id())));
        ids.extend(old.map(str::to_string));
        let boxes: Vec<_> = ids.iter().map(|id| border_box_of(&probe, id)).collect();
        (rail, boxes)
    };
    let (_, without) = boxes(&[]);
    let (rail, with) = boxes(&UserDir::ALL[1..]);
    assert_eq!(with.len(), 9);
    assert_eq!(with[6..], without[1..], "they have moved");
    for pair in with.windows(2) {
        assert!((pair[1].y - pair[0].bottom()).abs() < 1.0, "{pair:?}");
    }
    assert!(with[0].y >= rail.y + 150.0, "{:?} in {rail:?}", with[0]);
}

#[test]
fn search_narrows_the_all_apps_list_offscreen() {
    let dir = app_dir();
    let (mut model, _) = seeded_model(&dir);
    let _ = launcher_view::update(&mut model, LauncherMsg::SearchChanged("fire".into()));
    let probe = probe(Theme::Dark, model);
    let mut rows: Vec<String> = probe
        .root()
        .descendants()
        // Row buttons only: each row's icon/glyph is an `image`/`label`
        // child of the button and shares its `app_` id prefix.
        .filter(|n| n.name().as_ref() == "button")
        .filter_map(|n| n.id())
        .map(|id| id.as_str().to_string())
        .filter(|id| id.starts_with("app_"))
        .collect();
    rows.sort();
    assert_eq!(rows, vec!["app_firefox", "app_firetools"]);
    // Exactly one row carries `.suggested-action` — the rank top hit
    // ("Fire Tools" first: both names prefix-match, tiebreak is name
    // order, as the unit suite pins).
    let suggested: Vec<String> = rows
        .iter()
        .filter(|id| {
            node_by_id(&probe, id)
                .classes()
                .iter()
                .any(|c| c.as_str() == "suggested-action")
        })
        .cloned()
        .collect();
    assert_eq!(suggested, vec!["app_firetools".to_string()]);
}

#[test]
fn dismissal_quits_the_offscreen_loop() {
    let dir = app_dir();
    let (model, _) = seeded_model(&dir);
    let clock = Rc::new(ManualClock::new());
    let frames = App::new(model, launcher_view::update, launcher_view::view)
        .with_sheet(style::sheet_for(Theme::Dark))
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
        .run_offscreen(
            SURFACE_SIZE,
            clock,
            vec![
                ScriptStep::Message(LauncherMsg::SearchChanged("mus".into())),
                ScriptStep::Capture,
                ScriptStep::Message(LauncherMsg::Close),
            ],
        )
        .expect("the open → search → dismiss script runs offscreen");
    assert_eq!(
        frames.len(),
        1,
        "the single Capture survives to dismissal; Quit ends the loop after it"
    );
}

/// Remainder (b): pin/unpin + recency mutations reach `Config::save` on
/// close, so a reopened menu still shows them. Session 1 pins one app and
/// launches another (the launch's close writes back); session 2 is a fresh
/// model seeded from disk, and the pin renders in its pinned rail.
#[test]
fn pin_and_recency_survive_close_and_reopen() {
    use icedtea_shell::launcher_view::persist_launcher_config;

    let dir = app_dir();
    let db_dir = TempDir::new("launcher-persist");
    let registry = direct_registry(&db_dir);

    // Session 1: pin first (no close yet), then launch — the successful
    // launch closes the menu, and the close writes pins + recency back.
    {
        let wm = Rc::new(MockWm {
            spawns: RefCell::new(Vec::new()),
            succeed: Cell::new(true),
        });
        let mut model = LauncherModel::new(wm);
        model.dirs = vec![dir.path().to_path_buf()];
        model.open();
        let reg = registry.clone();
        let opened = model.snapshot();
        model.on_persist = Some(Rc::new(move |cfg| {
            persist_launcher_config(&reg, &opened, &cfg).expect("test write-back");
        }));
        let _ = launcher_view::update(&mut model, LauncherMsg::SetPinned("music".into(), true));
        let _ = launcher_view::update(
            &mut model,
            LauncherMsg::ActivateResult {
                kind: ProviderKind::App,
                id: "firefox".into(),
            },
        );
    }

    let stored = icedtea_registry_schema::Config::load_or_default(&registry).launcher;
    assert!(
        stored.pinned.contains(&"music".to_string()),
        "the pin survived the close: {:?}",
        stored.pinned
    );
    assert_eq!(
        stored.recency.get("firefox").map(|(count, _)| *count),
        Some(1),
        "the launch survived the close: {:?}",
        stored.recency
    );

    // Session 2: a fresh model seeded from disk renders the pin.
    let wm = Rc::new(MockWm {
        spawns: RefCell::new(Vec::new()),
        succeed: Cell::new(true),
    });
    let mut reopened = LauncherModel::new(wm);
    reopened.dirs = vec![dir.path().to_path_buf()];
    reopened.seed(&stored);
    reopened.open();
    let probe = probe(Theme::Dark, reopened);
    node_by_id(&probe, "pinned_music");
}

/// Closing the menu after a launch saves it, whatever the app's file is called,
/// and loses no other: neither for a name there is no room for, nor for a stored
/// value that cannot be read, which stays.
// Mutation check: do not encode the id in `recency_path`, or do not leave out the
// one that is too long.
#[test]
fn a_launch_of_an_app_with_an_odd_name_is_saved_and_costs_no_other() {
    use icedtea_registry_schema::launcher::{PINNED, recency_path};
    use icedtea_shell::launcher_view::persist_launcher_config;

    let dir = app_dir();
    let long = "Просмотрщик документов и изображений";
    for id in ["My App", long] {
        std::fs::write(
            dir.path().join(format!("{id}.desktop")),
            format!("[Desktop Entry]\nName={id}\nExec=odd\n"),
        )
        .expect("fixture app");
    }
    let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema())
        .expect("a test store");
    let store = std::sync::Arc::new(std::sync::Mutex::new(store));
    let registry = icedtea_registry::Registry::direct(store.clone());
    let damaged = [PINNED.to_string(), recency_path("newer")];
    for path in &damaged {
        store.lock().unwrap().set_raw(path, &[250, 1]).unwrap();
    }

    let mut launched = Vec::new();
    for id in ["firefox", "My App", long, "music"] {
        let mut model = LauncherModel::new(Rc::new(MockWm {
            spawns: RefCell::new(Vec::new()),
            succeed: Cell::new(true),
        }));
        model.dirs = vec![dir.path().to_path_buf()];
        let stored = icedtea_registry_schema::Config::load(&registry).expect("it loads");
        model.seed(&stored.launcher);
        model.open();
        let reg = registry.clone();
        let opened = model.snapshot();
        model.on_persist = Some(Rc::new(move |cfg| {
            persist_launcher_config(&reg, &opened, &cfg).expect("the launcher is saved");
        }));
        let _ = launcher_view::update(
            &mut model,
            LauncherMsg::ActivateResult {
                kind: ProviderKind::App,
                id: id.into(),
            },
        );

        if id != long {
            launched.push(id);
        }
        launched.sort();
        let stored = icedtea_registry_schema::Config::load(&registry).expect("it loads");
        let mut kept: Vec<_> = stored.launcher.recency.keys().collect();
        kept.sort();
        assert_eq!(kept, launched, "after {id}");
        for path in &damaged {
            registry.get_stored(path).expect_err("left as it was");
        }
    }
}

/// Tile drag-reorder round-trips: a reorder in session 1 reaches
/// `LauncherConfig.tile_groups` on close, and session 2 (a fresh model seeded
/// from disk) renders the persisted order.
#[test]
fn tile_reorder_round_trips_through_save_and_reopen() {
    use icedtea_shell::launcher_view::persist_launcher_config;

    let dir = app_dir();
    let db_dir = TempDir::new("launcher-reorder");
    let registry = direct_registry(&db_dir);

    // Session 1: reorder, then close to write the stores back.
    {
        let wm = Rc::new(MockWm {
            spawns: RefCell::new(Vec::new()),
            succeed: Cell::new(true),
        });
        let mut model = LauncherModel::new(wm);
        model.dirs = vec![dir.path().to_path_buf()];
        model.seed(&icedtea_registry_schema::LauncherConfig {
            pinned: Vec::new(),
            tile_groups: vec![icedtea_registry_schema::TileGroup {
                name: "Web".to_string(),
                ids: vec![
                    "firefox".to_string(),
                    "firetools".to_string(),
                    "music".to_string(),
                ],
                size: 1,
            }],
            recency: std::collections::HashMap::new(),
            taskbar_pinned: Vec::new(),
        });
        model.open();
        let reg = registry.clone();
        let opened = model.snapshot();
        model.on_persist = Some(Rc::new(move |cfg| {
            persist_launcher_config(&reg, &opened, &cfg).expect("test write-back");
        }));
        let place = launcher_view::TilePlace {
            shown: std::sync::Arc::from(["firefox".to_string(), "firetools".to_string()]),
            index: 0,
            is_after: false,
        };
        for msg in [
            LauncherMsg::TileDragStarted("music".into()),
            LauncherMsg::TileDraggedTo(Some(place)),
            LauncherMsg::TileDropped,
        ] {
            let _ = launcher_view::update(&mut model, msg);
        }
        let _ = launcher_view::update(&mut model, LauncherMsg::Close);
    }

    let stored = icedtea_registry_schema::Config::load_or_default(&registry).launcher;
    let web = stored
        .tile_groups
        .iter()
        .find(|g| g.name == "Web")
        .expect("the Web group persisted");
    assert_eq!(
        web.ids,
        vec![
            "music".to_string(),
            "firefox".to_string(),
            "firetools".to_string()
        ],
        "the reorder persisted: {:?}",
        web.ids
    );

    // Session 2: a fresh model seeded from disk renders the new order.
    let wm = Rc::new(MockWm {
        spawns: RefCell::new(Vec::new()),
        succeed: Cell::new(true),
    });
    let mut reopened = LauncherModel::new(wm);
    reopened.dirs = vec![dir.path().to_path_buf()];
    reopened.seed(&stored);
    reopened.open();
    let probe = probe(Theme::Dark, reopened);
    let order: Vec<String> = probe
        .root()
        .descendants()
        // Tile buttons only, not each tile's icon/glyph child.
        .filter(|n| n.name().as_ref() == "button")
        .filter_map(|n| n.id())
        .map(|id| id.as_str().to_string())
        .filter(|id| id.starts_with("tile_") && !id.starts_with("tile_group_"))
        .collect();
    assert_eq!(
        order,
        vec!["tile_music", "tile_firefox", "tile_firetools"],
        "the view re-renders in the persisted order"
    );
}

/// Full launch path (Task 6 Step 4): open → type a real query → launch.
/// The typed keys travel the live route (compositor `KeyboardEnter`, then
/// key events into the focused search box); the launch folds through the
/// real `update` into the `MockWm`-recorded `spawn_app`, and the success
/// closes the menu, whose write-back persists the recency. Deletion-tested
/// during development: gutting the `spawn_app` call in `LauncherModel::launch`
/// fails this test (no recorded spawn), restoring it passes again.
#[test]
fn open_type_launch_reaches_the_compositor_and_records_recency() {
    use icedtea_shell::launcher_view::persist_launcher_config;
    use icedtea_ui::window::InputEvent;
    use icedtea_ui::window::keyboard::{KeyEvent, Mods};

    fn key(keysym: u32, text: &str) -> InputEvent {
        InputEvent::Key(KeyEvent {
            keycode: 0,
            keysym: xkbcommon::xkb::Keysym::from(keysym),
            base: xkbcommon::xkb::Keysym::from(keysym),
            utf8: Some(text.to_string()),
            mods: Mods::empty(),
            consumed: Mods::empty(),
            pressed: true,
            repeat: false,
            serial: 0,
            time_ms: 0,
        })
    }

    let dir = app_dir();
    let db_dir = TempDir::new("launcher-launch-e2e");
    let registry = direct_registry(&db_dir);

    let wm = Rc::new(MockWm {
        spawns: RefCell::new(Vec::new()),
        succeed: Cell::new(true),
    });
    let mut model = LauncherModel::new(wm.clone());
    model.dirs = vec![dir.path().to_path_buf()];
    model.open();
    let reg = registry.clone();
    let opened = model.snapshot();
    model.on_persist = Some(Rc::new(move |cfg| {
        persist_launcher_config(&reg, &opened, &cfg).expect("test write-back");
    }));

    let clock = Rc::new(ManualClock::new());
    App::new(model, launcher_view::update, launcher_view::view)
        .with_autofocus_id(launcher_view::AUTOFOCUS_ID)
        .with_sheet(style::sheet_for(Theme::Dark))
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
        .run_offscreen(
            SURFACE_SIZE,
            clock,
            vec![
                // The live open path: the compositor grants the Exclusive
                // surface the keyboard, the user types, then the top hit
                // launches.
                ScriptStep::Event(InputEvent::keyboard_enter(1)),
                ScriptStep::Event(key(xkbcommon::xkb::keysyms::KEY_m, "m")),
                ScriptStep::Event(key(xkbcommon::xkb::keysyms::KEY_u, "u")),
                ScriptStep::Event(key(xkbcommon::xkb::keysyms::KEY_s, "s")),
                // A real Enter key through `route`: the focused search box
                // fires `SearchActivated`, which launches the top hit.
                ScriptStep::Event(InputEvent::Key(KeyEvent {
                    keycode: 0,
                    keysym: xkbcommon::xkb::Keysym::from(xkbcommon::xkb::keysyms::KEY_Return),
                    base: xkbcommon::xkb::Keysym::from(xkbcommon::xkb::keysyms::KEY_Return),
                    utf8: None,
                    mods: Mods::empty(),
                    consumed: Mods::empty(),
                    pressed: true,
                    repeat: false,
                    serial: 0,
                    time_ms: 0,
                })),
            ],
        )
        .expect("the open → type → launch script runs offscreen");

    // The spawn reached the compositor side (the MockWm-recorded call).
    assert_eq!(
        wm.spawns.borrow().as_slice(),
        ["music".to_string()],
        "typing 'mus' then Enter launches Music"
    );
    // The success closed the menu, and the close persisted the recency.
    let stored = icedtea_registry_schema::Config::load_or_default(&registry).launcher;
    assert_eq!(
        stored.recency.get("music").map(|(count, _)| *count),
        Some(1),
        "the launch recorded recency: {:?}",
        stored.recency
    );
}

/// Typing at open reaches the search box with no prior Tab or click.
///
/// The spec's keyboard model binds this ("open focuses search"). The
/// open-time wiring lives in `App`'s `KeyboardEnter` arm
/// (`ui/src/view/app.rs::route`): when the compositor hands a window
/// surface the keyboard while its focus ring is empty, the first
/// focusable node — the search box, first in reading order — takes the
/// focus, so the typed keys land in it.
///
/// Why not `Cmd::Focus` from the launcher's `update`: that command
/// carries a retained `Node` handle, and only the runtime (or a
/// controller's `cx.node`) can mint one — `update` has no access to the
/// tree, so no app-level code can construct it for its own search box.
/// The route arm performs the same move one level down
/// (`FocusRing::set_focus` with `Programmatic`, exactly what the
/// `Cmd::Focus` arm in `drain` does), following the
/// `KeyboardEnter`-when-empty precedent `window-probe` runs in its own
/// loop. See the arm's own comment for the full reasoning.
///
/// The script models the live open path: the compositor maps the
/// `Exclusive` launcher surface and sends `KeyboardEnter`, then the user
/// types. No Tab, no click.
#[test]
fn typing_at_open_reaches_the_search_box_without_a_prior_tab() {
    use icedtea_ui::window::InputEvent;
    use icedtea_ui::window::keyboard::{KeyEvent, Mods};

    fn key(keysym: u32, text: &str) -> InputEvent {
        InputEvent::Key(KeyEvent {
            keycode: 0,
            keysym: xkbcommon::xkb::Keysym::from(keysym),
            base: xkbcommon::xkb::Keysym::from(keysym),
            utf8: Some(text.to_string()),
            mods: Mods::empty(),
            consumed: Mods::empty(),
            pressed: true,
            repeat: false,
            serial: 0,
            time_ms: 0,
        })
    }

    let dir = app_dir();
    let (model, _) = seeded_model(&dir);
    let clock = Rc::new(ManualClock::new());
    let frames = App::new(model, launcher_view::update, launcher_view::view)
        .with_autofocus_id(launcher_view::AUTOFOCUS_ID)
        .with_sheet(style::sheet_for(Theme::Dark))
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
        .run_offscreen(
            SURFACE_SIZE,
            clock,
            vec![
                ScriptStep::Capture,
                // What the compositor sends when the Exclusive launcher
                // surface opens: the keyboard now belongs to this surface.
                ScriptStep::Event(icedtea_ui::window::InputEvent::keyboard_enter(1)),
                ScriptStep::Event(key(xkbcommon::xkb::keysyms::KEY_m, "m")),
                ScriptStep::Event(key(xkbcommon::xkb::keysyms::KEY_u, "u")),
                ScriptStep::Event(key(xkbcommon::xkb::keysyms::KEY_s, "s")),
                ScriptStep::Capture,
            ],
        )
        .expect("the typing script runs offscreen");
    assert_eq!(frames.len(), 2);
    // Any painted difference between the rest frame and the typed frame:
    // "mus" narrows the lists, so the pixels must move.
    let (w, h) = frames.size();
    let mut same = true;
    let mut x = 0;
    while x < w {
        let mut y = 0;
        while y < h {
            if frames.pixel(0, x, y) != frames.pixel(1, x, y) {
                same = false;
                break;
            }
            y += 7;
        }
        if !same {
            break;
        }
        x += 7;
    }
    assert!(
        !same,
        "typing narrowed nothing: the keys never reached search"
    );
    // Model oracle first, pixels second: the same query through the real
    // `update` fold must hold "mus" in search and leave Music the top hit.
    let dir = app_dir();
    let (mut model, _) = seeded_model(&dir);
    let _ = launcher_view::update(&mut model, LauncherMsg::SearchChanged("mus".into()));
    let probe = probe(Theme::Dark, model);
    let mut rows: Vec<String> = probe
        .root()
        .descendants()
        // Row buttons only, not each row's icon/glyph child.
        .filter(|n| n.name().as_ref() == "button")
        .filter_map(|n| n.id())
        .map(|id| id.as_str().to_string())
        .filter(|id| id.starts_with("app_"))
        .collect();
    rows.sort();
    assert_eq!(rows, vec!["app_music"], "search holds the query");
    assert!(
        node_by_id(&probe, "app_music")
            .classes()
            .iter()
            .any(|c| c.as_str() == "suggested-action"),
        "Music is the top hit"
    );
}

/// Whether two captured frames differ on the sampled grid (every 7th pixel,
/// the same coarse walk the typing gate uses).
fn frames_differ(frames: &Frames, a: usize, b: usize) -> bool {
    let (w, h) = frames.size();
    let mut x = 0;
    while x < w {
        let mut y = 0;
        while y < h {
            if frames.pixel(a, x, y) != frames.pixel(b, x, y) {
                return true;
            }
            y += 7;
        }
        x += 7;
    }
    false
}

/// The right-click context menu, offscreen but through the whole runtime:
/// `ContextMenuOpened` emits `Cmd::OpenPopup`, the loop builds the popup
/// surface and composites it (`render_popups`), and `ContextMenuDismissed`
/// closes it again through the key the production `on_popup` mapping
/// recorded. Pixel frames prove the surface came and went.
#[test]
fn the_context_menu_popup_opens_and_closes_offscreen() {
    let dir = app_dir();
    let (model, _) = seeded_model(&dir);
    let clock = Rc::new(ManualClock::new());
    let frames = App::new(model, launcher_view::update, launcher_view::view)
        .with_autofocus_id(launcher_view::AUTOFOCUS_ID)
        .with_sheet(style::sheet_for(Theme::Dark))
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
        .on_popup(launcher_view::menu_popup_message)
        .run_offscreen(
            SURFACE_SIZE,
            clock,
            vec![
                ScriptStep::Capture,
                ScriptStep::Message(LauncherMsg::ContextMenuOpened {
                    target: launcher_view::MenuTarget::Tile {
                        id: "firefox".into(),
                    },
                    at: (8.0, 8.0),
                    node: "tile_firefox".into(),
                }),
                // The frame hook's anchor handshake, driven by hand: the
                // offscreen loop runs no `on_frame` hooks, so with no
                // published box the anchor falls back to the local point.
                ScriptStep::Message(LauncherMsg::MenuAnchorReady),
                ScriptStep::Capture,
                ScriptStep::Message(LauncherMsg::ContextMenuDismissed),
                ScriptStep::Capture,
            ],
        )
        .expect("the open → dismiss context-menu script runs offscreen");
    assert_eq!(frames.len(), 3);
    assert!(
        frames_differ(&frames, 0, 1),
        "the menu must paint over the launcher frame"
    );
    assert!(
        !frames_differ(&frames, 0, 2),
        "dismissing the menu must restore the frame"
    );
}

/// Critical 3: an open popup holds the seat's keyboard grab, so the seat's
/// keys route to the popup tree, not the launcher root. This drives the real
/// offscreen loop: the menu opens, the compositor hands the popup surface the
/// keyboard (`KeyboardEnter { target: Popup }`), Escape arrives there, and the
/// popup must dismiss itself — the frame returns to the launcher rest frame.
#[test]
fn escape_reaches_the_open_popup_and_dismisses_it() {
    use icedtea_ui::window::keyboard::{KeyEvent, Mods};
    use icedtea_ui::window::popup::PopupKey;
    use icedtea_ui::window::{InputEvent, SurfaceTarget};

    fn escape() -> InputEvent {
        InputEvent::Key(KeyEvent {
            keycode: 0,
            keysym: xkbcommon::xkb::Keysym::from(xkbcommon::xkb::keysyms::KEY_Escape),
            base: xkbcommon::xkb::Keysym::from(xkbcommon::xkb::keysyms::KEY_Escape),
            utf8: None,
            mods: Mods::empty(),
            consumed: Mods::empty(),
            pressed: true,
            repeat: false,
            serial: 0,
            time_ms: 0,
        })
    }

    let dir = app_dir();
    let (model, _) = seeded_model(&dir);
    let clock = Rc::new(ManualClock::new());
    let frames = App::new(model, launcher_view::update, launcher_view::view)
        .with_autofocus_id(launcher_view::AUTOFOCUS_ID)
        .with_sheet(style::sheet_for(Theme::Dark))
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
        .on_popup(launcher_view::menu_popup_message)
        .run_offscreen(
            SURFACE_SIZE,
            clock,
            vec![
                ScriptStep::Capture,
                ScriptStep::Message(LauncherMsg::ContextMenuOpened {
                    target: launcher_view::MenuTarget::Tile {
                        id: "firefox".into(),
                    },
                    at: (8.0, 8.0),
                    node: "tile_firefox".into(),
                }),
                ScriptStep::Message(LauncherMsg::MenuAnchorReady),
                ScriptStep::Capture,
                // The compositor hands the popup surface the keyboard: the
                // first offscreen popup is key 0 (`rt.next_popup_key`).
                ScriptStep::Event(InputEvent::KeyboardEnter {
                    serial: 1,
                    target: SurfaceTarget::Popup(PopupKey::from_raw(0)),
                }),
                ScriptStep::Event(escape()),
                ScriptStep::Capture,
            ],
        )
        .expect("the open → escape script runs offscreen");
    assert_eq!(frames.len(), 3);
    assert!(
        frames_differ(&frames, 0, 1),
        "the menu must paint over the launcher frame"
    );
    assert!(
        !frames_differ(&frames, 0, 2),
        "Escape on the popup must dismiss it and restore the launcher frame"
    );
}

/// The first node reachable from `v` whose id is `id`.
fn view_by_id<'a>(
    v: &'a icedtea_ui::view::View<LauncherMsg>,
    id: &str,
) -> Option<&'a icedtea_ui::view::View<LauncherMsg>> {
    if v.props.str(icedtea_ui::view::PropName::Id) == Some(id) {
        return Some(v);
    }
    v.children.iter().find_map(|c| view_by_id(c, id))
}

/// Critical fix: the handler's click point is node-local, so the menu must
/// anchor in **window-frame** space. This runs the real offscreen layout, the
/// production `pending_menu_boxes` publication the frame hook uses, the real
/// row handler and the real `update`, then checks the emitted anchor is the
/// row's window origin plus the local point — not the local point alone.
#[test]
fn the_context_menu_anchor_is_in_window_frame_space() {
    use icedtea_ui::view::{Cmd, EventKind};
    use icedtea_ui::window::pointer::BTN_RIGHT;
    use icedtea_ui::window::popup::PopupAnchorPoint;

    let dir = app_dir();
    // The real laid-out tree gives each row's window-frame border box.
    let (model, _) = seeded_model(&dir);
    let laid = probe(Theme::Dark, model);
    let mut boxes = HashMap::new();
    for id in ["app_firefox", "app_firetools", "app_music"] {
        boxes.insert(id.to_string(), border_box_of(&laid, id));
    }
    // A row genuinely below the surface top.
    let (node, row_box) = boxes
        .iter()
        .filter(|(_, b)| b.y > 40.0)
        .max_by(|a, b| a.1.y.total_cmp(&b.1.y))
        .map(|(id, b)| (id.clone(), *b))
        .expect("a low app row is laid out");
    assert!(
        row_box.y > 40.0,
        "the chosen row sits below the surface top: {row_box:?}"
    );

    // A second model carrying the published box, so the real handler folds the
    // anchor through the real `update` (the frame hook's
    // `MenuAnchorReady` handshake, driven by hand here because `run_offscreen`
    // runs no frame hooks).
    let (mut model, _) = seeded_model(&dir);
    model.menu_boxes.borrow_mut().insert(node.clone(), row_box);
    let (local_x, local_y) = (4.0_f64, 7.0_f64);
    let v = launcher_view::view(&model);
    let msg = view_by_id(&v, &node)
        .expect("the laid-out row is in the view")
        .handlers
        .fire_pair_button(EventKind::PointerUp, local_x, local_y, BTN_RIGHT)
        .expect("a pointer-up handler");
    let requested = launcher_view::update(&mut model, msg);
    assert!(
        matches!(requested, Cmd::None),
        "the popup waits for the frame hook's anchor"
    );
    let cmd = launcher_view::update(&mut model, LauncherMsg::MenuAnchorReady);
    let Cmd::OpenPopup { anchor, .. } = cmd else {
        panic!("the menu opens a popup: {cmd:?}");
    };
    let PopupAnchorPoint::Rect(rect) = anchor else {
        panic!("the anchor is a rect");
    };
    assert_eq!(
        (f64::from(rect.x), f64::from(rect.y)),
        (
            f64::from(row_box.x) + local_x,
            f64::from(row_box.y) + local_y
        ),
        "the anchor must lift the local point by the row's window-frame origin"
    );
    assert!(
        rect.y > 40.0,
        "the anchor is in window space, not the local y ({local_y})"
    );
}

/// The rail's entries fill its column, and the content starts where the padding of
/// its own column ends, with no gap besides. Mutation check: give either of them
/// a margin, which counts.
#[test]
fn the_rail_is_one_gap_from_the_content() {
    let dir = app_dir();
    let (model, _) = seeded_model(&dir);
    let probe = probe(Theme::Dark, model);
    let rail = border_box_of(&probe, "launcher_rail");
    let actions = border_box_of(&probe, "launcher_rail_actions");
    let content = border_box_of(&probe, "launcher_content");
    assert_eq!((actions.x, actions.width), (rail.x, rail.width));
    let gap = content.x - (rail.x + rail.width);
    assert!(
        (gap - 20.0).abs() < 0.5,
        "one 20px gap between the rail and the content, not {gap}px: {rail:?} {content:?}"
    );
}

/// Acceptance (spec §1–§2): the Win10 shape end to end. Pinned rests as a left
/// rail beside the pinned body with the `All apps ›` toggle on the header; the
/// rendered toggle's own click folds through the real `update` into `AllApps`;
/// the All-apps view then lays the A–Z list out as the content column beside
/// the same rail, one letter header per alphabet bucket, with the toggle gone.
///
/// The unit suite pins each piece separately; what this adds is the real
/// offscreen allocation at both ends and the shape surviving a mode switch
/// driven by the rendered control, so a dispatch that renders the right ids in
/// the wrong place (or a rail that stops being a left column) fails here.
#[test]
fn win10_panel_shape_carries_the_rail_the_toggle_and_the_az_list_across_the_switch() {
    use icedtea_ui::view::EventKind;

    let dir = app_dir();

    // Pinned, laid out: rail left of the pinned content, toggle on the header,
    // no A–Z list.
    let (pinned_model, _) = seeded_model(&dir);
    let pinned = probe(Theme::Dark, pinned_model);
    let rail = border_box_of(&pinned, "launcher_rail");
    let content = border_box_of(&pinned, "launcher_content");
    assert_beside(
        rail,
        content,
        "the rail is a left column beside the pinned content",
    );
    assert!(
        border_box_of(&pinned, "launcher_all_toggle").width > 0.0,
        "Pinned lays out the All-apps toggle"
    );
    assert!(
        !has_id(&pinned, "launcher_allapps"),
        "Pinned does not render the A–Z list"
    );

    // The switch itself, through the rendered toggle and the real `update`.
    let (mut model, _) = seeded_model(&dir);
    let msg = view_by_id(&launcher_view::view(&model), "launcher_all_toggle")
        .expect("the toggle is in the Pinned view")
        .handlers
        .fire_unit(EventKind::Click)
        .expect("the toggle carries a click handler");
    assert!(matches!(msg, LauncherMsg::AllAppsToggled));
    let _ = launcher_view::update(&mut model, msg);
    assert_eq!(model.mode(), launcher_view::Mode::AllApps);

    // All apps, laid out: the A–Z list is the content column beside the rail,
    // one letter header per `alphabet()` bucket in its order (letters
    // ascending, `'#'` last), with the toggle gone. Capture the model's
    // buckets before `probe` consumes it, so the laid-out headers must match
    // the model exactly — a dropped, extra or misplaced bucket fails, not just
    // a sample of two.
    let expected_letters: Vec<char> = model.alphabet().iter().map(|(letter, _)| *letter).collect();
    let allapps = probe(Theme::Dark, model);
    let rail = border_box_of(&allapps, "launcher_rail");
    let az = border_box_of(&allapps, "launcher_allapps");
    assert_beside(
        rail,
        az,
        "the A–Z list is the content column beside the rail",
    );
    assert!(
        border_box_of(&allapps, "launcher_back").width > 0.0,
        "All apps lays out the Back control"
    );
    let laid_letters: Vec<char> = allapps
        .root()
        .descendants()
        .filter_map(|n| n.id())
        .filter_map(|id| {
            id.as_str()
                .strip_prefix("launcher_letter_")
                .and_then(|bucket| bucket.chars().next())
        })
        .collect();
    assert_eq!(
        laid_letters, expected_letters,
        "the A–Z list lays out every `alphabet()` bucket, in order, and nothing else"
    );
    for letter in &expected_letters {
        assert!(
            border_box_of(&allapps, &format!("launcher_letter_{letter}")).width > 0.0,
            "the {letter} bucket header lays out"
        );
    }
    assert!(
        !has_id(&allapps, "launcher_all_toggle"),
        "All apps does not render the toggle"
    );
}

/// Acceptance (spec §2): the `All apps ›` and `‹ Back` controls are the mode
/// transitions, and they round-trip. Driven through the rendered views'
/// handlers and the real `update`, then laid out, so the restored Pinned menu
/// is the full shape, not merely a `mode` write.
#[test]
fn the_rendered_back_control_restores_the_laid_out_pinned_shape() {
    use icedtea_ui::view::EventKind;

    let dir = app_dir();
    let (mut model, _) = seeded_model(&dir);

    let fire = |model: &mut LauncherModel, id: &str| {
        let v = launcher_view::view(model);
        view_by_id(&v, id)
            .unwrap_or_else(|| panic!("#{id} is in the view"))
            .handlers
            .fire_unit(EventKind::Click)
            .unwrap_or_else(|| panic!("#{id} carries a click handler"))
    };

    let msg = fire(&mut model, "launcher_all_toggle");
    let _ = launcher_view::update(&mut model, msg);
    assert_eq!(model.mode(), launcher_view::Mode::AllApps);
    let msg = fire(&mut model, "launcher_back");
    assert!(matches!(msg, LauncherMsg::BackToPinned));
    let _ = launcher_view::update(&mut model, msg);
    assert_eq!(model.mode(), launcher_view::Mode::Pinned);

    let pinned = probe(Theme::Dark, model);
    let rail = border_box_of(&pinned, "launcher_rail");
    let content = border_box_of(&pinned, "launcher_content");
    assert_beside(
        rail,
        content,
        "the restored Pinned menu is still rail-beside-content",
    );
    assert!(
        border_box_of(&pinned, "launcher_all_toggle").width > 0.0,
        "the restored Pinned menu offers the toggle again"
    );
    assert!(
        !has_id(&pinned, "launcher_allapps"),
        "the A–Z list is gone after Back"
    );
}

/// A model in All-apps mode over enough apps for several pages.
fn long_all_apps_model() -> (LauncherModel, Rc<MockWm>) {
    let wm = Rc::new(MockWm {
        spawns: RefCell::new(Vec::new()),
        succeed: Cell::new(true),
    });
    let mut model = LauncherModel::new(wm.clone());
    let dir = TempDir::new("launcher-long");
    for letter in 'A'..='Z' {
        for n in 0..2 {
            std::fs::write(
                dir.path()
                    .join(format!("{}{n}.desktop", letter.to_ascii_lowercase())),
                format!("[Desktop Entry]\nType=Application\nName={letter} app {n}\nExec=true\n"),
            )
            .expect("write a desktop entry");
        }
    }
    // `open` scans the directory; the model keeps the index, not the files.
    model.dirs = vec![dir.path().to_path_buf()];
    model.open();
    let _ = launcher_view::update(&mut model, LauncherMsg::AllAppsToggled);
    (model, wm)
}

/// Every list is longer than the panel, so it must scroll inside it: the
/// panel keeps its size, and its chrome and the list's own header stay put.
#[test]
fn a_long_list_stays_inside_the_panel_in_every_mode() {
    for (message, header, scroller, list) in [
        (
            LauncherMsg::BackToPinned,
            "launcher_all_toggle",
            "launcher_pinned_scroll",
            "launcher_pinned_list",
        ),
        (
            LauncherMsg::AllAppsToggled,
            "launcher_back",
            "launcher_allapps_scroll",
            "launcher_allapps",
        ),
        (
            LauncherMsg::SearchChanged("app".to_string()),
            "launcher_pinned_header",
            "launcher_pinned_scroll",
            "launcher_pinned_list",
        ),
    ] {
        let (mut model, _) = long_all_apps_model();
        let _ = launcher_view::update(&mut model, message.clone());
        let probe = probe(Theme::Dark, model);
        let panel = border_box_of(&probe, "launcher");
        assert_eq!(
            (panel.width, panel.height),
            (LAUNCHER_SIZE.0 as f32, LAUNCHER_SIZE.1 as f32),
            "{message:?}: the panel is not its whole surface"
        );
        let view = border_box_of(&probe, scroller);
        let content = border_box_of(&probe, list);
        assert!(
            view.height > 400.0 && view.width > 400.0,
            "{message:?}: the list should fill what the chrome leaves: {view:?}"
        );
        assert!(
            content.height > 2.0 * view.height,
            "{message:?}: {content:?}"
        );
        for id in [
            "launcher_top",
            "launcher_search",
            "launcher_rail",
            "launcher_power",
            header,
            scroller,
        ] {
            let rect = border_box_of(&probe, id);
            assert!(
                rect.x >= panel.x
                    && rect.y >= panel.y
                    && rect.right() <= panel.right()
                    && rect.bottom() <= panel.bottom(),
                "{message:?}: #{id} left the panel: {rect:?}"
            );
        }
    }
}

/// Spec §1: the search box is stretched across the width and the rail is a
/// narrow column, so the content gets the panel.
#[test]
fn the_search_box_and_content_get_the_width_not_the_rail() {
    let dir = app_dir();
    let probe = probe(Theme::Dark, seeded_model(&dir).0);
    let panel = LAUNCHER_SIZE.0 as f32;
    assert!(border_box_of(&probe, "launcher_search").width > panel / 2.0);
    assert!(border_box_of(&probe, "launcher_rail").width < panel / 4.0);
    let tiles = border_box_of(&probe, "launcher_tiles");
    assert!(
        tiles.right() <= panel,
        "the tiles run off the panel: {tiles:?}"
    );
}

/// The wheel reaches the last app, and clicking it launches it.
#[test]
fn the_last_app_is_reachable_with_the_wheel() {
    let (model, wm) = long_all_apps_model();
    let rect = border_box_of(
        &probe(Theme::Dark, long_all_apps_model().0),
        "launcher_allapps_scroll",
    );
    // Input, not pixels: a bare sheet paints in a fraction of the theme's time.
    let sheet = icedtea_ui::css::cascade::CompiledSheet::compile("button { min-height: 30px; }");
    let (x, y) = (
        f64::from(rect.x + rect.width / 2.0),
        f64::from(rect.bottom() - 10.0),
    );
    let button = |pressed| {
        ScriptStep::Event(InputEvent::PointerButton {
            button: BTN_LEFT,
            pressed,
            serial: 1,
            time_ms: 0,
        })
    };
    App::new(model, launcher_view::update, launcher_view::view)
        .with_sheet(sheet)
        .with_fonts(FontDatabase::new())
        .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
        .run_offscreen(
            SURFACE_SIZE,
            Rc::new(ManualClock::new()),
            vec![
                // One layout first: there is nothing to point at before it.
                ScriptStep::Capture,
                ScriptStep::Event(InputEvent::pointer_enter(x, y, 1)),
                ScriptStep::Event(InputEvent::Scroll(Scroll {
                    dx: 0.0,
                    dy: 100_000.0,
                    source: ScrollSource::Wheel,
                    stop: false,
                    time_ms: 0,
                })),
                // The button lands on what the last frame showed.
                ScriptStep::Capture,
                button(true),
                button(false),
            ],
        )
        .expect("the launcher runs offscreen");
    assert_eq!(*wm.spawns.borrow(), vec!["z1".to_string()]);
}

/// A letter jump highlights its row and scrolls it into view.
#[test]
fn a_letter_jump_shows_the_row_it_selected() {
    let (mut model, _) = long_all_apps_model();
    let _ = launcher_view::update(&mut model, LauncherMsg::LetterJump('t'));
    let probe = probe(Theme::Dark, model);
    let view = border_box_of(&probe, "launcher_allapps_scroll");
    let row = border_box_of(&probe, "app_t0");
    assert!(
        row.y >= view.y && row.bottom() <= view.bottom(),
        "the selected row {row:?} is outside the list {view:?}"
    );
    let classes = node_by_id(&probe, "app_t0").classes();
    assert!(classes.iter().any(|c| c.as_str() == "active"));
}

/// With a list several pages long and a name far too long for a row, the
/// tiles are still on screen, beside the first rows.
#[test]
fn the_tiles_stay_on_screen_beside_a_long_list() {
    let (mut model, _) = long_all_apps_model();
    let dir = TempDir::new("launcher-long-name");
    for n in 0..60 {
        std::fs::write(
            dir.path().join(format!("app{n}.desktop")),
            format!(
                "[Desktop Entry]\nName=App {n} {}\nExec=true\n",
                "with a very long name ".repeat(8)
            ),
        )
        .expect("write a desktop entry");
    }
    model.dirs = vec![dir.path().to_path_buf()];
    model.seed(&icedtea_registry_schema::LauncherConfig {
        tile_groups: vec![icedtea_registry_schema::TileGroup {
            name: "Work".to_string(),
            ids: vec!["app1".to_string(), "app2".to_string()],
            size: 1,
        }],
        ..icedtea_registry_schema::LauncherConfig::default()
    });
    model.open();
    let probe = probe(Theme::Dark, model);
    let view = border_box_of(&probe, "launcher_pinned_scroll");
    let tiles = border_box_of(&probe, "launcher_tiles");
    assert!(
        tiles.y >= view.y && tiles.bottom() <= view.bottom() && tiles.right() <= view.right(),
        "tiles {tiles:?} are outside the list's view {view:?}"
    );
}

/// The launcher under a sheet just big enough to lay it out, with every
/// message it folds.
fn run_logged(
    model: LauncherModel,
    steps: Vec<ScriptStep<LauncherMsg>>,
) -> (icedtea_ui::view::Frames, Vec<String>) {
    let log: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = log.clone();
    let frames = App::new(
        model,
        move |m: &mut LauncherModel, msg| {
            sink.borrow_mut().push(format!("{msg:?}"));
            launcher_view::update(m, msg)
        },
        launcher_view::view,
    )
    .with_autofocus_id(launcher_view::AUTOFOCUS_ID)
    .with_tab_from(launcher_view::tab_from)
    .with_popups_dismissed_by_press(true)
    .on_popup(launcher_view::menu_popup_message)
    .with_sheet(small_sheet())
    .with_fonts(FontDatabase::new())
    .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
    .run_offscreen(SURFACE_SIZE, Rc::new(ManualClock::new()), steps)
    .expect("the launcher runs offscreen");
    let log = log.borrow().clone();
    (frames, log)
}

fn small_sheet() -> icedtea_ui::css::cascade::CompiledSheet {
    icedtea_ui::css::cascade::CompiledSheet::compile(
        "button { min-height: 30px; } button:hover { background-color: #00ff00; }
         popup { background-color: #ff0000; }",
    )
}

/// The middle of a node in the pinned view, as [`run_logged`] lays it out.
fn middle_of(id: &str) -> (f64, f64) {
    let rect = rect_of(id);
    (
        f64::from(rect.x + rect.width / 2.0),
        f64::from(rect.y + rect.height / 2.0),
    )
}

/// The border box of a node in the pinned view, as [`run_logged`] lays it
/// out.
fn rect_of(id: &str) -> icedtea_ui::layout::Rect {
    let clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
    let probe = App::new(pinned_model(), launcher_view::update, launcher_view::view)
        .probe(
            SURFACE_SIZE,
            small_sheet(),
            FontDatabase::new(),
            IconTheme::with_name_and_roots("hicolor", vec![]),
            clock,
        )
        .expect("the launcher lays out offscreen");
    border_box_of(&probe, id)
}

fn pinned_model() -> LauncherModel {
    let (mut model, _) = long_all_apps_model();
    let _ = launcher_view::update(&mut model, LauncherMsg::BackToPinned);
    model
}

fn click((x, y): (f64, f64)) -> Vec<ScriptStep<LauncherMsg>> {
    let button = |pressed| {
        ScriptStep::Event(InputEvent::PointerButton {
            button: BTN_LEFT,
            pressed,
            serial: 1,
            time_ms: 0,
        })
    };
    vec![
        ScriptStep::Event(InputEvent::pointer_enter(x, y, 1)),
        button(true),
        button(false),
        ScriptStep::Capture,
    ]
}

fn key(keysym: u32, text: Option<&str>) -> ScriptStep<LauncherMsg> {
    use icedtea_ui::window::keyboard::{KeyEvent, Mods};
    let keysym = xkbcommon::xkb::Keysym::from(keysym);
    ScriptStep::Event(InputEvent::Key(KeyEvent {
        keycode: 0,
        keysym,
        base: keysym,
        utf8: text.map(str::to_string),
        mods: Mods::empty(),
        consumed: Mods::empty(),
        pressed: true,
        repeat: false,
        serial: 0,
        time_ms: 0,
    }))
}

/// A name on two lines fits the tile, whose size is the same as any other's.
// Mutation check: allow three lines in `tile_lines`, or make the icon 48 px,
// and the tile grows.
#[test]
fn a_tile_with_a_two_line_name_is_as_big_as_any() {
    let dir = TempDir::new("two-lines");
    for (id, name) in [
        ("one", "Files"),
        ("two", "Document Viewer And Printer"),
        ("wide", "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW"),
    ] {
        std::fs::write(
            dir.path().join(format!("{id}.desktop")),
            format!("[Desktop Entry]\nName={name}\nExec=true\n"),
        )
        .expect("an entry");
    }
    for theme in [Theme::Dark, Theme::Light] {
        let mut model = LauncherModel::new(Rc::new(MockWm {
            spawns: RefCell::new(Vec::new()),
            succeed: Cell::new(true),
        }));
        model.dirs = vec![dir.path().to_path_buf()];
        model.seed(&icedtea_registry_schema::LauncherConfig {
            pinned: ["one", "two", "wide"].map(String::from).to_vec(),
            ..Default::default()
        });
        model.open();
        let probe = probe(theme, model);
        let size = |id: &str| {
            let rect = border_box_of(&probe, id);
            (rect.width, rect.height)
        };
        assert_eq!(size("pinned_one").1, launcher_view::TILE_HEIGHT_PX as f32);
        for id in ["pinned_two", "pinned_wide"] {
            let tile = node_by_id(&probe, id);
            let rect = border_box_of(&probe, id);
            assert_eq!(size(id).1, size("pinned_one").1, "{id}");
            for inner in tile.descendants() {
                if let Some(inner) = probe.allocation(&inner).map(|a| a.border_box) {
                    assert!(
                        inner.bottom() <= rect.bottom(),
                        "{id}: {inner:?} in {rect:?}"
                    );
                }
            }
        }
        assert_eq!(size("pinned_two"), size("pinned_one"));
    }
}

/// `All apps ›` keeps the focus on the header button it is reused as, so the
/// letter jump has to work from there, and Enter then launches the app it
/// jumped to rather than pressing the button.
#[test]
fn a_letter_then_enter_works_right_after_all_apps_is_clicked() {
    use xkbcommon::xkb::keysyms::{KEY_Return, KEY_t};
    let mut steps = vec![ScriptStep::Capture];
    steps.extend(click(middle_of("launcher_all_toggle")));
    steps.extend([
        key(KEY_t, Some("t")),
        ScriptStep::Capture,
        key(KEY_Return, Some("\r")),
    ]);
    let (_, log) = run_logged(pinned_model(), steps);
    assert!(log.contains(&"LetterJump('t')".to_string()), "{log:?}");
    assert_eq!(log.last().map(String::as_str), Some("ActivateSelected"));
}

/// Tab goes on from the result that Down came to while the search box has the focus, and Down goes
/// on from there.
// Mutation check: leave out `with_tab_from`.
#[test]
fn tab_goes_on_from_the_selected_result_of_a_search() {
    use xkbcommon::xkb::keysyms::{KEY_Down, KEY_Tab, KEY_p};
    let steps = vec![
        ScriptStep::Capture,
        ScriptStep::Event(InputEvent::keyboard_enter(1)),
        ScriptStep::Capture,
        key(KEY_p, Some("p")),
        ScriptStep::Capture,
        key(KEY_Down, None),
        ScriptStep::Capture,
        key(KEY_Down, None),
        ScriptStep::Capture,
        key(KEY_Down, None),
        ScriptStep::Capture,
        key(KEY_Tab, None),
        ScriptStep::Capture,
        key(KEY_Down, None),
        ScriptStep::Capture,
    ];
    let (_, log) = run_logged(pinned_model(), steps);
    let mut rows = log.iter().filter(|msg| msg.starts_with("RowFocused"));
    let mut row = || rows.next().map(String::as_str);
    // "P app 0" and "P app 1" are the best, then comes the page of the settings with the pointer,
    // and of the others "A app 0" is the first.
    assert_eq!(row(), Some("RowFocused(All, App, \"a1\")"), "{log:?}");
    assert_eq!(row(), Some("RowFocused(All, App, \"b0\")"), "{log:?}");
}

/// Shift+Tab goes from the first result to the search box, which has the focus all the time, and
/// Tab goes to that result again.
// Mutation check: do not tell the one with the focus that Tab came back to it.
#[test]
fn shift_tab_goes_from_the_first_result_to_the_search_box() {
    use xkbcommon::xkb::keysyms::{KEY_Down, KEY_ISO_Left_Tab, KEY_Tab, KEY_Up, KEY_p};
    let mut steps = vec![
        ScriptStep::Capture,
        ScriptStep::Event(InputEvent::keyboard_enter(1)),
        ScriptStep::Capture,
        key(KEY_p, Some("p")),
        ScriptStep::Capture,
    ];
    for keysym in [KEY_Down, KEY_Up, KEY_ISO_Left_Tab, KEY_Tab] {
        steps.extend([key(keysym, None), ScriptStep::Capture]);
    }
    let (_, log) = run_logged(pinned_model(), steps);
    let up = log.iter().position(|msg| msg == "MoveUp");
    assert_eq!(
        log[up.expect("it went up") + 1..],
        [
            "SearchFocused(true)",
            "FocusMoved",
            "SearchFocused(false)",
            "RowFocused(All, App, \"p0\")",
            "FocusMoved",
        ]
    );
}

/// With nothing selected Enter presses the focused button; it does not launch
/// the first app behind it.
#[test]
fn enter_presses_the_focused_button() {
    use xkbcommon::xkb::keysyms::{KEY_Down, KEY_ISO_Left_Tab, KEY_Return};
    let mut steps = vec![ScriptStep::Capture];
    steps.extend(click(middle_of("launcher_all_toggle")));
    // The same button is `‹ Back` now.
    steps.extend([
        key(KEY_Return, Some("\r")),
        ScriptStep::Capture,
        key(KEY_Down, None),
        ScriptStep::Capture,
        // The focus went back from the row to a button: that is what Enter
        // means now, not the row selected before.
        key(KEY_ISO_Left_Tab, None),
        ScriptStep::Capture,
        key(KEY_Return, Some("\r")),
    ]);
    let (_, log) = run_logged(pinned_model(), steps);
    let log: Vec<&str> = log.iter().map(String::as_str).collect();
    assert_eq!(
        log[..7],
        [
            "FocusMoved",
            "AllAppsToggled",
            "BackToPinned",
            "MoveDown",
            "RowFocused(All, App, \"a0\")",
            "FocusMoved",
            "FocusMoved"
        ]
    );
    assert!(
        log.len() > 7 && !log.contains(&"ActivateSelected"),
        "Enter went to the row: {log:?}"
    );
}

/// The compositor's popup grab does not end for a click on the menu's own
/// parent surface, so the launcher dismisses it itself.
#[test]
fn a_press_elsewhere_in_the_launcher_closes_the_context_menu() {
    let mut steps = vec![
        ScriptStep::Capture,
        ScriptStep::Message(LauncherMsg::ContextMenuOpened {
            target: launcher_view::MenuTarget::App { id: "app1".into() },
            at: (8.0, 8.0),
            node: "app_app1".into(),
        }),
        ScriptStep::Message(LauncherMsg::MenuAnchorReady),
        ScriptStep::Capture,
    ];
    steps.extend(click(middle_of("launcher_content_title")));
    let (frames, log) = run_logged(pinned_model(), steps);
    assert!(frames_differ(&frames, 0, 1), "the menu opened");
    assert!(
        log.iter().any(|msg| msg.starts_with("MenuPopupDismissed")),
        "{log:?}"
    );
    assert!(!frames_differ(&frames, 0, 2), "the menu is still painted");
}

/// A menu item takes the focus with the click on it, then goes away with its
/// popup. Likewise a tile that unpins itself. The keyboard must go on working.
#[test]
fn the_keyboard_works_after_a_menu_action() {
    use icedtea_ui::window::SurfaceTarget;
    use icedtea_ui::window::popup::PopupKey;
    use xkbcommon::xkb::keysyms::{KEY_Down, KEY_Tab};
    let popup = SurfaceTarget::Popup(PopupKey::from_raw(0));
    let keyboard = |target| ScriptStep::Event(InputEvent::KeyboardEnter { serial: 1, target });
    let mut steps = vec![ScriptStep::Capture, keyboard(SurfaceTarget::Window)];
    steps.extend(click(middle_of("launcher_content_title")));
    steps.extend([
        ScriptStep::Message(LauncherMsg::ContextMenuOpened {
            target: launcher_view::MenuTarget::App { id: "app1".into() },
            at: (8.0, 8.0),
            node: "app_app1".into(),
        }),
        ScriptStep::Message(LauncherMsg::MenuAnchorReady),
        ScriptStep::Capture,
        keyboard(popup),
        key(KEY_Tab, None),
        key(KEY_Tab, None),
        ScriptStep::Capture,
        key(xkbcommon::xkb::keysyms::KEY_Return, None),
        ScriptStep::Capture,
        keyboard(SurfaceTarget::Window),
        key(KEY_Down, None),
    ]);
    let (_, log) = run_logged(pinned_model(), steps);
    assert!(
        log.iter().any(|msg| msg.starts_with("SetPinned")),
        "the menu item was not pressed: {log:?}"
    );
    assert_eq!(log.last().map(String::as_str), Some("MoveDown"), "{log:?}");
}

/// Up and Down go through the menu's items, which start with none of them
/// marked: Down at the first, Up at the last.
#[test]
fn the_arrow_keys_go_through_the_menu() {
    use icedtea_ui::window::SurfaceTarget;
    use icedtea_ui::window::popup::PopupKey;
    use xkbcommon::xkb::keysyms::{KEY_Down, KEY_Return, KEY_Up};
    let pressed_after = |arrows: &[u32]| {
        let mut steps = vec![
            ScriptStep::Capture,
            ScriptStep::Message(LauncherMsg::ContextMenuOpened {
                target: launcher_view::MenuTarget::App { id: "app1".into() },
                at: (8.0, 8.0),
                node: "app_app1".into(),
            }),
            ScriptStep::Message(LauncherMsg::MenuAnchorReady),
            ScriptStep::Capture,
            ScriptStep::Event(InputEvent::KeyboardEnter {
                serial: 1,
                target: SurfaceTarget::Popup(PopupKey::from_raw(0)),
            }),
        ];
        steps.extend(arrows.iter().map(|arrow| key(*arrow, None)));
        steps.push(key(KEY_Return, None));
        let (_, log) = run_logged(pinned_model(), steps);
        let ready = log.iter().position(|msg| msg == "MenuAnchorReady");
        let after = &log[ready.expect("the menu was opened")..];
        after
            .iter()
            .find(|msg| {
                ["ActivateResult", "SetPinned", "OpenFileLocation"]
                    .iter()
                    .any(|item| msg.starts_with(item))
            })
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(pressed_after(&[]), "", "nothing is marked to begin with");
    assert!(pressed_after(&[KEY_Down]).starts_with("ActivateResult"));
    assert!(pressed_after(&[KEY_Down, KEY_Down]).starts_with("SetPinned"));
    assert!(pressed_after(&[KEY_Up]).starts_with("OpenFileLocation"));
    assert!(pressed_after(&[KEY_Up, KEY_Down]).starts_with("ActivateResult"));
}

/// Going through a menu and closing it leaves the launcher as it was: its
/// search box never lost the focus, and the selected app is still selected.
#[test]
fn a_cancelled_menu_leaves_the_selection() {
    use icedtea_ui::window::SurfaceTarget;
    use icedtea_ui::window::popup::PopupKey;
    use xkbcommon::xkb::keysyms::{KEY_Down, KEY_Escape};
    let keyboard = |target| ScriptStep::Event(InputEvent::KeyboardEnter { serial: 1, target });
    let (_, log) = run_logged(
        pinned_model(),
        vec![
            ScriptStep::Capture,
            keyboard(SurfaceTarget::Window),
            key(KEY_Down, None),
            ScriptStep::Message(LauncherMsg::ContextMenuOpened {
                target: launcher_view::MenuTarget::App { id: "app1".into() },
                at: (8.0, 8.0),
                node: "app_app1".into(),
            }),
            ScriptStep::Message(LauncherMsg::MenuAnchorReady),
            ScriptStep::Capture,
            keyboard(SurfaceTarget::Popup(PopupKey::from_raw(0))),
            key(KEY_Down, None),
            ScriptStep::Capture,
            key(KEY_Escape, None),
            ScriptStep::Capture,
            keyboard(SurfaceTarget::Window),
            ScriptStep::Capture,
        ],
    );
    let opened = log.iter().position(|msg| msg == "MenuAnchorReady");
    let after = &log[opened.expect("the menu was opened")..];
    assert!(
        after
            .iter()
            .any(|msg| msg.starts_with("MenuPopupDismissed")),
        "Escape did not close the menu: {log:?}"
    );
    assert!(
        !after.iter().any(|msg| msg == "FocusMoved"),
        "the focus never left the search box: {log:?}"
    );
}

/// The pointer was on the menu when it closed. Its position there means
/// nothing in the launcher, so no launcher button lights up.
#[test]
fn closing_the_menu_under_the_pointer_hovers_nothing_behind_it() {
    use icedtea_ui::window::SurfaceTarget;
    use icedtea_ui::window::popup::PopupKey;
    let popup = SurfaceTarget::Popup(PopupKey::from_raw(0));
    // The overlap of two buttons, each in its own surface's space: the first
    // A–Z row's top edge and a menu item, which spans the 200px menu.
    let row = rect_of("app_a0");
    let (x, y) = (f64::from(row.x) + 20.0, f64::from(row.y) + 4.0);
    assert!(
        x < 190.0 && y < 140.0,
        "the point must be on a menu item as well: {row:?}"
    );
    let steps = vec![
        ScriptStep::Capture,
        ScriptStep::Message(LauncherMsg::ContextMenuOpened {
            target: launcher_view::MenuTarget::App { id: "app1".into() },
            at: (8.0, 8.0),
            node: "app_app1".into(),
        }),
        ScriptStep::Message(LauncherMsg::MenuAnchorReady),
        ScriptStep::Capture,
        ScriptStep::Event(InputEvent::PointerEnter {
            x,
            y,
            serial: 1,
            target: popup,
        }),
        ScriptStep::Capture,
        ScriptStep::Message(LauncherMsg::ContextMenuDismissed),
        // The compositor's leave for the surface that went away.
        ScriptStep::Event(InputEvent::PointerLeave),
        ScriptStep::Capture,
    ];
    let (frames, _) = run_logged(pinned_model(), steps);
    assert!(frames_differ(&frames, 1, 2), "a menu item was hovered");
    assert!(
        !frames_differ(&frames, 0, 3),
        "something in the launcher is lit"
    );
}

/// Nothing in the rail may move under the pointer when a status comes.
#[test]
fn a_status_line_does_not_move_the_power_buttons() {
    let ids = [
        "launcher_user",
        "launcher_rail_files",
        "launcher_rail_settings",
        "launcher_power",
    ];
    let boxes = |model| {
        let probe = probe(Theme::Dark, model);
        let status =
            has_id(&probe, "launcher_status").then(|| border_box_of(&probe, "launcher_status"));
        (ids.map(|id| border_box_of(&probe, id)), status)
    };
    let (before, none) = boxes(pinned_model());
    assert!(none.is_none());
    let mut model = pinned_model();
    // "No .desktop file for …", at length.
    let _ = launcher_view::update(
        &mut model,
        LauncherMsg::OpenFileLocation("a long name ".repeat(20)),
    );
    let (after, status) = boxes(model);
    assert_eq!(before, after);
    let status = status.expect("the status line is laid out");
    let panel = {
        let mut model = pinned_model();
        let _ = launcher_view::update(
            &mut model,
            LauncherMsg::OpenFileLocation("a long name ".repeat(20)),
        );
        border_box_of(&probe(Theme::Dark, model), "launcher")
    };
    assert!(
        status.height > 0.0 && status.right() <= panel.right() && status.bottom() <= panel.bottom(),
        "the status line does not fit: {status:?} in {panel:?}"
    );
}

/// Escape can close the menu while a button is held on it, and then the
/// release goes nowhere. The next click must work all the same.
#[test]
fn a_click_works_after_the_menu_closed_under_a_held_button() {
    use icedtea_ui::window::SurfaceTarget;
    use icedtea_ui::window::popup::PopupKey;
    let popup = SurfaceTarget::Popup(PopupKey::from_raw(0));
    let mut steps = vec![
        ScriptStep::Capture,
        ScriptStep::Message(LauncherMsg::ContextMenuOpened {
            target: launcher_view::MenuTarget::App { id: "app1".into() },
            at: (8.0, 8.0),
            node: "app_app1".into(),
        }),
        ScriptStep::Message(LauncherMsg::MenuAnchorReady),
        ScriptStep::Capture,
        ScriptStep::Event(InputEvent::PointerEnter {
            x: f64::from(launcher_view::MENU_WIDTH) / 2.0,
            y: 71.0,
            serial: 1,
            target: popup,
        }),
        ScriptStep::Event(InputEvent::PointerButton {
            button: BTN_LEFT,
            pressed: true,
            serial: 2,
            time_ms: 0,
        }),
        ScriptStep::Event(InputEvent::KeyboardEnter {
            serial: 3,
            target: popup,
        }),
        key(xkbcommon::xkb::keysyms::KEY_Escape, None),
        ScriptStep::Event(InputEvent::PointerLeave),
    ];
    steps.extend(click(middle_of("launcher_all_toggle")));
    let (_, log) = run_logged(pinned_model(), steps);
    assert!(
        log.iter().any(|msg| msg.starts_with("MenuPopupDismissed")),
        "{log:?}"
    );
    assert_eq!(log.last().map(String::as_str), Some("AllAppsToggled"));
}

/// A click away from the menu is only that, whatever it lands on: an app does
/// not start and "Suspend" does not suspend. The click after it is a click.
#[test]
fn the_click_that_closes_the_menu_presses_nothing() {
    let toggle = middle_of("launcher_all_toggle");
    let log_after = |clicks: usize| {
        let mut steps = vec![
            ScriptStep::Capture,
            ScriptStep::Message(LauncherMsg::ContextMenuOpened {
                target: launcher_view::MenuTarget::App { id: "app1".into() },
                at: (8.0, 8.0),
                node: "app_app1".into(),
            }),
            ScriptStep::Message(LauncherMsg::MenuAnchorReady),
            ScriptStep::Capture,
        ];
        for _ in 0..clicks {
            steps.extend(click(toggle));
        }
        run_logged(pinned_model(), steps).1
    };
    let first = log_after(1);
    assert!(
        first
            .iter()
            .any(|msg| msg.starts_with("MenuPopupDismissed"))
            && !first.iter().any(|msg| msg == "AllAppsToggled"),
        "{first:?}"
    );
    let second = log_after(2);
    assert_eq!(second.last().map(String::as_str), Some("AllAppsToggled"));
}

/// Nor does its release, when another button goes down before it comes up.
#[test]
fn a_second_button_does_not_revive_the_click_that_closed_the_menu() {
    use icedtea_ui::window::pointer::BTN_RIGHT;
    let press = |button, pressed| {
        ScriptStep::Event(InputEvent::PointerButton {
            button,
            pressed,
            serial: 9,
            time_ms: 0,
        })
    };
    let (x, y) = middle_of("app_a0");
    let mut steps = vec![
        ScriptStep::Capture,
        ScriptStep::Message(LauncherMsg::ContextMenuOpened {
            target: launcher_view::MenuTarget::App { id: "app1".into() },
            at: (8.0, 8.0),
            node: "app_app1".into(),
        }),
        ScriptStep::Message(LauncherMsg::MenuAnchorReady),
        ScriptStep::Capture,
    ];
    steps.extend(
        click((x, y))
            .into_iter()
            .filter(|step| !matches!(step, ScriptStep::Event(InputEvent::PointerButton { .. }))),
    );
    steps.extend([
        press(BTN_LEFT, true),
        press(BTN_RIGHT, true),
        press(BTN_LEFT, false),
        press(BTN_RIGHT, false),
    ]);
    let (_, log) = run_logged(pinned_model(), steps);
    assert!(
        log.iter().any(|msg| msg.starts_with("MenuPopupDismissed"))
            && !log.iter().any(|msg| msg.starts_with("Activate")),
        "{log:?}"
    );
}

/// Typing searches wherever the focus is: a click on "All apps" and back
/// leaves it on that button.
#[test]
fn typing_searches_after_a_click_took_the_focus() {
    use icedtea_ui::window::SurfaceTarget;
    use xkbcommon::xkb::keysyms::{KEY_a, KEY_p};
    let toggle = middle_of("launcher_all_toggle");
    let mut steps = vec![
        ScriptStep::Capture,
        ScriptStep::Event(InputEvent::KeyboardEnter {
            serial: 1,
            target: SurfaceTarget::Window,
        }),
    ];
    steps.extend(click(toggle));
    steps.push(ScriptStep::Message(LauncherMsg::BackToPinned));
    steps.push(ScriptStep::Capture);
    steps.extend([key(KEY_a, Some("a")), ScriptStep::Capture]);
    steps.extend([key(KEY_p, Some("p")), ScriptStep::Capture]);
    let (_, log) = run_logged(pinned_model(), steps);
    assert!(log.contains(&r#"Typed("a")"#.to_string()), "{log:?}");
    assert!(
        log.contains(&r#"SearchChanged("ap")"#.to_string()),
        "{log:?}"
    );
}

/// The rail comes first in the tree, but the keyboard opens on the search
/// box: Enter there must never press the rail's first button.
// Mutation check: open with `with_autofocus_first(true)` and the avatar
// takes the focus.
#[test]
fn the_menu_opens_with_the_focus_in_the_search_box() {
    let steps = vec![
        ScriptStep::Capture,
        ScriptStep::Event(InputEvent::KeyboardEnter {
            serial: 1,
            target: icedtea_ui::window::SurfaceTarget::Window,
        }),
        ScriptStep::Capture,
    ];
    let (_, log) = run_logged(pinned_model(), steps);
    assert!(log.contains(&"SearchFocused(true)".to_string()), "{log:?}");
}

/// Spec §3: four 126x96 tiles cross the column without running off it,
/// border and padding included.
// Mutation check: request `TILE_PX` without taking the chrome off and the
// tiles are 152px wide.
#[test]
fn four_pinned_tiles_fit_the_column_at_their_spec_size() {
    let mut model = pinned_model();
    for id in ["a0", "a1", "b0", "b1", "c0"] {
        let _ = launcher_view::update(&mut model, LauncherMsg::SetPinned(id.to_string(), true));
    }
    let probe = probe(Theme::Dark, model);
    let view = border_box_of(&probe, "launcher_pinned_scroll");
    let tile = |id: &str| border_box_of(&probe, &format!("pinned_{id}"));
    for id in ["a0", "a1", "b0", "b1"] {
        let rect = tile(id);
        assert_eq!(
            (rect.width, rect.height),
            (
                launcher_view::TILE_PX as f32,
                launcher_view::TILE_HEIGHT_PX as f32
            ),
            "{id}: {rect:?}"
        );
        assert!(rect.right() <= view.right(), "{id}: {rect:?} in {view:?}");
        assert_eq!(rect.y, tile("a0").y, "{id} is in the first row");
    }
    assert!(tile("c0").y > tile("a0").bottom(), "the fifth wraps");
}

/// The A–Z list's letters work from the rail's buttons as well, once the
/// power flyout they opened is closed.
#[test]
fn a_letter_jumps_with_the_focus_on_a_power_button() {
    use xkbcommon::xkb::keysyms::{KEY_Escape, KEY_t};
    let mut steps = vec![ScriptStep::Capture];
    steps.extend(click(middle_of("launcher_all_toggle")));
    steps.push(ScriptStep::Capture);
    steps.extend(click(middle_of("launcher_power")));
    steps.extend([
        ScriptStep::Capture,
        key(KEY_Escape, None),
        ScriptStep::Capture,
        key(KEY_t, Some("t")),
    ]);
    let (_, log) = run_logged(pinned_model(), steps);
    assert!(
        log.iter()
            .any(|msg| msg.starts_with("ContextMenuOpened { target: Power")),
        "{log:?}"
    );
    assert_eq!(log.last().map(String::as_str), Some("LetterJump('t')"));
}

/// The box takes over at the end of the text, wherever its caret was left.
#[test]
fn typing_goes_on_at_the_end_of_the_search() {
    use xkbcommon::xkb::keysyms::{KEY_Escape, KEY_Home, KEY_a, KEY_b, KEY_c};
    let mut steps = vec![ScriptStep::Capture];
    steps.extend(click(middle_of("launcher_search")));
    steps.extend([
        key(KEY_a, Some("a")),
        ScriptStep::Capture,
        key(KEY_Home, None),
    ]);
    steps.extend(click(middle_of("launcher_power")));
    steps.extend([
        ScriptStep::Capture,
        key(KEY_Escape, None),
        ScriptStep::Capture,
        key(KEY_b, Some("b")),
        ScriptStep::Capture,
        key(KEY_c, Some("c")),
    ]);
    let (_, log) = run_logged(pinned_model(), steps);
    assert!(log.contains(&r#"Typed("b")"#.to_string()), "{log:?}");
    assert_eq!(
        log.last().map(String::as_str),
        Some(r#"SearchChanged("abc")"#),
        "{log:?}"
    );
}

/// The open menu, with nobody touching it, commits nothing either. Its focused
/// search box has no blinking caret, so not even at a blink's rate.
#[test]
fn an_open_launcher_nobody_touches_stops_committing() {
    let compositor = icedtea_harness::Compositor::spawn();
    let socket = compositor.socket_path().to_path_buf();
    let (hello, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let window = icedtea_ui::window::Window::open_at_path(
            &socket,
            launcher_view::spec("bottom"),
            style::sheet_for(Theme::Dark),
            FontDatabase::new(),
        )
        .expect("the launcher opens");
        hello.send(window.commits()).expect("the test waits");
        let dir = app_dir();
        let (model, _wm) = seeded_model(&dir);
        let _ = App::new(model, launcher_view::update, launcher_view::view)
            .with_autofocus_first(true)
            .run(window);
    });
    let commits = ready
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the launcher never opened");
    let count = settled(&commits);
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(
        commits.load(std::sync::atomic::Ordering::Relaxed),
        count,
        "an idle launcher committed again"
    );
}

/// The power flyout itself asks for Log out's second press, wherever the bar
/// is: it lies over the status line when that is at the top.
#[test]
fn the_flyout_shows_that_log_out_asks_again() {
    use icedtea_shell::launcher::PowerAction;
    for bar_top in [false, true] {
        let mut model = pinned_model();
        model.bar_top = bar_top;
        let frames = App::new(model, launcher_view::update, launcher_view::view)
            .on_popup(launcher_view::menu_popup_message)
            .with_sheet(style::sheet_for(Theme::Dark))
            .with_fonts(FontDatabase::new())
            .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
            .run_offscreen(
                SURFACE_SIZE,
                Rc::new(ManualClock::new()),
                vec![
                    ScriptStep::Message(LauncherMsg::ContextMenuOpened {
                        target: launcher_view::MenuTarget::Power,
                        at: (f64::from(RAIL_PX), 0.0),
                        node: "launcher_power".into(),
                    }),
                    ScriptStep::Message(LauncherMsg::MenuAnchorReady),
                    ScriptStep::Capture,
                    ScriptStep::Message(LauncherMsg::Power(PowerAction::Logout)),
                    ScriptStep::Capture,
                ],
            )
            .expect("the launcher runs offscreen");
        let wanted = channels(ColorScheme::Dark.token("error_bg"));
        let red = |frame| {
            let (width, height) = frames.size();
            (0..width * height)
                .filter_map(|at| frames.pixel(frame, at % width, at / width))
                .filter(|px| Some([px.0, px.1, px.2]) == wanted)
                .count()
        };
        assert_eq!(red(0), 0, "bar_top {bar_top}: at rest");
        // A row of the flyout, less its text.
        let row = launcher_view::MENU_WIDTH as usize * 34;
        assert!(red(1) > row / 2, "bar_top {bar_top}: {} px", red(1));
    }
}
