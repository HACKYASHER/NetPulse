import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

ColumnLayout {
    id: graph
    required property var appWindow
    property var samples: []
    property var metrics: null
    property bool connected: false
    readonly property color downloadColor: appWindow.light ? "#6047ce" : "#b09eff"
    readonly property color uploadColor: appWindow.light ? "#16824d" : "#46d89b"
    readonly property color connectionsColor: appWindow.light ? "#2467bd" : "#70b8ff"
    readonly property color gridColor: appWindow.borderColor
    readonly property real peak: Math.max(1, ...samples.map(sample => Math.max(sample.down, sample.up)))
    readonly property bool hasConnections: samples.some(sample => Number.isFinite(sample.connections))
    readonly property real connectionPeak: Math.max(1, ...samples.map(sample => sample.connections || 0))
    spacing: 12

    onSamplesChanged: plot.requestPaint()
    onDownloadColorChanged: plot.requestPaint()
    onUploadColorChanged: plot.requestPaint()
    onConnectionsColorChanged: plot.requestPaint()
    onGridColorChanged: plot.requestPaint()

    function liveRate(value) {
        return connected && Number.isFinite(value) ? appWindow.bytes(value) + "/s" : "—"
    }
    function total(value) {
        return appWindow.tr("Всего: ", "Total: ") + appWindow.bytes(value)
    }

    RowLayout {
        Layout.fillWidth: true
        spacing: 14
        Metric {
            appWindow: graph.appWindow
            objectName: "trafficDownload"
            Layout.fillWidth: true
            Layout.preferredWidth: 1
            label: appWindow.tr("Загрузка", "Download")
            symbol: "↓"
            tint: graph.downloadColor
            value: graph.liveRate(graph.metrics ? graph.metrics.download_bps : null)
            hint: graph.total(graph.metrics ? graph.metrics.download_total : null)
        }
        Metric {
            appWindow: graph.appWindow
            objectName: "trafficUpload"
            Layout.fillWidth: true
            Layout.preferredWidth: 1
            label: appWindow.tr("Отправка", "Upload")
            symbol: "↑"
            tint: graph.uploadColor
            value: graph.liveRate(graph.metrics ? graph.metrics.upload_bps : null)
            hint: graph.total(graph.metrics ? graph.metrics.upload_total : null)
        }
        Metric {
            appWindow: graph.appWindow
            objectName: "trafficConnections"
            Layout.fillWidth: true
            Layout.preferredWidth: 1
            label: appWindow.tr("Активные соединения", "Active connections")
            symbol: "⇄"
            tint: graph.connectionsColor
            value: graph.connected && graph.metrics && Number.isFinite(graph.metrics.connections)
                ? String(graph.metrics.connections) : "—"
            hint: graph.connected ? "" : appWindow.tr("Подключение не активно", "Connection is inactive")
        }
    }

    Item {
        Layout.fillWidth: true
        implicitHeight: 125
        Canvas {
            id: plot
            anchors.fill: parent
            anchors.topMargin: 20
            onWidthChanged: requestPaint()
            onHeightChanged: requestPaint()
            onPaint: {
                const ctx = getContext("2d")
                ctx.reset()
                ctx.clearRect(0, 0, width, height)
                const top = 3
                const bottom = height - 3
                for (let i = 0; i < 3; ++i) {
                    const y = top + (bottom - top) * i / 2
                    ctx.strokeStyle = graph.gridColor
                    ctx.lineWidth = 1
                    ctx.beginPath()
                    ctx.moveTo(0, y)
                    ctx.lineTo(width, y)
                    ctx.stroke()
                }
                if (graph.samples.length < 2) return
                const end = graph.samples[graph.samples.length - 1].time
                function line(field, color, scale, lineWidth) {
                    ctx.lineWidth = lineWidth
                    ctx.strokeStyle = color
                    ctx.lineJoin = "round"
                    ctx.beginPath()
                    let previousTime = null
                    for (let i = 0; i < graph.samples.length; ++i) {
                        const sample = graph.samples[i]
                        if (!Number.isFinite(sample[field])) {
                            previousTime = null
                            continue
                        }
                        const x = width * (1 - (end - sample.time) / 180000)
                        const y = bottom - (bottom - top) * sample[field] / scale
                        if (previousTime === null || sample.time - previousTime > 10000) ctx.moveTo(x, y)
                        else ctx.lineTo(x, y)
                        previousTime = sample.time
                    }
                    ctx.stroke()
                }
                line("connections", graph.connectionsColor, graph.connectionPeak, 1)
                line("down", graph.downloadColor, graph.peak, 2)
                line("up", graph.uploadColor, graph.peak, 2)
            }
        }

        Label {
            anchors.left: parent.left
            visible: graph.samples.length > 0
            text: graph.appWindow.bytes(graph.peak) + "/s"
            color: graph.appWindow.mutedColor
            font.pixelSize: 11
        }
        Label {
            anchors.right: parent.right
            visible: graph.hasConnections
            text: graph.connectionPeak + graph.appWindow.tr(" соед.", " conn.")
            color: graph.connectionsColor
            font.pixelSize: 11
        }
        Label {
            anchors.centerIn: plot
            visible: graph.samples.length < 2
            text: graph.appWindow.tr("Ожидание данных подключения", "Waiting for connection samples")
            color: graph.appWindow.mutedColor
        }
    }
}
