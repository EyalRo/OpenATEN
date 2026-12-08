# Contributing

OpenATEN is experimental research code; small, well-tested changes are easiest to review.

## Setup and checks

```sh
nix flake check               # builds everything and runs the test suite
# or, in a dev shell (nix develop):
cd rust && cargo test
```

Tests that need a real switch live behind the `openaten loopback` and `openaten link` commands (both upstream ports connected,
see [docs/hardware.md](docs/hardware.md) for the hazards).

CI runs `nix flake check` and builds the Linux and Windows binaries. The tests use a fake transport that models the firmware's turn-taking, so they need no hardware.

## Layout

| Layer | Modules |
|---|---|
| USB transport and packet formats | `usb.rs`, `protocol.rs` |
| Reliable link | `link.rs` |
| Input capture and injection | `hid.rs`, `forward.rs`, `edges.rs` |
| Hand-off between computers | `control.rs` |
| Background service and UI | `daemon.rs`, `strip.rs`, `noctalia/` |
| Command line and hardware self-tests | `cli.rs`, `selftest.rs` |

Keep lower layers free of imports from higher ones, and keep hardware access behind the `Transport` / bridge-end seams so the logic stays testable.

Where things are documented: the **README** is the entry point; **docs/** holds reference docs that ship with the code (setup, protocol,
hardware hazards, architecture, troubleshooting, ADRs); the **wiki** holds findings and how-tos (what we learned on hardware); **issues** are the task list.
Architecture notes are in [docs/architecture.md](docs/architecture.md); design decisions are recorded in [docs/adr/](docs/adr/). The roadmap lives
in [docs/design.md](docs/design.md); individual tasks are GitHub issues.

## Conventions

- Logging uses `logging.getLogger(__name__)` with standard levels; no `print` except for command output.
- Do not change the wire formats in `docs/protocol.md` or the control socket's JSON replies without noting it in the CHANGELOG.
- Add a CHANGELOG entry under "Unreleased" for user-visible changes.
- Read [docs/hardware.md](docs/hardware.md) before running anything on a real switch: some command patterns wedge the firmware until power-cycle.
- Never commit vendor software or firmware.

## Releasing

1. Bump `version` in `rust/Cargo.toml` (the Nix flake reads it from there) and move the CHANGELOG's "Unreleased" entries under the new version.
2. Merge, then tag `vX.Y.Z` on `main` and push the tag. The `Release` workflow checks that the tag equals the crate version,
   builds the Linux and Windows binaries, and creates the GitHub release with both attached.
