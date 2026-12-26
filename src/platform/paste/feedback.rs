//! Best-effort feedback when the originating desktop has no visible oksyd window.
use std::{collections::HashMap, time::Duration};

use zbus::{Connection, Proxy, proxy::MethodFlags, zvariant::Value};

use super::bounded;

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// Called on a worker with a localized status only, never the copied text.
pub(crate) fn notify_fallback(message: &str) {
    if cfg!(test) {
        return;
    }
    let _ = async_io::block_on(bounded(Duration::from_millis(350), async {
        let bus = Connection::session().await.ok()?;
        notify(&bus, message).await.ok()
    }));
}

async fn notify(bus: &Connection, message: &str) -> zbus::Result<()> {
    let service = Proxy::new(bus, SERVICE, PATH, SERVICE).await?;
    let hints = HashMap::from([("transient", Value::Bool(true))]);
    let flags = MethodFlags::NoAutoStart | MethodFlags::NoReplyExpected;
    service
        .call_with_flags::<_, _, ()>(
            "Notify",
            flags,
            &(
                crate::APP_NAME,
                0_u32,
                crate::APP_ID,
                crate::APP_NAME,
                message,
                Vec::<&str>::new(),
                hints,
                4_000_i32,
            ),
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use futures_util::{StreamExt, future::try_join};
    use zbus::{MessageStream, connection::Builder, message::Flags, zvariant::OwnedValue};

    use super::*;

    type Notification = (
        String,
        u32,
        String,
        String,
        String,
        Vec<String>,
        HashMap<String, OwnedValue>,
        i32,
    );

    #[test]
    fn sends_only_transient_status_to_an_existing_service() {
        let check = async {
            let (server, client) = UnixStream::pair().unwrap();
            let server = Builder::async_io_unix_stream(server)
                .server(zbus::Guid::generate())
                .unwrap()
                .p2p();
            let client = Builder::async_io_unix_stream(client).p2p();
            let (server, client) = try_join(server.build(), client.build()).await.unwrap();
            let mut messages = MessageStream::from(&server);
            notify(&client, "Only copied").await.unwrap();
            let request = messages.next().await.unwrap().unwrap();
            let header = request.header();
            assert_eq!(header.destination().unwrap().as_str(), SERVICE);
            assert_eq!(header.path().unwrap().as_str(), PATH);
            assert_eq!(header.interface().unwrap().as_str(), SERVICE);
            assert_eq!(header.member().unwrap().as_str(), "Notify");
            assert_eq!(
                header.primary().flags(),
                Flags::NoAutoStart | Flags::NoReplyExpected
            );

            let (name, id, icon, title, body, actions, mut hints, timeout) =
                request.body().deserialize::<Notification>().unwrap();
            assert_eq!(name, crate::APP_NAME);
            assert_eq!(id, 0);
            assert_eq!(icon, crate::APP_ID);
            assert_eq!(title, crate::APP_NAME);
            assert_eq!(body, "Only copied");
            assert_eq!(actions, Vec::<String>::new());
            assert_eq!(hints.len(), 1);
            assert!(bool::try_from(hints.remove("transient").unwrap()).unwrap());
            assert_eq!(timeout, 4_000);
            Some(())
        };
        assert!(async_io::block_on(bounded(Duration::from_secs(5), check)).is_some());
    }
}
