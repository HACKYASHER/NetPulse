import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

ColumnLayout {
    id: metric
    required property var appWindow
    property string label: ""
    property string value: "—"
    property string hint: ""
    property string symbol: ""
    property color tint: "#8775ff"
    spacing: 4
    Label { text: metric.symbol + " " + metric.label; color: metric.tint; font.pixelSize: 12; Layout.fillWidth: true; elide: Text.ElideRight }
    Label { text: metric.value; color: metric.appWindow.textColor; font.pixelSize: 21; font.weight: Font.DemiBold; Layout.fillWidth: true; elide: Text.ElideRight }
    Label { text: metric.hint; color: metric.appWindow.mutedColor; font.pixelSize: 11; Layout.fillWidth: true; elide: Text.ElideRight }
}
