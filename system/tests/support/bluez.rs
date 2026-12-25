//! A mock of BlueZ that asks about each device that is paired.

use crate::support::{Mock, Reply, Stage, path};
use zbus::zvariant::ObjectPath;

pub const ADAPTER: &str = "org.bluez.Adapter1";
pub const DEVICE: &str = "org.bluez.Device1";
pub const HCI: &str = "/org/bluez/hci0";
/// Asks whether a code is the same.
pub const KEYBOARD: &str = "/org/bluez/hci0/dev_AA_00_00_00_00_01";
/// Asks for a PIN.
pub const PHONE: &str = "/org/bluez/hci0/dev_AA_00_00_00_00_02";
const HEADSET: &str = "/org/bluez/hci0/dev_AA_00_00_00_00_03";
const NAMELESS: &str = "/org/bluez/hci0/dev_AA_00_00_00_00_04";

/// Call the agent that a daemon has.
pub fn call_agent<B: serde::Serialize + zbus::zvariant::DynamicType>(
    bluez: &Stage,
    daemon: &str,
    member: &str,
    body: &B,
) -> zbus::Result<zbus::Message> {
    // On a connection of its own, as the mock's is busy with its calls; so it
    // is not from BlueZ, which the bus's policy sees to.
    bluez.conn.call_method(
        Some(daemon),
        "/org/icedtea/System/PairingAgent",
        Some("org.bluez.Agent1"),
        member,
        body,
    )
}

pub fn bluez(address: &str) -> Mock {
    let bluez = Mock::new(
        address,
        "org.bluez",
        |bluez, at, member, call| match member {
            "Pair" => {
                let daemon = call.header().sender().unwrap().to_string();
                let (bluez, at, call) = (bluez.clone(), at.to_owned(), call.clone());
                std::thread::spawn(move || {
                    let device = ObjectPath::try_from(at.as_str()).unwrap();
                    let answer = if at == PHONE {
                        call_agent(&bluez, &daemon, "RequestPinCode", &(device,)).map(|reply| {
                            let pin: String = reply.body().deserialize().unwrap();
                            assert_eq!(pin, "4711");
                        })
                    } else {
                        let body = (device, 1234_u32);
                        call_agent(&bluez, &daemon, "RequestConfirmation", &body).map(|_| ())
                    };
                    let header = call.header();
                    let _ = match answer {
                        Ok(()) => {
                            bluez.set(&at, DEVICE, &[("Paired", true.into())]);
                            bluez.conn.reply(&header, &())
                        }
                        Err(_) => bluez.conn.reply_error(
                            &header,
                            "org.bluez.Error.AuthenticationRejected",
                            &("Authentication Rejected",),
                        ),
                    };
                });
                Reply::Hang
            }
            "RemoveDevice" => {
                let (device,): (ObjectPath<'_>,) = call.body().deserialize().map(own).unwrap();
                bluez.remove(&device);
                Reply::Done
            }
            // As BlueZ: one per client, none without power, and none while the last
            // one is being ended, which takes a moment.
            "StartDiscovery" if !bluez.is(at, ADAPTER, "Powered") => {
                Reply::Error("org.bluez.Error.NotReady", "Resource Not Ready".to_owned())
            }
            "StartDiscovery" => {
                if bluez.at_work.lock().unwrap().insert(at.to_owned()) {
                    Reply::Done
                } else {
                    let text = "Operation already in progress".to_owned();
                    Reply::Error("org.bluez.Error.InProgress", text)
                }
            }
            "StopDiscovery" if !bluez.at_work.lock().unwrap().contains(at) => {
                Reply::Error("org.bluez.Error.Failed", "No discovery started".to_owned())
            }
            "StopDiscovery" => {
                let (bluez, at, call) = (bluez.clone(), at.to_owned(), call.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    bluez.at_work.lock().unwrap().remove(&at);
                    let _ = bluez.conn.reply(&call.header(), &());
                });
                Reply::Hang
            }
            _ => Reply::Done,
        },
    );
    bluez.put(HCI, ADAPTER, &[("Powered", true.into())]);
    for (n, at, name, paired) in [
        (1, KEYBOARD, "Keyboard", false),
        (2, PHONE, "Phone", false),
        (3, HEADSET, "Headset", true),
        (4, NAMELESS, "", false),
    ] {
        let address = format!("AA:00:00:00:00:0{n}");
        let mut of = vec![
            ("Address", address.into()),
            ("Paired", paired.into()),
            ("Connected", false.into()),
            ("Adapter", path(HCI)),
        ];
        // BlueZ makes one up from the address.
        of.push(("Alias", if name.is_empty() { "AA-00" } else { name }.into()));
        if !name.is_empty() {
            of.push(("Name", name.into()));
        }
        bluez.put(at, DEVICE, &of);
    }
    bluez.put(
        HEADSET,
        "org.bluez.Battery1",
        &[("Percentage", 55_u8.into())],
    );
    bluez
}

fn own(body: (zbus::zvariant::OwnedObjectPath,)) -> (ObjectPath<'static>,) {
    (body.0.into_inner(),)
}
