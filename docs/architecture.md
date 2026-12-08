# Architecture

OpenATEN is layered; each layer only imports from the ones above it in this list.

```
usb.rs ........ libusb access to one bridge end (BridgeEnd): bulk-only commands, resets, role/state, HID injection
protocol.rs ... command/packet builders, HID report layouts, mouse-report coalescing (pure, no I/O)
link.rs ....... reliable message link on top of one end: framing + CRC, chunking, master-driven polling, self-resync
hid.rs, edges.rs
               input event decoding / key chords (hid.rs) and the screen-layout geometry for edge hand-off (edges.rs); pure logic
forward.rs .... evdev capture: grabs the local keyboard/mouse and turns events into HID reports (EvdevRunner, Forwarder)
appmsg.rs ..... framing for the clipboard and file channels; clipboard.rs / transfer.rs are the two application protocols on top
control.rs .... hand-off protocol between the two agents (JSON on link channel 1) and the Handoff state machine
daemon.rs ..... background service: owns the runner, the bridge end and the link; status.json + ctl.sock; restarts the link with backoff
outputs.rs ..... this computer's screens from the compositor (`niri msg --json outputs`), used by edges.load
warp.rs ....... extension point for placing the local pointer exactly (Warp protocol; only the null backend exists)
strip.rs ...... GTK4 layer-shell border strips that report exact pointer position to the daemon (separate process)
cli.rs ........ argument parsing and commands; selftest.rs = hardware self-tests;
noctalia/ ..... bar widget that reads status.json and talks to ctl.sock
```

## Two computers, one link

```
 computer A                                         computer B
 ┌───────────────────────┐                          ┌───────────────────────┐
 │ evdev → forward.rs    │                          │ (receives HID like an │
 │   ↓ HID reports       │      ATEN US3342         │  ordinary keyboard/   │
 │ daemon.rs ── link.rs ─┼─ bridge (USB) ───────────┼─ mouse; agent only    │
 │   ↑ control.rs        │  SCSI 0xF2 + HID         │  needed for hand-off) │
 │ strip.rs (edges)      │                          │ daemon.rs ── link.rs  │
 └───────────────────────┘                          └───────────────────────┘
```

- The **link** carries typed messages (channel 1 = hand-off control). One end is the master and polls; the other answers.
- **HID injection** rides the same turn-taking, so reports are queued in the link and flushed between exchanges. Backlogs of mouse
  motion are coalesced there (`protocol::coalesce_mouse`).
- The **daemon** is the only long-lived owner of the bridge end in role mode. Everything hardware-specific is reached through the
  injectable `End` / `Link` / `Runner` traits, which is how the tests run without a switch (`rust/src/fake_transport.rs`).

## Where to look

| To change | Start in |
|---|---|
| A bridge command or packet | `protocol.rs`, `docs/protocol.md` |
| Retry/reset behaviour for the firmware | `usb.rs` (`BridgeEnd.simple`), `docs/hardware.md` |
| Message framing, polling, resync | `link.rs`, `docs/design.md` |
| What happens at a screen edge | `edges.rs`, `control.rs`, `daemon.rs` |
| Status/ctl JSON seen by the widget | `daemon.rs` (treat as a public contract) |
