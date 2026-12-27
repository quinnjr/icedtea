//! What the locker and `--ask` say to each other: one packet a message, a tag and then text.
//!
//! Neither trusts the other: what is not one of these, or is too long, ends the try.

use std::io::{self, IoSlice};
use std::os::fd::AsFd;

use rustix::net::{RecvFlags, SendAncillaryBuffer, SendFlags};
use zeroize::Zeroizing;

use crate::secret::MOST;

/// The most characters of a line of PAM's that are shown.
const LONGEST_LINE: usize = 200;

const READY: u8 = 1;
const HIDDEN: u8 = 2;
const ECHO: u8 = 3;
const INFO: u8 = 4;
const ERROR: u8 = 5;
const YES: u8 = 6;
const WRONG: u8 = 7;
const FAILED: u8 = 8;
const ANSWER: u8 = 9;
const BARRED: u8 = 10;

/// Why PAM did not say yes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum No {
    /// Of the password, or who gave it.
    Wrong,
    /// The account is locked for now, as PAM has said. Of the password nothing is known.
    Barred,
    /// It could not be checked.
    Failed,
}

/// What `--ask` says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Said {
    /// It runs, and has done nothing yet.
    Ready,
    Prompt {
        echo: bool,
        text: String,
    },
    Info(String),
    Error(String),
    Yes,
    No(No),
}

/// One line that shows as what it is: nothing in it has what follows run the other way.
pub fn plain(text: &str) -> String {
    let turns = |c: &char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let ends_line = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    let plain = |c: char| if ends_line(c) { ' ' } else { c };
    let mut all = text.chars().filter(|c| !turns(c)).map(plain);
    let mut line: String = all.by_ref().take(LONGEST_LINE).collect();
    if all.next().is_some() {
        line.pop();
        line.push('…');
    }
    line
}

impl Said {
    pub fn send(&self, socket: impl AsFd) -> io::Result<()> {
        let (tag, text) = match self {
            Self::Ready => (READY, ""),
            Self::Prompt { echo: false, text } => (HIDDEN, text.as_str()),
            Self::Prompt { echo: true, text } => (ECHO, text.as_str()),
            Self::Info(text) => (INFO, text.as_str()),
            Self::Error(text) => (ERROR, text.as_str()),
            Self::Yes => (YES, ""),
            Self::No(No::Wrong) => (WRONG, ""),
            Self::No(No::Barred) => (BARRED, ""),
            Self::No(No::Failed) => (FAILED, ""),
        };
        send(
            socket,
            tag,
            &text.as_bytes()[..text.floor_char_boundary(MOST)],
        )
    }

    /// `None` if it is none.
    pub fn decode(packet: &[u8]) -> Option<Self> {
        let (tag, text) = packet.split_first()?;
        if text.len() > MOST {
            return None;
        }
        let line = || str::from_utf8(text).ok().map(plain);
        match *tag {
            HIDDEN | ECHO => Some(Self::Prompt {
                echo: *tag == ECHO,
                text: line()?,
            }),
            INFO => Some(Self::Info(line()?)),
            ERROR => Some(Self::Error(line()?)),
            _ if !text.is_empty() => None,
            READY => Some(Self::Ready),
            YES => Some(Self::Yes),
            WRONG => Some(Self::No(No::Wrong)),
            BARRED => Some(Self::No(No::Barred)),
            FAILED => Some(Self::No(No::Failed)),
            _ => None,
        }
    }

    /// The next one, without waiting for it. What is none is [`io::ErrorKind::InvalidData`], and
    /// the end of the other side [`io::ErrorKind::UnexpectedEof`].
    pub fn receive(socket: impl AsFd) -> io::Result<Self> {
        let mut packet = Packet::new();
        let packet = packet.receive(socket, RecvFlags::DONTWAIT)?;
        Self::decode(packet).ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
}

/// Room for the longest message, and a byte more, by which one that is longer is known. It is
/// cleared when it goes.
pub struct Packet(Zeroizing<[u8; MOST + 2]>);

impl Packet {
    pub fn new() -> Self {
        Self(Zeroizing::new([0; MOST + 2]))
    }

    fn receive(&mut self, socket: impl AsFd, flags: RecvFlags) -> io::Result<&[u8]> {
        let read = loop {
            match rustix::net::recv(&socket, &mut self.0[..], flags) {
                Err(rustix::io::Errno::INTR) => {}
                read => break read?.0,
            }
        };
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(&self.0[..read])
    }

    /// Wait for an answer.
    pub fn answer(&mut self, socket: impl AsFd) -> io::Result<&[u8]> {
        match self.receive(socket, RecvFlags::empty())? {
            [ANSWER, text @ ..] if text.len() <= MOST => Ok(text),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

/// Send an answer from where it is.
pub fn answer(socket: impl AsFd, text: &[u8]) -> io::Result<()> {
    send(socket, ANSWER, text)
}

fn send(socket: impl AsFd, tag: u8, text: &[u8]) -> io::Result<()> {
    let parts = [IoSlice::new(std::slice::from_ref(&tag)), IoSlice::new(text)];
    let mut none = SendAncillaryBuffer::default();
    // Not one of the two waits for the other to read: there is room for far more than is said.
    let flags = SendFlags::NOSIGNAL | SendFlags::DONTWAIT;
    rustix::net::sendmsg(socket, &parts, &mut none, flags)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (rustix::fd::OwnedFd, rustix::fd::OwnedFd) {
        crate::child::socket_pair().expect("a pair of sockets")
    }

    #[test]
    fn each_message_arrives_as_it_was_sent() {
        let (here, there) = pair();
        let text = "Prüfung ✓".to_string();
        for said in [
            Said::Ready,
            Said::Prompt {
                echo: false,
                text: text.clone(),
            },
            Said::Prompt {
                echo: true,
                text: String::new(),
            },
            Said::Info(text.clone()),
            Said::Error(text),
            Said::Yes,
            Said::No(No::Wrong),
            Said::No(No::Barred),
            Said::No(No::Failed),
        ] {
            said.send(&here).expect("send");
            assert_eq!(Said::receive(&there).expect("receive"), said);
        }
        let nothing = Said::receive(&there).expect_err("nothing there");
        assert_eq!(nothing.kind(), io::ErrorKind::WouldBlock);
        drop(here);
        let end = Said::receive(&there).expect_err("the end");
        assert_eq!(end.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn an_answer_has_512_bytes_at_most() {
        let (here, there) = pair();
        for len in [0, 1, MOST] {
            answer(&here, &vec![b'x'; len]).expect("send");
            assert_eq!(Packet::new().answer(&there).expect("receive").len(), len);
        }
        answer(&here, &[b'x'; MOST + 1]).expect("send");
        assert!(Packet::new().answer(&there).is_err());
        answer(&here, &[b'x'; 4 * MOST]).expect("send");
        assert!(Packet::new().answer(&there).is_err());
        Said::Yes.send(&here).expect("send");
        assert!(Packet::new().answer(&there).is_err());
    }

    /// A line is one line, and what is long is cut at a character.
    #[test]
    fn text_is_one_line_and_not_too_long() {
        let (here, there) = pair();
        Said::Info("a\nb\u{1b}[1m\u{85}".to_string())
            .send(&here)
            .expect("send");
        let line = Said::Info("a b [1m ".to_string());
        assert_eq!(Said::receive(&there).expect("receive"), line);
        Said::Info("€".repeat(MOST)).send(&here).expect("send");
        let line = Said::Info("€".repeat(MOST / 3));
        assert_eq!(Said::receive(&there).expect("receive"), line);
    }

    // Mutation checks: leave out either range, or the length.
    #[test]
    fn a_line_neither_turns_around_nor_goes_on_for_ever() {
        let decode = |text: &str| Said::decode(&[&[INFO], text.as_bytes()].concat());
        for turn in ['\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}'] {
            let line = Said::Info("ab עב".to_string());
            assert_eq!(decode(&format!("a{turn}b עב")), Some(line));
        }
        for end in ['\u{2028}', '\u{2029}', '\n', '\u{85}'] {
            let line = Said::Info("a b".to_string());
            assert_eq!(decode(&format!("a{end}b")), Some(line));
        }
        let long = "x".repeat(200);
        assert_eq!(decode(&long), Some(Said::Info(long.clone())));
        let cut = format!("{}…", "x".repeat(199));
        assert_eq!(decode(&format!("{long}x")), Some(Said::Info(cut)));
    }

    /// Every packet of up to two bytes, and long ones: none is a yes but the one.
    #[test]
    fn only_one_packet_is_a_yes() {
        let mut packets: Vec<Vec<u8>> = vec![Vec::new()];
        packets.extend((0..=u8::MAX).map(|tag| vec![tag]));
        packets.extend((0..=u16::MAX).map(|two| two.to_le_bytes().to_vec()));
        packets.extend((0..=u8::MAX).map(|tag| [&[tag][..], &[b'x'; MOST + 1]].concat()));
        for packet in packets {
            let is_yes = Said::decode(&packet) == Some(Said::Yes);
            assert_eq!(is_yes, packet == [YES], "{:?}", packet.first());
            assert!(packet.len() <= MOST + 1 || Said::decode(&packet).is_none());
        }
        assert_eq!(Said::decode(&[INFO, 0xff]), None, "not UTF-8");
    }
}
