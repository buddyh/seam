import Foundation
import Testing
@testable import SeamKit

@Test func decodesStatusAndIgnoresUnknownFields() throws {
    let json = """
    {"name":"mac","fingerprint":"ab","role":"source","input":true,"future":1,
     "peers":[{"name":"linux-box","fingerprint":"cd","addr":"192.0.2.3:7461","edge":"right",
               "connected":true,"remote_addr":"192.0.2.3:7461","latency_ms":3,"extra":[1]}],
     "focus":{"where":"remote","peer":"linux-box"},
     "features":{"clipboard":true,"speakers":true,"mic":false},
     "permissions":{"accessibility":true}}
    """
    let value = try JSONDecoder().decode(JSONValue.self, from: Data(json.utf8))
    let st = try value.decode(Status.self)
    #expect(st.name == "mac")
    #expect(st.peers.first?.latencyMs == 3)
    #expect(st.focus.isRemote && st.focus.peer == "linux-box")
    #expect(st.features["mic"] == false)
    #expect(st.permissions["accessibility"] == true)
}

@Test func decodesNullPeerFields() throws {
    let json = #"{"name":"p","fingerprint":"x","addr":null,"edge":null,"connected":false,"remote_addr":null,"latency_ms":null}"#
    let p = try JSONDecoder().decode(PeerInfo.self, from: Data(json.utf8))
    #expect(p.addr == nil && p.latencyMs == nil && !p.connected)
}

@Test func secureInputNoticeNamesTheApp() throws {
    let json = #"{"name":"mac","secure_input":{"active":true,"app":"Terminal"}}"#
    let st = try JSONDecoder().decode(Status.self, from: Data(json.utf8))
    #expect(st.secureInput.notice == "Paused: Terminal is using secure input")
    let unnamed = try JSONDecoder().decode(Status.self, from: Data(#"{"name":"mac","secure_input":{"active":true,"app":null}}"#.utf8))
    #expect(unnamed.secureInput.notice == "Paused: An app is using secure input")
    // An older daemon sends no field; that means off.
    let old = try JSONDecoder().decode(Status.self, from: Data(#"{"name":"mac"}"#.utf8))
    #expect(old.secureInput.notice == nil)
}

private let audioJSON = """
{"speakers_mode":"manual","mic_mode":"auto","call_guard":true,"speakers_routed":false,"mic_routed":true,
 "held":true,"future":1,"call":{"local":{"active":false,"apps":[]},"peer":{"active":true,"apps":["Google Chrome"]}}}
"""

@Test func decodesAudioStatus() throws {
    let st = try JSONDecoder().decode(Status.self, from: Data(#"{"name":"mac","audio":\#(audioJSON)}"#.utf8))
    let a = try #require(st.audio)
    #expect(a.speakersMode == .manual && a.micMode == .auto && a.callGuard)
    #expect(a.micRouted && !a.speakersRouted && a.held)
    #expect(a.peerCall == CallState(active: true, apps: ["Google Chrome"]))
    #expect(!a.localCall.active)
    #expect(a.heldNotice(localName: "mac", peerName: "linux-box") == "Held: call in Google Chrome on linux-box")
}

@Test func statusWithoutAudioStillDecodes() throws {
    // Daemon 0.1.0 sends no audio object.
    let st = try JSONDecoder().decode(Status.self, from: Data(#"{"name":"mac","features":{"mic":true}}"#.utf8))
    #expect(st.audio == nil)
    // A malformed audio object must not break the status either.
    let bad = try JSONDecoder().decode(Status.self, from: Data(#"{"name":"mac","audio":"nope"}"#.utf8))
    #expect(bad.audio == nil && bad.name == "mac")
}

@Test func audioToleratesMissingKeysAndUnknownModes() throws {
    let a = try JSONDecoder().decode(AudioState.self, from: Data(#"{"speakers_mode":"weird"}"#.utf8))
    #expect(a.speakersMode == .manual && a.micMode == .auto && a.callGuard && !a.held)
}

@Test func heldNoticeNamesBothMachinesAndHidesWhenNotHeld() {
    var a = AudioState(held: true, localCall: CallState(active: true, apps: ["Zoom"]),
                       peerCall: CallState(active: true, apps: ["Teams", "Discord"]))
    #expect(a.heldNotice(localName: "mac", peerName: "linux-box") == "Held: call in Zoom on mac, Teams and Discord on linux-box")
    a.held = false
    #expect(a.heldNotice(localName: "mac", peerName: "linux-box") == nil)
}

@Test func setAudioParamsSendOnlyGivenKeys() {
    #expect(AudioState.setParams(mic: .manual) == ["mic_mode": .string("manual")])
    #expect(AudioState.setParams(speakers: .auto, callGuard: false)
        == ["speakers_mode": .string("auto"), "call_guard": .bool(false)])
}

@Test func decodesRealDaemonStatusWithoutHeld() throws {
    // Exact `seam ctl status` output of the audio daemon before `held` existed.
    let json = #"{"audio":{"call":{"local":{"active":false,"apps":[]},"peer":{"active":false,"apps":[]}},"call_guard":true,"mic_mode":"auto","mic_routed":false,"speakers_mode":"manual","speakers_routed":false},"features":{"clipboard":false,"mic":false,"speakers":false},"fingerprint":"cad7","focus":{"peer":null,"where":"local"},"input":false,"name":"ui-test","peers":[],"permissions":{"accessibility":true},"role":"source","secure_input":{"active":false,"app":null,"blocked":false}}"#
    let st = try JSONDecoder().decode(Status.self, from: Data(json.utf8))
    #expect(st.audio == AudioState())
}

@Test func appNamesAreSanitizedForDisplay() {
    #expect(CallState.displayName("  Zoom\u{202E}\n ") == "Zoom")
    #expect(CallState.displayName("\u{200F}\u{0007} ") == nil)
    let long = CallState.displayName(String(repeating: "a", count: 100))
    #expect(long?.count == CallState.maxNameLength && long?.hasSuffix("...") == true)
    let call = CallState(active: true, apps: ["", "Teams\u{202E}", "\u{0}"])
    #expect(call.displayApps == ["Teams"])
    #expect(call.appList == "Teams")
    // Every name filtered away still reads as a call.
    #expect(CallState(active: true, apps: [""]).appList == "an app")
}

@Test func statusTracksSeamsDecodeErrorWhenSeamsPayloadIsMalformed() throws {
    // Missing or null seams (older daemon) leaves seamsDecodeError nil.
    let omitted = try JSONDecoder().decode(Status.self, from: Data(#"{"name":"mac"}"#.utf8))
    #expect(omitted.seams.isEmpty && omitted.seamsDecodeError == nil)

    let nullSeams = try JSONDecoder().decode(Status.self, from: Data(#"{"name":"mac","seams":null}"#.utf8))
    #expect(nullSeams.seams.isEmpty && nullSeams.seamsDecodeError == nil)

    let emptySeams = try JSONDecoder().decode(Status.self, from: Data(#"{"name":"mac","seams":[]}"#.utf8))
    #expect(emptySeams.seams.isEmpty && emptySeams.seamsDecodeError == nil)

    // Malformed seam entry (unknown edge) preserves Status decoding but flags seamsDecodeError.
    let badEntry = try JSONDecoder().decode(
        Status.self,
        from: Data(#"{"name":"mac","seams":[{"monitor":"main","edge":"diagonal","peer":"linux-box"}]}"#.utf8)
    )
    #expect(badEntry.name == "mac")
    #expect(badEntry.seams.isEmpty)
    #expect(badEntry.seamsDecodeError != nil)

    // Wrong JSON type for seams also flags seamsDecodeError.
    let wrongType = try JSONDecoder().decode(
        Status.self,
        from: Data(#"{"name":"mac","seams":"not-an-array"}"#.utf8)
    )
    #expect(wrongType.name == "mac")
    #expect(wrongType.seams.isEmpty)
    #expect(wrongType.seamsDecodeError != nil)

    // Memberwise init preserves seamsDecodeError and defaults it to nil.
    let clean = Status(name: "mac")
    #expect(clean.seamsDecodeError == nil)
    let flagged = Status(name: "mac", seamsDecodeError: "corrupt")
    #expect(flagged.seamsDecodeError == "corrupt")
}

@Test func peerDetailsSeparateLiveAndSavedAddresses() {
    var peer = PeerInfo(name: "Desktop", connected: true, remoteAddr: "live")
    #expect(peer.addressDescription == "live · Incoming only")
    peer.addr = "saved"
    #expect(peer.addressDescription == "live · Dial saved")
    peer.connected = false
    #expect(peer.addressDescription == "Dial saved")
    peer.addr = nil
    #expect(peer.addressDescription == "Incoming only")
}

@Test func peerEditsClearOnlyTheRequestedField() {
    let peer = PeerInfo(name: "Desktop", addr: "saved", edge: "right")
    #expect(peer.updateParams(address: "saved", edge: nil) == ["name": .string("Desktop"), "edge": .null])
    #expect(peer.updateParams(address: nil, edge: "right") == ["name": .string("Desktop"), "addr": .null])
}

@Test func idleAudioExplainsAutomaticRoutingWithoutClaimingPlayback() {
    var status = Status(name: "Mac", features: ["mic": true], audio: AudioState())
    #expect(status.audioRoute(microphone: true) == "No peer connected")
    status.peers = [PeerInfo(name: "Desktop", connected: true)]
    #expect(status.audioRoute(microphone: true) == "Waiting for remote input")
    status.input = false
    #expect(status.audioRoute(microphone: true) == "Input sharing off")
    status.audio?.held = true
    #expect(status.audioRoute(microphone: true) == "Held off by Call Guard")
    #expect(status.audioRoute(microphone: false) == "Not routed")
    status.features["mic"] = false
    #expect(status.audioRoute(microphone: true) == "Sharing off")
    status.audio?.speakersRouted = true
    #expect(status.audioRoute(microphone: false) == "Routed to this Mac")
}
