import Quickshell
import Quickshell.Io
import QtQuick

Scope {
    id: root

    function loadLayout() {
        let layout = ""
        try {
            layout = configs.active_layout
        } catch (e) {
            layout = ""
        }

        if (!layout || layout.length === 0) {
            layout = "layouts/shell-classic.qml"
        } else if (layout.indexOf("/") < 0) {
            layout = "layouts/" + layout
        }

        const resolved = Qt.resolvedUrl(layout)
        if (layoutLoader.source !== resolved || !layoutLoader.active) {
            layoutLoader.source = resolved
            layoutLoader.active = true
        }
    }

    FileView {
        id: configFile
        path: Quickshell.shellPath("config.json")
        watchChanges: true
        onFileChanged: reload()
        onLoaded: root.loadLayout()

        JsonAdapter {
            id: configs
            property string active_layout: ""
            onActive_layoutChanged: if (layoutLoader.active) root.loadLayout()
        }
    }

    Loader {
        id: layoutLoader
        active: false
        source: ""

        onStatusChanged: {
            if (status === Loader.Error) {
                console.log("hyprquickpaper: failed to load layout, falling back to classic")
                source = Qt.resolvedUrl("layouts/shell-classic.qml")
            }
        }
    }

    // Fallback in case config.json does not exist yet
    Timer {
        id: bootTimer
        interval: 150
        repeat: false
        onTriggered: if (!layoutLoader.active) root.loadLayout()
    }

    Component.onCompleted: bootTimer.start()
}
