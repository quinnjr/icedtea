//! An `Exec` line with files in it.
//!
//! It is split first, and what is opened is put into its words after that: nothing in a file's name
//! is ever read as a quote, a code or another word. No shell has a part in it.

use std::ffi::{OsStr, OsString};

/// What may come after a `%`. All but those for files are of no use any more, or say what the
/// entry is called.
const CODES: &[char] = &[
    'f', 'F', 'u', 'U', 'd', 'D', 'n', 'N', 'i', 'c', 'k', 'v', 'm',
];

/// An `Exec` line by its words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exec(Vec<Word>);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Word(Vec<Part>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    Code { code: char, is_quoted: bool },
}

/// How many files a program takes at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Takes {
    /// It is started for each.
    One,
    Many,
}

/// Something to open.
#[derive(Clone, Copy, Debug)]
pub struct Opened<'a> {
    pub address: &'a str,
    /// Of a file on this computer.
    pub path: Option<&'a OsStr>,
}

impl Word {
    fn push(&mut self, c: char) {
        match self.0.last_mut() {
            Some(Part::Text(text)) => text.push(c),
            _ => self.0.push(Part::Text(c.to_string())),
        }
    }

    /// The code for files in it, and whether that is in quotes.
    fn files(&self) -> impl Iterator<Item = (char, bool)> {
        self.0.iter().filter_map(|part| match part {
            Part::Code { code, is_quoted } if matches!(code, 'f' | 'F' | 'u' | 'U') => {
                Some((*code, *is_quoted))
            }
            _ => None,
        })
    }

    fn text(&self) -> String {
        let texts = self.0.iter().filter_map(|part| match part {
            Part::Text(text) => Some(&**text),
            Part::Code { .. } => None,
        });
        texts.collect()
    }

    /// Whether there was nothing in it but codes that stand for nothing.
    fn is_nothing(&self) -> bool {
        !self.0.is_empty() && self.0.iter().all(|part| matches!(part, Part::Code { .. }))
    }
}

/// Programs that run a text that they are given, as one of their words or as a file.
pub const INTERPRETERS: &[&str] = &[
    "sh",
    "bash",
    "dash",
    "zsh",
    "fish",
    "ksh",
    "mksh",
    "csh",
    "tcsh",
    "busybox",
    "python",
    "pythonw",
    "pypy",
    "perl",
    "ruby",
    "node",
    "nodejs",
    "deno",
    "bun",
    "php",
    "lua",
    "luajit",
    "tclsh",
    "wish",
    "gjs",
    "guile",
    "powershell",
    "pwsh",
    "rscript",
    "julia",
    "groovy",
    "scala",
];

/// Programs that make one command of all their words, for a shell here or on another computer.
const JOINERS: &[&str] = &[
    "watch", "ssh", "autossh", "mosh", "rsh", "tmux", "su", "runuser", "parallel",
];

/// Programs that run the one that comes after them.
const WRAPPERS: &[&str] = &[
    "env",
    "nice",
    "ionice",
    "chrt",
    "nohup",
    "setsid",
    "stdbuf",
    "timeout",
    "time",
    "sudo",
    "doas",
    "pkexec",
    "exec",
    "command",
    "systemd-run",
    "systemd-inhibit",
    "dbus-launch",
    "dbus-run-session",
    "firejail",
    "gamemoderun",
    "mangohud",
    "prime-run",
    "flatpak-spawn",
    "app2unit",
    "uwsm-app",
    "optirun",
    "primusrun",
    "taskset",
    "gamescope",
    "torsocks",
    "xvfb-run",
    "strace",
    "chroot",
    "unshare",
    "setpriv",
    "bwrap",
];

/// Whether an interpreter may run what comes after this option: `-c`, `-e`, one of those with
/// others before it as in `bash -euxc`, or a long one. Some letters are that for interpreters only.
fn is_script(option: &str, interprets: bool) -> bool {
    let option = option.strip_suffix('=').unwrap_or(option);
    if matches!(option, "--command" | "--eval" | "--execute" | "--cmd") {
        return true;
    }
    if interprets && matches!(option, "--run" | "--print") {
        return true;
    }
    let letters = option.strip_prefix('-').unwrap_or_default();
    if !letters.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    // Longer words with one dash are options by name, as `-file`.
    let is_short = letters.len() <= 3;
    letters.ends_with('c')
        || (is_short && letters.ends_with(['e', 'E']))
        || (is_short && interprets && letters.ends_with(['r', 'p', 'R', 'B']))
}

/// The names by which a program in `word` can be known, in small letters: that of its file, without
/// a version, what is before a dash in it, and of an app of Flatpak what is after the last dot. A
/// word can be a whole command line, and an option can have a program after a `=`.
fn names_in(word: &str) -> Vec<String> {
    let word = word.to_lowercase();
    let mut names = Vec::new();
    let is_between = |c: char| c.is_whitespace() || ";|&()<>`$\"'{}".contains(c);
    for part in word.split(is_between).filter(|part| !part.is_empty()) {
        let part = part.rsplit_once('=').map_or(part, |(_, value)| value);
        let base = part.rsplit(['/', '\\']).next().unwrap_or_default();
        let app = base
            .rsplit_once('.')
            .filter(|(before, _)| before.contains('.'));
        let app = app.map_or(base, |(_, last)| last);
        let first = base.split('-').next().unwrap_or_default();
        for name in [base, app, first] {
            let name = name.strip_suffix(".exe").unwrap_or(name);
            let name = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
            if !name.is_empty() && !names.iter().any(|known| known == name) {
                names.push(name.to_owned());
            }
        }
    }
    names
}

/// Whether `word` is what a wrapper goes by: a number, a time as `5s` or `infinity`, or some
/// processors as `0-3,8` or `0xf`. All that starts as a hexadecimal number counts as one: some take
/// `0x1.8p3s` too.
fn is_number(word: &str) -> bool {
    let time = word.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(word);
    let is_list = |byte: u8| byte.is_ascii_digit() || b",-:".contains(&byte);
    // That takes `inf` and `infinity` too.
    time.parse::<f64>().is_ok()
        || word.starts_with("0x")
        || word.starts_with("0X")
        || (word.starts_with(|c: char| c.is_ascii_digit()) && word.bytes().all(is_list))
}

fn has(names: &[String], list: &[&str]) -> bool {
    names.iter().any(|name| list.contains(&&**name))
}

impl Exec {
    /// Split `line`, as one that opens nothing is (`parse_spawn_argv` of the registry's schema).
    /// `None` if there is no program in it.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let mut words = Vec::new();
        let mut word = None::<Word>;
        let mut quote = None;
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                _ if quote == Some(c) => quote = None,
                '\'' | '"' if quote.is_none() => {
                    quote = Some(c);
                    word.get_or_insert_default();
                }
                '\\' if quote != Some('\'') => {
                    if let Some(next) = chars.next() {
                        word.get_or_insert_default().push(next);
                    } else if quote.is_some() {
                        word.get_or_insert_default().push(c);
                    }
                }
                '%' if chars.next_if_eq(&'%').is_some() => {
                    word.get_or_insert_default().push('%');
                }
                '%' => {
                    let word = word.get_or_insert_default();
                    match chars.next_if(|code| CODES.contains(code)) {
                        Some(code) => word.0.push(Part::Code {
                            code,
                            is_quoted: quote.is_some(),
                        }),
                        None => word.push('%'),
                    }
                }
                c if c.is_whitespace() && quote.is_none() => words.extend(word.take()),
                c => word.get_or_insert_default().push(c),
            }
        }
        words.extend(word);
        words.retain(|word| !word.is_nothing() || word.files().next().is_some());
        let program = words.first()?.text();
        (!program.is_empty()).then_some(Self(words))
    }

    /// How it takes files. `None` if it takes none, or in a place where a name could be read as
    /// something else: in quotes, which the specification leaves open, as the program, or as what
    /// an interpreter runs, after `-c`, `-e` and the like. Where that is not clear, it is `None` too.
    ///
    /// `sh -c '… "$1"' sh %f` has the name in its own word, after the script, which is safe.
    #[must_use]
    pub fn takes(&self) -> Option<Takes> {
        let words: Vec<_> = self.0.iter().map(Word::text).collect();
        let names: Vec<_> = words.iter().map(|word| names_in(word)).collect();
        if names.iter().any(|names| has(names, JOINERS)) || self.splits_a_word(&words, &names) {
            return None;
        }
        let interprets = names.iter().any(|names| has(names, INTERPRETERS));
        let mut found = None;
        // Whether there was a program that is not there to run another.
        let mut has_program = false;
        // Whether the script is still to come. More options may be before it.
        let mut wants_script = false;
        for ((word, text), names) in self.0.iter().zip(&words).zip(&names) {
            let is_option = text.starts_with(['-', '+']);
            for (code, is_quoted) in word.files() {
                let is_alone = word.0.len() == 1;
                let is_all = matches!(code, 'F' | 'U');
                if !has_program
                    || is_quoted
                    || found.is_some()
                    || wants_script
                    || is_script(text, interprets)
                    // `vim +%f`
                    || text == "+"
                    || (is_all && !is_alone)
                {
                    return None;
                }
                found = Some(if is_all { Takes::Many } else { Takes::One });
            }
            if is_script(text, interprets) {
                wants_script = true;
            } else if !is_option && !text.is_empty() {
                // `bash -c -o pipefail %f`: what an option of a shell has is one word, and no
                // script worth its own shell is.
                wants_script &= interprets && !text.contains(char::is_whitespace);
                has_program |= !has(names, WRAPPERS) && !text.contains('=') && !is_number(text);
            }
        }
        found
    }

    /// `env -S` makes more words of one, by rules of its own.
    fn splits_a_word(&self, words: &[String], names: &[Vec<String>]) -> bool {
        let splits = |word: &String| {
            let letters = word.strip_prefix('-').unwrap_or_default();
            // A long option may be cut short.
            word.starts_with("--s") || (!letters.starts_with('-') && letters.contains('S'))
        };
        let takes_a_word = |word: &str| {
            let is_long = word.starts_with("--") && !word.contains('=');
            is_long || (word.starts_with('-') && word.ends_with(['u', 'C', 'a']))
        };
        let is_env = |(at, names): (usize, &Vec<String>)| has(names, &["env"]).then_some(at);
        names.iter().enumerate().filter_map(is_env).any(|at| {
            let after = &words[at + 1..];
            // In an option or a script it is not clear what comes after it.
            if words[at].starts_with('-') || words[at].contains(char::is_whitespace) {
                return after.iter().any(splits);
            }
            // What comes after its program is for that.
            let mut is_value = false;
            let own = after.iter().take_while(|word| {
                let is_own = is_value || word.starts_with('-') || word.contains('=');
                is_value = takes_a_word(word);
                is_own
            });
            own.into_iter().any(splits)
        })
    }

    /// Whether what is opened may be the program itself, as in `sudo -u me %f`: all that is between a
    /// wrapper and it could be what that goes by itself.
    #[must_use]
    pub fn may_be_program(&self) -> bool {
        let mut has_program = false;
        // Whether the next word may be for the one before it.
        let mut is_value = false;
        // Whether a wrapper has a word of its own before the program: a folder, or processors.
        let (mut wants_folder, mut wants_processors) = (false, false);
        // Options of `bwrap` have up to three words.
        let mut wants_dashes = false;
        for word in &self.0 {
            if word.files().next().is_some() {
                break;
            }
            let text = word.text();
            if text.starts_with('-') {
                is_value = text != "--" && !text.contains('=');
                wants_dashes &= text != "--";
                continue;
            }
            let names = names_in(&text);
            if has(&names, WRAPPERS) {
                has_program = false;
                is_value = has(&names, &["timeout"]);
                // It may be no program, but what another goes by: that one still wants its own.
                wants_folder |= has(&names, &["chroot"]);
                wants_processors |= has(&names, &["taskset"]);
                wants_dashes |= has(&names, &["bwrap"]);
                continue;
            }
            if is_number(&text) {
                wants_processors = false;
            } else if !text.is_empty() && !text.contains('=') && !is_value && !wants_dashes {
                if wants_folder {
                    wants_folder = false;
                } else if wants_processors {
                    wants_processors = false;
                } else {
                    has_program = true;
                }
            }
            is_value = false;
        }
        !has_program
    }

    /// The [names](names_in) of the word that has the files after it, if only options are between.
    #[must_use]
    pub fn given_to(&self) -> Vec<String> {
        let before = self
            .0
            .iter()
            .take_while(|word| word.files().next().is_none());
        let words = before.map(Word::text).filter(|text| !text.starts_with('-'));
        words.last().map(|word| names_in(&word)).unwrap_or_default()
    }

    /// Every [name](names_in) of a program that is anywhere in it.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.0
            .iter()
            .flat_map(|word| names_in(&word.text()))
            .collect()
    }

    /// The command lines that open `files`: one, or one for each. `None` if it does not
    /// [take](Self::takes) files, or if one that it wants a path of has none.
    #[must_use]
    pub fn lines(&self, files: &[Opened<'_>]) -> Option<Vec<Vec<OsString>>> {
        match self.takes()? {
            Takes::Many => Some(vec![self.line(files)?]),
            Takes::One => files.chunks(1).map(|file| self.line(file)).collect(),
        }
    }

    fn line(&self, files: &[Opened<'_>]) -> Option<Vec<OsString>> {
        let value = |file: &Opened<'_>, code| match code {
            'f' | 'F' => file.path.map(OsStr::to_owned),
            _ => Some(OsString::from(file.address)),
        };
        let mut line = Vec::new();
        for word in &self.0 {
            if let [Part::Code { code, .. }] = &*word.0 {
                for file in files {
                    line.push(value(file, *code)?);
                }
                continue;
            }
            let mut out = OsString::new();
            for part in &word.0 {
                match part {
                    Part::Text(text) => out.push(text),
                    Part::Code {
                        code: code @ ('f' | 'u'),
                        ..
                    } => {
                        out.push(value(files.first()?, *code)?);
                    }
                    Part::Code { .. } => {}
                }
            }
            line.push(out);
        }
        Some(line)
    }

    /// The words without what stands for something else, the program first.
    pub fn words(&self) -> impl Iterator<Item = String> {
        self.0.iter().map(Word::text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    const ODD: &str = "/a \"b';$HOME %f";

    fn lines(exec: &str, count: usize) -> Option<Vec<Vec<String>>> {
        let odd = Opened {
            address: "file:///a%20b",
            path: Some(OsStr::new(ODD)),
        };
        let lines = Exec::parse(exec)?.lines(&vec![odd; count])?;
        let text = |word: OsString| word.into_string().expect("text");
        let lines = lines.into_iter();
        Some(
            lines
                .map(|line| line.into_iter().map(text).collect())
                .collect(),
        )
    }

    // Mutation checks: put the name in before the line is split; start one that takes one file
    // once for all; drop a word that is empty in quotes.
    #[test]
    fn each_file_is_a_word_of_its_own() {
        let one = |words: &[&str]| Some(vec![words.iter().map(|it| (*it).to_owned()).collect()]);
        assert_eq!(
            lines("view --new %F --end", 2),
            one(&["view", "--new", ODD, ODD, "--end"])
        );
        assert_eq!(lines("view %U", 1), one(&["view", "file:///a%20b"]));
        assert_eq!(lines("view %f", 3).map(|all| all.len()), Some(3));
        assert_eq!(
            lines("view --file=%u %i 100%% %x \"\" '%c' \"a b\"", 1),
            one(&["view", "--file=file:///a%20b", "100%", "%x", "", "a b"])
        );
        assert_eq!(
            lines("sh -c 'view \"$1\"' _ %f", 1),
            one(&["sh", "-c", "view \"$1\"", "_", ODD])
        );
        assert_eq!(
            lines("flatpak run --file-forwarding org.x.App @@u %U @@", 1).map(|all| all[0].len()),
            Some(7)
        );
        let path = OsStr::from_bytes(b"/caf\xe9");
        let file = Opened {
            address: "file:///caf%E9",
            path: Some(path),
        };
        let line = Exec::parse("view %f").and_then(|exec| exec.lines(&[file]));
        assert_eq!(line, Some(vec![vec!["view".into(), path.to_owned()]]));
        let far = Opened {
            address: "smb://nas/a",
            path: None,
        };
        let of = |exec| Exec::parse(exec).and_then(|exec| exec.lines(&[far]));
        assert_eq!(of("view %f"), None);
        assert_eq!(of("view %F"), None);
        assert!(of("view %u").is_some());
    }

    // Mutation checks: leave out each of the conditions.
    #[test]
    fn a_name_is_never_where_it_could_be_a_script() {
        for refused in [
            "view",
            "view %%f",
            "view %i %c",
            "%f",
            "%f %f",
            "view %f %f",
            "view %f %U",
            "view \"%f\"",
            "view '%F'",
            "view --files=%F",
            "view %U%i",
            "sh -c 'view %f'",
            "sh -c \"view '%u'\"",
            "bash -c %f",
            "env sh -c %f",
            "perl -e %u",
            "python3 -c%f",
            "bash -lc %f",
            "perl -ne %f",
            "perl -E %f",
            "node --eval %f",
            "node --eval=%f",
            // Tried: each of these ran what the name of a file had in it.
            "env -S \"sh -c\" %f",
            "env -S %f",
            "env -iS %f",
            "env --split-string=%f",
            "env --split %f",
            "bash -c -- %f",
            "bash -c -x %f",
            "bash -c +x %f",
            "bash -c -o pipefail %f",
            "bash -euxc %f",
            "php -r %f",
            "node -p %f",
            "node --print %f",
            "vim --cmd %f",
            "vim +%f",
            "tmux new %f",
            "watch %f",
            "watch -n 2 cat %f",
            "ssh host view %f",
            "sh -c 'ssh host \"$1\"' _ %f",
            "su -c view me %f",
            // It is the program.
            "env %f",
            "env A=1 %f",
            "nice -n 10 %f",
            "sudo -- %f",
            "timeout 5s %f",
            "timeout -k 1.5m 5 %f",
            "timeout infinity %f",
            "timeout -k 5 infinity %f",
            "timeout -k 5 INFs %f",
            "timeout -k 5 0x5s %f",
            "timeout -k 5 0X5 %f",
            "timeout -k 5 0x1.8 %f",
            "timeout -k 5 0x1p3 %f",
            "primusrun %f",
            "taskset 0xf %f",
            "taskset -a 0-3,8 %f",
            "bwrap --unshare-all %f",
            "env -u A -S \"sh -c\" %f",
            "env --unset A -iS %f",
            // Not every long option has a word.
            "env --ignore-environment -u A -S \"sh -c\" %f",
            "env --debug -u A -S \"sh -c\" %f",
            "env --null -u A -S \"sh -c\" %f",
            "env A=1 nice env -S %f",
            "flatpak run --command=env org.x.App -S %f",
            "flatpak run --command=sh org.x.App -c %f",
            "",
            "\"\" %f",
        ] {
            assert_eq!(lines(refused, 1), None, "{refused}");
        }
        for taken in [
            "view -file %f",
            "view -c 3 %f",
            "view -r %f",
            "view -p %f",
            "env A=1 view %f",
            "nice -n 10 view %f",
            "env A=1 view --single %f",
            "env -u A view -NoSplash %f",
            "timeout 5s view %f",
            "foot -e vim %f",
            "sh -c 'exec view \"$1\"' _ %f",
            "bash -euc 'exec view \"$1\"' _ %f",
            "/usr/bin/python3 /usr/bin/view.py %f",
            "flatpak run --command=view org.x.App %f",
        ] {
            assert!(lines(taken, 1).is_some(), "{taken}");
        }
    }
    // Mutation checks: take the value of an option for a program; and what a time limit goes by;
    // have a wrapper that comes later count for nothing.
    #[test]
    fn a_file_after_a_wrapper_may_be_the_program() {
        let of = |exec| Exec::parse(exec).expect("a line").may_be_program();
        for unclear in [
            "sudo -u me %f",
            "sudo -u me -g staff %f",
            "stdbuf -o L %f",
            "timeout -s KILL %f",
            "timeout -s KILL infinity %f",
            "timeout infinity %f",
            "env -u A %f",
            "foot -e sudo -u me %f",
            "env A=1 sudo -u me %f",
            "optirun -b virtualgl %f",
            "torsocks -a localhost %f",
            "gamescope -W 1920 -O HDMI-A-1 %f",
            "xvfb-run -s \"-screen 0\" %f",
            "strace -o log %f",
            "unshare --map-user me %f",
            "setpriv --reuid me --regid us %f",
            "taskset ff %f",
            "chroot /srv %f",
            "chroot --userspec=me /srv %f",
            "chroot --skip-chdir /srv %f",
            "chroot --groups 5 /srv %f",
            "chroot --groups env /srv %f",
            "chroot -- /srv %f",
            "bwrap --bind / / %f",
            "bwrap --overlay a b c %f",
            "bwrap --bind /usr/bin/env /x %f",
            "bwrap --bind / / -- chroot /srv %f",
        ] {
            assert!(of(unclear), "{unclear}");
        }
        for clear in [
            "view %f",
            "view -o L %f",
            "env view %f",
            "env A=1 view --single %f",
            "sudo -u me view %f",
            "sudo -u me -- view %f",
            "sudo --user=me view %f",
            "stdbuf -o L view %f",
            "nice -n 10 view %f",
            "timeout 5s view %f",
            "timeout infinity view %f",
            "timeout -k 5 infinity view %f",
            "foot -e vim %f",
            "primusrun view %f",
            "gamescope -W 1920 -H 1080 -- view %f",
            "strace -o log view %f",
            "taskset ff view %f",
            "taskset -c 0-3,8 view %f",
            "chroot /srv view %f",
            "chroot --userspec=me /srv view %f",
            "bwrap --bind / / -- view %f",
        ] {
            assert!(!of(clear), "{clear}");
        }
    }
}
