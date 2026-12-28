//! One conversation with a sound server, without the socket: bytes come in,
//! bytes go out, and now and then there is a new state.
//!
//! The server's events only say that something changed. Then the lists are
//! asked for, all the changed ones at once: a round. There is one round at a
//! time and a pause after each, so that a storm of events costs a few of them.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io::Cursor;
use std::time::{Duration, Instant};

use icedtea_contract::system::{
    AudioDevice, AudioState, AudioStream, MAX_VOLUME, SystemError, readable,
};
use pulseaudio::protocol::{
    self as pulse, AuthParams, AuthReply, ChannelVolume, Command as Say, CommandTag,
    DESCRIPTOR_SIZE, Prop, Props, ProtocolError, PulseError, SetDeviceMuteParams,
    SetDeviceVolumeParams, SetStreamMuteParams, SetStreamVolumeParams, SubscriptionEventFacility,
    SubscriptionMask, TagStructRead, TagStructReader, Volume,
};

use super::{Command, Target};
use crate::daemon::PACE;
use crate::fail::{Fail, fail};
use crate::service::Ask;

/// The longest message. The lists of a studio are far below that.
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// The most messages that wait for an answer.
const MAX_WAITING: usize = 64;
/// The most of each list that is kept.
const MAX_KEPT: usize = 256;
/// A server that takes longer than this for an answer hangs, once it has let us in.
const ANSWER: Duration = Duration::from_secs(10);
/// The version of the protocol that we speak, though servers know up to 35. From
/// 15 on, the lists have the states and ports of the devices as well: nothing
/// that we need, and a device in a state that the codec has no name for (one that
/// failed, in PipeWire) would make the whole list unreadable.
const VERSION: u16 = 14;
/// The volume that the protocol calls 100 %.
const NORM: u64 = 0x10000;

/// The lists that make up the state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum List {
    Server,
    Outputs,
    Inputs,
    Streams,
}

const LISTS: [List; 4] = [List::Server, List::Outputs, List::Inputs, List::Streams];

/// What an answer is to.
enum Waiting {
    Auth,
    /// One that has to succeed, for the rest to make sense.
    Start,
    List(List),
    Command(Ask<Command>),
    Volume(Target, Ask<Command>),
}

struct Device {
    index: u32,
    name: CString,
    description: String,
    form_factor: String,
    volume: ChannelVolume,
    muted: bool,
}

struct Stream {
    index: u32,
    app: String,
    icon: String,
    title: String,
    volume: ChannelVolume,
    muted: bool,
}

pub struct Session {
    version: u16,
    next: u32,
    incoming: Vec<u8>,
    outgoing: Vec<u8>,
    waiting: HashMap<u32, (Instant, Waiting)>,
    /// The volumes to set once the one before it is. Only the last counts.
    volumes: HashMap<Target, Ask<Command>>,
    stale: HashSet<List>,
    /// When the next round may begin.
    rest: Option<Instant>,
    /// Whether a round has ended since the state was last asked for.
    news: bool,
    started: bool,
    default_output: Vec<u8>,
    default_input: Vec<u8>,
    outputs: Vec<Device>,
    inputs: Vec<Device>,
    streams: Vec<Stream>,
}

impl Session {
    pub fn new() -> Self {
        let mut session = Session {
            version: VERSION,
            next: 0,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            waiting: HashMap::new(),
            volumes: HashMap::new(),
            stale: HashSet::new(),
            rest: None,
            news: false,
            started: false,
            default_output: Vec::new(),
            default_input: Vec::new(),
            outputs: Vec::new(),
            inputs: Vec::new(),
            streams: Vec::new(),
        };
        // The server knows us by the socket's other end. It only wants the
        // cookie to have the right length.
        let auth = AuthParams {
            version: VERSION,
            supports_shm: false,
            supports_memfd: false,
            cookie: vec![0; 256],
        };
        session.say(&Say::Auth(auth), Waiting::Auth);
        session
    }

    pub fn outgoing(&self) -> &[u8] {
        &self.outgoing
    }

    pub fn sent(&mut self, bytes: usize) {
        self.outgoing.drain(..bytes);
        if self.outgoing.is_empty() {
            self.outgoing.shrink_to(4096);
        }
    }

    fn say(&mut self, what: &Say, waiting: Waiting) {
        let seq = self.next;
        self.next = self.next.wrapping_add(1);
        // Into memory, which can't fail but for a message of 4 GB.
        if pulse::write_command_message(&mut self.outgoing, seq, what, self.version).is_ok() {
            self.waiting.insert(seq, (Instant::now(), waiting));
        }
    }

    pub fn received(&mut self, bytes: &[u8], now: Instant) -> Result<(), String> {
        self.incoming.extend_from_slice(bytes);
        let mut at = 0;
        while let Some(head) = self.incoming.get(at..at + DESCRIPTOR_SIZE) {
            let head = pulse::read_descriptor(&mut Cursor::new(head)).map_err(garbled)?;
            let length = head.length as usize;
            if length > MAX_MESSAGE {
                return Err("it sent a message that is too long".to_owned());
            }
            let from = at + DESCRIPTOR_SIZE;
            let Some(message) = self.incoming.get(from..from + length) else {
                break;
            };
            at = from + length;
            // On another channel, it is sound.
            if head.channel == u32::MAX {
                let message = message.to_vec();
                self.message(&message, now)?;
            }
        }
        self.incoming.drain(..at);
        if self.incoming.is_empty() {
            self.incoming.shrink_to(16 * 1024);
        }
        Ok(())
    }

    fn message(&mut self, message: &[u8], now: Instant) -> Result<(), String> {
        let mut reader = Cursor::new(message);
        let mut reader = TagStructReader::new(&mut reader, self.version);
        // One of a later day, to which we have nothing to say.
        let Ok(tag) = reader.read_enum::<CommandTag>() else {
            return Ok(());
        };
        let seq = reader.read_u32().map_err(garbled)?;
        match tag {
            CommandTag::SubscribeEvent => {
                let event: pulse::SubscriptionEvent = reader.read().map_err(garbled)?;
                let list = match event.event_facility {
                    SubscriptionEventFacility::Sink => List::Outputs,
                    SubscriptionEventFacility::Source => List::Inputs,
                    SubscriptionEventFacility::SinkInput => List::Streams,
                    SubscriptionEventFacility::Server => List::Server,
                    _ => return Ok(()),
                };
                self.stale.insert(list);
            }
            CommandTag::Error => {
                let error = reader.read_enum().unwrap_or(PulseError::Unknown);
                self.answered(seq, Err(error), &mut reader, now)?;
            }
            CommandTag::Reply => self.answered(seq, Ok(()), &mut reader, now)?,
            _ => {}
        }
        Ok(())
    }

    fn answered(
        &mut self,
        seq: u32,
        said: Result<(), PulseError>,
        reader: &mut TagStructReader<'_>,
        now: Instant,
    ) -> Result<(), String> {
        let Some((_, waiting)) = self.waiting.remove(&seq) else {
            return Ok(());
        };
        let answer = said.map_err(refused);
        match waiting {
            Waiting::Auth => {
                said.map_err(|err| format!("it doesn't let us in: {err}"))?;
                let auth: AuthReply = reader.read().map_err(garbled)?;
                if auth.version < pulse::MIN_VERSION {
                    return Err("it is too old".to_owned());
                }
                self.version = auth.version.min(VERSION);
                let mut props = Props::new();
                props.set(Prop::ApplicationName, c"IcedTea");
                self.say(&Say::SetClientName(props), Waiting::Start);
                let what = SubscriptionMask::SINK
                    | SubscriptionMask::SOURCE
                    | SubscriptionMask::SINK_INPUT
                    | SubscriptionMask::SERVER;
                self.say(&Say::Subscribe(what), Waiting::Start);
                self.stale.extend(LISTS);
            }
            Waiting::Start => said.map_err(|err| format!("it doesn't let us in: {err}"))?,
            Waiting::List(list) => {
                said.map_err(|err| format!("it doesn't say what there is: {err}"))?;
                self.listed(list, reader)
                    .map_err(|err| format!("{list:?}: {}", garbled(err)))?;
                if !self.asks_for_lists() {
                    self.rest = Some(now + PACE);
                    self.news = true;
                    self.started = true;
                }
            }
            Waiting::Command(ask) => ask.answer(answer),
            Waiting::Volume(target, ask) => {
                ask.answer(answer);
                if let Some(next) = self.volumes.remove(&target) {
                    self.asked(next);
                }
            }
        }
        Ok(())
    }

    fn listed(
        &mut self,
        list: List,
        reader: &mut TagStructReader<'_>,
    ) -> Result<(), ProtocolError> {
        match list {
            List::Server => {
                let server: pulse::ServerInfo = reader.read()?;
                let bytes = |s: Option<CString>| s.unwrap_or_default().into_bytes();
                self.default_output = bytes(server.default_sink_name);
                self.default_input = bytes(server.default_source_name);
            }
            List::Outputs => {
                self.outputs = all::<pulse::SinkInfo>(reader)?
                    // PipeWire's stand-in for when there is no device at all.
                    .filter(|sink| sink.name.as_c_str() != c"auto_null")
                    .map(|sink| Device {
                        index: sink.index,
                        description: described(sink.description.as_deref(), &sink.name),
                        form_factor: property(&sink.props, Prop::DeviceFormFactor),
                        name: sink.name,
                        volume: sink.cvolume,
                        muted: sink.muted,
                    })
                    .collect();
            }
            List::Inputs => {
                self.inputs = all::<pulse::SourceInfo>(reader)?
                    // What an output plays, which is no microphone.
                    .filter(|source| source.monitor_of_sink_index.is_none())
                    .map(|source| Device {
                        index: source.index,
                        description: described(source.description.as_deref(), &source.name),
                        form_factor: property(&source.props, Prop::DeviceFormFactor),
                        name: source.name,
                        volume: source.cvolume,
                        muted: source.muted,
                    })
                    .collect();
            }
            List::Streams => {
                self.streams = all::<pulse::SinkInputInfo>(reader)?
                    .map(|stream| {
                        let title = readable(&stream.name.to_string_lossy());
                        let app = property(&stream.props, Prop::ApplicationName);
                        Stream {
                            index: stream.index,
                            app: if app.is_empty() { title.clone() } else { app },
                            icon: property(&stream.props, Prop::ApplicationIconName),
                            title,
                            volume: stream.cvolume,
                            muted: stream.muted,
                        }
                    })
                    .collect();
            }
        }
        Ok(())
    }

    fn asks_for_lists(&self) -> bool {
        self.waiting
            .values()
            .any(|(_, waiting)| matches!(waiting, Waiting::List(_)))
    }

    /// Do what is due.
    pub fn go_on(&mut self, now: Instant) -> Result<(), String> {
        if self.answers_due().any(|at| at <= now) {
            return Err("it does not answer".to_owned());
        }
        if self.rest.is_some_and(|until| until <= now) {
            self.rest = None;
        }
        if self.rest.is_none() && !self.stale.is_empty() && !self.asks_for_lists() {
            for list in LISTS {
                if self.stale.remove(&list) {
                    let what = match list {
                        List::Server => Say::GetServerInfo,
                        List::Outputs => Say::GetSinkInfoList,
                        List::Inputs => Say::GetSourceInfoList,
                        List::Streams => Say::GetSinkInputInfoList,
                    };
                    self.say(&what, Waiting::List(list));
                }
            }
        }
        Ok(())
    }

    /// When [`Self::go_on`] has something to do again, if nothing comes.
    pub fn due(&self) -> Option<Instant> {
        let round = self.rest.filter(|_| !self.stale.is_empty());
        self.answers_due().chain(round).min()
    }

    /// When the answers have to be there. For the first there is no limit: until it
    /// comes there may be nobody but systemd, who holds the socket for a server.
    fn answers_due(&self) -> impl Iterator<Item = Instant> {
        self.waiting
            .values()
            .filter(|(_, waiting)| !matches!(waiting, Waiting::Auth))
            .map(|(since, _)| *since + ANSWER)
    }

    /// The state, if it may be a new one.
    pub fn news(&mut self) -> Option<AudioState> {
        if !std::mem::take(&mut self.news) {
            return None;
        }
        let devices = |devices: &[Device], default: &[u8]| {
            let mut all: Vec<AudioDevice> = devices
                .iter()
                .filter_map(|device| {
                    Some(AudioDevice {
                        // One that can't be said over D-Bus can't be asked for.
                        name: device.name.to_str().ok()?.to_owned(),
                        description: device.description.clone(),
                        form_factor: device.form_factor.clone(),
                        volume: percent(&device.volume),
                        muted: device.muted,
                        is_default: device.name.as_bytes() == default,
                    })
                })
                .collect();
            all.sort_by(|a, b| (&a.description, &a.name).cmp(&(&b.description, &b.name)));
            all
        };
        let mut streams: Vec<AudioStream> = self
            .streams
            .iter()
            .map(|stream| AudioStream {
                index: stream.index,
                app: stream.app.clone(),
                icon: stream.icon.clone(),
                title: stream.title.clone(),
                volume: percent(&stream.volume),
                muted: stream.muted,
            })
            .collect();
        streams.sort_by(|a, b| (&a.app, a.index).cmp(&(&b.app, b.index)));
        Some(AudioState {
            available: true,
            outputs: devices(&self.outputs, &self.default_output),
            inputs: devices(&self.inputs, &self.default_input),
            streams,
        })
    }

    fn device(&self, target: &Target) -> Option<&Device> {
        let (devices, name, default) = match target {
            Target::Output(name) => (&self.outputs, name, &self.default_output),
            Target::Input(name) => (&self.inputs, name, &self.default_input),
            Target::Stream(_) => return None,
        };
        let name = if name.is_empty() {
            default.as_slice()
        } else {
            name.as_bytes()
        };
        devices.iter().find(|device| device.name.as_bytes() == name)
    }

    pub fn asked(&mut self, ask: Ask<Command>) {
        if !self.started {
            let text = "the sound server does not answer";
            return ask.answer(Err(fail(SystemError::NotAvailable, text)));
        }
        if self.waiting.len() >= MAX_WAITING {
            return ask.answer(Err(fail(SystemError::Busy, "too much at once")));
        }
        if let Command::Volume(target, _) = &ask.command {
            let target = target.clone();
            let busy = self
                .waiting
                .values()
                .any(|(_, w)| matches!(w, Waiting::Volume(of, _) if *of == target));
            if busy {
                // A slider that is dragged. Its older places are of no use to
                // anybody, and so they have been seen to.
                if let Some(older) = self.volumes.insert(target, ask) {
                    older.answer(Ok(()));
                }
                return;
            }
            match self.command(&ask.command) {
                Some(say) => self.say(&say, Waiting::Volume(target, ask)),
                None => ask.answer(Err(not_there())),
            }
            return;
        }
        match self.command(&ask.command) {
            Some(say) => self.say(&say, Waiting::Command(ask)),
            None => ask.answer(Err(not_there())),
        }
    }

    /// `None` if there is no such thing.
    fn command(&self, command: &Command) -> Option<Say> {
        let stream = |index: &u32| self.streams.iter().find(|s| s.index == *index);
        Some(match command {
            Command::Volume(Target::Stream(index), to) => {
                Say::SetSinkInputVolume(SetStreamVolumeParams {
                    index: *index,
                    volume: scaled(&stream(index)?.volume, *to),
                })
            }
            Command::Mute(Target::Stream(index), mute) => {
                Say::SetSinkInputMute(SetStreamMuteParams {
                    index: stream(index)?.index,
                    mute: *mute,
                })
            }
            Command::Volume(target, to) => {
                let device = self.device(target)?;
                let params = SetDeviceVolumeParams {
                    device_index: Some(device.index),
                    device_name: None,
                    volume: scaled(&device.volume, *to),
                };
                match target {
                    Target::Input(_) => Say::SetSourceVolume(params),
                    _ => Say::SetSinkVolume(params),
                }
            }
            Command::Mute(target, mute) => {
                let params = SetDeviceMuteParams {
                    device_index: Some(self.device(target)?.index),
                    device_name: None,
                    mute: *mute,
                };
                match target {
                    Target::Input(_) => Say::SetSourceMute(params),
                    _ => Say::SetSinkMute(params),
                }
            }
            Command::Default(target) => {
                let name = self.device(target)?.name.clone();
                match target {
                    Target::Input(_) => Say::SetDefaultSource(name),
                    _ => Say::SetDefaultSink(name),
                }
            }
        })
    }
}

/// A list goes on to the end of its message.
fn all<T: TagStructRead>(
    reader: &mut TagStructReader<'_>,
) -> Result<impl Iterator<Item = T> + use<T>, ProtocolError> {
    let mut list = Vec::new();
    while reader.has_data_left()? {
        let one = reader.read()?;
        if list.len() < MAX_KEPT {
            list.push(one);
        }
    }
    Ok(list.into_iter())
}

fn garbled(err: ProtocolError) -> String {
    format!("it says what makes no sense: {err}")
}

fn not_there() -> Fail {
    fail(SystemError::NotFound, "there is no such device or stream")
}

fn refused(err: PulseError) -> Fail {
    let error = match err {
        PulseError::NoEntity => SystemError::NotFound,
        PulseError::AccessDenied => SystemError::Refused,
        PulseError::NotSupported | PulseError::NotImplemented => SystemError::NotSupported,
        PulseError::Busy => SystemError::Busy,
        _ => SystemError::Failed,
    };
    fail(error, format!("the sound server says no: {err}"))
}

fn described(description: Option<&CStr>, name: &CStr) -> String {
    readable(&description.unwrap_or(name).to_string_lossy())
}

fn property(props: &Props, prop: Prop) -> String {
    let value = props.get(prop).unwrap_or_default();
    // It ends with a NUL.
    let value = value.split(|b| *b == 0).next().unwrap_or_default();
    readable(&String::from_utf8_lossy(value))
}

fn loudest(volume: &ChannelVolume) -> u64 {
    let raw = volume.channels().iter().map(|v| u64::from(v.as_u32()));
    raw.max().unwrap_or(0)
}

/// The volume as the usual tools show it: that of the loudest channel.
fn percent(volume: &ChannelVolume) -> u32 {
    ((loudest(volume) * 100 + NORM / 2) / NORM) as u32
}

/// The same with the loudest channel at `percent`, and the others as far from
/// it as they were, which is the balance.
fn scaled(volume: &ChannelVolume, percent: u32) -> ChannelVolume {
    let to = (u64::from(percent.min(MAX_VOLUME)) * NORM + 50) / 100;
    let from = loudest(volume);
    let mut scaled = ChannelVolume::empty();
    for channel in volume.channels() {
        let raw = match u64::from(channel.as_u32()) {
            _ if from == 0 => to,
            raw => (raw * to + from / 2) / from,
        };
        scaled.push(Volume::from_u32_clamped(raw as u32));
    }
    scaled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(raw: &[u32]) -> ChannelVolume {
        let mut volume = ChannelVolume::empty();
        for raw in raw {
            volume.push(Volume::from_u32_clamped(*raw));
        }
        volume
    }

    /// Mutation check: scale without the cap, or set all channels alike.
    #[test]
    fn a_volume_keeps_its_balance_and_has_a_cap() {
        let left = volume(&[0x10000, 0x8000]);
        assert_eq!(percent(&left), 100);
        let half = scaled(&left, 50);
        assert_eq!(half.channels(), volume(&[0x8000, 0x4000]).channels());
        assert_eq!(percent(&scaled(&left, 4_000_000_000)), MAX_VOLUME);
        // From nothing, all channels alike.
        let up = scaled(&volume(&[0, 0]), 30);
        assert_eq!(percent(&up), 30);
        assert_eq!(up.channels()[0], up.channels()[1]);
        for to in 0..=MAX_VOLUME {
            assert_eq!(percent(&scaled(&left, to)), to);
        }
        assert_eq!(percent(&volume(&[])), 0);
        // The most that the protocol has.
        assert!(percent(&volume(&[u32::MAX])) > 3_000_000);
    }

    /// Whatever a server sends, it is an error or nothing, and not a panic.
    #[test]
    fn garbage_ends_the_session() {
        let now = Instant::now();
        let head = |length: u32, channel: u32| {
            let mut head = length.to_be_bytes().to_vec();
            head.extend(channel.to_be_bytes());
            head.extend([0; 12]);
            head
        };
        assert!(
            Session::new()
                .received(&head(u32::MAX, u32::MAX), now)
                .is_err()
        );
        let mut long = head(8, u32::MAX);
        long.extend([0xff; 8]);
        assert!(Session::new().received(&long, now).is_ok());
        // An answer to our first message, cut short.
        let mut cut = head(10, u32::MAX);
        cut.extend([b'L', 0, 0, 0, 2, b'L', 0, 0, 0, 0]);
        assert!(Session::new().received(&cut, now).is_err());
        // Byte by byte is as good as at once.
        let mut session = Session::new();
        for byte in &long {
            session.received(&[*byte], now).unwrap();
        }
        assert!(session.incoming.is_empty());
    }

    /// Mutation check: have no limit in `go_on`, or have one for the first answer.
    #[test]
    fn a_server_that_hangs_is_left_once_it_has_let_us_in() {
        let mut session = Session::new();
        let now = Instant::now();
        assert!(session.go_on(now + ANSWER * 100).is_ok());
        assert_eq!(session.due(), None);
        let mut said = Vec::new();
        let auth = AuthReply {
            version: VERSION,
            ..AuthReply::default()
        };
        pulse::write_reply_message(&mut said, 0, &auth, VERSION).unwrap();
        session.received(&said, now).unwrap();
        assert!(session.go_on(now).is_ok());
        let due = session.due().expect("an answer is due");
        assert!(session.go_on(due).is_err());
    }
}
