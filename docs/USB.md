# USB, input, and virtual terminals

The design for the USB and input track ([ROADMAP.md](ROADMAP.md#track-usb-and-input-parallel-starts-after-p3-m--in-progress)):
the xHCI driver, the USB bus and hubs, HID and the input class, `vt` virtual terminals, and USB
mass storage. [ADR-0015](adr/0015-usb-input-vt.md) records the decision.

Behavior reference: sys/dev/usb (controller/xhci.c, usb_hub.c, usb_device.c, usb_transfer.c,
input/usbhid.c, storage/umass.c), sys/dev/hid (hidbus.c, hidmap.c, hkbd.c, hms.c, hcons.c, hsctrl.c), sys/dev/kbd,
sys/dev/kbdmux, sys/dev/evdev, sys/dev/vt and sys/teken. FreeBSD is the specification of what
userland sees, not the source of the code ([ADR-0007](adr/0007-license-and-clean-implementation.md)).
Where FreeBSD has no driver (UAS, virtio-input), the specifications are the reference: xHCI 1.2,
USB 2.0 and 3.2, HID 1.11 and its usage tables, T10 SAM/SPC/SBC and UAS-2, and virtio 1.2 §5.8.

## 1. Goals and non-goals

### 1.1 Goals

- **FreeBSD's userland view.** The names (`xhci0`, `usbus0`, `uhub0`, `usbhid0`, `hidbus0`,
  `hkbd0`, `hms0`, `umass0`, `da0`, `ttyv0`–`ttyv7`), `devinfo`/`pnpinfo` strings, `devctl` events,
  `/dev` nodes, `usbconfig` output, the kbd, `vt`, and `consio` ioctls, and FreeBSD's evdev ABI.
  `kbdcontrol`, `vidcontrol`, `moused`, `usbconfig`, `getty`, and `login` run unmodified. The
  ground truth is FreeBSD 15.1 on the same QEMU machines (`tests/corpus/freebsd/usb/`).
- **Hardware the reference machines have.** xHCI on PCI (the X870E's AMD and ASMedia hosts) and on
  ACPI (`PNP0D10`, the Sky1's ten hosts), USB 2 and 3 hubs, HID keyboards and mice, and USB disks.
- **Hot plug is ordinary.** A device can leave at any moment, mid-transfer, with its file system
  mounted. That fails I/O with `ENXIO`; it never panics or leaks DMA.
- **Testable on the host.** TRB and context encoding, descriptor parsing, HID report descriptors,
  SCSI CDBs and sense data, and the terminal emulator live in `lib/` crates, tested and fuzzed on
  the host.
- **Performance parity** for the component measured before hardware: `vt` text output (§10).

### 1.2 Non-goals for the track

- Controllers other than xHCI (EHCI, OHCI, UHCI, DWC3 device mode). Every reference machine and
  emulator here has xHCI. USB4 tunneling, isochronous transfers (audio, video), and the device side.
- HID devices beyond keyboards, mice, and tablets (touchpads with gestures, game controllers,
  consumer and system controls arrive as later drivers on the same `hidbus`).
- USB serial, network, and Wi-Fi drivers (with P7 and later). `usbdump`/`usb_pf`.
- Graphics beyond the GOP framebuffer (M-G). `vt` draws into the boot framebuffer only.
- Mouse cut and paste in `vt`, and splash screens.

## 2. Principles

1. **The hardware owns the rings; the types say whose turn it is.** A TRB slot is either the
   producer's or the consumer's, decided by the cycle bit. The ring types make writing a slot the
   controller owns impossible, and the event ring's dequeue pointer only moves past what was read.
2. **A request is completed exactly once** (DRIVER-MODEL.md §9.1). A USB `Transfer` is an owned
   value handed to an endpoint and handed back in a `Completion`. Cancelling, timing out, stalling,
   and unplugging are all ways to complete it, never to lose it.
3. **Matching is on interfaces, as FreeBSD does.** A device's interfaces are the children drivers
   match. A driver that wants the whole device (a hub) matches on its device class.
4. **Transports below, classes above.** HID is a bus (`hidbus`) whose transport is USB today and can
   be I2C later. Input devices publish to the input class, disks to the storage class, terminals to
   the tty layer. A class never knows the transport.
5. **One thread explores a bus.** Connects, disconnects, resets, and enumeration on one USB bus
   are serialized by its explore thread, as FreeBSD's `usb_explore`. Transfers do not go through
   it. Until its first exploring is done (the root hub attached, then passes until no new hub
   appears), each bus holds the root mount back (`root_mount_hold`, as `usbusN`): a root not
   found yet, such as a USB disk, is waited for, with FreeBSD's `Root mount waiting for:` line
   each second; a root already there is mounted at once. The ktests wait for the holds too.
   A hub found on a port is explored at once, before the next port, as `uhub_explore_sub`
   goes down into it, so devices behind hubs are numbered as FreeBSD numbers them. At boot the
   root hubs come in bus-unit order, each once the one before has its `uhub`, and no bus
   explores until every root hub is there (FreeBSD's per-bus threads race for this; the shape,
   every root hub first, is FreeBSD's). `USB_READ_DIR` (§5.5), and so `usbconfig`, lists the
   boot's devices root hubs by bus, then the first exploring's devices by bus and index, and
   later ones as they come. Every xHCI bus is USB 3.0 (`5.0Gbps Super Speed USB v3.0`) with a
   SuperSpeed root hub, whatever ports the controller has, as FreeBSD's `xhci` sets `usbrev`.

## 3. Crates

| Crate | Kind | Contents |
|---|---|---|
| `drivers/usb/xhci/hw` | pure, host-tested, fuzzed | Register layouts, TRB types and encoding, rings (command, transfer, event; link TRBs, cycle state), input/device/endpoint/slot contexts in 32- and 64-byte forms, the event decoder |
| `lib/protocol/usb` | pure, host-tested, fuzzed | Standard descriptors (device, configuration, interface, endpoint, SuperSpeed companion, BOS, string), standard requests, speeds and max-packet rules, route strings |
| `lib/protocol/hid` | pure, host-tested, fuzzed | Report-descriptor parser into typed collections, report fields and usages; report extraction; the usage tables used (generic desktop, keyboard, buttons, LEDs); `hidmap`, usages mapped to evdev events by a driver's tables |
| `lib/protocol/scsi` | pure, host-tested | CDBs, `INQUIRY`/`READ CAPACITY` data, fixed and descriptor sense data, BBB CBW/CSW, UAS IUs |
| `lib/protocol/vtterm` | pure, host-tested, fuzzed | The terminal emulator: an ECMA-48 parser with `teken`'s xterm behavior, a screen of cells, scrollback, and a damage set |
| `sys/usb` | kernel | The USB bus: devices, endpoints and pipes, transfers, the explore thread, enumeration, hubs (root and external), `ugen` and `/dev/usb` |
| `sys/hid` | kernel | `hidbus`: children by top-level collection, report routing, `hidraw`; `hidmap`'s kernel half (the evdev device a driver's tables describe) |
| `sys/input` | kernel | The input class: kbd and `kbdmux`, keymaps, `sysmouse` |
| `sys/evdev` | kernel | evdev: `/dev/input/eventN`, per-open client queues, the `EVIOC*` ioctls, the `kern.evdev` sysctls |
| `sys/vt` | kernel | Virtual terminals: windows over `lib/protocol/vtterm`, the framebuffer renderer, switching, the console sink |
| `drivers/usb/xhci/driver` | driver | The controller, on PCI and ACPI |
| `drivers/usbhid`, `drivers/input/hkbd`, `drivers/input/hms`, `drivers/input/hcons`, `drivers/input/hsctrl` | drivers | The USB transport for `hidbus`; the keyboard, mouse, consumer-control, and system-control drivers on `hidbus` |
| `drivers/usb/umass` | driver | USB mass storage, BBB and UAS, publishing `da*` |
| `drivers/input/virtio-input` | driver | virtio keyboards and tablets, publishing to the input class directly |

`drivers/gpu/firmware/fb-console` stays the early console. `sys/vt` takes the framebuffer over from it when it
starts, and the early console's contents become `ttyv0`'s first screen.

## 4. xHCI

### 4.1 Attach

- **PCI** (class `0c0330`) and **ACPI** (`PNP0D10`, `_CRS` memory and interrupt) attach the same
  core; the two front ends differ only in how they get registers and interrupts. QEMU's `virt`
  exposes xHCI on PCI only, so the ACPI front end is host-tested with fake resources and first runs
  on the Sky1 at P8.
- **Handoff.** The USB legacy support extended capability is claimed from firmware (OS-owned
  semaphore, wait for the BIOS-owned bit to clear, SMI enables off) before reset.
- **Reset and setup.** Halt, reset, wait for `CNR`; program `MaxSlotsEn`, the DCBAA, scratchpad
  buffers (count from `HCSPARAMS2`), the command ring, and one event ring per interrupter. The
  context size (32 or 64 bytes, `HCCPARAMS1.CSZ`) is a type parameter of the context views.
- **Interrupts.** MSI-X with one interrupter per vector up to the CPU count (a few transfers per
  interrupter are steered by endpoint), MSI with one, then INTx. The filter acknowledges `IMAN.IP`
  and wakes the interrupter's thread; the thread drains the event ring and moves `ERDP` once per
  batch.
- **DMA.** One `DmaTag` from the controller's constraints (`AC64`; 4 KiB boundary rules for rings
  and contexts; 64 KiB TRB boundary rule for data). Rings and contexts are `DmaCoherent`; data
  buffers are mapped per transfer and split into TRBs at 64 KiB boundaries.

### 4.2 Rings

`drivers/usb/xhci/hw` defines `ProducerRing` (command and transfer rings) and `EventRing`. A producer ring
hands out a `Reservation` of n TRBs, which the caller fills; committing writes the first TRB's
cycle bit last, after a release fence, so the controller never sees a half-written chain. Link
TRBs and the toggle-cycle bit are the ring's business. Each enqueued TRB's physical address is
returned so completions can be matched to it. The event ring reads TRBs while their cycle bit
matches the consumer state and yields typed `Event`s (`CommandCompletion`, `Transfer`,
`PortStatusChange`, `HostController`, `MfindexWrap`, …).

### 4.3 Commands

The command ring is shared; a command is a future-like `CommandTicket` completed by the matching
`CommandCompletion` event (by TRB address). Callers in thread context sleep on it with a timeout
(5 s, as FreeBSD's command timeout); on timeout the driver aborts the ring (`CRCR.CA`) and the
command completes with `Aborted`. Enable/disable slot, address device (with and without `BSR`),
configure and evaluate endpoint, reset and stop endpoint, set TR dequeue pointer, and reset device
are the commands used.

### 4.4 Endpoints and transfers

Each endpoint context has a transfer ring and a table from TRB address to the in-flight
`Transfer`. Submitting a transfer builds its TRB chain (setup, data, status for control; normal TRBs
for bulk and interrupt; event data TRB at the end, so a short packet still reports the whole
transfer), commits it, and rings the doorbell. A `Transfer` event completes the transfer whose
last TRB it names, with the actual length from the residue.

Errors: a **stall** completes the transfer with `Stalled` and leaves the endpoint halted until the
owning driver clears it (`CLEAR_FEATURE(ENDPOINT_HALT)` then reset endpoint, which `sys/usb` does
as one call); **babble** and **transaction errors** complete with their status and the endpoint is
reset. **Timeouts and cancellation** stop the endpoint, complete every transfer the stop left
pending with `Cancelled` or `TimedOut`, and move the dequeue pointer past them. Bulk streams (for
UAS) give each stream its own ring under one endpoint: `open_streams` reconfigures configured bulk
endpoints (dropped and added in one Configure Endpoint) with a linear stream context array of as
many entries as asked, the controller's `MaxPSASize`, and each companion allow; a transfer names its
stream, and a stream's transfer event is matched by the ring that holds its TRB. A timeout or an
`abort_stream` cancels one stream (stop, its TR dequeue moved) and rings the others again, so other
tags' commands go on.

### 4.5 Root hub

The controller's ports are presented to `sys/usb` as a hub, through the same `Ports` trait an
external hub implements (§5.3): port status and change bits, reset (warm reset on USB 3), power,
and the port's speed. `PortStatusChange` events kick the bus's explore thread. USB 2 and USB 3
ports come from the supported-protocol capabilities, so a USB 3 device's port pairs are known.

## 5. The USB bus

### 5.1 Devices and identity

`sys/usb` keeps, per bus, a table of `UsbDevice`s: speed, route string, parent hub and port, slot,
address, the device descriptor and the active configuration, and its endpoints. A device's
interfaces become children of the framework node of the device's parent (the hub), each with
`Ident::Usb(UsbIdent)`:

```rust
pub struct UsbIdent {
    pub vendor: u16, pub product: u16, pub release: u16,
    pub class: u8, pub subclass: u8, pub protocol: u8,          // device
    pub if_class: u8, pub if_subclass: u8, pub if_protocol: u8, // interface
    pub interface: u8, pub config: u8,
}
```

Drivers match on vendor and product, on interface class/subclass/protocol, or on device class,
with the ranks FreeBSD's `usb_lookup` gives each (vendor-specific wins over class). The child's bus
data is a `UsbInterface` handle: its descriptors, its endpoints as typed pipes, and the device's
default control pipe.

### 5.2 Enumeration

On a connect, the explore thread resets the port, reads the speed, enables a slot, addresses the
device (with `BSR` first for full-speed devices, to read the first 8 bytes and set ep0's max
packet), reads the device descriptor, the configuration descriptors (sized by `wTotalLength`), the
string descriptors FreeBSD reads (language, manufacturer, product, serial), and the BOS on USB 3.
It picks configuration 1 unless a quirk says otherwise, configures the endpoints, sets the
configuration, and adds each interface as a child. Attaching drivers to them is the framework's
job; enumeration does not wait for it.

A disconnect marks the device `Gone`: its pipes fail new transfers with `Gone`, every in-flight
transfer completes with `Gone`, the framework detaches the children (DRIVER-MODEL.md §10.3), and the
slot is disabled once the last pipe is dropped.

An interface's node is deleted, not only detached, when its device is unconfigured or unplugged,
when `USB_IFACE_DRIVER_DETACH` takes its driver, and when its hub stops
(`Manager::delete_child`, FreeBSD's `device_delete_child` in `usb_detach_device_sub` and
`uhub_detach`). A node left behind kept the interface, and with it the `UsbDevice` it named: each
unplug or `set_config` added one to its hub.

### 5.3 Hubs

`uhub` is a driver on device class 9 that implements `Ports` over hub-class requests and a status
change interrupt endpoint. USB 2 hubs with transaction translators set the slot's TT fields (and
`MTT` for multi-TT hubs); USB 3 hubs get `SET_HUB_DEPTH` and the route string. The root hub is
`uhub0` on `usbus0`, as on FreeBSD; a hub's children are its ports' devices' interfaces.

### 5.4 Pipes and transfers

```rust
pub struct Transfer { /* buffer (DmaBuf or a mapped Uio), length, flags (short ok, zero packet), timeout */ }
pub struct Completion { pub transfer: Transfer, pub status: UsbStatus, pub actual: usize }

impl ControlPipe   { pub fn request(&self, s: &Sleepable, setup: Setup, data: DataStage<'_>) -> Result<usize, UsbError>; }
impl BulkPipe      { pub fn submit(&self, t: Transfer, done: Done) -> Result<(), Rejected>; }
impl InterruptPipe { pub fn submit(&self, t: Transfer, done: Done) -> Result<(), Rejected>; }
```

`Done` is a completion callback run in the interrupter's thread, or a `Sleepable` wait for
synchronous use. Interrupt pipes keep a fixed number of transfers queued; a HID driver re-submits
in its completion. `Rejected` hands the transfer back, so even a failed submission cannot lose it.

### 5.5 `ugen` and `/dev/usb`

`usbconfig` and libusb (FreeBSD's `libusb20` with its `ugen20` backend) reach devices through
`/dev/usbctl`, the `/dev/usb/B.D.E` nodes, and the `/dev/ugenB.D` links, with the `USB_*` requests
of `usb_ioctl.h` (FreeBSD's `usb_dev.c`, `usb_generic.c`, `usb_device.c`). `sys/usb/src/ugen`
implements them; the structures and request numbers are in `lib/base/abi/src/usb.rs`, held to 15.1's
headers by `abi-check`, and what depends on data alone (the request checks, the `USB_READ_DIR`
listing, the root hub's descriptors, FIFO buffer sizes) in `lib/protocol/usb/src/ugen.rs`.

- **Nodes.** `/dev/usbctl` is `root:operator` 0644. A device gets `usb/B.D.0` (its default control
  endpoint) and the link `ugenB.D` when it is addressed, and `usb/B.D.E` for each endpoint number
  of its configuration (every alternate setting's; read for IN, write for OUT) while it is
  configured, all `root:operator` 0600 and gone with the device or its configuration, the
  endpoint nodes last made first, as FreeBSD destroys them. The root hub is `ugenB.1` with
  FreeBSD's xHCI root hub descriptors (`xhci_devd`, `xhci_confd`: a USB 3.0 hub with a status
  endpoint), and answers standard requests itself, as `xhci_roothub_exec` does (its language
  table is FreeBSD's `"\001"`).
- **Finding devices.** Nodes name a location (bus, index); each request finds the device there,
  as `usb_ref_device` does, and fails with `ENXIO` once it left. A device's session (kept by a
  re-enumeration) tells it from one plugged in later at the same place; an endpoint node's opens
  end with the configuration they were made under. Each open of the control node is its own pair
  of FIFOs (64 at most); an endpoint node opens once per direction (`EBUSY`).
- **`/dev/usbctl`.** `USB_READ_DIR` lists the links in the order they were made
  (`usb_read_symlink`'s format); `USB_GET_TEMPLATE` and `USB_SET_TEMPLATE` (`PRIV_DRIVER`) keep
  `hw.usb.template`, which nothing reads: there is no device side.
- **Requests about the device.** `USB_GET_DEVICEINFO` (`usbd_fill_deviceinfo`), the device and
  configuration descriptors (`USB_GET_FULL_DESC` reads another index from the device),
  `USB_GET_STRING_DESC` (length first, then the whole, into FreeBSD's 255-byte area),
  `USB_GET_CONFIG`, `USB_GET_ALTINTERFACE`, `USB_GET_PLUGTIME`, `USB_GET_POWER_MODE`,
  `USB_GET_POWER_USAGE` (`bMaxPower` × 2), `USB_GET_DEV_PORT_PATH`, `USB_DEVICESTATS` (each
  device counts its transfers' outcomes by type), `USB_GET_IFACE_DRIVER` (`umass0: <...>`),
  `USB_IFACE_DRIVER_ACTIVE`, and the endpoint FIFOs' interface and endpoint descriptors.
- **Control transfers.** `USB_DO_REQUEST` needs the descriptor open for writing; `SET_ADDRESS`,
  `SET_CONFIGURATION`, and `SET_INTERFACE` need `PRIV_DRIVER`; a standard request to an endpoint
  needs that endpoint, and clearing its halt resets the controller's side too
  (`usb_check_request`). A short read is an error (`EIO`) unless `USB_SHORT_XFER_OK`.
- **Changing the device.** `USB_IFACE_DRIVER_DETACH` (`PRIV_DRIVER`) detaches an interface's
  driver with FreeBSD's `umass0: at uhub0, port 4, addr 1 (disconnected)` line, and none attaches
  to it until the device is configured again. `USB_DEVICEENUMERATE` (`PRIV_DRIVER`), `USB_SET_CONFIG`,
  and `USB_SET_POWER_MODE` to off (the device unconfigured, its port disabled) and back on are
  done by the bus's explore thread, as FreeBSD's `re_enumerate_wait` has `uhub_explore` do them,
  and the request waits until it has, the interfaces' drivers attached. (It once stopped waiting
  when the old device object was marked gone, before the new one was in place: `libusb_reset_device`
  could return with no device to open, or no driver.) Enumerating again resets the port, addresses the device on a
  new slot, reads its descriptors, and configures it, keeping its index, `plugtime`, session, and
  power mode, so libusb's handles stay good. Hubs (the root hub too) start in `SAVE`, other devices
  in `ON`, as `uhub_attach` and `usb_alloc_device` leave them.
- **FIFO transfers** (`USB_FS_*`, `sys/usb/src/ugen/fs.rs`): `USB_FS_INIT` names the open's array
  of `usb_fs_endpoint`s, `USB_FS_OPEN` (and `_STREAM`) opens one on an endpoint with
  `usbd_transfer_setup`'s sizes, `USB_FS_START` reads its frames' lengths and a write's data from
  user memory, `USB_FS_COMPLETE` writes a read's data, the lengths moved, the frames done, and the
  status back, `USB_FS_STOP` cancels, `USB_FS_CLEAR_STALL_SYNC` clears a halt, `USB_FS_CLOSE` and
  `USB_FS_UNINIT` end them (a descriptor closed without it has its transfers cancelled by the
  explore thread). Frames go to the endpoint one after another; a short frame read ends the
  transfer unless `USB_FS_FLAG_MULTI_SHORT_OK`, and is `USB_ERR_SHORT_XFER` unless a short flag
  is set; `USB_FS_FLAG_FORCE_SHORT` ends a write of whole packets with a zero-length one. A control
  transfer's first frame is its setup packet, checked as `USB_DO_REQUEST` checks it. `poll` and
  kqueue report a completion waiting (`POLLIN` on a descriptor open for reading, as FreeBSD keeps
  the transfers on the read FIFO).
- **Knobs.** `hw.usb` has FreeBSD's for the parts of the stack here, in GENERIC's order: the
  core's, `hw.usb.timings`, and `uhub`'s, `ugen`'s, `dev`'s, `usbhid`'s, `umass`'s, and `xhci`'s.
  `hw.usb.ugen.debug` logs each `ugen` request; the other debug levels are only kept. FreeBSD has
  no `dev.ugen` nodes (`ugen` is not a newbus device), and neither does this.

The ways this differs from FreeBSD (isochronous transfers, other alternate settings, `read(2)` and
`write(2)` on endpoint nodes, power saving, quirks, hub-class requests to the root hub) are in
[compat-deviations.md](compat-deviations.md#drivers). `tests/user/usbtest.c` checks the nodes and
libusb (descriptors, strings, control transfers, an INQUIRY over a Bulk-Only disk's bulk endpoints
after detaching `umass`, a stall cleared, a reset bringing the driver back) here and on FreeBSD
15.1 (`freebsd-usertests --usb`); the QEMU shell cases run 15.1's own `usbconfig` against what it
prints there (`tests/corpus/freebsd/usb/qemu/usbconfig-ugen.txt`).

## 6. HID and the input class

### 6.1 `hidbus`

`usbhid` attaches to interface class 3, reads the report descriptor, and becomes a `hidbus`: one
child per top-level application collection (keyboard, mouse, consumer control, …), with the
collection's usage as its identity, as FreeBSD's `hidbus` does. The transport interface
(`HidTransport`: get and set report, set idle, set protocol, the interrupt-in stream, and output
reports) is what an I2C-HID transport would implement later.

The interrupt-in stream runs only while some child wants it, as `hid_intr_start`/`hid_intr_stop`
do: a child calls `intr_start` when it has a consumer and `intr_stop` when the last goes away,
reports go only to started children, and the transport pauses (`HidTransport::pause`, which must
not sleep) once none is started. `hkbd` starts at attach, since the kbd layer always listens;
`hms` starts when its evdev node is first opened and stops at the last close.

`lib/protocol/hid` parses the report descriptor into typed fields (usage page and range, logical and
physical limits, report ID, size, count, flags) and extracts values from reports. It never panics
on a bad descriptor; it returns an error and `usbhid` falls back to the boot protocol where the
interface supports it. An interface that gives no descriptor at all attaches with an empty one, so
nothing binds under its `hidbus` (FreeBSD's `hidbus_attach` ignores the failed request).

`hidraw` (`sys/hid/src/hidraw.rs`, FreeBSD's `hidraw.c`) gives hidapi and libfido2 a device's
reports raw. As on FreeBSD, where it is a module GENERIC leaves out, it attaches only once loaded:
`kldload hidraw` (or `hidraw_load=YES` on the kernel command line) gives every `hidbus` a child of
its own, index 255 ("<name> Raw HID Device", alongside `hkbd` and `hms`, which keep their
collections), and `kldunload` detaches them (`hidrawN: detached`); `kldstat` lists `hidraw.ko` while
it is loaded. `/dev/hidrawN` is `root:operator` 0600 and opens once at a time. An open starts the
interrupt stream and queues the reports whole (63 at most, the ID byte kept); `read(2)` returns one
report, or after `HIDRAW_GET_REPORT_DESC` (uhid mode) whole input-report-sized chunks, or with
`HIDRAW_SET_IMMED` one read by `GET_REPORT`; `write(2)` sends an output report on the interrupt
OUT pipe, or by `SET_REPORT` without one (`hidbus_write`). It answers the uhid-style requests
(`HIDRAW_GET_REPORT_DESC`, `HIDRAW_GET_REPORT`, `HIDRAW_SET_REPORT`, `HIDRAW_SET_IMMED`,
`HIDRAW_GET_REPORT_ID`, `HIDRAW_GET_DEVICEINFO`) and the Linux-style ones (`HIDIOCGRDESCSIZE`,
`HIDIOCGRDESC`, `HIDIOCGRAWINFO`, `HIDIOCGRAWNAME`, `HIDIOCGRAWPHYS`, `HIDIOCGRAWUNIQ`, and the
feature, input, and output gets and sets), with report sizes from `hid_report_size_max`; poll and
kqueue say when a report is queued. FreeBSD's `uhid` is not here: with `usbhid` enabled (the
default) it never wins an interface. `tests/user/hidraw.c` checks it here and on FreeBSD 15.1.

### 6.2 Keyboards and mice

- `hkbd` turns keyboard reports into key down/up events (with rollover detection), LEDs from the
  kbd layer back into an output report, and FreeBSD's autorepeat (the kbd layer's, not the
  device's).
- `hms` turns mouse and tablet reports into relative or absolute pointer events and buttons, wheel
  and horizontal wheel included.
- `hcons` (Consumer Control, page 0x0c usage 1) and `hsctrl` (System Control, Generic Desktop usage
  0x80) are a keyboard's or remote's extra collections: volume, mute, media, brightness, browser
  and application keys, and power, sleep, and wake. Each reports through its own evdev device
  ("<name> Consumer Control", "<name> System Control", phys `hconsN`/`hsctrlN`), with
  `hcons.c`'s and `hsctrl.c`'s usage-to-key tables; a relative Volume becomes `KEY_VOLUMEUP` or
  `KEY_VOLUMEDOWN` pressed and released once per step. As on FreeBSD, the power key is an evdev
  `KEY_POWER` and nothing more: it does not shut down or reach `acpi_button`.
- `hms`, `hcons`, and `hsctrl` share `hidmap` (FreeBSD's `hidmap.c`): `lib/protocol/hid::hidmap` probes a
  collection against a driver's tables (entries for one usage or a run, events or callbacks,
  required or forbidden), makes an item per mapped input value, and turns each report into the
  events whose values changed. Array slots release the key they held and press the one their
  value names; where two usages share a key (`hcons`'s Sleep and Sleep Mode), a report's presses
  and releases are merged first and reported in code order, as `hidmap_sync_keys` does. FreeBSD's
  quirks are kept: values past a short report's end read 0, and a range array reports its map
  entry's first code. `sys/hid::hidmap` builds the evdev device from the items, starts the reports
  at the first open and stops them at the last close, and adds `dev.<driver>.N.debug` (15.1's
  GENERIC has `HID_DEBUG`). The ktest `hcons_and_hsctrl_on_a_media_key_interface` attaches a
  `hidbus` over a test transport with the board keyboard's interface 1 (`hid::OPI6P_KEYBOARD_MEDIA`,
  captured on the board: Consumer Control and System Control as bits) and its identity, and
  `tests/user/hcons.c` checks the nodes' identity, bits, sysctls, and attach lines and reads the
  events its reports become. QEMU has no USB device with these collections.
- `virtio-input` (`vtinputN`, after FreeBSD's `vtblk` and `vtrnd`) reads the device's name,
  serial, ID, properties, event bits, and axis ranges from its configuration space into an evdev
  device as it stands, and keeps the event queue full of buffers. Events are already evdev events.
  A device with keyboard keys (keys a HID keyboard can name) is also a `kbd`, like `hkbd`: its
  keys go through the input class, which repeats them itself (the device's repeats are dropped),
  and the lock LEDs go back on the status queue. Any other device reports straight to evdev, like
  `hms`.

### 6.3 The input class

`KbdSource` and `PointerSource` are the driver traits. Above them `sys/input` provides what
FreeBSD's userland expects:

- **kbd.** It follows `kbd.c`, `kbdmux.c`, and `hkbd.c`:
  - Each keyboard is `kbdN` at the lowest free index, with a node named for its driver
    (`/dev/hkbd0`, `/dev/vtinput0`) and the link `/dev/kbdN`. `kbdmux0` is `kbd0`: we have no
    `atkbd`, which is FreeBSD's `kbd0` on q35.
  - Keyboard drivers report HID usages. The class repeats the last key pressed (`kb_delay1`, then
    `kb_delay2`) and reads keys in the keyboard's mode, as `hkbd` emulates an AT keyboard:
    - `K_RAW`: AT set-1 scancodes, with prefixes and PrintScreen's and Pause's fake Shift and Ctrl.
    - `K_CODE`: keycodes.
    - `K_XLATE`: actions through the keyboard's own keymap (`genkbd_keyaction`), with dead keys
      and Alt-keypad compose.
    - The default keymap, accent map, and function key strings are `kbdtables.h`'s.
  - Ownership is `kbd_allocate`'s: one owner at a time.
    - `kbdmux0` takes each keyboard as it registers, in `K_RAW`, and decodes the scancodes itself.
    - The console owns `kbdmux0`, as `vt` does, and makes its actions terminal input as
      `vt_processkey` and `teken` do. Ctrl-Alt-Delete signals `init`, as `shutdown_nice` does.
    - Otherwise, an open node owns its keyboard and reads it as `genkbd` does. Every node is
      therefore busy (`EBUSY`) on a running system, as on FreeBSD.
  - Requests: `KDGKBMODE`/`KDSKBMODE`, `KDGETLED`/`KDSETLED`, `KDGKBSTATE`/`KDSKBSTATE`,
    `KDSETREPEAT`/`KDGETREPEAT`/`KDSETRAD`, `KDGKBINFO`, `KDGKBTYPE`, `KBADDKBD`/`KBRELKBD`,
    `GIO_`/`PIO_KEYMAP`, `GIO_`/`PIO_KEYMAPENT`, `GIO_`/`PIO_DEADKEYMAP`, `GETFKEY`/`SETFKEY`.
    `kbdmux0` passes the lock, LED, repeat, and keymap requests on to its keyboards, and lock keys
    light every keyboard's LEDs through it.
  - The ioctl path copies the keymap and accent map (too big for an argument) by their pointer.
  - `vt`'s tty requests, which are how `kbdcontrol` reaches the keyboard, are in §7.4.
    - FreeBSD's `PRIV_KEYBOARD` check on remapping the reboot and debugger keys (the nodes are
      root's, and `vt` must bring credentials).
    - `kbdmux`'s evdev key events under `rcpt_mask` `KBDMUX` (`evdev_scancode2key`).
    - Scroll Lock scrollback and cursor-key application mode, which are `vt`'s.
- **evdev** (`sys/evdev`). `/dev/input/eventN` per device with FreeBSD's evdev ABI (`EVIOCG*`,
  `struct input_event`, `kern.evdev.rcpt_mask`), which FreeBSD 15's `moused` reads. It follows
  `evdev.c` and `cdev.c`:
  - A driver builds a device (name, phys, uniq, `input_id`, event bits, absinfo, properties) and
    registers it at the lowest free unit. Pushed events go through FreeBSD's filters: a key
    pressed again becomes a repeat where the device has `EV_REP` without soft repeat, absolute
    values are smoothed by their fuzz, and unchanged key, LED, switch, and absolute states, zero
    relative motion, and empty reports are dropped.
  - Each open is a client with its own ring of eight reports' worth of events (the report size
    estimated as `evdev_estimate_report_size` does). Readers see only whole reports, stamped at
    `SYN_REPORT` with the realtime or monotonic clock (`EVIOCSCLOCKID`); an overflow empties the
    ring and leaves `SYN_DROPPED`. `EVIOCGRAB` and `EVIOCREVOKE` as FreeBSD has them.
  - The driver's `open` and `close` methods run at the first open and last close (`hms` starts
    and stops its interrupts there); writes inject events through the driver's `event` method.
  - `kern.evdev.input.N` has `name`, `id`, `phys`, `uniq`, `props`, and the per-type bit sets, in
    FreeBSD 15.1's formats (16-CURRENT's `devnum` is left out).
  - Keyboards publish through the kbd layer when `rcpt_mask` has `HW_KBD`, and `kbdmux` has its
    own device ("System keyboard multiplexer"), as FreeBSD's does.
- **sysmouse** (`sys/input/src/sysmouse.rs`). `/dev/sysmouse` and `/dev/consolectl`, as `vt` has
  them (`vt_sysmouse.c`, `vt_consolectl.c`). `moused` reads the mice through evdev and reports to
  `CONS_MOUSECTL` on `/dev/consolectl`; `/dev/sysmouse` serves what it reports as MouseSystems
  packets (level 0, five bytes) or sysmouse's (level 1, eight bytes, with the wheel and buttons 4
  to 10), with `MOUSE_GETHWINFO`, `GETMODE`/`SETMODE`, `GETLEVEL`/`SETLEVEL`, and `GETSTATUS`.
  The packet buffer lives from the first open to the last close. The evdev device "System mouse"
  registers right after `kbdmux`'s (`event1`, as on FreeBSD) and reports under `rcpt_mask`
  `SYSMOUSE`, with `sysmouse_t_axis` 0. `tests/user/mouse.c` checks it, and passes on FreeBSD 15.1.
  - Not yet: `poll` on the node and `SIGIO` (devfs has neither for devices), and the `vt` cursor
    and cut and paste (not in this track). `moused` itself, dynamically linked, runs at P6.

## 7. Virtual terminals

### 7.1 Model

`sys/vt` owns the framebuffer once it starts. It has eight windows (`ttyv0`–`ttyv7`), each a `Tty`
(the line discipline from `sys/tty`, generalized from the UART-only `kernel/src/tty.rs`) whose
output feeds a `lib/protocol/vtterm` emulator. One window is visible. Keyboard input from `kbdmux` goes to the
visible window's tty after the kbd layer; Alt-F1…F8 (and `VT_ACTIVATE`) switch windows; Scroll
Lock enters scrollback.

### 7.2 The emulator

`lib/protocol/vtterm` implements `teken`'s behavior in its xterm mode, since `/etc/ttys` gives `ttyv*` the
type `xterm`: ECMA-48 control sequences, the DEC private modes FreeBSD supports, 8 and 256 colors
with bold and reverse, UTF-8 input, line drawing, tabs, scroll regions, insert and delete, and
`teken`'s answers to device-status and attribute queries. Its tests compare screens with what
FreeBSD's own `teken` ends with for the same byte streams: `tests/corpus/vtterm/teken-drive.c`,
built with `sys/teken` on the server, prints a digest of the screen and cursor after each of 1000
pseudo-random streams, and `teken_differential` runs the same streams through `lib/protocol/vtterm`.

`lib/protocol/vtterm` departs from `teken` only where `teken` would leave the cursor outside the window
(its assertions catch these in debug builds): a resize that grows one dimension and shrinks the
other, and wrapping in a window no wider than the character. The screen buffer is `vt_buf`'s: a
ring of 500 history rows in which a whole-screen scroll moves the ring, and `vt`'s 32-bit cells
(`term_char_t`), with damage kept per row. As in `vt`, answers to queries are dropped
(`termteken_respond` is a no-op).

### 7.3 Rendering

The screen is cells (character, foreground, background, attributes). Writes mark damage per row;
the renderer draws damaged cells only, from a glyph cache of pre-rendered cells at the
framebuffer's pixel format, and scrolls by copying rows of the framebuffer where that is cheaper
than redrawing. Rendering runs on the writer's thread up to a budget, then defers to a timer, so a
burst of output costs one redraw. The font is 8×16 (FreeBSD's default `vt` font face metrics) unless
`vidcontrol -f` loads another.

### 7.4 The console

Kernel messages go to the serial port and to window 0 (`VT_CONSWINDOW`) in the kernel rendition,
each NL written as CR NL (`cnputc`), as on FreeBSD with both consoles. What the early console
showed before `vt` started becomes window 0's first screen. `/dev/console` is the best console's
terminal, as `cninit` picks it from `boothowto`: the serial port's (`ttyu0`) with `RB_SERIAL`, else
`ttyv0`, if there is a framebuffer. The bits come from the loader variables `boot_serial` and
`boot_multicons` on the command line (each set unless "no"), or else as FreeBSD's EFI loader
infers them from the consoles found: both, serial first (`RB_MULTIPLE | RB_SERIAL`, so QEMU and
bhyve boot with the serial port primary). With `RB_MULTIPLE` the kernel reports `Dual Console:
Serial Primary, Video Secondary` (or the reverse) once the root is mounted. The console's output
goes to its terminal alone. The keyboard types into the
visible window's terminal. Panics write to window 0 and draw at once, if the code that panicked
holds none of `vt`'s locks.

Implemented (`sys/vt`, `kernel/src/vtcons.rs`):

- The twelve windows (`VT_MAXWINDOWS`), `ttyv0` to `ttyvb`, each sized to the framebuffer in its
  font's cells (at most 512 columns and 150 rows, `vt_termsize`), centered.
- Fonts per window (`vw_font`): `PIO_VFONT` loads one (`vidcontrol -f`), checked as `vtfont_load`
  checks it, with the same errors; its glyphs are found through its four maps (normal, bold, and
  the right halves of double-width characters) as `vtfont_lookup` finds them. Changing a window's
  font resizes it as `vt_change_font` does: the buffer keeps its contents and history, the cursor
  stays inside, and the terminal's size changes, with `SIGWINCH` to its foreground group.
  `PIO_VFONT_DEFAULT` puts back the built-in 8×16 font. `TIOCGWINSZ` gives the whole display's
  pixels, as `vt_winsize` does.
- Drawing in the `vtflush` thread, at most 25 frames a second (`VT_TIMERFREQ`), of the cells that
  differ from what is on the screen (`vd_drawn`), in `vt`'s palette (`vt_termcolors.c`); output to
  a hidden window draws nothing.
- The keyboard's values handled as `vt_processkey` does: machine keys, Alt-F*n* and the next and
  previous screen keys, the special keys' strings from the visible window's emulator (so cursor-key
  application mode and cons25 mode apply), and Scroll Lock's scroll mode with Home, End, the arrows,
  and Page Up and Down moving through the history.
- Switching as `vt_proc_window_switch` does: only to a window whose terminal is open, or the
  console's; refused while `VT_LOCKSWITCH` holds; and with `VT_PROCESS`, the controlling process
  is sent its release signal and answers with `VT_RELDISP`, or after 15 seconds
  (`kern.vt.deadtimer`) the switch goes ahead. Each window keeps its keyboard mode and lock state,
  given to `kbdmux0` while it is visible.
- The requests `vtterm_ioctl` answers: the keyboard's (to `kbdmux0`), `KDGKBMODE`/`KDSKBMODE`,
  `KDGKBSTATE`/`KDSKBSTATE`, `KDGETLED`/`KDSETLED`, `KDGETMODE`/`KDSETMODE`, `CONS_GETINFO`,
  `CONS_GETVERS`, `CONS_GET`, `CONS_HISTORY`, `CONS_CLRHIST`, `CONS_BELLTYPE`, `CONS_BLANKTIME`,
  `CONS_MOUSECTL` (show and hide), `CONS_MODEINFO` (nothing, as in FreeBSD), `GIO_SCRNMAP`,
  `PIO_VFONT`, `PIO_VFONT_DEFAULT`, and `VT_*`. `tests/user/vt.c` checks them, and passes on
  FreeBSD 15.1 too.
- The console's keyboard (`vd_keyboard`), `kbdmux0` from the start: `CONS_SETKBD` takes another
  (`EINVAL` if there is none with that index, `EPERM` if it is busy), keeping the visible window's
  lock state and giving the new one its mode; `CONS_RELKBD` lets it go, as does unplugging it.
  Without one, the keyboard's requests do nothing and succeed, as FreeBSD's do.
- `KDENABIO` gives the calling thread the I/O ports (root only, `PRIV_IO`; there is no securelevel,
  as FreeBSD's default -1 would have it): on amd64, IOPL 3 in its flags as it returns to user mode,
  kept across `fork` and cleared by `exec`. `KDDISABIO` takes them away. On arm64 both do nothing.
- The frame buffer requests (`vt_fb_ioctl`, as `vt_efifb` fills `fb_info`): `FBIOGTYPE`
  (`FBTYPE_EFIFB`, the depth from the color masks, 16 colors), `FBIO_GETLINEWIDTH`,
  `FBIO_GETRGBOFFS`, `FBIO_GETWINORG` and `FBIO_GETDISPSTART` (0), and `FBIO_BLANK`, which blacks
  the display out and leaves the cells as drawn, so they come back as they change.
- The bell (`vtterm_bell`): each one in a window's output, and each `KDMKTONE`, is reported to
  devctl as `!system=VT subsystem=BELL type=RING enabled=… hushed=… hz=… duration_ms=…`. It sounds
  only with `kern.vt.enable_bell` set (0 by default; a tunable, here on the kernel command line),
  not quieted (`CONS_BELLTYPE`), and with a pitch: the console window's is 800 Hz for 50 ms, the
  others' none until the cons25 `ESC [ = p ; d B`. On amd64 it sounds on the PC speaker through
  the i8254's counter 2 (`sysbeep`); arm64 has none (`ENODEV`).
- `kbdcontrol` and `vidcontrol`, built static from FreeBSD's sources onto the memory disk (P6's
  dynamic linking will run base's own), with `kern.vty` reading `vt` as they check:
  `tests/user/vtools.c` runs them for a font, the history size, colors, a keymap, the repeat rate,
  and the keyboard's information, and checks each through the requests.
- The frame buffer maps through `ttyv*` (`vt_fb_mmap`, for X's `scfb`): shared only (`EINVAL` for
  a private mapping, as `vm_mmap_cdev`), writable only from a window open for writing, every page
  inside `fb_size`, write-combining. `sys/vm` has device objects for it (the device pager's): their
  pages are the device's, never allocated or freed, and a child shares them even when inheriting a
  copy.

## 8. USB mass storage

`umass` attaches to interface class 8 with subclass 6 (SCSI) and protocol `0x50` (BBB) or `0x62`
(UAS). It publishes one `da*` disk per logical unit to the storage class (`DiskQueues`), without
CAM in the I/O path. CAM's user interfaces (DRIVER-MODEL.md §11.5) see each interface as a
`umass-sim` bus (unit and bus number the interface's unit) and each LUN as a device on it with a
`pass*` device beside its `da*`: `XPT_SCSI_IO` from `camcontrol` or smartmontools is queued
with the disk's requests and run by a worker, with its sense data (Bulk-Only asks for as much as
the CCB's `sense_len`; UAS returns what came with the status).

Worker threads run the requests, one per command the transport takes at once, and retry as
FreeBSD's `da` does (up to four retries): after `UNIT ATTENTION`, a `NOT READY` that is becoming
ready, `BUSY`/`TASK SET FULL`, and a broken transport once recovered. LUNs come from Get Max LUN
(BBB) or `REPORT LUNS` (UAS); LUN 0 must be a disk, other LUNs that are not are skipped.

- **BBB.** One command at a time: CBW, data, CSW, with residue and phase-error handling, and the
  bulk-only reset recovery (class reset, clear both halts) on errors. `REQUEST SENSE` right after a
  failed command, as FreeBSD's `umass` asks it.
- **UAS.** Command, status, data-in, and data-out pipes, found by their pipe usage descriptors.
  Over USB 3 the status and data pipes get streams (15, as FreeBSD's xHCI gives), and each command's
  tag is its stream: its status and data transfers are queued on the tag's stream, then the command
  IU goes out. Half the streams are command tags (7 workers), the other half their task management
  tags. Over USB 2, one command at a time: `READ READY`/`WRITE READY` on the status pipe start the
  data phase, then the sense IU comes. Sense data arrives with the status. A broken command (a
  timeout, a stall, a tag out of place) gets `ABORT TASK`, then `LOGICAL UNIT RESET` if that fails,
  then every pipe's halt cleared; only its own streams' transfers are taken back. FreeBSD has no UAS
  driver, so its attach line is ours: `umassN:  SCSI over UAS; quirks = 0x0`.
- **Commands.** `INQUIRY`, `TEST UNIT READY`, `READ CAPACITY(10)` then `(16)` past 2 TiB,
  `READ`/`WRITE(10)` and `(16)`, `SYNCHRONIZE CACHE`, `MODE SENSE` for write protection, `REPORT
  LUNS`. Quirks (FreeBSD's `usb_quirk` table for common sticks) as data: not yet, none of QEMU's
  devices needs one; they come with the hardware at P8.
- **Unplug.** Pending bios complete with `ENXIO`; the storage class revokes the disk, and a mounted
  file system sees errors. As FreeBSD's `ffs_fsfail_cleanup`, the first I/O that fails on the gone
  disk (or the syncer finding writes it can no longer make) starts a forced unmount from a thread of
  its own (`UFS: forcibly unmounting /dev/da0 from /mnt`), which ignores the write errors. Unmounts
  of one mount are serialized: a second one meanwhile gets `EBUSY` (`MNTK_UNMOUNT`).

## 9. Testing

- **Host.** `drivers/usb/xhci/hw`, `lib/protocol/usb`, `lib/protocol/hid`, `lib/protocol/scsi`, and `lib/protocol/vtterm` have unit tests and
  fuzz targets (bad descriptors, event-ring garbage, hostile report descriptors, random byte
  streams to the emulator against a reference screen model).
- **Boot tier.** QEMU machines on both arches with `qemu-xhci`, `usb-kbd`, `usb-tablet`,
  `usb-mouse`, a `usb-hub`, `usb-storage`, two `usb-uas` (one at SuperSpeed with two LUNs, one on a
  USB 2-only port, so without streams), and `virtio-keyboard`/`virtio-tablet`. Tests
  check the device tree and names against FreeBSD's capture, type into `ttyv0` over QMP, and read the
  screen back with `screendump`. The `<arch>-console` cases boot with `boot_multicons=YES` (the
  video console primary, so `/rescue/sh` is on `ttyv0`) and drive the shell with the USB keyboard
  alone, reading each result from the screen, where every cell is matched against the console
  font: `echo` typed on the USB keyboard, then on the virtio one, then the USB mouse's evdev node
  (found by its `kern.evdev.input.N.name`) read with `dd` while QMP moves it, then `exit`. bhyve's `xhci,tablet` on amd64. The virtio devices are bound to the
  display (`video0`), so QMP input goes to the USB devices unless it names the display
  (`cargo xtask qmp --device video0`).
- **Storage.** The ktest `ufs_on_usb_disks`: the UFS2 read-write workload with soft updates, fsx
  included, then FreeBSD's `fsck_ffs -f -n`, on `da0` (BBB), `da1` (UAS on streams), and `da3` (UAS
  on USB 2). `usb_disk_unplugged_while_mounted` detaches `umass0` under fsx and checks the forced
  unmount and the disk coming back. Hot unplug over QMP (`cargo xtask qmp --unplug bbb0`, and
  `uas0`) of mounted disks during fsx is checked by hand the same way.
- **Differential.** The same `usbconfig`, `devinfo`, `ls /dev`, and `kbdcontrol`/`vidcontrol` runs on
  FreeBSD 15.1 and AbyssBSD in the same QEMU machine, compared. The QEMU shell cases run 15.1's
  `usbconfig` (`xtask/src/expect.rs`'s `USBCONFIG`) against `freebsd-record --usb`'s
  `usbconfig-ugen.txt`; `tests/user/usbtest.c` drives libusb on both systems (§5.5).

## 10. Performance

The track adds the `vt` component ([ADR-0015](adr/0015-usb-input-vt.md)), measured in bhyve
against FreeBSD's `vt_efifb` with the same framebuffer (bhyve's `fbuf`), resolution, and 8×16 font:

| Benchmark | Workload |
|---|---|
| `vt.cat` | Write 80-column lines to `/dev/ttyv1` while it is visible |
| `vt.scroll` | Write short lines, so every line scrolls the screen |
| `vt.color` | Write lines with an SGR color change every four characters |
| `vt.hidden` | `vt.cat` to a window that is not visible |

`ubench vt` runs them on both kernels; tests/perf/README.md has the exact workloads.

USB mass-storage throughput (`usb.umass`: sequential and random read and write over BBB) joins the
suite on the physical machines at P8, since no emulator compares it fairly with FreeBSD.
