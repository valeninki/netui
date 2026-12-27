//! What the listeners need to notice every change of a service without ever starting it: signals
//! of the connection that owns its name.

use std::{future::pending, time::Duration};

use futures_util::{
    StreamExt,
    future::ready,
    stream::{BoxStream, SelectAll},
};
use tokio::sync::Notify;
use zbus::{
    Connection, MatchRule, Message, MessageStream,
    fdo::{self, DBusProxy},
    match_rule,
    message::Type,
    names::{BusName, OwnedUniqueName, WellKnownName},
};

use super::{
    BackendError,
    bus::{BUS, within},
    call_error,
};

/// Yields something each time what was read may have become out of date.
pub(super) type Changes = BoxStream<'static, ()>;

/// The start of a rule for [`subscribe`].
pub(super) fn signals_from<'a>(service: &'a BusName<'_>) -> match_rule::Builder<'a> {
    MatchRule::builder().msg_type(Type::Signal).sender(service)
}

/// The signals that match one of `rules` and are `wanted`.
pub(super) async fn subscribe<'a>(
    connection: &Connection,
    rules: impl IntoIterator<Item = zbus::Result<MatchRule<'a>>>,
    wanted: fn(&Message) -> bool,
) -> zbus::Result<Changes> {
    let mut signals = SelectAll::new();
    for rule in rules {
        let rule = rule?.into_owned();
        signals.push(MessageStream::for_match_rule(rule, connection, None).await?);
    }
    let signals = signals.filter_map(move |signal| ready(signal.ok().filter(wanted).map(drop)));
    Ok(signals.boxed())
}

/// Passes on `changes` and never returns. `changed` holds at most one, so a hundred of them during
/// a round lead to one more round.
///
/// This has to go on while the service is being read: zbus delivers nothing else on this
/// connection, also no answers, once the queue of a signal is full.
pub(super) async fn note_changes(mut changes: Changes, changed: &Notify) {
    while changes.next().await.is_some() {
        changed.notify_one();
    }
    // The connection is lost, which whoever follows the owner of the name notices as well.
    pending().await
}

/// The connection that owns `name`, or `None` if the service is not running. This never starts it.
pub(super) async fn name_owner(
    dbus: &DBusProxy<'_>,
    name: WellKnownName<'_>,
    limit: Duration,
) -> Result<Option<OwnedUniqueName>, BackendError> {
    within(BUS, limit, async {
        match dbus.get_name_owner(name.into()).await {
            Ok(owner) => Ok(Some(owner)),
            Err(fdo::Error::NameHasNoOwner(_)) => Ok(None),
            Err(error) => Err(call_error(BUS, error)),
        }
    })
    .await
}
