//! Connection name of the primary interface (the Wi-Fi SSID or wired profile
//! name, as `nmcli device` shows it) read from NetworkManager on the system
//! bus. Asked only when rtnetlink reports a new primary link/address, so the
//! bar stays zero-fork and zero-poll.

use zbus::zvariant::OwnedObjectPath;

use crate::dbus::{DbusEvent, EventSender};

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const PROPS: &str = "org.freedesktop.DBus.Properties";

#[derive(Debug)]
pub enum NetCmd {
    /// Look up the active connection of this interface.
    Lookup(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetName {
    pub iface: String,
    /// Connection id ("RosaMaria 5G", "Wired connection 1").
    pub name: String,
    pub wireless: bool,
}

#[derive(Default)]
pub struct Nm {
    system: Option<zbus::Connection>,
}

async fn prop<T>(conn: &zbus::Connection, path: &str, iface: &str, name: &str) -> zbus::Result<T>
where
    T: TryFrom<zbus::zvariant::OwnedValue>,
    T::Error: Into<zbus::Error>,
{
    let reply = conn
        .call_method(Some(NM), path, Some(PROPS), "Get", &(iface, name))
        .await?;
    let v: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
    T::try_from(v).map_err(Into::into)
}

impl Nm {
    async fn lookup(&mut self, iface: &str) -> zbus::Result<NetName> {
        let conn = match &self.system {
            Some(c) => c.clone(),
            None => {
                let c = zbus::Connection::system().await?;
                self.system = Some(c.clone());
                c
            }
        };
        let device: OwnedObjectPath = conn
            .call_method(Some(NM), NM_PATH, Some(NM), "GetDeviceByIpIface", &(iface,))
            .await?
            .body()
            .deserialize()?;
        let active: OwnedObjectPath = prop(
            &conn,
            device.as_str(),
            "org.freedesktop.NetworkManager.Device",
            "ActiveConnection",
        )
        .await?;
        if active.as_str() == "/" {
            return Err(zbus::Error::Failure("no active connection".into()));
        }
        let ac = "org.freedesktop.NetworkManager.Connection.Active";
        let name: String = prop(&conn, active.as_str(), ac, "Id").await?;
        let kind: String = prop(&conn, active.as_str(), ac, "Type").await?;
        Ok(NetName {
            iface: iface.to_owned(),
            name,
            wireless: kind.contains("wireless"),
        })
    }

    pub async fn handle(&mut self, cmd: NetCmd, events: &EventSender) {
        match cmd {
            NetCmd::Lookup(iface) => {
                let found = self.lookup(&iface).await.ok();
                let _ = events.send(DbusEvent::NetName(iface, found));
            }
        }
    }
}
