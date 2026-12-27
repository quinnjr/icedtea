//! A sound server that makes no sound: it says what `pipewire-pulse` says.

use std::collections::HashMap;
use std::ffi::CString;
use std::io::{BufReader, Write as _};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pulseaudio::protocol::{
    self as pulse, AuthReply, ChannelVolume, Command, Prop, PulseError, ServerInfo, SinkInfo,
    SinkInputInfo, SourceInfo, SubscriptionEvent, SubscriptionEventFacility as Facility,
    SubscriptionEventType, SubscriptionMask, Volume,
};

/// What the daemon says that it speaks, whatever we could.
const SPOKEN: u16 = 14;

#[derive(Default)]
pub struct Room {
    pub outputs: Vec<SinkInfo>,
    pub inputs: Vec<SourceInfo>,
    pub streams: Vec<SinkInputInfo>,
    pub default_output: String,
    pub default_input: String,
    /// Take what is said, and say nothing.
    pub hangs: bool,
    /// How long it takes to set a volume.
    pub takes: Duration,
    /// What was asked, but for the lists.
    pub asked: Vec<Command>,
    /// How often there was a request for a list.
    pub rounds: usize,
    clients: HashMap<usize, (UnixStream, SubscriptionMask)>,
    connections: usize,
}

#[derive(Clone)]
pub struct Sound {
    pub room: Arc<Mutex<Room>>,
}

pub fn volume(percent: &[u32]) -> ChannelVolume {
    let mut volume = ChannelVolume::empty();
    for percent in percent {
        let raw = (u64::from(*percent) * 0x10000 + 50) / 100;
        volume.push(Volume::from_u32_clamped(raw as u32));
    }
    volume
}

fn text(text: &str) -> CString {
    CString::new(text).unwrap()
}

pub fn output(index: u32, name: &str, description: &str) -> SinkInfo {
    let mut sink = SinkInfo::new_dummy(index);
    sink.name = text(name);
    sink.description = Some(text(description));
    sink.props.set(Prop::DeviceFormFactor, c"speaker");
    sink
}

pub fn input(index: u32, name: &str, description: &str, monitor: bool) -> SourceInfo {
    let like = SinkInfo::new_dummy(index);
    SourceInfo {
        index,
        name: text(name),
        description: Some(text(description)),
        sample_spec: like.sample_spec,
        channel_map: like.channel_map,
        cvolume: like.cvolume,
        monitor_of_sink_index: monitor.then_some(1),
        monitor_of_sink_name: monitor.then(|| text("speakers")),
        ..SourceInfo::default()
    }
}

pub fn stream(index: u32, app: &str, title: &str) -> SinkInputInfo {
    let like = SinkInfo::new_dummy(index);
    let mut props = like.props;
    props.set(Prop::ApplicationName, &*text(app));
    SinkInputInfo {
        index,
        name: text(title),
        sample_spec: like.sample_spec,
        channel_map: like.channel_map,
        cvolume: like.cvolume,
        format: like.formats[0].clone(),
        props,
        has_volume: true,
        volume_writable: true,
        ..SinkInputInfo::default()
    }
}

impl Sound {
    /// With two outputs, a microphone, and a program that plays.
    pub fn room() -> Self {
        let room = Room {
            outputs: vec![
                output(1, "speakers", "Speakers"),
                output(2, "headset", "Headset"),
            ],
            inputs: vec![
                input(3, "speakers.monitor", "Monitor of Speakers", true),
                input(4, "microphone", "Microphone", false),
            ],
            streams: vec![stream(7, "Player", "A song")],
            default_output: "speakers".to_owned(),
            default_input: "microphone".to_owned(),
            ..Room::default()
        };
        Sound {
            room: Arc::new(Mutex::new(room)),
        }
    }

    pub fn listen(&self, path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(path);
        self.accept(UnixListener::bind(path).unwrap());
    }

    /// See to whoever comes to this socket, and to whoever waits there.
    pub fn accept(&self, listener: UnixListener) {
        let sound = self.clone();
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let sound = sound.clone();
                std::thread::spawn(move || sound.serve(&client));
            }
        });
    }

    /// See to one client only.
    pub fn accept_one(&self, listener: &UnixListener) {
        let (client, _) = listener.accept().unwrap();
        let sound = self.clone();
        std::thread::spawn(move || sound.serve(&client));
    }

    /// Hang up on everybody.
    pub fn hang_up(&self) {
        for (_, (client, _)) in self.room.lock().unwrap().clients.drain() {
            let _ = client.shutdown(Shutdown::Both);
        }
    }

    /// Change something, and tell.
    pub fn change(&self, facility: Facility, change: impl FnOnce(&mut Room)) {
        let mut room = self.room.lock().unwrap();
        change(&mut room);
        room.tell(facility);
    }

    pub fn connections(&self) -> usize {
        self.room.lock().unwrap().connections
    }

    fn serve(&self, client: &UnixStream) {
        let id = {
            let mut room = self.room.lock().unwrap();
            room.connections += 1;
            room.connections
        };
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let version = SPOKEN;
        while let Ok((seq, command)) = pulse::read_command_message(&mut reader, version) {
            if let Command::SetSinkVolume(_) = command {
                let takes = self.room.lock().unwrap().takes;
                std::thread::sleep(takes);
            }
            let mut room = self.room.lock().unwrap();
            if room.hangs {
                continue;
            }
            let mut out = Vec::new();
            room.answer(id, client, seq, command, &mut out);
            let _ = (&*client).write_all(&out);
        }
        self.room.lock().unwrap().clients.remove(&id);
    }
}

impl Room {
    fn tell(&mut self, facility: Facility) {
        let mask = match facility {
            Facility::Sink => SubscriptionMask::SINK,
            Facility::Source => SubscriptionMask::SOURCE,
            Facility::SinkInput => SubscriptionMask::SINK_INPUT,
            _ => SubscriptionMask::SERVER,
        };
        let event = Command::SubscribeEvent(SubscriptionEvent {
            event_facility: facility,
            event_type: SubscriptionEventType::Changed,
            index: Some(1),
        });
        for (client, wants) in self.clients.values_mut() {
            if wants.contains(mask) {
                let mut out = Vec::new();
                pulse::write_command_message(&mut out, u32::MAX, &event, SPOKEN).unwrap();
                let _ = client.write_all(&out);
            }
        }
    }

    fn answer(
        &mut self,
        id: usize,
        client: &UnixStream,
        seq: u32,
        command: Command,
        out: &mut Vec<u8>,
    ) {
        let v = SPOKEN;
        let mut changed = None;
        match &command {
            Command::Auth(auth) => {
                // As pipewire-pulse does.
                assert_eq!(auth.cookie.len(), 256);
                assert_eq!(auth.version, SPOKEN);
                let reply = AuthReply {
                    version: pulse::MAX_VERSION,
                    ..AuthReply::default()
                };
                return pulse::write_reply_message(out, seq, &reply, v).unwrap();
            }
            Command::GetServerInfo => {
                let like = SinkInfo::new_dummy(0);
                let reply = ServerInfo {
                    server_name: Some(text("PulseAudio (on PipeWire 1.6.12)")),
                    default_sink_name: Some(text(&self.default_output)),
                    default_source_name: Some(text(&self.default_input)),
                    sample_spec: like.sample_spec,
                    channel_map: like.channel_map,
                    ..ServerInfo::default()
                };
                return pulse::write_reply_message(out, seq, &reply, v).unwrap();
            }
            Command::GetSinkInfoList => {
                self.rounds += 1;
                return pulse::write_reply_message(out, seq, &self.outputs, v).unwrap();
            }
            Command::GetSourceInfoList => {
                return pulse::write_reply_message(out, seq, &self.inputs, v).unwrap();
            }
            Command::GetSinkInputInfoList => {
                return pulse::write_reply_message(out, seq, &self.streams, v).unwrap();
            }
            Command::Subscribe(mask) => {
                let client = client.try_clone().unwrap();
                self.clients.insert(id, (client, *mask));
            }
            Command::SetSinkVolume(set) => {
                let sink = self
                    .outputs
                    .iter_mut()
                    .find(|s| Some(s.index) == set.device_index);
                let Some(sink) = sink else {
                    return pulse::write_error(out, seq, &PulseError::NoEntity).unwrap();
                };
                sink.cvolume = set.volume;
                changed = Some(Facility::Sink);
            }
            Command::SetSinkMute(set) => {
                for sink in &mut self.outputs {
                    if Some(sink.index) == set.device_index {
                        sink.muted = set.mute;
                    }
                }
                changed = Some(Facility::Sink);
            }
            Command::SetSinkInputVolume(set) => {
                for stream in &mut self.streams {
                    if stream.index == set.index {
                        stream.cvolume = set.volume;
                    }
                }
                changed = Some(Facility::SinkInput);
            }
            Command::SetSourceMute(set) => {
                for source in &mut self.inputs {
                    if Some(source.index) == set.device_index {
                        source.muted = set.mute;
                    }
                }
                changed = Some(Facility::Source);
            }
            Command::SetDefaultSink(name) => {
                self.default_output = name.to_str().unwrap().to_owned();
                changed = Some(Facility::Server);
            }
            _ => {}
        }
        self.asked.push(command);
        pulse::write_ack_message(out, seq).unwrap();
        if let Some(facility) = changed {
            self.tell(facility);
        }
    }
}
