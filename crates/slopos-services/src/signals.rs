//! Change sources for the system-bus providers. They wait for D-Bus signals and
//! never poll (AGENTS rule 4).

use futures::{stream, Stream, StreamExt};
use zbus::{message::Type, Connection, MatchRule, MessageStream};

/// Each item says that `service` may have changed on the system bus: it sent a
/// signal (a property change, or objects added or removed), or its owner
/// appeared or went away. The caller re-reads its snapshot for each item.
///
/// The stream should have its own connection, so that a burst of signals cannot
/// hold up the calls the caller makes on its own connection.
pub async fn service_changes(
    connection: &Connection,
    service: &str,
) -> zbus::Result<impl Stream<Item = ()>> {
    let from_service = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(service)?
        .build();
    let owner_changed = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg(0, service)?
        .build();
    let signals = MessageStream::for_match_rule(from_service, connection, None).await?;
    let owners = MessageStream::for_match_rule(owner_changed, connection, None).await?;
    Ok(stream::select(signals, owners).map(|_| ()))
}
