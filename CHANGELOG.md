# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.0] - 2026-12-30

### Added

- Sync feature checklist tags and integration coverage

- **actions:** Add shell override and safe execution to Run Command

- **feedback:** Separate evaluation lanes and cache Custom script sources


### Changed

- Gate release PR workflow on release success

- **deps:** Update zbus to 5.19.2 and zvariant to 5.15.2

- **release:** Package full Nix sources and lock CI dependencies

- **app:** Close window to tray as a daemon and subscribe to channels

- **pipewire:** Publish event-driven snapshots and harden audio routing

- **deps:** Update zbus to 5.19.1

- **deps:** Update Rust dependencies

- **deps:** Update async-executor to 1.14.1 and clipboard-win to 5.4.3


### Documentation

- Rewrite ADR entries as concise Y-statements and update usage notes


### Fixed

- **editor:** Keep mapping references and UI field edits consistent

- **midi:** Scope MIDI Learn and fix hotplug reconnect lifecycle

- **config:** Protect configuration persistence and validate loaded mappings

## [0.2.2] - 2026-10-21

### Changed

- Release 0.2.2


### Fixed

- Standardize Rust toolchain and release flow

- Retry missing route subscriptions

## [0.2.1] - 2026-09-14

### Changed

- Release 0.2.1

- Install desktop entry and icons in nix package

## [0.2.0] - 2026-09-14

### Added

- First commit


### Changed

- Release 0.2.0

