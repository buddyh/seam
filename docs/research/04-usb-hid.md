# USB and HID sharing over LAN: fact-finding (as of 2026-12-01)

Scope: share arbitrary USB peripherals (example: USB foot pedal) from one machine to others on the LAN. Targets: macOS (Apple Silicon, recent macOS) and Linux (Arch / Omarchy, Hyprland). Windows optional.

Method: web search and fetch of kernel.org, Apple developer pages and forums, vendor pages, and GitHub READMEs. Items I could not confirm are in the "Unverified" list at the end.

---

## 1. Linux usbip

**Kernel pieces.** The kernel USB/IP driver is split into a server side (`usbip-host`, which exports a device) and a client side (`vhci-hcd`, a virtual host controller that holds the imported device). Userspace tools live in `tools/usb/usbip` in the kernel tree. Sources: kernel.org USB/IP protocol doc (https://docs.kernel.org/usb/usbip_protocol.html). I could not fetch the driver pages (bind/unbind, module names) in this session, so those details are unverified below.

**Protocol (verified from the kernel doc).**
- Server exports devices and client imports them. The device driver for the exported device runs on the client.
- Device listing: `OP_REQ_DEVLIST` (0x8005) and `OP_REP_DEVLIST` (0x0005), on a short TCP connection.
- Import: `OP_REQ_IMPORT` (0x8003) and `OP_REP_IMPORT` (0x0003). A new TCP connection is used, identified by bus ID. On success the connection stays open and carries URB traffic.
- URB traffic: `USBIP_CMD_SUBMIT` / `USBIP_RET_SUBMIT`, `USBIP_CMD_UNLINK` / `USBIP_RET_UNLINK`. Multiple URBs can be in flight. Multi-byte fields are network byte order.
- Documented version: v1.1.1 (0x0111). Source: https://docs.kernel.org/usb/usbip_protocol.html

**Security (verified from the kernel doc, plus secondary sources).**
- The protocol page describes no authentication and no encryption. Devices are identified only by bus ID. Source: the kernel doc page above.
- Kernel mailing list: "by default, all of the usbip network traffic is unencrypted and unauthenticated." Source: https://lists.openwall.net/linux-kernel/2013/09/19/234 (secondary; the search snippet is the only evidence I read).
- Oracle VirtualBox docs say the link is unencrypted and no authorization is required, and recommend a VPN for public networks. Source: https://docs.oracle.com/en/virtualization/virtualbox/6.0/admin/usbip.html
- Common workaround: tunnel over SSH. Sources: https://hackaday.com/2025/02/27/linux-fu-usb-everywhere and https://github.com/turistu/usbip-ssh
- An optional GnuTLS-based `--auth` existed in a 2013 usbip 1.2.1 patch, but its messages say USB traffic stayed unencrypted. Treat built-in crypto as version and build dependent. Source: https://sourceforge.net/p/usbip/mailman/message/35003716 (secondary).
- Keystroke timing can leak information even when traffic is encrypted. Source: same 2013 list thread (secondary). Relevant for keyboards and pedals.

**Latency and reliability.** Not verified. The protocol is URB-level over TCP, so latency depends on the network and on TCP. Interrupt-IN polling over TCP is plausible for a pedal but I did not measure it.

**Current state.** The kernel doc is maintained with many versions (5.13 through 7.2 indexed). The protocol is stable and the doc has not changed meaning across them in what I read. Whether the Arch `usbip` tools package is current is unverified.

**Platform note.** No open-source USB/IP client for macOS was found (see section 3).

## 2. VirtualHere

Sources read this session:
- Linux server page: https://www.virtualhere.com/usb_server_software (fetched; says it runs on any Linux, userspace only, "No compilation or kernel modules are required")
- macOS server page: https://www.virtualhere.com/osx_server_software (fetched)
- Client page: https://www.virtualhere.com/usb_client_software (fetched)
- Search results for purchase and pricing (https://www.virtualhere.com/purchase, not fetched)

Findings:
- **Server platforms:** Linux (any distro, any arch, userspace, no kernel modules), Android (Google Play), macOS and Windows (separate pages). macOS server: "works on MacOS 10.15 or later on (Intel and Silicon)", with a universal build for Apple Silicon and Intel.
- **Client platforms:** Windows x86_64 (Win10/11, Server 2016+) and ARM64, Linux (GUI and console; the GUI "uses the built-in Linux usbip client driver"), macOS "for Intel/Apple Silicon MacOS 12 or later".
- **Kernel extensions:** The macOS pages I read do not mention kexts, drivers, or system extensions. That suggests no kext is needed, but it is not stated. Treat as unverified.
- **HID:** No explicit HID statement on any of the pages. The client page notes "Microphones/webcams wont work via VirtualHere". HID (foot pedal) support is therefore unverified; it should be tested with a real device.
- **Licensing:** The trial is "restricted to sharing one device at a time" (one generic build, no time limit). More devices need a purchased license. The server license is per server. A forum user said "$49", which is unverified and must not be used as a price. Client is said to be free on some pages, but I did not find that stated on the client page. Unverified.
- **Known issue:** One forum post says the server stopped working after macOS Tahoe 26.0.1. Single anecdote, unverified.

Open question: whether VirtualHere on macOS uses a driver for the client side. Its client page implies the client is a normal app. Unverified.

## 3. Other options, and what macOS allows without kernel extensions

### 3a. Commercial and open-source network USB tools

- **FlexiHub (Eltima), USB Network Gate.** Subscription pricing; enterprise on request. A third-party listing says FlexiHub runs on Intel and Apple Silicon. FlexiHub's own changelog says USB sharing on Apple M1 was added "without using macOS kernel extensions". Sources: https://wiki.eltima.com/user-guides/flexihub-mac/whats-new-in-this-version.html (search snippet), https://www.eltima.com/products/usb-over-ethernet/purchase/. USB Network Gate single-license price shown as $159.95 (search snippet, unverified). Its SDK doc says the daemon package targets Intel Macs with macOS 11 and earlier; unclear whether this applies to the consumer app. Unverified.
- **usbredir (SPICE).** LGPLv2.1 library and tools, `usbredirect` for TCP export. Source: https://www.spice-space.org/usbredir.html and https://gitlab.freedesktop.org/spice/usbredir. A SPICE developer said in 2024 it "works on Mac" with no Mac to test. A user reported failures with Homebrew and MacPorts builds. No maintained, verified macOS client found.
- **usbipd-mac (beriberikix/usbipd-mac).** A macOS USB/IP server (exports from Mac to Linux), MIT license, macOS 11+. Fetched README says the server "serves devices from userspace through IOKit" and needs no system extension for devices it can serve. But it says releasing claimed devices "needs the DriverKit USB transport entitlements", that Apple denied the request on 25 February 2026, and that Apple redirected to `com.apple.developer.usb.host-controller-interface`, which the README says is for a USB/IP client. The project is "early development". Source: https://github.com/beriberikix/usbipd-mac (fetched).
- **pyusbip, usbipd (Python), jiegec/usbip (Rust), sing-usbip (Go).** Servers that export from macOS or libusb hosts. None found is a macOS USB/IP client. Sources: https://pypi.org/project/pyusbip/, https://pypi.org/project/usbipd/0.0.5/, https://docs.rs/crate/usbip/0.4.0/source/README.md, https://pkg.go.dev/github.com/sagernet/sing-usbip. Maintenance status unverified.

**Gap confirmed:** I found no open-source USB/IP client that lets a Mac import (attach) remote devices.

### 3b. Can macOS create a virtual USB host controller in user space or DriverKit?

- **Entitlement:** `com.apple.developer.usb.host-controller-interface` appears in IOUSBHostControllerInterface.h. A developer forum thread says it is requested through Apple's entitlement request form (title "Request for Entitlement - com.apple.developer.usb.host-controller-interface", area USB, macOS). Source: https://developer.apple.com/forums/thread/802495 (search snippet; no Apple answer confirmed in the snippet).
- **Other USB entitlements (from a forum search):** `com.apple.security.device.usb` (App Sandbox), `com.apple.developer.accessory-access.usb` (restricted, provisioning profile), `com.apple.vm.device-access` (virtualization apps), `com.apple.developer.driverkit.transport.usb` (DriverKit USB transport). Source: the same forum search.
- **USBDriverKit:** Apple documents it for drivers for physical or non-class USB devices. Its doc says nothing about creating a virtual device. Sources: https://developer.apple.com/documentation/usbdriverkit.md and https://developer.apple.com/documentation/usbdriverkit/iousbhostdevice.md. A forum thread asks about virtual devices and limits; no answer found.
- **Conclusion (partly verified):** A user-space app cannot be a USB host controller. The only documented route I found is a restricted entitlement that Apple must grant. usbipd-mac's experience (denied, then redirected) suggests it is very hard to get. Whether USBDriverKit can present a virtual USB device to the system is unverified.

### 3c. Virtual HID devices on macOS

- **CoreHID (macOS 15.0+).** `HIDVirtualDevice` creates a virtual HID device. Use `HIDVirtualDevice.Properties(descriptor:vendorID:)`, then `activate(delegate:)`, then `dispatchInputReport(data:timestamp:)`. Source: https://developer.apple.com/documentation/corehid/hidvirtualdevice.md (search snippet; the fetched page only gave the title, so the details are from the search summary). Also https://developer.apple.com/documentation/corehid/creatingvirtualdevices.md (not fetched).
- **Entitlement:** `com.apple.developer.hid.virtual.device`, required for CoreHID's virtual device. Forum posts say it is restricted and must be requested from Apple; some requests stuck for months (one at 2.5 months). Sources: https://developer.apple.com/forums/thread/843327, https://developer.apple.com/forums/thread/845599, https://developer.apple.com/forums/thread/820708. DTS said the restriction is intentional because virtual HID devices can be used for attacks. Source: https://developer.apple.com/forums/thread/840311 (search snippet).
- **Deprecated entitlement:** `com.apple.developer.driverkit.family.hid.virtual.device` is described by Apple as defunct; should not be included. Source: https://developer.apple.com/forums/thread/840311.
- **Not a DEXT entitlement:** DTS says `com.apple.developer.hid.virtual.device` should never be placed in a DEXT. Source: the same forum thread family (secondary).
- **Accessibility prompt and nil return:** A forum poster says the initializer shows an Accessibility prompt that the docs do not mention. Another reports `HidVirtualDevice` returning nil on macOS 15.0. Source: https://developer.apple.com/forums/thread/764540.
- **IOHIDUserDevice (legacy):** The legacy header in IOKitUser says the entitlement `com.apple.developer.hid.virtual.device` is required to create a device. CoreHID's `hidDevice` property is typed `IOHIDUserDevice?`, so the legacy object sits underneath. Source: https://opensource.apple.com/source/IOKitUser/IOKitUser-1726.11.1/hidsystem.subproj/IOHIDUserDevice.h.auto.html (not fetched; search snippet). I found no Apple deprecation notice for IOHIDUserDevice. foohid was not in any result; treat as unknown.
- **Paid program:** A forum thread says the entitlements currently require the paid developer program. Forum report, unverified.

### 3d. DriverKit virtual HID device (Karabiner approach)

- Karabiner-DriverKit-VirtualHIDDevice (pqrs-org, archived mirror referenced; kmonad and xd2 forks exist). A `.pkg` installer, then activation through the Karabiner Manager app, and a root daemon. Source: https://github.com/pqrs-org/Karabiner-DriverKit-VirtualHIDDevice (search snippet; not fetched).
- Signing: a standard developer account lacks DriverKit permissions; the project needed special approval from Apple. Source: search snippet from karabiner results.
- User approval: System Settings > Login Items & Extensions > Driver Extensions. If the toggle never appears, third-party security software may be blocking it; allowlist Team ID G43BCU2T37 and bundle ID org.pqrs.Karabiner-DriverKit-VirtualHIDDevice. Source: https://karabiner-elements.pqrs.org/docs/help/troubleshooting/driver-alert-keeps-showing-up/ (search snippet).
- Platform support: README lists macOS 26 Tahoe for Intel and Apple Silicon. Source: search snippet from karabiner results. A third-party PR says driver v8.0.0 is the current protocol; unverified.
- **Regression:** Since macOS 26.4 Beta 1 (March 2026 reports), DriverKit virtual HID devices do not receive events from the built-in MacBook keyboard; external keyboards are fine. Karabiner issue #4402 is referenced. No Apple confirmation or fix found. Sources: https://developer.apple.com/forums/thread/817009, https://developer.apple.com/forums/thread/817003.

### 3e. Reading HID devices from user space on macOS

- **IOHIDManager** enumerates and opens devices. `kIOHIDOptionsTypeSeizeDevice` opens exclusive access, so the system and other clients get no events from that device. Source: Apple `IOHIDManager.h` (https://opensource.apple.com/source/IOKitUser/IOKitUser-1726.41.1/hid.subproj/IOHIDManager.h.auto.html, search snippet).
- **Input Monitoring:** A developer found that a device opened fine but reports never arrived; an Apple engineer suspected missing Input Monitoring authorization. Keyboards and mice are the classes most tied to that permission. Apple has no definitive statement I could find on whether seizing a non-keyboard device needs it. Sources: https://developer.apple.com/forums/thread/735999, https://developer.apple.com/forums/thread/696673, https://developer.apple.com/forums/thread/828052 (search snippets).
- **Permission state:** `IOHIDRequestAccess` may return stale "granted" until relaunch. Source: https://developer.apple.com/forums/thread/696673 (search snippet).
- **Seizing from a DriverKit extension:** A community gist says a seized device is not hidden from IOHIDManager enumeration. Unverified.
- **Rust bindings:** `iohidmanager` crate (latest 0.10.4 per docs.rs). Source: https://docs.rs/crate/iohidmanager/latest/source/Cargo.toml.orig. Not checked for maintenance; hidapi-rs not found in search.

## 4. Linux side for HID

- **UHID (`/dev/uhid`).** User space acts as a HID transport driver. Open `/dev/uhid` once per device. Send `UHID_CREATE2` first; no I/O is possible before. Send raw device input with `UHID_INPUT2`. Receive `UHID_OPEN` / `UHID_CLOSE`, `UHID_GET_REPORT` / `UHID_SET_REPORT` (must be answered). Closing the fd destroys the device. The node is dynamically numbered, so udev creates `/dev/uhid`. Sources: https://www.kernel.org/doc/html/latest/hid/uhid.html (fetched), with the `uhid-example.c` sample in the kernel tree.
  - Gap: the fetched page does not list `uhid_create2_req` fields (vendor, product, bus, descriptor). Those are in the kernel header `include/uapi/linux/uhid.h`, not checked.
  - Gap: no file permission or group guidance on the fetched page. Udev rules for `/dev/uhid` (e.g., a `uaccess` tag) are unverified.
- **uhid-virt crate.** Safe wrapper for UHID. Latest found 0.0.8, MIT OR Apache-2.0, depends on `uhidrs-sys`. Repo: https://github.com/flukejones/uhid-virt. Maintenance: low star/release activity; "used in 2 crates" per lib.rs. Source: https://docs.rs/crate/uhid-virt/0.0.8/features and https://lib.rs/crates/uhid-virt (search snippet). Unverified recency.
- **evdev / EVIOCGRAB.** Exclusive grab of an input device so other clients get no events. Released on exit. Source: https://lore.kernel.org/lkml/20080815022453.GA9438@anvil.corenet.prv/T/ (RFC thread, shared vs exclusive grab; merge status unverified) and the evtest `--grab` patch (https://cos.googlesource.com/third_party/overlays/chromiumos-overlay/+/37ef52451cee706caee6612a885e4c277f7c74aa/app-misc/evtest/files/1.29-add-grab-flag.patch).
- **hidraw / udev / non-root access:** Not covered by any search result. Unverified.
- **Other crates (not verified this session):** `evdev` (Rust bindings for evdev), `input-linux`, `evdevil` (docs.rs examples include a grab example: https://docs.rs/crate/evdevil/0.4.2/source/examples/grab.rs), `hidapi` (hidapi-rs; not verified), `usbip` (Rust, https://docs.rs/crate/usbip/0.4.0/source/README.md, a libusb-backed server, not a client on Linux), `jiegec/usbip` (https://www.github.com/jiegec/usbip), `io-kit-sys` (not searched).

## 5. Recommendation: raw HID forwarding vs. key translation

**Short answer.** For a foot pedal, the simplest and most robust option is usually to **forward input reports and recreate the device on the receiver with a virtual HID device**, but only on Linux is this straightforward. On macOS the receiver side is blocked by entitlements. The simplest path for a Mac receiver is to **translate to key or pointer events** and inject them with a standard API, with no virtual HID device at all. This is unverified in this session (see below).

Tradeoffs:

| Approach | Works with vendor apps expecting real VID/PID | Latency | Permissions | What breaks |
|---|---|---|---|---|
| Full USB/IP | Yes (real device on the client, real VID/PID) | Network + TCP; unmeasured | Linux: root for bind/attach; macOS receiver: not possible today | Security (no crypto); macOS client not available; keystroke timing leaks |
| Raw HID forwarding + uhid (Linux receiver) | Yes if descriptor and VID/PID copied | Network + one userspace hop; unmeasured | Root or udev rule for `/dev/uhid` | Vendor-specific reports need exact descriptor; feature reports need GET/SET handling |
| Raw HID forwarding + CoreHID / IOHIDUserDevice (macOS receiver) | Yes if the entitlement is granted | Network only | Restricted entitlement from Apple; Accessibility prompt; may return nil | Entitlement blocked; DriverKit regression on 26.4 beta (built-in keyboard) |
| Key translation (re-emit keystrokes) | Only apps that accept keystrokes; no VID/PID | Lowest complexity | Linux: uinput or uhid; macOS: Accessibility (CGEvent) or Input Monitoring for the sender | Vendor-specific buttons (non-keyboard usages, vendor pages) cannot be expressed; mapping must be maintained |
| Share via existing product (VirtualHere, FlexiHub) | Yes (real device) | Unmeasured | Vendor-managed | License cost; proprietary; not controlled by you |

Notes:
- A foot pedal is typically either a keyboard-style HID device or a vendor HID device. If it is keyboard-style, key translation is far simpler. If the vendor app needs the real VID/PID or vendor reports, raw forwarding is required.
- Keep both paths in the design: a generic "raw HID report" channel (sender reads with IOHIDManager on macOS or hidraw on Linux, sends reports over the network), and a receiver that either recreates the device (uhid) or translates to keys. This keeps the sender code the same.
- Sender side on macOS: IOHIDManager with seize (exclusive) so the local machine does not also act on the pedal. Input Monitoring may be needed; verify on a real device.
- Security: any network path needs TLS or an SSH tunnel. Do not reuse plain usbip ports.

Unverified (for this recommendation): latency numbers; whether CGEvent key injection works without extra entitlements on current macOS (not searched; from background knowledge, the usual requirement is Accessibility permission, to verify); whether the target foot pedal is keyboard-class or vendor-class.

## 6. Crates and projects (maintenance status)

| Name | What | Status found | Source |
|---|---|---|---|
| `uhid-virt` | Safe Linux UHID wrapper | 0.0.8 latest seen; low use | https://docs.rs/crate/uhid-virt/0.0.8/features |
| `uhidrs-sys` | Low-level UHID bindings | 4 stable releases | https://lib.rs/crates/uhidrs-sys |
| `evdevil` | Evdev API with grab example | 0.4.2 | https://docs.rs/crate/evdevil/0.4.2/source/examples/grab.rs |
| `iohidmanager` | IOKit HID manager bindings for macOS | 0.10.4 | https://docs.rs/crate/iohidmanager/latest/source/Cargo.toml.orig |
| `usbip` (Rust) | libusb-backed USB/IP server | 0.4.0 | https://docs.rs/crate/usbip/0.4.0/source/README.md |
| `jiegec/usbip` | USB/IP sharing library | not checked | https://www.github.com/jiegec/usbip |
| `karabiner-driverkit` | Rust bindings for the Karabiner DriverKit driver | 4 releases | https://lib.rs/crates/karabiner-driverkit |
| hidapi-rs, input-linux, io-kit-sys | not verified | not verified | not searched successfully |

## Unverified list

1. Latency of usbip over LAN (no measurement found).
2. VirtualHere: HID device support (foot pedal); macOS client kernel-extension status; current server and client prices; whether the client is free.
3. VirtualHere: "$49" server license (forum comment only).
4. Whether `com.apple.developer.usb.host-controller-interface` is granted to a USB/IP client (forum only; usbipd-mac denial suggests no).
5. Whether USBDriverKit can present a virtual USB device to the system.
6. CoreHID `HIDVirtualDevice` full API (only the summary was read; the fetched page had only the title).
7. Whether IOHIDUserDevice is deprecated, or what happens with foohid on current macOS (no source found).
8. Whether seizing a non-keyboard HID device needs Input Monitoring on macOS 26/27.
9. Whether the macOS 26.4 DriverKit virtual HID regression is fixed (Karabiner issue #4402 not read).
10. Karabiner's DriverKit virtual HID protocol version (v8.0.0 from a third-party PR).
11. Linux: `uhid_create2_req` fields, `/dev/uhid` permissions, udev rules for non-root, hidraw access (not fetched).
12. Linux: usbip driver internals (usbip-host, vhci-hcd bind/unbind, tool package status on Arch).
13. EVIOCGRAB shared-vs-exclusive patch merge status.
14. hidapi-rs version and backend (not found).
15. CGEvent key injection requirements on current macOS (not searched).
16. usbipd-mac recent activity (no commit date found in README).
17. FlexiHub and USB Network Gate current prices; whether Apple Silicon consumer app is supported (vendor price pages not fetched).
18. Whether the Mac server app of VirtualHere is affected by the Tahoe 26.0.1 issue (single forum anecdote).
