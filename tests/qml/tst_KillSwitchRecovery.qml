import QtQuick
import QtTest
import "../../qml" as Client

Item {
    property bool startHidden: true
    property bool smokeMode: false

    QtObject {
        id: backend
        property bool ready: true
        property var pending: []
        property var requests: []
        property var lastRequest: null
        property var data: ({snapshot: {state: "disconnected"}})
        property string errorMessage: ""
        property string dataDirectory: ""
        property string installationDirectory: ""
        signal completed(string id, string method, var result, var error)
        function refresh() {}
        function request(method, params) {
            requests = requests.concat([method])
            lastRequest = {id: String(requests.length), method: method, params: params}
            return lastRequest.id
        }
    }

    Client.Main {
        id: client
    }

    TestCase {
        name: "KillSwitchRecovery"
        when: windowShown

        function initTestCase() { client.show() }
        function cleanupTestCase() { client.hide() }

        function setStatus(protection, portable, active) {
            client.modelData = {portable: portable, service: {installed: true, protection: protection}}
            backend.data = {snapshot: {state: active ? "connected" : "disconnected", engine_pid: active ? 123 : null}}
        }

        function test_protected_start_is_opt_in_for_each_connection() {
            var profile = {id: "local", name: "Fixture", host: "127.0.0.1", port: 1080, protocol: "socks"}
            setStatus("inactive", false, false)
            client.modelData = Object.assign({}, client.modelData, {profiles: [profile]})
            client.persistedPreferences = {tun: true, route_mode: "global", selected_profile: profile.id}
            var mode = findChild(client, "connectionModeDialog")
            mode.open()
            tryCompare(mode, "opened", true)
            var toggle = findChild(mode, "killSwitchModeSwitch")
            verify(toggle.visible)
            verify(!toggle.checked)
            mode.draftProtection = true
            mode.start(true, false)
            var apply = backend.lastRequest
            compare(apply.method, "quick_network")
            backend.completed(apply.id, apply.method, {}, {})
            compare(backend.lastRequest.method, "connect")
            compare(backend.lastRequest.params.protected, true)
            tryCompare(mode, "visible", false)

            mode.open()
            tryCompare(mode, "opened", true)
            verify(!toggle.checked)
            client.persistedPreferences = Object.assign({}, client.persistedPreferences, {route_mode: "whitelist"})
            verify(!toggle.visible)
            mode.start(true, false)
            apply = backend.lastRequest
            backend.completed(apply.id, apply.method, {}, {})
            compare(backend.lastRequest.method, "connect")
            verify(backend.lastRequest.params.protected === undefined)
            tryCompare(mode, "visible", false)
        }

        function test_release_requires_pending_state_and_confirmation() {
            client.openSettingsSection(1)
            tryVerify(function() { return findChild(client, "releaseKillSwitch") !== null })
            var button = findChild(client, "releaseKillSwitch")
            var confirmation = findChild(client, "releaseProtectionConfirmation")
            verify(confirmation !== null)

            setStatus("armed", false, true)
            verify(!button.visible)
            setStatus("journal_present", false, false)
            verify(!button.visible)
            setStatus("recovery_pending", true, false)
            verify(!button.visible)
            setStatus("recovery_pending", false, true)
            verify(button.visible && !button.enabled)

            setStatus("recovery_pending", false, false)
            verify(button.enabled)
            button.clicked()
            tryCompare(confirmation, "visible", true)
            verify(!backend.requests.includes("release_kill_switch"))
            confirmation.reject()
            verify(!backend.requests.includes("release_kill_switch"))

            button.clicked()
            tryCompare(confirmation, "visible", true)
            setStatus("armed", false, false)
            confirmation.accept()
            verify(!backend.requests.includes("release_kill_switch"))

            setStatus("recovery_pending", false, false)
            button.clicked()
            tryCompare(confirmation, "visible", true)
            confirmation.accept()
            compare(backend.requests.filter(function(method) { return method === "release_kill_switch" }).length, 1)
        }
    }
}
