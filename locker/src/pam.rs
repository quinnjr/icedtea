//! libpam: the few functions of it that are needed, declared by hand, as that lets an answer go
//! straight into the memory that libpam clears and frees. Their interface has not changed in
//! decades. This and nothing else of the locker has a password outside of [`crate::secret`].

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::marker::{PhantomData, PhantomPinned};
use std::path::Path;
use std::ptr::null_mut;

pub const SUCCESS: c_int = 0;
const BUF_ERR: c_int = 5;
const PERM_DENIED: c_int = 6;
const AUTH_ERR: c_int = 7;
const USER_UNKNOWN: c_int = 10;
const MAXTRIES: c_int = 11;
const CONV_ERR: c_int = 19;
const ABORT: c_int = 26;

const PROMPT_ECHO_OFF: c_int = 1;
const PROMPT_ECHO_ON: c_int = 2;
const ERROR_MSG: c_int = 3;
const TEXT_INFO: c_int = 4;
/// The most messages at once (`PAM_MAX_NUM_MSG`).
const MOST_MESSAGES: usize = 32;

const REFRESH_CRED: c_int = 0x10;

#[repr(C)]
struct Handle {
    _opaque: [u8; 0],
    _pinned: PhantomData<(*mut u8, PhantomPinned)>,
}

#[repr(C)]
struct Message {
    style: c_int,
    text: *const c_char,
}

#[repr(C)]
struct Response {
    text: *mut c_char,
    code: c_int,
}

#[repr(C)]
struct Conversation {
    call: extern "C" fn(c_int, *const *const Message, *mut *mut Response, *mut c_void) -> c_int,
    data: *mut c_void,
}

#[link(name = "pam")]
unsafe extern "C" {
    fn pam_start(
        service: *const c_char,
        user: *const c_char,
        conversation: *const Conversation,
        handle: *mut *mut Handle,
    ) -> c_int;
    fn pam_start_confdir(
        service: *const c_char,
        user: *const c_char,
        conversation: *const Conversation,
        directory: *const c_char,
        handle: *mut *mut Handle,
    ) -> c_int;
    fn pam_end(handle: *mut Handle, status: c_int) -> c_int;
    fn pam_authenticate(handle: *mut Handle, flags: c_int) -> c_int;
    fn pam_acct_mgmt(handle: *mut Handle, flags: c_int) -> c_int;
    fn pam_setcred(handle: *mut Handle, flags: c_int) -> c_int;
}

/// Whoever answers what PAM asks. `None` ends the conversation, and with it the try.
pub trait Talk {
    /// `give` it the answer.
    fn ask(&mut self, echo: bool, text: String, give: &mut dyn FnMut(&[u8])) -> Option<()>;
    fn tell(&mut self, is_error: bool, text: String) -> Option<()>;
}

/// A conversation with PAM about one user.
pub struct Pam<T> {
    handle: *mut Handle,
    /// What the last call said, which modules are told at the end.
    status: c_int,
    /// Both are where libpam was told that they are.
    _conversation: Box<Conversation>,
    talk: *mut T,
}

impl<T: Talk> Pam<T> {
    /// `Err` has libpam's code. `directory` has the services if they are not where they usually
    /// are.
    pub fn start(
        service: &CStr,
        user: &CStr,
        directory: Option<&Path>,
        talk: T,
    ) -> Result<Self, c_int> {
        use std::os::unix::ffi::OsStrExt as _;
        let directory = match directory {
            Some(path) => Some(CString::new(path.as_os_str().as_bytes()).map_err(|_| ABORT)?),
            None => None,
        };
        let talk = Box::into_raw(Box::new(talk));
        let conversation = Box::new(Conversation {
            call: converse::<T>,
            data: talk.cast(),
        });
        let mut started = Self {
            handle: null_mut(),
            status: SUCCESS,
            _conversation: conversation,
            talk,
        };
        let (service, user) = (service.as_ptr(), user.as_ptr());
        let conversation = &raw const *started._conversation;
        // SAFETY: each string outlives the call, and what it keeps, the conversation and its data,
        // are freed after the handle was given back.
        let status = unsafe {
            match &directory {
                Some(directory) => pam_start_confdir(
                    service,
                    user,
                    conversation,
                    directory.as_ptr(),
                    &raw mut started.handle,
                ),
                None => pam_start(service, user, conversation, &raw mut started.handle),
            }
        };
        match status {
            SUCCESS if !started.handle.is_null() => Ok(started),
            SUCCESS => Err(ABORT),
            status => Err(status),
        }
    }

    /// Whether it is the user, by what the service asks.
    pub fn authenticate(&mut self) -> c_int {
        // SAFETY: the handle is that of a start that went well.
        self.status = unsafe { pam_authenticate(self.handle, 0) };
        self.status
    }

    /// Whether they may log in.
    pub fn account(&mut self) -> c_int {
        // SAFETY: as above.
        self.status = unsafe { pam_acct_mgmt(self.handle, 0) };
        self.status
    }

    /// Have what they got at the login last longer.
    pub fn refresh(&mut self) -> c_int {
        // SAFETY: as above.
        self.status = unsafe { pam_setcred(self.handle, REFRESH_CRED) };
        self.status
    }
}

impl<T> Drop for Pam<T> {
    fn drop(&mut self) {
        // SAFETY: the handle is given back once, and what it refers to is freed after that.
        unsafe {
            if !self.handle.is_null() {
                pam_end(self.handle, self.status);
            }
            drop(Box::from_raw(self.talk));
        }
    }
}

/// Whether this code is about the password or the user, and not about PAM.
pub fn is_refusal(status: c_int) -> bool {
    matches!(status, AUTH_ERR | USER_UNKNOWN | PERM_DENIED | MAXTRIES)
}

/// Answers that libpam has not taken over.
struct Answers {
    all: *mut Response,
    count: usize,
}

impl Answers {
    fn new(count: usize) -> Option<Self> {
        // SAFETY: it has no conditions. A response of zeros is an empty one.
        let all = unsafe { libc::calloc(count, size_of::<Response>()) };
        (!all.is_null()).then(|| Self {
            all: all.cast(),
            count,
        })
    }

    /// Put `text` in the memory that is libpam's to clear and free.
    fn set(&mut self, index: usize, text: &[u8]) -> Option<()> {
        // It would end there.
        if text.contains(&0) || index >= self.count {
            return None;
        }
        // SAFETY: there is room for `text` and the zero behind it, which `calloc` has put there,
        // and for the answer with this index.
        unsafe {
            let copy = libc::calloc(text.len() + 1, 1).cast::<u8>();
            if copy.is_null() {
                return None;
            }
            copy.copy_from_nonoverlapping(text.as_ptr(), text.len());
            (*self.all.add(index)).text = copy.cast();
        }
        Some(())
    }

    fn hand_over(self) -> *mut Response {
        std::mem::ManuallyDrop::new(self).all
    }
}

impl Drop for Answers {
    fn drop(&mut self) {
        // SAFETY: they are ours still, each text has a zero at its end, and all are from `calloc`.
        unsafe {
            for index in 0..self.count {
                let text = (*self.all.add(index)).text;
                if !text.is_null() {
                    libc::explicit_bzero(text.cast(), libc::strlen(text));
                    libc::free(text.cast());
                }
            }
            libc::free(self.all.cast());
        }
    }
}

/// What libpam calls. A panic in here ends the process, as it cannot leave a function of C.
extern "C" fn converse<T: Talk>(
    count: c_int,
    messages: *const *const Message,
    responses: *mut *mut Response,
    data: *mut c_void,
) -> c_int {
    let count = match usize::try_from(count) {
        Ok(count @ 1..=MOST_MESSAGES) => count,
        _ => return CONV_ERR,
    };
    if messages.is_null() || responses.is_null() || data.is_null() {
        return CONV_ERR;
    }
    // SAFETY: `data` is what `Pam::start` gave, which nothing else uses while PAM runs.
    let talk = unsafe { &mut *data.cast::<T>() };
    let Some(mut answers) = Answers::new(count) else {
        return BUF_ERR;
    };
    for index in 0..count {
        // SAFETY: Linux-PAM gives an array of `count` pointers to messages, whose texts, if there
        // are any, end with a zero.
        let (style, text) = unsafe {
            let Some(message) = (*messages.add(index)).as_ref() else {
                return CONV_ERR;
            };
            let text = match message.text {
                text if text.is_null() => String::new(),
                text => CStr::from_ptr(text).to_string_lossy().into_owned(),
            };
            (message.style, text)
        };
        let done = match style {
            PROMPT_ECHO_OFF | PROMPT_ECHO_ON => {
                let mut is_given = None;
                let mut give = |text: &[u8]| is_given = answers.set(index, text);
                talk.ask(style == PROMPT_ECHO_ON, text, &mut give)
                    .and(is_given)
            }
            ERROR_MSG | TEXT_INFO => talk.tell(style == ERROR_MSG, text),
            _ => None,
        };
        if done.is_none() {
            return CONV_ERR;
        }
    }
    // SAFETY: libpam has a place there for them, and frees them from now on.
    unsafe {
        *responses = answers.hand_over();
    }
    SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers with the next of these, and notes what it was asked and told.
    #[derive(Default)]
    struct Script {
        answers: Vec<Vec<u8>>,
        heard: Vec<String>,
    }

    impl Talk for Script {
        fn ask(&mut self, echo: bool, text: String, give: &mut dyn FnMut(&[u8])) -> Option<()> {
            self.heard.push(format!("{echo} {text}"));
            if self.answers.is_empty() {
                return None;
            }
            give(&self.answers.remove(0));
            Some(())
        }

        fn tell(&mut self, is_error: bool, text: String) -> Option<()> {
            self.heard.push(format!("{is_error}: {text}"));
            Some(())
        }
    }

    /// What libpam gets for these messages.
    fn converse_with(script: &mut Script, said: &[(c_int, &CStr)]) -> Result<Vec<Vec<u8>>, c_int> {
        let messages: Vec<_> = said
            .iter()
            .map(|(style, text)| Message {
                style: *style,
                text: text.as_ptr(),
            })
            .collect();
        let pointers: Vec<_> = messages.iter().map(|message| &raw const *message).collect();
        let mut responses = null_mut();
        let count = c_int::try_from(said.len()).expect("a count");
        let data = (&raw mut *script).cast();
        let status = converse::<Script>(count, pointers.as_ptr(), &raw mut responses, data);
        if status != SUCCESS {
            assert!(responses.is_null(), "libpam would free them");
            return Err(status);
        }
        let mut answers = Vec::new();
        // SAFETY: there is one for each message, and all of it is from `calloc`.
        unsafe {
            for index in 0..said.len() {
                let text = (*responses.add(index)).text;
                answers.push(match text.is_null() {
                    true => Vec::new(),
                    false => CStr::from_ptr(text).to_bytes().to_vec(),
                });
                libc::free(text.cast());
            }
            libc::free(responses.cast());
        }
        Ok(answers)
    }

    #[test]
    fn each_question_gets_its_answer() {
        let long = vec![b'x'; 512];
        let mut script = Script {
            answers: vec![
                b"one".to_vec(),
                Vec::new(),
                b"\xff\xfe".to_vec(),
                long.clone(),
            ],
            heard: Vec::new(),
        };
        let said = [
            (TEXT_INFO, c"look"),
            (PROMPT_ECHO_OFF, c"password"),
            (PROMPT_ECHO_OFF, c"nothing"),
            (ERROR_MSG, c"\xff"),
            (PROMPT_ECHO_ON, c"name"),
            (PROMPT_ECHO_OFF, c"long"),
        ];
        let answers = converse_with(&mut script, &said).expect("answers");
        let none = Vec::new;
        let expected = [
            none(),
            b"one".to_vec(),
            none(),
            none(),
            b"\xff\xfe".to_vec(),
            long,
        ];
        assert_eq!(answers, expected);
        let heard = [
            "false: look",
            "false password",
            "false nothing",
            "true: \u{fffd}",
            "true name",
            "false long",
        ];
        assert_eq!(script.heard, heard);
    }

    /// None of these leaves libpam with something to go on with.
    #[test]
    fn a_conversation_that_cannot_go_on_ends() {
        let question = (PROMPT_ECHO_OFF, c"password");
        for (said, answers) in [
            (&[question][..], &[][..]),
            (&[question, question], &[b"one".to_vec()]),
            (&[question], &[b"a\0b".to_vec()]),
            (&[(7, c"binary")], &[]),
            (&[(0, c"")], &[]),
            (&[], &[]),
            (&[(TEXT_INFO, c"x"); MOST_MESSAGES + 1], &[]),
        ] {
            let mut script = Script {
                answers: answers.to_vec(),
                heard: Vec::new(),
            };
            assert_eq!(converse_with(&mut script, said), Err(CONV_ERR));
        }
    }

    // Mutation check: any code but that of success is none.
    #[test]
    fn what_pam_says_is_passed_on() {
        let directory = tempfile::tempdir().expect("a directory");
        for (module, expected) in [
            ("pam_permit.so", SUCCESS),
            ("pam_deny.so", AUTH_ERR),
            ("pam_debug.so auth=perm_denied", PERM_DENIED),
            ("pam_debug.so auth=maxtries", MAXTRIES),
            ("pam_debug.so auth=user_unknown", USER_UNKNOWN),
            ("pam_debug.so auth=authinfo_unavail", 9),
            ("pam_debug.so auth=acct_expired", 13),
        ] {
            let file = directory.path().join("test");
            std::fs::write(&file, format!("auth required {module}\n")).expect("write");
            let directory = Some(directory.path());
            let mut pam = Pam::start(c"test", c"root", directory, Script::default()).ok();
            let status = pam.as_mut().expect("it starts").authenticate();
            assert_eq!(status, expected, "{module}");
            let is_refused = [AUTH_ERR, PERM_DENIED, MAXTRIES, USER_UNKNOWN].contains(&expected);
            assert_eq!(is_refusal(status), is_refused);
        }
    }
}
