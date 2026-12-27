//! Why a command was not done, on its way to the client.

use icedtea_contract::system::{SystemError, readable};
use zbus::message::{Header, Message};
use zbus::names::ErrorName;

/// A [`SystemError`] and a sentence. The sentence can end up in a log or on the
/// screen, so it never has a passphrase or a code in it: an upstream's own words
/// are only in it where the call had no secret to repeat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fail {
    pub error: SystemError,
    pub text: String,
}

pub fn fail(error: SystemError, text: impl Into<String>) -> Fail {
    Fail {
        error,
        text: text.into(),
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.text)
    }
}

impl std::error::Error for Fail {}

impl zbus::DBusError for Fail {
    fn create_reply(&self, call: &Header<'_>) -> zbus::Result<Message> {
        Message::error(call, self.error.name()).build(&(self.text.as_str(),))
    }

    fn name(&self) -> ErrorName<'_> {
        ErrorName::from_static_str_unchecked(self.error.name())
    }

    fn description(&self) -> Option<&str> {
        Some(&self.text)
    }
}

/// What an upstream's refusal means. `secret`: the call had one in it, so its
/// words are left out.
pub fn from_upstream(err: &zbus::Error, secret: bool) -> Fail {
    let Some((name, text)) = icedtea_bus::answered(err) else {
        return fail(SystemError::Failed, "the call failed");
    };
    let name = name.as_str();
    let error = match name.rsplit('.').next().unwrap_or_default() {
        "PermissionDenied"
        | "AccessDenied"
        | "NotAuthorized"
        | "AuthenticationRejected"
        | "AuthenticationCanceled"
        | "AuthenticationFailed"
        | "NotYourDevice"
        | "InteractiveAuthorizationRequired"
        | "Rejected" => SystemError::Refused,
        "UnknownObject"
        | "UnknownConnection"
        | "UnknownDevice"
        | "DoesNotExist"
        | "ConnectionNotActive" => SystemError::NotFound,
        "InProgress" | "AlreadyActive" | "AlreadyEnabledOrDisabled" | "NotAllowed" => {
            SystemError::Busy
        }
        "ServiceUnknown" | "NameHasNoOwner" | "NoReply" | "Disconnected" => {
            SystemError::NotAvailable
        }
        "AuthenticationTimeout" | "Timeout" | "TimedOut" => SystemError::TimedOut,
        "NotSupported" => SystemError::NotSupported,
        _ => SystemError::Failed,
    };
    let text = match text {
        Some(text) if !secret => format!("{}: {}", readable(name), readable(text)),
        _ => readable(name),
    };
    Fail { error, text }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_refusal_means() {
        let of = |name: &'static str| {
            let msg = Message::method_call("/", "M").build(&()).unwrap();
            let name = ErrorName::from_static_str_unchecked(name).into();
            from_upstream(&zbus::Error::MethodError(name, None, msg), false).error
        };
        // The other device hung up, or took the code for wrong.
        assert_eq!(
            of("org.bluez.Error.AuthenticationFailed"),
            SystemError::Refused
        );
        assert_eq!(of("org.bluez.Error.InProgress"), SystemError::Busy);
        assert_eq!(
            of("org.freedesktop.NetworkManager.AlreadyEnabledOrDisabled"),
            SystemError::Busy
        );
        assert_eq!(of("org.example.Whatever"), SystemError::Failed);
    }

    /// Mutation check: look at `MethodError` alone.
    #[test]
    fn a_refusal_that_zbus_knows_means_the_same() {
        let refusal = |secret| {
            let err = zbus::fdo::Error::AccessDenied("not hunter2".to_owned());
            from_upstream(&zbus::Error::from(err), secret)
        };
        assert_eq!(refusal(false).error, SystemError::Refused);
        assert!(refusal(false).text.contains("hunter2"));
        assert_eq!(refusal(true).error, SystemError::Refused);
        assert!(!refusal(true).text.contains("hunter2"));
    }
}
