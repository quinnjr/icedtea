//! Sound, with a sound server that makes none.

mod support;

use std::collections::HashSet;
use std::os::unix::net::{UnixDatagram, UnixListener};
use std::time::{Duration, Instant};

use icedtea_contract::system::{AUDIO_IFACE, AudioState, SystemError};
use pulseaudio::protocol::{Command, SubscriptionEventFacility as Facility};
use support::client::Audio;
use support::sound::{Sound, volume};
use support::{changes, error, wait, words, world};
use zbus::message::Type;

fn state(audio: &Audio, when: impl Fn(&AudioState) -> bool) -> AudioState {
    wait("a state", || {
        Some(audio.get_state().unwrap()).filter(|state| when(state))
    })
}

#[test]
fn what_there_is_and_what_can_be_set() {
    let Some(mut world) = world() else { return };
    let sound = Sound::room();
    sound.listen(&world.socket());
    let client = world.start();
    let audio = Audio::new(&client).unwrap();
    let now = state(&audio, |s| s.available);
    let names = |s: &AudioState| -> Vec<String> {
        s.outputs.iter().map(|o| o.description.clone()).collect()
    };
    assert_eq!(names(&now), ["Headset", "Speakers"]);
    assert_eq!(now.inputs.len(), 1, "a monitor is no microphone");
    assert_eq!(now.inputs[0].name, "microphone");
    assert!(now.inputs[0].is_default);
    assert!(now.outputs[1].is_default);
    assert_eq!(now.outputs[1].form_factor, "speaker");
    assert_eq!(now.streams[0].app, "Player");
    assert_eq!(now.streams[0].title, "A song");

    // Muted, the volume stays; and so it is still there afterwards.
    sound.change(Facility::Sink, |room| {
        room.outputs[0].cvolume = volume(&[40, 20])
    });
    state(&audio, |s| s.outputs[1].volume == 40);
    audio.set_output_mute("", true).unwrap();
    let muted = state(&audio, |s| s.outputs[1].muted);
    assert_eq!(muted.outputs[1].volume, 40);
    audio.set_output_mute("speakers", false).unwrap();
    let back = state(&audio, |s| !s.outputs[1].muted);
    assert_eq!(back.outputs[1].volume, 40);

    // The balance stays, and there is a cap.
    audio.set_output_volume("", 80).unwrap();
    state(&audio, |s| s.outputs[1].volume == 80);
    let channels = sound.room.lock().unwrap().outputs[0].cvolume;
    let channels: Vec<u32> = channels
        .channels()
        .iter()
        .map(|channel| (channel.as_u32() * 100 + 0x8000) / 0x10000)
        .collect();
    assert_eq!(channels, [80, 40]);
    audio.set_output_volume("", 1000).unwrap();
    state(&audio, |s| s.outputs[1].volume == 150);

    audio.set_input_mute("", true).unwrap();
    state(&audio, |s| s.inputs[0].muted);
    audio.set_stream_volume(7, 10).unwrap();
    state(&audio, |s| s.streams[0].volume == 10);
    audio.set_default_output("headset").unwrap();
    state(&audio, |s| {
        s.outputs[0].is_default && !s.outputs[1].is_default
    });
    assert_eq!(
        error(audio.set_output_volume("nobody", 1)),
        SystemError::NotFound
    );
    assert_eq!(error(audio.set_stream_volume(99, 1)), SystemError::NotFound);
}

/// Mutation check: publish without comparing, or ask without a pause.
#[test]
fn a_storm_of_events_is_told_a_few_times_and_no_change_never() {
    let Some(mut world) = world() else { return };
    let sound = Sound::room();
    sound.listen(&world.socket());
    let client = world.start();
    let audio = Audio::new(&client).unwrap();
    state(&audio, |s| s.available);
    let told = changes::<AudioState>(&client, AUDIO_IFACE);
    std::thread::sleep(Duration::from_millis(300));
    let rounds = sound.room.lock().unwrap().rounds;
    let began = Instant::now();
    for percent in (0..=100).cycle().take(1000) {
        sound.change(Facility::Sink, |room| {
            room.outputs[0].cvolume = volume(&[percent % 100, 0]);
        });
        std::thread::sleep(Duration::from_micros(500));
    }
    sound.change(Facility::Sink, |room| {
        room.outputs[0].cvolume = volume(&[33, 0])
    });
    state(&audio, |s| s.outputs[1].volume == 33);
    std::thread::sleep(Duration::from_millis(300));
    let all: Vec<AudioState> = told.try_iter().collect();
    assert_eq!(all.last().unwrap().outputs[1].volume, 33);
    // Ten a second, however long the machine took for it.
    let most = began.elapsed().as_millis() as usize / 100 + 2;
    assert!(all.len() <= most, "{} signals, not {most}", all.len());
    let asked = sound.room.lock().unwrap().rounds - rounds;
    assert!(asked <= most, "{asked} rounds, not {most}");

    // Events that change nothing we tell of.
    for _ in 0..20 {
        sound.change(Facility::Sink, |_| {});
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(told.try_iter().count(), 0);
}

/// Mutation check: send each volume, or answer the older ones with an error.
#[test]
fn a_dragged_slider_ends_where_it_was_let_go() {
    let Some(mut world) = world() else { return };
    let sound = Sound::room();
    // It takes its time, so that the slider is ahead of it.
    sound.room.lock().unwrap().takes = Duration::from_millis(300);
    sound.listen(&world.socket());
    let client = world.start();
    let audio = Audio::new(&client).unwrap();
    state(&audio, |s| s.available);
    let mut answers = icedtea_bus::MessageIterator::from(&client);
    let mut calls: HashSet<_> = (1..=25)
        .map(|percent| {
            // In the order of the slider, without a wait for the answers.
            let call = zbus::message::Message::method_call(
                icedtea_contract::system::SYSTEM_PATH,
                "SetOutputVolume",
            )
            .destination("org.icedtea.System")
            .interface(AUDIO_IFACE)
            .build(&("", percent * 2_u32))
            .unwrap();
            client.send(&call).unwrap();
            call.primary_header().serial_num()
        })
        .collect();
    assert_eq!(calls.len(), 25);
    // Each is answered, and none with an error.
    while !calls.is_empty() {
        let answer = answers.next().unwrap().unwrap();
        let to = answer.header().reply_serial();
        if to.is_some_and(|to| calls.remove(&to)) {
            assert_eq!(answer.message_type(), Type::MethodReturn, "{answer:?}");
        }
    }
    state(&audio, |s| s.outputs[1].volume == 50);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(audio.get_state().unwrap().outputs[1].volume, 50);
    let is_volume = |c: &&Command| matches!(c, Command::SetSinkVolume(_));
    let sent = sound
        .room
        .lock()
        .unwrap()
        .asked
        .iter()
        .filter(is_volume)
        .count();
    assert!((1..=8).contains(&sent), "{sent} volumes for 25");
}

/// Mutation check: don't watch for the socket, or don't try again.
#[test]
fn a_server_may_come_and_go_and_hang() {
    let Some(mut world) = world() else { return };
    let client = world.start();
    let audio = Audio::new(&client).unwrap();
    assert!(!audio.get_state().unwrap().available);
    assert_eq!(
        error(audio.set_output_mute("", true)),
        SystemError::NotAvailable
    );

    let sound = Sound::room();
    sound.listen(&world.socket());
    state(&audio, |s| s.available);

    // Restarted, behind the same socket.
    sound.hang_up();
    state(&audio, |s| !s.available);
    state(&audio, |s| s.available);

    // It hangs in the middle of things: that is not for ever, and in the
    // meantime the rest goes on.
    sound.room.lock().unwrap().hangs = true;
    let answer = error(audio.set_output_volume("", 10));
    assert_eq!(answer, SystemError::NotAvailable);
    assert!(!state(&audio, |s| !s.available).available);
    let asked = sound.room.lock().unwrap().asked.len();
    assert!(asked > 0);
    let volume = |c: &Command| matches!(c, Command::SetSinkVolume(_));
    assert!(!sound.room.lock().unwrap().asked.iter().any(volume));

    // Another one, at a new socket.
    let another = Sound::room();
    another.listen(&world.socket());
    state(&audio, |s| s.available);
    assert_eq!(another.connections(), 1);
}

/// A stopped server costs nothing, and that others use the runtime directory neither. Its return is
/// noticed at once.
// Mutation checks: try the deserted socket again and again; watch the whole runtime directory; do not
// look for PipeWire's own socket.
#[test]
fn a_server_that_left_its_socket_behind_is_left_alone() {
    let Some(mut world) = world() else { return };
    let runtime = world.runtime.path().to_owned();
    let core = runtime.join("pipewire-0");
    let _core = UnixListener::bind(&core).unwrap();
    std::fs::create_dir(runtime.join("pulse")).unwrap();
    let socket = UnixListener::bind(world.socket()).unwrap();
    let client = world.start();
    let audio = Audio::new(&client).unwrap();
    let sound = Sound::room();
    sound.accept_one(&socket);
    state(&audio, |s| s.available);

    drop(socket);
    sound.hang_up();
    state(&audio, |s| !s.available);
    let tries = |world: &support::World| world.log().matches("connection to the sound").count();
    // When it was stopped, and after 1 s and 4 s more. The next is after 5 min.
    wait("a third try", || (tries(&world) >= 3).then_some(()));
    let mut count = 0;
    let neighbour = || {
        count += 1;
        std::fs::write(runtime.join(format!("neighbour-{count}")), "").unwrap();
    };
    world.is_quiet(Duration::from_secs(20), neighbour);
    assert_eq!(tries(&world), 3, "{}", world.log());

    std::fs::remove_file(&core).unwrap();
    let _core = UnixListener::bind(&core).unwrap();
    wait("another try", || (tries(&world) > 3).then_some(()));

    let another = Sound::room();
    another.listen(&world.socket());
    state(&audio, |s| s.available);
    assert_eq!(another.connections(), 1);
}

/// systemd holds the socket of a server that is stopped. We wait in the queue, without a word, and
/// are the first that the next one sees to.
// Mutation check: give up after a while.
#[test]
fn a_server_whose_socket_is_held_is_waited_for() {
    let Some(mut world) = world() else { return };
    std::fs::create_dir(world.runtime.path().join("pulse")).unwrap();
    let socket = UnixListener::bind(world.socket()).unwrap();
    let client = world.start();
    let audio = Audio::new(&client).unwrap();
    let sound = Sound::room();
    sound.accept_one(&socket);
    state(&audio, |s| s.available);

    sound.hang_up();
    state(&audio, |s| !s.available);
    // Longer than any other answer may take.
    world.is_quiet(Duration::from_secs(12), || {});
    assert_eq!(
        error(audio.set_output_mute("", true)),
        SystemError::NotAvailable
    );
    let said = words(audio.set_output_mute("", true));
    assert_eq!(said, "the sound server does not answer");
    assert_eq!(sound.connections(), 1);
    sound.accept(socket);
    state(&audio, |s| s.available);
    assert_eq!(sound.connections(), 2);
}

/// Mutation check: look for a new socket only after a pause.
#[test]
fn a_new_socket_ends_the_wait_at_a_server_that_says_nothing() {
    let Some(mut world) = world() else { return };
    std::fs::create_dir(world.runtime.path().join("pulse")).unwrap();
    let silent = UnixListener::bind(world.socket()).unwrap();
    let client = world.start();
    let audio = Audio::new(&client).unwrap();
    let _taken = silent.accept().unwrap();
    let sound = Sound::room();
    sound.listen(&world.socket());
    state(&audio, |s| s.available);
}

/// Of one that turns us away nobody tells when it no longer does.
// Mutation check: wait for a new socket whatever the error was.
#[test]
fn a_server_that_turns_us_away_is_tried_again() {
    let Some(mut world) = world() else { return };
    std::fs::create_dir(world.runtime.path().join("pulse")).unwrap();
    // To connect to it is an error, but nobody is refused.
    let _other = UnixDatagram::bind(world.socket()).unwrap();
    let _client = world.start();
    let tries = || world.log().matches("connection to the sound").count();
    // At once, after 1 s, and after 4 s more.
    wait("a third try", || (tries() >= 3).then_some(()));
}

/// Mutation check: watch for PipeWire only where its PulseAudio server is.
#[test]
fn the_missing_package_is_named_also_if_pipewire_comes_late() {
    let Some(mut world) = world() else { return };
    std::fs::create_dir(world.runtime.path().join("pulse")).unwrap();
    let _client = world.start();
    // It looks once after 10 s, and there is nothing to be named.
    std::thread::sleep(Duration::from_secs(12));
    let named = |world: &support::World| world.log().contains("pipewire-pulseaudio (Fedora)");
    assert!(!named(&world));
    let _core = UnixListener::bind(world.runtime.path().join("pipewire-0")).unwrap();
    wait("the name", || named(&world).then_some(()));
}

/// However often it was started again, the next one is found soon.
// Mutation check: have the pause grow after a server that had told all.
#[test]
fn a_server_that_is_restarted_again_and_again_is_found_each_time() {
    let Some(mut world) = world() else { return };
    std::fs::create_dir(world.runtime.path().join("pulse")).unwrap();
    let socket = UnixListener::bind(world.socket()).unwrap();
    let client = world.start();
    let audio = Audio::new(&client).unwrap();
    let sound = Sound::room();
    for round in 0..5 {
        let began = Instant::now();
        sound.accept_one(&socket);
        state(&audio, |s| s.available);
        // The pause is 3 s at most.
        let took = began.elapsed();
        assert!(took < Duration::from_secs(10), "{took:?} in round {round}");
        sound.hang_up();
        state(&audio, |s| !s.available);
    }
}

/// As in WSL, where the socket is a link to one in a directory of the system.
// Mutation check: watch the directory of the link alone.
#[test]
fn a_new_socket_where_a_link_leads_is_noticed() {
    let Some(mut world) = world() else { return };
    let real = world.runtime.path().join("system/native");
    std::fs::create_dir(world.runtime.path().join("pulse")).unwrap();
    std::fs::create_dir(real.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("../system/native", world.socket()).unwrap();
    let first = UnixListener::bind(&real).unwrap();
    drop(first);
    let client = world.start();
    let audio = Audio::new(&client).unwrap();
    let tries = || world.log().matches("connection to the sound").count();
    wait("a third try", || (tries() >= 3).then_some(()));
    let sound = Sound::room();
    sound.listen(&real);
    state(&audio, |s| s.available);

    // And where there is nothing at first.
    std::fs::remove_file(&real).unwrap();
    sound.hang_up();
    state(&audio, |s| !s.available);
    std::thread::sleep(Duration::from_secs(2));
    let another = Sound::room();
    another.listen(&real);
    state(&audio, |s| s.available);
}
