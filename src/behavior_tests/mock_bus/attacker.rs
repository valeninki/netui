//! Another user of the bus, who sends messages that zbus itself would never write. The tests of
//! netui-helper use this file as well.
//!
//! The bytes are written by hand, so that they stay the same whatever zbus does.

use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
};

use super::daemon::{CALL_TIMEOUT, PrivateBus};

const METHOD_CALL: u8 = 1;
const METHOD_RETURN: u8 = 2;
const NO_REPLY_EXPECTED: u8 = 0x1;

/// What is new to the receiver of a message. The specification says to ignore both.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unknown {
    /// A header field with a code that has no meaning yet. Only dbus-broker passes it on.
    Field,
    /// A flag that has no meaning yet.
    Flag,
}

const FLAG: u8 = 0x80;
const FIELD_CODE: u8 = 200;
const FIELD_VALUE: &str = "from the future";

pub struct Attacker {
    socket: UnixStream,
    /// Its own unique name.
    name: String,
    serial: u32,
}

/// A message as it was received.
struct Received(Vec<u8>);

impl Received {
    fn message_type(&self) -> u8 {
        self.0[1]
    }

    fn has(&self, unknown: Unknown) -> bool {
        match unknown {
            Unknown::Flag => self.0[2] & FLAG != 0,
            Unknown::Field => {
                let value = FIELD_VALUE.as_bytes();
                self.0.windows(value.len()).any(|bytes| bytes == value)
            }
        }
    }
}

impl Attacker {
    pub fn connect(bus: &PrivateBus) -> Self {
        let path = bus
            .address
            .strip_prefix("unix:path=")
            .and_then(|rest| rest.split(',').next())
            .expect("a socket path");
        let mut socket = UnixStream::connect(path).expect("bus socket");
        socket
            .set_read_timeout(Some(CALL_TIMEOUT))
            .expect("socket option");

        // The bus asks the kernel who this is.
        socket
            .write_all(b"\0AUTH EXTERNAL\r\nDATA\r\n")
            .expect("authentication");
        let mut answer = Vec::new();
        while !answer.windows(3).any(|bytes| bytes == b"OK ") || !answer.ends_with(b"\r\n") {
            let mut byte = [0];
            socket.read_exact(&mut byte).expect("authentication");
            answer.push(byte[0]);
        }
        socket.write_all(b"BEGIN\r\n").expect("authentication");

        let mut attacker = Self {
            socket,
            name: String::new(),
            serial: 0,
        };
        let hello = attacker.ask_bus("Hello");
        // The answer ends with the name and a zero.
        let start = hello.0.len() - usize::try_from(le_u32(&hello.0, 4)).expect("length") + 4;
        attacker.name = String::from_utf8(hello.0[start..hello.0.len() - 1].into()).expect("name");
        attacker
    }

    /// Sends a call with something `unknown` in its header to `target`. Once this returns, the
    /// bus has passed it on.
    ///
    /// The attacker first sends one to itself. If the bus removes what is unknown, this panics,
    /// because the attack would never arrive.
    pub fn send(&mut self, unknown: Unknown, target: &str) {
        for destination in [self.name.clone(), target.to_owned()] {
            self.write(
                &destination,
                "org.freedesktop.DBus.Peer",
                "Ping",
                NO_REPLY_EXPECTED,
                Some(unknown),
            );
            if destination == self.name {
                let own = self.wait_for(METHOD_CALL);
                assert!(own.has(unknown), "the bus does not pass on {unknown:?}");
            }
        }
        // The bus takes the messages of one sender in order.
        self.ask_bus("GetId");
    }

    fn ask_bus(&mut self, member: &str) -> Received {
        let bus = "org.freedesktop.DBus";
        self.write(bus, bus, member, 0, None);
        self.wait_for(METHOD_RETURN)
    }

    fn write(
        &mut self,
        destination: &str,
        interface: &str,
        member: &str,
        flags: u8,
        unknown: Option<Unknown>,
    ) {
        let mut fields = Vec::new();
        push_field(&mut fields, 1, b'o', "/org/freedesktop/DBus");
        push_field(&mut fields, 2, b's', interface);
        push_field(&mut fields, 3, b's', member);
        push_field(&mut fields, 6, b's', destination);
        if unknown == Some(Unknown::Field) {
            push_field(&mut fields, FIELD_CODE, b's', FIELD_VALUE);
        }
        let flags = match unknown {
            Some(Unknown::Flag) => flags | FLAG,
            _ => flags,
        };

        self.serial += 1;
        let mut message = vec![b'l', METHOD_CALL, flags, 1];
        message.extend(0_u32.to_le_bytes());
        message.extend(self.serial.to_le_bytes());
        message.extend(u32::try_from(fields.len()).expect("length").to_le_bytes());
        message.extend(fields);
        pad(&mut message, 8);
        self.socket.write_all(&message).expect("bus");
    }

    /// The next message of this type. Leaves out the others.
    fn wait_for(&mut self, message_type: u8) -> Received {
        loop {
            let mut message = vec![0; 16];
            self.socket.read_exact(&mut message).expect("a message");
            assert_eq!(message[0], b'l', "the tests need a little-endian machine");
            let length = |at| usize::try_from(le_u32(&message, at)).expect("length");
            let rest = length(12).next_multiple_of(8) + length(4);
            message.resize(16 + rest, 0);
            self.socket
                .read_exact(&mut message[16..])
                .expect("the rest");

            let message = Received(message);
            if message.message_type() == message_type {
                return message;
            }
        }
    }
}

fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn pad(bytes: &mut Vec<u8>, alignment: usize) {
    bytes.resize(bytes.len().next_multiple_of(alignment), 0);
}

/// A struct of the code and a variant, which holds a string or an object path. The fields start
/// at a multiple of 8, so they can be aligned on their own.
fn push_field(fields: &mut Vec<u8>, code: u8, signature: u8, value: &str) {
    pad(fields, 8);
    fields.extend([code, 1, signature, 0]);
    fields.extend(u32::try_from(value.len()).expect("length").to_le_bytes());
    fields.extend(value.as_bytes());
    fields.push(0);
}
