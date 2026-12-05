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
affiliated with Proton AG. It drives Proton's official `proton-drive` CLI and
contains none of Proton's code.
