//! One plain answer to "is everything synced?", for the window, the tray and
//! `proton-drive-sync status`. It follows the same rules as the file
//! manager's emblems (`pds_status`), so the answer and the green marks agree.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::config::{Config, Pair};
use crate::engine::{self, Round};
use crate::links;
use crate::status::{self, Content, State};
use crate::util;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Verdict {
    /// Every synced folder has finished a sync, the last one went well, and
    /// nothing here has changed since.
    pub synced: bool,
    /// `Everything is synced`, `Not synced yet` or `Not synced`.
    pub headline: String,
    /// Why, in one or two sentences.
    pub detail: String,
    /// Files and empty folders here that are not on Drive yet.
    pub waiting: usize,
    /// Files that wait for the person's decision: here and no longer on
    /// Drive (moved to the trash, or kept and sent again), or deleted here
    /// and still on Drive (moved to Drive's trash, or fetched again). (Asked
    /// on the Activity page of the window, and by `proton-drive-sync changes`.)
    pub held: u64,
    /// When the synced folders were last all checked with Drive (the oldest
    /// of their last completed syncs).
    pub last_complete: Option<i64>,
    /// The same answer for each synced folder alone, by its id: what its
    /// entry in the file manager's Places shows (see [`crate::shown`]).
    pub folders: BTreeMap<String, Content>,
}

impl Verdict {
    /// The answer for all synced folders together, as [`status::whole_state`] takes it.
    pub fn content(&self) -> Content {
        Content { synced: self.synced, only_held: self.held > 0 && self.headline == HELD_HEADLINE }
    }
}

/// The headline while everything is synced but files wait for the person's
/// decision.
pub const HELD_HEADLINE: &str = "Your decision is needed";

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

fn clean(path: &Path) -> PathBuf {
    path.components().collect()
}

/// How far the first sync has got, by top-level item of the synced folders.
/// A first sync does two things with each: it makes sure what is here is on
/// Drive, and it looks through Drive for what is missing here. They are
/// counted apart, because the first is what the green marks show and is
/// often done long before the second.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct FirstSync {
    /// Top-level items here.
    items: usize,
    /// Those with everything in them on Drive: they show green.
    on_drive: usize,
    /// Those for which Drive was looked through for what is missing here.
    looked: usize,
    /// A folder's first sync has not said yet what it did.
    unknown: bool,
}

impl FirstSync {
    fn add(&mut self, other: FirstSync) {
        self.items += other.items;
        self.on_drive += other.on_drive;
        self.looked += other.looked;
        self.unknown |= other.unknown;
    }

    /// What is done and what is left: the start of the answer's detail.
    /// `waiting`: how much in all the synced folders is not green.
    fn sentence(&self, waiting: usize) -> String {
        let n = self.items;
        if n == 0 || self.unknown {
            return "The first sync has not finished. ".to_string();
        }
        let are = if n == 1 { "is" } else { "are" };
        let items = plural(n, "item", "items");
        let done = match (self.on_drive == n && waiting == 0, self.looked == n) {
            (true, true) => "everything here is on Proton Drive and checked for new files there; only the last step is left".to_string(),
            (true, false) => format!("everything here is on Proton Drive, {} of {items} {are} checked for new files there", self.looked),
            (false, true) => format!("{} of {items} here {are} on Proton Drive so far", self.on_drive),
            (false, false) => {
                format!("{} of {items} here {are} on Proton Drive so far, {} of {n} {are} checked for new files there", self.on_drive, self.looked)
            }
        };
        format!("The first sync has not finished: {done}. ")
    }
}

/// What the first sync of one folder has done. `unsynced` says for each of
/// its top-level items how much in it is not green
/// ([`status::unsynced_by_top`]), so the count and the green marks agree;
/// the round says for which items Drive was looked through.
fn first_sync_progress(pair: &Pair, state: &Path, unsynced: &BTreeMap<OsString, usize>) -> FirstSync {
    let round = Round::load(state).unwrap_or_default();
    let mut progress = FirstSync::default();
    for (name, &waiting) in unsynced {
        let name = name.to_string_lossy();
        let looked = !pair.direction.downloads() || round.downloaded.contains_key(name.as_ref()) || round.uploaded.contains_key(name.as_ref());
        progress.items += 1;
        progress.looked += usize::from(looked);
        // (a folder that is only downloaded has nothing to send)
        progress.on_drive += usize::from(if pair.direction.uploads() { waiting == 0 } else { looked });
    }
    progress
}

/// The answer for the enabled synced folders in `config`, whose state is
/// below `state_dir`. Walks the folders (a few hundred milliseconds for tens
/// of thousands of files), so call it off the GUI thread.
pub fn check(config: &Config, state_dir: &Path, now: i64) -> Verdict {
    let pairs: Vec<&Pair> = config.enabled_pairs().collect();
    if pairs.is_empty() {
        return Verdict {
            headline: "No folder is synced".into(),
            detail: "Add a folder on the My computer page to sync it with Proton Drive.".into(),
            ..Verdict::default()
        };
    }
    let running = engine::is_running(state_dir);
    let (mut waiting, mut failed, mut never) = (0usize, false, 0usize);
    let mut held = 0u64;
    // (of them: deleted here, and still on Drive)
    let mut held_gone = 0u64;
    let mut first = FirstSync::default();
    let mut last_complete = Some(i64::MAX);
    let mut folders = BTreeMap::new();
    for pair in &pairs {
        let state = engine::pair_state_dir(state_dir, &pair.id);
        let root = status::read_root(&state).filter(|r| r.path == clean(&pair.local_path()));
        let completed = util::mtime_secs(&state.join("last-success"));
        last_complete = last_complete.zip(completed).map(|(a, b)| a.min(b));
        let undecided = match config.follows_changes(pair) {
            true => links::undecided(&state),
            false => Vec::new(),
        };
        let pair_held = undecided.iter().map(|item| item.files.max(1)).sum::<u64>();
        held += pair_held;
        held_gone += undecided.iter().filter(|item| item.gone_here).map(|item| item.files.max(1)).sum::<u64>();
        let Some(root) = root else {
            never += 1; // never run, or the folder was changed since
            first.unknown = true;
            folders.insert(pair.id.clone(), Content::default());
            continue;
        };
        let pair_failed = root.params.run_state() == State::Failed;
        failed |= pair_failed;
        let patterns: Vec<glob::Pattern> = pair.exclude.iter().filter_map(|p| glob::Pattern::new(p).ok()).collect();
        let skip = |name: &OsStr| patterns.iter().any(|p| p.matches(&name.to_string_lossy()));
        let unsynced = status::unsynced_by_top(&root.path, &root.params, now, &skip);
        let pair_waiting = unsynced.values().sum::<usize>();
        waiting += pair_waiting;
        let pair_never = root.params.synced_until.is_none() || completed.is_none();
        let complete = !pair_never && pair_waiting == 0 && !pair_failed;
        folders.insert(pair.id.clone(), Content { synced: complete && pair_held == 0, only_held: complete && pair_held > 0 });
        if pair_never {
            never += 1;
            match root.params.round {
                Some(_) => first.add(first_sync_progress(pair, &state, &unsynced)),
                // without a round's progress nothing is known about single items
                None => first.unknown = true,
            }
        }
    }
    let last_complete = last_complete.filter(|&t| t != i64::MAX);
    let why_not = |otherwise: &'static str| {
        if running {
            "It is syncing now."
        } else if config.paused {
            "Syncing is paused; click Resume sync to go on."
        } else if failed {
            "The last sync failed; it is tried again at the next sync."
        } else {
            otherwise
        }
    };
    let (synced, headline, detail) = if never > 0 {
        (false, "Not synced yet", format!("{}{}", first.sentence(waiting), why_not("It goes on at the next sync.")))
    } else if waiting > 0 {
        let what = plural(waiting, "file or folder here is", "files or folders here are");
        (false, "Not synced", format!("{what} not on Proton Drive yet. {}", why_not("This happens at the next sync.")))
    } else if failed {
        (false, "Not synced", "The last sync failed, so new files on Proton Drive may be missing here. It is tried again at the next sync.".to_string())
    } else {
        let now_doing = if running {
            " Checking Proton Drive for changes now."
        } else if config.paused {
            " Syncing is paused, so new changes wait until you resume it."
        } else {
            ""
        };
        (true, "Everything is synced", format!("All files here are on Proton Drive.{now_doing}"))
    };
    // What waits for the person's word: here and no longer on Drive, or deleted here and still on Drive.
    let (synced, headline, detail) = match held {
        0 => (synced, headline.to_string(), detail),
        _ => {
            let there = match held - held_gone {
                0 => String::new(),
                1 => "1 file here is no longer on Proton Drive and waits for your decision: move it to the trash, or keep it and upload it again.".to_string(),
                n => format!("{n} files here are no longer on Proton Drive and wait for your decision: move them to the trash, or keep them and upload them again."),
            };
            let here = match held_gone {
                0 => String::new(),
                1 => "1 file was deleted here, is still on Proton Drive and waits for your decision: move it to Proton Drive's trash, or get it back.".to_string(),
                n => format!("{n} files were deleted here, are still on Proton Drive and wait for your decision: move them to Proton Drive's trash, or get them back."),
            };
            let ask = [there, here].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
            if synced {
                (false, HELD_HEADLINE.to_string(), format!("{ask} Everything else is synced."))
            } else {
                (false, headline.to_string(), format!("{detail} Also: {ask}"))
            }
        }
    };
    Verdict { synced, headline, detail, waiting, held, last_complete, folders }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn answers() {
        let dir = util::test_dir("verdict");
        let local = dir.join("local");
        let state = dir.join("state");
        fs::create_dir_all(local.join("Docs")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(local.join("Docs/a.txt"), "a").unwrap();
        let mut config = Config {
            pairs: vec![Pair { id: "default".into(), local: local.display().to_string(), ..Pair::default() }],
            ..Config::default()
        };
        let now = util::now_secs();

        // never run
        let v = check(&config, &state, now);
        assert!(!v.synced);
        assert_eq!(v.headline, "Not synced yet");

        // a first sync that has not said yet what it did
        fs::write(state.join("root"), format!("{}\n", local.display())).unwrap();
        fs::write(state.join("status"), "syncing\n").unwrap();
        assert_eq!(check(&config, &state, now).detail, "The first sync has not finished. It goes on at the next sync.");

        // first sync under way: Docs not done
        fs::write(state.join("status"), "failed\n").unwrap();
        fs::write(state.join("round-progress"), "").unwrap();
        let v = check(&config, &state, now);
        assert_eq!((v.synced, v.headline.as_str(), v.waiting), (false, "Not synced yet", 1));
        assert!(v.detail.contains("0 of 1 item here is on Proton Drive so far, 0 of 1 is checked for new files there."), "{}", v.detail);
        assert!(v.detail.contains("last sync failed"), "{}", v.detail);

        // What the round did, written the way the engine writes it.
        let write_round = |round: &Round| {
            fs::write(state.join("round.json"), serde_json::to_string(round).unwrap()).unwrap();
            fs::write(state.join("round-progress"), status::format_round(&round.covers())).unwrap();
        };
        let later = (now + 60) * 1_000_000_000;
        fs::create_dir_all(local.join("Pics")).unwrap();
        fs::write(local.join("Pics/b.jpg"), "b").unwrap();
        fs::write(state.join("status"), "syncing\n").unwrap();

        // Every folder here was compared with Drive and is the same there, so
        // everything shows green; Drive was looked through for one of the two.
        let mut round = Round { started: now, ..Round::default() };
        for folder in [".", "Docs", "Pics"] {
            round.checked.insert(folder.into(), later);
        }
        round.downloaded.insert("Docs".into(), (1, 2));
        write_round(&round);
        let v = check(&config, &state, now);
        assert_eq!((v.headline.as_str(), v.waiting), ("Not synced yet", 0));
        assert_eq!(
            v.detail,
            "The first sync has not finished: everything here is on Proton Drive, 1 of 2 items are checked for new files there. It goes on at the next sync."
        );

        // a file the comparison found missing on Drive waits for its upload
        round.differs.insert("Pics/b.jpg".into());
        write_round(&round);
        let v = check(&config, &state, now);
        assert_eq!(v.waiting, 1);
        assert!(v.detail.contains("1 of 2 items here are on Proton Drive so far, 1 of 2 are checked for new files there."), "{}", v.detail);
        round.downloaded.insert("Pics".into(), (3, 4));
        write_round(&round);
        assert!(check(&config, &state, now).detail.contains(": 1 of 2 items here are on Proton Drive so far. "));

        // everything sent and looked through, the round not closed yet
        round.differs.clear();
        round.uploaded.insert("Docs".into(), later);
        round.uploaded.insert("Pics".into(), later);
        write_round(&round);
        let v = check(&config, &state, now);
        assert!(!v.synced && v.detail.contains("only the last step is left"), "{v:?}");

        // a folder that is only sent to Drive: nothing is looked for there
        config.pairs[0].direction = crate::config::Direction::UploadOnly;
        let mut round = Round { started: now, ..Round::default() };
        round.checked.insert(".".into(), later);
        round.checked.insert("Docs".into(), later);
        write_round(&round);
        assert!(check(&config, &state, now).detail.contains(": 1 of 2 items here are on Proton Drive so far. "));
        config.pairs[0].direction = crate::config::Direction::default();
        fs::remove_dir_all(local.join("Pics")).unwrap();
        fs::remove_file(state.join("round.json")).unwrap();

        // complete, and nothing changed since
        fs::write(state.join("status"), "synced\n").unwrap();
        fs::remove_file(state.join("round-progress")).unwrap();
        fs::write(state.join("synced-until"), format!("{}\n", now + 5)).unwrap();
        util::touch(&state.join("last-success")).unwrap();
        let v = check(&config, &state, now);
        assert!(v.synced, "{v:?}");
        assert_eq!(v.headline, "Everything is synced");
        assert!(v.last_complete.is_some());
        config.paused = true;
        assert!(check(&config, &state, now).detail.contains("paused"));
        config.paused = false;

        // a change waits; an excluded one does not count
        fs::write(state.join("synced-until"), format!("{}\n", now - 5)).unwrap();
        config.pairs[0].exclude = vec!["Docs".into()];
        assert!(check(&config, &state, now).synced);
        config.pairs[0].exclude.clear();
        let v = check(&config, &state, now);
        assert_eq!((v.synced, v.headline.as_str(), v.waiting), (false, "Not synced", 1));
        assert!(v.detail.starts_with("1 file or folder here is not on Proton Drive yet."), "{}", v.detail);

        // a failed run with nothing waiting: Drive's side may be missing
        fs::write(state.join("synced-until"), format!("{}\n", now + 5)).unwrap();
        fs::write(state.join("status"), "failed\n").unwrap();
        let v = check(&config, &state, now);
        assert!(!v.synced && v.detail.contains("may be missing"), "{v:?}");

        // synced, but a file here is no longer on Drive and waits for the person's word
        fs::write(state.join("status"), "synced\n").unwrap();
        let item = links::HeldItem { path: "Docs/a.txt".into(), files: 1, ..links::HeldItem::default() };
        links::Held { items: vec![item.clone()], found: now }.save(&state).unwrap();
        let v = check(&config, &state, now);
        assert_eq!((v.synced, v.headline.as_str(), v.held, v.waiting), (false, HELD_HEADLINE, 1, 0));
        assert_eq!(
            v.detail,
            "1 file here is no longer on Proton Drive and waits for your decision: move it to the trash, or keep it and upload it again. Everything else is synced."
        );
        // (nothing is asked for a folder whose renames, moves and deletions are not synced)
        config.sync_moves_and_deletions = false;
        assert_eq!(check(&config, &state, now).held, 0);
        config.sync_moves_and_deletions = true;
        // ... changed or not, it does not count as waiting to be sent
        fs::write(state.join("synced-until"), format!("{}\n", now - 5)).unwrap();
        assert_eq!(check(&config, &state, now).waiting, 0);
        fs::write(state.join("synced-until"), format!("{}\n", now + 5)).unwrap();
        // once answered, it is the next sync's to carry out
        assert_eq!(links::decide(&state, links::Decision::Remove, &[]).unwrap(), 1);
        let v = check(&config, &state, now);
        assert!(v.synced && v.held == 0, "{v:?}");
        fs::remove_file(state.join(links::DECISION_FILE)).unwrap();
        // several, while other files wait to be sent
        let folder = links::HeldItem { path: "Old".into(), dir: true, files: 4, proven: true, ..links::HeldItem::default() };
        links::Held { items: vec![item, folder], found: now }.save(&state).unwrap();
        fs::write(local.join("new.txt"), "new").unwrap();
        fs::write(state.join("synced-until"), format!("{}\n", now - 5)).unwrap();
        let v = check(&config, &state, now);
        assert_eq!((v.synced, v.headline.as_str(), v.held, v.waiting), (false, "Not synced", 5, 1));
        assert!(v.detail.ends_with("Also: 5 files here are no longer on Proton Drive and wait for your decision: move them to the trash, or keep them and upload them again."), "{}", v.detail);
        // files that were deleted here and are still on Drive are asked about in their own words
        let gone = links::HeldItem { path: "Album".into(), dir: true, files: 120, gone_here: true, ..links::HeldItem::default() };
        links::Held { items: vec![gone.clone()], found: now }.save(&state).unwrap();
        let v = check(&config, &state, now);
        assert_eq!(v.held, 120);
        assert!(v.detail.ends_with("Also: 120 files were deleted here, are still on Proton Drive and wait for your decision: move them to Proton Drive's trash, or get them back."), "{}", v.detail);
        let one = links::HeldItem { path: "Old/x.txt".into(), files: 1, size: 3, ..links::HeldItem::default() };
        links::Held { items: vec![one, gone], found: now }.save(&state).unwrap();
        let v = check(&config, &state, now);
        assert!(v.held == 121 && v.detail.contains("Also: 1 file here is no longer on Proton Drive and waits for your decision") && v.detail.contains("upload it again. 120 files were deleted here,"), "{}", v.detail);
        links::Held::default().save(&state).unwrap();
        assert!(!state.join(status::HELD_PATHS).exists());
        fs::remove_file(local.join("new.txt")).unwrap();
        fs::write(state.join("synced-until"), format!("{}\n", now + 5)).unwrap();
        assert!(check(&config, &state, now).synced);

        config.pairs[0].enabled = false;
        assert_eq!(check(&config, &state, now).headline, "No folder is synced");
        fs::remove_dir_all(&dir).unwrap();
    }
}
