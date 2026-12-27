//! The agent: whom BlueZ asks about the device that is being paired.
//!
//! It is registered only for the length of a pairing that the user began, and
//! it answers for that one device. It decides nothing: a question goes to the
//! user, and one without an answer is a no.
//!
//! We never ask to be the default agent, but BlueZ makes the first one there is
//! just that. So for that time it comes to us with any other device too: one that
//! begins to pair by itself, or one that is paired and wants to connect. Those are
//! turned down, which is what happens without an agent.
//!
//! A device that has no way to show or take a code (a mouse, most headsets) is
//! paired without a question if the user began it: BlueZ doesn't ask then, and the
//! user has already said which device. If the other side began it, BlueZ does ask,
//! by `RequestAuthorization`, and so it is one of those above.

use std::sync::{Arc, Mutex, PoisonError};

use async_channel::Sender;
use icedtea_contract::system::{PairingKind, SystemError};
use zbus::ObjectPath;
use zbus::message::Header;
use zbus::{DBusError, interface};

use crate::fail::{Fail, fail};
use crate::service::Secret;

pub const AGENT_PATH: &str = "/org/icedtea/System/PairingAgent";

/// The device whose turn it is, and who may ask about it: the BlueZ that was told
/// to pair it. (The bus's policy lets nobody else through either.)
#[derive(Clone, Default)]
pub struct Turn(Arc<Mutex<Option<(String, String)>>>);

impl Turn {
    pub fn begin(&self, device: &str, bluez: &str) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((device.to_owned(), bluez.to_owned()));
    }

    pub fn end(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn is(&self, device: &str, call: &Header<'_>) -> bool {
        self.during(device, call, || ()).is_some()
    }

    /// Do this if it is the device's turn, which does not end before that is done. So nothing
    /// is asked any more once it has ended, and the next pairing finds no question of this one.
    fn during<T>(&self, device: &str, call: &Header<'_>, work: impl FnOnce() -> T) -> Option<T> {
        let turn = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let sender = call.sender().map(|name| name.as_str());
        turn.as_ref()
            .is_some_and(|(of, bluez)| of == device && Some(bluez.as_str()) == sender)
            .then(work)
    }
}

/// One question. To drop it is to say no.
pub struct Question {
    pub kind: PairingKind,
    pub code: String,
    reply: Sender<String>,
}

impl Question {
    /// Pass on what the user said. A code that can't be one is an error, and a
    /// no to the device.
    pub fn answer(self, yes: bool, code: &Secret) -> Result<(), Fail> {
        if !yes {
            return Ok(());
        }
        let code = code.0.as_str();
        let good = match self.kind {
            PairingKind::EnterPin => (1..=16).contains(&code.len()),
            PairingKind::EnterPasskey => {
                (1..=6).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_digit())
            }
            _ => true,
        };
        if !good {
            return Err(fail(SystemError::BadPassphrase, "that can't be the code"));
        }
        let _ = self.reply.try_send(code.to_owned());
        Ok(())
    }
}

#[derive(Debug, DBusError)]
#[zbus(prefix = "org.bluez.Error")]
pub enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
}

pub struct Agent {
    turn: Turn,
    questions: Sender<Question>,
}

impl Agent {
    pub fn new(turn: Turn, questions: Sender<Question>) -> Self {
        Agent { turn, questions }
    }

    async fn ask(
        &self,
        device: &ObjectPath<'_>,
        call: &Header<'_>,
        kind: PairingKind,
        code: String,
    ) -> Result<String, AgentError> {
        let no = |why: &str| AgentError::Rejected(why.to_owned());
        let (reply, answer) = async_channel::bounded(1);
        let question = Question { kind, code, reply };
        let put = || self.questions.try_send(question);
        let Some(put) = self.turn.during(device, call, put) else {
            tracing::warn!("a Bluetooth device that nobody pairs asked for it");
            return Err(no("nobody pairs this device"));
        };
        if put.is_err() {
            return Err(no("too many questions"));
        }
        answer.recv().await.map_err(|_| no("the user said no"))
    }

    /// Show a code, which waits for nothing.
    fn show(
        &self,
        device: &ObjectPath<'_>,
        call: &Header<'_>,
        code: String,
    ) -> Result<(), AgentError> {
        let (reply, _) = async_channel::bounded(1);
        let question = Question {
            kind: PairingKind::Show,
            code,
            reply,
        };
        let put = || self.questions.try_send(question);
        match self.turn.during(device, call, put) {
            Some(_) => Ok(()),
            None => Err(AgentError::Rejected("nobody pairs this device".to_owned())),
        }
    }
}

#[interface(name = "org.bluez.Agent1")]
impl Agent {
    fn release(&self) {}

    /// BlueZ ends the question; the end of `Pair` tells the rest.
    fn cancel(&self) {}

    async fn request_pin_code(
        &self,
        device: ObjectPath<'_>,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<String, AgentError> {
        self.ask(&device, &call, PairingKind::EnterPin, String::new())
            .await
    }

    async fn request_passkey(
        &self,
        device: ObjectPath<'_>,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<u32, AgentError> {
        let code = self
            .ask(&device, &call, PairingKind::EnterPasskey, String::new())
            .await?;
        code.parse()
            .map_err(|_| AgentError::Rejected("that is not a number".to_owned()))
    }

    async fn request_confirmation(
        &self,
        device: ObjectPath<'_>,
        passkey: u32,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<(), AgentError> {
        let code = format!("{passkey:06}");
        self.ask(&device, &call, PairingKind::Compare, code).await?;
        Ok(())
    }

    async fn request_authorization(
        &self,
        device: ObjectPath<'_>,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<(), AgentError> {
        self.ask(&device, &call, PairingKind::Authorize, String::new())
            .await?;
        Ok(())
    }

    /// A service of the device that the user is pairing: that is what for.
    fn authorize_service(
        &self,
        device: ObjectPath<'_>,
        _uuid: &str,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<(), AgentError> {
        if self.turn.is(&device, &call) {
            Ok(())
        } else {
            Err(AgentError::Rejected("nobody pairs this device".to_owned()))
        }
    }

    fn display_pin_code(
        &self,
        device: ObjectPath<'_>,
        code: String,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<(), AgentError> {
        self.show(&device, &call, icedtea_contract::system::readable(&code))
    }

    /// Comes again with every key that is pressed on the device.
    fn display_passkey(
        &self,
        device: ObjectPath<'_>,
        passkey: u32,
        entered: u16,
        #[zbus(header)] call: Header<'_>,
    ) -> Result<(), AgentError> {
        if entered > 0 {
            return Ok(());
        }
        self.show(&device, &call, format!("{passkey:06}"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use zbus::message::Message;

    use super::*;

    const DEVICE: &str = "/org/bluez/hci0/dev_AA";
    const BLUEZ: &str = ":1.7";

    /// Mutation check: let go of the turn before the question is put.
    #[test]
    fn a_turn_does_not_end_while_a_question_is_put() {
        let call = Message::method_call(AGENT_PATH, "RequestConfirmation")
            .sender(BLUEZ)
            .build(&())
            .unwrap();
        let turn = Turn::default();
        assert!(turn.during(DEVICE, &call.header(), || ()).is_none());
        turn.begin(DEVICE, BLUEZ);
        let (tell, ended) = mpsc::channel();
        let ending = turn.clone();
        let put = || {
            let thread = std::thread::spawn(move || {
                ending.end();
                tell.send(()).unwrap();
            });
            assert!(ended.recv_timeout(Duration::from_millis(300)).is_err());
            thread
        };
        let thread = turn.during(DEVICE, &call.header(), put).unwrap();
        thread.join().unwrap();
        assert!(!turn.is(DEVICE, &call.header()), "and then it is over");
    }
}
