//! The signals of whoever owns a name on a bus, and of nobody else.
//!
//! A match rule is no help there: it is for what is sent to all, while anyone may send a
//! signal to us alone. So the bus is asked once who the owner is, and tells of each new one
//! in the same stream as the signals. To ask for each signal would let whoever forges them
//! hold up the genuine ones.

use std::collections::VecDeque;
use std::future::Future;
use std::io::ErrorKind;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, Instant};

use async_io::Timer;
use zbus::export::futures_core::Stream;
use zbus::message::Type;
use zbus::{Connection, MatchRule, Message, MessageStream, OwnedMatchRule};

use crate::bus::{PATIENCE, backoff};

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
/// How many signals are held at most until the bus has answered.
const HELD: usize = 4096;

/// How long the bus may take to answer. What is there by then counts all the same, as it may
/// be us who were late, but there may be no end to it: only so much is looked at.
struct Limit {
    at: Option<Instant>,
    left: usize,
}

impl Limit {
    /// Whether to give up before the next message.
    fn is_over(&mut self, now: Instant) -> bool {
        if self.at.is_none_or(|at| now < at) {
            return false;
        }
        let is_over = self.left == 0;
        self.left = self.left.saturating_sub(1);
        is_over
    }
}

/// What [`Signals::follow`] hears of.
pub enum Heard<'a> {
    Signal(&'a Message),
    /// The answer to the question for the state.
    Answer(&'a Message),
}

enum News {
    Signal(Message),
    Answer(Message),
    /// Somebody else has the name from here on, or nobody.
    Owner,
}

/// Whether the state has to be asked for, as news of it may have been missed.
///
/// It has to until it is told, by the answer or by a signal. Whichever comes first is all it
/// takes: signals come in the order in which things happened, so the last one is right
/// whatever else was missed. The answer is not needed after that, nor is it taken: it may be
/// older, as not everyone sends signals and answers in one order.
#[derive(Debug)]
pub struct Gap {
    /// When to ask, or to ask again if there is no answer by then.
    due: Option<Instant>,
    is_open: bool,
    failures: u32,
}

impl Gap {
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self {
            due: Some(now),
            is_open: true,
            failures: 0,
        }
    }

    /// When to ask, if it is to be.
    #[must_use]
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    /// Whether the answer is still needed.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    /// Whoever was asked may never answer, so they are asked again after a while.
    pub fn asked(&mut self, now: Instant) {
        self.due = Some(now + PATIENCE + backoff(self.failures));
    }

    pub fn told(&mut self) {
        self.due = None;
        self.is_open = false;
    }

    /// There was an answer that does not tell.
    pub fn failed(&mut self, now: Instant) {
        self.due = Some(now + backoff(self.failures));
        self.failures += 1;
    }
}

/// The signals of the owner of a name, in the order they came in, on a connection that is
/// for them alone: they may wait there for as long as it takes without holding up an answer
/// to somebody else, and what the bus was told of them is gone with it.
pub struct Signals {
    conn: Connection,
    messages: MessageStream,
    name: &'static str,
    rule: OwnedMatchRule,
    /// Empty if there is none.
    owner: String,
    /// What came before the bus had answered.
    held: VecDeque<Message>,
    /// The questions of which any may still be answered.
    asked: Vec<NonZeroU32>,
    has_warned: bool,
}

impl Signals {
    /// Subscribe to what `rule` says, of the owner of `name`. The bus has then said who that
    /// is, if there is one. `conn` must be used for nothing else. What was sent before is
    /// missed, and so is what comes in until then if it is too much (see [`Self::follow`]).
    ///
    /// # Errors
    ///
    /// When the bus refuses, or does not answer in `limit`, if there is one.
    pub async fn subscribe(
        conn: Connection,
        name: &'static str,
        rule: MatchRule<'_>,
        limit: Option<Duration>,
    ) -> zbus::Result<Self> {
        let mut limit = Limit {
            at: limit.map(|limit| Instant::now() + limit),
            left: HELD,
        };
        let mut timer = limit.at.map_or_else(Timer::never, Timer::at);
        let owners = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BUS)?
            .interface(BUS)?
            .member("NameOwnerChanged")?
            .arg(0, name)?
            .build();
        let mut signals = Self {
            messages: MessageStream::from(&conn),
            conn: conn.clone(),
            name,
            rule: rule.to_owned().into(),
            owner: String::new(),
            held: VecDeque::new(),
            asked: Vec::new(),
            has_warned: false,
        };
        let mut asked = Vec::new();
        // The owner last, so that the bus tells of each change from its answer on.
        for (member, arg) in [
            ("AddMatch", owners.to_string()),
            ("AddMatch", rule.to_string()),
            ("GetNameOwner", name.to_string()),
        ] {
            let call = Message::method_call(BUS_PATH, member)?
                .destination(BUS)?
                .interface(BUS)?
                .build(&arg)?;
            conn.send(&call).await?;
            asked.push((call.primary_header().serial_num(), member));
        }
        while !asked.is_empty() {
            let received = match limit.is_over(Instant::now()) {
                true => None,
                false => signals.receive(&mut timer).await,
            };
            let Some(message) = received else {
                return Err(std::io::Error::from(ErrorKind::TimedOut).into());
            };
            let is_gone = || Err(zbus::Error::Failure("the bus is gone".to_string()));
            let message = message.unwrap_or_else(is_gone)?;
            let header = message.header();
            if header.message_type() == Type::Signal {
                signals.hold(&message)?;
                continue;
            }
            let to = header.reply_serial();
            let answered = asked.iter().position(|(serial, _)| Some(*serial) == to);
            let (Some(answered), true) = (answered, is_of_bus(&message)) else {
                continue;
            };
            let (_, member) = asked.remove(answered);
            let has_none = header
                .error_name()
                .is_some_and(|error| *error == "org.freedesktop.DBus.Error.NameHasNoOwner");
            if header.message_type() == Type::Error && !has_none {
                return Err(message.clone().into());
            }
            if member == "GetNameOwner" && !has_none {
                signals.owner = message.body().deserialize()?;
            }
        }
        // It is the owner of before the first change that what was held begins with.
        for message in &signals.held {
            if let Some((until_now, _)) = signals.change(message)? {
                signals.owner = until_now;
                break;
            }
        }
        Ok(signals)
    }

    /// Hear of each until the bus is gone. News of the state may have been missed before, and
    /// when the name gets another owner. So its owner is asked for it with the message that
    /// `ask` makes for them, in the same stream, and again with a growing delay if that does
    /// not tell, or they do not answer, until `hear` says that something told (see [`Gap`]).
    pub async fn follow(
        mut self,
        ask: impl Fn(&str) -> zbus::Result<Message>,
        mut hear: impl FnMut(Heard<'_>) -> bool,
    ) {
        let mut gap = Gap::new(Instant::now());
        loop {
            // What is held was sent before, and there may be nobody to ask.
            let can_ask = self.held.is_empty() && !self.owner.is_empty();
            let due = gap.due().filter(|_| can_ask);
            if due.is_some_and(|due| due <= Instant::now()) {
                if !self.asked.is_empty() {
                    tracing::warn!(
                        name = self.name,
                        "no answer to how things are; asking again"
                    );
                }
                match self.ask(&ask).await {
                    Ok(()) => gap.asked(Instant::now()),
                    Err(err) => {
                        tracing::warn!(%err, name = self.name, "cannot ask how things are");
                        gap.failed(Instant::now());
                    }
                }
                continue;
            }
            match self.next_until(due).await {
                None => {}
                Some(None) => return,
                Some(Some(Ok(News::Owner))) => {
                    self.asked.clear();
                    gap = Gap::new(Instant::now());
                }
                Some(Some(Ok(News::Signal(signal)))) => {
                    if hear(Heard::Signal(&signal)) {
                        self.asked.clear();
                        gap.told();
                    }
                }
                Some(Some(Ok(News::Answer(answer)))) => {
                    let is_answer = answer.message_type() == Type::MethodReturn;
                    if is_answer && hear(Heard::Answer(&answer)) {
                        self.asked.clear();
                        gap.told();
                    } else {
                        tracing::warn!(?answer, name = self.name, "not told how things are");
                        gap.failed(Instant::now());
                    }
                }
                Some(Some(Err(err))) => {
                    tracing::warn!(%err, name = self.name, "cannot make out a signal");
                }
            }
        }
    }

    async fn ask(&mut self, ask: impl Fn(&str) -> zbus::Result<Message>) -> zbus::Result<()> {
        let question = ask(&self.owner)?;
        self.conn.send(&question).await?;
        self.asked.push(question.primary_header().serial_num());
        Ok(())
    }

    /// The next one, or `None` once the bus is gone.
    pub async fn next(&mut self) -> Option<zbus::Result<Message>> {
        loop {
            let Some(news) = self.next_until(None).await else {
                continue;
            };
            match news? {
                Ok(News::Signal(signal)) => return Some(Ok(signal)),
                Ok(News::Owner | News::Answer(_)) => {}
                Err(err) => return Some(Err(err)),
            }
        }
    }

    /// The next news, or `None` at `due`, also if there is one signal of others after the
    /// other, or once nothing is held any more.
    async fn next_until(&mut self, due: Option<Instant>) -> Option<Option<zbus::Result<News>>> {
        let mut limit = due.map_or_else(Timer::never, Timer::at);
        loop {
            if due.is_some_and(|due| due <= Instant::now()) {
                return None;
            }
            if let Some(message) = self.held.pop_front() {
                match self.take(message).transpose() {
                    None if self.held.is_empty() => return None,
                    None => continue,
                    news => return Some(news),
                }
            }
            let Some(message) = self.receive(&mut limit).await? else {
                return Some(None);
            };
            if let Some(news) = message.and_then(|message| self.take(message)).transpose() {
                return Some(Some(news));
            }
        }
    }

    /// The next message, or `None` at `limit`. One that is there already counts all the
    /// same: it may be us who were late.
    async fn receive(&mut self, limit: &mut Timer) -> Option<Option<zbus::Result<Message>>> {
        std::future::poll_fn(|cx| {
            if let Poll::Ready(message) = Pin::new(&mut self.messages).poll_next(cx) {
                return Poll::Ready(Some(message));
            }
            Pin::new(&mut *limit).poll(cx).map(|_| None)
        })
        .await
    }

    /// Keep this signal until it is known who the owner is, if it may matter then. If there
    /// are too many they are dropped, and any news of the owner with them: the bus answers
    /// after it, and what is left begins with the owner of then.
    fn hold(&mut self, message: &Message) -> zbus::Result<()> {
        if self.change(message)?.is_none() && !self.rule.matches(message)? {
            return Ok(());
        }
        if self.held.len() >= HELD {
            tracing::warn!(name = self.name, "too many signals at once; dropping them");
            self.held.clear();
        }
        self.held.push_back(message.clone());
        Ok(())
    }

    /// What `message` tells, if it is one to go by. If that is of a new owner, that is the
    /// one from here on.
    fn take(&mut self, message: Message) -> zbus::Result<Option<News>> {
        if let Some((_, owner)) = self.change(&message)? {
            self.owner = owner;
            return Ok(Some(News::Owner));
        }
        let header = message.header();
        if header.message_type() != Type::Signal {
            let to = header.reply_serial();
            let asked = self.asked.iter().position(|asked| Some(*asked) == to);
            let is_answer = asked.is_some();
            if let Some(asked) = asked {
                self.asked.remove(asked);
            }
            // The bus lets nobody but the one who was asked answer, or does so itself.
            return Ok(is_answer.then(|| News::Answer(message.clone())));
        }
        if is_of_bus(&message) || !self.rule.matches(&message)? {
            return Ok(None);
        }
        let sender = header.sender();
        let is_genuine = sender.is_some_and(|sender| *sender == self.owner.as_str());
        if !is_genuine && !self.has_warned {
            tracing::warn!(
                ?sender,
                name = self.name,
                "ignoring signals of someone else"
            );
            self.has_warned = true;
        }
        Ok(is_genuine.then(|| News::Signal(message.clone())))
    }

    /// The owner before and after, if that is what `message` tells of.
    fn change(&self, message: &Message) -> zbus::Result<Option<(String, String)>> {
        let header = message.header();
        let is_change = header.message_type() == Type::Signal
            && is_of_bus(message)
            && header
                .member()
                .is_some_and(|member| *member == "NameOwnerChanged");
        if !is_change {
            return Ok(None);
        }
        let (name, old, new): (String, String, String) = message.body().deserialize()?;
        Ok((name == self.name).then_some((old, new)))
    }
}

/// Only the bus can say that it is the bus.
fn is_of_bus(message: &Message) -> bool {
    let header = message.header();
    header.sender().is_some_and(|sender| *sender == BUS)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    use zbus::blocking::MessageIterator;
    use zbus::connection::Builder;

    use super::*;

    const NAME: &str = "org.icedtea.Test";
    const SOON: Duration = Duration::from_secs(10);

    /// The bus, which says only what a test has it say.
    struct Bus {
        conn: Connection,
        received: mpsc::Receiver<Message>,
        hears: mpsc::Receiver<zbus::Result<u32>>,
    }

    impl Bus {
        /// With someone who subscribes to it, and gives it `limit` for that.
        fn new() -> Self {
            Self::with_limit(SOON)
        }

        fn with_limit(limit: Duration) -> Self {
            let (heard, hears) = mpsc::channel();
            let mut bus = Self::with(move |conn| {
                let signals = zbus::block_on(Signals::subscribe(conn, NAME, rule(), Some(limit)));
                let mut signals = match signals {
                    Ok(signals) => signals,
                    Err(err) => {
                        let _ = heard.send(Err(err));
                        return;
                    }
                };
                while let Some(signal) = zbus::block_on(signals.next()) {
                    if heard.send(signal.map(|signal| number(&signal))).is_err() {
                        return;
                    }
                }
            });
            bus.hears = hears;
            bus
        }

        /// With someone who does this.
        fn with(client: impl FnOnce(Connection) + Send + 'static) -> Self {
            let (ours, theirs) = UnixStream::pair().expect("a pair");
            let (listen, listens) = mpsc::channel();
            std::thread::spawn(move || {
                let conn = Builder::async_io_unix_stream(theirs).p2p();
                let conn = zbus::block_on(conn.build()).expect("a client");
                // Or its first call may go unheard.
                let _ = listens.recv();
                client(conn);
            });
            let guid = zbus::Guid::generate();
            let conn = Builder::async_io_unix_stream(ours)
                .server(guid)
                .expect("a server");
            let conn = zbus::block_on(conn.p2p().build()).expect("a bus");
            let calls = MessageIterator::from(&zbus::blocking::Connection::from(conn.clone()));
            let _ = listen.send(());
            let (receive, received) = mpsc::channel();
            std::thread::spawn(move || {
                for call in calls.map_while(Result::ok) {
                    let _ = receive.send(call);
                }
            });
            Self {
                conn,
                received,
                hears: mpsc::channel().1,
            }
        }

        fn call(&self, member: &str) -> Message {
            let call = self.received.recv_timeout(SOON).expect("a call");
            assert_eq!(call.header().member().expect("a member").as_str(), member);
            call
        }

        /// Have it subscribe, and return its question for the owner.
        fn subscribed(&self) -> Message {
            for _ in 0..2 {
                let call = self.call("AddMatch");
                self.answer(&call, &());
            }
            self.call("GetNameOwner")
        }

        fn send(&self, message: zbus::Result<Message>) {
            let message = message.expect("a message");
            zbus::block_on(self.conn.send(&message)).expect("send");
        }

        fn answer(
            &self,
            call: &Message,
            body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
        ) {
            let reply = Message::method_return(&call.header()).expect("a reply");
            self.send(reply.sender(BUS).expect("a sender").build(body));
        }

        fn refuse(&self, call: &Message, error: &str) {
            let error = format!("org.freedesktop.DBus.Error.{error}");
            let reply = Message::error(&call.header(), error).expect("an error");
            self.send(reply.sender(BUS).expect("a sender").build(&("no",)));
        }

        fn signal(&self, sender: &str, number: u32) {
            let signal = Message::signal("/", NAME, "Said").expect("a signal");
            self.send(signal.sender(sender).expect("a sender").build(&(number,)));
        }

        fn owner(&self, sender: &str, old: &str, new: &str) {
            let signal = Message::signal(BUS_PATH, BUS, "NameOwnerChanged").expect("a signal");
            let signal = signal.sender(sender).expect("a sender");
            self.send(signal.build(&(NAME, old, new)));
        }

        fn next(&self) -> u32 {
            let heard = self.hears.recv_timeout(SOON);
            heard.expect("nothing came").expect("an error came")
        }
    }

    fn rule() -> MatchRule<'static> {
        let rule = MatchRule::builder().msg_type(Type::Signal);
        rule.interface(NAME).expect("a rule").build()
    }

    fn number(message: &Message) -> u32 {
        message.body().deserialize().expect("a number")
    }

    // Mutation check: take the signals of anyone.
    #[test]
    fn only_the_owner_is_heard() {
        let bus = Bus::new();
        let question = bus.subscribed();
        bus.answer(&question, &":1.1");
        bus.signal(":1.66", 1);
        bus.signal(":1.1", 2);
        bus.owner(":1.66", ":1.1", ":1.66");
        bus.signal(":1.66", 3);
        bus.signal(":1.1", 4);
        assert_eq!((bus.next(), bus.next()), (2, 4));
    }

    /// They cost it no question either, for whose answer there would be no room.
    // Mutation check: ask for the owner again when it is someone else.
    #[test]
    fn a_flood_of_forged_ones_does_not_hold_up_a_genuine_one() {
        let mut bus = Bus::new();
        let question = bus.subscribed();
        bus.answer(&question, &":1.1");
        for _ in 0..5000 {
            bus.signal(":1.66", 1);
        }
        bus.signal(":1.1", 2);
        assert_eq!(bus.next(), 2);
        bus.owner(BUS, ":1.1", "");
        bus.owner(BUS, "", ":1.2");
        bus.signal(":1.2", 3);
        assert_eq!(bus.next(), 3);
        // It hangs up when nobody hears of the next one.
        bus.hears = mpsc::channel().1;
        bus.signal(":1.2", 4);
        let more = bus.received.recv_timeout(SOON);
        assert_eq!(more.err(), Some(mpsc::RecvTimeoutError::Disconnected));
    }

    /// What the old one said before it went counts, and nothing of the new one before that.
    /// The answer may come before all of it, after, or in between.
    // Mutation checks: judge what was held by the answer; drop what is held.
    #[test]
    fn the_owner_changes_between_signals() {
        for answered in 0..3 {
            let bus = Bus::new();
            let question = bus.subscribed();
            let answer = |at, owner: &str| {
                if at == answered {
                    bus.answer(&question, &owner);
                }
            };
            answer(0, ":1.1");
            bus.signal(":1.66", 0);
            bus.signal(":1.1", 1);
            bus.signal(":1.2", 2);
            bus.owner(BUS, ":1.1", ":1.2");
            answer(1, ":1.2");
            bus.signal(":1.1", 3);
            bus.signal(":1.2", 4);
            bus.owner(BUS, ":1.2", ":1.3");
            bus.signal(":1.2", 5);
            bus.signal(":1.3", 6);
            answer(2, ":1.3");
            let heard = [(); 3].map(|()| bus.next());
            assert_eq!(heard, [1, 4, 6], "{answered}");
        }
    }

    /// Nor is it subscribed if the bus does not say who the owner is, or too late.
    // Mutation checks: do without the answer; take a refusal for one.
    #[test]
    fn without_an_owner_or_the_word_that_there_is_none_it_fails() {
        for is_refused in [true, false] {
            // Time enough for the rules on a busy machine.
            let limit = if is_refused { SOON } else { SOON / 4 };
            let bus = Bus::with_limit(limit);
            let question = bus.subscribed();
            bus.signal(":1.1", 1);
            if is_refused {
                bus.refuse(&question, "LimitsExceeded");
            }
            let heard = bus.hears.recv_timeout(SOON).expect("nothing came");
            let err = heard.expect_err("it is subscribed");
            assert_eq!(crate::bus::is_timeout(&err), !is_refused, "{err}");
            let more = bus.received.recv_timeout(SOON);
            assert_eq!(more.err(), Some(mpsc::RecvTimeoutError::Disconnected));
        }
    }

    /// Nobody can have it hold on to more and more, or give up, or forget who the owner is.
    // Mutation checks: do not count; hold what is not asked for.
    #[test]
    fn only_so_much_is_held() {
        let bus = Bus::new();
        let question = bus.subscribed();
        bus.signal(":1.1", 1);
        for _ in 0..=HELD {
            let other = Message::signal("/", "org.icedtea.Other", "Said").expect("a signal");
            bus.send(other.sender(":1.66").expect("a sender").build(&(0u32,)));
        }
        bus.signal(":1.1", 2);
        bus.owner(BUS, ":1.1", ":1.2");
        bus.answer(&question, &":1.2");
        assert_eq!((bus.next(), bus.next()), (1, 2));

        let bus = Bus::new();
        let question = bus.subscribed();
        bus.signal(":1.1", 1);
        bus.owner(BUS, ":1.1", ":1.2");
        for _ in 0..HELD {
            bus.signal(":1.66", 1);
        }
        bus.signal(":1.1", 2);
        bus.signal(":1.2", 3);
        bus.answer(&question, &":1.2");
        assert_eq!(bus.next(), 3);
    }

    /// The state is asked for unless a signal tells it first, and again until something does.
    /// Each signal is heard, in the order they came in. An even number tells the state.
    // Mutation checks: ask before what is held is heard, or not if none of it is; take the answer after a signal that
    // told; do not ask again, or once it was told; do not ask the new owner, or take the
    // answer of the old one.
    #[test]
    fn what_was_missed_is_asked_for() {
        /// What comes in, in this order. `Ask` waits for the question.
        #[derive(Clone, Copy)]
        enum Now {
            Signal(u32),
            Ask,
            Answer(u32),
            Refuse,
            Owner(&'static str),
        }
        use Now::{Answer, Ask, Owner, Refuse, Signal};
        type Case = (
            &'static [u32],
            &'static [Now],
            &'static [&'static str],
            bool,
        );
        /// Is held, but nobody hears it.
        const STRANGER: u32 = 66;
        // What is held, what comes after, what is heard, and whether it asks once more.
        let cases: [Case; 13] = [
            (&[STRANGER], &[Ask, Answer(2)], &["=2"], false),
            (&[], &[Ask, Answer(2)], &["=2"], false),
            (&[1], &[Ask, Answer(2)], &["1", "=2"], false),
            (&[1, 2, 3], &[], &["1", "2", "3"], false),
            (&[], &[Ask, Signal(1), Answer(4)], &["1", "=4"], false),
            // It is not known which of them is older, but the signals are in order.
            (&[], &[Ask, Signal(2), Answer(4)], &["2"], false),
            (&[], &[Ask, Answer(4), Signal(2)], &["=4", "2"], false),
            // No answer.
            (&[], &[Ask, Refuse, Ask, Answer(2)], &["=2"], false),
            (&[], &[Ask, Answer(1)], &["=1"], true),
            (&[], &[Ask, Refuse, Signal(2)], &["2"], false),
            // Who was asked is gone, before or after they answered.
            (
                &[],
                &[Ask, Owner(":1.2"), Answer(2), Ask, Answer(4)],
                &["=4"],
                false,
            ),
            (
                &[],
                &[Ask, Owner(""), Answer(2), Owner(":1.2"), Ask, Answer(4)],
                &["=4"],
                false,
            ),
            (
                &[2],
                &[Owner(""), Owner(":1.2"), Ask, Answer(4)],
                &["2", "=4"],
                false,
            ),
        ];
        for (i, (held, happens, expected, asks_more)) in cases.into_iter().enumerate() {
            let (say, said) = mpsc::channel();
            let bus = Bus::with(move |conn| {
                let signals = zbus::block_on(Signals::subscribe(conn, NAME, rule(), Some(SOON)));
                let ask = |owner: &str| {
                    let question = Message::method_call("/", "Tell")?;
                    question.destination(owner.to_string())?.build(&())
                };
                let hear = |heard: Heard<'_>| {
                    let (mark, message) = match heard {
                        Heard::Signal(message) => ("", message),
                        Heard::Answer(message) => ("=", message),
                    };
                    let _ = say.send(format!("{mark}{}", number(message)));
                    number(message).is_multiple_of(2)
                };
                zbus::block_on(signals.expect("subscribed").follow(ask, hear));
            });
            let question = bus.subscribed();
            for number in held {
                let sender = if *number == STRANGER { ":1.66" } else { ":1.1" };
                bus.signal(sender, *number);
            }
            bus.answer(&question, &":1.1");
            let mut owner = ":1.1";
            let mut asked = None;
            for now in happens {
                match *now {
                    Signal(number) => bus.signal(owner, number),
                    Ask => {
                        let question = bus.call("Tell");
                        let header = question.header();
                        assert_eq!(header.destination().expect("one").as_str(), owner, "{i}");
                        drop(header);
                        asked = Some(question);
                    }
                    Answer(number) => {
                        let question = asked.as_ref().expect("a question");
                        bus.answer(question, &(number,));
                    }
                    Refuse => bus.refuse(asked.as_ref().expect("a question"), "NoReply"),
                    Owner(new) => {
                        bus.owner(BUS, owner, new);
                        owner = new;
                    }
                }
            }
            let asks_again = bus
                .received
                .recv_timeout(crate::bus::BACKOFF_MIN * 2)
                .is_ok();
            assert_eq!(asks_again, asks_more, "{i}");
            zbus::block_on(bus.conn.clone().close()).expect("hang up");
            assert_eq!(said.iter().collect::<Vec<_>>(), expected, "{i}");
        }
    }

    /// Whoever never answers is asked again, and may answer either question after all.
    // Mutation checks: do not ask again; take the answer to the last question only.
    #[test]
    fn who_does_not_answer_is_asked_again() {
        for answers in [0, 1] {
            let (say, said) = mpsc::channel();
            let bus = Bus::with(move |conn| {
                let signals = zbus::block_on(Signals::subscribe(conn, NAME, rule(), Some(SOON)));
                let ask = |_: &str| Message::method_call("/", "Tell")?.build(&());
                let hear = |heard: Heard<'_>| {
                    let (Heard::Signal(message) | Heard::Answer(message)) = heard;
                    let _ = say.send(number(message));
                    true
                };
                zbus::block_on(signals.expect("subscribed").follow(ask, hear));
            });
            let question = bus.subscribed();
            bus.answer(&question, &":1.1");
            let first = bus.call("Tell");
            let asked = Instant::now();
            let second = bus.received.recv_timeout(PATIENCE * 2).expect("a call");
            assert!(asked.elapsed() >= PATIENCE, "{:?}", asked.elapsed());
            bus.answer([&first, &second][answers], &(7u32,));
            assert_eq!(said.recv_timeout(SOON), Ok(7), "{answers}");
            // It is told, so the other answer is of no use any more.
            bus.answer([&second, &first][answers], &(8u32,));
            let more = said.recv_timeout(Duration::from_millis(300));
            assert_eq!(more, Err(mpsc::RecvTimeoutError::Timeout), "{answers}");
        }
    }

    /// It gives up also while there is one message after the other.
    // Mutation check: never do; do so at once.
    #[test]
    fn there_is_an_end_to_what_is_looked_at() {
        let now = Instant::now();
        let mut limit = Limit {
            at: Some(now + SOON),
            left: 2,
        };
        let mut are_over = |at| [(); 4].map(|()| limit.is_over(at));
        assert_eq!(are_over(now), [false; 4]);
        assert_eq!(are_over(now + SOON), [false, false, true, true]);
        let mut none = Limit { at: None, left: 0 };
        assert!(!none.is_over(now + SOON));
    }

    /// Nor do they keep it from reading again what it could not.
    // Mutation check: look at the time only once there is no message.
    #[test]
    fn a_flood_does_not_keep_it_from_reading_again() {
        let (say, said) = mpsc::channel();
        let bus = Bus::with(move |conn| {
            let signals = zbus::block_on(Signals::subscribe(conn, NAME, rule(), Some(SOON)));
            let mut signals = signals.expect("subscribed");
            // What is there already is as much of a flood as it takes.
            std::thread::sleep(Duration::from_millis(500));
            let due = Some(Instant::now());
            let _ = say.send(zbus::block_on(signals.next_until(due)).is_none());
        });
        let question = bus.subscribed();
        bus.answer(&question, &":1.1");
        bus.signal(":1.1", 1);
        assert!(said.recv_timeout(SOON).expect("nothing came"));
    }

    /// What is there already is no less there for us having been late to look.
    // Mutation check: look at the time first.
    #[test]
    fn an_answer_that_waits_is_not_too_late() {
        let (ours, theirs) = UnixStream::pair().expect("a pair");
        let server = std::thread::spawn(move || {
            let guid = zbus::Guid::generate();
            let builder = Builder::async_io_unix_stream(ours).server(guid);
            zbus::block_on(builder.expect("a server").p2p().build()).expect("a bus")
        });
        let conn = Builder::async_io_unix_stream(theirs).p2p();
        let conn = zbus::block_on(conn.build()).expect("a client");
        let mut signals = Signals {
            messages: MessageStream::from(&conn),
            conn: conn.clone(),
            name: NAME,
            rule: MatchRule::builder().build().into(),
            owner: String::new(),
            held: VecDeque::new(),
            asked: Vec::new(),
            has_warned: false,
        };
        let server = server.join().expect("a bus");
        for number in [1u32, 2] {
            let signal = Message::signal("/", NAME, "Said").expect("a signal");
            let signal = signal.build(&(number,)).expect("a message");
            zbus::block_on(server.send(&signal)).expect("send");
        }
        let mut receive = |mut limit| zbus::block_on(signals.receive(&mut limit));
        assert!(receive(Timer::never()).is_some());
        std::thread::sleep(Duration::from_millis(200));
        assert!(receive(Timer::after(Duration::ZERO)).is_some());
        assert!(receive(Timer::after(Duration::ZERO)).is_none());
    }

    // Mutation check: take that there is no owner for no answer.
    #[test]
    fn a_name_without_an_owner_gets_one_later() {
        let bus = Bus::new();
        let question = bus.subscribed();
        bus.refuse(&question, "NameHasNoOwner");
        bus.signal(":1.66", 2);
        bus.owner(BUS, "", ":1.1");
        bus.signal(":1.1", 1);
        assert_eq!(bus.next(), 1);
    }

    // Mutation check: do not look whether it was refused.
    #[test]
    fn not_to_be_let_subscribe_is_an_error() {
        let bus = Bus::new();
        let refused = bus.call("AddMatch");
        // All else goes well.
        let call = bus.call("AddMatch");
        bus.answer(&call, &());
        let question = bus.call("GetNameOwner");
        bus.answer(&question, &":1.1");
        bus.signal(":1.1", 1);
        // It hangs up after this.
        bus.refuse(&refused, "LimitsExceeded");
        assert!(bus.hears.recv_timeout(SOON).expect("nothing came").is_err());
        // The rule that it did get goes with the connection.
        let more = bus.received.recv_timeout(SOON);
        assert_eq!(more.err(), Some(mpsc::RecvTimeoutError::Disconnected));
    }

    /// Not even while they come in before it is subscribed.
    // Mutation check: wait for the answer without reading on.
    #[test]
    fn a_flood_does_not_keep_it_from_subscribing() {
        let bus = Bus::new();
        for _ in 0..1000 {
            bus.signal(":1.66", 1);
        }
        let question = bus.subscribed();
        bus.answer(&question, &":1.1");
        bus.signal(":1.1", 2);
        assert_eq!(bus.next(), 2);
    }
}
