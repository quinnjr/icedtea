//! A file out of a `gtk.gresource`, in which many a theme has its sheets.
//!
//! It is GLib's hash table on disk (GVDB), which anybody may have written: every offset is looked
//! up in what there is, a chain of parents is no longer than the path, and what is compressed is not unpacked further
//! than a sheet may be long. Nothing in it is run or handed on, so that needs no process of its
//! own.

use std::io::Read as _;

use flate2::read::ZlibDecoder;

/// What the file begins with if its numbers are little-endian, as all that GLib writes for the
/// usual processors are.
const SIGNATURE: &[u8] = b"GVariant";

/// What each file in it ends with: the type of its value, `size`, `flags` and the bytes.
const TYPE: &[u8] = b"\0(uuay)";

/// The bit in `flags` of what is compressed.
const COMPRESSED: u32 = 1;

/// How long an entry of the table is.
const ENTRY: usize = 24;

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..)?.first_chunk()?;
    Some(u32::from_le_bytes(*bytes))
}

/// What the pointer at `at` in `bytes` is to in `all`.
fn pointed_at<'a>(all: &'a [u8], bytes: &[u8], at: usize) -> Option<&'a [u8]> {
    let (start, end) = (number(bytes, at)?, number(bytes, at.checked_add(4)?)?);
    all.get(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
}

/// The file at `path` in `resource`, if it is no longer than `most`.
pub(crate) fn file(resource: &[u8], path: &str, most: usize) -> Option<Vec<u8>> {
    if !resource.starts_with(SIGNATURE) {
        return None;
    }
    let table = pointed_at(resource, resource, 16)?;
    // The upper bits say how the filter that comes first is made.
    let filter = usize::try_from(number(table, 0)? & 0x07ff_ffff).ok()?;
    let buckets = usize::try_from(number(table, 4)?).ok()?;
    let before = filter
        .checked_add(buckets)?
        .checked_mul(4)?
        .checked_add(8)?;
    let (entries, _) = table.get(before..)?.as_chunks::<ENTRY>();
    let entry = entries
        .iter()
        .find(|entry| entry[14] == b'v' && is_at(resource, entries, entry, path))?;
    let value = pointed_at(resource, entry, 16)?.strip_suffix(TYPE)?;
    let (flags, content) = (number(value, 4)?, value.get(8..)?);
    let mut file = Vec::new();
    if flags & COMPRESSED == 0 {
        // There is a zero after it.
        let content = content.strip_suffix(b"\0").unwrap_or(content);
        file.extend_from_slice(content.get(..most.saturating_add(1)).unwrap_or(content));
    } else {
        let limit = u64::try_from(most).ok()?.saturating_add(1);
        ZlibDecoder::new(content)
            .take(limit)
            .read_to_end(&mut file)
            .ok()?;
    }
    (file.len() <= most).then_some(file)
}

/// Whether `entry` has all of `path`, of which its parents have the parts in front.
fn is_at(resource: &[u8], entries: &[[u8; ENTRY]], entry: &[u8; ENTRY], path: &str) -> bool {
    let mut left = path.as_bytes();
    let mut entry = entry;
    loop {
        let key = || {
            let start = usize::try_from(number(entry, 8)?).ok()?;
            let size = usize::from(u16::from_le_bytes([entry[12], entry[13]]));
            let key = resource.get(start..start.checked_add(size)?)?;
            // Each takes some of the path, or this would go around in circles.
            (!key.is_empty()).then_some(key)
        };
        let Some(rest) = key().and_then(|key| left.strip_suffix(key)) else {
            return false;
        };
        left = rest;
        let parent = number(entry, 4).unwrap_or(u32::MAX);
        if parent == u32::MAX {
            return left.is_empty();
        }
        let parent = usize::try_from(parent).ok();
        let Some(parent) = parent.and_then(|parent| entries.get(parent)) else {
            return false;
        };
        entry = parent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made by `glib-compile-resources` of two sheets, of which the second is compressed.
    const THEME: &[u8] = include_bytes!("../tests/fixtures/gtk.gresource");
    const PLAIN: &str = "/org/example/theme/gtk.css";
    const PACKED: &str = "/org/example/theme/sheets/colours.css";

    // Mutation checks: take the first file whose name ends like it; leave the last byte; unpack
    // nothing; have no limit.
    #[test]
    fn a_file_is_found_by_its_path() {
        let of = |path: &str, most| file(THEME, path, most);
        let plain = of(PLAIN, 1000).expect("it is there");
        assert_eq!(plain, b"@import url(\"sheets/colours.css\");\n");
        assert_eq!(of(PLAIN, plain.len()), Some(plain.clone()));
        assert_eq!(of(PLAIN, plain.len() - 1), None);
        let packed = of(PACKED, 10_000).expect("it is there");
        assert!(packed.starts_with(b"@define-color theme_bg_color #102030;"));
        assert!(packed.len() > 1000 && packed.ends_with(b"}\n"));
        assert_eq!(of(PACKED, packed.len() - 1), None);
        for path in [
            "",
            "gtk.css",
            "/org/example/theme/",
            "/other/org/example/theme/gtk.css",
        ] {
            assert_eq!(of(path, 1000), None, "{path}");
        }
    }

    /// Whatever is changed in it or cut off, there is an end, and no more than was asked for.
    // Mutation checks: count on an offset; take a part without a name.
    #[test]
    fn a_damaged_one_does_no_harm() {
        let look = |bytes: &[u8]| {
            for path in [PLAIN, PACKED] {
                assert!(file(bytes, path, 100).is_none_or(|file| file.len() <= 100));
            }
        };
        for end in 0..THEME.len() {
            look(&THEME[..end]);
        }
        for at in 0..THEME.len() {
            for value in [0, 1, 0x7f, 0x80, 0xff] {
                let mut bytes = THEME.to_vec();
                bytes[at] = value;
                look(&bytes);
                // Each number is as large as can be, or its own entry.
                if let Some(four) = bytes.get_mut(at..at + 4) {
                    four.fill(value);
                    look(&bytes);
                }
            }
        }
        // The entry of the first slash has no name any more, and is in itself.
        let mut bytes = THEME.to_vec();
        let root = 24 + 8 + 7 * 4 + ENTRY;
        assert_eq!(number(&bytes, root + 4), Some(u32::MAX));
        bytes[root + 4..][..4].copy_from_slice(&1_u32.to_le_bytes());
        bytes[root + 12] = 0;
        look(&bytes);
    }
}
