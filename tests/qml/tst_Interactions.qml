import QtQuick
import QtQuick.Controls
import QtTest
import "../../qml" as Client
import "../../qml/LogText.js" as LogText
import "../../qml/LatencyText.js" as LatencyText

Item {
    width: 1000; height: 800
ApplicationWindow {
    id: win
    width: 1000; height: 800; visible: true
    property bool light: false
    property color panelColor: light ? "#ffffff" : "#191c28"
    property color borderColor: light ? "#dfe2ed" : "#2a2e3e"
    property color textColor: light ? "#222536" : "#edf0fa"
    property color mutedColor: light ? "#536078" : "#a7b1c8"
    property color bgColor: light ? "#f5f6fa" : "#10121c"
    property color accentColor: "#8775ff"
    property var prefs: ({applications:[]})
    property bool english: false
    property var job: null
    property bool diagnosticRunning: false
    property string profileSearch: ""
    property string sourceFilter: "all"
    property int serverSort: 0
    property var pingedProfiles: []
    property string refreshedSubscription: ""
    property var subscriptions: [{id: "subscription", name: "Fixture", interval_hours: 24,
        usage: {upload: 100, download: 200, total: 1000, expire: 0}}]
    property var profiles: [
        {id: "one", name: "Germany 1", host: "one.invalid", port: 443, protocol: "vless", subscription_id: "subscription"},
        {id: "two", name: "Germany 2", host: "two.invalid", port: 443, protocol: "vless", subscription_id: "subscription"}
    ]
    property int nextRequest: 1
    function busy(method) { return false }
    function logMessage(event) { return event.message }
    function toast(message) {}
    function call(method,params,done) {
        var id=String(nextRequest++)
        if (method === "update_subscription") refreshedSubscription = params.id
        Qt.callLater(function(){
            if(!done)return
            if(method==="log_days")done(["2026-10-25"])
            else if(method==="log_page")done({text:JSON.stringify({id:params.category,level:"INFO",message:params.category+" entry"}),next:null})
            else if(method==="logs")done([{id:"events",level:"INFO",message:"events entry"}])
        })
        return id
    }
    QtObject { id: mockBridge; signal completed(string id,string method,var result,var error); function copyText(text){} }
    Loader { id: activityLoader; x:20; y:85; width:900; height:650; z:20; active:false; sourceComponent: Component { Client.ActivityView { appWindow:win;bridge:mockBridge } } }
    Loader {
        id: serversLoader
        x: 20; y: 120; width: 710; z: 30; active: false
        sourceComponent: Component { Client.ServersView { appWindow: win; bridge: mockBridge } }
    }
    Component { id: trafficFixture; Client.TrafficGraph { appWindow: win } }
    function exe(path) { return path }
    function save(patch) { prefs=Object.assign({},prefs,patch) }
    property int routingAppCount: 50
    function routingApps() { var rows=[];for(var i=0;i<routingAppCount;++i)rows.push({name:"App "+i,path:"app"+i+".exe"});return rows }
    function tr(ru,en) { return english ? en : ru }
    function pinned(id) { return false }
    function serverGroups() { return [Object.assign({}, subscriptions[0], {items: profiles, total_count: profiles.length})] }
    function testServers(ids) { pingedProfiles = ids }
    function cleanName(name) { return name }
    function bytes(value) { return String(value)+" B" }
    Client.ServerPicker { id: serverPicker; x: 260; y: 20; appWindow: win; profiles: [{id:"fi",name:"Finland",host:"fi.example",port:443,protocol:"vless"},{id:"de",name:"Germany",host:"de.example",port:443,protocol:"vless"}]; onChosen: function(id){selectedProfile=profiles.find(function(p){return p.id===id});closePicker()} }
    Client.SubscriptionUsage { id: usage; x: 570; y: 20; width: 300; appWindow: win }
    Client.Choice { id: choice; x: 20; y: 20; width: 210; model: ["Авто","sing-box","Xray"]; values: ["auto","sing-box","xray"] }
    Client.ConnectionModes { id: modes; x: 20; y: 100; width: 900; onChanged: function(tun,proxy){modes.tun=tun;modes.proxy=proxy} }
    Client.ConsoleView { id: logView; x: 20; y: 330; width: 800; height: 350; appWindow: win; sourceKey: "test" }
    ScrollView { id: outer; x: 840; y: 330; width: 140; height: 300; contentWidth: availableWidth; contentHeight: 1000; clip: true
        Client.RoutingApplications { id: routing; appWindow: win; y: 45; width: outer.availableWidth; height: 250 }
        Label { id: domainRules; y: routing.y + routing.height + 16; text: "Domain rules" }
    }
    Client.ThemedMenu { id: themeMenu; parent: win.contentItem; appWindow: win
        Client.ThemedMenuItem { id: themeItem; appWindow: win; text: "Настройки подписки" }
        Client.ThemedMenuItem { id: protectedItem; appWindow: win; text: "Копировать ссылку"; visible: false }
    }
    SignalSpy { id: copied; target: logView; signalName: "copyRequested" }
    SignalSpy { id: activated; target: choice; signalName: "activated" }
    TestCase {
        name: "ClientInteractions"
        when: windowShown
        function init() {
            win.requestActivate()
            tryCompare(win,"active",true)
        }
        function test_01_engine_picker_mouse() {
            var arrow=findChild(choice,"choiceIndicator")
            verify(arrow.width>0&&arrow.height>0)
            tryCompare(arrow,"status",Image.Ready)
            verify(Math.abs(arrow.y+arrow.height/2-choice.height/2)<=0.5)
            mouseClick(choice,100,20)
            tryCompare(choice.popup,"visible",true)
            var list=choice.popup.contentItem
            tryVerify(function(){return list.itemAtIndex(2)!==null})
            mouseClick(list.itemAtIndex(2),60,20)
            tryCompare(choice,"selectedValue","xray")
            compare(activated.count,1)
            mouseClick(choice,100,20)
            tryCompare(choice.popup,"visible",true)
            tryVerify(function(){return list.itemAtIndex(1)!==null})
            mouseClick(list.itemAtIndex(1),60,20)
            tryCompare(choice,"selectedValue","sing-box")
            compare(activated.count,2)
            win.requestActivate()
            choice.forceActiveFocus()
            tryCompare(choice,"activeFocus",true)
            choice.popup.close()
        }
        function test_02_both_connection_modes() {
            var tun=findChild(modes,"tunModeSwitch"),proxy=findChild(modes,"proxyModeSwitch")
            verify(tun!==null);verify(proxy!==null)
            var tunCard=findChild(modes,"tunModeCard"),proxyCard=findChild(modes,"proxyModeCard")
            compare(tunCard.width,proxyCard.width);compare(tunCard.height,proxyCard.height)
            compare(tun.mapToItem(modes,0,0).y,proxy.mapToItem(modes,0,0).y)
            modes.width=650;wait(30)
            compare(tunCard.width,proxyCard.width);compare(tunCard.height,proxyCard.height)
            compare(tun.mapToItem(modes,0,0).y,proxy.mapToItem(modes,0,0).y)
            modes.width=900;wait(30)
            mouseClick(tun,20,15);compare(modes.tun,true);compare(modes.proxy,false)
            mouseClick(proxy,20,15);compare(modes.tun,true);compare(modes.proxy,true)
            mouseClick(tun,20,15);compare(modes.tun,false);compare(modes.proxy,true)
        }
        function test_03_console_preserves_scroll_and_selection() {
            var rows=[]
            for(var i=0;i<180;++i)rows.push({key:String(i),level:i%3?"INFO":"ERROR",text:i+" "+"long line ".repeat(40)})
            logView.follow=false;logView.rows=rows
            var viewport=findChild(logView,"logViewport"),text=findChild(logView,"logConsole")
            tryVerify(function(){return viewport.contentHeight>viewport.height*2&&viewport.contentWidth>viewport.width})
            viewport.contentY=200;viewport.contentX=120;text.select(3,20)
            var selected=text.selectedText
            rows=rows.slice();rows.push({key:"180",level:"WARNING",text:"new entry"});logView.rows=rows
            wait(30)
            compare(viewport.contentY,200);compare(viewport.contentX,120);compare(text.selectedText,selected)
            logView.follow=true
            tryVerify(function(){return Math.abs(viewport.contentY-(viewport.contentHeight-viewport.height))<2})
            rows=rows.slice();rows.push({key:"181",level:"INFO",text:"latest"});logView.rows=rows
            wait(30)
            verify(Math.abs(viewport.contentY-(viewport.contentHeight-viewport.height))<2)
            logView.follow=false
            var horizontal=findChild(logView,"logHorizontalScrollBar"),vertical=findChild(logView,"logVerticalScrollBar")
            verify(horizontal.size<1);verify(vertical.size<1)
            viewport.contentX=0
            mouseClick(horizontal,horizontal.width-15,horizontal.height/2)
            tryVerify(function(){return viewport.contentX>0})
            viewport.contentY=viewport.contentHeight-viewport.height
            mousePress(vertical,vertical.width/2,vertical.height-15)
            mouseMove(vertical,vertical.width/2,30,80)
            mouseRelease(vertical,vertical.width/2,30)
            tryVerify(function(){return viewport.contentY<viewport.contentHeight-viewport.height-10})
        }
        function test_11_ping_status_and_selected_server() {
            compare(LatencyText.format(null, null, false), "—")
            compare(LatencyText.format(null, "timeout", false), "Тайм-аут")
            compare(LatencyText.format(null, "timeout", true), "Timed out")
            compare(LatencyText.format(null, "failed", false), "N/A")
            compare(LatencyText.format(24.7, "success", true), "25 ms")

            var previousProfiles = serverPicker.profiles
            var previousSelection = serverPicker.selectedProfile
            var profile = {id: "timeout", name: "Fixture", host: "127.0.0.1",
                           port: 1080, protocol: "socks", latency_ms: null, latency_status: "timeout"}
            try {
                serverPicker.profiles = [profile]
                serverPicker.selectedProfile = profile
                serverPicker.clicked()
                var list = findChild(serverPicker, "quickServerList")
                verify(list !== null)
                tryVerify(function() { return list.itemAtIndex(0) !== null })
                var latency = findChild(list.itemAtIndex(0), "quickServerLatency")
                compare(latency.text, "Тайм-аут")
            } finally {
                serverPicker.closePicker()
                tryCompare(findChild(serverPicker, "quickServerDialog"), "visible", false)
                serverPicker.profiles = previousProfiles
                serverPicker.selectedProfile = previousSelection
            }
        }
        function test_06_console_edge_selection_and_plain_copy() {
            var row="select text ".repeat(80)+"LAST COLUMN"
            logView.follow=false;logView.rows=[{key:"copy",level:"INFO",text:row}]
            var viewport=findChild(logView,"logViewport"),text=findChild(logView,"logConsole")
            viewport.contentX=0;viewport.contentY=0
            wait(40)
            mousePress(viewport,15,20)
            mouseMove(viewport,viewport.width+25,20,120)
            tryVerify(function(){return viewport.contentX>40},2000)
            var before=viewport.contentX
            logView.rows=[{key:"copy",level:"INFO",text:row},{key:"append",level:"WARNING",text:"appended while selecting"}]
            wait(150)
            tryVerify(function(){return viewport.contentX>before},2000)
            verify(logView.documentPending)
            mouseRelease(viewport,viewport.width+25,20)
            tryCompare(logView,"documentPending",false)
            verify(text.selectedText.length>60)
            text.selectAll();logView.copySelection()
            compare(copied.signalArguments[copied.count-1][0],row+"\nappended while selecting")
            text.deselect()
            var copiesBefore=copied.count
            text.forceActiveFocus();tryCompare(text,"activeFocus",true)
            text.select(0,11);keyClick(Qt.Key_C,Qt.ControlModifier)
            compare(copied.count,copiesBefore+1)
            compare(copied.signalArguments[copied.count-1][0],"select text")
            text.deselect()
            viewport.contentX=300
            mousePress(viewport,viewport.width-40,20)
            mouseMove(viewport,-15,20,100)
            tryVerify(function(){return viewport.contentX<200},2000)
            mouseRelease(viewport,-15,20)
            verify(text.selectedText.length>0)
        }
        function test_07_console_new_source_starts_at_left_edge() {
            var viewport=findChild(logView,"logViewport"),text=findChild(logView,"logConsole")
            logView.follow=false;logView.sourceKey="main";logView.rows=[{key:"main",level:"INFO",text:"wide ".repeat(300)}]
            wait(40);viewport.contentX=800;text.select(2,20)
            logView.sourceKey="core";logView.rows=[{key:"core",level:"INFO",text:"Core connected"}]
            wait(40);compare(viewport.contentX,0);compare(text.selectedText,"")
            verify(text.text.indexOf("Core")>=0)
        }
        function test_07_quick_server_search_and_select() {
            mouseClick(serverPicker,100,20)
            var dialog=findChild(serverPicker,"quickServerDialog"),search=findChild(serverPicker,"quickServerSearch"),list=findChild(serverPicker,"quickServerList")
            tryCompare(dialog,"visible",true)
            search.text="Germany"
            tryCompare(list,"count",1)
            tryVerify(function(){return list.itemAtIndex(0)!==null})
            mouseClick(list.itemAtIndex(0),100,25)
            tryCompare(dialog,"visible",false)
            compare(serverPicker.selectedProfile.id,"de")
            var group=findChild(serverPicker,"serverPickerNameGroup"),name=findChild(serverPicker,"serverPickerName")
            for(var width of [280,200,350]) {
                serverPicker.width=width;wait(20)
                var center=group.mapToItem(serverPicker,group.width/2,group.height/2)
                verify(Math.abs(center.x-serverPicker.width/2)<0.6)
                verify(Math.abs(center.y-serverPicker.height/2)<0.6)
                compare(name.verticalAlignment,Text.AlignVCenter)
            }
            serverPicker.width=280
        }
        function test_10_activity_switches_all_sources_with_follow_paused() {
            activityLoader.active=true
            tryCompare(activityLoader,"status",Loader.Ready)
            var view=activityLoader.item,category=findChild(view,"logCategory"),day=findChild(view,"logDay")
            tryVerify(function(){return view.events.length===1})
            compare(day.currentText,"2026-10-25")
            view.follow=false
            for(var index=0;index<6;index++) {
                category.currentIndex=index;category.activated(index)
                tryVerify(function(){return !view.loading&&view.events.length===1&&view.events[0].id===view.categories[index]})
                verify(findChild(view,"activityConsole").plainText.indexOf(view.categories[index]+" entry")>=0)
            }
            activityLoader.active=false
        }
        function test_09_log_error_hints_keep_unknown_errors_visible() {
            for(var message of ["network is unreachable","lookup disabled.invalid NXDOMAIN","DNS SERVFAIL","local error: tls: bad record MAC","http2: ClientConn.Close","DNS packet unexpected EOF","i/o timeout","address already in use"]) {
                verify(LogText.hint(message,true).length>0)
                verify(LogText.hint(message,false).length>0)
            }
            compare(LogText.hint("unknown engine failure",true),"")
        }
        function test_11_activity_console_fits_available_height() {
            activityLoader.active=true
            tryCompare(activityLoader,"status",Loader.Ready)
            var view=activityLoader.item,console=findChild(view,"activityConsole")
            view.follow=false
            for(var available of [650,500,300,230]) {
                activityLoader.height=available
                tryVerify(function(){return Math.abs(console.y+console.height-view.height)<1})
                verify(console.height>0)
                view.loadError="Ошибка службы: файлы недоступны. ".repeat(10)
                tryVerify(function(){return Math.abs(console.y+console.height-view.height)<1})
                verify(console.height>=0)
                view.loadError=""
            }
            activityLoader.height=650;activityLoader.active=false
        }
        function test_08_subscription_quota_and_expiry() {
            usage.usage={upload:100,download:200,total:1000,expire:1}
            compare(usage.ratio,0.3);compare(usage.expired,true)
            verify(usage.expiryText.indexOf("Истёк")===0)
            usage.usage={download:400,total:0,expire:4000000000}
            compare(usage.ratio,0);verify(usage.trafficText.indexOf("∞")>0)
            verify(usage.expiryText.indexOf("Действует до")===0)
            usage.usage=null
            verify(usage.expiryText.indexOf("не передан")>0)
        }
        function test_04_routing_wheel_moves_page_at_both_list_edges() {
            var list = findChild(routing, "routingApplications")
            var page = outer.contentItem
            list.positionViewAtBeginning()
            page.contentY = page.originY
            mouseWheel(list, 65, 120, 0, -120)
            tryVerify(function() { return list.contentY > list.originY })
            tryCompare(list, "moving", false)
            compare(page.contentY, page.originY)

            list.positionViewAtEnd()
            tryCompare(list, "atYEnd", true)
            mouseWheel(list, 65, 120, 0, -120)
            tryVerify(function() { return domainRules.mapToItem(outer, 0, 0).y < outer.availableHeight })
            tryCompare(page, "moving", false)
            verify(list.atYEnd)

            var pagePosition = page.contentY
            mouseWheel(list, 65, 160, 0, 120)
            tryCompare(list, "atYEnd", false)
            tryCompare(list, "moving", false)
            compare(page.contentY, pagePosition)

            list.positionViewAtBeginning()
            tryCompare(list, "atYBeginning", true)
            page.contentY = page.originY + 65
            mouseWheel(list, 65, 120, 0, 120)
            tryVerify(function() { return page.contentY < page.originY + 65 })
            tryCompare(page, "moving", false)
            verify(list.atYBeginning)
        }
        function test_08_subscription_header_and_ping() {
            serversLoader.active = true
            try {
                tryCompare(serversLoader, "status", Loader.Ready)
                var view = serversLoader.item
                var header = findChild(view, "subscriptionHeader")
                var expiry = findChild(view, "subscriptionExpiry")
                var traffic = findChild(view, "subscriptionTraffic")
                var count = findChild(view, "subscriptionServerCount")
                var ping = findChild(view, "subscriptionPing")
                var refresh = findChild(view, "subscriptionRefresh")
                var refreshIcon = findChild(refresh, "subscriptionRefreshIcon")
                verify(header && expiry && traffic && count && ping && refresh && refreshIcon)
                tryCompare(refreshIcon, "available", true)
                for (var width of [710, 920]) {
                    serversLoader.width = width
                    waitForRendering(view)
                    var fields = [expiry, traffic, count, refresh, ping]
                    for (var i = 0; i < fields.length; ++i) {
                        var item = fields[i], position = item.mapToItem(header, 0, 0)
                        verify(position.y >= 0 && position.y + item.height <= header.height + 1)
                        if (i > 0)
                            verify(position.x >= fields[i - 1].mapToItem(header, fields[i - 1].width, 0).x)
                    }
                    verify(ping.mapToItem(header, ping.width, 0).x <= header.width)
                }
                compare(expiry.text, "Без срока действия")
                compare(count.text, "2 сервера")
                compare(refresh.text, "Обновить подписку")
                mouseClick(refresh)
                compare(win.refreshedSubscription, "subscription")
                compare(ping.text, "Пинг")
                compare(view.serverCountText(11), "11 серверов")
                mouseClick(ping)
                compare(win.pingedProfiles, ["one", "two"])
                win.english = true
                compare(count.text, "2 servers")
                compare(ping.text, "Ping")
                compare(view.serverCountText(1), "1 server")
            } finally {
                win.english = false
                serversLoader.active = false
            }
        }
        function test_08_traffic_graph_keeps_rates_and_connection_counts_separate() {
            var graph = createTemporaryObject(trafficFixture, win.contentItem, {width: 700, y: 130})
            verify(graph !== null)
            compare(findChild(graph, "trafficDownload").value, "—")
            graph.connected = true
            graph.metrics = {download_bps: 2000, upload_bps: 600, connections: 15,
                download_total: 3000, upload_total: 900}
            graph.samples = [
                {time: 1000, down: 1000, up: 400, connections: 9},
                {time: 2000, down: 2000, up: 600, connections: 15},
                {time: 3000, down: 1800, up: 500, connections: null}
            ]
            compare(graph.peak, 2000)
            compare(graph.connectionPeak, 15)
            verify(graph.hasConnections)
            compare(findChild(graph, "trafficDownload").value, "2000 B/s")
            compare(findChild(graph, "trafficUpload").value, "600 B/s")
            compare(findChild(graph, "trafficConnections").value, "15")
            graph.connected = false
            compare(findChild(graph, "trafficConnections").value, "—")
            compare(graph.connectionPeak, 15)
        }
        function test_04_routing_wheel_moves_page_when_the_list_fits() {
            var list = findChild(routing, "routingApplications")
            var page = outer.contentItem
            win.routingAppCount = 2
            tryCompare(list, "count", 2)
            tryVerify(function() { return list.contentHeight < list.height })
            list.positionViewAtBeginning()
            page.contentY = page.originY
            try {
                mouseWheel(list, 65, 60, 0, -120)
                tryVerify(function() { return page.contentY > page.originY })
                compare(list.contentY, list.originY)
            } finally {
                win.routingAppCount = 50
                page.contentY = page.originY
            }
        }
        function test_05_light_menu_hover_and_hidden_actions() {
            win.light=true;themeMenu.popup(250,250)
            tryCompare(themeMenu,"visible",true)
            wait(50)
            mouseMove(themeItem,40,15)
            tryCompare(themeItem,"hovered",true)
            compare(themeItem.lightTheme,true)
            verify(themeItem.background.color!=="transparent")
            compare(protectedItem.height,0)
            themeMenu.close()
        }
        function test_04_light_theme_choices() {
            choice.popup.close()
            wait(30)
            win.light=true
            mouseClick(choice,100,20)
            tryCompare(choice.popup,"visible",true)
            tryVerify(function(){return choice.popup.contentItem.itemAtIndex(2)!==null})
            var option=choice.popup.contentItem.itemAtIndex(2)
            mouseMove(option,30,15)
            tryCompare(option,"hovered",true)
            verify(option.contentItem.color!==option.background.color)
            mouseClick(option,30,15)
            compare(choice.selectedValue,"xray")
        }
    }
}

}
