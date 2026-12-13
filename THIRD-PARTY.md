# Third-party code

## proton-drive-desktop (VoxHash Technologies)

Parts of this project are ported to Rust from, or modelled on,
https://github.com/VoxHash/proton-drive-desktop (commit 4eb3434, version 1.19.7):

- `crates/pds-core/src/cli.rs`: the wrapper around the official CLI, the
  transfer-progress scraping and the error classification (`cli.py`, `sync.py`)
- `crates/pds-core/src/notify.rs`: failure notifications (`notify.py`)
- `crates/pds-core/src/config.rs`: the folder-pair model (`config.py`)

It is used under the MIT License:

    MIT License

    Copyright (c) 2026 VoxHash Technologies

    Permission is hereby granted, free of charge, to any person obtaining a copy
    of this software and associated documentation files (the "Software"), to deal
    in the Software without restriction, including without limitation the rights
    to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
    copies of the Software, and to permit persons to whom the Software is
    furnished to do so, subject to the following conditions:

    The above copyright notice and this permission notice shall be included in all
    copies or substantial portions of the Software.

    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
    IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
    FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
    AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
    LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
    OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
    SOFTWARE.

Upstream's Proton Drive product icon (Proton AG artwork, GPL-3.0-or-later) is
not included here; this project uses its own status icons in `data/icons/`.

## Proton

Proton and Proton Drive are trademarks of Proton AG. This project is not
affiliated with Proton AG. It drives Proton's official `proton-drive` CLI,
which is not part of this repository.

### The events helper (`helper/`)

The optional events helper is built from the source of Proton's Drive SDK and
CLI:

- Source: <https://github.com/ProtonDriveApps/sdk>, tag `cli/v0.9.0`
- License: MIT, Copyright (c) 2025-2026 Proton AG

Proton's source is not kept in this repository: `helper/build.sh` downloads
it, at a pinned commit, when the helper is built, together with the packages
Proton's lock files name and the Bun runtime the program is built with (each
under its own license). Two things here come from it:

- `helper/proton-cli.patch` changes six of Proton's files and, as every patch
  does, quotes the lines around each change.
- The files in `helper/src/` are this project's own, written against the
  SDK's and the CLI's interfaces and in the manner of the CLI's commands.

The built program, `proton-drive-events`, contains Proton's CLI and SDK. It
is not distributed with this project. It is a third-party program, not
officially supported by Proton, and is subject to Proton's
[usage guidelines for personal projects](https://github.com/ProtonDriveApps/sdk#usage-guidelines-for-personal-projects).

```
MIT License

Copyright (c) 2025-2026 Proton AG

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
