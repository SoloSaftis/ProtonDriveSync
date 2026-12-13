# The events helper

Proton Drive Sync finds out what changed on Proton Drive in two ways. Without
this helper, a sync looks at Drive: its totals, and each folder once a day.
With it, Drive itself tells which items changed, and a sync looks at exactly
those folders, within about half a minute of the change.

Proton's `proton-drive` CLI has no command for Drive's change stream, although
the SDK it is built on reads it. The helper is that CLI, built from Proton's
source (MIT, [ProtonDriveApps/sdk](https://github.com/ProtonDriveApps/sdk),
tag `cli/v0.9.0`), with two commands added:

| Command | What it does |
|---|---|
| `events list [--since ID]` | Prints, as JSON, the items that changed in your root folder after the position `ID`, and the new position. Without `--since`: only the current position. |
| `events watch [--since ID]` | Prints one JSON line for each change as it comes. Asks Drive at the rate the SDK sets for a foreground client: every 30 seconds. |

Both only read. Each change is given by the item's id and the id of the folder
it is in; with `--paths` also by its type and path (that asks Drive about each
item).

## It is not Proton's program

- It is a **third-party program, not officially supported by Proton**. Proton's
  [guidelines for personal projects](https://github.com/ProtonDriveApps/sdk#usage-guidelines-for-personal-projects)
  apply to it: it uses the SDK, talks only to Proton's own servers, reads
  changes from the event stream instead of walking through Drive, and tells
  the servers honestly what it is (`external-drive-linux_sync_events`, never
  `cli-drive`).
- It has **a sign-in of its own**, in your browser on Proton's page
  (`proton-drive-sync events sign-in`, or Settings in the window). Its session
  is kept in the system keyring under `proton-drive-sync-events`, its cache
  and log under `~/.cache`, `~/.local/share` and `~/.local/state` in folders
  of that name. It never reads the login of Proton's CLI.
- Proton may limit or block third-party programs, and the SDK is not yet
  released for them. If the helper stops working, syncing goes on as without
  it. Proton plans a new encryption model for Drive (end of 2026 or early
  2027): the helper then has to be rebuilt from a newer release, like the CLI
  has to be replaced.
- Uploads, downloads, renames and everything else that changes something
  still go through Proton's official CLI.

## Building it

```sh
helper/build.sh
```

It downloads Proton's source at the pinned commit, the Bun version that
release is built with (checked against a pinned checksum) and the packages
named in Proton's lock files, applies `proton-cli.patch`, adds the files in
`src/`, and writes `target/helper/proton-drive-events` (about 95 MB).
`scripts/install.sh` copies it to `~/.local/bin` when it is there. Then:

```sh
proton-drive-sync events sign-in
proton-drive-sync events on
```

## What is in this folder

| File | What it is |
|---|---|
| `src/commands/events/` | The two commands and their test (this project's own code). |
| `src/identity.ts` | The name of the helper's data folders and keyring entry. |
| `proton-cli.patch` | The changes to Proton's files: the commands are registered; data folders, keyring entry and the version text are the helper's own; the sign-in says that it is a third-party program. The patch quotes lines of Proton's source (MIT, © 2025-2026 Proton AG). |
| `build.sh` | The build. |

To move to a newer release of Proton's CLI: change the tag, the commit, the
SDK version and, if `cli/package.json` names another, the Bun version and its
checksum in `build.sh`; build; run the CLI's tests with the helper's
(`bun node_modules/jest/bin/jest.js src` in the work folder's `sdk/cli`); and
try `events list` against a real account.
