# Windows-10-style Start Menu Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Rebuild the icedtea launcher as a Windows-10-style Start menu: a 640×600 panel with a left icon rail, a pinned grid and grouped tiles, an A–Z "All apps" mode, search-first results, icon rendering, right-click context menus, and taskbar pinning.

**Architecture:** The launcher's pure core (`shell/src/launcher/`) already owns the index, matcher, recency, pins, tiles and providers; this plan adds presentation state and derived data to `LauncherModel` (`mode`, `sections`, `alphabet`, `menu`) and rebuilds `view()` in `shell/src/launcher_view.rs` inside an unchanged layer-shell surface. Context menus reuse the existing `Cmd::OpenPopup` mechanism the clipboard popover uses. Taskbar pinning adds one config list and a panel prefix.

**Tech Stack:** Rust 2024 (workspace, `rust-version = "1.94"`), the in-repo `icedtea-ui` toolkit (retained views, `View` builders, `IconTheme`), `icedtea-config` (redb-backed settings), systemd-user session, plus shell/x11 tests as they exist.

**Spec:** `docs/superpowers/specs/2026-09-21-win10-start-menu-design.md`

## Global Constraints

- **No new dependency** is added by this plan.
- **No live tiles, no Uninstall, no tile Resize** — deliberately out of scope (spec §Non-goals, §4).
- **No compositor protocol change**: taskbar pins are config + panel rendering only; `TaskbarModel` is untouched.
- **Existing launcher tests must keep passing unchanged** — ranking, recency, pins, tiles, providers, power, keyboard navigation.
- Gates for every Rust task: `cargo test -p icedtea-shell`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`.
- Use `CARGO_INCREMENTAL=0` for test runs on this host (a corrupted incremental cache triggers a rustc `verify_ich` ICE).
- Never work on `develop`/`main`: this plan runs on a `feature/<TICKET>-<slug>` branch in a `.worktrees/` worktree.

---

### Task 1: `Mode` and the derived `sections` / `alphabet`

**Files:**
- Modify: `shell/src/launcher_view.rs` (model: `LauncherModel` fields, `LauncherModel::new`, `open`, new pure fns and `Mode`)
- Test: `shell/src/launcher_view.rs` (`mod tests`)

**Interfaces:**
- Consumes: `DesktopIndex::apps() -> &[DesktopEntry]`, `DesktopEntry { id, name, .. }`, `RecencyStore::adaptive_score(&str) -> u64`, `RecencyStore::snapshot() -> HashMap<String,(u64,u64)>`.
- Produces:
  - `pub enum Mode { Pinned, AllApps, Results }` (in `launcher_view`).
  - `LauncherModel.mode: Mode` (private field, read via `pub fn mode(&self) -> Mode`).
  - `pub struct AppSection { pub title: &'static str, pub ids: Vec<String> }`
  - `LauncherModel::sections(&self) -> Vec<AppSection>` — `"Recently added"` then `"Most used"`, each capped at `SECTION_CAP`.
  - `LauncherModel::alphabet(&self) -> Vec<(char, Vec<String>)>` — app ids by uppercased first char, ascending, `'#'` last.
  - `const SECTION_CAP: usize = 6;`

- [ ] **Step 1: Write the failing tests**

Add to `mod tests` in `shell/src/launcher_view.rs`:

```rust
    #[test]
    fn a_fresh_model_opens_in_pinned_mode() {
        let wm = Rc::new(MockWm::ok());
        let m = LauncherModel::new(wm);
        assert_eq!(m.mode(), Mode::Pinned, "the default empty-query view is Pinned");
    }

    #[test]
    fn sections_are_empty_until_something_is_recorded() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha"), entry("b", "Beta")]);
        assert!(
            m.sections().is_empty(),
            "an untouched recency store yields no section headers, not empty ones"
        );
    }

    #[test]
    fn sections_split_recent_from_most_used_and_cap() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let ids: Vec<String> = (0..8).map(|i| format!("app{i}")).collect();
        let entries: Vec<DesktopEntry> = ids
            .iter()
            .map(|id| entry(id, &id.to_uppercase()))
            .collect();
        m.index = DesktopIndex::from_entries(entries);
        // app0..app3 launched many times (most used); app4..app7 launched
        // last (recent). Order of `record` drives `seen`; repeat count
        // drives `adaptive_score`.
        for _ in 0..5 {
            for id in &ids[0..4] {
                m.recency.record(id);
            }
        }
        for id in &ids[4..8] {
            m.recency.record(id);
        }
        let sections = m.sections();
        assert_eq!(sections.len(), 2, "two headers once recency exists");
        assert_eq!(sections[0].title, "Recently added");
        assert_eq!(sections[1].title, "Most used");
        assert!(
            sections[0].ids.iter().all(|id| !ids[0..4].contains(id)),
            "the most-recently-recorded set is the last four, not the most used"
        );
        assert!(
            sections[0].ids.len() <= SECTION_CAP && sections[1].ids.len() <= SECTION_CAP,
            "each section is capped"
        );
    }

    #[test]
    fn alphabet_buckets_by_first_letter_ascending_with_hash_last() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![
            entry("z", "zed"),
            entry("a2", "beta"),
            entry("a1", "Alpha"),
            entry("n", "7zip"),
        ]);
        let alphabet = m.alphabet();
        let letters: Vec<char> = alphabet.iter().map(|(c, _)| *c).collect();
        assert_eq!(letters, vec!['A', 'B', 'Z', '#'], "ascending, '#' last");
        let a: Vec<&String> = alphabet[0].1.iter().collect();
        assert_eq!(a, vec!["a1"], "within a letter, index order");
        let hash: Vec<&String> = alphabet[3].1.iter().collect();
        assert_eq!(hash, vec!["n"], "a non-alphabetic name buckets under '#'");
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests::a_fresh_model_opens_in_pinned_mode launcher_view::tests::sections_are_empty_until_something_is_recorded launcher_view::tests::sections_split_recent_from_most_used_and_cap launcher_view::tests::alphabet_buckets_by_first_letter_ascending_with_hash_last`
Expected: FAIL to compile — `no method named mode`, `no method named sections`, `no method named alphabet`, `cannot find type Mode`.

- [ ] **Step 3: Add `Mode`, `AppSection`, and the fields**

In `shell/src/launcher_view.rs`, above `pub struct LauncherModel`, add:

```rust
/// Which middle view the panel shows: the pinned grid + tiles (default),
/// the alphabetical All-apps list, or ranked search results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Pinned,
    AllApps,
    Results,
}

/// How many apps a derived section lists before it stops.
pub const SECTION_CAP: usize = 6;

/// One derived section in the empty-query `Pinned` view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSection {
    /// `"Recently added"` or `"Most used"`.
    pub title: &'static str,
    /// Member app ids, best first.
    pub ids: Vec<String>,
}
```

Add to `LauncherModel`'s fields (after `query`):

```rust
    /// Which middle view is showing. Never persisted.
    mode: Mode,
```

Initialise it in `LauncherModel::new` (after `query: String::new(),`):

```rust
            mode: Mode::Pinned,
```

In `LauncherModel::open`, after `self.query.clear();`, reset the mode:

```rust
        self.mode = Mode::Pinned;
```

- [ ] **Step 4: Implement the accessors and derivations**

Add to `impl LauncherModel` (near `filtered`):

```rust
    /// Which middle view is showing.
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The empty-query sections: the most recently recorded apps, then the
    /// highest adaptive scores. Empty when nothing has been recorded, so a
    /// fresh install shows no headers.
    #[must_use]
    pub fn sections(&self) -> Vec<AppSection> {
        if self.recency.is_empty() {
            return Vec::new();
        }
        let snapshot = self.recency.snapshot();
        let mut recent: Vec<(String, u64)> = snapshot
            .iter()
            .map(|(id, (_, seen))| (id.clone(), *seen))
            .collect();
        recent.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut used: Vec<(String, u64)> = snapshot
            .keys()
            .map(|id| (id.clone(), self.recency.adaptive_score(id)))
            .collect();
        used.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        vec![
            AppSection {
                title: "Recently added",
                ids: recent
                    .into_iter()
                    .take(SECTION_CAP)
                    .map(|(id, _)| id)
                    .collect(),
            },
            AppSection {
                title: "Most used",
                ids: used
                    .into_iter()
                    .take(SECTION_CAP)
                    .map(|(id, _)| id)
                    .collect(),
            },
        ]
    }

    /// The A–Z index over the whole app list: ids bucketed by the uppercased
    /// first character of the display name, letters ascending with a
    /// non-alphabetic `'#'` bucket last, index order within a letter.
    #[must_use]
    pub fn alphabet(&self) -> Vec<(char, Vec<String>)> {
        let mut buckets: Vec<(char, Vec<String>)> = Vec::new();
        for app in self.index.apps() {
            let letter = app
                .name
                .chars()
                .next()
                .map(|c| c.to_ascii_uppercase())
                .filter(char::is_ascii_alphabetic)
                .unwrap_or('#');
            match buckets.iter_mut().find(|(c, _)| *c == letter) {
                Some((_, ids)) => ids.push(app.id.clone()),
                None => buckets.push((letter, vec![app.id.clone()])),
            }
        }
        buckets.sort_by(|a, b| {
            // `'#'` is not alphabetic, so it sorts before letters by default;
            // map it past 'Z' explicitly so it lands last.
            let rank = |c: char| if c == '#' { char::MAX } else { c };
            rank(a.0).cmp(&rank(b.0))
        });
        buckets
    }
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests`
Expected: PASS (all four new tests, plus every existing test).

- [ ] **Step 6: Gates and commit**

```bash
CARGO_INCREMENTAL=0 cargo test -p icedtea-shell
CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git add shell/src/launcher_view.rs
git commit -m "feat(launcher): mode, sections and the A-Z index"
```

---

### Task 2: `ContextMenu` state and the mode/menu messages

**Files:**
- Modify: `shell/src/launcher_view.rs` (`LauncherMsg`, `LauncherModel`, `update`)
- Test: `shell/src/launcher_view.rs` (`mod tests`)

**Interfaces:**
- Consumes: Task 1's `Mode`; `PinStore::{pin, unpin, is_pinned}`.
- Produces:
  - `pub enum MenuTarget { App { id: String }, Tile { id: String } }`
  - `pub struct ContextMenu { pub target: MenuTarget, pub anchor: (f64, f64) }`
  - `LauncherModel.menu: Option<ContextMenu>` (private, read via `pub fn menu(&self) -> Option<&ContextMenu>`).
  - New `LauncherMsg` variants: `AllAppsToggled`, `BackToPinned`, `ContextMenuOpened { target: MenuTarget, at: (f64, f64) }`, `ContextMenuDismissed`, `PinToTaskbar(String)`, `UnpinFromTaskbar(String)`, `OpenFileLocation(String)`.
  - `pub struct TaskbarPins { pinned: Vec<String> }` with `pin`, `unpin`, `is_pinned`, `ids()`.

- [ ] **Step 1: Write the failing tests**

```rust
    #[test]
    fn all_apps_toggles_mode_and_back_returns_to_pinned() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let _ = update(&mut m, LauncherMsg::AllAppsToggled);
        assert_eq!(m.mode(), Mode::AllApps);
        let _ = update(&mut m, LauncherMsg::BackToPinned);
        assert_eq!(m.mode(), Mode::Pinned);
    }

    #[test]
    fn a_context_menu_opens_on_its_target_and_dismisses() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let _ = update(
            &mut m,
            LauncherMsg::ContextMenuOpened {
                target: MenuTarget::App { id: "firefox".into() },
                at: (10.0, 20.0),
            },
        );
        assert_eq!(
            m.menu().map(|menu| &menu.target),
            Some(&MenuTarget::App { id: "firefox".into() })
        );
        let _ = update(&mut m, LauncherMsg::ContextMenuDismissed);
        assert!(m.menu().is_none());
    }

    #[test]
    fn pin_to_taskbar_toggles_the_store_both_ways() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let _ = update(&mut m, LauncherMsg::PinToTaskbar("firefox".into()));
        assert!(m.taskbar_pins().is_pinned("firefox"));
        let _ = update(&mut m, LauncherMsg::UnpinFromTaskbar("firefox".into()));
        assert!(!m.taskbar_pins().is_pinned("firefox"));
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests::all_apps_toggles_mode_and_back_returns_to_pinned launcher_view::tests::a_context_menu_opens_on_its_target_and_dismisses launcher_view::tests::pin_to_taskbar_toggles_the_store_both_ways`
Expected: FAIL to compile — unknown variants, `no method named menu`, `no method named taskbar_pins`.

- [ ] **Step 3: Add the types and fields**

Above `pub struct LauncherModel`:

```rust
/// What a context menu is about: an app row or a tile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuTarget {
    /// An app row; the id is the app id.
    App { id: String },
    /// A tile; the id is the app id the tile renders.
    Tile { id: String },
}

/// The open right-click menu: what it targets and where it was opened.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextMenu {
    /// The row or tile the menu acts on.
    pub target: MenuTarget,
    /// The click point, for the popup positioner.
    pub anchor: (f64, f64),
}

/// The app ids pinned to the taskbar, in pin order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TaskbarPins {
    pinned: Vec<String>,
}

impl TaskbarPins {
    /// Pin `id` to the end when it is not already pinned.
    pub fn pin(&mut self, id: &str) {
        if !self.is_pinned(id) {
            self.pinned.push(id.to_string());
        }
    }

    /// Unpin `id`.
    pub fn unpin(&mut self, id: &str) {
        self.pinned.retain(|existing| existing != id);
    }

    /// Whether `id` is pinned.
    #[must_use]
    pub fn is_pinned(&self, id: &str) -> bool {
        self.pinned.iter().any(|existing| existing == id)
    }

    /// The pinned ids in order.
    #[must_use]
    pub fn ids(&self) -> &[String] {
        &self.pinned
    }
}
```

Add to `LauncherModel`'s fields:

```rust
    /// The open context menu, if any. Never persisted.
    menu: Option<ContextMenu>,
    /// The taskbar pin list (config-persisted; see `seed`/`snapshot`).
    taskbar_pins: TaskbarPins,
```

Initialise both in `new`:

```rust
            menu: None,
            taskbar_pins: TaskbarPins::default(),
```

Add the accessors to `impl LauncherModel`:

```rust
    /// The open context menu, if any.
    #[must_use]
    pub fn menu(&self) -> Option<&ContextMenu> {
        self.menu.as_ref()
    }

    /// The taskbar pin list.
    #[must_use]
    pub fn taskbar_pins(&self) -> &TaskbarPins {
        &self.taskbar_pins
    }
```

- [ ] **Step 4: Add the messages and their arms**

Add to `pub enum LauncherMsg` (before `Close`):

```rust
    /// The `All apps ›` control: switch the middle content to the A–Z list.
    AllAppsToggled,
    /// The `‹ Back` control: return to the pinned grid.
    BackToPinned,
    /// Open the context menu for a row or tile at the click point.
    ContextMenuOpened {
        /// The row or tile the menu acts on.
        target: MenuTarget,
        /// The click point, for the popup positioner.
        at: (f64, f64),
    },
    /// Dismiss the open context menu (Escape, a click elsewhere).
    ContextMenuDismissed,
    /// Pin an app id to the taskbar.
    PinToTaskbar(String),
    /// Unpin an app id from the taskbar.
    UnpinFromTaskbar(String),
    /// Open the `.desktop`'s directory through the injected file opener.
    OpenFileLocation(String),
```

Add the arms in `update`'s `match msg` (next to `TogglePin`):

```rust
        LauncherMsg::AllAppsToggled => {
            m.mode = Mode::AllApps;
            Cmd::None
        }
        LauncherMsg::BackToPinned => {
            m.mode = Mode::Pinned;
            Cmd::None
        }
        LauncherMsg::ContextMenuOpened { target, at } => {
            m.menu = Some(ContextMenu { target, anchor: at });
            Cmd::None
        }
        LauncherMsg::ContextMenuDismissed => {
            m.menu = None;
            Cmd::None
        }
        LauncherMsg::PinToTaskbar(id) => {
            m.taskbar_pins.pin(&id);
            m.menu = None;
            Cmd::None
        }
        LauncherMsg::UnpinFromTaskbar(id) => {
            m.taskbar_pins.unpin(&id);
            m.menu = None;
            Cmd::None
        }
        LauncherMsg::OpenFileLocation(id) => {
            m.menu = None;
            m.open_file_location(&id)
        }
```

Add the `open_file_location` method (the `.desktop` directory through the existing opener seam):

```rust
    /// Open the directory holding `id`'s `.desktop` file, through the same
    /// `file_open` seam a file result uses (`xdg-open` opens a directory
    /// exactly as it opens a file). An unknown id is a status line, never a
    /// panic, and never a silent no-op.
    fn open_file_location(&mut self, id: &str) -> Cmd<LauncherMsg> {
        let Some(path) = desktop_paths(&self.dirs)
            .into_iter()
            .find(|path| path.file_stem().is_some_and(|stem| stem == id))
        else {
            self.status = Some(format!("No .desktop file for {id}"));
            return Cmd::None;
        };
        let dir = path
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Err(err) = (self.file_open)(&dir) {
            self.status = Some(format!("Could not open {dir}: {err}"));
        }
        Cmd::None
    }
```

Also clear the menu on close: in `LauncherModel::close` (or the `Close` arm), add `m.menu = None;` alongside the existing resets.

- [ ] **Step 5: Run the tests to verify they pass**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests`
Expected: PASS.

- [ ] **Step 6: Gates and commit**

```bash
CARGO_INCREMENTAL=0 cargo test -p icedtea-shell
CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git add shell/src/launcher_view.rs
git commit -m "feat(launcher): context-menu state, mode messages and taskbar pins"
```

---

### Task 3: The 640×600 three-region view with the left rail

**Files:**
- Modify: `shell/src/launcher_view.rs` (`LAUNCHER_SIZE`, `view`, `body`, new `top_strip`/`left_rail`/`content`, `power_row` → `rail_power`)
- Modify: `shell/style.css` (`#launcher_*` rules)
- Test: `shell/src/launcher_view.rs` (`mod tests`)

**Interfaces:**
- Consumes: Task 1's `mode()`; Task 2's messages.
- Produces: `view()` whose structure is `#launcher` → `[#launcher_top, #launcher_body, (#launcher_status)?]`, with `#launcher_body` → `[#launcher_rail, #launcher_content]`; `#launcher_rail` contains `#launcher_rail_actions` then `#launcher_power`.

- [ ] **Step 1: Write the failing structure tests**

The repo's view tests read `View`'s public `kind`/`children` fields and walk by `.id(..)`. Add a small helper and the tests:

```rust
    /// Walk a view tree and collect every node id carrying `id`.
    fn has_id(view: &View<LauncherMsg>, want: &str) -> bool {
        fn walk(v: &View<LauncherMsg>, want: &str) -> bool {
            let here = v
                .props
                .get(icedtea_ui::view::PropName::Id)
                .and_then(|prop| match prop {
                    icedtea_ui::view::Prop::Str(s) => Some(&**s),
                    _ => None,
                })
                .is_some_and(|id| id == want);
            here || v.children.iter().any(|child| walk(child, want))
        }
        walk(view, want)
    }

    #[test]
    fn the_panel_is_the_win10_size() {
        assert_eq!(LAUNCHER_SIZE, (640, 600));
    }

    #[test]
    fn the_view_is_three_regions_with_a_rail_and_power_at_its_bottom() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha")]);
        let v = view(&m);
        for id in ["launcher", "launcher_top", "launcher_body", "launcher_rail", "launcher_content"] {
            assert!(has_id(&v, id), "the view must carry #{id}");
        }
        assert!(has_id(&v, "launcher_power"), "power lives in the rail");
        assert!(has_id(&v, "launcher_user"), "the user chip is in the top strip");
    }
```

- [ ] **Step 2: Run to verify it fails**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests::the_panel_is_the_win10_size launcher_view::tests::the_view_is_three_regions_with_a_rail_and_power_at_its_bottom`
Expected: FAIL — `assert_eq!(LAUNCHER_SIZE, (640, 600))` fails on `(400, 500)`; the ids are missing.

- [ ] **Step 3: Change the size and rebuild `view`**

Change the constant:

```rust
/// The launcher's surface size: a Win10-Start-shaped menu. Fixed so the
/// layer surface never resizes under the compositor mid-session.
pub const LAUNCHER_SIZE: (u32, u32) = (640, 600);
```

Replace `view` and `body`:

```rust
pub fn view(m: &LauncherModel) -> View<LauncherMsg> {
    let mut children = vec![top_strip(m), body(m)];
    if let Some(status) = &m.status {
        children.push(label(status).id("launcher_status"));
    }
    box_(Orientation::Vertical, children)
        .id("launcher")
        .on_key(root_key)
}

/// The search box across the width, with the user chip at its trailing edge.
fn top_strip(m: &LauncherModel) -> View<LauncherMsg> {
    box_(
        Orientation::Horizontal,
        [search_box(m), user_chip()],
    )
    .id("launcher_top")
}

/// A display-only chip: the user's initial and login name. There is no user
/// menu in this pass.
fn user_chip() -> View<LauncherMsg> {
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let initial = user
        .chars()
        .next()
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('U');
    box_(
        Orientation::Horizontal,
        [label(initial.to_string()), label(user)],
    )
    .id("launcher_user")
}

/// The middle: the left icon rail beside the content for the current mode.
fn body(m: &LauncherModel) -> View<LauncherMsg> {
    box_(
        Orientation::Horizontal,
        [left_rail(m), content(m)],
    )
    .id("launcher_body")
}
```

Rename `power_row()` to `rail_power()` and place it **after** the rail's actions, inside the rail column:

```rust
/// The left rail: Files and Settings at the top, Power pinned to the bottom
/// so the power actions keep the panel's lower-left corner the way Win10's
/// Start does.
fn left_rail(_m: &LauncherModel) -> View<LauncherMsg> {
    box_(
        Orientation::Vertical,
        [
            box_(
                Orientation::Horizontal,
                [rail_action("files", "Files"), rail_action("settings", "Settings")],
            )
            .id("launcher_rail_actions"),
            rail_power(),
        ],
    )
    .id("launcher_rail")
}

/// One rail entry: an icon-led button.
fn rail_action(id: &str, name: &str) -> View<LauncherMsg> {
    button(name).id(&format!("launcher_rail_{id}")).class("rail")
}
```

`content(m)` dispatches on the mode — in this task it renders the existing body only in `Pinned`/`Results`; Task 4 adds `AllApps`:

```rust
/// The mode-selected middle content.
fn content(m: &LauncherModel) -> View<LauncherMsg> {
    let results = m.results();
    let top = results.first().map(|result| result.id.clone());
    match m.mode() {
        Mode::AllApps => all_apps(m),
        // `Results` uses the same ranked list the old `All` pane rendered.
        Mode::Pinned | Mode::Results => pinned_content(m, &results, top.as_deref()),
    }
}
```

Move the existing two-column body into `pinned_content` (this is the old `body`):

```rust
/// The pinned grid + tiles: the old two-column body, re-housed.
fn pinned_content(
    m: &LauncherModel,
    results: &[SearchResult],
    top: Option<&str>,
) -> View<LauncherMsg> {
    let ids: Vec<&str> = results.iter().map(|result| result.id.as_str()).collect();
    box_(
        Orientation::Horizontal,
        [left_rail_list(m, results, top), tiles_pane(m, results, &ids)],
    )
    .id("launcher_content")
}
```

Rename the old `left_rail` fn to `left_rail_list` (it is the pinned+All list, not the icon rail) and leave its body unchanged.

Add a minimal `all_apps` for now (Task 4 fills it in properly; this placeholder must still be a real view):

```rust
/// The A–Z list. Filled in by the All-apps task; a real view already so the
/// mode dispatch is honest.
fn all_apps(m: &LauncherModel) -> View<LauncherMsg> {
    let rows: Vec<View<LauncherMsg>> = m
        .alphabet()
        .into_iter()
        .flat_map(|(letter, ids)| {
            let mut group = vec![label(letter.to_string()).id(&format!("launcher_letter_{letter}"))];
            group.extend(
                ids.iter()
                    .filter_map(|id| m.index.find(id))
                    .map(|entry| app_row(entry, RowKind::All, false, None)),
            );
            group
        })
        .collect();
    box_(Orientation::Vertical, rows).id("launcher_allapps")
}
```

- [ ] **Step 4: Add the CSS**

In `shell/style.css`, replace the `#launcher` block with:

```css
/* The launcher: a Win10-Start-shaped panel. 640x600, dark chrome matching
   the bar; the toolkit's Adwaita stack still owns each widget's paint. */
#launcher {
    background-color: rgba(20, 20, 24, 0.96);
    color: #e6e6e6;
    padding: 8px;
}

#launcher_top {
    margin-bottom: 8px;
}

#launcher_user {
    margin-left: 8px;
    padding: 4px 8px;
    color: #b8b8be;
}

#launcher_rail {
    padding-right: 8px;
    margin-right: 8px;
}

#launcher_power {
    margin-top: 8px;
}

#launcher_power button {
    padding: 2px 10px;
    margin: 0 2px;
}

/* The keyboard selection: the `active` vocabulary `#workspaces button.active`
   uses for the same "this is the one" meaning. */
#launcher button.active {
    font-weight: bold;
}
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests`
Expected: PASS — including the existing tests, which reference the old ids; if any existing test asserts the old two-column id on the *top-level* body, update that assertion to the new `#launcher_content` name and note it in the commit message.

- [ ] **Step 6: Gates and commit**

```bash
CARGO_INCREMENTAL=0 cargo test -p icedtea-shell
CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git add shell/src/launcher_view.rs shell/style.css
git commit -m "feat(launcher): Win10 panel shape — top strip, left rail, mode content"
```

---

### Task 4: The `All apps ›` toggle, sections, and the pinned grid header

**Files:**
- Modify: `shell/src/launcher_view.rs` (`pinned_content`, `all_apps`, new `section_row`s and headers)
- Modify: `shell/style.css` (`#launcher_letter_*`, `#launcher_section_*`)
- Test: `shell/src/launcher_view.rs` (`mod tests`)

**Interfaces:**
- Consumes: Task 1's `sections()`/`alphabet()`, Task 2's `AllAppsToggled`/`BackToPinned`.
- Produces: `#launcher_allapps_header` with a `BackToPinned` control; `#launcher_pinned_header` with an `AllAppsToggled` control; sections rendered only when `query` is empty and `sections()` is non-empty.

- [ ] **Step 1: Write the failing tests**

```rust
    #[test]
    fn the_all_apps_toggle_appears_only_in_pinned_and_back_only_in_all_apps() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha")]);
        assert!(has_id(&view(&m), "launcher_all_toggle"), "Pinned offers the toggle");
        m.mode = Mode::AllApps;
        assert!(has_id(&view(&m), "launcher_back"), "All apps offers the back control");
        assert!(!has_id(&view(&m), "launcher_all_toggle"));
    }

    #[test]
    fn sections_render_only_on_an_empty_query() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha")]);
        m.recency.record("a");
        assert!(has_id(&view(&m), "launcher_section_Recently added"));
        m.query = "al".into();
        m.mode = Mode::Results;
        assert!(!has_id(&view(&m), "launcher_section_Recently added"));
    }
```

- [ ] **Step 2: Run to verify it fails**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests::the_all_apps_toggle_appears_only_in_pinned_and_back_only_in_all_apps launcher_view::tests::sections_render_only_on_an_empty_query`
Expected: FAIL — the ids do not exist.

- [ ] **Step 3: Add the header controls and sections**

In `pinned_content`, prepend a header and the sections:

```rust
fn pinned_content(
    m: &LauncherModel,
    results: &[SearchResult],
    top: Option<&str>,
) -> View<LauncherMsg> {
    let ids: Vec<&str> = results.iter().map(|result| result.id.as_str()).collect();
    let mut rows: Vec<View<LauncherMsg>> = vec![
        box_(
            Orientation::Horizontal,
            [
                label("Pinned"),
                button("All apps \u{203a}")
                    .id("launcher_all_toggle")
                    .on_click(LauncherMsg::AllAppsToggled),
            ],
        )
        .id("launcher_pinned_header"),
    ];
    if m.query.trim().is_empty() {
        for section in m.sections() {
            rows.push(
                label(section.title)
                    .id(&format!("launcher_section_{}", section.title)),
            );
            rows.extend(
                section
                    .ids
                    .iter()
                    .filter_map(|id| m.index.find(id))
                    .map(|entry| app_row(entry, RowKind::All, false, top)),
            );
        }
    }
    rows.push(
        box_(
            Orientation::Horizontal,
            [left_rail_list(m, results, top), tiles_pane(m, results, &ids)],
        )
        .id("launcher_content"),
    );
    box_(Orientation::Vertical, rows).id("launcher_pinned")
}
```

In `all_apps`, prepend the back control:

```rust
fn all_apps(m: &LauncherModel) -> View<LauncherMsg> {
    let mut rows: Vec<View<LauncherMsg>> = vec![
        box_(
            Orientation::Horizontal,
            [button("\u{2039} Back").id("launcher_back").on_click(LauncherMsg::BackToPinned)],
        )
        .id("launcher_allapps_header"),
    ];
    rows.extend(
        m.alphabet()
            .into_iter()
            .flat_map(|(letter, ids)| {
                let mut group =
                    vec![label(letter.to_string()).id(&format!("launcher_letter_{letter}"))];
                group.extend(
                    ids.iter()
                        .filter_map(|id| m.index.find(id))
                        .map(|entry| app_row(entry, RowKind::All, false, None)),
                );
                group
            }),
    );
    box_(Orientation::Vertical, rows).id("launcher_allapps")
}
```

- [ ] **Step 4: CSS**

```css
#launcher_pinned_header,
#launcher_allapps_header {
    margin-bottom: 6px;
}

#launcher_section_Recently added,
#launcher_section_Most used {
    color: #9a9aa2;
    margin-top: 6px;
}
```

- [ ] **Step 5: Run tests, gates, commit**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests`
Expected: PASS.

```bash
CARGO_INCREMENTAL=0 cargo test -p icedtea-shell
CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git add shell/src/launcher_view.rs shell/style.css
git commit -m "feat(launcher): All-apps toggle, A-Z list and empty-query sections"
```

---

### Task 5: Icons in rows and tiles, with a text-glyph fallback

**Files:**
- Modify: `shell/src/launcher_view.rs` (`row_button`, `tile_row`, new `entry_icon`)
- Test: `shell/src/launcher_view.rs` (`mod tests`)

**Interfaces:**
- Consumes: `DesktopEntry.icon: Option<String>`; `icedtea_ui::widgets::image::image_named(name)` (`ui/src/widgets/image.rs:32`), whose `IconRef::Theme { name: Rc<str> }` variant (`ui/src/css/value/image.rs:233`) is the only themed-icon form.
- Produces: `fn entry_icon(entry: &DesktopEntry) -> View<LauncherMsg>` used by both `app_row` and `tile_row`.

- [ ] **Step 1: Write the failing test**

```rust
    #[test]
    fn a_row_with_an_icon_renders_an_image_and_a_fallback_still_renders() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        let mut with_icon = entry("a", "Alpha");
        with_icon.icon = Some("firefox".into());
        m.index = DesktopIndex::from_entries(vec![with_icon, entry("b", "Beta")]);
        let v = view(&m);
        assert!(has_id(&v, "app_a_image"), "an icon name renders an image node");
        assert!(has_id(&v, "app_b_glyph"), "an entry with no icon renders a text glyph");
    }
```

- [ ] **Step 2: Run to verify it fails**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests::a_row_with_an_icon_renders_an_image_and_a_fallback_still_renders`
Expected: FAIL — no such ids.

- [ ] **Step 3: Implement the icon**

Add `image_named` to the `icedtea_ui::view::builders` import list
(`use icedtea_ui::widgets::image::image_named;` — check the re-export path the
crate actually offers; `image_named` is defined in `ui/src/widgets/image.rs`).
Then:

```rust
/// The icon for one entry: a themed `image` for a non-empty `Icon` name,
/// else a single-letter text glyph so a missing icon is never an empty box.
///
/// `.desktop` files carry either a theme name or an absolute path; this
/// pass renders the theme-name case (`image_named`) and falls back to the
/// glyph for everything else, including an absolute path — decoding an
/// arbitrary path through the toolkit is a separate concern with its own
/// error path, and the glyph is always correct, never blank.
fn entry_icon(entry: &DesktopEntry) -> View<LauncherMsg> {
    match entry.icon.as_deref() {
        Some(name) if !name.is_empty() && !name.contains('/') => {
            image_named(name).id(&format!("{}_image", entry.id))
        }
        _ => {
            let glyph = entry
                .name
                .chars()
                .next()
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or('?');
            label(glyph.to_string()).id(&format!("{}_glyph", entry.id))
        }
    }
}
```

Put `entry_icon(entry)` as the first child of the row button in `row_button`/`app_row` and of the tile button in `tile_row`, keeping the label second.

- [ ] **Step 4: Run tests, gates, commit**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests`
Expected: PASS.

```bash
CARGO_INCREMENTAL=0 cargo test -p icedtea-shell
CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git add shell/src/launcher_view.rs
git commit -m "feat(launcher): render entry icons with a text-glyph fallback"
```

---

### Task 6: Wire the context menus

**Files:**
- Modify: `shell/src/launcher_view.rs` (`row_button`, `tile_row`, new `context_menu_view`, `run_surface`'s popup wiring if needed)
- Modify: `shell/style.css` (`#launcher_menu*`)
- Test: `shell/src/launcher_view.rs` (`mod tests`)

**Interfaces:**
- Consumes: Task 2's `ContextMenu`, `MenuTarget`, `ContextMenuOpened`, `ContextMenuDismissed`, `PinToTaskbar`, `UnpinFromTaskbar`, `OpenFileLocation`; the existing `Cmd::OpenPopup { anchor: PopupAnchorPoint, positioner: Positioner, view }`.
- Produces: right-click on a row/tile opens the menu; each item folds its action and closes the menu.

- [ ] **Step 1: Write the failing tests**

```rust
    #[test]
    fn the_app_menu_lists_exactly_the_supported_actions() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.index = DesktopIndex::from_entries(vec![entry("a", "Alpha")]);
        m.menu = Some(ContextMenu {
            target: MenuTarget::App { id: "a".into() },
            anchor: (0.0, 0.0),
        });
        let v = context_menu_view(&m);
        for id in ["menu_open", "menu_pin_start", "menu_pin_taskbar", "menu_file_location"] {
            assert!(has_id(&v, id), "the app menu must offer #{id}");
        }
        assert!(!has_id(&v, "menu_resize"), "no Resize: TileGroup sizes whole groups");
    }

    #[test]
    fn the_tile_menu_offers_unpin_only() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.menu = Some(ContextMenu {
            target: MenuTarget::Tile { id: "a".into() },
            anchor: (0.0, 0.0),
        });
        let v = context_menu_view(&m);
        assert!(has_id(&v, "menu_unpin"));
        assert!(!has_id(&v, "menu_open"));
    }

    #[test]
    fn a_menu_action_folds_its_message_and_closes_the_menu() {
        let wm = Rc::new(MockWm::ok());
        let mut m = LauncherModel::new(wm);
        m.menu = Some(ContextMenu {
            target: MenuTarget::App { id: "a".into() },
            anchor: (0.0, 0.0),
        });
        let _ = update(&mut m, LauncherMsg::PinToTaskbar("a".into()));
        assert!(m.taskbar_pins().is_pinned("a"));
        assert!(m.menu().is_none(), "an action closes the menu");
    }
```

- [ ] **Step 2: Run to verify it fails**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests::the_app_menu_lists_exactly_the_supported_actions launcher_view::tests::the_tile_menu_offers_unpin_only launcher_view::tests::a_menu_action_folds_its_message_and_closes_the_menu`
Expected: FAIL — `context_menu_view` does not exist.

- [ ] **Step 3: Build the menu and open it on right-click**

The popup needs a size; add beside `LAUNCHER_SIZE`:

```rust
/// The context menu's surface size: a narrow column of action rows.
pub const MENU_SIZE: (u32, u32) = (200, 180);
```

Add the imports this needs at the top of `launcher_view.rs`:

```rust
use icedtea_ui::layout::Rect;
use icedtea_ui::window::popup::{PopupAnchorPoint, Positioner};
```

```rust
/// The open context menu's body, as a popup view. Reads only the menu
/// target, so its caller can snapshot it for the popup closure.
///
/// `on_click` takes a `Msg` *value* (`ui/src/view/builders.rs:999`), not a
/// closure, so each item builds the message it fires with the id cloned in.
fn context_menu_view(m: &LauncherModel) -> View<LauncherMsg> {
    let Some(menu) = m.menu() else {
        return box_(Orientation::Vertical, Vec::new()).id("launcher_menu");
    };
    let mut rows: Vec<View<LauncherMsg>> = Vec::new();
    match &menu.target {
        MenuTarget::App { id } => {
            rows.push(
                button("Open")
                    .id("menu_open")
                    .on_click(LauncherMsg::ActivateResult {
                        kind: ProviderKind::App,
                        id: id.clone(),
                    }),
            );
            let pin_label = if m.pins.is_pinned(id) {
                "Unpin from Start"
            } else {
                "Pin to Start"
            };
            rows.push(
                button(pin_label)
                    .id("menu_pin_start")
                    .on_click(LauncherMsg::TogglePin(id.clone())),
            );
            let bar_label = if m.taskbar_pins().is_pinned(id) {
                "Unpin from taskbar"
            } else {
                "Pin to taskbar"
            };
            rows.push(
                button(bar_label)
                    .id("menu_pin_taskbar")
                    .on_click(LauncherMsg::PinToTaskbar(id.clone())),
            );
            rows.push(
                button("Open file location")
                    .id("menu_file_location")
                    .on_click(LauncherMsg::OpenFileLocation(id.clone())),
            );
        }
        MenuTarget::Tile { id } => {
            rows.push(
                button("Unpin from Start")
                    .id("menu_unpin")
                    .on_click(LauncherMsg::TogglePin(id.clone())),
            );
        }
    }
    box_(Orientation::Vertical, rows).id("launcher_menu")
}

```
Change `row_button`'s right-click from `TogglePin` to opening the menu. The
closure is `impl Fn(f64, f64, u32) -> Msg` (`ui/src/view/builders.rs`'s
`on_pointer_up_with_button`; the panel's own call site writes it as
`|_, _, button|`, discarding the two coordinates — we use them):

```rust
    let menu_id = id.to_string();
    let mut row = button(name)
        .key(key)
        .id(&format!("{prefix}_{id}"))
        .on_pointer_up_with_button(move |x, y, pressed| {
            if pressed == BTN_RIGHT {
                LauncherMsg::ContextMenuOpened {
                    target: MenuTarget::App { id: menu_id.clone() },
                    at: (x, y),
                }
            } else if pressed == BTN_LEFT {
                LauncherMsg::ActivateResult {
                    kind: ProviderKind::App,
                    id: launch_id.clone(),
                }
            } else {
                LauncherMsg::Ignore
            }
        });
```

Do the same in `tile_row` with `MenuTarget::Tile { id }`.

In `update`'s `ContextMenuOpened` arm, emit the popup command (mirror `panel::update`'s `Cmd::OpenPopup` construction exactly):

```rust
        LauncherMsg::ContextMenuOpened { target, at } => {
            m.menu = Some(ContextMenu {
                target: target.clone(),
                anchor: at,
            });
            // The menu body cannot borrow the model inside the popup
            // closure (the loop re-runs the closure each frame), so build
            // the view now and hand the closure an owned copy -- the same
            // snapshot approach the clipboard popover's rows use.
            let body = context_menu_view(m);
            let anchor_rect = Rect {
                x: at.0 as f32,
                y: at.1 as f32,
                width: 1.0,
                height: 1.0,
            };
            Cmd::OpenPopup {
                anchor: PopupAnchorPoint::Rect(anchor_rect),
                positioner: Positioner::menu(anchor_rect, MENU_SIZE),
                view: Rc::new(move || body.clone()),
            }
        }
```

If the popup body needs the model, note that `App::run`'s popup closure is `Rc<dyn Fn() -> View<Msg>>` and cannot borrow `&LauncherModel` — so the menu body must be captured as owned state. Follow whatever the clipboard popover does for its rows (it clones the data into the closure). Implement the same: build the menu's `View` from a cloned snapshot of the target + pin/taskbar bits at open time.

- [ ] **Step 4: Escape dismisses**

In `root_key`, add: `Escape` closes the menu when one is open, before the existing close-the-launcher behaviour.

- [ ] **Step 5: CSS, tests, gates, commit**

```css
#launcher_menu {
    background-color: rgba(28, 28, 34, 0.98);
    color: #e6e6e6;
    padding: 4px;
}

#launcher_menu button {
    padding: 4px 12px;
    margin: 1px 0;
}
```

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell --lib launcher_view::tests`
Expected: PASS.

```bash
CARGO_INCREMENTAL=0 cargo test -p icedtea-shell
CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git add shell/src/launcher_view.rs shell/style.css
git commit -m "feat(launcher): right-click context menus for rows and tiles"
```

---

### Task 7: Taskbar pins — config, seed/persist, and the panel prefix

**Files:**
- Modify: `config/src/lib.rs` (`LauncherConfig.taskbar_pinned`)
- Modify: `shell/src/launcher_view.rs` (`seed`, `snapshot`, persistence)
- Modify: `shell/src/panel.rs` (pinned prefix + `spawn_app` seam)
- Test: `config`/`shell` unit tests

**Interfaces:**
- Consumes: Task 2's `TaskbarPins`.
- Produces: `LauncherConfig.taskbar_pinned: Vec<String>`; the panel renders pinned-not-running apps before live windows.

- [ ] **Step 1: Write the failing config test**

In `config/src/lib.rs`'s tests:

```rust
    #[test]
    fn launcher_config_round_trips_taskbar_pins_and_defaults_empty() {
        let cfg = LauncherConfig::default();
        assert!(cfg.taskbar_pinned.is_empty(), "absent means no pins");
        let mut cfg = LauncherConfig::default();
        cfg.taskbar_pinned.push("firefox".into());
        let json = serde_json::to_string(&cfg).expect("serialise");
        let back: LauncherConfig = serde_json::from_str(&json).expect("deserialise");
        assert_eq!(back.taskbar_pinned, vec!["firefox".to_string()]);
    }
```

- [ ] **Step 2: Run to verify it fails**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-config launcher_config_round_trips_taskbar_pins_and_defaults_empty`
Expected: FAIL — no field `taskbar_pinned`.

- [ ] **Step 3: Add the field**

In `config/src/lib.rs`, extend `LauncherConfig`:

```rust
pub struct LauncherConfig {
    #[serde(default)]
    pub pinned: Vec<String>,
    #[serde(default)]
    pub tile_groups: Vec<TileGroup>,
    #[serde(default)]
    pub recency: HashMap<String, (u64, u64)>,
    /// App ids pinned to the taskbar, in pin order. Absent means none.
    #[serde(default)]
    pub taskbar_pinned: Vec<String>,
}
```

Update any `LauncherConfig` literal/Default the compiler flags.

- [ ] **Step 4: Seed and snapshot the pins in the launcher**

In `LauncherModel::seed`, add:

```rust
        for id in &config.taskbar_pinned {
            self.taskbar_pins.pin(id);
        }
```

Find `LauncherModel::snapshot` (it builds `icedtea_config::LauncherConfig`) and add:

```rust
            taskbar_pinned: self.taskbar_pins.ids().to_vec(),
```

Add a persistence test mirroring the existing pin/recency write-back tests: pin an app, snapshot, assert `taskbar_pinned` contains it.

- [ ] **Step 5: Render the pinned prefix in the panel**

In `shell/src/panel.rs`, extend `windows(m)` to prefix pinned-but-not-running apps. The panel needs the pin list and a spawn seam; add to `PanelModel`:

```rust
    /// App ids pinned to the taskbar (the launcher's write-back target),
    /// rendered before live windows when they are not running.
    pub taskbar_pinned: Vec<String>,
    /// Launch one app id. Injected so tests never exec; production points it
    /// at the same compositor `SpawnApp` path the launcher uses.
    pub spawn_app: Rc<dyn Fn(&str) -> bool>,
```

Default both in `PanelModel::default()` (`Vec::new()` and an `Offline`-style false-returning closure), and in `panel::update`'s `Compositor(..)` fold, keep `taskbar_pinned` as seeded from config (wire it in `main.rs` where the panel model is built, alongside the launcher's `seed`).

In `windows(m)`, before the live-window buttons:

```rust
    let running: Vec<String> = m.taskbar.windows.iter().map(|w| w.app_id.clone()).collect();
    let pinned_views: Vec<View<Msg>> = m
        .taskbar_pinned
        .iter()
        .filter(|id| !running.contains(id))
        .map(|id| {
            button(id.as_str())
                .id(&format!("pinned_{id}"))
                .class("pinned")
                // `on_click` takes a `Msg` value, not a closure
                // (`ui/src/view/builders.rs:999`).
                .on_click(Msg::PinnedAppClicked(id.clone()))
        })
        .collect();
```

Add `Msg::PinnedAppClicked(String)` and its arm calling `(m.spawn_app)(&id)`, with a status/failure path consistent with the panel's existing error handling.

- [ ] **Step 6: Write the panel test**

`panel()` (the file's own test helper, `shell/src/panel.rs:1067`) builds a
`(PanelModel, Rc<MockWm>, Rc<MockClip>)`. `win(id, title)` there hardcodes
`app_id: "app"`, so this test builds the window literal directly to control
the app id. Add a tree-walking id helper beside the test (the same shape as
the launcher's `has_id`, since `View` exposes public `props`/`children`):

```rust
    /// Whether any node in the view tree carries `id`.
    fn panel_has_id(view: &View<Msg>, want: &str) -> bool {
        fn walk(v: &View<Msg>, want: &str) -> bool {
            let here = v
                .props
                .get(icedtea_ui::view::PropName::Id)
                .and_then(|prop| match prop {
                    icedtea_ui::view::Prop::Str(s) => Some(&**s),
                    _ => None,
                })
                .is_some_and(|id| id == want);
            here || v.children.iter().any(|child| walk(child, want))
        }
        walk(view, want)
    }

    #[test]
    fn a_pinned_not_running_app_appears_before_live_windows_and_a_running_one_does_not_duplicate() {
        let (mut m, _wm, _clip) = panel();
        m.taskbar_pinned = vec!["firefox".into()];
        // Not running: the pinned entry is rendered.
        assert!(
            panel_has_id(&windows(&m), "pinned_firefox"),
            "a pinned app with no live window renders one entry"
        );
        // Running: the live window is the entry; no pinned duplicate.
        m.taskbar.windows = vec![WindowInfo {
            id: WindowId(1),
            app_id: "firefox".into(),
            title: "Mozilla Firefox".into(),
            pid: 0,
            workspace: 0,
            geometry: Rectangle {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            maximized: false,
            minimized: false,
            fullscreen: false,
            focused: false,
            attention: false,
        }];
        assert!(
            !panel_has_id(&windows(&m), "pinned_firefox"),
            "a running pinned app is the live window, not a duplicate"
        );
    }
```

- [ ] **Step 7: Gates and commit**

```bash
CARGO_INCREMENTAL=0 cargo test -p icedtea-config -p icedtea-shell
CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git add config/src/lib.rs shell/src/launcher_view.rs shell/src/panel.rs shell/src/main.rs
git commit -m "feat: taskbar pins — config list, launcher action, panel prefix"
```

---

### Task 8: Pixel tests and the full-suite pass

**Files:**
- Modify: `shell/tests/launcher.rs` (acceptance-level view assertions)
- Test: `shell/tests/launcher.rs`

**Interfaces:**
- Consumes: everything above.
- Produces: no new API; a green suite.

- [ ] **Step 1: Add acceptance assertions to the existing launcher integration test**

Read `shell/tests/launcher.rs` first and follow its existing harness. Add assertions that the rendered view carries the rail, the toggle, and the A–Z list after a mode switch — at the level that test already works at.

- [ ] **Step 2: Run the full shell and workspace suites**

Run: `CARGO_INCREMENTAL=0 cargo test -p icedtea-shell`
Expected: PASS.

Run: `CARGO_INCREMENTAL=0 cargo test --workspace`
Expected: PASS (no failures; if the known host flakes appear, re-run — see the `ICEDTEA_HARNESS_TIMEOUT_SECS` knob).

- [ ] **Step 3: Clippy, fmt, commit**

```bash
CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git add shell/tests/launcher.rs
git commit -m "test(launcher): acceptance coverage for the Win10 Start shape"
```

---

## Self-Review

**Spec coverage:**

- §1 Panel shape (640×600, top strip, middle, status) → Task 3.
- §1 left rail with Power at its bottom → Task 3.
- §1 user chip → Task 3.
- §2 Modes (`Pinned`/`AllApps`/`Results`, transitions) → Tasks 1, 2, 4.
- §2 `Results` on a non-empty query → Task 3's `content` dispatch + existing `results()`.
- §3 `sections` and `alphabet` → Task 1.
- §4 Tiles grouped grid, no Resize → existing `tiles_pane` retained in Task 3; Resize omitted per the corrected spec.
- §5 Context menus (app set, tile set, dismissal, anchor) → Task 6.
- §5 right-click replaces `TogglePin` → Task 6.
- §6 Taskbar pins (config, panel prefix, dedupe, spawn) → Task 7.
- §Testing (model, structural, menus, panel, pixels) → Tasks 1–8.
- §Risks (icon fallback, panel seam, 640×600) → Tasks 5, 7, 3.

**Placeholder scan:** the toolkit spellings this plan depends on were read
from the code and are written out concretely — `image_named` /
`IconRef::Theme` (Task 5), `PopupAnchorPoint::Rect` + `Positioner::menu`
(Task 6), `on_click`'s value-not-closure signature (Tasks 6, 7), and
`on_pointer_up_with_button`'s `(f64, f64, u32)` closure (Task 6). No "TBD",
no "add error handling", no "similar to Task N".

**Type consistency:** `Mode`, `AppSection`, `ContextMenu`, `MenuTarget`, `TaskbarPins`, `SECTION_CAP`, `LauncherModel::{mode, sections, alphabet, menu, taskbar_pins}` are used identically across Tasks 1–7. `RowKind::{Pinned, All}` is unchanged. `LauncherMsg`'s new variants match their arms' field names one for one.

**Known judgement calls left to the executor, stated as such:** whether an existing test asserts the old `#launcher_body` two-column shape (Task 3 Step 5 says to rename that assertion and note it), and the popup-closure ownership (Task 6 Step 4 says to copy the clipboard popover's snapshot approach).
