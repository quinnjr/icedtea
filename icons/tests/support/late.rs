//! A helper that is no good until it is told otherwise, and apps whose icons it
//! draws.
//!
//! It has all it needs in the home it shares with whoever starts it. The
//! helper and the environment are the whole process's: a test that uses this
//! is the only one in its process, as every test is with nextest.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use super::helper::{Helper, install};

/// The colour of what it draws, which nothing else has.
pub const COLOUR: [u8; 3] = [255, 0, 254];

const SCRIPT: &str = r#"#!/bin/bash
request=$(tail -c +2 | od -An -v -tu1 | tr -s '\n ' ' ')
[ -e "$HOME/ready" ] || case $(cat "$HOME/mode") in
    slow) exec sleep 60;;
    killed) kill -KILL $$;;
esac
# A size is 16 bytes, and there are two before the first.
set -- $request
count=$1; shift
sides=()
for ((n = 0; n < count; n++)); do
    sides+=($((($1 + $2 * 256) * $5)))
    shift 16
done
name=$(printf "$(printf '\\x%x' "$@")")
for side in "${sides[@]}"; do
    case $name in
        # Its first colour, all over.
        *-symbolic)
            printf '\4\1\0\0\0\0\0\0\0'
            head -c $((side * side * 8)) "$HOME/mask";;
        /*)
            printf '\3\1\0\0\0\0\0\0\0'
            head -c $((side * side * 4)) "$HOME/pixels";;
        *)
            printf '\3\1\0\0\0\0\0\0\0'
            head -c $((side * side * 4)) /dev/zero | tr '\0' '\100';;
    esac
done
"#;

/// What is wrong with it at first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// It never answers.
    Slow,
    /// It is killed, as the kernel does when there is no memory left.
    Killed,
    /// It cannot be started.
    Refused,
}

pub struct Late {
    home: PathBuf,
}

impl Late {
    /// Make `home` the home of `app`, whose icon is a file, and of a theme with
    /// the generic icon and `symbols`.
    pub fn install(home: &Path, fault: Fault, app: &str, symbols: &[&str]) -> Late {
        let write = |name: &str, bytes: &[u8]| {
            let path = home.join(name);
            std::fs::create_dir_all(path.parent().expect("a dir")).expect("a dir");
            std::fs::write(path, bytes).expect("written");
        };
        let [r, g, b] = COLOUR;
        write("pixels", &[r, g, b, 255].repeat(256 * 256));
        write("mask", &[255, 0, 0, 0, 0, 0, 0, 255].repeat(256 * 256));
        write("mode", format!("{fault:?}").to_lowercase().as_bytes());
        write("helper", SCRIPT.as_bytes());
        write("app.png", b"");
        write(
            ".local/share/icons/hicolor/index.theme",
            b"[Icon Theme]\nName=hicolor\nDirectories=scalable/apps\n\n\
              [scalable/apps]\nSize=16\nMinSize=1\nMaxSize=512\nType=Scalable\n",
        );
        for name in symbols.iter().chain(&["application-x-executable"]) {
            write(
                &format!(".local/share/icons/hicolor/scalable/apps/{name}.svg"),
                b"",
            );
        }
        let icon = home.join("app.png");
        // By that name it is the first in a list.
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=0\nExec={app}\nIcon={}\n",
            icon.display()
        );
        write(
            &format!(".local/share/applications/{app}.desktop"),
            entry.as_bytes(),
        );
        // SAFETY: before anything here has started a thread.
        unsafe {
            std::env::set_var("HOME", home);
            std::env::remove_var("XDG_DATA_HOME");
            std::env::set_var("XDG_DATA_DIRS", home.join("none"));
            std::env::set_var("XDG_CONFIG_HOME", home.join("none"));
        }
        install(Helper::new(home.join("helper")));
        let late = Late { home: home.into() };
        late.may_run(fault != Fault::Refused);
        late
    }

    fn may_run(&self, may: bool) {
        let mode = if may { 0o755 } else { 0o644 };
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(self.home.join("helper"), mode).expect("a mode");
    }

    /// From now on it draws whatever it is asked for.
    pub fn is_well(&self) {
        std::fs::write(self.home.join("ready"), "").expect("written");
        self.may_run(true);
    }
}
