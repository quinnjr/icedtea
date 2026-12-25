//! What zbus has, for a thread that waits for it.

use std::future::Future;
use std::io::ErrorKind;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use zbus::connection::Builder;
use zbus::export::futures_core::Stream as _;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::names::{BusName, InterfaceName, MemberName, OwnedUniqueName, WellKnownName};
use zbus::object_server::{Interface, InterfaceRef};
use zbus::wire::ObjectPath;
use zbus::{AsyncDrop as _, DynamicType, Message, MessageStream, OwnedMatchRule, Type};

use crate::{block_on, within};

/// A [`zbus::Connection`] whose calls wait for the answer.
#[derive(Debug, Clone)]
#[must_use = "it ends when it is dropped"]
pub struct Connection(zbus::Connection);

/// Connect as `builder` says, and see [`crate::build`].
///
/// # Errors
///
/// When there is no such bus, or no thread.
pub fn connect(builder: Builder<'static>) -> zbus::Result<Connection> {
    block_on(crate::build(builder)).map(Connection)
}

/// Connect as `builder` says to ask and listen only, and see [`crate::build_shared`].
///
/// # Errors
///
/// When there is no such bus, or no thread.
pub fn connect_shared(builder: Builder<'static>) -> zbus::Result<Connection> {
    block_on(crate::build_shared(builder)).map(Connection)
}

/// What comes of `work`, or the error that zbus has for no answer if that takes longer than
/// `limit`.
fn wait<T, E: From<zbus::Error>>(
    limit: Option<Duration>,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    within(limit.unwrap_or(Duration::MAX), work).unwrap_or_else(|| {
        let late = std::io::Error::new(ErrorKind::TimedOut, "timed out");
        Err(zbus::Error::from(late).into())
    })
}

impl Connection {
    /// The bus of the session, to ask and listen only (see [`crate::build_shared`]).
    ///
    /// # Errors
    ///
    /// When there is none.
    pub fn session() -> zbus::Result<Self> {
        connect_shared(Builder::session())
    }

    /// # Errors
    ///
    /// When whoever is asked answers with one (see [`crate::answered`]), or not in the time that a
    /// call may take, or when a name or the path is none.
    pub fn call_method<'d, 'p, 'i, 'm, D, P, I, M, B>(
        &self,
        destination: Option<D>,
        path: P,
        iface: Option<I>,
        member: M,
        body: &B,
    ) -> zbus::Result<Message>
    where
        D: TryInto<BusName<'d>, Error: Into<zbus::Error>>,
        P: TryInto<ObjectPath<'p>, Error: Into<zbus::Error>>,
        I: TryInto<InterfaceName<'i>, Error: Into<zbus::Error>>,
        M: TryInto<MemberName<'m>, Error: Into<zbus::Error>>,
        B: Serialize + DynamicType,
    {
        self.wait(self.0.call_method(destination, path, iface, member, body))
    }

    /// Wait for `work`, which asks something over this connection, for no longer than a call may
    /// take, all of it together. That holds while a call that came over the connection is still
    /// being answered, also if it is that which waits: there is no answer then.
    ///
    /// # Errors
    ///
    /// Those of `work`, and `InputOutput` with `TimedOut` when it takes longer.
    pub fn wait<T, E: From<zbus::Error>>(
        &self,
        work: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        wait(self.method_timeout(), work)
    }

    /// # Errors
    ///
    /// When it cannot be sent, or when a name or the path is none.
    pub fn emit_signal<'d, 'p, 'i, 'm, D, P, I, M, B>(
        &self,
        destination: Option<D>,
        path: P,
        iface: I,
        member: M,
        body: &B,
    ) -> zbus::Result<()>
    where
        D: TryInto<BusName<'d>, Error: Into<zbus::Error>>,
        P: TryInto<ObjectPath<'p>, Error: Into<zbus::Error>>,
        I: TryInto<InterfaceName<'i>, Error: Into<zbus::Error>>,
        M: TryInto<MemberName<'m>, Error: Into<zbus::Error>>,
        B: Serialize + DynamicType,
    {
        block_on(self.0.emit_signal(destination, path, iface, member, body))
    }

    /// # Errors
    ///
    /// When it cannot be sent.
    pub fn send(&self, message: &Message) -> zbus::Result<()> {
        block_on(self.0.send(message))
    }

    /// # Errors
    ///
    /// `NameTaken` when it is, or when the bus does not answer.
    pub fn request_name<'w, W>(&self, name: W) -> zbus::Result<()>
    where
        W: TryInto<WellKnownName<'w>, Error: Into<zbus::Error>>,
    {
        self.wait(self.0.request_name(name))
    }

    /// # Errors
    ///
    /// `NameTaken` when it is and is not to be waited for, or when the bus does not answer.
    pub fn request_name_with_flags<'w, W>(
        &self,
        name: W,
        flags: RequestNameFlags,
    ) -> zbus::Result<RequestNameReply>
    where
        W: TryInto<WellKnownName<'w>, Error: Into<zbus::Error>>,
    {
        self.wait(self.0.request_name_with_flags(name, flags))
    }

    /// # Errors
    ///
    /// When the bus does not answer.
    pub fn release_name<'w, W>(&self, name: W) -> zbus::Result<bool>
    where
        W: TryInto<WellKnownName<'w>, Error: Into<zbus::Error>>,
    {
        self.wait(self.0.release_name(name))
    }

    /// Serve `iface` too. Calls that came before it was may be lost: what has a name on the bus
    /// is for [`Builder::serve_at`]. Not for a connection that [shares](crate::build_shared) its
    /// thread. Returns whether there was none like it.
    ///
    /// # Errors
    ///
    /// When `path` is none.
    pub fn serve_at<'p, P, I>(&self, path: P, iface: I) -> zbus::Result<bool>
    where
        I: Interface,
        P: TryInto<ObjectPath<'p>, Error: Into<zbus::Error>>,
    {
        // It is given back if there is one like it already.
        let refused = block_on(self.0.object_server().at(path, iface))?;
        Ok(refused.is_none())
    }

    /// What is served at `path`.
    ///
    /// # Errors
    ///
    /// When there is no `I`.
    pub fn interface<'p, P, I>(&self, path: P) -> zbus::Result<InterfaceRef<I>>
    where
        I: Interface,
        P: TryInto<ObjectPath<'p>, Error: Into<zbus::Error>>,
    {
        block_on(self.0.object_server().interface(path))
    }

    #[must_use]
    pub fn unique_name(&self) -> Option<&OwnedUniqueName> {
        self.0.unique_name()
    }

    /// How long a call may take.
    #[must_use]
    pub fn method_timeout(&self) -> Option<Duration> {
        self.0.method_timeout()
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    /// Wait until it is.
    pub fn closed(&self) {
        block_on(self.0.closed());
    }

    /// Close it for all who have it.
    ///
    /// # Errors
    ///
    /// When the socket cannot be.
    pub fn close(self) -> zbus::Result<()> {
        block_on(self.0.close())
    }

    #[must_use]
    pub fn inner(&self) -> &zbus::Connection {
        &self.0
    }

    pub fn into_inner(self) -> zbus::Connection {
        self.0
    }
}

impl From<zbus::Connection> for Connection {
    fn from(conn: zbus::Connection) -> Self {
        Self(conn)
    }
}

/// The messages that come in, one after the other. They end when the connection does.
#[derive(Debug)]
pub struct MessageIterator {
    /// There until this is dropped.
    stream: Option<MessageStream>,
    /// How long a call may take.
    limit: Option<Duration>,
}

impl MessageIterator {
    /// Those that `rule` is for, of which `max_queued` may be there at once.
    ///
    /// # Errors
    ///
    /// When `rule` is none, or the bus does not take it.
    pub fn for_match_rule<R>(
        rule: R,
        conn: &Connection,
        max_queued: Option<NonZeroUsize>,
    ) -> zbus::Result<Self>
    where
        R: TryInto<OwnedMatchRule, Error: Into<zbus::Error>>,
    {
        let stream = MessageStream::for_match_rule(rule, conn.inner(), max_queued);
        let stream = Some(conn.wait(stream)?);
        let limit = conn.method_timeout();
        Ok(Self { stream, limit })
    }
}

impl From<&Connection> for MessageIterator {
    fn from(conn: &Connection) -> Self {
        Self {
            stream: Some(MessageStream::from(conn.inner())),
            limit: conn.method_timeout(),
        }
    }
}

impl Iterator for MessageIterator {
    type Item = zbus::Result<Message>;

    fn next(&mut self) -> Option<Self::Item> {
        let stream = self.stream.as_mut()?;
        block_on(std::future::poll_fn(|cx| {
            Pin::new(&mut *stream).poll_next(cx)
        }))
    }
}

impl Drop for MessageIterator {
    /// The bus has forgotten the rule when this is over, if it answers in time.
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            let _ = within(self.limit.unwrap_or(Duration::MAX), stream.async_drop());
        }
    }
}

/// A [`zbus::Proxy`] whose calls wait for the answer.
#[derive(Debug, Clone)]
pub struct Proxy(zbus::Proxy<'static>);

impl Proxy {
    /// # Errors
    ///
    /// When a name or the path is none.
    pub fn new(
        conn: &Connection,
        name: &'static str,
        path: &'static str,
        iface: &'static str,
    ) -> zbus::Result<Self> {
        block_on(zbus::Proxy::new(conn.inner(), name, path, iface)).map(Self)
    }

    /// # Errors
    ///
    /// As [`Connection::call_method`], and when the answer is no `R`.
    pub fn call<'m, M, B, R>(&self, member: M, body: &B) -> zbus::Result<R>
    where
        M: TryInto<MemberName<'m>, Error: Into<zbus::Error>>,
        B: Serialize + DynamicType,
        R: DeserializeOwned + Type,
    {
        wait(
            self.connection().method_timeout(),
            self.0.call(member, body),
        )
    }

    #[must_use]
    pub fn connection(&self) -> &zbus::Connection {
        self.0.connection()
    }
}
