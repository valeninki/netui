//! Reads the errors of zbus.
//!
//! An error reply is a `zbus::Error::FDO` if the D-Bus specification has its name, and a
//! `MethodError` otherwise. Whoever looks for only one of them misses replies, so everything
//! that depends on the name of an error asks here.

use zbus::{DBusError, Error, names::ErrorName};

/// The name of an error reply and its text, if it has one. `None` if the call failed without a
/// reply.
pub fn reply(error: &Error) -> Option<(ErrorName<'_>, Option<&str>)> {
    match error {
        Error::MethodError(name, text, _) => Some((name.as_ref(), text.as_deref())),
        // zbus stores an empty text if there is none.
        Error::FDO(error) => {
            let text = error.description().filter(|text| !text.is_empty());
            Some((error.name(), text))
        }
        _ => None,
    }
}

/// Whether `error` is an error reply with this name.
pub fn is(error: &Error, name: &str) -> bool {
    reply(error).is_some_and(|(reply, _)| reply.as_str() == name)
}

/// What to tell the user. zbus words some of its errors differently from one version to the next.
pub fn text(error: &Error) -> String {
    if let Some((name, text)) = reply(error) {
        return format!("{name}: {}", text.unwrap_or("no details"));
    }
    match error {
        Error::Connection(error, address) => {
            format!("Failed to connect to address `{address}`: {error}")
        }
        error => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::{io, sync::Arc};

    use zbus::Message;

    use super::*;

    fn error_reply(name: &str, text: Option<&str>) -> Error {
        let call = Message::method_call("/", "Call").build(&()).unwrap();
        let reply = Message::error(&call.header(), name);
        let reply = match text {
            Some(text) => reply.build(&text),
            None => reply.build(&()),
        };
        reply.unwrap().into()
    }

    /// The first name is in the D-Bus specification, the second is not.
    #[test]
    fn a_reply_is_read_whichever_type_zbus_has_for_its_name() {
        for name in [
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.resolve1.NoSuchLink",
        ] {
            let error = error_reply(name, Some("gone"));
            let (found, message) = reply(&error).unwrap();
            assert_eq!((found.as_str(), message), (name, Some("gone")));
            assert!(is(&error, name));
            assert!(!is(&error, "org.freedesktop.DBus.Error.Failed"));
            assert_eq!(text(&error), format!("{name}: gone"));

            let error = error_reply(name, None);
            assert_eq!(reply(&error).unwrap().1, None);
            assert_eq!(text(&error), format!("{name}: no details"));
        }
    }

    #[test]
    fn a_failure_without_a_reply_has_no_name() {
        let refused = Arc::new(io::Error::other("refused"));
        let address = "unix:path=/bus".parse().unwrap();
        let error = Error::Connection(refused, Box::new(address));

        assert!(reply(&error).is_none());
        assert_eq!(
            text(&error),
            "Failed to connect to address `unix:path=/bus`: refused"
        );
        assert_eq!(text(&Error::InvalidReply), "Invalid D-Bus method reply");
    }
}
