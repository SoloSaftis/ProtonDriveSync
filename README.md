<div align="center">

<img src="data/icons/apps/256/io.github.solosaftis.ProtonDriveSync.png" alt="" width="96">

# Proton Drive Sync

**Keep folders on your Linux computer in sync with Proton Drive.**

KDE Plasma · GNOME · a desktop window, a tray icon and sync emblems in your file manager · free and open source

<img src="assets/screenshots/activity.png" alt="The Activity page: synced, with a file that was renamed, one that was moved and the files that were just uploaded and downloaded, the Pause sync button and the storage meter" width="820">

</div>

Proton has no Drive app for Linux, only a command-line program, the official
[Proton Drive CLI](https://proton.me/download/drive/cli/index.html). Proton
Drive Sync puts a window, a tray icon and automatic syncing around it, laid
out like Proton Drive's Windows and macOS apps.

**To get it:** [Install](#install) has the two steps. The app comes
ready-built on the
[Releases page](https://github.com/SoloSaftis/ProtonDriveSync/releases/latest):
download, unpack, run the installer.

> **Unofficial.** This app is not made by, endorsed by or affiliated with
> Proton AG. Everything that changes your Drive goes through Proton's own
> CLI, which also keeps your login; this app never sees your password. The
> optional [events helper](#changes-at-once) is built from Proton's open
> source, only reads, and has a sign-in of its own.

## What it does

- **Syncs in the background.** Every hour (you choose how often), and when you
  click **Sync now**. New files on Drive come down, new and changed files on
  this computer go up. Pause and resume at any time; a long first sync picks
  up where it stopped.
- **Syncs at once when something changes.** Save, rename or delete a file in
  a synced folder, and a sync starts a few seconds later. With the optional
  [events helper](#changes-at-once), the same goes for what changes on Proton
  Drive: Drive tells which items changed, and a sync fetches just those,
  usually within a minute.
- **Follows renames, moves and deletions.** Rename or move a file or folder
  on Drive or on this computer, and the other side follows. Delete a file on
  Drive, and the copy on this computer goes to its trash; delete it on this
  computer, and the copy on Drive goes to Drive's trash. Either way you can
  get it back. Nothing is removed that changed on the other side, nothing is
  ever deleted for good, and when the app cannot be sure, it asks you first.
- **Answers "is everything synced?" at a glance.** The top of the Activity
  page, the sidebar, the tray and `proton-drive-sync status` say either
  **Everything is synced** or **Not synced yet** / **Not synced**, and why
  (for example "12 files here are not on Proton Drive yet").
- **Shows the state everywhere.** Green when synced, blue while syncing,
  grey when paused, red when something failed: in the window, in the tray,
  and on KDE Plasma on your files and folders in Dolphin and on the folder's
  entry in Places. They all follow one rule, so they never say different
  things. A folder only turns green once everything in it is really on Drive.
- **Activity:** the files synced most recently, with a download or upload
  arrow, folder, size and when; click a file to open it. What a sync renamed,
  moved or put into the trash to follow the other side is listed too, with
  the name it had or the folder it came from.
- **My files:** browse your Drive, with each item's sync state. Download,
  upload, new folder, rename, move to trash, share.
- **Photos:** your photo timeline by day and your albums, with previews.
  Download, upload or share photos and albums.
- **Sharing:** invite people by email (can view or can edit), see who has
  access and take it away, make a public link and copy it, or stop sharing.
- **Shared with me:** what others share with you; accept or decline
  invitations.
- **No waiting for lists:** a synced folder in My files, your photo timeline
  and what is shared with you are shown at once, as they were last known,
  while Drive is asked again; what changed is put right a moment later.
- **Trash:** restore or delete permanently.
- **Several folders:** sync more than one folder, each both ways, upload only
  or download only, with names to skip (like `node_modules` or `*.iso`).
- **Storage meter** in the corner. Type your plan's storage (in GB or TB) on
  the Account page, or pick one of Proton's plans, to see what's left.

<div align="center">
<img src="assets/screenshots/my-files.png" alt="My files: the folders on Drive, each marked Synced" width="410">
<img src="assets/screenshots/account.png" alt="The Account page: signed in, storage used and the plan's size" width="410">
</div>

<div align="center">
<img src="assets/screenshots/photos-day.png" alt="Photos: one day's photos as previews, each with a share and a download button" width="410">
<img src="assets/screenshots/share.png" alt="The Share window: invite people by email, who has access, and the public link" width="410">
</div>

## What's new

December 2026:

- **Share from the app.** In My files, an item's menu has **Share…**; in
  Photos, each photo and each open album has a share button. Invite people by
  email, see who has access and take it away, make or remove a public link,
  or stop sharing.
- **The Dolphin emblems install themselves.** The green checks and the other
  sync emblems in Dolphin no longer need a `sudo` command: the installer puts
  the plugin in your own folder, and they appear after your next login. If
  another Dolphin add-on sets Dolphin's plugin folder, the installer adds
  this one to it, and the window tells you when Dolphin runs without them.
- **Files edited on Drive come down.** A file you edit on another computer
  or on drive.proton.me now replaces the older copy here, which goes to the
  trash of this computer. Edited on both sides, both are kept. Before, a
  file that was already here was never updated from Drive. See
  [Renames, moves and deletions](#renames-moves-and-deletions).
- **You are told when the events helper is signed out.** Its sign-in can
  end on its own, and then every sync takes longer. The **Activity** page
  and the tray menu now say so, with a **Sign in** button. Before, only the
  system log did.
- **Pausing no longer shows errors.** Pausing during a sync used to list
  "could not look at … (SIGTERM)" errors for the folders being looked at.
  It now ends the sync cleanly.
- **AI agents can use the app (optional).** `proton-drive-sync mcp` offers
  every command to an AI agent such as Claude Code or Claude Desktop. Nothing
  uses it unless you set an agent up to start it. The version before it is
  tagged `last-without-ai`. See [AI agents (MCP)](#ai-agents-mcp).
- **A download that needs no building.** The Releases page has the app
  ready-built with its installer: download, unpack, run `install.sh`. See
  [Install](#the-quick-way-the-download).
- **Deleting on this computer moves the file to Drive's trash.** Before, a
  file you deleted here was downloaded again. Now it goes to the trash on
  Proton Drive, like in Proton's own apps, and you can put it back from the
  **Trash** page. It only goes if Drive still has it as it was here, and the
  app asks first when many files are gone at once. See
  [Renames, moves and deletions](#renames-moves-and-deletions);
  **Settings → Renames, moves and deletions** can switch it off.
- **Changes are synced at once.** A small background program, the watcher,
  starts a sync a few seconds after you save, rename, move or delete
  something in a synced folder. With the new, optional events helper, what
  changes on Proton Drive (from your phone, the web, another computer) is
  synced within about a minute, where it took up to an hour before. See
  [Changes at once](#changes-at-once); the helper is step 4 of
  [Install](#3-optional-changes-on-drive-at-once).
- **New commands and settings for it:** `proton-drive-sync events` (status,
  on, off, sign-in, sign-out), and **Settings → Changes at once** in the
  window. `proton-drive-sync status` says whether syncing at once is on.
- **Activity lists renames, moves and deletions.** What a sync renamed, moved
  or put into the trash to follow the other side is listed with the files it
  fetched and sent, with the name it had or the folder it came from.
- **No waiting for lists.** A synced folder in My files, the photo timeline
  and Shared with me show at once, as they were last known, and are checked
  with Drive behind the page. A folder deep down in My files is read in one
  request, where it took one for every folder on the way.
- **Plasma's title bar on KDE.** The window has the desktop's own title bar
  on KDE Plasma, and its own elsewhere; **Settings → Window → Title bar**
  chooses.
- **One state everywhere, also in Places.** The synced folder's entry in
  Dolphin's Places follows the same rule as the window, the tray and the
  emblems, so it no longer shows another state than they do.

To get all of this, [update](#update). The watcher is turned on with the
background sync; the events helper is only used once you build it, turn it on
and sign it in.

## Install

You need a 64-bit Linux with **GTK 4.14** and **libadwaita 1.6** or newer:
Arch, Manjaro, CachyOS, Fedora 41+, openSUSE Tumbleweed, Debian 13, Ubuntu
25.04 or newer.

Two steps: Proton's CLI, then the app. The app is **installed**, not just
started: it goes into `~/.local` for your user, gets an entry in the
application menu, syncs in the background and shows its tray icon at login.
Nothing needs the administrator password, not even the emblems in Dolphin.

### 1. Install Proton's CLI

1. Download the Linux version of the **Proton Drive CLI** from
   [proton.me/download/drive/cli](https://proton.me/download/drive/cli/index.html).
2. Put it where Proton Drive Sync finds it, and make it runnable (use the
   name of the file you downloaded):

   ```sh
   mkdir -p ~/.local/bin
   install -m 755 ~/Downloads/proton-drive ~/.local/bin/proton-drive
   ```

You don't need to sign in yet; the app does that with you.

Proton Drive Sync is made for and tested with **version 0.9.0** of the CLI;
older versions are not supported. Proton's download page offers only the
newest version. If that is a later one and the app has trouble with it, get
0.9.0: Proton keeps the earlier versions too, each at its own address. This
is the one for 64-bit Intel and AMD computers (for ARM, write `linux-arm64`
in place of `linux-x64`):

<https://proton.me/download/drive/cli/0.9.0/linux-x64/proton-drive>

To check that the file you installed is Proton's 0.9.0 for `linux-x64`,
compare it with the checksum Proton published for it. This prints `OK` when
they are the same:

```sh
echo "3533025ba69ae112b64e3e01fbcc1ad0688136a4043f6cf6a72886967d85fdcd9ec235479c2e113171614be5225bfba93427509a05ca5aa6071d924fa7e91ca8  $HOME/.local/bin/proton-drive" | sha512sum -c
```

### 2. Install the app

There are two ways. The download is the quick one; building from source
works on more systems and on ARM computers.

#### The quick way: the download

For 64-bit Intel and AMD computers. In a terminal:

```sh
cd ~/Downloads
curl -LO https://github.com/SoloSaftis/ProtonDriveSync/releases/latest/download/proton-drive-sync-linux-x86_64.tar.gz
tar -xzf proton-drive-sync-linux-x86_64.tar.gz
proton-drive-sync/install.sh
```

(Or download `proton-drive-sync-linux-x86_64.tar.gz` in your browser from
the [Releases page](https://github.com/SoloSaftis/ProtonDriveSync/releases/latest),
unpack it, and run `install.sh` in the folder `proton-drive-sync`.)

That is all: the installer copies the app into `~/.local`, turns on the
background sync and the tray icon at login, and opens the window. Go on with
[First start](#first-start).

- **If it says the download does not run on this system**, GTK 4 or
  libadwaita is missing or too old, and nothing was changed. Most desktops
  have them. To install them: `sudo pacman -S --needed gtk4 libadwaita`
  (Arch and its relatives), `sudo dnf install gtk4 libadwaita` (Fedora),
  `sudo zypper install libgtk-4-1 libadwaita-1-0` (openSUSE),
  `sudo apt install libgtk-4-1 libadwaita-1-0` (Debian, Ubuntu). If your
  system's versions are older than the ones above, build from source on a
  newer system, or update.
- **KDE Plasma only:** the emblems in Dolphin (the green checks) come from a
  small plugin. If the one in the download fits your system, the installer
  installs it for you, without a password, and they appear after you log out
  and in again. If it does not fit (it needs a Qt as new as the one it was built with), the installer
  says so; everything else works, and building from source gives you the
  emblems.
- **To check the download** before you unpack it, get the checksum file too
  and compare. This prints `OK` when the file is the one that was published:

  ```sh
  curl -LO https://github.com/SoloSaftis/ProtonDriveSync/releases/latest/download/proton-drive-sync-linux-x86_64.tar.gz.sha256
  sha256sum -c proton-drive-sync-linux-x86_64.tar.gz.sha256
  ```
- To see what the installer would do without changing anything:
  `proton-drive-sync/install.sh --dry-run`.
- When the installer is done, you can delete the folder and the downloaded file. To uninstall or update
  later, download it again (see [Update](#update) and
  [Uninstall](#uninstall)).

Proton's CLI is not in the download: it is Proton's program, and you get it
from Proton (step 1).

#### Or: build it from source

First install what the build needs. Pick your Linux. The second line is for
the Dolphin emblems on KDE Plasma; skip it on GNOME.

**Arch, Manjaro, CachyOS, EndeavourOS**
```sh
sudo pacman -S --needed git rust base-devel pkgconf gtk4 libadwaita python
sudo pacman -S --needed qt6-base kio
```

**Fedora**
```sh
sudo dnf install git cargo rust gcc pkgconf-pkg-config gtk4-devel libadwaita-devel python3
sudo dnf install gcc-c++ qt6-qtbase-devel kf6-kio-devel
```

**openSUSE Tumbleweed**
```sh
sudo zypper install git cargo rust gcc pkgconf gtk4-devel libadwaita-devel python3
sudo zypper install gcc-c++ qt6-base-devel kf6-kio-devel
```

**Debian 13, Ubuntu 25.04 or newer**
```sh
sudo apt install git cargo rustc gcc pkg-config libgtk-4-dev libadwaita-1-dev python3
sudo apt install g++ qt6-base-dev qt6-base-dev-tools libkf6kio-dev
```

Rust 1.92 or newer is needed (the GTK packages this app is built with ask
for it). The Rust that comes with a distribution can be older, on Debian and
Ubuntu for example: if `cargo --version` shows less than 1.92, get the
current Rust from [rustup.rs](https://rustup.rs) instead.

Then build and install:

```sh
git clone https://github.com/SoloSaftis/ProtonDriveSync.git
cd ProtonDriveSync
scripts/install.sh
```

The installer builds the app, installs it in `~/.local`, turns on the
background sync and the tray icon at login, and opens the window. If it
finds something missing it tells you what, and changes nothing.

**KDE Plasma only:** the emblems in Dolphin come from a small plugin. The
installer builds it and installs it for you, without a password, in
`~/.local/lib/qt6/plugins`; a line in `~/.config/plasma-workspace/env` tells
Dolphin to look there. The emblems appear after you log out and in again.

To see what the installer would do without changing anything:
`scripts/install.sh --dry-run`.

### 3. Optional: changes on Drive at once

Without this step, a change **on this computer** is synced a few seconds
after you make it, and a change **on Proton Drive** (from your phone, the
web, another computer) is found by the next regular sync, within the hour.
With the events helper, Drive tells this computer what changed, and it is
synced within about a minute. See [Changes at once](#changes-at-once) for
what the helper is before you decide.

In the folder you installed from (`ProtonDriveSync` from git, or
`proton-drive-sync` from the download):

```sh
helper/build.sh                     # needs git, curl, unzip and sha256sum; downloads about 1 GB, takes a few minutes
scripts/install.sh                  # installs the helper with the rest
proton-drive-sync events on
proton-drive-sync events sign-in    # in your browser, on Proton's page
```

The helper is not in the download: it is built on your computer from
Proton's own source, which the first command fetches.

Or, after the first two lines, use **Settings → Changes at once** in the
window. The helper is for 64-bit Intel and AMD computers.

## First start

1. **Sign in.** The window shows **Sign in** (to continue to Proton Drive);
   click the button and sign in on Proton's web page in your browser (the
   CLI only signs in that way).
   The app goes on by itself when you are done. A link is shown too, if you
   would rather sign in on another device.
2. **Your folder.** By default your whole Drive (**My files**) is synced with
   `~/ProtonDrive`. To change that, or to add folders, go to **My computer**.
3. **The first sync** downloads everything on Drive that isn't on this
   computer yet. With a lot of data this can take hours; you can keep
   working, pause, or shut down, and the next sync carries on where it
   stopped. The top of the Activity page says how far it is: how many of
   the items here are on Proton Drive, and how many have been checked for
   new files there. A folder in Dolphin turns green as soon as everything
   in it is on Drive.

## Using it

| Where | What you do there |
|---|---|
| **Activity** | See what was synced and whether all is well. **Sync now**, **Pause sync** / **Resume sync**. Answer when files that are no longer on Drive wait for your decision. |
| **My computer** | The folders you sync: add, change (direction, names to skip), stop syncing. Recent sync runs. |
| **My files** | Browse Drive; download, upload, new folder, rename, move to trash, **Share…** (in an item's ⋯ menu). A folder you sync shows at once, with each item's sync state. |
| **Photos** | Your photo timeline and albums; download, upload and share photos (the button on a preview) and albums (the button at the top of an open album). The days show at once; a day's previews are made as you open it. |
| **Shared with me** | Files others share with you, and invitations to accept or decline. The list shows at once. |
| **Trash** | Restore, delete permanently, empty the trash. |
| **Settings** | How often to sync, syncing at once when something changes (and the events helper: turn on, sign in, turn off), notifications, tray icon at login, renames, moves and deletions (on or off, whether deleting here moves the file to Drive's trash, and how many files go to a trash without asking), the window's title bar, where downloads go, the CLI. |
| **Help** | Proton's guides, the log folder, and diagnostic info to copy into a bug report. |
| **Your account** (bottom of the sidebar) | A menu with **Account and storage** (who is signed in, storage used, type your plan's size, sign out), **About**, Open Drive in the browser, Sign out and Quit. |

**Photos** shows your photo timeline by day, newest first, and your albums.
Open a day or an album to see its previews; click a photo to open it in your
image viewer. Each preview has two buttons: **download** (top right) and
**share** (top left). In an open day or album, the bar at the top downloads
all of its photos, and in an album it also shares the whole album. **Upload**
adds photos from your computer to the timeline.

**Sharing** works the same from My files (an item's ⋯ menu → **Share…**), a
photo and an album. The Share window has:

- **Invite people:** type one or more email addresses (separated by commas),
  pick *Can view* or *Can edit*, and click **Invite**. Proton emails them the
  invitation; people without a Proton account can make a free one to open it.
- **Who has access:** everyone it is shared with, and invitations not
  accepted yet. The bin button takes access away (or withdraws the
  invitation).
- **Public link:** **Create link** makes a link anyone can open without an
  account, view only or with editing. Copy it with the copy button; the bin
  button removes it and the link stops working.
- **Stop sharing:** takes access away from everyone and removes the link,
  after asking. The item itself stays in your Drive.

What others share with you is on the **Shared with me** page.

**The tray icon** shows the state as a badge on the icon (a green check when
everything is synced). Its menu opens the window or the synced folder, and
has Sync now, Pause syncing (Resume syncing while paused) and Quit. Closing
the window keeps the app in the tray. **Quit** pauses syncing until you open the
app again and click **Resume sync**.

**The states** (in the window, the tray, and in Dolphin on KDE):

| | |
|---|---|
| 🟢 Synced | Everything here is on Drive. It stays green while a sync only asks Drive what is new there. |
| 🔵 Syncing | Something is on its way: the first sync has not finished, or changes here wait for a sync or are being sent. |
| ⚪ Paused | Syncing is paused. |
| 🔴 Sync failed | The last sync had a problem; the Activity page says what. |

The tray icon, the top of the Activity page, the synced folder in Dolphin and
its entry in Places always show the same one of these. (With several synced
folders, each folder and its Places entry show that folder's own state, and
the tray and the window the one furthest from done.) A file or folder inside
shows its own state.

**Your decision is needed** (with the paused mark) means: files here are no
longer on Drive, and the app asks whether to move them to the trash or keep
them; or many files were deleted here at once, and the app asks whether to
move them to Drive's trash or get them back. Nothing happens to them until
you answer on the Activity page.

Pausing (or quitting, logging out, an update) stops a sync before it
finishes. That is not an error: **Recent runs** says "Stopped before it
finished", and the next sync goes on from there.

**On KDE Plasma**, Dolphin shows the state on the synced folder, on every
file and folder in it (with the plugin), and on its entry in **Places** if you have one.
The window has Plasma's own title bar there, with your window buttons where
you have them and the app's icon and name, like your other windows. Elsewhere
it has its own, as GNOME apps do. **Settings → Window → Title bar** chooses
between the two on any desktop. The change shows when the window is opened
again; a button there does that, and syncing goes on meanwhile.

**On GNOME**, Files (Nautilus) has no way for other apps to add emblems, so
the state is shown in the window and the tray. The tray icon on GNOME needs
the
[AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/)
(Ubuntu and Fedora have it already or in their extension apps); without it,
closing the window quits.

**Are we all synced?** Look at the top of the Activity page (or the line under
the sidebar): **Everything is synced** means every file here is on Drive and
the last check of Drive went well; otherwise it says what is missing and when
it will be done. From a terminal, the first line of `proton-drive-sync status`
gives the same answer (✔ or ✘).

**From a terminal**, `proton-drive-sync` does the same as the window:

```sh
proton-drive-sync status      # ✔ Everything is synced, or ✘ and why; then each folder, and what it shows in the file manager
proton-drive-sync             # sync now
proton-drive-sync --full      # sync now, and look through every Drive folder again
proton-drive-sync --dry-run   # say what a sync would rename, move, remove, fetch and send; change nothing
proton-drive-sync changes     # files that wait for your decision (then: changes remove, changes keep)
proton-drive-sync pause       # pause syncing (resume: proton-drive-sync resume)
proton-drive-sync events      # the events helper: is it set, signed in, used (then: events on, off, sign-in, sign-out)
proton-drive-sync help        # everything else
```

## AI agents (MCP)

`proton-drive-sync mcp` is a [Model Context Protocol](https://modelcontextprotocol.io)
server. An AI agent such as Claude Code or Claude Desktop can then use the
same commands as you do in a terminal: see the status, start a sync or a dry
run, pause and resume, decide about files that wait for your decision, and
turn the timer, the events helper and the tray at login on or off.

It is part of the same program and the same download. Nothing starts it
unless you add it to an agent, and it adds no network access of its own.

**Set it up in Claude Code:**

```sh
claude mcp add --scope user proton-drive-sync -- proton-drive-sync mcp
```

**Other MCP clients** start the command `proton-drive-sync mcp` over stdio.
For Claude Desktop, in `claude_desktop_config.json`:

```json
{ "mcpServers": { "proton-drive-sync": { "command": "/home/YOU/.local/bin/proton-drive-sync", "args": ["mcp"] } } }
```

**What the agent can and cannot do.**

- Each tool runs one command and answers with what it printed. Tools that
  change something say so, so your agent asks you before using them.
  `changes_remove`, `timer_off` and `events_sign_out` are marked as
  destructive.
- `sync` starts the sync in the background and returns at once. With
  `dry_run` it waits and returns what a sync would do, without changing
  anything.
- `events_sign_in` opens your browser. You sign in yourself: the agent never
  sees your password.
- The commands only the background services use (`watch`, `handover`,
  `mark-result`) are not offered.

**Without the AI part.** The tag `last-without-ai` marks the last version
that has no MCP server. Build that one, or leave the server unused: it does
nothing unless an agent starts it.

```sh
git checkout last-without-ai
```

## How syncing works

Each sync, for each synced folder:

1. **Renames, moves and deletions** are carried over to the other side (in a
   folder that syncs both ways, once its first sync is complete; see
   [below](#renames-moves-and-deletions)).
2. **Download** what is on Drive but not on this computer, and the newer
   version of a file that was edited on Drive (in a folder that syncs both
   ways, once its first sync is complete). The older copy here goes to the
   trash of this computer; a file that was edited here as well is kept under
   a name of its own. Otherwise a file that is on both is never overwritten
   by the one on Drive.
3. **Upload** what was created or changed on this computer since the last
   sync. A changed file becomes a new version on Drive; older versions stay
   in Drive's version history.

**A sync does not go through all of Drive each time.** Drive keeps a running
count and size for every folder, and one question reads them. The app
remembers those numbers as they were when this computer had everything. A
sync asks for the numbers of the synced folder first: if they are what they
were, nothing was added or removed on Drive, and the sync is done in a few
seconds. If they changed, only the folders that lead to the change are
looked through. What the app uploads itself is counted, so its own uploads
do not make the next sync look again.

A rename or a move on Drive leaves those numbers as they were. So a part of
all folders is looked through in every sync as well, each folder once a day
(once a week when the [events helper](#changes-at-once) tells what changes),
and `proton-drive-sync --full` looks through all of them right away.

### Changes at once

A small background program, the watcher, starts a sync when something
changes, so you do not wait for the hourly one:

- **On this computer:** it is told by Linux when a file or folder in a synced
  folder is saved, made, renamed, moved or deleted. A sync starts two seconds
  after the last change (ten at the most while changes keep coming).
- **On Proton Drive, with the events helper:** Drive keeps a list of what
  changed, in order. The helper asks for what is new on it every 30 seconds
  (the pace Proton's own apps use) and tells the watcher. The sync that
  follows asks the helper which items changed and looks at the folders they
  are in, and at nothing else: on a Drive with 45,000 files that took about
  ten seconds, where a regular sync that looks through folders took minutes.
  The place in Drive's list is remembered, and moves on only when the folders
  it named were really looked at; so a change that comes while the computer
  is off, asleep or offline is told at the next sync.

A sync started this way is a quick one: it leaves the daily (or weekly)
round through the folders to the regular syncs, which go on as before. When
the events helper has told where the changes are, it leaves the comparison of
Drive's numbers to them as well. When many changes come in a row the
watcher waits a little longer between syncs, so it never runs one after the
other without end. While syncing is paused it starts nothing.

Turn all of this off under **Settings → Changes at once**
(`"watch": false` in the settings file); the hourly sync is then the only
one.

**The events helper** is the optional part. Proton's CLI has no command for
Drive's list of changes, although the software it is built on (Proton's Drive
SDK) can read it. The helper is that same CLI, built on your computer from
Proton's published source, with two read-only commands added; see
[helper/README.md](helper/README.md). What you should know about it:

- It is **a third-party program, not officially supported by Proton**. It
  follows Proton's
  [guidelines for personal projects](https://github.com/ProtonDriveApps/sdk#usage-guidelines-for-personal-projects):
  it uses Proton's SDK, talks only to Proton's servers, and tells them
  honestly that it is an outside program and not Proton's CLI.
- It has **a sign-in of its own**, in your browser on Proton's page, and
  shows up as a second session in your Proton account. Its session is kept in
  your system keyring, apart from the CLI's. This app still never sees your
  password.
- It **only reads** which items changed (their ids, no names and no file
  contents). Uploads, downloads, renames and deletions go through Proton's
  official CLI, as before.
- Proton says its SDK is not yet released for outside programs and may limit
  them. **If the helper stops answering, nothing breaks:** the app says so in
  the log and syncs as it does without it.

**You can keep working while a sync runs.** A file you change, and a file or
folder you make, while a folder is being downloaded is not taken for a
download: it goes to Drive in the same sync. The app knows which files were
there before each download began, and asks Drive about the ones that appeared
during it. One case is left alone on purpose: a file that this very download
fetched, and that you change before the download of its folder is over, is
sent only if Drive's version of it is more than an hour older than the
download. Otherwise a version that is newer on Drive could be replaced by
mistake; save the file again later and it goes up.

### Renames, moves and deletions

Drive gives every file and folder an id that stays the same when the item is
renamed or moved. After the first complete sync of a folder that syncs both
ways, the app remembers which file here is which item on Drive. From then on:

| What you do | What the next sync does |
|---|---|
| Rename or move a file or folder **on this computer** | Renames or moves it on Drive. Nothing is uploaded again. |
| Rename or move a file or folder **on Drive** | Renames or moves it here. Nothing is downloaded again. |
| Delete a file or folder **on Drive** (into its trash, or for good) | Moves the copy here to the trash of this computer, if it is still what Drive had. |
| Restore it from **Drive's trash** | Downloads it again. |
| Edit a file **on Drive** (another computer, drive.proton.me) | Downloads the new version. The older copy here goes to the trash of this computer. |
| Edit a file **on Drive and on this computer** before a sync | Keeps both: Drive's version under the file's name, yours as "… (kept apart DATE)", which is uploaded too. Nothing is thrown away. |
| Delete a file or folder **on this computer** | Moves it to **Drive's trash**, if Drive still has it as it was here. Nothing is downloaded again. |
| Restore it from **Drive's trash** (the **Trash** page, or drive.proton.me) | Downloads it again. |

What is removed here when you delete on Drive, and what never is:

- A file goes to the **trash of this computer**, never away for good: you
  can put it back from there.
- Only a file that is exactly what Drive had. A file you changed here after
  it was deleted on Drive stays, and is uploaded again.
- Only when Drive itself says that the item is in its trash or gone. That a
  file does not show up in a listing is never enough.
- Files that are never synced (the names you skip, `*.tmp`, lock files) are
  never touched. A folder that was deleted on Drive and still holds such
  files stays here with them.
- **When the app cannot be sure, it asks you.** A file that is here and not
  on Drive, and of which nothing is remembered, is neither removed nor
  uploaded: the Activity page lists it with **Move to the trash** and
  **Keep and upload again** (from a terminal: `proton-drive-sync changes`).
  That is the case in the first sync after this feature arrived, or after it
  was switched off for a while. The app also asks first when more than 100
  files were deleted on Drive since the last sync; **Settings** has that
  number.
- Two different files of one name, made on both sides at the same time, are
  both kept: the one here gets "(kept apart *date*)" in its name and is
  uploaded as well.

What goes to Drive's trash when you delete on this computer, and what never
does:

- A file or folder goes to **Drive's trash**, never away for good. Drive
  keeps what is in its trash until you empty it or delete the item there;
  the app never does either on its own. Put it back from the **Trash** page
  or on drive.proton.me, and the next sync downloads it again.
- Only what Drive still has as it was here. If the file got a newer version
  on Drive since the last sync, or a folder you deleted here got something
  new on Drive, it is not trashed: it is downloaded again, so you see what
  changed before you delete it. The same goes for a folder that holds
  something on Drive that was never on this computer: a Proton Docs
  document, a folder or file with a name you skip. Delete such a folder on
  Drive (in **My files** or on drive.proton.me).
- Only what is really gone from the synced folder. If a folder cannot be
  read, nothing in it counts as deleted. If the synced folder itself is not
  the folder that was synced before and is empty (replaced, or its disk is
  not connected), the sync stops and changes nothing.
- **When many files are gone at once, it asks you.** When more than 100
  files were deleted here since the last sync (the same number as above, in
  **Settings**), none goes to Drive's trash, and none is downloaded again:
  the Activity page lists them with **Move to Proton Drive's trash** and
  **Get back from Proton Drive** (from a terminal:
  `proton-drive-sync changes`). It asks the same when files are gone from a
  folder inside the synced folder that is not the one that was synced
  before.
- It needs a folder that syncs both ways, with **Sync renames, moves and
  deletions** on. **Settings → Renames, moves and deletions → Deleting here
  moves it to Proton Drive's trash** switches only this off; a file deleted
  here is then downloaded again, as it was before.
- Moving a file out of the synced folder, or into a folder in it that is
  not synced, counts as deleting it here.

The first sync after this feature arrived looks through every Drive folder
once, to learn which file is which item. With thousands of folders that can
take an hour. A rename made **only on Drive** changes none of Drive's
numbers, so it is found within a day, or right away with
`proton-drive-sync --full`. To see what a sync would rename, move, remove,
fetch and send without changing anything, run `proton-drive-sync --dry-run`.

To switch this off, turn off **Sync renames, moves and deletions** in
**Settings**: nothing is then ever renamed, moved or removed, and a file that
is on one side only is copied to the other. Folders that sync one way (upload
only, download only) never rename, move or remove anything.

What Proton's CLI cannot do yet, so this app can't either:

- A file changed **only on Drive** (for example on your phone) is not
  downloaded again over the copy on this computer. Download it from **My
  files** to replace it.

**Before the first complete sync**, the folder on this computer may already
hold copies of what is on Drive (a folder you filled before, or an earlier
setup). Before downloading anything, every folder is then compared with its
copy on Drive, several folders at a time (name, size and, when Drive knows
it, the SHA-1 checksum). Each folder that matches turns green right away, so your
photos show as synced while the rest is still downloading. Afterwards only
what is missing or different is uploaded. Files uploaded to Drive long ago
have no checksum on Drive; those count as the same when the name and size
match. Without this check, Proton's CLI would upload all of those again as
new versions.

If a sync stops in the middle of a download (a crash, a power cut), the files
that download wrote may be incomplete. They are compared with Drive before
anything is uploaded; any that differ are set aside in
`~/.local/state/proton-drive-sync/quarantine` for 14 days and downloaded
again, so a broken file never replaces the good one on Drive. Files that were
there before the download began are yours and are never set aside.

A picture that Proton's CLI cannot make a preview of (a damaged or unusual
image file) is uploaded without a preview instead of failing the sync.

## Update

If you installed from the download: download it again and run the installer
again, as in [Install](#the-quick-way-the-download). It replaces the app and
keeps everything else.

If you built from source:

```sh
cd ProtonDriveSync
git pull
scripts/install.sh
```

Your folders, settings and login are kept. If a sync is running, the
installer asks you to pause it first. If you use the events helper, run
`helper/build.sh` before `scripts/install.sh` when an update changed
something in `helper/`; its sign-in is kept.

## Uninstall

In the folder you installed from (download it again if you deleted it):

```sh
scripts/install.sh --uninstall      # in the download also: ./install.sh --uninstall
```

This removes the app, the background sync, the watcher and the tray icon.
Your files, your settings (`~/.config/proton-drive-sync`) and your Proton
login are left as they are. The Dolphin plugin is removed too (if an older
version put it in a system folder, it prints the command to remove that
copy). To sign out of Proton first, use **Sign out** in the account menu
at the bottom of the sidebar. The events helper, if you installed it, is
signed out and removed: its session serves nothing else.

## Questions and problems

**The folder stays blue (syncing) for a long time.** The first sync of a big
Drive takes hours. The Activity page says how many of the items here are on
Proton Drive and how many have been checked for new files there, and shows
what is being downloaded, compared with Drive or uploaded right now. Folders
that are done turn green while the rest is still going; files that were
already on this computer turn green once their folder has been compared with
Drive, which happens before the downloads. Pausing or restarting doesn't lose
progress.

**A file I deleted on this computer came back.** Then Drive had a newer
version of it than the one that was here, or its folder syncs one way only,
or **Deleting here moves it to Proton Drive's trash** is off in the
settings. In the first case the sync log (**Help** opens its folder) has a
line "… was deleted here, but Drive has a newer version of …".
Delete it again once the newer version is here, and it goes to Drive's trash.

**I deleted something on this computer by mistake.** It is in Drive's trash:
open the **Trash** page, restore it, and the next sync downloads it again.

**A file I deleted on Drive is still on this computer.** A sync moves it to
the trash here when its folder syncs both ways and the file is still what
Drive had. When the app cannot be sure, it asks instead: look at the top of
the Activity page, or run `proton-drive-sync changes`. A file you changed
here after deleting it on Drive is kept and uploaded again.

**How long until a change is synced?** A change on this computer: a few
seconds until the sync starts. A change on Proton Drive: within about a
minute with the [events helper](#changes-at-once), and at the next regular
sync (every hour, or **Sync now**) without it. `proton-drive-sync status`
says which of the two is in use ("Sync at once when something changes").

**A list says "checking Proton Drive…", or changes a moment after it
opened.** My files, Photos and Shared with me show what was last known right
away and ask Drive behind it; until the answer is there, the bottom of the
page (in Photos: the top) says so. Then what differs is put right: a new
file appears, a deleted one goes, times are filled in. In My files, a
folder you sync is known from the last sync; other folders show at once the
second time you open them. If Drive cannot be reached, the list stays and
says "as last known". **Refresh** (the round arrow) reads the page anew.

**The events helper is "not signed in" or "does not answer".** Its session
is separate from the CLI's and can end on its own. The **Activity** page and
the tray menu then say "The events helper is signed out". Sign it in again
with **Sign in** there, under **Settings → Changes at once**, or with
`proton-drive-sync events sign-in`. Until then syncing goes on as without
the helper, and each sync takes longer: it looks through more Drive folders
to find what changed.

**The watcher says "the system watches no more folders than that".** Linux
limits how many folders one user's programs may watch. The watcher then
watches what it can, and the regular sync finds the rest. Its messages are
shown by `journalctl --user -u proton-drive-sync-watch`. To raise the limit
until the next restart (needs your password):
`sudo sysctl fs.inotify.max_user_watches=524288`.

**A sync takes long although nothing changed.** The first sync after an
update looks through every folder once, to learn Drive's numbers. After that,
a sync with nothing new takes seconds, and one with changes only looks
through the folders that lead to the change. Folders
of generated files (`node_modules`, build folders) can be left out under
**My computer → names to skip**. How many Drive folders are looked at at the
same time is `parallel_checks` in `~/.config/proton-drive-sync/config.json`
(1 to 32, 8 if not set).

**It uploads files that are already on Drive.** Only files that are missing
on Drive or differ from it are uploaded; the Activity page shows "Comparing
… with Drive" while it checks. A file you changed on this computer becomes a
new version on Drive. Versions before this check sent everything again when
the first sync had been interrupted; installing an update stops a sync that
is still running the older version, and the new version carries on with it.

**It says "Not signed in".** Proton's sessions expire now and then. Open the
window and sign in again; nothing is lost.

**It stopped working after Proton's CLI was replaced with a newer one.** This
app reads what the CLI prints, and Proton changes that from time to time. Put
version 0.9.0 back (see [Install Proton's CLI](#1-install-protons-cli)) and
say which version did not work in a
[bug report](https://github.com/SoloSaftis/ProtonDriveSync/issues). Going
back will not help forever: Proton has
[announced](https://github.com/ProtonDriveApps/sdk#current-status) a change
to Drive's encryption, expected around the end of 2026 or early 2027, and
says that programs made for the old encryption stop working with Drive then.
From then on a CLI version made for the new encryption is needed, and an
update of this app if the two do not work together.

**The tray icon doesn't show on GNOME.** Install the AppIndicator extension
(see above).

**There are no emblems in Dolphin.** Log out and in again once after
installing: Dolphin finds the plugin from the next login on. After an
update, close all Dolphin windows and open Dolphin again. If there are still
none, check that `~/.local/lib/qt6/plugins/kf6/overlayicon/protondrivesync.so`
and `~/.config/plasma-workspace/env/proton-drive-sync.sh` exist; the
installer says when the plugin in the download does not fit your Qt.
Another Dolphin add-on can also hide it: one that starts Dolphin with
`QT_PLUGIN_PATH` set to its own folder only (in a Dolphin launcher in
`~/.local/share/applications`, or a `plasma-dolphin.service` setting)
replaces this app's folder instead of adding to it. The installer finds
these and adds this app's folder to them (keeping a copy of each file in
`~/.local/share/proton-drive-sync/overrides-backup`; `--uninstall` takes it
out again), and the window says so when a Dolphin runs without the sync
emblems. Run the installer again after installing such an add-on, then close
all Dolphin windows and open Dolphin again.

**Dolphin shows green, but the window says it is not synced yet.** During the
first sync that is as it should be. Green means that what is in a folder on
this computer is on Proton Drive. The first sync is finished only when Drive
has also been looked through for files that are not on this computer yet,
one top-level folder after the other; the Activity page says how many are
checked ("everything here is on Proton Drive, 3 of 8 items are checked for
new files there"). There is one other cause: Dolphin loads the emblem plugin
once, when it opens, so windows that were open while the app was updated keep
the older plugin's rules, which could show folders green too early. The
Activity page then says "Dolphin shows old sync marks". Close every Dolphin
window and open Dolphin again; the marks then match the window.

**It says "Waiting for Proton Drive to answer" for minutes.** Proton Drive
limits how much a program may ask of it in a short time. After a lot of work,
such as the first sync of a big Drive, it tells Proton's CLI to wait, usually
for a few minutes. The sync goes on by itself; stopping and starting it again
does not make it faster.

**Something failed.** The Activity page lists the errors. **Help → Copy
diagnostic info** copies the versions and the last runs (no account details)
for a [bug report](https://github.com/SoloSaftis/ProtonDriveSync/issues). The
log is in `~/.local/state/proton-drive-sync`.

**Can I sync a folder other than My files?** Yes: in **My computer**, add a
folder and choose a Drive folder inside My files for it.

**Is my data safe?** Your files go only between this computer and Proton,
through Proton's own CLI, encrypted the way Proton encrypts them. This app
collects nothing and sends nothing anywhere else.

## Privacy

No account, no tracking, no analytics. The app talks to nothing but Proton's
CLI on your computer and, if you set it up, the events helper, which talks
only to Proton's servers. It keeps its settings in
`~/.config/proton-drive-sync` and its state (the sync log, recent files,
storage measurement, and the lists it shows before Drive answers: your photo
timeline and what is shared with you, forgotten when you sign out) in
`~/.local/state/proton-drive-sync`. The photos of a day or album you open
on the Photos page are downloaded to `~/.cache/proton-drive-sync` to make
their previews: the previews are kept, the downloaded photos up to 2 GB (the
oldest are removed first). Your Proton login is kept by Proton's CLI, not
by this app; the helper's own session is kept in your system keyring, and its
cache and log in folders named `proton-drive-sync-events`.

Sharing happens only when you click Invite or Create link, and goes through
Proton's CLI like everything else: Proton sends the invitations, and a public
link is Proton's own `drive.proton.me` link, end-to-end encrypted as when you
share from Proton's website. The app keeps no list of what you shared.

## For developers

```sh
cargo test                       # unit tests and end-to-end engine tests (need python3)
cargo build --release            # target/release/proton-drive-sync and proton-drive-sync-gui
plugin/dolphin/build.sh          # target/plugin/protondrivesync.so (KDE only)
scripts/stability.sh 10          # 10 full sync rounds with interruptions, against a pretend Drive
helper/build.sh                  # target/helper/proton-drive-events (downloads Proton's source and Bun)
scripts/screenshots.sh           # the pictures in assets/screenshots, from made-up demo data
scripts/make-release.sh          # target/dist/proton-drive-sync-linux-ARCH.tar.gz: the download for the Releases page
```

```
crates/pds-status    status rules shared by the engine, the window and the plugin
crates/pds-overlay   C interface to pds-status, for the Dolphin plugin
crates/pds-core      the sync engine, the watcher, the CLI wrapper, settings, history, desktop integration
crates/pds-cli       the proton-drive-sync command
crates/pds-gui       the window and the tray icon (GTK 4, libadwaita)
plugin/dolphin       the Dolphin emblem plugin (a thin C++ shell, as KDE requires)
helper/              the events helper: two commands and a patch for Proton's CLI source, and its build
data/                icons, the desktop entry and the style sheet
scripts/             install, stability check, screenshots, the download for the Releases page
```

Settings can be pointed elsewhere for testing with `PROTON_SYNC_CONFIG`,
`PROTON_SYNC_STATE`, `PROTON_DRIVE_CLI` and `PROTON_DRIVE_EVENTS`.

## Credits and license

MIT License, see [LICENSE](LICENSE). Parts are ported from or modelled on
VoxHash's [proton-drive-desktop](https://github.com/VoxHash/proton-drive-desktop)
(MIT). The events helper is built from Proton's Drive SDK and CLI source
(MIT, © Proton AG), which is downloaded when you build it. See
[THIRD-PARTY.md](THIRD-PARTY.md). Proton and Proton Drive are
trademarks of Proton AG. How this project is made with an AI assistant:
[AI-DISCLOSURE.md](AI-DISCLOSURE.md).
