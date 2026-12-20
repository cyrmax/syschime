use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::TryStreamExt;
use zbus::{Connection, MatchRule, Message, MessageStream, connection::Builder, message::Type};

const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const OWNER_CHANGED: &str = "NameOwnerChanged";
const TIMEOUT: Duration = Duration::from_secs(8);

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
mod tests {
    use std::process::Stdio;

    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::Command,
    };

    use super::*;

    const TEST_NAME: &str = "org.example.SyschimeTest";

    #[tokio::test]
    async fn private_bus_preserves_owner_generations_and_rejects_stale_senders() -> Result<()> {
        tokio::time::timeout(TIMEOUT, async {
            let mut bus = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .context("start private test dbus-daemon")?;
            let mut address = String::new();
            BufReader::new(bus.stdout.take().context("missing dbus-daemon stdout")?)
                .read_line(&mut address)
                .await?;
            let address = address.trim();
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
            bus.kill().await?;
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
