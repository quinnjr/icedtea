//! Behavior settings — the registry home of the old `config.behavior`.

use serde::{Deserialize, Serialize};

use icedtea_registry::{KeySpec, Registry, RegistryError, Tag, Value};

use crate::{as_bool, as_str, fixed, spec};

pub const RAISE_ON_FOCUS: &str = "/org/icedtea/behavior/raise_on_focus";
pub const HIDE_BAR_ON_FULLSCREEN: &str = "/org/icedtea/behavior/hide_bar_on_fullscreen";
pub const SNAP_ENABLED: &str = "/org/icedtea/behavior/snap_enabled";
pub const TERMINAL: &str = "/org/icedtea/behavior/terminal";

/// The terminal a program that needs one opens in, unless configured.
pub const DEFAULT_TERMINAL: &str = "foot";

/// What opens instead when that one is not installed: `icedtea-desktop` comes
/// with this one.
const OTHER_TERMINAL: &str = "alacritty -e";

pub fn specs() -> Vec<KeySpec> {
    vec![
        spec(
            RAISE_ON_FOCUS,
            Tag::Bool,
            Value::Bool(true),
            "Raise a window when it gains focus.",
        ),
        spec(
            HIDE_BAR_ON_FULLSCREEN,
            Tag::Bool,
            Value::Bool(true),
            "Hide the bar while a window is fullscreen.",
        ),
        spec(
            SNAP_ENABLED,
            Tag::Bool,
            Value::Bool(true),
            "Enable edge and corner window snapping.",
        ),
        spec(
            TERMINAL,
            Tag::Str,
            Value::Str(DEFAULT_TERMINAL.into()),
            "The terminal that Super+Return opens and command-line apps open \
             in. An app's program and its \
             arguments are added after it, so give the option that takes a \
             command where there is one: \"alacritty -e\".",
        ),
    ]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Behavior {
    pub raise_on_focus: bool,
    pub hide_bar_on_fullscreen: bool,
    pub snap_enabled: bool,
    /// The command a `Terminal=true` app is appended to. Absent from the
    /// config files the importer reads.
    #[serde(default = "default_terminal")]
    pub terminal: String,
}

fn default_terminal() -> String {
    DEFAULT_TERMINAL.to_owned()
}

impl Behavior {
    pub fn load(reg: &Registry) -> Result<Behavior, RegistryError> {
        Ok(Behavior {
            raise_on_focus: fixed(reg, RAISE_ON_FOCUS, as_bool)?,
            hide_bar_on_fullscreen: fixed(reg, HIDE_BAR_ON_FULLSCREEN, as_bool)?,
            snap_enabled: fixed(reg, SNAP_ENABLED, as_bool)?,
            terminal: fixed(reg, TERMINAL, as_str)?,
        })
    }

    pub fn entries(&self) -> Vec<(String, Value)> {
        vec![
            (RAISE_ON_FOCUS.to_string(), Value::Bool(self.raise_on_focus)),
            (
                HIDE_BAR_ON_FULLSCREEN.to_string(),
                Value::Bool(self.hide_bar_on_fullscreen),
            ),
            (SNAP_ENABLED.to_string(), Value::Bool(self.snap_enabled)),
            (TERMINAL.to_string(), Value::Str(self.terminal.clone())),
        ]
    }

    pub fn save(&self, reg: &Registry) -> Result<Vec<String>, RegistryError> {
        crate::write(reg, &[], self.entries())
    }
}

/// The program and arguments that open a terminal, given the [`TERMINAL`]
/// setting: the default one's when that is blank, or names no program. For a
/// default that is not installed, [`OTHER_TERMINAL`] steps in if it is.
#[must_use]
pub fn terminal_argv(setting: &str) -> Option<(String, Vec<String>)> {
    terminal_argv_of(setting, icedtea_desktop_entry::try_exec_resolves)
}

fn terminal_argv_of(
    setting: &str,
    is_installed: impl Fn(&str) -> bool,
) -> Option<(String, Vec<String>)> {
    let argv = parse_spawn_argv(setting).or_else(|| parse_spawn_argv(DEFAULT_TERMINAL))?;
    if argv.0 != DEFAULT_TERMINAL || is_installed(DEFAULT_TERMINAL) {
        return Some(argv);
    }
    let other = parse_spawn_argv(OTHER_TERMINAL).filter(|(program, _)| is_installed(program));
    Some(other.unwrap_or(argv))
}

/// Word-splits a `"spawn"` action's command string into a program plus its
/// argument vector, for a direct (no-shell) `Command::new(program).args(..)`
/// exec. This intentionally does NOT implement shell semantics: no pipes,
/// redirection, `$VAR` expansion, or globbing -- only whitespace splitting
/// with single/double-quote grouping (a backslash inside a quoted or bare
/// word escapes the following character; an unterminated quote consumes the
/// rest of the string literally, matching a simple shlex-style reader).
/// Returns `None` when the command is empty or splits to zero words (e.g.
/// all whitespace).
#[must_use]
pub fn parse_spawn_argv(cmd: &str) -> Option<(String, Vec<String>)> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    // Backslash escapes inside double quotes (matches
                    // common shell behavior); single quotes are literal.
                    if let Some(&next) = chars.peek() {
                        current.push(next);
                        chars.next();
                    } else {
                        current.push(c);
                    }
                } else {
                    current.push(c);
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                    in_word = true;
                } else if c == '\\' {
                    if let Some(&next) = chars.peek() {
                        current.push(next);
                        chars.next();
                        in_word = true;
                    }
                } else if c.is_whitespace() {
                    if in_word {
                        words.push(std::mem::take(&mut current));
                        in_word = false;
                    }
                } else {
                    current.push(c);
                    in_word = true;
                }
            }
        }
    }
    if in_word || quote.is_some() {
        words.push(current);
    }
    let mut words = words.into_iter();
    // Review finding (LOW): an all-quotes input like `""` splits to one
    // *empty* word rather than zero words, so a bare `words.next()?` would
    // return `Some("")` instead of taking the "empty or unparseable
    // command" `None` path that `apply_action`'s `"spawn"` arm logs and
    // ignores. Filtering the empty program out here routes `""` / `"" ""`
    // through that same `None` path.
    let program = words.next().filter(|p| !p.is_empty())?;
    Some((program, words.collect()))
}

#[cfg(test)]
mod tests {
    use super::{parse_spawn_argv, terminal_argv_of};

    // These pin `parse_spawn_argv` as a direct argv builder, not a shell
    // invocation: it must never see `sh -c` semantics (no pipes, no `$VAR`
    // expansion) and must split quoted words correctly. A revert to
    // `Command::new("sh").arg("-c").arg(cmd)` -- or a naive
    // `cmd.split_whitespace()` that ignores quoting -- fails these.
    #[test]
    fn parse_spawn_argv_splits_program_and_args() {
        assert_eq!(
            parse_spawn_argv("firefox --new-window https://example.com"),
            Some((
                "firefox".to_string(),
                vec![
                    "--new-window".to_string(),
                    "https://example.com".to_string()
                ],
            ))
        );
    }

    #[test]
    fn parse_spawn_argv_handles_quoted_arguments() {
        // A double-quoted argument with an embedded space must survive as
        // one argv element, not two -- the exact case `sh -c` would have
        // handled via shell quoting, and a naive whitespace split would
        // shatter into `["My", "Documents"]`.
        assert_eq!(
            parse_spawn_argv(r#"nautilus "My Documents""#),
            Some(("nautilus".to_string(), vec!["My Documents".to_string()],))
        );
        // Single quotes too.
        assert_eq!(
            parse_spawn_argv("echo 'hello world'"),
            Some(("echo".to_string(), vec!["hello world".to_string()]))
        );
    }

    #[test]
    fn parse_spawn_argv_collapses_extra_whitespace() {
        assert_eq!(
            parse_spawn_argv("  ls   -la   /tmp  "),
            Some((
                "ls".to_string(),
                vec!["-la".to_string(), "/tmp".to_string()],
            ))
        );
    }

    #[test]
    fn parse_spawn_argv_rejects_empty_or_whitespace_only() {
        assert_eq!(parse_spawn_argv(""), None);
        assert_eq!(parse_spawn_argv("   "), None);
    }

    #[test]
    fn parse_spawn_argv_does_not_expand_shell_metacharacters() {
        // `$HOME`, `;`, `|`, `&&` etc. must come through as literal argv
        // text -- there is no shell here to interpret them. This is the
        // regression test for the `sh -c` removal: if `apply_action`
        // reverted to shelling out, this string would run two commands
        // instead of passing `rm;`, `-rf`, `/;`, `$HOME` as literal
        // (harmless, since no such program exists) arguments to a program
        // named `echo`.
        assert_eq!(
            parse_spawn_argv("echo $HOME; rm -rf /"),
            Some((
                "echo".to_string(),
                vec![
                    "$HOME;".to_string(),
                    "rm".to_string(),
                    "-rf".to_string(),
                    "/".to_string(),
                ],
            ))
        );
    }

    // Review finding (LOW): an all-quotes input like `""` used to set
    // `in_word = true` on the opening quote and push one empty-string word,
    // so `program` came back as `""` -- distinct from the intended "empty or
    // unparseable command" `None` path (which `apply_action`'s `"spawn"` arm
    // logs and ignores) -- and would instead reach
    // `Command::new("").args([]).spawn()`, which fails at spawn time with no
    // warning logged. An empty program must be treated the same as no words
    // at all.
    #[test]
    fn parse_spawn_argv_rejects_empty_program_from_all_quotes() {
        assert_eq!(parse_spawn_argv(r#""""#), None);
        assert_eq!(parse_spawn_argv("''"), None);
        assert_eq!(parse_spawn_argv(r#"""  """#), None);
    }

    #[test]
    fn a_setting_without_a_program_means_the_default_terminal() {
        let argv = |program: &str, args: &[&str]| {
            let args = args.iter().map(ToString::to_string).collect();
            Some((program.to_string(), args))
        };
        for blank in ["", " ", "''"] {
            assert_eq!(terminal_argv_of(blank, |_| true), argv("foot", &[]));
        }
        let own = terminal_argv_of("'my term' -e", |_| false);
        assert_eq!(own, argv("my term", &["-e"]));
    }

    // Mutation check: take the other one without asking whether it is there, or
    // for a terminal the user chose, and an assertion fails.
    #[test]
    fn alacritty_steps_in_for_a_default_that_is_not_installed() {
        let opens = |setting: &str, installed: &[&str]| {
            let argv = terminal_argv_of(setting, |program| installed.contains(&program));
            let (program, args) = argv.unwrap();
            [vec![program], args].concat().join(" ")
        };
        for setting in ["foot", ""] {
            assert_eq!(opens(setting, &["alacritty"]), "alacritty -e");
            assert_eq!(opens(setting, &["alacritty", "foot"]), "foot");
            assert_eq!(opens(setting, &[]), "foot", "what is to be installed");
        }
        assert_eq!(opens("kitty", &["alacritty"]), "kitty");
    }
}
