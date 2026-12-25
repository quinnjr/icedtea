//! Hears what the settings portal, or a backend of it, tells everyone.

use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use icedtea_bus::{Connection, MessageIterator};
use zbus::{OwnedVariant, Variant};

/// Each setting that whoever has `name` says has changed, from now on: namespace, key and value.
pub struct Told(Receiver<zbus::Message>);

impl Told {
    pub fn by(client: &Connection, name: &'static str, interface: &'static str) -> Told {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(name)
            .interface(interface)
            .member("SettingChanged")
            .build()
            .expect("a rule");
        let signals = MessageIterator::for_match_rule(rule, client, None).expect("a match");
        let (tx, told) = mpsc::channel();
        std::thread::spawn(move || {
            for signal in signals.map_while(Result::ok) {
                let _ = tx.send(signal);
            }
        });
        Told(told)
    }

    pub fn next(&self) -> (String, String, OwnedVariant) {
        let signal = self.0.recv_timeout(Duration::from_secs(20));
        let body = signal.expect("a signal").body();
        let (namespace, key, value): (String, String, Variant<'_>) =
            body.deserialize().expect("three things");
        (namespace, key, value.try_to_owned().expect("no descriptor"))
    }
}
