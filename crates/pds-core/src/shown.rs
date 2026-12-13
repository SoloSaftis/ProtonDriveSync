//! The one state each synced folder shows as a whole, and showing it in the
//! file manager: on the folder's entry in Places and, without the Dolphin
//! plugin, on the folder's icon.
//!
//! The rule is [`status::whole_state`]. The window and the tray icon use it
//! for all synced folders together, the Dolphin plugin for the emblem on the
//! synced folder itself, and this module for each folder's Places entry, so
//! they never say different things: the Places entry used to follow the run
//! alone and showed "syncing" for as long as a run asked Drive what is new,
//! while the tray icon and the window showed the green check.

use std::path::{Path, PathBuf};

use crate::config::{Config, Pair};
use crate::status::{self, RunFacts, State};
use crate::verdict::{self, Verdict};
use crate::{desktop, engine, history, util};

/// Whether the last run was asked to stop before it finished (not a failure).
pub fn last_stopped(state_dir: &Path) -> bool {
    history::load(state_dir).last().is_some_and(|last| last.stopped)
}

/// What the runs say about `pair`. `running`: a sync is running now.
pub fn run_facts(config: &Config, state_dir: &Path, pair: &Pair, running: bool) -> RunFacts {
    let status = util::read_trimmed(&engine::pair_state_dir(state_dir, &pair.id).join("status"));
    RunFacts {
        paused: config.paused,
        running,
        status: status.as_deref().and_then(State::parse),
        stopped: last_stopped(state_dir),
    }
}

/// What each enabled synced folder shows as a whole, with `verdict` just
/// worked out from the same `config` and state files.
pub fn folder_states(config: &Config, state_dir: &Path, running: bool, verdict: &Verdict) -> Vec<(PathBuf, State)> {
    config
        .enabled_pairs()
        .map(|pair| {
            let run = run_facts(config, state_dir, pair, running);
            (pair.local_path(), status::whole_state(&run, verdict.folders.get(&pair.id)))
        })
        .collect()
}

/// Shows every enabled synced folder's state in the file manager. Costs
/// nothing when it is what the file manager shows already.
pub fn show_with(config: &Config, state_dir: &Path, running: bool, verdict: &Verdict) {
    for (local, state) in folder_states(config, state_dir, running, verdict) {
        desktop::show_status(&local, state);
    }
}

/// Looks at the synced folders (see [`verdict::check`]: it walks them, so
/// not on the GUI thread) and shows each one's state in the file manager.
pub fn show(config: &Config, state_dir: &Path, running: bool) {
    show_with(config, state_dir, running, &verdict::check(config, state_dir, util::now_secs()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use crate::links;

    #[test]
    fn each_folder_shows_what_the_whole_app_shows_for_it() {
        let dir = util::test_dir("shown");
        let state = dir.join("state");
        let other_state = engine::pair_state_dir(&state, "other");
        let (local, other) = (dir.join("local"), dir.join("other"));
        for folder in [&local, &other] {
            fs::create_dir_all(folder.join("Docs")).unwrap();
            fs::write(folder.join("Docs/a.txt"), "a").unwrap();
        }
        fs::create_dir_all(&other_state).unwrap();
        let pair = |id: &str, folder: &Path| Pair { id: id.into(), local: folder.display().to_string(), ..Pair::default() };
        let mut config = Config { pairs: vec![pair("default", &local), pair("other", &other)], ..Config::default() };
        let now = util::now_secs();
        let shown = |config: &Config, running: bool| -> Vec<State> {
            let verdict = verdict::check(config, &state, util::now_secs());
            folder_states(config, &state, running, &verdict).into_iter().map(|(_, state)| state).collect()
        };
        let write = |dir: &Path, folder: &Path, status: &str, until: i64| {
            fs::write(dir.join("root"), format!("{}\n", folder.display())).unwrap();
            fs::write(dir.join("status"), format!("{status}\n")).unwrap();
            fs::write(dir.join("synced-until"), format!("{until}\n")).unwrap();
            util::touch(&dir.join("last-success")).unwrap();
        };

        // never run
        assert_eq!(shown(&config, false), [State::Syncing, State::Syncing]);

        // both complete: green, also while a run asks Drive what is new
        write(&state, &local, "synced", now + 5);
        write(&other_state, &other, "synced", now + 5);
        assert_eq!(shown(&config, false), [State::Synced, State::Synced]);
        write(&state, &local, "syncing", now + 5);
        assert_eq!(shown(&config, true), [State::Synced, State::Synced]);

        // a change in one folder waits: only that folder shows it
        write(&state, &local, "synced", now - 5);
        assert_eq!(shown(&config, false), [State::Syncing, State::Synced]);
        assert_eq!(shown(&config, true), [State::Syncing, State::Synced]);

        // the last sync of one folder failed
        write(&state, &local, "synced", now + 5);
        write(&other_state, &other, "failed", now + 5);
        assert_eq!(shown(&config, false), [State::Synced, State::Failed]);

        // a run that was stopped, or killed, before it got through a folder with a change
        write(&other_state, &other, "syncing", now - 5);
        assert_eq!(shown(&config, false), [State::Synced, State::Failed], "killed");
        history::append(&state, history::Entry { finished: now, stopped: true, ..history::Entry::default() });
        assert_eq!(shown(&config, false), [State::Synced, State::Syncing], "stopped on request");

        // a file waits for the person's decision; everything else is on Drive
        write(&other_state, &other, "synced", now + 5);
        let item = links::HeldItem { path: "Docs/a.txt".into(), files: 1, ..links::HeldItem::default() };
        links::Held { items: vec![item], found: now }.save(&state).unwrap();
        assert_eq!(shown(&config, false), [State::Paused, State::Synced]);
        assert_eq!(shown(&config, true), [State::Syncing, State::Synced], "the run may be carrying the decision out");
        links::Held::default().save(&state).unwrap();

        // syncing is paused: everything says so
        config.paused = true;
        assert_eq!(shown(&config, false), [State::Paused, State::Paused]);
        assert_eq!(shown(&config, true), [State::Paused, State::Paused], "still stopping");
        config.paused = false;

        // a folder that is turned off shows nothing
        config.pairs[1].enabled = false;
        assert_eq!(shown(&config, false), [State::Synced]);

        // one folder: it shows exactly what the tray icon and the window show
        for (status, until) in [("synced", now + 5), ("synced", now - 5), ("syncing", now + 5), ("syncing", now - 5), ("failed", now + 5), ("paused", now + 5)] {
            write(&state, &local, status, until);
            for (running, paused) in [(false, false), (true, false), (false, true), (true, true)] {
                config.paused = paused;
                let verdict = verdict::check(&config, &state, util::now_secs());
                let run = run_facts(&config, &state, &config.pairs[0], running);
                let all = status::whole_state(&run, Some(&verdict.content()));
                let one = folder_states(&config, &state, running, &verdict);
                assert_eq!(one, [(local.clone(), all)], "{status}, running: {running}, paused: {paused}");
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
