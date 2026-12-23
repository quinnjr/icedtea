//! The signals of whoever owns a name on a bus, and of nobody else.
//!
//! A match rule is no help there: it is for what is sent to all, while anyone may send a
//! signal to us alone. So the bus is asked once who the owner is, and tells of each new one
//! in the same stream as the signals. To ask for each signal would let whoever forges them
//! hold up the genuine ones.

use std::collections::VecDeque;
use std::future::Future;
use std::io::ErrorKind;
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, Instant};

use async_io::Timer;
use zbus::export::futures_core::Stream;
use zbus::message::Type;
use zbus::{Connection, MatchRule, Message, MessageStream, OwnedMatchRule};

use crate::bus::backoff;

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
/// How many signals are held at most until the bus has answered.
const HELD: usize = 4096;

/// The signals of the owner of a name, in the order they came in, on a connection that is
/// for them alone: they may wait there for as long as it takes without holding up an answer
/// to somebody else, and what the bus was told of them is gone with it.
pub struct Signals {
    messages: MessageStream,
    name: &'static str,
    rule: OwnedMatchRule,
    /// Empty if there is none.
    owner: String,
    /// What came before the bus had answered.
    held: VecDeque<Message>,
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
        let mut limit = limit.map_or_else(Timer::never, Timer::after);
        let owners = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BUS)?
            .interface(BUS)?
            .member("NameOwnerChanged")?
            .arg(0, name)?
            .build();
        let mut signals = Self {
            messages: MessageStream::from(&conn),
            name,
            rule: rule.to_owned().into(),
            owner: String::new(),
            held: VecDeque::new(),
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
            let Some(message) = signals.receive(&mut limit).await else {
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

    /// Hear of each until the bus is gone, but first `read` what they tell of, as some may
    /// have been missed. What it finds is older than what is heard after. While it says that
    /// it could not, it is tried again, with a growing delay, unless `hear` says that a signal
    /// told as much.
    pub async fn follow(
        mut self,
        mut read: impl FnMut() -> bool,
        mut hear: impl FnMut(&Message) -> bool,
    ) {
        let mut unread = Some((0, Instant::now()));
        loop {
            if let Some((failures, due)) = unread
                && due <= Instant::now()
            {
                let is_read = read();
                unread = (!is_read).then(|| (failures + 1, Instant::now() + backoff(failures)));
            }
            match self.next_until(unread.map(|(_, due)| due)).await {
                None => {}
                Some(None) => return,
                Some(Some(Ok(signal))) => {
                    if hear(&signal) {
                        unread = None;
                    }
                }
                Some(Some(Err(err))) => {
                    tracing::warn!(%err, name = self.name, "cannot make out a signal");
                }
            }
        }
    }

    /// The next one, or `None` once the bus is gone.
    pub async fn next(&mut self) -> Option<zbus::Result<Message>> {
        self.next_until(None).await.flatten()
    }

    /// [`Self::next`], or `None` at `due`, also if there is one signal of others after the
    /// other.
    async fn next_until(&mut self, due: Option<Instant>) -> Option<Option<zbus::Result<Message>>> {
        let mut limit = due.map_or_else(Timer::never, Timer::at);
        loop {
            if due.is_some_and(|due| due <= Instant::now()) {
                return None;
            }
            let message = match self.held.pop_front() {
                Some(message) => Ok(message),
                None => match self.receive(&mut limit).await? {
                    Some(message) => message,
                    None => return Some(None),
                },
            };
            let taken = message.and_then(|message| Ok(self.take(&message)?.then_some(message)));
            if let Some(signal) = taken.transpose() {
                return Some(Some(signal));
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

    /// Whether `message` is a signal to go by. If it tells of a new owner, that is the one
    /// from here on.
    fn take(&mut self, message: &Message) -> zbus::Result<bool> {
        if let Some((_, owner)) = self.change(message)? {
            self.owner = owner;
            return Ok(false);
        }
        let header = message.header();
        if header.message_type() != Type::Signal
            || is_of_bus(message)
            || !self.rule.matches(message)?
        {
            return Ok(false);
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
        Ok(is_genuine)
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

    /// What is missed is read first, and again until that works or a signal told as much. A
    /// signal of before that is heard after, and none twice.
    // Mutation checks: hear what is held first; do not read again, or go on all the same after
    // a signal that told; read once it has worked.
    #[test]
    fn what_was_missed_is_read_before_anything_is_heard() {
        // Whether it can be read, each time, and all that happens. An even number tells as
        // much as reading it.
        let cases: [(&'static [bool], &[u32], &str); 5] = [
            (&[true], &[1, 3], "read 1 3"),
            (&[true], &[2], "read 2"),
            (&[false, true], &[1, 3], "read 1 3 read"),
            (&[false], &[1, 2, 3], "read 1 2 3"),
            (&[true], &[], "read"),
        ];
        for (mut is_read, signals, expected) in cases {
            let (say, said) = mpsc::channel();
            let bus = Bus::with(move |conn| {
                let signals = zbus::block_on(Signals::subscribe(conn, NAME, rule(), Some(SOON)));
                let read = || {
                    let _ = say.send("read".to_string());
                    let (now, later) = is_read.split_first().expect("it is read too often");
                    is_read = later;
                    *now
                };
                let hear = |signal: &Message| {
                    let _ = say.send(number(signal).to_string());
                    number(signal).is_multiple_of(2)
                };
                zbus::block_on(signals.expect("subscribed").follow(read, hear));
            });
            let question = bus.subscribed();
            for number in signals {
                bus.signal(":1.1", *number);
            }
            bus.answer(&question, &":1.1");
            // Longer than it takes to read it again.
            std::thread::sleep(crate::bus::BACKOFF_MIN * 2);
            zbus::block_on(bus.conn.clone().close()).expect("hang up");
            assert_eq!(said.iter().collect::<Vec<_>>().join(" "), expected);
        }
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
            name: NAME,
            rule: MatchRule::builder().build().into(),
            owner: String::new(),
            held: VecDeque::new(),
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
