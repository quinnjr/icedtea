//! The signals of whoever owns a name on a bus, and of nobody else.
//!
//! A match rule is no help there: it is for what is sent to all, while anyone may send a
//! signal to us alone. So the bus is asked once who the owner is, and tells of each new one
//! in the same stream as the signals. To ask for each signal would let whoever forges them
//! hold up the genuine ones.

use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::task::Poll;

use async_io::Timer;
use zbus::export::futures_core::Stream;
use zbus::message::Type;
use zbus::{Connection, MatchRule, Message, MessageStream, OwnedMatchRule};

use crate::bus::backoff;

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
/// How many signals are kept at most while it is not known who the owner is: of one sender,
/// and of all. A user has fewer connections than it takes to fill the latter with what is
/// kept of logind's.
const KEPT_OF_ONE: usize = 64;
const KEPT: usize = 2048;

/// A signal, and whether it is known to be the owner's.
pub struct Signal {
    pub message: Message,
    pub is_genuine: bool,
}

/// The signals of the owner of a name, in the order they came in, on a connection that is
/// for them alone: they may wait there for as long as it takes without holding up an answer
/// to somebody else, and what the bus was told of them is gone with it.
pub struct Signals<F> {
    conn: Connection,
    messages: MessageStream,
    name: &'static str,
    rule: OwnedMatchRule,
    /// `None` as long as it is not known, and empty if there is none.
    owner: Option<String>,
    /// What the bus has not answered yet: whether we are subscribed, and who the owner is.
    subscribing: Vec<NonZeroU32>,
    asked: Vec<NonZeroU32>,
    /// How often it was asked for the owner, and when to do so again.
    tries: u32,
    again: Timer,
    /// What came while the owner was not known, and what of that turned out to be genuine.
    kept: VecDeque<Message>,
    genuine: VecDeque<Signal>,
    unsure: F,
    has_warned: bool,
}

/// Keep `message` until it is known whether it is genuine, in place of those of its sender
/// that `is_outdated` by it. If there are too many, the last ones count. Nobody can push out
/// what someone else sent.
pub fn keep(
    kept: &mut VecDeque<Message>,
    message: &Message,
    is_outdated: impl Fn(&Message) -> bool,
) {
    forget(kept, message, is_outdated);
    let is_theirs = |kept: &Message| is_same_sender(kept, message);
    if kept.iter().filter(|kept| is_theirs(kept)).count() == KEPT_OF_ONE {
        let first = kept.iter().position(is_theirs);
        first.and_then(|first| kept.remove(first));
    }
    if kept.len() == KEPT {
        kept.pop_front();
    }
    kept.push_back(message.clone());
}

/// Forget those of the sender of `message` that `is_outdated` by it.
pub fn forget(
    kept: &mut VecDeque<Message>,
    message: &Message,
    is_outdated: impl Fn(&Message) -> bool,
) {
    kept.retain(|kept| !(is_same_sender(kept, message) && is_outdated(kept)));
}

fn is_same_sender(one: &Message, other: &Message) -> bool {
    one.header().sender() == other.header().sender()
}

impl<F: FnMut(&mut VecDeque<Message>, &Message) -> bool> Signals<F> {
    /// Subscribe to what `rule` says, of the owner of `name`. As long as it is not known who
    /// that is, `unsure` may [`keep`] a signal with those before, and says whether to tell of
    /// it at once although it may not be genuine. `conn` must be used for nothing else.
    ///
    /// # Errors
    ///
    /// When the bus refuses, or does not answer in the time a call has on `conn`.
    pub async fn subscribe(
        conn: Connection,
        name: &'static str,
        rule: MatchRule<'_>,
        unsure: F,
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
            conn,
            name,
            rule: rule.to_owned().into(),
            owner: None,
            subscribing: Vec::new(),
            asked: Vec::new(),
            tries: 0,
            again: Timer::never(),
            kept: VecDeque::new(),
            genuine: VecDeque::new(),
            unsure,
            has_warned: false,
        };
        for rule in [owners, rule] {
            let serial = signals.call("AddMatch", &rule.to_string()).await?;
            signals.subscribing.push(serial);
        }
        signals.ask().await?;
        while !signals.subscribing.is_empty() {
            let Some(message) = receive(&mut signals.messages, &mut limit).await else {
                return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
            };
            let message =
                message.ok_or_else(|| zbus::Error::Failure("the bus is gone".to_string()))??;
            if let Some(told) = signals.take(message)? {
                signals.genuine.push_back(told);
            }
        }
        Ok(signals)
    }

    /// The next one, or `None` once the bus is gone.
    pub async fn next(&mut self) -> Option<zbus::Result<Signal>> {
        loop {
            if let Some(signal) = self.genuine.pop_front() {
                return Some(Ok(signal));
            }
            let taken = match receive(&mut self.messages, &mut self.again).await {
                Some(message) => message?.and_then(|message| self.take(message)),
                None => self.ask().await.map(|()| None),
            };
            if let Some(signal) = taken.transpose() {
                return Some(signal);
            }
        }
    }

    /// Ask who the owner is, and again later if there is no answer to that.
    async fn ask(&mut self) -> zbus::Result<()> {
        self.again = Timer::after(backoff(self.tries));
        self.tries += 1;
        let serial = self.call("GetNameOwner", self.name).await?;
        self.asked.push(serial);
        Ok(())
    }

    /// Ask the bus, without waiting for the answer.
    async fn call(&self, member: &str, arg: &str) -> zbus::Result<NonZeroU32> {
        let call = Message::method_call(BUS_PATH, member)?
            .destination(BUS)?
            .interface(BUS)?
            .build(&arg)?;
        self.conn.send(&call).await?;
        Ok(call.primary_header().serial_num())
    }

    /// Take in what came, and return it if it is a signal to go by.
    fn take(&mut self, message: Message) -> zbus::Result<Option<Signal>> {
        let header = message.header();
        // Only the bus can say that it is the bus.
        let is_bus = header.sender().is_some_and(|sender| *sender == BUS);
        match (header.message_type(), header.reply_serial()) {
            (Type::MethodReturn | Type::Error, Some(to)) if is_bus => {
                let is_error = header.message_type() == Type::Error;
                if self.subscribing.contains(&to) {
                    self.subscribing.retain(|serial| *serial != to);
                    if is_error {
                        return Err(message.clone().into());
                    }
                } else if self.asked.contains(&to) {
                    let has_none = header
                        .error_name()
                        .is_some_and(|error| *error == "org.freedesktop.DBus.Error.NameHasNoOwner");
                    if has_none {
                        self.learn("", String::new());
                    } else if !is_error {
                        let owner: String = message.body().deserialize()?;
                        self.learn(&owner, owner.clone());
                    }
                }
                return Ok(None);
            }
            (Type::Signal, _) if is_bus => {
                if header
                    .member()
                    .is_some_and(|member| *member == "NameOwnerChanged")
                {
                    let (name, old, new): (String, String, String) =
                        message.body().deserialize()?;
                    if name == self.name {
                        self.learn(&old, new);
                    }
                }
                return Ok(None);
            }
            (Type::Signal, _) => {}
            _ => return Ok(None),
        }
        if !self.rule.matches(&message)? {
            return Ok(None);
        }
        let sender = header.sender().map(|sender| sender.as_str());
        let signal = |is_genuine| Signal {
            message: message.clone(),
            is_genuine,
        };
        match &self.owner {
            None => Ok((self.unsure)(&mut self.kept, &message).then(|| signal(false))),
            Some(owner) if sender == Some(owner) => Ok(Some(signal(true))),
            Some(_) => {
                if !self.has_warned {
                    tracing::warn!(
                        ?sender,
                        name = self.name,
                        "ignoring signals of someone else"
                    );
                    self.has_warned = true;
                }
                Ok(None)
            }
        }
    }

    /// The owner was `until_now`, and from here on it is `owner`.
    fn learn(&mut self, until_now: &str, owner: String) {
        let is_genuine = |message: &Message| {
            let header = message.header();
            header.sender().is_some_and(|sender| *sender == until_now)
        };
        // There are none unless it was not known.
        let kept = self.kept.drain(..).filter(is_genuine);
        self.genuine.extend(kept.map(|message| Signal {
            message,
            is_genuine: true,
        }));
        self.owner = Some(owner);
        self.asked.clear();
        self.again = Timer::never();
    }
}

/// The next message, with `None` inside if there will be no more, or `None` at `timer`, no
/// matter how many are waiting.
async fn receive(
    messages: &mut MessageStream,
    timer: &mut Timer,
) -> Option<Option<zbus::Result<Message>>> {
    std::future::poll_fn(|cx| {
        if Pin::new(&mut *timer).poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Pin::new(&mut *messages).poll_next(cx).map(Some)
    })
    .await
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
        /// With someone who subscribed to it, and believes those over 100 of anyone. Of those
        /// from 50 on, the last one counts.
        fn new() -> Self {
            let (ours, theirs) = UnixStream::pair().expect("a pair");
            let (heard, hears) = mpsc::channel();
            std::thread::spawn(move || {
                let conn = Builder::async_io_unix_stream(theirs)
                    .p2p()
                    .method_timeout(SOON);
                let conn = zbus::block_on(conn.build()).expect("a client");
                let rule = MatchRule::builder().msg_type(Type::Signal);
                let rule = rule.interface(NAME).expect("a rule").build();
                let unsure = |kept: &mut VecDeque<Message>, message: &Message| {
                    let is_told = number(message) > 100;
                    if !is_told {
                        let is_one = number(message) >= 50;
                        keep(kept, message, |kept| is_one && number(kept) >= 50);
                    }
                    is_told
                };
                let signals = zbus::block_on(Signals::subscribe(conn, NAME, rule, unsure));
                let mut signals = match signals {
                    Ok(signals) => signals,
                    Err(err) => {
                        let _ = heard.send(Err(err));
                        return;
                    }
                };
                while let Some(signal) = zbus::block_on(signals.next()) {
                    if heard
                        .send(signal.map(|signal| number(&signal.message)))
                        .is_err()
                    {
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
        // Some if the first answer took long, but not one for each.
        let mut asked = 0;
        while let Ok(_question) = bus.received.recv_timeout(SOON) {
            asked += 1;
        }
        assert!(asked < 10, "it asked {asked} times again");
    }

    /// Nor do they push it out while the owner is not known.
    // Mutation checks: count those of all together, or outdate them; keep all of a kind.
    #[test]
    fn nobody_pushes_out_what_someone_else_sent() {
        let bus = Bus::new();
        let question = bus.subscribed();
        for number in [1, 50, 2, 51, 52] {
            bus.signal(":1.1", number);
        }
        for number in 0..5000 {
            bus.signal(":1.66", number % 60);
        }
        bus.answer(&question, &":1.1");
        bus.signal(":1.1", 3);
        let heard = [(); 4].map(|()| bus.next());
        assert_eq!(heard, [1, 2, 52, 3]);
    }

    #[test]
    fn only_so_many_are_kept() {
        let signal = |sender: usize, number: u32| {
            let signal = Message::signal("/", NAME, "Said").expect("a signal");
            let sender = format!(":1.{sender}");
            let signal = signal.sender(sender.as_str()).expect("a sender");
            signal.build(&(number,)).expect("a message")
        };
        let mut kept = VecDeque::new();
        for number in 0..100 {
            keep(&mut kept, &signal(1, number), |_| false);
        }
        assert_eq!(kept.len(), KEPT_OF_ONE);
        assert_eq!(number(&kept[0]), 100 - 64);
        for sender in 2..3000 {
            keep(&mut kept, &signal(sender, 0), |_| false);
        }
        assert_eq!(kept.len(), KEPT);
    }

    /// Those that wait do not keep it from asking again, or from giving up.
    // Mutation check: look at the time only when there is no message.
    #[test]
    fn it_is_time_even_if_there_are_messages() {
        let (ours, theirs) = UnixStream::pair().expect("a pair");
        let server = std::thread::spawn(move || {
            let guid = zbus::Guid::generate();
            let builder = Builder::async_io_unix_stream(ours).server(guid);
            zbus::block_on(builder.expect("a server").p2p().build()).expect("a bus")
        });
        let conn = Builder::async_io_unix_stream(theirs).p2p();
        let conn = zbus::block_on(conn.build()).expect("a client");
        let mut messages = MessageStream::from(&conn);
        let server = server.join().expect("a bus");
        for _ in 0..3 {
            let signal = Message::signal("/", NAME, "Said").expect("a signal");
            let signal = signal.build(&(1u32,)).expect("a message");
            zbus::block_on(server.send(&signal)).expect("send");
        }
        let mut receive = |mut timer| zbus::block_on(receive(&mut messages, &mut timer));
        assert!(receive(Timer::never()).is_some());
        std::thread::sleep(Duration::from_millis(200));
        assert!(receive(Timer::after(Duration::ZERO)).is_none());
        assert!(receive(Timer::never()).is_some(), "it is still there");
    }

    /// What the old one said before it went counts, and nothing of the new one before that.
    // Mutation check: judge what was kept by the new owner.
    #[test]
    fn the_owner_changes_between_signals() {
        for is_known in [true, false] {
            let bus = Bus::new();
            let question = bus.subscribed();
            if is_known {
                bus.answer(&question, &":1.1");
            }
            bus.signal(":1.1", 1);
            bus.signal(":1.2", 2);
            bus.owner(BUS, ":1.1", ":1.2");
            bus.signal(":1.1", 3);
            bus.signal(":1.2", 4);
            assert_eq!((bus.next(), bus.next()), (1, 4), "{is_known}");
        }
    }

    /// The bus says nothing, refuses, and then answers late, even if to the first question.
    // Mutation checks: ask only once; drop what comes meanwhile; go by the last question only.
    #[test]
    fn what_comes_before_the_owner_is_known_is_kept() {
        for answered in [0, 1] {
            let bus = Bus::new();
            let silent = bus.subscribed();
            bus.signal(":1.66", 1);
            bus.signal(":1.1", 2);
            bus.signal(":1.66", 101);
            assert_eq!(bus.next(), 101, "this one is believed of anyone");
            let refused = bus.call("GetNameOwner");
            bus.refuse(&refused, "LimitsExceeded");
            let last = bus.call("GetNameOwner");
            bus.signal(":1.1", 3);
            bus.answer([&silent, &last][answered], &":1.1");
            assert_eq!((bus.next(), bus.next()), (2, 3));
        }
    }

    // Mutation check: take that there is no owner for no answer.
    #[test]
    fn a_name_without_an_owner_gets_one_later() {
        let bus = Bus::new();
        let question = bus.subscribed();
        bus.refuse(&question, "NameHasNoOwner");
        bus.signal(":1.66", 101);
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
