//! The daemon as a process: its name, and what ends it.

mod support;
#[path = "../../session/tests/support/without_bus.rs"]
mod without_bus;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use icedtea_contract::system::SYSTEM_BUS_NAME;
use support::client::Network;
use support::{Mock, Reply, private_bus, sleeps, wait, world};
use zbus::fdo::{RequestNameFlags, RequestNameReply};

fn daemon(world: &support::World) -> Command {
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_icedtea-system"));
    daemon
        .env("DBUS_SESSION_BUS_ADDRESS", &world.session.address)
        .env("DBUS_SYSTEM_BUS_ADDRESS", world.system())
        .env("XDG_RUNTIME_DIR", world.runtime.path())
        .env_remove("PULSE_SERVER")
        .env_remove("PULSE_RUNTIME_PATH")
        .stderr(Stdio::null());
    daemon
}

// Mutation check: go on without the bus, or end as if all were well.
#[test]
fn without_the_session_bus_it_ends_as_a_failure() {
    let Some(world) = world() else { return };
    without_bus::ends_as_a_failure_without_its_bus(&mut daemon(&world), SYSTEM_BUS_NAME);
}

/// Mutation check: go on whatever the bus says to the name.
#[test]
fn a_second_one_leaves_without_a_failure() {
    let Some(mut world) = world() else { return };
    let _client = world.start();
    let status = daemon(&world).status().unwrap();
    assert!(status.success(), "{status}");
}

/// Mutation check: allow a replacement.
#[test]
fn nobody_takes_its_name() {
    let Some(mut world) = world() else { return };
    let client = world.start();
    let flags = RequestNameFlags::REPLACE_EXISTING | RequestNameFlags::DO_NOT_QUEUE;
    let answer = client.request_name_with_flags(SYSTEM_BUS_NAME, flags);
    assert!(
        matches!(
            answer,
            Ok(RequestNameReply::Exists) | Err(zbus::Error::NameTaken)
        ),
        "{answer:?}"
    );
    assert!(world.daemon().try_wait().unwrap().is_none());
}

/// Mutation check: end with the system bus, or don't look for it again.
#[test]
fn the_system_bus_may_come_and_go() {
    let Some(mut world) = world() else { return };
    let socket = world.runtime.path().join("system");
    world.system = private_bus::spawn_at(&socket);
    let client = world.start();
    let network = Network::new(&client).unwrap();
    assert!(!network.get_state().unwrap().available);
    world.system = None;
    std::thread::sleep(Duration::from_millis(200));
    assert!(!network.get_state().unwrap().available);
    assert!(world.daemon().try_wait().unwrap().is_none());
    world.system = private_bus::spawn_at(&socket);
    let nm = support::Mock::new(
        world.system(),
        "org.freedesktop.NetworkManager",
        |_, _, _, _| support::Reply::Done,
    );
    nm.appear();
    wait("the network", || {
        network.get_state().unwrap().available.then_some(())
    });
}

/// Mutation check: see to nobody while the system bus is being connected to.
#[test]
fn a_system_bus_that_says_nothing_holds_up_nobody() {
    let Some(mut world) = world() else { return };
    let socket = world.runtime.path().join("system");
    let silent = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    world.system.as_mut().unwrap().address = format!("unix:path={}", socket.display());
    let client = world.start();
    let network = Network::new(&client).unwrap();
    let _taken = silent.accept().unwrap();
    let began = std::time::Instant::now();
    assert!(network.scan().is_err());
    assert!(!network.get_state().unwrap().available);
    assert!(began.elapsed() < Duration::from_secs(5));
}

/// Mutation check: give the quiet as a directive, which a more exact one overrides.
#[test]
fn zbus_is_kept_quiet_whatever_is_asked_for() {
    let Some(mut world) = world() else { return };
    let client = world.start();
    let network = Network::new(&client).unwrap();
    network.get_state().unwrap();
    // It may have its name before it has said anything.
    let log = wait("its own words", || {
        Some(world.log()).filter(|log| log.contains("DEBUG icedtea_system"))
    });
    for line in log.lines() {
        // The words after the time: the level, and who says it.
        let mut words = line.split_whitespace().skip(1);
        if let Some("TRACE" | "DEBUG" | "INFO") = words.next() {
            assert!(words.next().unwrap().starts_with("icedtea"), "{line}");
        }
    }
}

/// Mutation check: look at the clock now and then, or at the bus.
#[test]
fn it_does_not_wake_while_nothing_happens() {
    let Some(mut world) = world() else { return };
    let client = world.start();
    let network = Network::new(&client).unwrap();
    network.get_state().unwrap();
    // It asks the system bus for the services first, which takes as long as it takes.
    let process = world.daemon().id();
    let began = Instant::now();
    let (mut count, mut last, mut woke) = (sleeps(process), Duration::ZERO, Vec::new());
    assert!(count > 0);
    // After 10 s it sees whether there is a sound server by then, and its first questions
    // would be too late by now.
    while began.elapsed() - last < Duration::from_secs(10) {
        assert!(began.elapsed() < Duration::from_secs(40), "{woke:?}");
        std::thread::sleep(Duration::from_millis(100));
        let now = sleeps(process);
        if now != count {
            (count, last) = (now, began.elapsed());
            woke.push(last);
        }
    }
}

/// NetworkManager, BlueZ and UPower stop: that is told by the bus, and so is their return.
// Mutation check: ask now and then whether a service is there again.
#[test]
fn it_does_not_wake_for_services_that_have_stopped() {
    let Some(mut world) = world() else { return };
    let services = [
        ("org.freedesktop.NetworkManager", "GetManagedObjects"),
        ("org.bluez", "GetManagedObjects"),
        ("org.freedesktop.UPower", "GetAll"),
    ];
    let services = services.map(|(name, asked)| {
        let mock = Mock::new(world.system(), name, |_, _, _, _| Reply::Paths(Vec::new()));
        mock.appear();
        (mock, asked)
    });
    let _client = world.start();
    for (mock, asked) in &services {
        mock.wait_for(asked);
    }
    for (mock, _) in &services {
        mock.vanish();
    }
    world.is_quiet(Duration::from_secs(8), || {});
    for (mock, asked) in &services {
        let before = mock.called(asked).len();
        mock.appear();
        wait("to be asked again", || {
            (mock.called(asked).len() > before).then_some(())
        });
    }
}
