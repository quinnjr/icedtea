//! The one test with a real `pipewire-pulse`, which plays into nothing: with a
//! runtime directory of its own, no session manager and no device.
//!
//! It is ignored unless it is asked for (`--ignored`, in nextest `--run-ignored
//! all`), and then it fails where there is no PipeWire: a test that does nothing
//! must not look like one that is passed. `ICEDTEA_PIPEWIRE_ROOT` names a directory
//! to look in instead of `/`, with the programs in its `usr/bin`.

mod support;

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use icedtea_contract::system::{AUDIO_IFACE, AudioState};
use icedtea_system::client::audio::AudioProxyBlocking;
use support::{changes, wait, world};

struct Program(Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Two outputs that go nowhere, and a microphone that hears nothing.
const CORE: &str = r#"
context.properties = { support.dbus = false core.daemon = true core.name = pipewire-0 }
context.spa-libs = { audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access args = { access.socket = { pipewire-0 = unrestricted } } }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
]
context.objects = [
    { factory = adapter args = { factory.name = support.null-audio-sink node.name = one
        node.description = "One" media.class = Audio/Sink object.linger = true
        audio.position = [ FL FR ] monitor.channel-volumes = true } }
    { factory = adapter args = { factory.name = support.null-audio-sink node.name = two
        node.description = "Two" media.class = Audio/Sink object.linger = true
        audio.position = [ FL FR ] } }
    { factory = adapter args = { factory.name = support.null-audio-sink node.name = mic
        node.description = "Mic" media.class = Audio/Source/Virtual object.linger = true
        audio.position = [ MONO ] } }
]
"#;

const PULSE: &str = r#"
context.properties = { support.dbus = false }
context.spa-libs = { audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-protocol-pulse }
]
pulse.properties = { server.address = [ "unix:native" ] server.dbus-name = "" }
"#;

#[test]
#[ignore = "needs PipeWire: --run-ignored all, and maybe ICEDTEA_PIPEWIRE_ROOT"]
fn a_real_server_is_followed_and_told() {
    let root = std::env::var("ICEDTEA_PIPEWIRE_ROOT").unwrap_or_default();
    let binary = format!("{root}/usr/bin/pipewire");
    assert!(Path::new(&binary).exists(), "there is no {binary}");
    let mut world = world().expect("a dbus-daemon");
    let runtime = world.runtime.path().to_owned();
    std::fs::write(runtime.join("core.conf"), CORE).unwrap();
    std::fs::write(runtime.join("pulse.conf"), PULSE).unwrap();
    let run = |config: &str| {
        let mut command = Command::new(&binary);
        command
            .arg("-c")
            .arg(runtime.join(config))
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_CONFIG_HOME", &runtime)
            .env("XDG_STATE_HOME", &runtime)
            .env("HOME", &runtime)
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
            .stdout(Stdio::null());
        if !root.is_empty() {
            let libs = format!("{root}/usr/lib/x86_64-linux-gnu");
            let all = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            command
                .env("LD_LIBRARY_PATH", format!("{libs}:{all}"))
                .env("PIPEWIRE_MODULE_DIR", format!("{libs}/pipewire-0.3"))
                .env("SPA_PLUGIN_DIR", format!("{libs}/spa-0.2"));
        }
        Program(command.spawn().unwrap())
    };
    let _core = run("core.conf");
    let client = world.start();
    let audio = AudioProxyBlocking::new(&client).unwrap();
    // PipeWire alone is no sound server for us, and the log says what is missing.
    wait("the hint", || {
        world
            .log()
            .contains("pipewire-pulseaudio (Fedora)")
            .then_some(())
    });
    let state = |when: &dyn Fn(&AudioState) -> bool| {
        wait("a state", || {
            Some(audio.get_state().unwrap()).filter(|state| when(state))
        })
    };
    let server = run("pulse.conf");
    let now = state(&|s| s.available && s.outputs.len() == 2);
    assert_eq!(now.outputs[0].description, "One");
    assert_eq!(now.inputs.len(), 1, "{:?}", now.inputs);
    assert_eq!(now.inputs[0].name, "mic");

    let of = |s: &AudioState, name: &str| {
        let device = s.outputs.iter().find(|o| o.name == name).unwrap();
        (device.volume, device.muted)
    };
    audio.set_output_volume("one", 37).unwrap();
    state(&|s| of(s, "one") == (37, false));
    audio.set_output_mute("one", true).unwrap();
    state(&|s| of(s, "one") == (37, true));
    audio.set_output_mute("one", false).unwrap();
    state(&|s| of(s, "one") == (37, false));
    audio.set_output_volume("one", 9999).unwrap();
    state(&|s| of(s, "one") == (150, false));
    audio.set_input_volume("mic", 50).unwrap();
    state(&|s| s.inputs[0].volume == 50);
    // That is the session manager's to do, and there is none.
    let answer = support::error(audio.set_default_output("two"));
    assert_eq!(answer, icedtea_contract::system::SystemError::NotSupported);

    // Nothing happens, and nothing is said.
    let news = changes::<AudioState>(&client, AUDIO_IFACE);
    std::thread::sleep(Duration::from_millis(1000));
    news.try_iter().count();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(news.try_iter().count(), 0);

    // It ends, and there is another.
    drop(server);
    state(&|s| !s.available);
    let _server = run("pulse.conf");
    state(&|s| s.available && s.outputs.len() == 2);
}
