// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::{io::ErrorKind, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use futures_util::TryStreamExt;
use zbus::{
    Connection, DBusError, MatchRule, Message, MessageStream, connection::Builder, message::Type,
};

const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const OWNER_CHANGED: &str = "NameOwnerChanged";
const TIMEOUT: Duration = Duration::from_secs(8);

/// A failed read that may succeed on a later service or object update.
pub fn transient(error: &zbus::Error) -> bool {
    let name = match error {
        zbus::Error::InputOutput(error) => return error.kind() == ErrorKind::TimedOut,
        zbus::Error::MethodError(name, ..) => name.as_str(),
        zbus::Error::FDO(error) => {
            if let zbus::fdo::Error::ZBus(error) = error.as_ref() {
                return transient(error);
            }
            return transient_name(error.name().as_str());
        }
        zbus::Error::InterfaceNotFound => return true,
        _ => return false,
    };
    transient_name(name)
}

fn transient_name(name: &str) -> bool {
    matches!(
        name.strip_prefix("org.freedesktop.DBus.Error."),
        Some(
            "NoReply"
                | "TimedOut"
                | "Timeout"
                | "ServiceUnknown"
                | "NameHasNoOwner"
                | "UnknownObject"
                | "UnknownInterface"
                | "UnknownProperty"
                | "UnknownMethod"
        )
    )
}

/// Do not use a successful method reply unless it came from this generation's owner.
pub fn verify_sender(reply: &zbus::Message, owner: &str) -> Result<()> {
    ensure!(
        owner.starts_with(':')
            && reply
                .header()
                .sender()
                .is_some_and(|sender| sender.as_str() == owner),
        "D-Bus reply came from an unexpected sender"
    );
    Ok(())
}

pub enum Update {
    Online,
    Offline,
    Signal(Message),
}

pub struct Service {
    connection: Connection,
    stream: MessageStream,
    name: &'static str,
    owner: Option<String>,
    pending: Option<Update>,
}

impl Service {
    pub async fn new(name: &'static str) -> Result<Self> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(name)?
            .build();
        Self::with_rules(name, vec![rule]).await
    }

    pub(crate) async fn with_rules(
        name: &'static str,
        rules: Vec<MatchRule<'static>>,
    ) -> Result<Self> {
        tokio::time::timeout(TIMEOUT, async {
            let listen = system_connection().await?;
            let connection = system_connection().await?;
            Self::subscribe(name, listen, connection, rules).await
        })
        .await
        .with_context(|| format!("subscribe to {name}: system D-Bus setup timed out"))?
    }

    async fn subscribe(
        name: &'static str,
        listen: Connection,
        connection: Connection,
        rules: Vec<MatchRule<'static>>,
    ) -> Result<Self> {
        let owner_rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS)?
            .path(DBUS_PATH)?
            .interface(DBUS)?
            .member(OWNER_CHANGED)?
            .arg(0, name)?
            .build();
        // The bus evaluates well-known senders at dispatch time. Consume all rules in
        // one receive order; separate streams could expose a signal across an owner change.
        let mut stream = MessageStream::from(&listen);
        for rule in std::iter::once(owner_rule).chain(rules) {
            let reply = daemon_call(&listen, &mut stream, "AddMatch", &rule.to_string()).await?;
            if reply.message_type() == Type::Error {
                return Err(zbus::Error::from(reply)).context("add D-Bus signal match");
            }
        }
        // The query reply is our ordering barrier. Anything before it belongs to
        // the baseline, including changes while either match was being installed.
        let reply = daemon_call(&listen, &mut stream, "GetNameOwner", name).await?;
        let owner = match reply.message_type() {
            Type::MethodReturn => Some(reply.body().deserialize::<String>()?),
            Type::Error
                if reply
                    .header()
                    .error_name()
                    .is_some_and(|e| e.as_str() == "org.freedesktop.DBus.Error.NameHasNoOwner") =>
            {
                None
            }
            _ => return Err(zbus::Error::from(reply)).context("get D-Bus name owner"),
        };
        let pending = Some(if owner.is_some() {
            Update::Online
        } else {
            Update::Offline
        });
        Ok(Self {
            connection,
            stream,
            name,
            owner,
            pending,
        })
    }

    pub async fn next(&mut self) -> Result<Update> {
        if let Some(update) = self.pending.take() {
            return Ok(update);
        }
        loop {
            let message = next_message(&mut self.stream).await?;
            if message.message_type() != Type::Signal {
                continue;
            }
            let header = message.header();
            let Some(sender) = header.sender().map(|sender| sender.as_str()) else {
                continue;
            };
            if sender == DBUS
                && header.path().is_some_and(|path| path.as_str() == DBUS_PATH)
                && header
                    .interface()
                    .is_some_and(|interface| interface.as_str() == DBUS)
                && header
                    .member()
                    .is_some_and(|member| member.as_str() == OWNER_CHANGED)
            {
                let body = message.body();
                let (name, old, new): (&str, &str, &str) = body.deserialize()?;
                if name != self.name || old == new {
                    continue;
                }
                if old != self.owner() {
                    bail!("inconsistent D-Bus owner change for {}", self.name);
                }
                self.owner = (!new.is_empty()).then(|| new.to_owned());
                // A direct handover is a new online generation, not a period offline.
                return Ok(if self.owner.is_some() {
                    Update::Online
                } else {
                    Update::Offline
                });
            }
            if self.owner.as_deref() == Some(sender) {
                return Ok(Update::Signal(message));
            }
        }
    }

    /// Use the unique owner as destination for generation-specific calls.
    /// A separate connection lets callers await replies without draining `next`.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn owner(&self) -> &str {
        self.owner.as_deref().unwrap_or_default()
    }
}

async fn system_connection() -> Result<Connection> {
    Builder::system()?
        .method_timeout(TIMEOUT)
        .build()
        .await
        .context("connect to system D-Bus")
}

async fn next_message(stream: &mut MessageStream) -> Result<Message> {
    stream
        .try_next()
        .await?
        .context("system D-Bus message stream closed")
}

async fn daemon_call(
    listen: &Connection,
    stream: &mut MessageStream,
    method: &str,
    argument: &str,
) -> Result<Message> {
    let call = Message::method_call(DBUS_PATH, method)?
        .destination(DBUS)?
        .interface(DBUS)?
        .build(&(argument,))?;
    let serial = call.primary_header().serial_num();
    listen.send(&call).await?;
    loop {
        let reply = next_message(stream).await?;
        let header = reply.header();
        if matches!(reply.message_type(), Type::MethodReturn | Type::Error)
            && header.reply_serial() == Some(serial)
            && header
                .sender()
                .is_some_and(|sender| sender.as_str() == DBUS)
        {
            return Ok(reply);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::process::Stdio;

    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::{Child, Command},
    };

    use super::*;

    const TEST_NAME: &str = "org.example.SyschimeTest";

    pub(crate) struct TestBus {
        child: Child,
        pub(crate) address: String,
    }

    impl TestBus {
        pub(crate) async fn start() -> Result<Self> {
            let mut child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .context("start private test dbus-daemon")?;
            let mut address = String::new();
            BufReader::new(child.stdout.take().context("missing dbus-daemon stdout")?)
                .read_line(&mut address)
                .await?;
            Ok(Self {
                child,
                address: address.trim().to_owned(),
            })
        }

        pub(crate) async fn stop(mut self) -> Result<()> {
            Ok(self.child.kill().await?)
        }
    }

    #[test]
    fn recognizes_retryable_rpc_errors_but_not_bus_disconnects_or_protocol_errors() -> Result<()> {
        for error in [
            zbus::fdo::Error::NoReply(String::new()),
            zbus::fdo::Error::TimedOut(String::new()),
            zbus::fdo::Error::ServiceUnknown(String::new()),
            zbus::fdo::Error::NameHasNoOwner(String::new()),
        ] {
            let call = Message::method_call("/", "Test")?.build(&())?;
            let message = Message::error(&call.header(), error.name().as_str())?.build(&())?;
            assert!(transient(&zbus::Error::from(message)));
            assert!(transient(&zbus::Error::FDO(Box::new(error))));
        }
        assert!(transient(&std::io::Error::from(ErrorKind::TimedOut).into()));
        assert!(!transient(
            &std::io::Error::from(ErrorKind::BrokenPipe).into()
        ));
        assert!(!transient(&zbus::Error::InvalidReply));
        Ok(())
    }

    #[test]
    fn only_a_matching_unique_reply_sender_is_valid() -> Result<()> {
        let call = Message::method_call("/", "Test")?.build(&())?;
        let reply = Message::method_return(&call.header())?
            .sender(":1.42")?
            .build(&())?;
        assert!(verify_sender(&reply, ":1.42").is_ok());
        assert!(verify_sender(&reply, ":1.43").is_err());
        assert!(verify_sender(&reply, "").is_err());
        let reply = Message::method_return(&call.header())?.build(&())?;
        assert!(verify_sender(&reply, ":1.42").is_err());
        let reply = Message::method_return(&call.header())?
            .sender(DBUS)?
            .build(&())?;
        assert!(verify_sender(&reply, DBUS).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn private_bus_preserves_owner_generations_and_rejects_stale_senders() -> Result<()> {
        tokio::time::timeout(TIMEOUT, async {
            let bus = TestBus::start().await?;
            let address = bus.address.as_str();
            let connect = || async { Builder::address(address)?.build().await };
            let listen = connect().await?;
            let listening_name = listen
                .unique_name()
                .context("test listener has no unique name")?
                .as_str()
                .to_owned();
            let rule = MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(TEST_NAME)?
                .build();
            let mut monitor =
                Service::subscribe(TEST_NAME, listen, connect().await?, vec![rule.clone()]).await?;
            assert!(matches!(monitor.next().await?, Update::Offline));
            assert_eq!(monitor.owner(), "");

            let first = connect().await?;
            let second = connect().await?;
            first.request_name(TEST_NAME).await?;
            let mut already_online =
                Service::subscribe(TEST_NAME, connect().await?, connect().await?, vec![rule])
                    .await?;
            assert!(matches!(already_online.next().await?, Update::Online));
            assert!(matches!(monitor.next().await?, Update::Online));
            assert_eq!(monitor.owner(), first.unique_name().unwrap().as_str());
            assert_eq!(already_online.owner(), monitor.owner());
            drop(already_online);
            emit(&first, None, "first").await?;
            assert_signal(monitor.next().await?, "first");

            // Forge a unicast signal from the future owner before it has the name.
            emit(&second, Some(&listening_name), "too early").await?;
            second.request_name(TEST_NAME).await?;
            assert!(matches!(monitor.next().await?, Update::Online));
            assert_eq!(monitor.owner(), second.unique_name().unwrap().as_str());
            emit(&first, Some(&listening_name), "stale").await?;
            // Fence the unicast with a call on the same connection so 'stale'
            // reaches the listener before the subsequent valid signal.
            first
                .call_method(Some(DBUS), DBUS_PATH, Some(DBUS), "GetId", &())
                .await?;
            emit(&second, None, "second").await?;
            assert_signal(monitor.next().await?, "second");

            let burst = monitor.stream.max_queued() + 1;
            for index in 0..burst {
                emit(&second, None, &index.to_string()).await?;
            }
            second
                .call_method(Some(DBUS), DBUS_PATH, Some(DBUS), "GetId", &())
                .await?;
            // A monitor can await an RPC while its bounded signal queue is full.
            monitor
                .connection()
                .call_method(Some(DBUS), DBUS_PATH, Some(DBUS), "GetId", &())
                .await?;
            for index in 0..burst {
                assert_signal(monitor.next().await?, &index.to_string());
            }

            second.release_name(TEST_NAME).await?;
            assert!(matches!(monitor.next().await?, Update::Offline));
            assert_eq!(monitor.owner(), "");
            first.request_name(TEST_NAME).await?;
            assert!(matches!(monitor.next().await?, Update::Online));
            assert_eq!(monitor.owner(), first.unique_name().unwrap().as_str());
            emit(&first, None, "reacquired").await?;
            assert_signal(monitor.next().await?, "reacquired");
            bus.stop().await?;
            Ok(())
        })
        .await
        .context("private D-Bus test timed out")?
    }

    async fn emit(connection: &Connection, destination: Option<&str>, value: &str) -> Result<()> {
        connection
            .emit_signal(
                destination,
                "/org/example/SyschimeTest",
                TEST_NAME,
                "TestSignal",
                &(value,),
            )
            .await?;
        Ok(())
    }

    fn assert_signal(update: Update, expected: &str) {
        let Update::Signal(message) = update else {
            panic!("expected signal {expected}")
        };
        let body = message.body();
        let actual: &str = body.deserialize().unwrap();
        assert_eq!(actual, expected);
    }
}
