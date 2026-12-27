//! What a message has in its header may be of a later version of D-Bus than ours. Some buses pass
//! that on, so any program there can send it.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use icedtea_bus::{connect, connect_shared};
use zbus::connection::Builder;

const LONG: Duration = Duration::from_secs(10);
const PATH: &str = "/org/icedtea/Test";
const IFACE: &str = "org.icedtea.Test";

const CALL: u8 = 1;
const ANSWER: u8 = 2;
const SIGNAL: u8 = 4;

/// The fields of a header.
const OBJECT: u8 = 1;
const INTERFACE: u8 = 2;
const MEMBER: u8 = 3;
const ANSWERS: u8 = 5;
/// There is no such one.
const UNKNOWN: u8 = 200;

/// The other end, which says just what it is told to.
struct Raw(UnixStream);

impl Raw {
    /// Read a line of the greeting, and answer it.
    fn greeted(&mut self, start: &str, answer: &str) {
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            let mut byte = [0];
            self.0.read_exact(&mut byte).expect("a greeting");
            line.extend(byte);
        }
        let line = String::from_utf8(line).expect("text");
        let line = line.trim_start_matches('\0');
        assert!(line.starts_with(start), "{line:?}");
        self.0.write_all(answer.as_bytes()).expect("it listens");
    }

    /// Send a message without a body, whose header has these fields: texts, or a number.
    fn send(&mut self, kind: u8, serial: u32, texts: &[(u8, &str)], answers: Option<u32>) {
        let mut bytes = vec![b'l', kind, 0, 1, 0, 0, 0, 0];
        bytes.extend(serial.to_le_bytes());
        bytes.extend([0; 4]);
        let start = bytes.len();
        for (code, text) in texts {
            bytes.resize(bytes.len().next_multiple_of(8), 0);
            let signature = if *code == OBJECT { b'o' } else { b's' };
            bytes.extend([*code, 1, signature, 0]);
            let len = u32::try_from(text.len()).expect("a short text");
            bytes.extend(len.to_le_bytes());
            bytes.extend(text.as_bytes());
            bytes.push(0);
        }
        if let Some(serial) = answers {
            bytes.resize(bytes.len().next_multiple_of(8), 0);
            bytes.extend([ANSWERS, 1, b'u', 0]);
            bytes.extend(serial.to_le_bytes());
        }
        let len = u32::try_from(bytes.len() - start).expect("a short header");
        bytes[start - 4..start].copy_from_slice(&len.to_le_bytes());
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        self.0.write_all(&bytes).expect("it is there");
    }

    /// The kind, the serial and the body of the next message.
    fn next(&mut self) -> (u8, u32, Vec<u8>) {
        let mut start = [0; 16];
        self.0.read_exact(&mut start).expect("a message");
        let number = |at: usize| {
            let bytes = start[at..at + 4].try_into().expect("four of them");
            u32::from_le_bytes(bytes)
        };
        assert_eq!(start[0], b'l', "this machine has it the other way round");
        let body = usize::try_from(number(4)).expect("it fits");
        let fields = usize::try_from(number(12)).expect("it fits");
        let mut rest = vec![0; fields.next_multiple_of(8) + body];
        self.0.read_exact(&mut rest).expect("the rest of it");
        let body = rest.split_off(rest.len() - body);
        (start[1], number(8), body)
    }
}

fn pair() -> (UnixStream, Raw) {
    let (ours, theirs) = UnixStream::pair().expect("a pair");
    theirs.set_read_timeout(Some(LONG)).expect("a limit");
    (ours, Raw(theirs))
}

struct Number;

#[zbus::interface(name = "org.icedtea.Test")]
impl Number {
    fn number(&self) -> u32 {
        7
    }
}

// Mutation check: zbus 6.8.
#[test]
fn a_service_goes_on_after_a_header_field_that_it_does_not_know() {
    let (ours, mut raw) = pair();
    let server = Builder::unix_stream(ours).server(zbus::Guid::generate());
    let server = server.p2p().serve_at(PATH, Number);
    let server = std::thread::spawn(|| connect(server).expect("a server"));
    let user = rustix::process::getuid().as_raw().to_string();
    let user: String = user.bytes().map(|byte| format!("{byte:02x}")).collect();
    let hello = format!("\0AUTH EXTERNAL {user}\r\n");
    raw.0.write_all(hello.as_bytes()).expect("it listens");
    raw.greeted("OK ", "BEGIN\r\n");
    let server = server.join().expect("a server");

    let call = [(OBJECT, PATH), (INTERFACE, IFACE), (MEMBER, "Number")];
    let odd = [&call[..], &[(UNKNOWN, "what is this")]].concat();
    // It is asked all the same, as if the field were not there.
    for (serial, fields) in [(1, &odd[..]), (2, &call)] {
        raw.send(CALL, serial, fields, None);
        let (kind, _, body) = raw.next();
        assert_eq!((kind, body), (ANSWER, 7u32.to_le_bytes().to_vec()));
    }
    assert!(!server.is_closed());
}

// Mutation check: zbus 6.8.
#[test]
fn who_waits_for_an_answer_gets_it_after_such_a_field() {
    let (ours, mut raw) = pair();
    let bus = std::thread::spawn(move || {
        raw.greeted("AUTH", &format!("OK {}\r\n", zbus::Guid::generate()));
        raw.greeted("NEGOTIATE_UNIX_FD", "AGREE_UNIX_FD\r\n");
        raw.greeted("BEGIN", "");
        let (kind, asked, _) = raw.next();
        assert_eq!(kind, CALL);
        let signal = [
            (OBJECT, PATH),
            (INTERFACE, IFACE),
            (MEMBER, "Changed"),
            (UNKNOWN, "what is this"),
        ];
        raw.send(SIGNAL, 1, &signal, None);
        raw.send(ANSWER, 2, &[], Some(asked));
        raw
    });
    let client = Builder::unix_stream(ours).p2p().method_timeout(LONG);
    let client = connect_shared(client).expect("a client");
    let answer = client.call_method(None::<&str>, PATH, Some(IFACE), "Number", &());
    answer.expect("an answer");
    let _raw = bus.join().expect("the other end");
    assert!(!client.is_closed());
}
