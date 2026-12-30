//! The user's own folders (Documents, Music and so on), as `user-dirs.dirs` of xdg-user-dirs has
//! them. This is the one reader of that file here.

use std::ffi::OsStr;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

/// The most that is read of `user-dirs.dirs`, which has a line for each folder.
const MAX_BYTES: u64 = 64 * 1024;

/// A folder that our programs have a use for. The others of the file are left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UserDir {
    Desktop,
    Documents,
    Download,
    Music,
    Pictures,
    Videos,
}

impl UserDir {
    pub const ALL: [Self; 6] = [
        Self::Desktop,
        Self::Documents,
        Self::Download,
        Self::Music,
        Self::Pictures,
        Self::Videos,
    ];

    /// Its `XDG_…_DIR`.
    fn key(self) -> &'static [u8] {
        match self {
            Self::Desktop => b"DESKTOP",
            Self::Documents => b"DOCUMENTS",
            Self::Download => b"DOWNLOAD",
            Self::Music => b"MUSIC",
            Self::Pictures => b"PICTURES",
            Self::Videos => b"VIDEOS",
        }
    }

    /// Its name where there is no `user-dirs.dirs`.
    fn usual_name(self) -> &'static str {
        match self {
            Self::Desktop => "Desktop",
            Self::Documents => "Documents",
            Self::Download => "Downloads",
            Self::Music => "Music",
            Self::Pictures => "Pictures",
            Self::Videos => "Videos",
        }
    }

    /// What it is called in the ids of our views.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Documents => "documents",
            Self::Download => "downloads",
            Self::Music => "music",
            Self::Pictures => "pictures",
            Self::Videos => "videos",
        }
    }

    /// A theme that does not have it has `folder-symbolic`, which is drawn then.
    #[must_use]
    pub fn icon(self) -> &'static str {
        match self {
            Self::Desktop => "user-desktop-symbolic",
            Self::Documents => "folder-documents-symbolic",
            Self::Download => "folder-download-symbolic",
            Self::Music => "folder-music-symbolic",
            Self::Pictures => "folder-pictures-symbolic",
            Self::Videos => "folder-videos-symbolic",
        }
    }
}

/// Where each folder is that is not switched off, whether it exists or not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserDirs(Vec<(UserDir, PathBuf)>);

impl UserDirs {
    /// Those of the `user-dirs.dirs` in `config`. Without one, those with the usual names.
    #[must_use]
    pub fn read(config: &Path, home: &Path) -> Self {
        match read_bounded(&config.join("user-dirs.dirs"), MAX_BYTES) {
            Ok(text) => Self::parse(&text, home),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self(
                UserDir::ALL
                    .map(|dir| (dir, home.join(dir.usual_name())))
                    .into(),
            ),
            Err(err) => {
                tracing::warn!(%err, "cannot read user-dirs.dirs; there are none of its folders");
                Self::default()
            }
        }
    }

    /// The file is for a shell, but only this form of a line is allowed: `XDG_…_DIR="$HOME/…"`,
    /// or an absolute path in the quotes, with `\` before what a shell would take for its own. Any
    /// other line is passed over, and the last one of a folder counts, as with `xdg-user-dir`.
    #[must_use]
    pub fn parse(text: &[u8], home: &Path) -> Self {
        let mut found = Vec::<(UserDir, PathBuf)>::new();
        for line in text.split(|byte| *byte == b'\n') {
            if let Some((dir, path)) = parse_line(line, home) {
                found.retain(|(other, _)| *other != dir);
                found.push((dir, path));
            }
        }
        // Switched off.
        found.retain(|(_, path)| !path.components().eq(home.components()));
        found.sort_by_key(|(dir, _)| UserDir::ALL.iter().position(|other| other == dir));
        Self(found)
    }

    /// Each with where it is, in the order of [`UserDir::ALL`].
    pub fn iter(&self) -> impl Iterator<Item = (UserDir, &Path)> {
        self.0.iter().map(|(dir, path)| (*dir, path.as_path()))
    }

    /// Those that `is_wanted` has a yes for.
    pub fn retain(&mut self, mut is_wanted: impl FnMut(UserDir, &Path) -> bool) {
        self.0.retain(|(dir, path)| is_wanted(*dir, path));
    }

    #[must_use]
    pub fn get(&self, dir: UserDir) -> Option<&Path> {
        let found = self.0.iter().find(|(other, _)| *other == dir);
        found.map(|(_, path)| path.as_path())
    }
}

fn parse_line(line: &[u8], home: &Path) -> Option<(UserDir, PathBuf)> {
    let line = line.trim_ascii_start().strip_prefix(b"XDG_")?;
    let key_end = line.iter().position(|byte| *byte == b'=')?;
    let key = line[..key_end].strip_suffix(b"_DIR")?;
    let dir = UserDir::ALL.into_iter().find(|dir| dir.key() == key)?;
    let quoted = line[key_end + 1..].trim_ascii_start().strip_prefix(b"\"")?;
    let (is_in_home, rest) = match quoted.strip_prefix(b"$HOME") {
        // Not of "$HOMEWORK".
        Some(rest) if matches!(rest.first(), None | Some(b'/' | b'"')) => (true, rest),
        Some(_) => return None,
        None if quoted.starts_with(b"/") => (false, quoted),
        None => return None,
    };
    let mut path = Vec::with_capacity(rest.len());
    let mut bytes = rest.iter().copied();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => break,
            b'\\' => path.push(bytes.next().unwrap_or(b'\\')),
            // No path has it.
            0 => return None,
            _ => path.push(byte),
        }
    }
    let path = Path::new(OsStr::from_bytes(&path));
    let path = match is_in_home {
        true => home.join(path.strip_prefix("/").unwrap_or(path)),
        false => path.to_path_buf(),
    };
    Some((dir, path))
}

/// The start of the file at `path`, as anybody may have written it. Not of a pipe, which would be
/// waited for.
fn read_bounded(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("not a file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str) -> Vec<(UserDir, String)> {
        let dirs = UserDirs::parse(text.as_bytes(), Path::new("/home/me"));
        let dirs = dirs.0.into_iter();
        dirs.map(|(dir, path)| (dir, path.display().to_string()))
            .collect()
    }

    /// What `xdg-user-dirs-update` writes, a shell would read and `xdg-user-dir` finds.
    // Mutation check: drop the unescaping, the "$HOMEWORK" rule, the one for a folder that is
    // switched off, or take the first of two lines.
    #[test]
    fn the_file_is_read_as_its_own_tool_reads_it() {
        use UserDir::*;
        let one = |line: &str| all(line).pop().map(|(_, path)| path);
        for (line, path) in [
            (r#"XDG_MUSIC_DIR="$HOME/Musik""#, Some("/home/me/Musik")),
            (r#"  XDG_MUSIC_DIR="$HOME/a b/ü""#, Some("/home/me/a b/ü")),
            (r#"XDG_MUSIC_DIR="/mnt/music""#, Some("/mnt/music")),
            (
                r#"XDG_MUSIC_DIR="$HOME/\$5 \"x\" \\""#,
                Some(r#"/home/me/$5 "x" \"#),
            ),
            (r#"XDG_MUSIC_DIR="$HOME/a" # mine"#, Some("/home/me/a")),
            (
                r#"XDG_MUSIC_DIR="$HOME/unclosed"#,
                Some("/home/me/unclosed"),
            ),
            ("XDG_MUSIC_DIR=\"$HOME/dos\"\r", Some("/home/me/dos")),
            // Switched off.
            (r#"XDG_MUSIC_DIR="$HOME/""#, None),
            (r#"XDG_MUSIC_DIR="$HOME""#, None),
            (r#"XDG_MUSIC_DIR="$HOME/.""#, None),
            (r#"XDG_MUSIC_DIR="/home/me/""#, None),
            // Not in this form.
            (r#"#XDG_MUSIC_DIR="$HOME/a""#, None),
            (r#"XDG_MUSIC_DIR="$HOMEWORK/a""#, None),
            (r#"XDG_MUSIC_DIR="Music""#, None),
            (r#"XDG_MUSIC_DIR="~/Music""#, None),
            (r#"XDG_MUSIC_DIR="$(reboot)""#, None),
            (r#"XDG_MUSIC_DIR=$HOME/a"#, None),
            (r#"XDG_MUSIC_DIR ="$HOME/a""#, None),
            (r#"XDG_MUSIC="$HOME/a""#, None),
            (r#"XDG_MUSICAL_DIR="$HOME/a""#, None),
            ("XDG_MUSIC_DIR=\"$HOME/a\0b\"", None),
            (r#"XDG_MUSIC_DIR=""#, None),
            (r#"XDG_MUSIC_DIR=""""#, None),
            ("XDG_", None),
            ("=", None),
        ] {
            assert_eq!(one(line).as_deref(), path, "{line}");
        }
        assert_eq!(
            all(
                "XDG_VIDEOS_DIR=\"/v\"\nXDG_MUSIC_DIR=\"/a\"\nnonsense\nXDG_MUSIC_DIR=\"/b\"\n\
                 XDG_MUSIC_DIR=\"c\"\nXDG_PROJECTS_DIR=\"/p\""
            ),
            [(Music, "/b".to_string()), (Videos, "/v".to_string())]
        );
        let off = "XDG_MUSIC_DIR=\"/a\"\nXDG_MUSIC_DIR=\"$HOME/\"";
        assert!(all(off).is_empty(), "the last line counts");
    }
}
