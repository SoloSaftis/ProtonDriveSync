# How Proton Drive Sync is made: AI-generated material

Proton Drive Sync is written with an AI coding assistant (Anthropic's Claude,
through Claude Code). This file records which parts of the project are
AI-generated and to what extent, so anyone packaging, reviewing or reusing it
can see it. It is kept current when that changes.

## What is AI-generated

| Part | Where | Extent |
|---|---|---|
| Program code | `crates/` | Essentially all of it |
| Dolphin plugin | `plugin/dolphin/` | Essentially all of it |
| Tests | the `#[cfg(test)]` modules, `crates/pds-core/tests/`, `scripts/stability.sh` | Essentially all of it |
| Install and helper scripts | `scripts/` | Essentially all of it |
| Events helper | `helper/` | The two commands, their test, the patch to Proton's CLI source and the build script: essentially all of it. Proton's own source, which the build downloads, is Proton's |
| Documentation | `README.md`, this file | Essentially all of it |
| Desktop entry, style sheet, status emblems and action icons | `data/` | All of it |
| App icon | `data/icons/apps/` | All of it: a purple folder with a cloud, drawn for this project (not Proton's logo). The sizes there and the tray and status pictures are renders of it (`scripts/make-status-icons.py`) |
| Screenshots | `assets/screenshots/` | Made by the app itself (`--screenshot`) from made-up demo data (`scripts/screenshots.sh`) |

Parts are ported from VoxHash's
[proton-drive-desktop](https://github.com/VoxHash/proton-drive-desktop)
(MIT), as listed in `THIRD-PARTY.md`; the port was made by the assistant.
The events helper is built from Proton's Drive SDK and CLI source (MIT), also
listed there.

## What a person does

The maintainer decides what is built and in what order, chooses between
designs, runs the app on their own computer against their real Proton Drive,
and publishes it. Commits made with the assistant end with a
`Co-Authored-By: Claude` line, so `git log` shows which changes it made.
