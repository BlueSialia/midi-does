# Architectural Decision Records

All Architectural Decisions and their rationale will be documented in this file.

The format is based on the [Y-Statement](https://adr.github.io/adr-templates/#y-statement).

---

## Architecture & Project Structure

### Single Crate Structure

In the context of organizing config, MIDI, PipeWire, UI, and actions, facing the choice between a single crate and a workspace, we decided for a single Rust crate with modules to achieve simple builds for a small codebase, accepting that module boundaries rely on `pub` visibility.

---

## GUI & UI

### Iced for GUI

In the context of building a Linux desktop GUI with lists, picklists, and modal editors, facing the need for a GUI framework, we decided for Iced (v0.14) to achieve a pure-Rust stack with no foreign bindings or JS toolchain, accepting lock-in to `wgpu` and custom bridges from background threads.

### Two-Panel Layout and Modal Editing

In the context of editing per-device control mappings, facing the choice of editing flow, we decided for a two-panel list-detail layout (1:3) with an icon editor modal that writes directly to in-memory config (autosaved when dirty and saved on close) to achieve immediate persistence without form-state plumbing, accepting fixed split proportions and no cancel/undo path.

### Window Close/Reopen for Hide-to-Tray

In the context of minimizing the app to the system tray while it acts mostly as a background service, facing Iced redrawing hidden windows and native Wayland lacking a hide API, we decided for running as an `iced::daemon` that closes the native window on close-to-tray and reopens it via tray `Show` (`exit_on_close_request = false`), to achieve zero hidden-window rendering and guaranteed exit only via explicit Quit paths, accepting window/compositor recreation cost when reopening from tray.

### X11 Backend Preference

In the context of running on XWayland-capable Linux sessions, facing X11-specific tray integration expectations, we decided for unsetting `WAYLAND_DISPLAY` and `WAYLAND_SOCKET` before spawning threads whenever a non-empty `DISPLAY` is set, to achieve a consistent X11 backend, accepting that native Wayland is bypassed when `DISPLAY` is present and process-wide environment mutation at startup.

---

## MIDI

### midir for MIDI I/O

In the context of discovering and reading ALSA MIDI ports and writing feedback to devices, facing the need for a MIDI library, we decided for `midir` (v0.11), to achieve a well-established ALSA-backed API for input and output, accepting that `MidiInput::connect` consumes `self` and ports are matched by name.

### Relative Encoder Decoding

In the context of rotary encoders sending relative steps, facing incompatible controller encodings, we decided for selectable decoding (Sign-Magnitude, Two's Complement, Binary Offset) scaled by a configurable step (default 0.01), to achieve controller-agnostic encoder support, accepting per-action configuration.

### Manual Device Discovery

In the context of controllers being plugged and unplugged dynamically, facing unwanted virtual or system MIDI ports appearing in config, we decided for manual addition via a filtered "+ Add Device" picker (excluding the app's own ports), to achieve explicit user control over managed devices, accepting that new users start with an empty device list and must add devices explicitly.

### MIDI Event Coverage and Shared Output Handle

In the context of reading controllers and driving LEDs, rings, and displays, facing partial event coverage and multiple features needing MIDI output, we decided for `PitchBend` (actions match its high 7 bits) and monitor-only `SysEx` events plus one shared `MidiOutputHandle` per device for `MidiSend` actions and feedback entries, to achieve unified output connections without action-specific LED logic, accepting that SysEx input is not dispatched to actions and LED control is feedback-driven.

### Name-Based MIDI Port Identity and Hotplug

In the context of attributing events to devices and recovering from replugs, facing kernel-assigned `client_id:port_id` values changing on every connection, we decided for stable `client_name:port_name` identities as config keys with one connection per key, independent input/output reconnects, and explicit disconnect on removal or unplug, to achieve duplicate-free recovery across reboots, accepting that identical controllers with the same prefix are indistinguishable and ports are polled every 3 s.

### Scoped MIDI Learn

In the context of configuring bindings with several MIDI devices attached, facing interference from other controllers during Learn, we decided for capturing only events from the target device's port and passing other ports' events to normal dispatch, to achieve unambiguous learning, accepting that multi-device simultaneous Learn is unsupported.

---

## PipeWire & Audio

### Native PipeWire Operations and Stable Node Names

In the context of listing, monitoring, and controlling volume, mute, and stream routing, facing non-persistent numeric PipeWire IDs and process-spawn overhead of CLI tools, we decided for native `pipewire` crate operations keyed by persisted `node.name` (exact name or numeric ID only), to achieve reboot-stable mappings without shelling out, accepting substring search restricted to UI pickers and 500 ms "fight windows" for volume, mute, and route toggles to bridge propagation delays.

### Volume as Option and Stream Labels

In the context of controlling objects before PipeWire reports their volume, facing jumps caused by fabricated baselines, we decided for modeling volume as `Option<f64>` and building `app_name (node_name)` labels from node properties, to achieve safe relative volume changes and readable stream names, accepting that volume is `None` (and relative changes skipped) until reported and labels depend on published properties.

### Device Route Writes for Hardware Endpoints

In the context of volume/mute changes on physical sinks and sources, facing desktop audio settings reading endpoint state from the Device's active Route while node Props writes alone were only audible, we decided for writing both node Props and the direction-matched Device Route (keyed by `card.profile.device`), to achieve agreement between audio hardware and session-manager UI, accepting redundant writes and cached route metadata that must be kept fresh across profile changes.

### PipeWire Lifecycle and Event-Driven Snapshots

In the context of a long-running PipeWire client surviving daemon restarts, facing reference leaks, missed shutdowns, and idle timer churn, we decided for core-handshake liveness (`info`/`done`), `Weak` listener handles, a shared shutdown flag checked during retry sleeps, change-driven snapshots coalesced over 5 ms, and commands delivered via `pipewire::channel` attached to the main loop, to achieve bounded shutdown joins and zero idle timer wakeups, accepting 5 ms coalescing latency and event-driven code paths that must be verified on live PipeWire.

### Routing Sources into Sinks

In the context of wiring microphones or playback streams into sinks for mixing, facing the need for virtual-microphone routing without new node types, we decided for allowing sources or playback streams on the source side while keeping sinks as destinations, to achieve flexible input-to-sink links, accepting that capture streams (output-port-less clients classified as streams) are excluded and links are limited to output-to-input.

---

## Configuration & Data Model

### TOML Configuration at XDG_CONFIG_HOME

In the context of persisting mappings where users can also hand-edit config, facing the need for a human-readable format in a standard location, we decided for TOML at `$XDG_CONFIG_HOME/midi-does/config.toml`, to achieve familiar, inspectable configuration, accepting no file watching (external edits require restart).

### Config Validation and Write Safety

In the context of guarding hand-edited or broken config files, facing silent data loss when defaults overwrote unparsable files, we decided for validating MIDI ranges and unique non-empty labels/layers/device keys on load, refusing all saves after a load failure until restart, and writing dirty-only saves atomically with a `.toml.bak` backup, to achieve loss-resistant persistence, accepting that legacy configs with out-of-range values must be fixed manually and that comments/unknown fields are not preserved on save.

### Hardware/Software Split

In the context of supporting multiple layers on physical controllers, facing duplication between physical layout and behavior, we decided for device-level hardware definitions (grid, icon type/position/span, inputs, outputs) shared across layers and per-layer software (icon label, signal actions, feedback entries, `visual_source`) with runtime-only per-device active layers, to achieve multi-layer mappings without duplicating hardware, accepting a layer-based config schema and label-based references.

### Reference Cascades on Rename

In the context of allowing users to rename layers and hardware input/output labels in the UI, facing orphaned references when strings were used as identifiers, we decided for cascading renames through `SelectLayer`, `LayerActive`, `HardwareInput`, signal entries, and feedback entries while rejecting empty or duplicate labels, to achieve non-breaking edits, accepting full-tree reference rewriting on every rename.

---

## Threading & Events

### Event-Driven Channel Subscriptions

In the context of delivering background events to Iced while hidden, facing idle GUI CPU from 33 ms `Tick` redraws, we decided for Iced `Subscription` streams bridged from `std::sync::mpsc` by blocking forwarder threads plus timers only for hotplug, dirty autosave, or active `Blink`/`Custom` jobs, to achieve event-driven delivery and near-zero idle GUI CPU without new dependencies, accepting one forwarder thread per channel.

### Off-Thread Feedback Lanes

In the context of updating hardware feedback and faceplate visuals, facing slow shell scripts stalling unrelated outputs, we decided for three latest-snapshot-wins lanes (pure feedback, pure visual, and a two-slot custom shell lane) and for pausing `visual_source` jobs while the window is closed, to achieve immediate built-in evaluation with no unbounded backlog, accepting three worker threads and deferred custom results.

### Feedback Output Reconciliation and Ordering

In the context of applying asynchronous worker results to physical MIDI outputs, facing stale LEDs after layer switches, mapping removals, or late in-flight evaluations, we decided for caching only confirmed sends by `(HardwareOutput, result)`, deduplicating jobs per output (last entry wins), ordering results by monotonic sequence numbers, and sending explicit neutral values to unmapped or retargeted outputs, to achieve hardware displays that match active config state, accepting per-control tracking maps and neutral writes on transitions.

---

## Actions & Controls

### Shell Command Execution with Variable Substitution

In the context of triggering user shell commands from MIDI events, facing flexible value passing and process leaks in a background daemon, we decided for `<shell> -c` (optional `shell` override, default `$SHELL`) with token-aware `$RAW_VALUE`, `$NORM_VALUE`, and `$BANK_OFFSET` (and `${...}` forms), per-child waiter threads, and a 32-process concurrency cap, to achieve zombie-free command execution, accepting no output capture, no action timeout, and shell-injection risk from user command templates.

### Sequential Multi-Action Execution

In the context of binding several actions to one MIDI input, facing ambiguous ordering for state-changing actions like layer switches, we decided for executing actions sequentially in list order with `SelectLayer` applied at its position, to achieve predictable action ordering, accepting that actions listed after `SelectLayer` operate in the newly active layer and built-in audio actions always run natively through PipeWire rather than a shell.

### Unified Source Abstraction

In the context of feedback, visuals, and conditions all needing values, facing type mismatches in earlier rule trees, we decided for one text-valued `Source` enum used for feedback, `visual_source`, and `If` operands/branches and neglected typed rule trees and `And`/`Or`/`Not` combinators, to achieve one editor widget and recursive composability, accepting consumer-specific text interpretation and config schema changes, because earlier typed rules repeatedly mismatched output kinds.

Source types:
- **Leaf state:** `Volume`, `Muted`, `RouteActive`, `LayerActive`, `Bank`.
- **Literal / input / shell:** `Direct`, `HardwareInput` (0.0–1.0 normalized), `Custom` (shell stdout).
- **Composition:** `If` (comparison of two sources, recursive branches), `RingRange` (linear map to `min`–`max` normalized to 0.0–1.0 without input clamping), `Blink` (alternates two sources on an interval).

Icons render from `visual_source` only (neutral when unset), never raw MIDI directly.

### Custom Script Refresh Rate and Shell Selection

In the context of `Source::Custom` sources running far more often than scripts change, facing costly shell startups (especially `fish`) and dialect mismatches, we decided for a TTL cache keyed by `(resolved_shell, command)` (default 400 ms, `interval_ms` min 100 ms) plus optional `shell` overrides on `Custom` and `RunCommand`, to achieve drastically fewer shell spawns and free choice of script dialect, accepting values stale up to the TTL and scripts needing matching syntax.

### Scribble Strip and LED Ring Feedback via SysEx

In the context of driving MCU scribble strips and V-Pot rings, facing vendor-specific display protocols, we decided for MCU SysEx (`F0 00 00 66 14 …`, index stored in output `channel` 0–7, ring values 0–127) for `Scribble` and `LedRing` and standard CC (`LedRingCc`) for non-MCU rings, to achieve display and ring feedback without per-device drivers, accepting printable-ASCII-only 7×2 text and unimplemented Pan/Fan/Spread ring modes.

---

## CI, Releases & Packaging

### Automated CI, Releases, and Packaging

In the context of shipping a Linux desktop app across distributions and NixOS, facing manual releases, we decided for Conventional-Commit hooks, git-cliff, and CI checks (fmt, clippy, `--locked` tests, rustdoc, machete, cargo-deny) producing raw binaries, `.deb`/`.rpm` packages, and a complete source + flake Nix tarball, to achieve reproducible releases across Debian, Fedora/openSUSE, and NixOS, accepting CI maintenance and build-time metadata duplication.

### SemVer Bumping and Pre-1.0 Breakage Policy

In the context of Conventional-Commit-driven releases below version 1.0, facing major-version bumps from `BREAKING CHANGE` footers, we decided for excluding `chore`/`docs`/`ci`/`test`/`style`/`build` from bumps and shipping pre-1.0 breaking changes in minor `feat` releases, to achieve predictable 0.x versioning, accepting minor bumps for pre-1.0 breaking changes and non-release-triggering documentation commits.

### Nix License and Recipe Packaging

In the context of distributing a Nix package under Hippocratic License 3.0, facing incorrect free-license labeling and incomplete recipe tarballs, we decided for marking the flake license `free = false` and bundling full sources plus `flake.nix`/`flake.lock` in release tarballs, to achieve accurate license handling and offline-extractable `nix build`, accepting a larger tarball than a flake-only archive.
