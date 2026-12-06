"""Private D-Bus fixtures for panel integration tests. Never use the login bus."""
import dbus
import dbus.service
import dbus.mainloop.glib
from gi.repository import GLib
import os
from pathlib import Path
import sys

root = Path(sys.argv[1])
assert os.environ["DBUS_SYSTEM_BUS_ADDRESS"] == os.environ["DBUS_SESSION_BUS_ADDRESS"]
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
names = [dbus.service.BusName(n, bus) for n in ("org.bluez", "org.freedesktop.NetworkManager", "org.mpris.MediaPlayer2.VictoriaTest", "org.example.VictoriaTray")]
BLUE = "org.bluez.Adapter1"
NM = "org.freedesktop.NetworkManager"
PLAYER = "org.mpris.MediaPlayer2.Player"
MENU = "com.canonical.dbusmenu"
PROPS = "org.freedesktop.DBus.Properties"
def record(action):
    with (root/"services.log").open("a") as f:
        print(action, file=f, flush=True)


class BlueManager(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.ObjectManager", out_signature="a{oa{sa{sv}}}")
    def GetManagedObjects(self):
        return {"/org/bluez/hci0": {BLUE: {}}, "/org/bluez/hci0/test": {"org.bluez.Device1": {"Alias": "Test headphones", "Connected": False}}}


class Adapter(dbus.service.Object):
    @dbus.service.method(BLUE, sender_keyword="sender")
    def StartDiscovery(self, sender=None):
        record(f"start {sender}")

    @dbus.service.method(BLUE, sender_keyword="sender")
    def StopDiscovery(self, sender=None):
        record(f"stop {sender}")


class Network(dbus.service.Object):
    @dbus.service.method(NM, out_signature="ao")
    def GetDevices(self):
        record("enumerate devices")
        return ["/org/freedesktop/NetworkManager/Devices/1"]


class Wireless(dbus.service.Object):
    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, iface):
        record("device properties")
        return {"DeviceType":dbus.UInt32(2)}

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, iface, property):
        return dbus.UInt32(2)

    @dbus.service.method(NM+".Device.Wireless", in_signature="a{sv}")
    def RequestScan(self, options):
        if (root / "deny-scan").exists():
            record("scan denied")
            raise dbus.DBusException("Scan permission denied", name="org.freedesktop.DBus.Error.AccessDenied")
        record("scan")

    @dbus.service.method(NM+".Device.Wireless", out_signature="ao")
    def GetAllAccessPoints(self):
        return []


class Player(dbus.service.Object):
    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, iface):
        if iface != PLAYER:
            return {"Identity": "Victoria Player"}
        return {"Metadata": dbus.Dictionary({"xesam:title": "Midnight", "xesam:artist": dbus.Array(["Victoria"], signature="s"),
                    "mpris:trackid": dbus.ObjectPath("/track/1"), "mpris:length": dbus.Int64(220_000_000), "mpris:artUrl": (root/"album.png").as_uri()},signature="sv"),
                "Position": dbus.Int64(61_000_000), "PlaybackStatus": "Playing", "LoopStatus": "None", "Shuffle": False}

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, iface, name):
        return self.GetAll(iface)[name]


class Tray(dbus.service.Object):
    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, iface):
        record("fetch tray item")
        return {"Title": "Victoria Player", "Id": "victoria-player", "Status": "Active", "Menu": dbus.ObjectPath("/Menu"), "ItemIsMenu": True}

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, iface, name):
        return self.GetAll(iface)[name]


class Menu(dbus.service.Object):
    @dbus.service.method(MENU, in_signature="i", out_signature="b")
    def AboutToShow(self, item):
        record(f"menu {item}")
        return False

    @dbus.service.method(MENU, in_signature="iias", out_signature="u(ia{sv}av)")
    def GetLayout(self, item, depth, properties):
        def node(id, props, children=()):
            return dbus.Struct((id,dbus.Dictionary(props,signature="sv"),dbus.Array(children,signature="v")),signature="ia{sv}av")
        children=[node(1, {"label":"Play", "toggle-type":"checkmark","toggle-state":dbus.Int32(1)}),
                  node(2, {"type":"separator"}),node(3, {"label":"Queue","children-display":"submenu"}, [node(4,{"label":"Midnight"})])]
        return 1, node(item,{},children if item==0 else [node(4,{"label":"Midnight"})])

    @dbus.service.method(MENU, in_signature="isvu")
    def Event(self, item, event, data, timestamp):
        record(f"item {item} {event}")


objects = [BlueManager(bus, "/"), Adapter(bus, "/org/bluez/hci0"), Network(bus, "/org/freedesktop/NetworkManager"),
           Wireless(bus, "/org/freedesktop/NetworkManager/Devices/1"), Player(bus, "/org/mpris/MediaPlayer2"), Tray(bus,"/StatusNotifierItem"), Menu(bus,"/Menu")]


def register():
    try:
        obj=bus.get_object("org.kde.StatusNotifierWatcher","/StatusNotifierWatcher",introspect=False)
        obj.RegisterStatusNotifierItem("org.example.VictoriaTray",dbus_interface="org.kde.StatusNotifierWatcher")
        record("registered tray item")
        return False
    except dbus.DBusException as err:
        if err.get_dbus_name() not in ("org.freedesktop.DBus.Error.NameHasNoOwner", "org.freedesktop.DBus.Error.ServiceUnknown"):
            record(str(err))
        return True


GLib.timeout_add(60, register)
(root/"services.ready").touch()
GLib.MainLoop().run()

