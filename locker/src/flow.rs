//! What the lock screen does with a key, a word from PAM and the time. It knows neither Wayland nor
//! PAM, and so all of it can be tried with clocks and answers of a test's own.

use std::time::Duration;

use zeroize::Zeroizing;

use crate::secret::Secret;
use crate::sys::Now;
use crate::wire::{No, Said};

/// How long after an answer the next try begins at the earliest. PAM waits as long after a wrong one,
/// but only as long as nobody ends it.
const FLOOR: Duration = Duration::from_secs(2);
/// How long an answer is waited for before Esc is a way out.
const PATIENCE: Duration = Duration::from_secs(10);
/// The longest try, whatever it waits for.
const LONGEST: Duration = Duration::from_secs(120);
/// How long what is typed stays after the last key.
const FORGET: Duration = Duration::from_secs(30);
/// How far the clocks move apart in a sleep, however short.
const SLEEP: Duration = Duration::from_millis(100);
/// The most lines of what PAM says.
const MOST_LINES: usize = 4;
/// How many tries in a row may end before they have begun.
const MOST_FALSE_STARTS: u32 = 2;

/// A key that was pressed.
#[derive(PartialEq, Eq)]
pub enum Key {
    Character(char),
    /// Several at once, as some Compose sequences have them.
    Text(Zeroizing<String>),
    Enter,
    Escape,
    Backspace,
    EraseAll,
    /// A dead key or Compose, and no table that says what comes of it.
    Unknown,
    /// Any other, which does nothing but show the field.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CannotAsk {
    Failed,
    /// For want of something that others may give back: files, memory, processes.
    Now,
    /// Several could not even be ended.
    Stuck,
}

/// Whoever runs the tries, one at a time.
pub trait Asker {
    fn start(&mut self) -> Result<(), CannotAsk>;
    /// Whether it was sent.
    fn answer(&mut self, text: &Secret) -> bool;
    fn stop(&mut self);
    /// As [`Self::stop`], but it may go on by itself.
    fn let_go(&mut self);
}

/// What the user is told by the locker itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    Wrong,
    /// It could not be checked.
    Failed,
    /// PAM asks for a password, and there was none.
    TypeIt,
    /// PAM has said that the account is locked for now, and that is all there is to say.
    Barred,
    /// The machine slept before the answer came.
    TypeAgain,
    /// It is as long as it can be.
    Full,
    /// No more tries can be started.
    Stuck,
}

/// Whether the user has to wait for what comes of their password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    None,
    Short,
    /// So long that they may want to cancel it.
    Long,
}

/// What becomes of the lock screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Locked,
    Unlock,
    /// It cannot ask any more, so that another has to be started.
    GiveUp,
}

/// A question that the user is to answer in the field.
#[derive(Clone, PartialEq, Eq)]
pub struct Prompt {
    pub echo: bool,
    pub text: String,
}

struct Attempt {
    began: Duration,
    /// Something was typed for it before it began.
    has_password: bool,
    is_ready: bool,
    /// When the last answer was given.
    answered: Option<Duration>,
    /// That was so long ago that Esc is a way out.
    is_long: bool,
    /// Whether what was typed before it began was asked for.
    is_first_over: bool,
    prompt: Option<Prompt>,
}

pub struct Flow {
    is_locked: bool,
    /// Something was typed that is not known, so that the rest is no password.
    is_lost: bool,
    is_awake: bool,
    typed: Secret,
    /// What was typed for the running try, until PAM asks for it.
    given: Secret,
    attempt: Option<Attempt>,
    /// Enter was pressed for a try that cannot begin yet.
    is_next_wanted: bool,
    not_before: Duration,
    forget_at: Option<Duration>,
    slept: Duration,
    false_starts: u32,
    notice: Option<Notice>,
    lines: Vec<String>,
    /// How often it was wrong since it is locked.
    wrong: u32,
    times_cleared: u32,
}

impl Flow {
    pub fn new(now: Now) -> std::io::Result<Self> {
        Ok(Self {
            is_locked: false,
            is_lost: false,
            is_awake: false,
            typed: Secret::new()?,
            given: Secret::new()?,
            attempt: None,
            is_next_wanted: false,
            not_before: Duration::ZERO,
            forget_at: None,
            slept: now.slept(),
            false_starts: 0,
            notice: None,
            lines: Vec::new(),
            wrong: 0,
            times_cleared: 0,
        })
    }

    /// The session is locked, and a try may begin. What was typed since the lock screen has the
    /// keyboard is kept: whoever locks and types on is not to begin anew. Enter is not, as nobody
    /// has seen then that it is locked.
    pub fn locked(&mut self) {
        self.is_locked = true;
        self.is_lost = false;
    }

    /// Whether another locker has to be started, as this one cannot ask any more.
    pub fn standing(&self) -> Outcome {
        match self.false_starts >= MOST_FALSE_STARTS {
            true => Outcome::GiveUp,
            false => Outcome::Locked,
        }
    }

    /// How many characters there are to show.
    pub fn dots(&self) -> usize {
        self.typed.count()
    }

    /// Whether the field is shown, and not the clock alone.
    pub fn is_awake(&self) -> bool {
        self.is_awake
    }

    /// Whether the user has to wait.
    pub fn is_busy(&self) -> bool {
        let is_asked = |attempt: &Attempt| attempt.prompt.is_some();
        self.is_next_wanted || self.attempt.as_ref().is_some_and(|it| !is_asked(it))
    }

    pub fn notice(&self) -> Option<Notice> {
        self.notice
    }

    pub fn wait(&self) -> Wait {
        match &self.attempt {
            Some(attempt) if attempt.prompt.is_none() && attempt.answered.is_some() => {
                match attempt.is_long {
                    true => Wait::Long,
                    false => Wait::Short,
                }
            }
            _ => Wait::None,
        }
    }

    /// What is typed, if it is the answer to a question that says that it may be seen.
    pub fn shown(&self) -> Option<&str> {
        let prompt = self.prompt().filter(|prompt| prompt.echo);
        prompt.and_then(|_| str::from_utf8(self.typed.expose()).ok())
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn wrong(&self) -> u32 {
        self.wrong
    }

    pub fn prompt(&self) -> Option<&Prompt> {
        self.attempt.as_ref()?.prompt.as_ref()
    }

    /// It grows whenever what was typed is gone. What a dead key has begun is to go with it.
    pub fn times_cleared(&self) -> u32 {
        self.times_cleared
    }

    fn clear(&mut self) {
        self.typed.clear();
        self.is_next_wanted = false;
        self.times_cleared = self.times_cleared.wrapping_add(1);
    }

    /// When [`Self::tick`] has something to do, by the clock that goes on.
    pub fn due(&self) -> Option<Duration> {
        let longest = self.attempt.as_ref().map(|it| it.began + LONGEST);
        let next = (self.is_next_wanted && self.attempt.is_none()).then_some(self.not_before);
        let long = self.attempt.as_ref().filter(|it| !it.is_long);
        let long = long.and_then(|it| Some(it.answered? + PATIENCE));
        [longest, next, long, self.forget_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// Do what is due. This comes before anything else is done, so that nothing is taken from a
    /// try that is over.
    pub fn tick(&mut self, now: Now, asker: &mut dyn Asker) {
        if now.slept().saturating_sub(self.slept) > SLEEP {
            self.slept = now.slept();
            self.clear();
            if self.attempt.is_some() {
                self.end(asker);
                self.notice = Some(Notice::TypeAgain);
                // They are back, and are to see that.
                self.forget_at = Some(now.boot + FORGET);
            }
        }
        let is_too_long = |it: &Attempt| now.boot >= it.began + LONGEST;
        if self.attempt.as_ref().is_some_and(is_too_long) {
            self.end(asker);
            self.notice = Some(Notice::Failed);
        }
        if let Some(attempt) = &mut self.attempt {
            let is_long = |answered| now.boot >= answered + PATIENCE;
            attempt.is_long = attempt.answered.is_some_and(is_long);
        }
        if self.forget_at.is_some_and(|at| now.boot >= at) {
            self.forget_at = None;
            self.clear();
            if self.attempt.is_none() {
                self.sleep();
            }
        }
        if self.is_next_wanted && self.attempt.is_none() && now.boot >= self.not_before {
            self.begin(now, asker);
        }
    }

    /// Back to the clock.
    fn sleep(&mut self) {
        self.is_awake = false;
        self.notice = None;
        self.lines.clear();
    }

    /// The try is over, whatever it had to say.
    fn end(&mut self, asker: &mut dyn Asker) {
        asker.stop();
        self.attempt = None;
        self.given.clear();
    }

    fn begin(&mut self, now: Now, asker: &mut dyn Asker) {
        self.is_next_wanted = false;
        if !self.is_locked {
            return;
        }
        self.notice = None;
        self.lines.clear();
        std::mem::swap(&mut self.typed, &mut self.given);
        self.clear();
        self.slept = now.slept();
        let has_password = !self.given.is_empty();
        match asker.start() {
            Ok(()) => {
                self.attempt = Some(Attempt {
                    began: now.boot,
                    has_password,
                    is_ready: false,
                    answered: None,
                    is_long: false,
                    is_first_over: false,
                    prompt: None,
                });
            }
            Err(why) => {
                self.given.clear();
                self.notice = Some(match why {
                    CannotAsk::Failed => {
                        self.false_starts += 1;
                        Notice::Failed
                    }
                    CannotAsk::Now => Notice::Failed,
                    CannotAsk::Stuck => Notice::Stuck,
                });
            }
        }
    }

    pub fn key(&mut self, key: Key, now: Now, asker: &mut dyn Asker) {
        self.tick(now, asker);
        let was_awake = std::mem::replace(&mut self.is_awake, true);
        self.forget_at = Some(now.boot + FORGET);
        let mut character = [0; 4];
        match key {
            Key::Character(' ') | Key::Enter | Key::Escape if !was_awake => {}
            _ if self.is_lost => {}
            Key::Unknown if !self.is_locked => {
                self.clear();
                self.is_lost = true;
            }
            Key::Character(typed) => self.add(typed.encode_utf8(&mut character)),
            Key::Text(typed) => self.add(&typed),
            Key::Backspace => {
                self.is_next_wanted = false;
                self.typed.pop();
            }
            Key::EraseAll => self.clear(),
            Key::Enter => self.enter(now, asker),
            Key::Escape => self.escape(asker),
            Key::Unknown | Key::Other => {}
        }
        zeroize::Zeroize::zeroize(&mut character);
    }

    fn add(&mut self, text: &str) {
        // It is not what Enter was pressed for.
        self.is_next_wanted = false;
        let is_added = self.typed.push(text);
        if !is_added {
            self.notice = Some(Notice::Full);
        } else if self.attempt.is_none() || self.notice == Some(Notice::Full) {
            self.notice = None;
        }
    }

    fn enter(&mut self, now: Now, asker: &mut dyn Asker) {
        if !self.is_locked {
            return;
        }
        match &mut self.attempt {
            Some(attempt) if attempt.prompt.is_some() => {
                attempt.prompt = None;
                attempt.answered = Some(now.boot);
                attempt.is_long = false;
                self.not_before = now.boot + FLOOR;
                let is_sent = asker.answer(&self.typed);
                self.clear();
                if !is_sent {
                    self.end(asker);
                    self.notice = Some(Notice::Failed);
                }
            }
            // Enter was pressed twice. A try without a password would hide what comes of this one.
            Some(attempt)
                if self.typed.is_empty()
                    && (attempt.has_password || attempt.answered.is_some()) => {}
            Some(_) => self.is_next_wanted = true,
            None => {
                self.is_next_wanted = true;
                self.tick(now, asker);
            }
        }
    }

    fn escape(&mut self, asker: &mut dyn Asker) {
        match &self.attempt {
            // It is about to say whether that was right.
            Some(_) if self.wait() == Wait::Short => self.clear(),
            Some(_) => {
                self.end(asker);
                self.clear();
                self.notice = None;
                self.lines.clear();
            }
            None if self.typed.is_empty() && !self.is_next_wanted => {
                self.forget_at = None;
                self.sleep();
            }
            None => self.clear(),
        }
    }

    /// What the running try said, or `None` for its end or for what it cannot have said.
    pub fn said(&mut self, said: Option<Said>, now: Now, asker: &mut dyn Asker) -> Outcome {
        self.tick(now, asker);
        let Some(attempt) = &mut self.attempt else {
            return Outcome::Locked;
        };
        let is_asked = attempt.prompt.is_some();
        match said {
            Some(Said::Ready) if !attempt.is_ready => {
                attempt.is_ready = true;
                self.false_starts = 0;
            }
            Some(Said::Yes) if attempt.is_ready && !is_asked => {
                self.attempt = None;
                self.given.clear();
                self.clear();
                asker.let_go();
                return Outcome::Unlock;
            }
            Some(Said::No(no)) if attempt.is_ready && !is_asked => {
                let was_answered = attempt.answered.is_some();
                // Before it is cleared.
                let was_ignored = !was_answered && !self.given.is_empty();
                self.end(asker);
                self.notice = Some(match no {
                    No::Barred => Notice::Barred,
                    No::Failed => Notice::Failed,
                    // Whoever says no without a look at the password says so to any: PAM without
                    // the file of its service, for one.
                    No::Wrong if was_ignored => Notice::Failed,
                    // Nobody has typed anything that could be wrong.
                    No::Wrong if !was_answered => Notice::TypeIt,
                    No::Wrong => {
                        self.wrong += 1;
                        Notice::Wrong
                    }
                });
                self.tick(now, asker);
            }
            Some(Said::Info(line) | Said::Error(line)) if attempt.is_ready && !is_asked => {
                if self.lines.len() == MOST_LINES {
                    self.lines.remove(0);
                }
                self.lines.push(line);
                self.is_awake = true;
            }
            Some(Said::Prompt { echo, text }) if attempt.is_ready && !is_asked => {
                self.asked(Prompt { echo, text }, now, asker);
            }
            _ => {
                if !attempt.is_ready {
                    self.false_starts += 1;
                }
                self.end(asker);
                self.notice = Some(Notice::Failed);
                if self.standing() == Outcome::Locked {
                    self.tick(now, asker);
                }
            }
        }
        self.standing()
    }

    fn asked(&mut self, prompt: Prompt, now: Now, asker: &mut dyn Asker) {
        let Some(attempt) = &mut self.attempt else {
            return;
        };
        if prompt.echo || attempt.is_first_over {
            attempt.prompt = Some(prompt);
            // What was typed ahead was meant for something else.
            self.clear();
            self.is_awake = true;
            self.forget_at = Some(now.boot + FORGET);
            return;
        }
        attempt.is_first_over = true;
        // The try may have been for a finger first, and the password was typed since.
        let is_given = !self.given.is_empty();
        let is_typed_since = !is_given && self.is_next_wanted && !self.typed.is_empty();
        if is_given || is_typed_since {
            attempt.answered = Some(now.boot);
            attempt.is_long = false;
        } else {
            // PAM counts an empty answer as a wrong one.
            self.end(asker);
            self.is_next_wanted = false;
            self.notice = self.typed.is_empty().then_some(Notice::TypeIt);
            return;
        }
        if is_typed_since {
            std::mem::swap(&mut self.typed, &mut self.given);
            self.clear();
        }
        self.not_before = now.boot + FLOOR;
        let is_sent = asker.answer(&self.given);
        self.given.clear();
        if !is_sent {
            self.end(asker);
            self.notice = Some(Notice::Failed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        started: u32,
        stopped: u32,
        is_let_go: bool,
        answers: Vec<String>,
        refuses: Option<CannotAsk>,
        is_deaf: bool,
    }

    impl Asker for Fake {
        fn start(&mut self) -> Result<(), CannotAsk> {
            if let Some(why) = self.refuses {
                return Err(why);
            }
            self.started += 1;
            Ok(())
        }

        fn answer(&mut self, text: &Secret) -> bool {
            let text = String::from_utf8(text.expose().to_vec());
            self.answers.push(text.expect("UTF-8"));
            !self.is_deaf
        }

        fn stop(&mut self) {
            self.stopped += 1;
        }

        fn let_go(&mut self) {
            self.is_let_go = true;
        }
    }

    /// A lock screen with clocks that a test sets.
    struct Test {
        flow: Flow,
        fake: Fake,
        now: Now,
    }

    fn seconds(seconds: f32) -> Duration {
        Duration::from_secs_f32(seconds)
    }

    impl Test {
        /// It is locked, and shows the clock.
        fn new() -> Self {
            let now = Now {
                awake: seconds(1000.0),
                boot: seconds(5000.0),
            };
            let mut flow = Flow::new(now).expect("a flow");
            flow.locked();
            Self {
                flow,
                fake: Fake::default(),
                now,
            }
        }

        fn wait(&mut self, time: f32) {
            self.now.awake += seconds(time);
            self.now.boot += seconds(time);
            self.flow.tick(self.now, &mut self.fake);
        }

        fn key(&mut self, key: Key) {
            self.flow.key(key, self.now, &mut self.fake);
        }

        fn keys(&mut self, text: &str) {
            for typed in text.chars() {
                self.key(match typed {
                    '\n' => Key::Enter,
                    '\u{1b}' => Key::Escape,
                    typed => Key::Character(typed),
                });
            }
        }

        fn say(&mut self, said: Said) -> Outcome {
            self.flow.said(Some(said), self.now, &mut self.fake)
        }

        fn ends(&mut self) -> Outcome {
            self.flow.said(None, self.now, &mut self.fake)
        }

        fn asks(&mut self, echo: bool) {
            let text = "Password: ".to_string();
            assert_eq!(self.say(Said::Prompt { echo, text }), Outcome::Locked);
        }

        /// The password is typed, and PAM has it.
        fn answered(text: &str) -> Self {
            let mut test = Self::new();
            test.keys(text);
            test.keys("\n");
            assert_eq!(test.say(Said::Ready), Outcome::Locked);
            test.asks(false);
            assert_eq!(test.fake.answers, [text]);
            test
        }

        fn is_stopped(&self) -> bool {
            self.flow.attempt.is_none() && self.fake.stopped == self.fake.started
        }
    }

    #[test]
    fn a_yes_to_what_was_typed_unlocks() {
        let mut test = Test::answered("söcret");
        assert_eq!(test.flow.dots(), 0);
        assert!(test.flow.is_busy());
        assert_eq!(test.say(Said::Yes), Outcome::Unlock);
        assert!(test.fake.is_let_go, "it has something left to do");
        assert_eq!(test.fake.stopped, 0);
    }

    /// The user is told that they can give up as soon as they can, which nothing else wakes for.
    // Mutation checks: do not wake for it; say it while PAM asks.
    #[test]
    fn a_long_wait_is_said_when_it_is_one() {
        let mut test = Test::answered("x");
        assert_eq!(test.flow.wait(), Wait::Short);
        let left = |test: &Test| test.flow.due().map(|due| due - test.now.boot);
        assert_eq!(left(&test), Some(PATIENCE));
        test.wait(9.0);
        assert_eq!(test.flow.wait(), Wait::Short);
        test.wait(1.0);
        assert_eq!(test.flow.wait(), Wait::Long);
        assert!(
            left(&test).is_some_and(|left| left > Duration::ZERO),
            "it spins"
        );
        test.asks(false);
        assert_eq!(test.flow.wait(), Wait::None);
        test.keys("y\n");
        assert_eq!(test.flow.wait(), Wait::Short);
        test.say(Said::No(No::Wrong));
        assert_eq!(test.flow.wait(), Wait::None);
    }

    // Mutation check: do not look whether PAM lets it be seen.
    #[test]
    fn only_an_answer_that_may_be_seen_is_shown() {
        let mut test = Test::new();
        test.keys("abc");
        assert_eq!(test.flow.shown(), None);
        let mut test = Test::answered("x");
        test.keys("abc");
        assert_eq!(test.flow.shown(), None);
        for (echo, shown) in [(false, None), (true, Some("4ü"))] {
            test.asks(echo);
            test.keys("4ü");
            assert_eq!(test.flow.shown(), shown);
            test.keys("\n");
            assert_eq!(test.flow.shown(), None);
        }
    }

    #[test]
    fn the_panel_says_what_there_is_to_know() {
        use crate::face::Panel;
        let lines = |test: &Test, caps, layout| -> Vec<String> {
            let panel = Panel::of(&test.flow, caps, layout);
            panel.lines.into_iter().map(|(line, _)| line).collect()
        };
        let mut test = Test::new();
        test.keys("x");
        assert!(lines(&test, false, None).is_empty());
        let all = ["Caps Lock is on.", "Keyboard: German"];
        assert_eq!(lines(&test, true, Some("German")), all);
        let mut test = Test::answered("x");
        assert_eq!(lines(&test, false, None), ["Checking…"]);
        test.wait(10.0);
        let all = ["Still checking. Press Esc to cancel."];
        assert_eq!(lines(&test, false, None), all);
        let text = "One-time code: ".to_string();
        test.say(Said::Prompt { echo: false, text });
        assert!(
            lines(&test, false, None).is_empty(),
            "the empty field says it"
        );
        assert_eq!(Panel::of(&test.flow, false, None).hint, "One-time code");
        test.keys("1");
        assert_eq!(lines(&test, false, None), ["One-time code"]);
        test.keys("\n");
        test.say(Said::No(No::Wrong));
        let all = ["That password is not right. Try again."];
        assert_eq!(lines(&test, false, None), all);
    }

    // Mutation checks: take a yes before it is ready, while it asks, or without a try.
    #[test]
    fn no_other_yes_unlocks() {
        let mut test = Test::new();
        assert_eq!(test.say(Said::Yes), Outcome::Locked, "without a try");
        test.keys("x\n");
        assert_eq!(test.say(Said::Yes), Outcome::Locked, "before it is ready");
        assert!(test.is_stopped());

        let mut test = Test::answered("x");
        test.asks(false);
        assert_eq!(test.say(Said::Yes), Outcome::Locked, "while it asks");
        assert!(test.is_stopped());

        let mut test = Test::answered("x");
        test.say(Said::No(No::Wrong));
        assert_eq!(test.say(Said::Yes), Outcome::Locked, "after a no");

        let mut test = Test::answered("x");
        test.wait(11.0);
        test.keys("\u{1b}");
        assert_eq!(
            test.say(Said::Yes),
            Outcome::Locked,
            "after it was given up"
        );
    }

    /// Whatever else is said or done, in any order.
    #[test]
    fn nothing_but_a_yes_unlocks() {
        for first in 0..6 {
            for second in 0..6 {
                let mut test = Test::answered("x");
                for what in [first, second] {
                    let outcome = match what {
                        0 => test.ends(),
                        1 => test.say(Said::Ready),
                        2 => test.say(Said::No(No::Failed)),
                        3 => test.say(Said::Info("yes".to_string())),
                        4 => test.say(Said::Error("yes".to_string())),
                        _ => {
                            test.asks(true);
                            Outcome::Locked
                        }
                    };
                    assert_eq!(outcome, Outcome::Locked);
                }
            }
        }
    }

    // Mutation checks: let Enter count, remember it, or begin without a look at the lock.
    #[test]
    fn what_is_typed_before_the_session_is_locked_is_kept_and_no_try_begins() {
        let mut test = Test::new();
        test.flow.is_locked = false;
        test.keys("abx");
        test.key(Key::Backspace);
        test.keys("\n");
        test.wait(5.0);
        test.flow.is_next_wanted = true;
        test.wait(5.0);
        assert_eq!((test.flow.dots(), test.fake.started), (2, 0));
        test.flow.locked();
        test.wait(5.0);
        assert_eq!((test.flow.dots(), test.fake.started), (2, 0), "no Enter");
        test.keys("c\n");
        assert_eq!(test.fake.started, 1);
        test.say(Said::Ready);
        test.asks(false);
        assert_eq!(test.fake.answers, ["abc"]);

        for key in [Key::EraseAll, Key::Escape] {
            let mut test = Test::new();
            test.flow.is_locked = false;
            test.keys("ab");
            test.key(key);
            assert_eq!(test.flow.dots(), 0);
        }
        // Nor is it kept for longer than anything else.
        let mut test = Test::new();
        test.flow.is_locked = false;
        test.keys("ab");
        test.wait(30.0);
        assert_eq!(test.flow.dots(), 0);
    }

    // Mutation checks: keep what was typed, or go on typing, or never again.
    #[test]
    fn a_key_that_is_not_known_yet_spoils_what_is_typed_before_the_lock() {
        let mut test = Test::new();
        test.flow.is_locked = false;
        test.keys("ab");
        test.key(Key::Unknown);
        assert_eq!(test.flow.dots(), 0);
        test.keys("cd");
        assert_eq!(test.flow.dots(), 0);
        test.flow.locked();
        test.keys("ab");
        assert_eq!(test.flow.dots(), 2);
        test.key(Key::Unknown);
        test.keys("c");
        assert_eq!(test.flow.dots(), 3, "there is no table at all");
    }

    #[test]
    fn the_first_key_wakes_and_counts_if_it_is_a_character() {
        for (key, dots) in [
            (Key::Character('a'), 1),
            (Key::Text(Zeroizing::new("ab".to_string())), 2),
            (Key::Character(' '), 0),
            (Key::Enter, 0),
            (Key::Escape, 0),
            (Key::Other, 0),
        ] {
            let mut test = Test::new();
            test.key(key);
            assert!(test.flow.is_awake());
            assert_eq!((test.flow.dots(), test.fake.started), (dots, 0));
            test.keys(" ");
            assert_eq!(test.flow.dots(), dots + 1, "a space counts then");
        }
    }

    #[test]
    fn keys_that_take_away() {
        let mut test = Test::new();
        test.keys("abc");
        test.key(Key::Backspace);
        assert_eq!(test.flow.dots(), 2);
        test.key(Key::EraseAll);
        assert_eq!(test.flow.dots(), 0);
        test.keys("abc\u{1b}");
        assert_eq!((test.flow.dots(), test.flow.is_awake()), (0, true));
        test.keys("\u{1b}");
        assert!(!test.flow.is_awake(), "back to the clock");
    }

    #[test]
    fn what_is_typed_is_forgotten_after_a_while() {
        let mut test = Test::new();
        test.keys("abc");
        test.wait(29.0);
        assert_eq!(test.flow.dots(), 3);
        test.keys("d");
        test.wait(29.0);
        assert_eq!(test.flow.due(), Some(test.now.boot + seconds(1.0)));
        test.wait(1.0);
        assert_eq!((test.flow.dots(), test.flow.is_awake()), (0, false));
        assert_eq!(test.flow.due(), None, "no wake-ups then");
    }

    #[test]
    fn a_full_field_takes_no_more_and_says_so() {
        let mut test = Test::new();
        test.keys(&"x".repeat(512));
        assert_eq!(test.flow.notice(), None);
        test.keys("x");
        assert_eq!(test.flow.notice(), Some(Notice::Full));
        assert_eq!(test.flow.dots(), 512);
        test.key(Key::Backspace);
        test.keys("x");
        assert_eq!(test.flow.notice(), None);
    }

    #[test]
    fn a_wrong_one_is_told_from_one_that_could_not_be_checked() {
        for (no, notice, wrong) in [
            (No::Wrong, Notice::Wrong, 1),
            (No::Failed, Notice::Failed, 0),
        ] {
            let mut test = Test::answered("x");
            test.say(Said::Error("two left".to_string()));
            test.say(Said::No(no));
            assert_eq!(test.flow.notice(), Some(notice));
            assert_eq!(test.flow.lines(), ["two left"]);
            assert_eq!(test.flow.wrong(), wrong);
            assert!(!test.flow.is_busy() && test.is_stopped());
        }
        let mut test = Test::answered("x");
        assert_eq!(test.ends(), Outcome::Locked);
        assert_eq!(test.flow.notice(), Some(Notice::Failed));
    }

    /// It says the same to the right one, so nobody is told that theirs is wrong.
    // Mutation check: take it for a wrong one.
    #[test]
    fn while_the_account_is_locked_only_that_is_said() {
        let mut test = Test::answered("x");
        test.say(Said::Info("locked".to_string()));
        test.say(Said::No(No::Barred));
        let said = (test.flow.notice(), test.flow.wrong());
        assert_eq!(said, (Some(Notice::Barred), 0));
        assert_eq!(test.flow.lines(), ["locked"]);
        assert!(!test.flow.is_busy() && test.is_stopped());
    }

    /// PAM without the file of its service asks nothing and says no to everyone.
    // Mutation check: look at what was given once it is cleared.
    #[test]
    fn a_no_without_a_question_is_not_about_the_password() {
        for (typed, notice) in [("x", Notice::Failed), (" ", Notice::TypeIt)] {
            let mut test = Test::new();
            test.keys(typed);
            test.keys("\n");
            test.say(Said::Ready);
            test.say(Said::No(No::Wrong));
            assert_eq!(test.flow.notice(), Some(notice), "{typed:?}");
            assert_eq!(test.flow.wrong(), 0);
        }
    }

    // Mutation check: keep the second Enter.
    #[test]
    fn enter_twice_is_enter_once() {
        let mut test = Test::new();
        test.keys("x\n\n");
        test.say(Said::Ready);
        test.keys("\n");
        test.asks(false);
        test.keys("\n");
        test.wait(2.0);
        test.say(Said::No(No::Wrong));
        test.wait(5.0);
        assert_eq!(test.fake.started, 1);
        assert_eq!(test.flow.notice(), Some(Notice::Wrong));
        // The same once a try that began without one has it.
        let mut test = Test::new();
        test.keys(" \n");
        test.say(Said::Ready);
        test.keys("x\n");
        test.asks(false);
        assert_eq!(test.fake.answers, ["x"]);
        test.keys("\n");
        test.wait(2.0);
        test.say(Said::No(No::Wrong));
        assert_eq!(test.fake.started, 1);
        assert_eq!(test.flow.notice(), Some(Notice::Wrong));
    }

    #[test]
    fn four_lines_are_shown_at_most() {
        let mut test = Test::answered("x");
        for line in 0..6 {
            test.say(Said::Info(line.to_string()));
        }
        assert_eq!(test.flow.lines(), ["2", "3", "4", "5"]);
    }

    /// Whoever notices a typo types on while PAM takes its time.
    #[test]
    fn what_is_typed_ahead_is_for_the_next_try() {
        let mut test = Test::answered("wrong");
        test.keys("right\n");
        assert_eq!((test.flow.dots(), test.fake.started), (5, 1));
        test.wait(2.0);
        test.say(Said::No(No::Wrong));
        assert_eq!(test.fake.started, 2, "Enter was kept");
        test.say(Said::Ready);
        test.asks(false);
        assert_eq!(test.fake.answers, ["wrong", "right"]);
        assert_eq!(test.say(Said::Yes), Outcome::Unlock);

        let mut test = Test::answered("wrong");
        test.keys("right\nx");
        test.wait(2.0);
        test.say(Said::No(No::Wrong));
        assert_eq!(test.fake.started, 1, "it was not all yet");
        assert_eq!(test.flow.dots(), 6);
    }

    /// However the last one ended, or that would be a way around PAM's own delay.
    #[test]
    fn a_try_begins_two_seconds_after_an_answer_at_the_earliest() {
        let endings: [fn(&mut Test); 3] = [
            |test| assert_eq!(test.say(Said::No(No::Wrong)), Outcome::Locked),
            |test| assert_eq!(test.ends(), Outcome::Locked),
            |test| assert_eq!(test.say(Said::Yes), Outcome::Unlock),
        ];
        for ending in endings {
            let mut test = Test::answered("x");
            test.wait(0.5);
            ending(&mut test);
            test.keys("y\n");
            assert_eq!(test.fake.started, 1);
            assert!(test.flow.is_busy());
            assert_eq!(test.flow.due(), Some(test.now.boot + seconds(1.5)));
            test.wait(1.4);
            assert_eq!(test.fake.started, 1);
            test.wait(0.2);
            assert_eq!(test.fake.started, 2);
        }
        // Nothing was answered.
        let mut test = Test::new();
        test.keys(" \n");
        test.say(Said::Ready);
        test.say(Said::No(No::Failed));
        test.keys("\n");
        assert_eq!(test.fake.started, 2);
    }

    // Mutation checks: cancel at once, or never.
    #[test]
    fn escape_ends_a_try_only_when_it_takes_long() {
        let mut test = Test::answered("x");
        test.keys("next");
        test.wait(9.9);
        test.keys("\u{1b}");
        assert_eq!((test.flow.dots(), test.fake.stopped), (0, 0));
        test.wait(0.2);
        test.keys("\u{1b}");
        assert!(test.is_stopped());
        assert_eq!(test.flow.notice(), None);
        assert!(test.flow.is_awake());
    }

    #[test]
    fn escape_ends_a_try_at_once_that_has_no_answer_yet() {
        // It waits for a finger.
        let mut test = Test::new();
        test.keys(" \n");
        test.say(Said::Ready);
        test.keys("\u{1b}");
        assert!(test.is_stopped());
        // It asks for a code, and has the password.
        let mut test = Test::answered("x");
        test.asks(false);
        test.keys("12\u{1b}");
        assert!(test.is_stopped());
        assert_eq!(test.flow.dots(), 0);
        assert!(test.flow.prompt().is_none());
    }

    #[test]
    fn no_try_takes_longer_than_two_minutes() {
        let mut waits_for_the_user = Test::answered("x");
        waits_for_the_user.asks(true);
        for mut test in [Test::answered("x"), waits_for_the_user] {
            test.wait(119.9);
            assert!(!test.is_stopped());
            let due = test.now.boot + seconds(0.1);
            assert!(test.flow.due().is_some_and(|at| at <= due + seconds(0.001)));
            test.now.boot += seconds(0.2);
            test.now.awake += seconds(0.2);
            // It is there, but too late, and nobody has looked at the time since.
            assert_eq!(test.say(Said::Yes), Outcome::Locked);
            assert!(test.is_stopped());
            assert_eq!(test.flow.notice(), Some(Notice::Failed));
        }
    }

    // Mutation check: do not compare the clocks.
    #[test]
    fn a_yes_does_not_outlive_a_sleep() {
        for slept in [0.2, 3600.0] {
            let mut test = Test::answered("x");
            test.keys("ahead");
            test.now.boot += seconds(slept);
            assert_eq!(test.say(Said::Yes), Outcome::Locked);
            assert!(test.is_stopped());
            assert_eq!(test.flow.dots(), 0, "nor does what was typed");
            assert_eq!(test.flow.notice(), Some(Notice::TypeAgain));
            // The next one is not held against that.
            test.wait(5.0);
            test.keys("x\n");
            test.say(Said::Ready);
            test.asks(false);
            assert_eq!(test.say(Said::Yes), Outcome::Unlock);
        }
        let mut test = Test::answered("x");
        test.now.boot += seconds(0.05);
        assert_eq!(test.say(Said::Yes), Outcome::Unlock, "that was no sleep");
    }

    #[test]
    fn a_further_question_is_answered_by_what_is_typed_after_it() {
        for echo in [false, true] {
            let mut test = Test::answered("password");
            test.keys("ahead\n");
            test.asks(echo);
            assert_eq!(test.flow.prompt().map(|it| it.echo), Some(echo));
            assert_eq!((test.flow.dots(), test.fake.answers.len()), (0, 1));
            assert!(!test.flow.is_busy());
            test.keys("123\n");
            assert_eq!(test.fake.answers, ["password", "123"]);
            assert!(test.flow.prompt().is_none() && test.flow.is_busy());
            assert_eq!(test.say(Said::Yes), Outcome::Unlock);
        }
        // A question that is not hidden is none for the password.
        let mut test = Test::new();
        test.keys("password\n");
        test.say(Said::Ready);
        test.asks(true);
        assert!(test.fake.answers.is_empty());
        test.keys("name\n");
        test.asks(false);
        assert_eq!(test.fake.answers, ["name", "password"]);
    }

    /// PAM would count it as a wrong password.
    #[test]
    fn an_empty_field_is_never_an_answer() {
        let mut test = Test::new();
        test.keys(" ");
        test.key(Key::Backspace);
        test.keys("\n");
        assert_eq!(test.fake.started, 1);
        test.say(Said::Ready);
        test.asks(false);
        assert!(test.is_stopped() && test.fake.answers.is_empty());
        assert_eq!(test.flow.notice(), Some(Notice::TypeIt));
        assert_eq!(test.flow.wrong(), 0);
        // But some need none.
        test.keys("\n");
        test.say(Said::Ready);
        assert_eq!(test.say(Said::Yes), Outcome::Unlock);
    }

    /// With a reader that is asked first, nobody has to wait for it.
    #[test]
    fn a_password_that_is_typed_while_a_finger_is_waited_for_counts() {
        for (ahead, answers) in [("secret\n", &["secret"][..]), ("secr", &[])] {
            let mut test = Test::new();
            test.keys("\n\n");
            assert_eq!(test.say(Said::Ready), Outcome::Locked);
            test.keys(ahead);
            test.asks(false);
            assert_eq!(test.fake.answers, answers);
            assert_eq!(test.is_stopped(), answers.is_empty());
            if answers.is_empty() {
                assert_eq!(test.flow.dots(), 4, "they go on typing");
                assert_eq!(test.flow.notice(), None);
            }
        }
    }

    #[test]
    fn a_program_that_cannot_start_any_more_gives_up() {
        let mut test = Test::new();
        test.keys("x\n");
        assert_eq!(test.ends(), Outcome::Locked);
        test.keys("x\n");
        assert_eq!(test.ends(), Outcome::GiveUp);

        let mut test = Test::new();
        for _ in 0..3 {
            test.keys("x\n");
            assert_eq!(test.ends(), Outcome::Locked);
            test.keys("x\n");
            test.say(Said::Ready);
            assert_eq!(test.ends(), Outcome::Locked, "a module's crash");
        }
    }

    #[test]
    fn a_try_that_cannot_start_or_hear_is_told() {
        for (why, notice) in [
            (CannotAsk::Failed, Notice::Failed),
            (CannotAsk::Now, Notice::Failed),
            (CannotAsk::Stuck, Notice::Stuck),
        ] {
            let mut test = Test::new();
            test.fake.refuses = Some(why);
            test.keys("x\n");
            assert_eq!(test.flow.standing(), Outcome::Locked);
            test.keys("x\n");
            let is_over = test.flow.standing() == Outcome::GiveUp;
            assert_eq!(is_over, why == CannotAsk::Failed, "{why:?}");
            assert_eq!(test.flow.notice(), Some(notice));
            assert!(!test.flow.is_busy() && test.flow.given.is_empty());
        }
        let mut test = Test::new();
        test.fake.is_deaf = true;
        test.keys("x\n");
        test.say(Said::Ready);
        test.asks(false);
        assert_eq!(test.flow.notice(), Some(Notice::Failed));
        assert!(test.is_stopped());
    }

    /// Wherever a password may be, it is not there any more once it is over.
    #[test]
    fn nothing_is_left_of_a_password() {
        let endings: [fn(&mut Test); 6] = [
            |test| assert_eq!(test.ends(), Outcome::Locked),
            |test| test.wait(200.0),
            |test| test.now.boot += seconds(9.0),
            |test| test.keys("\u{1b}\u{1b}"),
            |test| test.asks(false),
            |test| test.keys("\n"),
        ];
        for (number, ending) in endings.into_iter().enumerate() {
            let mut test = Test::new();
            test.keys("one\n");
            test.say(Said::Ready);
            test.keys("two");
            ending(&mut test);
            test.wait(31.0);
            let left = [&test.flow.typed, &test.flow.given].map(Secret::is_empty);
            let is_given = number == 5;
            assert_eq!(left, [true, !is_given], "{number}");
        }
    }
}
