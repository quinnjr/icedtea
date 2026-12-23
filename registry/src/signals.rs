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

use async_io::Timer;
use zbus::export::futures_core::Stream;
use zbus::message::Type;
use zbus::{Connection, MatchRule, Message, MessageStream, OwnedMatchRule};

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
/// How many messages may come in at most before the bus has answered.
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
    /// is, if there is one. `conn` must be used for nothing else.
    ///
    /// # Errors
    ///
    /// When the bus refuses, or does not answer in the time a call has on `conn`, or too much
    /// comes in before it does.
    pub async fn subscribe(
        conn: Connection,
        name: &'static str,
        rule: MatchRule<'_>,
    ) -> zbus::Result<Self> {
        let owners = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BUS)?
            .interface(BUS)?
            .member("NameOwnerChanged")?
            .arg(0, name)?
            .build();
        let mut limit = conn
            .method_timeout()
            .map_or_else(Timer::never, Timer::after);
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
        let mut came = 0;
        while !asked.is_empty() {
            let message = signals.receive(&mut limit).await?;
            came += 1;
            if came > HELD {
                let why = "too much comes in before the bus answers";
                return Err(zbus::Error::Failure(why.to_string()));
            }
            let header = message.header();
            if header.message_type() == Type::Signal {
                signals.held.push_back(message.clone());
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

    /// The next one, or `None` once the bus is gone.
    pub async fn next(&mut self) -> Option<zbus::Result<Message>> {
        loop {
            let message = match self.held.pop_front() {
                Some(message) => Ok(message),
                None => {
                    let messages = &mut self.messages;
                    std::future::poll_fn(|cx| Pin::new(&mut *messages).poll_next(cx)).await?
                }
            };
            let taken = message.and_then(|message| Ok(self.take(&message)?.then_some(message)));
            if let Some(signal) = taken.transpose() {
                return Some(signal);
            }
        }
    }

    /// The next message, or an error at `limit`. One that is there already counts all the
    /// same: it may be us who were late.
    async fn receive(&mut self, limit: &mut Timer) -> zbus::Result<Message> {
        std::future::poll_fn(|cx| {
            if let Poll::Ready(message) = Pin::new(&mut self.messages).poll_next(cx) {
                let is_gone = || Err(zbus::Error::Failure("the bus is gone".to_string()));
                return Poll::Ready(message.unwrap_or_else(is_gone));
            }
            let late = Pin::new(&mut *limit).poll(cx);
            late.map(|_| Err(std::io::Error::from(ErrorKind::TimedOut).into()))
        })
        .await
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
    use std::time::Duration;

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
            let (ours, theirs) = UnixStream::pair().expect("a pair");
            let (heard, hears) = mpsc::channel();
            std::thread::spawn(move || {
                let conn = Builder::async_io_unix_stream(theirs)
                    .p2p()
                    .method_timeout(limit);
                let conn = zbus::block_on(conn.build()).expect("a client");
                let rule = MatchRule::builder().msg_type(Type::Signal);
                let rule = rule.interface(NAME).expect("a rule").build();
                let signals = zbus::block_on(Signals::subscribe(conn, NAME, rule));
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
            let guid = zbus::Guid::generate();
            let conn = Builder::async_io_unix_stream(ours)
                .server(guid)
                .expect("a server");
            let conn = zbus::block_on(conn.p2p().build()).expect("a bus");
            let calls = MessageIterator::from(&zbus::blocking::Connection::from(conn.clone()));
            let (receive, received) = mpsc::channel();
            std::thread::spawn(move || {
                for call in calls.map_while(Result::ok) {
                    let _ = receive.send(call);
                }
            });
            Self {
                conn,
                received,
                hears,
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

    /// Nobody can have it hold on to more and more.
    // Mutation check: do not count.
    #[test]
    fn only_so_much_is_held() {
        let bus = Bus::new();
        let _unanswered = bus.subscribed();
        for _ in 0..=HELD {
            bus.signal(":1.66", 1);
        }
        let heard = bus.hears.recv_timeout(SOON).expect("nothing came");
        assert!(!crate::bus::is_timeout(
            &heard.expect_err("it is subscribed")
        ));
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
        assert!(receive(Timer::never()).is_ok());
        std::thread::sleep(Duration::from_millis(200));
        assert!(receive(Timer::after(Duration::ZERO)).is_ok());
        let late = receive(Timer::after(Duration::ZERO)).expect_err("there is none");
        assert!(crate::bus::is_timeout(&late));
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
