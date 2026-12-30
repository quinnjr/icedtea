//! What `packaging/desktop/data` hides from the Start menu, by its place before the system's data.

use std::path::{Path, PathBuf};

use icedtea_desktop_entry::{find, scan};

fn install(dir: &Path, id: &str) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let entry = format!("[Desktop Entry]\nType=Application\nName={id}\nExec={id}\n");
    std::fs::write(dir.join(format!("{id}.desktop")), entry).expect("write");
}

// Mutation check: show one of them, or put the packaged ones before the user's.
#[test]
fn what_nobody_starts_by_hand_is_hidden_unless_the_user_has_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (own, system) = (dir.path().join("own"), dir.path().join("system"));
    let packaged = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/desktop/data");
    let dirs: [PathBuf; 3] = [own.clone(), packaged.join("applications"), system.clone()];
    let hidden = ["foot-server", "footclient", "qv4l2", "qvidcap"];
    install(&system, "foot");
    for id in hidden {
        install(&system, id);
    }
    let shown = || {
        let mut ids: Vec<String> = scan(&dirs)
            .into_iter()
            .filter(|app| app.shown())
            .map(|app| app.id)
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(shown(), ["foot"]);
    // One that is running has its name and icon all the same.
    let (_, client) = find("footclient", &dirs).expect("an entry");
    assert!(client.icon.is_some() && !client.name.is_empty());
    install(&own, "qv4l2");
    assert_eq!(shown(), ["foot", "qv4l2"]);
}
